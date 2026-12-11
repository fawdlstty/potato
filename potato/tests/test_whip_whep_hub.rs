#![cfg(all(feature = "std", feature = "webrtc", feature = "media"))]
//! WHIP/WHEP hub 形态集成测试（video.md 4.2/6.4 节桥接口径）。
//!
//! 覆盖三块：
//! 1. **WHIP → 总线**（真 WebRTC loopback）：rtc 客户端 PC 持本地 H264
//!    TrackLocalStaticRTP 推预录 RTP 帧（STAP-A 参数集 + 数据帧），经
//!    `WhipClient` POST 到 potato 服务器的 hub 形态端点；测试侧直接
//!    `media::subscribe` 断言收到关键帧 MediaPacket（Annex B / keyframe /
//!    avcC 参数集）。
//! 2. **总线 → WHEP**（真 WebRTC loopback）：`potato::push` 直接注入包，
//!    `WhepClient` 拉流，客户端 PC on_track 收 RTP 后经 rtc depacketizer
//!    解回比对（marker/timestamp/payload）。
//! 3. **HTTP 层**：路径语义（{app}/{stream} 201 + Location 形态、单段
//!    400、DELETE 生命周期）、鉴权拒绝 403（publish/play）、AAC-only 流
//!    415（AAC→Opus 不转码拍板口径）、legacy room 形态回归不变。
//!
//! ICE host candidate 环回（双 PC 均监听 127.0.0.1/0.0.0.0:0）依赖本机
//! UDP 可用；受管沙箱禁 UDP 时跳过协商类断言（同 test_webrtc_features /
//! test_whip_whep 口径）。端口 242xx 段（<32768，CI 端口守卫要求）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use rtc::media_stream::MediaStreamTrack;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packet::Packet as RtpPacket;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp::Header as RtpHeader;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCIceConnectionState, RTCIceGatheringState, RTCPeerConnectionState,
    RTCSessionDescription,
};

use potato::media::{
    build_avcc, AuthReject, Codec, CodecConfig, MediaPacket, MediaProtocol,
    MediaRequest, TrackKind,
};
use potato::webrtc::{WhipClient, WhepClient};

/// 测试用 SPS（合法 Annex B 形态：0x67 = NRI3 + type7；样例本体同
/// media/packet.rs 测试）
const SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20,
    0x60, 0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03,
    0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
];
/// 测试用 PPS（0x68 = NRI3 + type8）
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

/// 协商等待上限（ICE/DTLS loopback 建连 + 媒体往返，给足余量）
const NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(30);

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24200);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 受管沙箱可能禁 UDP socket；禁用则跳过协商类断言
fn udp_available() -> bool {
    std::net::UdpSocket::bind("127.0.0.1:0").is_ok()
}

// ============================================================
// 基础设施：HTTP 测试服务器 + 极简 HTTP 客户端 + 客户端 PC
// ============================================================

