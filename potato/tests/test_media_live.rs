#![cfg(all(feature = "flv", feature = "hls"))]
//! `#[http_live]` 声明式统一拉流挂载 + pull 单函数 scheme 分流集成测试：
//! - 一个挂载点三容器分流（WS binary / .flv chunked / .m3u8 playlist）
//!   与不命中回落管线
//! - pull 四承载端到端（http-flv / ws-flv / rtmp / rtsp）与错误路径
//! - push! 参数逐件冒烟（gop_cache / continue_push_ms / webhook /
//!   publish_auth / play_auth）
//! - 标注旋钮（fragment = 1.0）定制 HlsConfig 生效
//!
//! 端口一律 127.0.0.1:248xx（1024-32767 空隙段，CI 端口守卫要求）；
//! 流 path 全文件唯一（进程单例总线，并行用例共享）。

use std::io::Cursor;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::client::rtmp::RtmpPushClient;
use potato::client::pull::{pull, PullStream};
use potato::media::flv::{flv_header, FlvParser, FlvTag};
use potato::media::rtmp::RtmpServer;
use potato::media::{
    annex_b_to_length_prefixed, build_avcc, Codec, CodecConfig, MediaPacket, TrackKind,
};
use potato::Websocket;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24800);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 SPS/PPS
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
/// AAC AudioSpecificConfig（44.1kHz stereo 常见形态）
const ASC: &[u8] = &[0x12, 0x10];

fn h264_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Video,
        codec: Codec::H264,
        config: build_avcc(SPS, PPS),
    }
}

fn aac_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Audio,
        codec: Codec::Aac,
        config: ASC.to_vec(),
    }
}

/// 视频包（payload = Annex B 两 NAL，首字节指纹）
fn vpkt(track_id: u32, ts: u64, key: bool, tag: u8) -> MediaPacket {
    MediaPacket {
        track_id,
        timestamp_ms: ts,
        keyframe: key,
        payload: annexb_two_nals(tag),
    }
}

/// AAC 裸帧包
fn apkt(track_id: u32, ts: u64, tag: u8) -> MediaPacket {
    MediaPacket {
        track_id,
        timestamp_ms: ts,
        keyframe: false,
        payload: vec![tag, tag, tag],
    }
}

/// 两 NAL Annex B 载荷（tag 字节区分帧序）
fn annexb_two_nals(tag: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01];
    v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
    v
}

/// AVC 序列头 tag body：0x17 + AVCPacketType 0 + SI24 0 + avcC
fn avc_seq_body() -> Vec<u8> {
    let mut body = vec![0x17, 0x00, 0, 0, 0];
    body.extend_from_slice(&build_avcc(SPS, PPS));
    body
}

/// AVC 帧数据 tag body：FrameType|CodecID + AVCPacketType 1 + SI24 0 +
/// 长度前缀 NAL 流
fn avc_frame_body(key: bool, tag: u8) -> Vec<u8> {
    let mut body = vec![if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0];
    body.extend_from_slice(&annex_b_to_length_prefixed(&annexb_two_nals(tag)));
    body
}

/// AAC 序列头 tag body：0xAF + AACPacketType 0 + ASC
fn aac_seq_body() -> Vec<u8> {
    let mut body = vec![0xAF, 0x00];
    body.extend_from_slice(ASC);
    body
}

/// AAC 帧数据 tag body：0xAF + AACPacketType 1 + 裸帧
fn aac_frame_body(tag: u8) -> Vec<u8> {
    vec![0xAF, 0x01, tag, tag, tag]
}

