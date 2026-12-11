#![cfg(feature = "rtsp-server")]
//! RtspServer（media::rtsp_server）集成测试：本地起 RTSP 1.0 服务器，
//! 手写报文模拟两端——
//!
//! - ingest：假相机 ANNOUNCE（SDP sprop-parameter-sets）→ SETUP（TCP
//!   interleaved）→ RECORD → interleaved RTP（单 NAL IDR + FU-A 分片 P
//!   帧）→ 进程总线收到 Annex B MediaPacket（keyframe / avcC config）；
//!   TEARDOWN 后流下线；
//! - playback：`potato::push` 直推进程总线发布 → 假播放器 DESCRIBE（SDP
//!   sprop-parameter-sets 回显）→ SETUP trackID=1 → PLAY → interleaved
//!   RTP 收包（keyframe 前注入 SPS/PPS、FU-A 单 NAL、RTP ts 毫秒×90、
//!   AU 末包 marker）；
//! - 鉴权：require_publish_auth 下无/坏签名 403，合法 URL 签名过闸；
//! - DESCRIBE 不存在的流 → 404。
//!
//! 端口一律 127.0.0.1:245xx（1024-32767 空隙段，CI 端口守卫要求）。
//! 进程总线为单例：并行用例共用同一总线，流表断言一律按 path 过滤。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::media::{
    build_avcc, Codec, CodecConfig, MediaPacket, MediaProtocol, MediaRequest, StreamInfo,
    TrackKind,
};
use potato::media::rtsp_server::RtspServer;
use potato::media::sign_url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24500);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 SPS/PPS（同 test_media_rtsp_pull 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
/// SPS 的 base64（SDP sprop-parameter-sets）
const SPS_B64: &str = "ZAAfrNlAUAW7AWwGKCBgPFADYBZwAAADAAEAAAMAMg8WLZY=";
/// PPS 的 base64
const PPS_B64: &str = "aOvssiw=";

/// ingest ANNOUNCE 的 SDP body（H264 单轨 + sprop-parameter-sets）
fn ingest_sdp() -> String {
    format!(
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=CamStream\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         a=control:*\r\n\
         m=video 0 RTP/AVP 96\r\n\
         a=rtpmap:96 H264/90000\r\n\
         a=fmtp:96 packetization-mode=1;sprop-parameter-sets={SPS_B64},{PPS_B64}\r\n\
         a=control:trackID=1\r\n"
    )
}

/// 起服务器（spawn RtspServer::serve；bind 失败由连接重试暴露）。
/// 服务器内部直取进程媒体总线，无需接线。
async fn start_server() -> String {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = RtspServer::new(&addr);
    tokio::spawn(async move { server.serve().await });
    format!("rtsp://{addr}")
}

/// 流表断言取样：进程总线流表含并行用例的流，一律按 path 过滤
async fn streams_of(path: &str) -> Vec<StreamInfo> {
    potato::media::streams()
        .await
        .into_iter()
        .filter(|i| i.path == path)
        .collect()
}

/// 带重试的客户端连接（等服务端 bind 完成）
async fn connect_with_retry(addr: &str) -> TcpStream {
    for _ in 0..200 {
        match TcpStream::connect(addr).await {
            Ok(s) => return s,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    panic!("connect to rtsp server failed: {addr}");
}

/// 读一条完整 RTSP 应答（解析 Content-Length；应答之后已到达的字节
/// ——如同批到达的 interleaved $ 帧——保留在共享缓冲，不丢弃）
async fn read_response(buf: &mut Vec<u8>, sock: &mut TcpStream) -> String {
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(len) = response_complete_len(buf) {
            let text = String::from_utf8_lossy(&buf[..len]).to_string();
            buf.drain(..len);
            return text;
        }
        let n = sock.read(&mut chunk).await.expect("read response");
        assert!(n > 0, "server closed before finishing response");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// 缓冲内是否已含完整应答（头 + Content-Length 声明的 body）
fn response_complete_len(buf: &[u8]) -> Option<usize> {
    let pos = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&buf[..pos]);
    let mut cl = 0usize;
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                cl = v.trim().parse().unwrap_or(0);
            }
        }
    }
    Some(pos + cl)
}

/// 发送一条 RTSP 请求（自动补 Content-Length）
async fn send_request(sock: &mut TcpStream, req: &str, body: &str) {
    let msg = format!(
        "{req}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(msg.as_bytes()).await.expect("write request");
}

/// 从应答文本取 Session 头值（去掉 ;timeout 等参数）
fn session_of(resp: &str) -> String {
    for line in resp.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("session") {
                return v.split(';').next().unwrap_or("").trim().to_string();
            }
        }
    }
    panic!("response missing Session header: {resp}");
}