/// 测试服务器句柄：shutdown_tx 必须保活到测试结束（drop 即触发关闭）
struct TestServer {
    addr: String,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

/// 启动 HTTP 服务器并挂载处理器（serve_http 后台运行）
async fn spawn_server<H>(port: u16, mount: H) -> anyhow::Result<TestServer>
where
    H: Fn(&mut potato::PipeContext) + Send + Sync + 'static,
{
    let addr = format!("127.0.0.1:{port}");
    let mut srv = potato::HttpServer::new(addr.clone());
    srv.configure(move |ctx| mount(ctx))?;
    let shutdown = srv.shutdown_signal()?;
    let addr_log = addr.clone();
    tokio::spawn(async move {
        if let Err(e) = srv.serve_http().await {
            eprintln!("[{addr_log}] serve_http error: {e}");
        }
    });
    wait_server_ready(&addr).await?;
    Ok(TestServer {
        addr,
        _shutdown: shutdown,
    })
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
        if tokio::time::timeout(Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// 极简 HTTP/1.1 客户端：发一请求、按 Content-Length 读完整响应
async fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> anyhow::Result<(u16, HashMap<String, String>, Vec<u8>)> {
    let mut stream = TcpStream::connect(addr).await?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: whip.test\r\nConnection: close\r\n");
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(body).await?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = timeout(Duration::from_secs(10), stream.read(&mut chunk)).await??;
        if n == 0 {
            anyhow::bail!("connection closed before response header completed");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("bad status line: {status_line}"))?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body_buf = buf[header_end..].to_vec();
    while body_buf.len() < content_length {
        let n = timeout(Duration::from_secs(10), stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        body_buf.extend_from_slice(&chunk[..n]);
    }
    body_buf.truncate(content_length);
    Ok((status, headers, body_buf))
}

/// 客户端 PC 事件处理器：候选收集 + ICE 建连 + on_track 包收集
struct ClientPeerHandler {
    gather_complete_tx: tokio::sync::watch::Sender<bool>,
    ice_connected_tx: tokio::sync::watch::Sender<bool>,
    conn_connected_tx: tokio::sync::watch::Sender<bool>,
    collected: Arc<tokio::sync::Mutex<Vec<RtpPacket>>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for ClientPeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.send(true);
        }
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        if matches!(
            state,
            RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
        ) {
            let _ = self.ice_connected_tx.send(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            let _ = self.conn_connected_tx.send(true);
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let collected = self.collected.clone();
        tokio::spawn(async move {
            while let Some(event) = track.poll().await {
                match event {
                    TrackRemoteEvent::OnRtpPacket(pkt) => {
                        collected.lock().await.push(pkt);
                    }
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
        });
    }
}

/// 客户端 PC 会话：收集各 watch 通道
struct ClientPeer {
    peer_connection: Arc<dyn PeerConnection>,
    gather_rx: tokio::sync::watch::Receiver<bool>,
    ice_rx: tokio::sync::watch::Receiver<bool>,
    conn_rx: tokio::sync::watch::Receiver<bool>,
    collected: Arc<tokio::sync::Mutex<Vec<RtpPacket>>>,
}

/// 建客户端 PC（loopback host candidate；media engine 可选自定义）
async fn build_client_peer() -> anyhow::Result<ClientPeer> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let (gather_tx, gather_rx) = tokio::sync::watch::channel(false);
    let (ice_tx, ice_rx) = tokio::sync::watch::channel(false);
    let (conn_tx, conn_rx) = tokio::sync::watch::channel(false);
    let collected = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let handler = Arc::new(ClientPeerHandler {
        gather_complete_tx: gather_tx,
        ice_connected_tx: ice_tx,
        conn_connected_tx: conn_tx,
        collected: collected.clone(),
    });
    let peer_connection: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(handler)
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await?,
    );
    Ok(ClientPeer {
        peer_connection,
        gather_rx,
        ice_rx,
        conn_rx,
        collected,
    })
}

/// 完成本地 offer：create_offer → set_local → 等候选收集
async fn gather_local_offer(peer: &ClientPeer) -> anyhow::Result<String> {
    let offer = peer.peer_connection.create_offer(None).await?;
    peer.peer_connection
        .set_local_description(offer)
        .await?;
    let mut gather_rx = peer.gather_rx.clone();
    if !*gather_rx.borrow_and_update() {
        let _ = timeout(Duration::from_secs(5), gather_rx.changed()).await;
    }
    let desc = peer
        .peer_connection
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("no local description after gather"))?;
    Ok(desc.sdp)
}

/// 应用远端 answer + 等待 ICE 建连
async fn apply_answer_and_wait_connected(
    peer: &ClientPeer,
    answer_sdp: &str,
) -> anyhow::Result<()> {
    let answer = RTCSessionDescription::answer(answer_sdp.to_string())?;
    peer.peer_connection
        .set_remote_description(answer)
        .await?;
    let mut ice_rx = peer.ice_rx.clone();
    timeout(NEGOTIATE_TIMEOUT, async {
        while !*ice_rx.borrow_and_update() {
            ice_rx
                .changed()
                .await
                .map_err(|_| anyhow::anyhow!("ice watch dropped"))?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("ICE connect timeout ({}s)", NEGOTIATE_TIMEOUT.as_secs()))??;
    Ok(())
}

/// 等客户端 PC 完全建连（ICE+DTLS，PC state = Connected）：建连前写出的
/// RTP 会被两端传输层丢弃，媒体推拉必须等此信号
async fn wait_peer_connected(peer: &ClientPeer) -> anyhow::Result<()> {
    let mut conn_rx = peer.conn_rx.clone();
    timeout(NEGOTIATE_TIMEOUT, async {
        while !*conn_rx.borrow_and_update() {
            conn_rx
                .changed()
                .await
                .map_err(|_| anyhow::anyhow!("conn watch dropped"))?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("PC connect timeout ({}s)", NEGOTIATE_TIMEOUT.as_secs()))??;
    Ok(())
}

/// 客户端 H264 发送轨（SSRC 固定便于断言）
fn make_h264_local_track(ssrc: u32) -> TrackLocalStaticRTP {
    let track = MediaStreamTrack::new(
        "test-stream".to_string(),
        "test-video-track".to_string(),
        "test-video".to_string(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: RTCRtpCodec {
                mime_type: "video/H264".to_string(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                        .to_string(),
                rtcp_feedback: Vec::new(),
            },
            ..Default::default()
        }],
    );
    TrackLocalStaticRTP::new(track)
}

/// 手工构造 RTP 包（客户端推流用）
fn make_rtp(seq: u16, timestamp: u32, payload: Vec<u8>) -> RtpPacket {
    RtpPacket {
        header: RtpHeader {
            version: 2,
            marker: true,
            payload_type: 102,
            sequence_number: seq,
            timestamp,
            ssrc: 0x1234_5678,
            ..Default::default()
        },
        payload: Bytes::from(payload),
    }
}

/// Annex B 拼接
fn join_annex_b(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// 按 Annex B 起始码切 NAL（测试内简版）
fn split_annex_b(payload: &[u8]) -> Vec<&[u8]> {
    potato::media::split_annex_b(payload)
}

// ============================================================
// 1. WHIP 推流 → hub 订阅（真 WebRTC loopback）
// ============================================================
#[tokio::test]
async fn whip_publish_reaches_hub_subscriber() -> anyhow::Result<()> {
    if !udp_available() {
        eprintln!("skipping WHIP→hub loopback: UDP sockets are unavailable");
        return Ok(());
    }
    let server = spawn_server(get_test_port(), move |ctx| {
        let whip = potato::webrtc::WhipWhepHandler::with_hub("/whip", true);
        ctx.use_custom_async(move |req| {
            let whip = whip.clone();
            Box::pin(async move { whip.handle_request(req).await })
        });
    })
    .await?;
    let endpoint = format!("http://{}/whip/live/wh-a", server.addr);

    // 客户端 PC：H264 发送轨 + WHIP POST（hub 形态 POST 需 {app}/{stream}）
    let peer = build_client_peer().await?;
    let local_track = Arc::new(make_h264_local_track(0x1234_5678));
    peer.peer_connection
        .add_track(local_track.clone() as Arc<dyn TrackLocal>)
        .await?;
    let offer_sdp = gather_local_offer(&peer).await?;
    let session = WhipClient::new()
        .with_request_timeout(Duration::from_secs(10))
        .publish(&endpoint, &offer_sdp)
        .await?;
    apply_answer_and_wait_connected(&peer, session.answer_sdp()).await?;
    // 等 PC 完全建连（ICE+DTLS）：Connected 前写出的 RTP 会被传输层丢弃
    wait_peer_connected(&peer).await?;

    // 总线侧订阅（WHIP POST 已在 201 前建好 entry，订阅必成；此时 GOP
    // cache 仍空，订阅者进入「等首视频关键帧解锁」语义）
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/wh-a", MediaProtocol::Whep))
        .await
        .expect("bus subscribe ok");

    // 推预录帧：STAP-A(SPS+PPS+IDR) → 非关键帧 → 非关键帧
    // STAP-A：header 0x78 + (len2B + nal)...
    let idr: &[u8] = &[0x65, 0x11, 0x22, 0x33, 0x44];
    let mut stapa = vec![0x78u8];
    for nal in [SPS, PPS, idr] {
        stapa.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        stapa.extend_from_slice(nal);
    }
    local_track.write_rtp(make_rtp(1, 0, stapa)).await?;
    // 数据 NAL ≥3 字节（头 1B + 载荷 ≥2B）：rtc-rtp 对非 AUD 的 ≤2 字节
    // 单 NAL 按 RFC 6184 拒收（ErrShortPacket），真实码流不会出现该形态
    let nal1: &[u8] = &[0x41, 0xAA, 0xAB];
    let nal2: &[u8] = &[0x41, 0xBB, 0xCC];
    local_track.write_rtp(make_rtp(2, 33 * 90, nal1.to_vec())).await?;
    sleep(Duration::from_millis(20)).await;
    local_track.write_rtp(make_rtp(3, 66 * 90, nal2.to_vec())).await?;

    // hub 侧断言：首包 = 关键帧（IDR only，参数集剥离），后续包按序
    let first = timeout(NEGOTIATE_TIMEOUT, sub.recv())
        .await
        .map_err(|_| anyhow::anyhow!("hub subscriber timeout waiting keyframe"))?
        .ok_or_else(|| anyhow::anyhow!("hub subscriber closed before keyframe"))?;
    assert!(first.keyframe, "first packet must be keyframe");
    assert_eq!(
        first.payload,
        join_annex_b(&[idr]),
        "SPS/PPS must be stripped; payload = IDR only"
    );
    assert_eq!(first.timestamp_ms, 0, "首包 base 归零");

    // 轨道元信息：H264 + avcC 参数集
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 1, "one H264 track expected, got {tracks:?}");
    assert_eq!(tracks[0].kind, TrackKind::Video);
    assert_eq!(tracks[0].codec, Codec::H264);
    assert_eq!(tracks[0].config, build_avcc(SPS, PPS), "avcC must match");
    assert_eq!(tracks[0].track_id, first.track_id);

    let second = timeout(Duration::from_secs(10), sub.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("hub subscriber closed before delta 1"))?;
    assert!(!second.keyframe);
    assert_eq!(second.payload, join_annex_b(&[nal1]));
    assert_eq!(second.timestamp_ms, 33);

    let third = timeout(Duration::from_secs(10), sub.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("hub subscriber closed before delta 2"))?;
    assert_eq!(third.payload, join_annex_b(&[nal2]));
    assert_eq!(third.timestamp_ms, 66);

    // WHIP DELETE → Publisher 下线 → 订阅者通道关闭（recv None）
    let resource = session.resource_url().to_string();
    let path = resource
        .split_once(format!("http://{}", server.addr).as_str())
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| resource.clone());
    let (status, _, _) = http_request(&server.addr, "DELETE", &path, None, b"").await?;
    assert_eq!(status, 200, "WHIP DELETE must return 200");
    let drained = timeout(Duration::from_secs(3), sub.recv()).await;
    assert!(
        matches!(drained, Ok(None)),
        "publisher offline must close subscriber channel, got {drained:?}"
    );
    Ok(())
}

// ============================================================
// 2. hub 注入 → WHEP 拉流（真 WebRTC loopback）
// ============================================================
#[tokio::test]
async fn hub_publish_whep_pull_roundtrip() -> anyhow::Result<()> {
    if !udp_available() {
        eprintln!("skipping hub→WHEP loopback: UDP sockets are unavailable");
        return Ok(());
    }
    // 进程总线直接注入：关键帧（单 IDR NAL ≤ MTU，出 1 包）+ 非关键帧
    //（发布句柄绑定量保活到用例结束，维持 entry 在位）
    let publisher = potato::push(&MediaRequest::publish("live/hp-b", MediaProtocol::Rtmp))
        .await
        .expect("bus publish ok");
    let track_id = publisher
        .add_track(CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: build_avcc(SPS, PPS),
        })
        .await;
    let idr: &[u8] = &[0x65, 0xDE, 0xAD, 0xBE, 0xEF];
    // 数据 NAL ≥3 字节（同 whip_publish_reaches_hub_subscriber 内说明）
    let nal2: &[u8] = &[0x41, 0x77, 0x88];
    publisher
        .send(MediaPacket {
            track_id,
            timestamp_ms: 40,
            keyframe: true,
            payload: join_annex_b(&[idr]),
        })
        .await;
    publisher
        .send(MediaPacket {
            track_id,
            timestamp_ms: 73,
            keyframe: false,
            payload: join_annex_b(&[nal2]),
        })
        .await;

    let server = spawn_server(get_test_port(), move |ctx| {
        let whep = potato::webrtc::WhipWhepHandler::with_hub("/whep", false);
        ctx.use_custom_async(move |req| {
            let whep = whep.clone();
            Box::pin(async move { whep.handle_request(req).await })
        });
    })
    .await?;
    let endpoint = format!("http://{}/whep/live/hp-b", server.addr);

    // 客户端 PC：recvonly video transceiver + WHEP POST（hub 形态 POST
    // 需 {app}/{stream}；GOP cache 在订阅时灌入，服务端泵等建连后才下发）
    let peer = build_client_peer().await?;
    peer.peer_connection
        .add_transceiver_from_kind(RtpCodecKind::Video, None)
        .await?;
    let offer_sdp = gather_local_offer(&peer).await?;
    let session = WhepClient::new()
        .with_request_timeout(Duration::from_secs(10))
        .subscribe(&endpoint, &offer_sdp)
        .await?;
    apply_answer_and_wait_connected(&peer, session.answer_sdp()).await?;
    wait_peer_connected(&peer).await?;

    // GOP cache replay：订阅即从关键帧起（hub 在 WHEP POST 时灌缓存），
    // 客户端 PC 应收到 2 个 RTP 包（关键帧 + 非关键帧）
    timeout(NEGOTIATE_TIMEOUT, async {
        loop {
            let n = peer.collected.lock().await.len();
            if n >= 2 {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("client PC did not receive 2 RTP packets in time"))?;

    let packets = peer.collected.lock().await.clone();
    assert_eq!(packets.len(), 2, "expected exactly 2 RTP packets");
    // 包 1：关键帧（单 NAL ≤ MTU 直传），marker=true，ts=40*90
    let p1 = &packets[0];
    assert_eq!(p1.header.version, 2);
    assert!(p1.header.marker, "video frame end must set marker");
    assert_eq!(p1.header.timestamp, 40 * 90, "timestamp = ms × 90");
    assert!(p1.header.ssrc != 0, "ssrc must be non-zero");
    // 经 rtc depacketizer 解回：payload == 原 IDR NAL
    let mut depacketizer = H264Packet::default();
    let annexb = depacketizer
        .depacketize(&p1.payload)
        .expect("client depacketize");
    assert_eq!(annexb.as_ref(), join_annex_b(&[idr]).as_slice());
    // 包 2：非关键帧
    let p2 = &packets[1];
    assert_eq!(p2.header.timestamp, 73 * 90);
    let mut depacketizer = H264Packet::default();
    let annexb = depacketizer
        .depacketize(&p2.payload)
        .expect("client depacketize 2");
    assert_eq!(annexb.as_ref(), join_annex_b(&[nal2]).as_slice());

    // WHEP DELETE → 服务端会话清理
    let resource = session.resource_url().to_string();
    let path = resource
        .split_once(format!("http://{}", server.addr).as_str())
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_else(|| resource.clone());
    let (status, _, _) = http_request(&server.addr, "DELETE", &path, None, b"").await?;
    assert_eq!(status, 200, "WHEP DELETE must return 200");
    Ok(())
}

// ============================================================
// 3. HTTP 层语义（无需 WebRTC 媒体面）
// ============================================================
#[tokio::test]
async fn hub_http_semantics() -> anyhow::Result<()> {
    // offer 用 webrtc crate 造（带 data channel 的最小合法 offer）
    let offer = make_minimal_offer_sdp().await?;

    // 3a. hub 形态路径语义 + 生命周期
    let server = spawn_server(get_test_port(), move |ctx| {
        let whip = potato::webrtc::WhipWhepHandler::with_hub("/whip", true);
        ctx.use_custom_async(move |req| {
            let whip = whip.clone();
            Box::pin(async move { whip.handle_request(req).await })
        });
    })
    .await?;

    // POST {mount}/{app}/{stream} → 201 + Location {mount}/{app}/{stream}/{id}
    let (status, headers, body) =
        http_request(&server.addr, "POST", "/whip/app1/s1", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 201, "hub WHIP POST must 201, body: {body:?}");
    let location = headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Location header missing"))?;
    assert!(
        location.starts_with("/whip/app1/s1/"),
        "Location must be {{mount}}/{{app}}/{{stream}}/{{id}}: {location}"
    );
    let session_id = location.trim_start_matches("/whip/app1/s1/").to_string();
    assert!(!session_id.is_empty());
    assert!(String::from_utf8_lossy(&body).starts_with("v=0"), "answer is SDP");

    // DELETE {mount}/{app}/{stream}/{session_id} → 200；重复 → 404
    let (status, _, _) =
        http_request(&server.addr, "DELETE", &location, None, b"").await?;
    assert_eq!(status, 200);
    let (status, _, _) =
        http_request(&server.addr, "DELETE", &location, None, b"").await?;
    assert_eq!(status, 404);

    // 单段 path（无流名）→ 400 "path must be {app}/{stream}"
    let (status, _, body) =
        http_request(&server.addr, "POST", "/whip/single", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 400);
    assert!(String::from_utf8_lossy(&body).contains("path must be {app}/{stream}"));

    // POST {mount}（空 path）→ 400
    let (status, _, _) =
        http_request(&server.addr, "POST", "/whip", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 400);

    // DELETE 少于 3 段 → 404
    let (status, _, _) =
        http_request(&server.addr, "DELETE", "/whip/app1", None, b"").await?;
    assert_eq!(status, 404);

    // 前缀相似路径不误吞（回落普通路由 404）
    let (status, _, _) =
        http_request(&server.addr, "GET", "/whipabc", None, b"").await?;
    assert_eq!(status, 404);

    // 3b. publish_auth 拒绝 → WHIP POST 403（带原因）：流级 publish_auth
    // 随发布请求标注、存续到总线 entry；WHIP 复推同 path 时本次请求未
    // 标注 → hub 沿用存量钩子裁决（发布句柄保活维持 entry 在位）。
    // 钩子只拒 Whip 协议请求：引导发布（Rtmp）需放行才能建 entry
    let mut pre_reject = MediaRequest::publish("app/s", MediaProtocol::Rtmp);
    pre_reject.publish_auth = Some(potato::media::auth_hook(
        |req: MediaRequest| async move {
            if req.protocol == MediaProtocol::Whip {
                Err(AuthReject::forbidden("reject publish: not allowed"))
            } else {
                Ok(())
            }
        },
    ));
    let _pre_pub = potato::push(&pre_reject).await.expect("pre publish ok");
    let server_b = spawn_server(get_test_port(), move |ctx| {
        let whip = potato::webrtc::WhipWhepHandler::with_hub("/whip", true);
        ctx.use_custom_async(move |req| {
            let whip = whip.clone();
            Box::pin(async move { whip.handle_request(req).await })
        });
    })
    .await?;
    let (status, _, body) =
        http_request(&server_b.addr, "POST", "/whip/app/s", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 403, "publish_auth reject must 403");
    assert!(
        String::from_utf8_lossy(&body).contains("reject publish"),
        "reason must be in body: {body:?}"
    );

    // 3c. play_auth 拒绝 → WHEP POST 403：流级 play_auth 随发布请求存续，
    // 订阅先取 entry 再跑存量钩子——先编程式发布保证流在位（发布句柄
    // 保活到用例结束）
    let mut pre_play = MediaRequest::publish("live/x", MediaProtocol::Rtmp);
    pre_play.play_auth = Some(potato::media::auth_hook(
        |_req: MediaRequest| async move {
            Err(AuthReject::forbidden("reject play"))
        },
    ));
    let _pub_h = potato::push(&pre_play).await.expect("publish ok");
    let server_c = spawn_server(get_test_port(), move |ctx| {
        let whep = potato::webrtc::WhipWhepHandler::with_hub("/whep", false);
        ctx.use_custom_async(move |req| {
            let whep = whep.clone();
            Box::pin(async move { whep.handle_request(req).await })
        });
    })
    .await?;
    let (status, _, _) =
        http_request(&server_c.addr, "POST", "/whep/live/x", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 403, "play_auth reject must 403");

    // 3d. AAC-only 流 → WHEP 415（AAC→Opus 不转码拍板口径）
    let aac_pub = potato::push(&MediaRequest::publish("live/aac", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let at = aac_pub
        .add_track(CodecConfig {
            kind: TrackKind::Audio,
            codec: Codec::Aac,
            config: vec![0x12, 0x10], // AudioSpecificConfig 样例
        })
        .await;
    aac_pub
        .send(MediaPacket {
            track_id: at,
            timestamp_ms: 0,
            keyframe: false,
            payload: vec![0x21, 0x10, 0x00],
        })
        .await;
    let server_d = spawn_server(get_test_port(), move |ctx| {
        let whep = potato::webrtc::WhipWhepHandler::with_hub("/whep", false);
        ctx.use_custom_async(move |req| {
            let whep = whep.clone();
            Box::pin(async move { whep.handle_request(req).await })
        });
    })
    .await?;
    let (status, _, body) =
        http_request(&server_d.addr, "POST", "/whep/live/aac", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 415, "audio-only AAC stream must 415");
    let body_text = String::from_utf8_lossy(&body).to_string();
    assert!(
        body_text.contains("AAC is not transcoded"),
        "415 body must cite the no-transcode policy: {body_text}"
    );

    // 3e. legacy room 形态回归：new(publish) 的 POST {mount} 语义不变
    let server_e = spawn_server(get_test_port(), move |ctx| {
        let whip = potato::webrtc::WhipWhepHandler::new(true);
        ctx.use_custom_async(move |req| {
            let whip = whip.clone();
            Box::pin(async move { whip.handle_request(req).await })
        });
    })
    .await?;
    let (status, headers, _) =
        http_request(&server_e.addr, "POST", "/whip", Some("application/sdp"), offer.as_bytes())
            .await?;
    assert_eq!(status, 201, "room-shape WHIP POST must still 201");
    let location = headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("room-shape Location missing"))?;
    assert!(
        location.starts_with("/whip/") && location.split('/').count() == 3,
        "room-shape Location must be {{mount}}/{{session_id}}: {location}"
    );
    Ok(())
}

/// 用 webrtc crate 造带候选的最小合法 offer（模拟 WHIP/WHEP 客户端）
async fn make_minimal_offer_sdp() -> anyhow::Result<String> {
    struct GatherHandler {
        tx: tokio::sync::watch::Sender<bool>,
    }
    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for GatherHandler {
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            if state == RTCIceGatheringState::Complete {
                let _ = self.tx.send(true);
            }
        }
    }
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    let peer_connection: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(Arc::new(GatherHandler { tx }))
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await?,
    );
    peer_connection.create_data_channel("test", None).await?;
    let offer = peer_connection.create_offer(None).await?;
    peer_connection.set_local_description(offer).await?;
    if !*rx.borrow_and_update() {
        let _ = timeout(Duration::from_secs(5), rx.changed()).await;
    }
    let desc = peer_connection
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("no local description"))?;
    Ok(desc.sdp)
}

/// 静态引用守卫：保证 split_annex_b 助手被使用（避免 lint 报未用导入）
#[test]
fn helpers_compile() {
    let nals = split_annex_b(&[0, 0, 0, 1, 0x65, 1]);
    assert_eq!(nals.len(), 1);
}
