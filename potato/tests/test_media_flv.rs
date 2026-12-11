#![cfg(feature = "std")]
#![cfg(feature = "media")]
//! FLV 封装层集成测试：HTTP-FLV 端点（chunked 流字节级验证）、鉴权
//! 拒绝、WS-FLV 端点（真实 HttpServer + potato WS 客户端）、Enhanced-
//! RTMP H265 往返。tag 层字节级单测在 potato/src/media/flv.rs 内。
//!
//! 端口一律 127.0.0.1:24xxx（1024-32767 空隙段，CI 端口守卫要求）。
//! 媒体总线是进程单例：并行用例共用同一总线，流 path 带 "flv-*" 用例
//! 前缀保证全文件唯一；streams() 类断言一律按 path 过滤。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::timeout;

use potato::media::flv::{FlvParser, FlvTag, HttpFlvHandler, WsFlvHandler};
use potato::media::{
    annex_b_to_length_prefixed, build_avcc, Codec, CodecConfig, MediaPacket, MediaProtocol,
    MediaRequest, TrackInfo, TrackKind,
};
use potato::{HttpRequest, HttpResponseBody, HttpMethod, Websocket, WsFrame};

/// 常见 baseline 档 SPS（同 test_media_hub 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
/// 常见 PPS
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24300);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// H264 视频轨（avcC 解码配置）
fn h264_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Video,
        codec: Codec::H264,
        config: build_avcc(SPS, PPS),
    }
}

/// 视频包（payload 为两个 NAL 的 Annex B 流）
fn vpkt(track_id: u32, ts: u64, key: bool, tag_byte: u8) -> MediaPacket {
    let mut payload = vec![0, 0, 0, 1, 0x65, tag_byte, 0x01];
    payload.extend_from_slice(&[0, 0, 1, 0x41, tag_byte, 0x02]);
    MediaPacket {
        track_id,
        timestamp_ms: ts,
        keyframe: key,
        payload,
    }
}

/// 直调 handler 的请求构造
fn flv_request(path: &str) -> HttpRequest {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = path.into();
    req.client_addr = Some("127.0.0.1:24100".parse().expect("addr"));
    req
}

/// 带超时收一个 chunk（防止缺陷挂死测试）
async fn recv_chunk(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("recv chunk timeout")
        .expect("chunked stream ended unexpectedly")
}