/// 标准 FLV 推流源：视频序列头 + 3 视频帧（K P P）+ 音频序列头 + 2 音频帧
fn standard_tags() -> Vec<FlvTag> {
    vec![
        FlvTag { tag_type: 9, timestamp_ms: 0, body: avc_seq_body() },
        FlvTag { tag_type: 9, timestamp_ms: 0, body: avc_frame_body(true, 10) },
        FlvTag { tag_type: 9, timestamp_ms: 33, body: avc_frame_body(false, 11) },
        FlvTag { tag_type: 9, timestamp_ms: 66, body: avc_frame_body(false, 12) },
        FlvTag { tag_type: 8, timestamp_ms: 0, body: aac_seq_body() },
        FlvTag { tag_type: 8, timestamp_ms: 0, body: aac_frame_body(1) },
        FlvTag { tag_type: 8, timestamp_ms: 20, body: aac_frame_body(2) },
    ]
}

/// 组装伪 FLV 文件字节：文件头 + 逐 tag
fn flv_bytes(tags: &[FlvTag]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&flv_header(true, true));
    for t in tags {
        let len = t.serialized_len();
        t.serialize_into(&mut out);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out
}

/// 带重试等服务器 bind 完成
async fn wait_server_ready(addr: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("server not ready within 5s: {addr}");
        }
        let attempt = tokio::net::TcpStream::connect(addr);
        if tokio::time::timeout(Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ============================================================
// #[http_live] 标注挂载：编译期 inventory 登记，serve() 自动装配，
// configure 零手挂
// ============================================================

/// 默认挂载：透传（引用形态空函数体即透传，返回即下发）
#[potato::http_live("/live")]
async fn live_passthrough(frame: &mut potato::media::MediaPacket) {
    let _ = frame;
}

/// 标注旋钮挂载：fragment 1.0s（定制 HlsConfig 生效冒烟用）
#[potato::http_live("/live2", fragment = 1.0)]
async fn live2_fragment_1s(frame: &mut potato::media::MediaPacket) {
    let _ = frame;
}

/// 启动带上述标注挂载的 HttpServer，返回 (addr, shutdown 守卫)
async fn start_live_server() -> anyhow::Result<(String, tokio::sync::oneshot::Sender<()>)> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut srv = potato::HttpServer::new(addr.clone());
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

/// 超时收一包（None = 断流；panic = 协议错）
async fn recv_with_timeout(pull: &mut PullStream) -> Option<MediaPacket> {
    tokio::time::timeout(Duration::from_secs(5), pull.recv())
        .await
        .expect("recv timeout")
        .expect("recv protocol error")
}

// ============================================================
// 1. http_live 三容器分流 + 回落管线
// ============================================================
#[tokio::test]
async fn http_live_dispatches_three_containers() -> anyhow::Result<()> {
    let (addr, _shutdown) = start_live_server().await?;
    let publisher = potato::push!("dp/s1").await.expect("push ok");
    let v = publisher.add_track(h264_config()).await;
    publisher.send(vpkt(v, 0, true, 1)).await;
    publisher.send(vpkt(v, 33, false, 2)).await;

    // WS 臂（无后缀 path 走升级）
    let mut ws = Websocket::connect(&format!("ws://{addr}/live/dp/s1"), vec![]).await?;
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.recv())
        .await
        .expect("ws frame timeout")
        .expect("ws recv error");
    let mut parser = FlvParser::new();
    match frame {
        potato::WsFrame::Binary(bin) => {
            let tags = parser.feed(&bin);
            assert!(!tags.is_empty(), "first ws frame carries seq tags");
            assert_eq!(tags[0].tag_type, 9);
        }
        other => panic!("expected binary frame, got {other:?}"),
    }

    // HTTP-FLV 臂（.flv 后缀 → chunked FLV，首块 = 文件头 + 序列头）
    let mut session = potato::Session::new();
    let res = session
        .get_streaming(&format!("http://{addr}/live/dp/s1.flv"), vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(
        res.headers.get("Content-Type").map(|v| v.to_string()),
        Some("video/x-flv".to_string()),
        "chunked 响应带 FLV MIME"
    );
    let mut rx = match res.body {
        potato::HttpResponseBody::Stream(rx) => rx,
        potato::HttpResponseBody::Data(_) | potato::HttpResponseBody::Static { .. } => {
            panic!("expected streaming body")
        }
    };
    let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("flv chunk timeout")
        .expect("flv chunk");
    assert_eq!(&first[..3], b"FLV", "HTTP-FLV 首块以文件头开始");
    drop(rx);

    // HLS 臂（.m3u8 → playlist）
    #[cfg(feature = "hls")]
    {
        let mut res = potato::get!(&format!("http://{addr}/live/dp/s1.m3u8")).await?;
        assert_eq!(res.http_code, 200);
        let body = res.body.data().await;
        let text = String::from_utf8_lossy(body);
        assert!(text.contains("#EXTM3U"), "playlist 应以 #EXTM3U 开头");
    }

    // 回落管线：无后缀 / 前缀相似 / 非流键 → 404（None 回落默认处理）
    for path in ["/live/dp/s1", "/liveabc/x", "/live/dp/notavlc"] {
        let res = potato::get!(&format!("http://{addr}{path}")).await?;
        assert_eq!(res.http_code, 404, "非命中形态应回落管线: {path}");
    }
    Ok(())
}

// ============================================================
// 2. pull HTTP-FLV 端到端：GOP 起点对齐 + 轨注册 + 断流观察
// ============================================================
#[tokio::test]
async fn pull_http_flv_end_to_end() -> anyhow::Result<()> {
    let (addr, _shutdown) = start_live_server().await?;
    let publisher = potato::push!("e2/hf").await.expect("push ok");
    let v = publisher.add_track(h264_config()).await;
    let a = publisher.add_track(aac_config()).await;
    // 先推一个 GOP（K P）+ 音频，订阅侧从关键帧起点收
    publisher.send(vpkt(v, 0, true, 10)).await;
    publisher.send(vpkt(v, 33, false, 11)).await;
    publisher.send(apkt(a, 0, 1)).await;

    let mut pull = pull(&format!("http://{addr}/live/e2/hf.flv")).await?;
    // 首包（消化首个 chunk 内文件头 + 两序列头后再冒泡媒体帧）
    let p1 = recv_with_timeout(&mut pull).await.expect("first packet");

    // 轨表：avcC + ASC 配置可见（随序列头消化增长）
    let tracks = pull.tracks();
    assert_eq!(tracks.len(), 2, "tracks 含视频 avcC 与音频 ASC");
    assert!(tracks.iter().any(|t| t.codec == Codec::H264 && t.config == build_avcc(SPS, PPS)));
    assert!(tracks.iter().any(|t| t.codec == Codec::Aac && t.config == ASC));

    assert!(p1.keyframe, "GOP 对齐首包为关键帧");
    assert_eq!(p1.timestamp_ms, 0);
    assert_eq!(&p1.payload[..4], &[0, 0, 0, 1], "视频载荷为 Annex B");
    assert_eq!(p1.payload[4], 0x65);

    // 发布者下线 → 排空通道内已灌的 GOP 回放包 → chunked 终结 → Ok(None)
    drop(publisher);
    let mut drained = 0;
    loop {
        let end = tokio::time::timeout(Duration::from_secs(2), pull.recv())
            .await
            .expect("end-of-stream timeout")
            .expect("stream should end cleanly");
        match end {
            Some(_) => drained += 1,
            None => break,
        }
    }
    assert!(drained <= 3, "排空残余回放包后应终结，多收 {drained}");
    Ok(())
}

// ============================================================
// 3. pull WS-FLV 端到端：同构验证
// ============================================================
#[tokio::test]
async fn pull_ws_flv_end_to_end() -> anyhow::Result<()> {
    let (addr, _shutdown) = start_live_server().await?;
    let publisher = potato::push!("e2/ws").await.expect("push ok");
    let v = publisher.add_track(h264_config()).await;
    publisher.send(vpkt(v, 0, true, 20)).await;
    publisher.send(vpkt(v, 33, false, 21)).await;

    let mut pull = pull(&format!("ws://{addr}/live/e2/ws")).await?;
    let p1 = recv_with_timeout(&mut pull).await.expect("first packet");
    assert!(p1.keyframe);
    // 轨表随序列头消化可见
    let tracks = pull.tracks();
    assert!(tracks.iter().any(|t| t.codec == Codec::H264 && t.config == build_avcc(SPS, PPS)));
    assert_eq!(&p1.payload[..4], &[0, 0, 0, 1]);
    drop(publisher);
    // 排空通道内已灌的 GOP 回放包，随后 WS Close → Ok(None)
    let mut drained = 0;
    loop {
        let end = tokio::time::timeout(Duration::from_secs(2), pull.recv())
            .await
            .expect("end-of-stream timeout")
            .expect("stream should end cleanly");
        match end {
            Some(_) => drained += 1,
            None => break,
        }
    }
    assert!(drained <= 2, "排空残余回放包后应终结，多收 {drained}");
    Ok(())
}

// ============================================================
// 4. pull RTMP 分流冒烟：RtmpServer + RtmpPushClient 推，pull(rtmp://)
//    收包等价
// ============================================================
#[cfg(feature = "rtmp")]
#[tokio::test]
async fn pull_rtmp_dispatch() -> anyhow::Result<()> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = RtmpServer::new(&addr);
    tokio::spawn(async move { server.serve().await });
    let url = format!("rtmp://{addr}");
    wait_server_ready(&addr).await?;

    let mut push = RtmpPushClient::connect(&url).await?;
    push.connect_app("live").await?;
    push.publish("e2rt").await?;
    let summary = push
        .send_media(Cursor::new(flv_bytes(&standard_tags())))
        .await
        .expect("send_media");
    assert_eq!(summary.video_tags + summary.audio_tags + summary.script_tags, 7);

    let mut pull = pull(&format!("{url}/live/e2rt")).await?;
    // GOP cache（默认开）→ 订阅从关键帧回放；发布者存活时 recv 无 EOF
    // （等下一帧），收满 GOP 已知的 5 包即退
    let mut got_video_keyframe = false;
    let mut got_audio = false;
    for _ in 0..5 {
        let p = recv_with_timeout(&mut pull).await.expect("gop packet");
        if p.payload.len() >= 5 && p.payload[..4] == [0, 0, 0, 1] && p.payload[4] == 0x65 && p.keyframe {
            got_video_keyframe = true;
        }
        if !p.keyframe && p.payload.len() < 5 {
            got_audio = true;
        }
    }
    assert!(got_video_keyframe, "RTMP pull 应收到 Annex B 关键帧");
    assert!(got_audio, "RTMP pull 应收到 AAC 裸帧");
    push.finish().await.expect("finish");
    Ok(())
}

