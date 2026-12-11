//! RTSP 拉流代理（media::rtsp_pull）集成测试：本地 tokio TCP 假 RTSP
//! server（手写 DESCRIBE/SETUP/PLAY 应答 + interleaved `$` 帧）验证——
//!
//! - 信令往返：puller 的 DESCRIBE/SETUP/PLAY 应答被正确解析（进入
//!   playing 状态，进程总线侧 rtsp 协议发布中）；
//! - interleaved RTP → 总线：单 NAL IDR 与 FU-A 分片重组为 Annex B
//!   MediaPacket（keyframe 标记、`00 00 00 01` 起始码、毫秒时间戳首包
//!   归零）；
//! - STAP-A 多 NAL 拆包：聚合包内 IDR + 非 IDR 拆为一帧；
//! - sprop-parameter-sets → avcC（CodecConfig.config 断言）；
//! - 假 server 断开 → 总线侧流 ended；句柄显式 stop 同样 ended。
//!
//! 端口一律 127.0.0.1:24xxx（1024-32767 空隙段，CI 端口守卫要求）。
//! 进程总线为单例：并行用例共用同一总线，流 path 逐用例唯一
//! （"live/rp-*"），流表断言一律按 path 过滤。
#![cfg(feature = "rtsp-pull")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::media::rtsp_pull::{PullState, RtspPuller};
use potato::media::{build_avcc, Codec, MediaProtocol, MediaRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24000);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 SPS（同 test_media_hub 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
/// 常见 PPS
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
/// SPS 的 base64（写进 SDP sprop-parameter-sets）
const SPS_B64: &str = "ZAAfrNlAUAW7AWwGKCBgPFADYBZwAAADAAEAAAMAMg8WLZY=";
/// PPS 的 base64
const PPS_B64: &str = "aOvssiw=";

/// 读一条完整 RTSP 请求（客户端请求无 body：读到 `\r\n\r\n` 为止）
async fn read_request(sock: &mut TcpStream) -> String {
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

/// 手写 200 OK 应答（extra 为逐条 "\r\n" 结尾的头；body 走 Content-Length）
async fn send_ok(sock: &mut TcpStream, cseq: u32, extra: &str, body: &str) {
    let resp = format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}Content-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    sock.write_all(resp.as_bytes()).await.expect("write response");
}

/// DESCRIBE 应答的 SDP（session 级 + 媒体级 control、rtpmap H264/90000、
/// sprop-parameter-sets）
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

/// 信令三步：收 DESCRIBE（校验 Accept）→ 回 SDP；收 SETUP（校验 TCP
/// interleaved 0-1）→ 回 Session + Transport；收 PLAY（校验 Session）
/// → 回 200。返回请求记录（含请求行）供测试断言。
async fn handshake(listener: &TcpListener) -> (TcpStream, Vec<String>) {
    let (mut sock, _) = listener.accept().await.expect("accept puller");
    let mut reqs = Vec::new();

    let req = read_request(&mut sock).await;
    assert!(
        req.starts_with("DESCRIBE rtsp://"),
        "首个请求应为 DESCRIBE: {req}"
    );
    assert!(
        req.contains("Accept: application/sdp"),
        "DESCRIBE 应带 SDP Accept: {req}"
    );
    assert!(req.contains("RTSP/1.0"), "客户端应说 RTSP/1.0: {req}");
    reqs.push(req);
    send_ok(&mut sock, 1, "Content-Type: application/sdp\r\n", &sdp_body()).await;

    let req = read_request(&mut sock).await;
    assert!(req.starts_with("SETUP rtsp://"), "第二请求应为 SETUP: {req}");
    assert!(
        req.contains("trackID=1"),
        "SETUP 应使用相对 control 解析出的 URL: {}",
        req.lines().next().unwrap_or_default()
    );
    assert!(
        req.contains("RTP/AVP/TCP;interleaved=0-1"),
        "SETUP 应请求 TCP interleaved: {req}"
    );
    reqs.push(req);
    send_ok(
        &mut sock,
        2,
        "Session: 6789;timeout=60\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n",
        "",
    )
    .await;

    let req = read_request(&mut sock).await;
    assert!(req.starts_with("PLAY rtsp://"), "第三请求应为 PLAY: {req}");
    assert!(
        req.contains("Session: 6789"),
        "PLAY 应携带 SETUP 协商的 session id: {req}"
    );
    reqs.push(req);
    send_ok(&mut sock, 3, "", "").await;

    (sock, reqs)
}