// ============================================================
// 1. HTTP-FLV 端点：两 GOP 伪 H264 → chunked FLV 流字节级验证
// ============================================================
#[tokio::test]
async fn http_flv_streams_header_config_and_frames() {
    let publisher = potato::push(&MediaRequest::publish("flv-a/s1", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let track_id = publisher.add_track(h264_config()).await;
    // 预推两个 GOP（订阅时 GOP cache 整段灌入，首包必为关键帧）
    for (ts, key, tag) in [(0u64, true, 10u8), (33, false, 11), (66, false, 12)] {
        publisher.send(vpkt(track_id, ts, key, tag)).await;
    }
    for (ts, key, tag) in [(100u64, true, 13u8), (133, false, 14), (166, false, 15)] {
        publisher.send(vpkt(track_id, ts, key, tag)).await;
    }

    let handler = HttpFlvHandler::new("/live");
    let mut req = flv_request("/live/flv-a/s1.flv");
    let res = handler
        .handle_request(&mut req)
        .await
        .expect("handler must answer mounted flv path");
    assert_eq!(res.http_code, 200);
    assert_eq!(
        res.get_header("Content-Type"),
        Some("video/x-flv"),
        "FLV MIME is required"
    );
    assert_eq!(
        res.get_header("Access-Control-Allow-Origin"),
        Some("*"),
        "CORS wildcard is a hard requirement of flv.js"
    );
    assert_eq!(res.get_header("Cache-Control"), Some("no-cache"));

    // chunked 构造形态：body = Stream(Receiver)，直接取 rx 消费
    let mut rx = match res.body {
        HttpResponseBody::Stream(rx) => rx,
        _ => panic!("chunked response must carry Stream body"),
    };

    // 首块：13 字节文件头（仅视频轨 → flags bit0 = 0x01）+ avcC 序列头 tag
    let first = recv_chunk(&mut rx).await;
    assert!(first.starts_with(b"FLV"), "stream must start with FLV magic");
    assert_eq!(first[4], 0x01, "flags = video only (single video track)");
    let mut parser = FlvParser::new();
    let tags = parser.feed(&first);
    assert_eq!(tags.len(), 1, "first chunk carries exactly the config tag");
    assert_eq!(tags[0].tag_type, 9);
    // 经典 AVC 序列头：codec_id 7（0x17 = FrameType1|CodecID7）+ PacketType 0
    assert_eq!(tags[0].body[0], 0x17);
    assert_eq!(tags[0].body[1], 0x00);
    assert_eq!(&tags[0].body[5..], &build_avcc(SPS, PPS));

    // 后续 6 块：每个 MediaPacket 一个数据 tag（两 GOP：K P P K P P）
    for expect in [
        (0u64, true, 10u8),
        (33, false, 11),
        (66, false, 12),
        (100, true, 13),
        (133, false, 14),
        (166, false, 15),
    ] {
        let chunk = recv_chunk(&mut rx).await;
        // 复用同一解析器（文件头已随首块消费，后续每块恰为一个完整 tag）
        let parsed = parser.feed(&chunk);
        assert_eq!(parsed.len(), 1, "one packet maps to one tag");
        let tag: &FlvTag = &parsed[0];
        assert_eq!(tag.tag_type, 9);
        assert_eq!(u64::from(tag.timestamp_ms), expect.0);
        let frame_byte = if expect.1 { 0x17 } else { 0x27 };
        assert_eq!(tag.body[0], frame_byte, "frame type must track keyframe");
        assert_eq!(tag.body[1], 0x01, "AVCPacketType 1 (NALU)");
        assert_eq!(&tag.body[2..5], &[0, 0, 0], "composition time is 0");
        // 4 字节长度前缀载荷 ↔ 原始 Annex B
        let expect_prefixed = annex_b_to_length_prefixed(&vpkt(track_id, 0, expect.1, expect.2).payload);
        assert_eq!(&tag.body[5..], &expect_prefixed[..]);
    }

    // 发布者下线（窗口 0）→ 订阅通道关闭 → pump 结束 → chunked 流结束
    drop(publisher);
    loop {
        match timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(chunk)) => {
                assert!(!chunk.is_empty(), "empty chunk must not be produced");
            }
            Ok(None) => break,
            Err(_) => panic!("timeout waiting stream end after publisher finished"),
        }
    }
}

// ============================================================
// 2. 鉴权路径：流级 play_auth（随发布请求标注）拒绝 → 403 文本响应
// ============================================================
#[tokio::test]
async fn http_flv_auth_reject_maps_status() {
    // 新口径：play_auth 不再是总线级设置面，随发布请求逐流标注、随流
    // 存续；订阅先命中 entry 再过流级钩子（发布句柄须绑定保 entry 存活）
    let _pub = potato::push!("flv-auth/s",
        play_auth = |_req: potato::media::MediaRequest| async {
            Err::<(), potato::media::AuthReject>(potato::media::AuthReject::forbidden(
                "play denied by test",
            ))
        },
    )
    .await
    .expect("publish ok");
    let handler = HttpFlvHandler::new("/live");
    let mut req = flv_request("/live/flv-auth/s.flv");
    let res = handler.handle_request(&mut req).await.expect("must answer");
    assert_eq!(res.http_code, 403, "AuthReject 403 maps to HTTP 403");
    let body = match &res.body {
        HttpResponseBody::Data(data) => String::from_utf8_lossy(data).to_string(),
        _ => panic!("error response must be text data"),
    };
    assert!(body.contains("play denied by test"), "reason surfaces: {body}");
}