/// 裸 RTP 包（v2 / PT 96 / 无 marker / ssrc 固定）
fn rtp_packet(seq: u16, ts: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80u8, 96];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    p.extend_from_slice(payload);
    p
}

/// interleaved `$` 帧：`$` + channel(1B) + len(2B BE) + RTP
fn interleave(channel: u8, rtp: &[u8]) -> Vec<u8> {
    let mut f = vec![b'$', channel];
    f.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
    f.extend_from_slice(rtp);
    f
}

/// FU-A 分片：把一个 NAL 拆成 ≤mtu 的 RTP 载荷序列（S/E 位正确）
fn fu_a_fragments(nal: &[u8], mtu: usize) -> Vec<Vec<u8>> {
    let indicator = (nal[0] & 0xE0) | 28;
    let nal_type = nal[0] & 0x1F;
    let chunks: Vec<&[u8]> = nal[1..].chunks(mtu).collect();
    assert!(chunks.len() >= 2, "测试用例需至少两片");
    let last = chunks.len() - 1;
    let mut out = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        let bits = if i == 0 {
            0x80u8 // S
        } else if i == last {
            0x40u8 // E
        } else {
            0x00
        };
        let mut p = vec![indicator, nal_type | bits];
        p.extend_from_slice(c);
        out.push(p);
    }
    out
}

/// 两 NAL Annex B 载荷
fn annexb_two_nals(tag: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01];
    v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
    v
}

/// 从播放连接读取 interleaved `$` 帧直到凑够 want 条（超时 panic 快速
/// 失败），返回 (channel, RTP 字节) 列表；`buf` 为与 read_response 共享
/// 的连接读缓冲
async fn read_interleaved(
    buf: &mut Vec<u8>,
    sock: &mut TcpStream,
    want: usize,
) -> Vec<(u8, Vec<u8>)> {
    let mut chunk = [0u8; 2048];
    let mut out = Vec::new();
    loop {
        loop {
            if buf.len() < 4 {
                break;
            }
            assert_eq!(buf[0], b'$', "非 interleaved 帧: {buf:?}");
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if buf.len() < 4 + len {
                break;
            }
            out.push((buf[1], buf[4..4 + len].to_vec()));
            buf.drain(..4 + len);
            if out.len() >= want {
                return out;
            }
        }
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut chunk))
            .await
            .expect("read interleaved timeout")
            .expect("read interleaved");
        assert!(n > 0, "player connection closed early");
        buf.extend_from_slice(&chunk[..n]);
    }
}