/// 服务端挂读保持连接（客户端退出后 read 归零自然收尾）
async fn hold_open(sock: &mut TcpStream) {
    let mut buf = [0u8; 512];
    loop {
        match sock.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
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

/// STAP-A 聚合包：size(2B BE) 前缀多 NAL
fn stap_a(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![0x78u8];
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// 起 puller（默认空鉴权参数；path 各用例唯一——进程总线单例，并行
/// 用例共用同一总线）
async fn start_puller(path: &str, port: u16) -> RtspPuller {
    let url = format!("rtsp://127.0.0.1:{port}/live");
    RtspPuller::start(&url, path, HashMap::new())
        .await
        .expect("start puller")
}

/// 流表断言取样：进程总线流表含并行用例的流，一律按 path 过滤
async fn streams_of(path: &str) -> Vec<potato::media::StreamInfo> {
    potato::media::streams()
        .await
        .into_iter()
        .filter(|i| i.path == path)
        .collect()
}

// ============================================================
// 1. 信令往返：DESCRIBE/SETUP/PLAY 应答被解析，进入 playing
// ============================================================
#[tokio::test]
async fn signal_roundtrip_reaches_playing() {
    let port = get_test_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let server = tokio::spawn(async move {
        let (mut sock, reqs) = handshake(&listener).await;
        hold_open(&mut sock).await;
        reqs
    });

    let puller = start_puller("live/rp-a", port).await;
    assert!(
        puller.wait_playing(Duration::from_secs(5)).await,
        "信令三步应让 puller 进入 playing"
    );
    assert_eq!(puller.state(), PullState::Playing);
    // 总线侧：rtsp 协议发布中
    let mut infos = streams_of("live/rp-a").await;
    assert_eq!(infos.len(), 1, "总线流表应有该流");
    let info = infos.remove(0);
    assert!(info.publishing);
    assert_eq!(info.protocol, "rtsp");

    puller.stop();
    let reqs = server.await.expect("server task");
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs[0].starts_with(&format!("DESCRIBE rtsp://127.0.0.1:{port}/live")),
        "DESCRIBE 目标流 URL: {}",
        reqs[0].lines().next().unwrap_or_default()
    );
    assert!(
        reqs[2].starts_with(&format!("PLAY rtsp://127.0.0.1:{port}/live")),
        "PLAY 目标流 URL: {}",
        reqs[2].lines().next().unwrap_or_default()
    );
}

// ============================================================
// 2. interleaved RTP → hub：单 NAL IDR + FU-A 分片重组 + sprop → avcC
// ============================================================
#[tokio::test]
async fn interleaved_rtp_feeds_hub() {
    let port = get_test_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    // FU-A 分片的大 IDR NAL（帧二）
    let mut big_nal = vec![0x65u8];
    big_nal.extend((0..600usize).map(|i| (i % 251) as u8));
    let frags = fu_a_fragments(&big_nal, 200);
    let server = tokio::spawn(async move {
        let (mut sock, _) = handshake(&listener).await;
        if go_rx.await.is_err() {
            return;
        }
        // 帧一：单 NAL IDR，ts=90000（首包 base 归零 → 0ms）
        let idr = [0x65u8, 0x11, 0x22];
        sock.write_all(&interleave(0, &rtp_packet(1, 90_000, &idr)))
            .await
            .expect("write idr frame");
        // 帧二：FU-A 分片，ts=91800 → (91800-90000)/90 = 20ms
        for (i, frag) in frags.iter().enumerate() {
            sock.write_all(&interleave(0, &rtp_packet(2 + i as u16, 91_800, frag)))
                .await
                .expect("write fu-a fragment");
        }
        hold_open(&mut sock).await;
    });

    let puller = start_puller("live/rp-b", port).await;
    assert!(puller.wait_playing(Duration::from_secs(5)).await);
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rp-b", MediaProtocol::Rtsp))
        .await
        .expect("subscribe");
    let _ = go_tx.send(());
    let _ = sub.wait_tracks(Duration::from_secs(5)).await;

    // 帧一：单 NAL IDR → keyframe、起始码、0ms（首包归零）
    let p1 = sub.recv().await.expect("first frame");
    assert!(p1.keyframe, "IDR 应标 keyframe");
    assert_eq!(p1.timestamp_ms, 0, "首包时间戳归零");
    assert_eq!(
        p1.payload,
        vec![0, 0, 0, 1, 0x65, 0x11, 0x22],
        "单 NAL 前置 Annex B 起始码"
    );
    // 帧二：FU-A 重组 → 完整 NAL、20ms
    let p2 = sub.recv().await.expect("second frame");
    assert!(p2.keyframe, "FU-A 重组的 IDR 应标 keyframe");
    assert_eq!(p2.timestamp_ms, 20, "RTP 90kHz ÷ 90 折毫秒");
    let mut expect = vec![0, 0, 0, 1];
    expect.extend_from_slice(&big_nal);
    assert_eq!(p2.payload, expect, "FU-A 重组出完整 NAL");

    // sprop-parameter-sets → avcC（CodecConfig.config）
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 1, "应注册一个视频轨");
    assert_eq!(tracks[0].codec, Codec::H264);
    assert_eq!(tracks[0].config, build_avcc(SPS, PPS), "avcC 字节");

    puller.stop();
    server.await.expect("server task");
}

// ============================================================
// 3. STAP-A 多 NAL 拆包：一个聚合包 → 一个 hub 帧（两 NAL）
// ============================================================
#[tokio::test]
async fn stap_a_multi_nal_split() {
    let port = get_test_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut sock, _) = handshake(&listener).await;
        if go_rx.await.is_err() {
            return;
        }
        // STAP-A：IDR + 非 IDR，ts=45_000（首包 → 0ms）
        let idr = [0x65u8, 0x01, 0x02];
        let non_idr = [0x41u8, 0x03];
        let payload = stap_a(&[&idr, &non_idr]);
        sock.write_all(&interleave(0, &rtp_packet(1, 45_000, &payload)))
            .await
            .expect("write stap-a");
        hold_open(&mut sock).await;
    });

    let puller = start_puller("live/rp-c", port).await;
    assert!(puller.wait_playing(Duration::from_secs(5)).await);
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rp-c", MediaProtocol::Rtsp))
        .await
        .expect("subscribe");
    let _ = go_tx.send(());
    let _ = sub.wait_tracks(Duration::from_secs(5)).await;

    let p = sub.recv().await.expect("stap-a frame");
    assert!(p.keyframe, "STAP-A 含 IDR → keyframe");
    assert_eq!(p.timestamp_ms, 0);
    assert_eq!(
        p.payload,
        vec![0, 0, 0, 1, 0x65, 0x01, 0x02, 0, 0, 0, 1, 0x41, 0x03],
        "STAP-A 拆包为起始码分隔的多 NAL"
    );
    // 聚合包只产出一帧：短暂等待无后续包
    let extra = tokio::time::timeout(Duration::from_millis(300), sub.recv()).await;
    assert!(extra.is_err(), "STAP-A 不应产出第二帧");

    puller.stop();
    server.await.expect("server task");
}