// ============================================================
// 5. pull RTSP 分流冒烟：mock RTSP 源 + 总线桥接，Annex B 收包等价
// ============================================================
#[cfg(feature = "rtsp-pull")]
mod rtsp_mock {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// SPS 的 base64（写进 SDP sprop-parameter-sets）
    const SPS_B64: &str = "ZAAfrNlAUAW7AWwGKCBgPFADYBZwAAADAAEAAAMAMg8WLZY=";
    /// PPS 的 base64
    const PPS_B64: &str = "aOvssiw=";

    pub(super) async fn read_request(sock: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return String::from_utf8_lossy(&buf).to_string();
            }
            let n = sock.read(&mut chunk).await.expect("read client request");
            assert!(n > 0, "client closed before finishing request");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    async fn send_ok(sock: &mut TcpStream, cseq: u32, extra: &str, body: &str) {
        let resp = format!(
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}Content-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        sock.write_all(resp.as_bytes()).await.expect("write response");
    }

    fn sdp_body() -> String {
        format!(
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=TestStream\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             a=control:*\r\n\
             m=video 0 RTP/AVP 96\r\n\
             a=rtpmap:96 H264/90000\r\n\
             a=fmtp:96 packetization-mode=1;sprop-parameter-sets={SPS_B64},{PPS_B64}\r\n\
             a=control:trackID=1\r\n"
        )
    }