// ============================================================
// 1. ingest 全链路：ANNOUNCE → SETUP → RECORD → RTP → hub → TEARDOWN
// ============================================================
#[tokio::test]
async fn ingest_announce_record_feeds_hub() {
    let url = start_server().await;
    let base = url.trim_start_matches("rtsp://").to_string();
    let mut cam = connect_with_retry(&base).await;
    let mut cam_buf = Vec::new();

    // ANNOUNCE（SDP 携 sprop-parameter-sets）
    let sdp = ingest_sdp();
    send_request(
        &mut cam,
        &format!("ANNOUNCE {url}/live/cam RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n"),
        &sdp,
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "ANNOUNCE 应 200: {resp}");

    // SETUP（TCP interleaved 0-1 协商）
    send_request(
        &mut cam,
        &format!("SETUP {url}/live/cam/trackID=1 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "SETUP 应 200: {resp}");
    assert!(resp.contains("interleaved=0-1"), "SETUP 应回显通道: {resp}");
    let sid = session_of(&resp);

    // RECORD 激活收帧
    send_request(
        &mut cam,
        &format!("RECORD {url}/live/cam RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "RECORD 应 200: {resp}");

    // 总线侧断言：流在发布、协议 rtsp（轨道注册随首帧 RTP，先订阅后收帧）
    let infos = streams_of("live/cam").await;
    assert_eq!(infos.len(), 1, "总线流表应有该流");
    assert!(infos[0].publishing);
    assert_eq!(infos[0].protocol, "rtsp");
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/cam", MediaProtocol::Rtsp))
        .await
        .expect("bus subscribe");

    // 关键帧：单 NAL IDR RTP（seq 0 ts 0）——首帧触发轨道注册
    let idr = [0x65u8, 0x01, 0x02, 0x03];
    cam.write_all(&interleave(0, &rtp_packet(0, 0, &idr)))
        .await
        .expect("send IDR");
    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 1, "单视频轨");
    assert_eq!(tracks[0].codec, Codec::H264);
    assert_eq!(tracks[0].config, build_avcc(SPS, PPS), "sprop → avcC");
    let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("recv IDR timeout")
        .expect("packet");
    assert!(p.keyframe, "IDR 帧 keyframe 标记");
    assert_eq!(p.timestamp_ms, 0, "首包时间戳归零");
    let mut expected = vec![0, 0, 0, 1];
    expected.extend_from_slice(&idr);
    assert_eq!(p.payload, expected, "Annex B 形态");

    // P 帧：FU-A 分片（长 NAL，两片以上）
    let mut pnal = vec![0x41u8];
    pnal.extend_from_slice(&(0..100).map(|i| (i * 7 % 251) as u8).collect::<Vec<_>>());
    let frags = fu_a_fragments(&pnal, 40);
    for (i, f) in frags.iter().enumerate() {
        cam.write_all(&interleave(0, &rtp_packet(1 + i as u16, 3000, f)))
            .await
            .expect("send FU-A");
    }
    let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("recv FU-A timeout")
        .expect("packet");
    assert!(!p.keyframe, "非 IDR 帧");
    let mut expected = vec![0, 0, 0, 1];
    expected.extend_from_slice(&pnal);
    assert_eq!(p.payload, expected, "FU-A 重组为原 NAL");

    // TEARDOWN → 200 → 发布者下线 → 流表清空
    send_request(
        &mut cam,
        &format!("TEARDOWN {url}/live/cam RTSP/1.0\r\nCSeq: 4\r\nSession: {sid}\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "TEARDOWN 应 200: {resp}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let infos = streams_of("live/cam").await;
    assert!(
        infos.is_empty() || !infos[0].publishing,
        "TEARDOWN 后流应下线: {infos:?}"
    );
}

// ============================================================
// 2. playback 全链路：DESCRIBE（SDP）→ SETUP trackID → PLAY →
//    interleaved RTP（参数集注入 + ts×90 + marker）
// ============================================================
#[tokio::test]
async fn playback_describe_play_delivers_rtp() {
    let url = start_server().await;
    let base = url.trim_start_matches("rtsp://").to_string();

    // 直推进程总线发布（config 携 avcC——DESCRIBE 的 SDP 从这里生成）
    let pub_req = MediaRequest::publish("live/src", MediaProtocol::Rtsp);
    let publisher = potato::push(&pub_req).await.expect("bus push publish");
    let track_id = publisher
        .add_track(CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: build_avcc(SPS, PPS),
        })
        .await;

    // 假播放器：DESCRIBE
    let mut player = connect_with_retry(&base).await;
    let mut rbuf = Vec::new();
    send_request(
        &mut player,
        &format!("DESCRIBE {url}/live/src RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut rbuf, &mut player).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "DESCRIBE 应 200: {resp}");
    assert!(resp.contains("Content-Type: application/sdp"), "SDP 类型头: {resp}");
    assert!(resp.contains("m=video 0 RTP/AVP 96"), "SDP 媒体行: {resp}");
    assert!(resp.contains("a=rtpmap:96 H264/90000"), "SDP rtpmap: {resp}");
    assert!(
        resp.contains(&format!("sprop-parameter-sets={SPS_B64},{PPS_B64}")),
        "SDP 应回显参数集: {resp}"
    );
    assert!(resp.contains("a=control:trackID=1"), "SDP track control: {resp}");

    // SETUP trackID=1（interleaved 0-1）
    send_request(
        &mut player,
        &format!("SETUP {url}/live/src/trackID=1 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut rbuf, &mut player).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "SETUP 应 200: {resp}");
    assert!(resp.contains("interleaved=0-1"), "SETUP 应回显通道: {resp}");
    let sid = session_of(&resp);

    // PLAY
    send_request(
        &mut player,
        &format!("PLAY {url}/live/src RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut rbuf, &mut player).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "PLAY 应 200: {resp}");

    // PLAY 后活推：keyframe（SPS/PPS 注入 + IDR）+ P 帧
    publisher
        .send(MediaPacket {
            track_id,
            timestamp_ms: 0,
            keyframe: true,
            payload: annexb_two_nals(10),
        })
        .await;
    publisher
        .send(MediaPacket {
            track_id,
            timestamp_ms: 33,
            keyframe: false,
            payload: vec![0, 0, 0, 1, 0x41, 0x12, 0x34],
        })
        .await;

    // 收 interleaved RTP：SPS、PPS、IDR（4 NAL：原 2 NAL + 注入 2 → 单 NAL
    // 包形态共 4 包，AU 末包 marker）——keyframe 帧内 NAL 逐一断言
    let frames = read_interleaved(&mut rbuf, &mut player, 4).await;
    assert_eq!(frames.len(), 4, "keyframe 应产出 4 个 RTP 包");
    for (ch, rtp) in &frames {
        assert_eq!(*ch, 0, "视频 RTP 通道");
        assert_eq!(rtp[0], 0x80, "RTP v2");
        assert_eq!(rtp[1] & 0x7F, 96, "PT 96");
    }
    assert_eq!(frames[0].1[1] & 0x80, 0, "参数集/中间包不带 marker");
    assert_eq!(frames[1].1[1] & 0x80, 0);
    assert_eq!(frames[2].1[1] & 0x80, 0);
    assert_eq!(&frames[0].1[12..], SPS, "第 1 包 = 注入的 SPS");
    assert_eq!(&frames[1].1[12..], PPS, "第 2 包 = 注入的 PPS");
    let idr_rtp = &frames[3].1;
    assert!(idr_rtp[1] & 0x80 != 0, "AU 末包应置 marker");
    assert_eq!(&idr_rtp[4..8], &0u32.to_be_bytes(), "ts 0 → RTP ts 0");
    // 分片形态判定：单 NAL 包（type 非 FU-A/STAP-A）
    let nal_type = frames[3].1[12] & 0x1F;
    assert_ne!(nal_type, 28, "小 NAL 不应 FU-A 分片");

    // P 帧：单包 + marker + ts 33ms × 90 = 2970
    let frames = read_interleaved(&mut rbuf, &mut player, 1).await;
    let (ch, rtp) = &frames[0];
    assert_eq!(*ch, 0);
    assert!(rtp[1] & 0x80 != 0, "P 帧 AU 末包 marker");
    assert_eq!(&rtp[4..8], &2970u32.to_be_bytes(), "毫秒→90kHz（33×90）");
    assert_eq!(&rtp[12..], &[0x41, 0x12, 0x34], "P 帧单 NAL 载荷");

    // 序列号跨包单调
    let seq_of = |rtp: &[u8]| u16::from_be_bytes([rtp[2], rtp[3]]);
    assert!(seq_of(&frames[0].1) > seq_of(idr_rtp), "seq 随包推进");
}

// ============================================================
// 3. ingest 便捷鉴权：无签名/坏签名 403，合法签名过闸
// ============================================================
#[tokio::test]
async fn ingest_auth_gates_announce() {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = RtspServer::new(&addr);
    server
        .configure(|cfg| {
            cfg.require_publish_auth = true;
            cfg.auth_secret = Some("s3cret".to_string());
        })
        .expect("configure");
    tokio::spawn(async move { server.serve().await });
    let url = format!("rtsp://{addr}");
    let base = addr.clone();

    // 无 auth 参数 → 403
    let mut cam = connect_with_retry(&base).await;
    let mut cam_buf = Vec::new();
    send_request(
        &mut cam,
        &format!("ANNOUNCE {url}/live/sec RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n"),
        &ingest_sdp(),
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 403"), "无签名应 403: {resp}");
    cam.shutdown().await.ok();

    // 坏签名 → 403
    let mut cam = connect_with_retry(&base).await;
    let mut cam_buf = Vec::new();
    send_request(
        &mut cam,
        &format!("ANNOUNCE {url}/live/sec?auth=deadbeef:forge RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n"),
        &ingest_sdp(),
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 403"), "坏签名应 403: {resp}");
    cam.shutdown().await.ok();

    // 合法 URL 签名 → 200（信令可走完）
    let auth = sign_url("s3cret", "live/sec", Duration::from_secs(60), None);
    let mut cam = connect_with_retry(&base).await;
    let mut cam_buf = Vec::new();
    send_request(
        &mut cam,
        &format!("ANNOUNCE {url}/live/sec?{auth} RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n"),
        &ingest_sdp(),
    )
    .await;
    let resp = read_response(&mut cam_buf, &mut cam).await;
    assert!(resp.starts_with("RTSP/1.0 200"), "合法签名应 200: {resp}");
    let infos = streams_of("live/sec").await;
    assert_eq!(infos.len(), 1, "鉴权通过后应进入发布态");
    assert!(infos[0].publishing);
}

// ============================================================
// 4. DESCRIBE 不存在的流 → 404
// ============================================================
#[tokio::test]
async fn describe_missing_stream_404() {
    let url = start_server().await;
    let base = url.trim_start_matches("rtsp://").to_string();
    let mut player = connect_with_retry(&base).await;
    let mut rbuf = Vec::new();
    send_request(
        &mut player,
        &format!("DESCRIBE {url}/live/none RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n"),
        "",
    )
    .await;
    let resp = read_response(&mut rbuf, &mut player).await;
    assert!(resp.starts_with("RTSP/1.0 404"), "不存在的流应 404: {resp}");
}