// ============================================================
// 3. 轨道就绪超时 → 404 "no tracks"
// ============================================================
#[tokio::test]
async fn http_flv_no_tracks_times_out_404() {
    let publisher = potato::push(&MediaRequest::publish("flv-slow/s", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    // 不注册轨道：wait_tracks 5s 超时
    let handler = HttpFlvHandler::new("/live");
    let mut req = flv_request("/live/flv-slow/s.flv");
    let res = handler.handle_request(&mut req).await.expect("must answer");
    assert_eq!(res.http_code, 404);
    let body = match &res.body {
        HttpResponseBody::Data(data) => String::from_utf8_lossy(data).to_string(),
        _ => panic!("error response must be text data"),
    };
    assert_eq!(body, "no tracks");
    drop(publisher);
}

// ============================================================
// 4. 路径语义：不匹配 / 缺 .flv / 缺 app/stream / 前缀相似 → None 回落
// ============================================================
#[tokio::test]
async fn http_flv_path_fallthrough() {
    let handler = HttpFlvHandler::new("/live");
    for path in [
        "/live/app1/s1",      // 无 .flv 后缀：非 FLV 请求
        "/live/solo.flv",     // 无 app/stream 分隔
        "/other/app1/s1.flv", // 挂载外
        "/livex/app1/s1.flv", // 前缀相似
    ] {
        let mut req = flv_request(path);
        assert!(
            handler.handle_request(&mut req).await.is_none(),
            "path {path} must fall through"
        );
    }
    // WsFlvHandler 同款剥离语义（无 WS 升级头 → 400 而非 None）
    let ws_handler = WsFlvHandler::new("/live");
    let mut req = flv_request("/live/app1/s1");
    let res = ws_handler
        .handle_request(&mut req)
        .await
        .expect("mounted path must answer");
    assert_eq!(res.http_code, 400, "plain GET to ws endpoint must be 400");
    // 多段路径（app1/s1/extra）是合法 "app/stream" 键（stream 可含 '/'），
    // 挂载内非 WS 请求同样 400
    let mut req = flv_request("/live/app1/s1/extra");
    let res = ws_handler
        .handle_request(&mut req)
        .await
        .expect("mounted path must answer");
    assert_eq!(res.http_code, 400);
}

// ============================================================
// 5. Enhanced-RTMP 往返：H265 demux → MediaPacket → mux 字节等价
// ============================================================
#[tokio::test]
async fn enhanced_rtmp_h265_roundtrip() {
    let hvcc = vec![0x01u8, 0x01, 0x04, 0x08, 0xFF, 0xFE];
    let track = TrackInfo {
        track_id: 3,
        kind: TrackKind::Video,
        codec: Codec::H265,
        config: hvcc.clone(),
    };
    // 序列头 demux → Ok(None)（config 已在 TrackInfo）
    let seq = potato::media::flv::config_tags(&track);
    assert_eq!(seq.len(), 1);
    assert_eq!(seq[0].tag_type, 9);
    let mut expect_seq = vec![0x90, b'h', b'v', b'c', b'1'];
    expect_seq.extend_from_slice(&hvcc);
    assert_eq!(seq[0].body, expect_seq, "0x90 = ex|FrameType1|PacketType0");
    assert!(potato::media::flv::flv_tag_to_packet(3, &seq[0])
        .expect("seq demux")
        .is_none());

    // 帧数据：mux（关键帧）→ demux → mux 字节等价
    // （NAL 本体不含内嵌起始码，两段均用 4 字节起始码：Annex B ↔ 长度
    // 前缀往返保持字节等价）
    let packet = MediaPacket {
        track_id: 3,
        timestamp_ms: 120,
        keyframe: true,
        payload: vec![0, 0, 0, 1, 0x26, 0x01, 0x02, 0x05, 0, 0, 0, 1, 0x40, 0x03],
    };
    let tag_a = potato::media::flv::packet_to_flv_tag(&track, &packet).expect("mux");
    // 增强形态字节：0x91 = ex|FrameType1|PacketType1 + hvc1 + SI24(0) + 长度前缀
    assert_eq!(tag_a.body[0], 0x91);
    assert_eq!(&tag_a.body[1..5], b"hvc1");
    assert_eq!(&tag_a.body[5..8], &[0, 0, 0]);

    let demuxed = potato::media::flv::flv_tag_to_packet(3, &tag_a)
        .expect("demux")
        .expect("frame packet");
    assert!(demuxed.keyframe, "enhanced FrameType 1 maps to keyframe");
    assert_eq!(demuxed.timestamp_ms, 120);
    assert_eq!(demuxed.payload, packet.payload, "Annex B restored");

    let tag_b = potato::media::flv::packet_to_flv_tag(&track, &demuxed).expect("remux");
    let mut bytes_a = Vec::new();
    tag_a.serialize_into(&mut bytes_a);
    let mut bytes_b = Vec::new();
    tag_b.serialize_into(&mut bytes_b);
    assert_eq!(bytes_a, bytes_b, "demux → mux must be byte-equivalent");
}

// ============================================================
// 6. WS-FLV 端点：真实 HttpServer + potato WS 客户端
// ============================================================
/// 启动挂载 WsFlvHandler 的服务，返回 (addr, shutdown_tx)。shutdown_tx
/// 必须保活到测试结束（drop 即触发服务关闭）。
async fn start_ws_flv_server() -> anyhow::Result<(String, tokio::sync::oneshot::Sender<()>)> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let handler = WsFlvHandler::new("/live");
    let mut srv = potato::HttpServer::new(addr.clone());
    {
        let handler = handler.clone();
        srv.configure(move |ctx| {
            let handler = handler.clone();
            ctx.use_custom_async(move |req| {
                let handler = handler.clone();
                Box::pin(async move { handler.handle_request(req).await })
            });
        })?;
    }
    let shutdown_tx = srv.shutdown_signal()?;
    let addr_for_log = addr.clone();
    tokio::spawn(async move {
        if let Err(e) = srv.serve_http().await {
            eprintln!("[{addr_for_log}] serve_http error: {e}");
        }
    });
    wait_server_ready(&addr).await?;
    Ok((addr, shutdown_tx))
}

async fn wait_server_ready(addr: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("server not ready within 5s: {addr}");
        }
        // 单次探测套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
        // SYN 会被静默丢弃直到 OS 级超时，不设上限会把探测拖到 ~130s
        let attempt = TcpStream::connect(addr);
        if timeout(Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 收一个 binary 帧喂进解析器（非 binary 帧即失败）
async fn recv_binary_into(
    ws: &mut Websocket,
    parser: &mut FlvParser,
    tags: &mut Vec<FlvTag>,
) {
    let frame = timeout(Duration::from_secs(5), ws.recv())
        .await
        .expect("ws frame timeout")
        .expect("ws recv error");
    match frame {
        WsFrame::Binary(bin) => tags.extend(parser.feed(&bin)),
        other => panic!("expected binary frame, got {other:?}"),
    }
}

#[tokio::test]
async fn ws_flv_endpoint_pushes_flv_byte_stream() -> anyhow::Result<()> {
    let publisher = potato::push(&MediaRequest::publish("flv-ws/s", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let track_id = publisher.add_track(h264_config()).await;
    // 预推一个关键帧 + 一个帧间帧（订阅时 GOP cache 灌入）
    publisher.send(vpkt(track_id, 0, true, 20)).await;
    publisher.send(vpkt(track_id, 33, false, 21)).await;

    let (addr, _shutdown) = start_ws_flv_server().await?;
    let mut ws = Websocket::connect(&format!("ws://{addr}/live/flv-ws/s"), vec![]).await?;

    // 首 binary 帧 = 文件头 + 序列头 tag；其后每包一帧
    let mut parser = FlvParser::new();
    let mut tags: Vec<FlvTag> = Vec::new();
    recv_binary_into(&mut ws, &mut parser, &mut tags).await;
    assert_eq!(tags.len(), 1, "first frame carries only the config tag");
    assert_eq!(tags[0].tag_type, 9);
    assert_eq!(tags[0].body[0], 0x17);
    assert_eq!(tags[0].body[1], 0x00);
    assert_eq!(&tags[0].body[5..], &build_avcc(SPS, PPS));

    recv_binary_into(&mut ws, &mut parser, &mut tags).await;
    recv_binary_into(&mut ws, &mut parser, &mut tags).await;
    assert_eq!(tags.len(), 3);
    // 关键帧 tag：0x17 0x01 + 长度前缀载荷（与源包等价）
    let key_expect = annex_b_to_length_prefixed(&vpkt(track_id, 0, true, 20).payload);
    assert_eq!(tags[1].timestamp_ms, 0);
    assert_eq!(tags[1].body[0], 0x17);
    assert_eq!(tags[1].body[1], 0x01);
    assert_eq!(&tags[1].body[5..], &key_expect[..]);
    // 帧间 tag：0x27
    assert_eq!(tags[2].body[0], 0x27);
    assert_eq!(tags[2].timestamp_ms, 33);

    // 发布者下线 → 订阅通道关闭 → 服务端出流循环结束
    drop(publisher);
    // 客户端主动关闭并断开（服务端发送失败/通道关闭自然收尾）
    ws.send_close().await?;
    Ok(())
}