    /// 信令三步（不校验具体 path，只校验方法序），返回 socket 供推 RTP
    pub(super) async fn handshake(listener: &TcpListener) -> TcpStream {
        let mut sock = listener.accept().await.expect("accept puller").0;
        let req = read_request(&mut sock).await;
        assert!(req.starts_with("DESCRIBE rtsp://"), "got: {req}");
        send_ok(&mut sock, 1, "Content-Type: application/sdp\r\n", &sdp_body()).await;
        let req = read_request(&mut sock).await;
        assert!(req.starts_with("SETUP rtsp://"), "got: {req}");
        send_ok(
            &mut sock,
            2,
            "Session: 6789;timeout=60\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n",
            "",
        )
        .await;
        let req = read_request(&mut sock).await;
        assert!(req.starts_with("PLAY rtsp://"), "got: {req}");
        send_ok(&mut sock, 3, "", "").await;
        sock
    }

    /// 裸 RTP 包（v2 / PT 96 / 无 marker）
    fn rtp_packet(seq: u16, ts: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80u8, 96];
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&ts.to_be_bytes());
        p.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        p.extend_from_slice(payload);
        p
    }

    fn interleave(channel: u8, rtp: &[u8]) -> Vec<u8> {
        let mut f = vec![b'$', channel];
        f.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
        f.extend_from_slice(rtp);
        f
    }

    /// FU-A 分片
    fn fu_a_fragments(nal: &[u8], mtu: usize) -> Vec<Vec<u8>> {
        let indicator = (nal[0] & 0xE0) | 28;
        let nal_type = nal[0] & 0x1F;
        let chunks: Vec<&[u8]> = nal[1..].chunks(mtu).collect();
        assert!(chunks.len() >= 2, "测试用例需至少两片");
        let last = chunks.len() - 1;
        let mut out = Vec::new();
        for (i, c) in chunks.iter().enumerate() {
            let bits = if i == 0 {
                0x80u8
            } else if i == last {
                0x40u8
            } else {
                0x00
            };
            let mut p = vec![indicator, nal_type | bits];
            p.extend_from_slice(c);
            out.push(p);
        }
        out
    }

    /// 起 mock 源：信令三步后推一个 FU-A 分片关键帧（NAL 0x65 …）
    pub(super) async fn spawn_mock_source(port: u16) {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind mock");
        tokio::spawn(async move {
            let mut sock = handshake(&listener).await;
            // 关键帧 NAL 拆两片 RTP（FU-A），时间戳 9000（→100ms）
            let nal = vec![0x65u8, 0x11, 0x22, 0x33, 0x44];
            let frags = fu_a_fragments(&nal, 3);
            for (i, frag) in frags.iter().enumerate() {
                let rtp = rtp_packet(1000 + i as u16, 9000, frag);
                let frame = interleave(0, &rtp);
                sock.write_all(&frame).await.expect("send rtp");
            }
            // 保持连接（客户端 stop 后 read 归零收尾）
            let mut buf = [0u8; 512];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    }
}

#[cfg(feature = "rtsp-pull")]
#[tokio::test]
async fn pull_rtsp_dispatch() -> anyhow::Result<()> {
    let port = get_test_port();
    rtsp_mock::spawn_mock_source(port).await;
    let mut pull = pull(&format!("rtsp://127.0.0.1:{port}/live/rs/s1")).await?;
    // RTP FU-A 重组 → Annex B 关键帧（先收包，轨表随 recv 同步）
    let p = recv_with_timeout(&mut pull).await.expect("first packet");
    assert_eq!(&p.payload[..4], &[0, 0, 0, 1], "RTP 重组后为 Annex B");
    assert_eq!(p.payload[4], 0x65, "关键帧 NAL 类型");
    // SDP sprop-parameter-sets → avcC 轨注册
    let tracks = pull.tracks();
    assert!(
        tracks.iter().any(|t| t.codec == Codec::H264 && t.config == build_avcc(SPS, PPS)),
        "RTSP pull 应按 SDP 注册 avcC 轨"
    );
    drop(pull); // Drop → puller.stop() 断上游
    Ok(())
}

// ============================================================
// 6. pull 错误路径：m3u8 提示 / 未知 scheme / play_auth 403
// ============================================================
#[tokio::test]
async fn pull_errors() -> anyhow::Result<()> {
    let (addr, _shutdown) = start_live_server().await?;

    // .m3u8 → Err 提示走 HlsClient
    let msg = match pull(&format!("http://{addr}/live/x/s1.m3u8")).await {
        Err(e) => format!("{e}"),
        Ok(_) => panic!("m3u8 must error"),
    };
    assert!(msg.contains("HlsClient"), "m3u8 错误应提示 HlsClient: {msg}");

    // 未知 scheme → Err
    assert!(pull("ftp://127.0.0.1/x/y").await.is_err(), "unsupported scheme must error");

    // play_auth（push! 参数流级标注）→ 拉流 403 在 connect 即浮出
    let _pub = potato::push!("er/auth",
        play_auth = |_req: potato::media::MediaRequest| async {
            Err::<(), potato::media::AuthReject>(potato::media::AuthReject::forbidden("no entry"))
        },
    )
    .await
    .expect("push with play_auth");
    let msg = match pull(&format!("http://{addr}/live/er/auth.flv")).await {
        Err(e) => format!("{e}"),
        Ok(_) => panic!("play_auth must reject"),
    };
    assert!(msg.contains("403"), "play_auth 拒绝应透出 403: {msg}");
    Ok(())
}



// ============================================================
// 7. push! 参数逐件冒烟
// ============================================================
#[tokio::test]
async fn push_params() -> anyhow::Result<()> {
    let (_addr, _shutdown) = start_live_server().await?;

    // gop_cache 覆盖：缺省（开）→ 订阅即回放关键帧；"false" → 不回放
    let pub_gop = potato::push!("live/pp/gop").await.expect("push default");
    let v = pub_gop.add_track(h264_config()).await;
    pub_gop.send(vpkt(v, 0, true, 1)).await;
    let mut sub = potato::media::subscribe(&potato::media::MediaRequest::play(
        "live/pp/gop",
        potato::media::MediaProtocol::HttpFlv,
    ))
    .await
    .expect("subscribe");
    let p = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("gop replay timeout")
        .expect("gop replay packet");
    assert!(p.keyframe, "缺省 GOP cache 开：订阅即回放关键帧");

    let pub_nogop = potato::push!("live/pp/nogop", gop_cache = "false")
        .await
        .expect("push gop_cache=false");
    let v2 = pub_nogop.add_track(h264_config()).await;
    pub_nogop.send(vpkt(v2, 0, true, 2)).await;
    let mut sub2 = potato::media::subscribe(&potato::media::MediaRequest::play(
        "live/pp/nogop",
        potato::media::MediaProtocol::HttpFlv,
    ))
    .await
    .expect("subscribe");
    let none = tokio::time::timeout(Duration::from_millis(200), sub2.recv()).await;
    assert!(none.is_err(), "gop_cache=false：无回放（等待 live 关键帧）");
    pub_nogop.send(vpkt(v2, 33, true, 3)).await; // live 关键帧到达
    let p = tokio::time::timeout(Duration::from_secs(2), sub2.recv())
        .await
        .expect("live keyframe timeout")
        .expect("live keyframe");
    assert!(p.keyframe);

    // continue_push_ms：窗口内重推保订阅者（缺省沿用已存窗口）
    let pub_c = potato::push!("live/pp/cont", continue_push_ms = "60000")
        .await
        .expect("push window");
    let v3 = pub_c.add_track(h264_config()).await;
    pub_c.send(vpkt(v3, 0, true, 4)).await;
    let mut sub3 = potato::media::subscribe(&potato::media::MediaRequest::play(
        "live/pp/cont",
        potato::media::MediaProtocol::HttpFlv,
    ))
    .await
    .expect("subscribe");
    let _ = tokio::time::timeout(Duration::from_secs(2), sub3.recv())
        .await
        .expect("first keyframe")
        .expect("first keyframe");
    drop(pub_c);
    assert!(potato::media::path_exists("live/pp/cont"), "窗口内 entry 保留");
    let pub_c2 = potato::push!("live/pp/cont").await.expect("re-push within window");
    let v4 = pub_c2.add_track(h264_config()).await;
    pub_c2.send(vpkt(v4, 1000, true, 5)).await;
    let p = tokio::time::timeout(Duration::from_secs(2), sub3.recv())
        .await
        .expect("reconnect data timeout")
        .expect("old subscriber still alive");
    assert_eq!(p.payload[4], 0x65);
    drop(pub_c2);

    // on_publish_webhook 放行 / 拒绝（mock http 服务）
    spawn_fake_webhook(24890, r#"{"code":0}"#).await;
    potato::push!("live/pp/wh", on_publish_webhook = "http://127.0.0.1:24890/on_publish")
        .await
        .expect("webhook allows");
    spawn_fake_webhook(24891, r#"{"code":1}"#).await;
    let err = potato::push!("live/pp/wh2", on_publish_webhook = "http://127.0.0.1:24891/on_publish")
        .await;
    let e = match err {
        Err(e) => e,
        Ok(_) => panic!("webhook rejects"),
    };
    assert_eq!(e.status, 403);

    // publish_auth：窗口内重推过钩子——放行 / 拒绝（403）
    let hook = potato::media::auth_hook(|req: potato::media::MediaRequest| {
        let ok = req.url_params.contains_key("token");
        async move {
            if ok {
                Ok(())
            } else {
                Err(potato::media::AuthReject::forbidden("token required"))
            }
        }
    });
    let mut req = potato::media::MediaRequest::publish("live/pp/pa", potato::media::MediaProtocol::Rtmp);
    req.continue_push_ms = Some(60_000);
    req.publish_auth = Some(hook);
    req.url_params
        .insert("token".to_string(), "1".to_string());
    let pub_a = potato::push(&req).await.expect("signed push");
    drop(pub_a);
    // 无 token 重推：钩子（随流存续）拒绝
    let e = match potato::push!("live/pp/pa").await {
        Err(e) => e,
        Ok(_) => panic!("unsigned re-push"),
    };
    assert_eq!(e.status, 403);
    // 带 token 重推：放行
    let mut req2 =
        potato::media::MediaRequest::publish("live/pp/pa", potato::media::MediaProtocol::Rtmp);
    req2.url_params.insert("token".to_string(), "1".to_string());
    potato::push(&req2).await.expect("token re-push allowed");
    Ok(())
}

/// 起一次性假 webhook 服务：读完请求后回 `body_json`（HTTP/1.1 200）
async fn spawn_fake_webhook(port: u16, body_json: &'static str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind fake webhook");
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            loop {
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body_json}",
                body_json.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.flush().await;
        }
    });
}

// ============================================================
// 8. 标注旋钮（fragment = 1.0）定制 HlsConfig 生效冒烟
// ============================================================
#[tokio::test]
async fn http_live_hls_config() -> anyhow::Result<()> {
    let (addr, _shutdown) = start_live_server().await?;

    let publisher = potato::push!("lc/s1").await.expect("push ok");
    let v = publisher.add_track(h264_config()).await;
    publisher.send(vpkt(v, 0, true, 1)).await;
    let mut res = potato::get!(&format!("http://{addr}/live2/lc/s1.m3u8")).await?;
    assert_eq!(res.http_code, 200);
    let body = res.body.data().await;
    let text = String::from_utf8_lossy(body);
    assert!(text.contains("#EXTM3U"));
    assert!(text.contains("TARGETDURATION"), "标注旋钮应产出标准 playlist");
    Ok(())
}