// ============================================================
// 4. 假 server 断开 → hub 侧流 ended（订阅者 recv None）
// ============================================================
#[tokio::test]
async fn server_disconnect_ends_stream() {
    let port = get_test_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let _server = tokio::spawn(async move {
        let (mut sock, _) = handshake(&listener).await;
        if go_rx.await.is_err() {
            return;
        }
        // 发一帧后立刻断开
        let idr = [0x65u8, 0xAA];
        sock.write_all(&interleave(0, &rtp_packet(1, 90_000, &idr)))
            .await
            .expect("write frame");
        drop(sock);
    });

    let puller = start_puller("live/rp-d", port).await;
    assert!(puller.wait_playing(Duration::from_secs(5)).await);
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rp-d", MediaProtocol::Rtsp))
        .await
        .expect("subscribe");
    let _ = go_tx.send(());

    // 帧先到
    let p = sub.recv().await.expect("frame before disconnect");
    assert!(p.keyframe);
    // 断开后：订阅者通道关闭（流 ended）
    let ended = tokio::time::timeout(Duration::from_secs(5), sub.recv()).await;
    assert!(ended.is_ok(), "断开后 recv 应及时返回");
    assert!(ended.unwrap().is_none(), "发布者结束 → recv None");
    assert_eq!(puller.state(), PullState::Ended, "状态应置 Ended");
}

// ============================================================
// 5. 句柄显式 stop → hub 侧流 ended
// ============================================================
#[tokio::test]
async fn explicit_stop_ends_stream() {
    let port = get_test_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let server = tokio::spawn(async move {
        let (mut sock, _) = handshake(&listener).await;
        hold_open(&mut sock).await;
    });

    let puller = start_puller("live/rp-e", port).await;
    assert!(puller.wait_playing(Duration::from_secs(5)).await);
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rp-e", MediaProtocol::Rtsp))
        .await
        .expect("subscribe");
    puller.stop();
    let ended = tokio::time::timeout(Duration::from_secs(5), sub.recv()).await;
    assert!(ended.is_ok(), "stop 后 recv 应及时返回");
    assert!(ended.unwrap().is_none(), "显式 stop → 流 ended");
    server.await.expect("server task");
}
