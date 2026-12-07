#![cfg(all(feature = "std", feature = "webrtc"))]
//! WHIP/WHEP HTTP 信令端点回归测试
//!
//! 覆盖：POST 非法 body → 400/406；真 SDP offer（webrtc crate 造）→
//! 201 + application/sdp answer + Location 头；DELETE 已知 id → 200、
//! 未知 id → 404；session_count 增减；路径不匹配 → None（普通 404 路由）。
//! WHIP 推流会话与 WHEP 拉流会话经共享房间衔接：WHEP answer 中出现
//! `a=ssrc` 行（forward_track 注入的转发轨道）证明接流成功。
//!
//! 非 trickle 说明：answer 内嵌全部 ICE 候选（断言 `a=candidate:` 行），
//! 服务端不实现 PATCH trickle 扩展（PATCH → 405）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCIceGatheringState,
};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(22500);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 受管沙箱可能禁 UDP socket；禁用则跳过协商类断言（同 test_webrtc_features）
fn udp_available() -> bool {
    std::net::UdpSocket::bind("127.0.0.1:0").is_ok()
}

/// 启动挂载 WHIP + WHEP 端点的服务
///
/// 返回 (addr, whip, whep, shutdown_tx)：shutdown_tx 必须保活到测试结束
/// （Sender 被 drop 会立即触发服务关闭，见 server::finish_serve 的 select）。
async fn start_server() -> anyhow::Result<(
    String,
    std::sync::Arc<potato::webrtc::WhipWhepHandler>,
    std::sync::Arc<potato::webrtc::WhipWhepHandler>,
    tokio::sync::oneshot::Sender<()>,
)> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let whip = potato::webrtc::WhipWhepHandler::new(true);
    let whep = potato::webrtc::WhipWhepHandler::new(false);

    let mut srv = potato::HttpServer::new(addr.clone());
    {
        let whip = whip.clone();
        let whep = whep.clone();
        srv.configure(move |ctx| {
            let whip = whip.clone();
            ctx.use_custom_async(move |req| {
                let whip = whip.clone();
                Box::pin(async move { whip.handle_request(req).await })
            });
            let whep = whep.clone();
            ctx.use_custom_async(move |req| {
                let whep = whep.clone();
                Box::pin(async move { whep.handle_request(req).await })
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
    Ok((addr, whip, whep, shutdown_tx))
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
    // 头部边界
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

struct TestPeerHandler {
    gather_complete_tx: tokio::sync::watch::Sender<bool>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for TestPeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.send(true);
        }
    }
}

/// 用 webrtc crate 造一个带候选的完整 offer 文本（模拟真 WHIP/WHEP 客户端）
///
/// `with_video_recvonly = true` 时附加 video recvonly 收发器（模拟 WHEP 拉流端），
/// 否则建 data channel（模拟 WHIP 推流端）。
async fn make_offer_sdp(with_video_recvonly: bool) -> anyhow::Result<String> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let (gather_tx, mut gather_rx) = tokio::sync::watch::channel(false);
    let peer_connection: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
        PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(std::sync::Arc::new(TestPeerHandler {
                gather_complete_tx: gather_tx,
            }))
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await?,
    );

    if with_video_recvonly {
        peer_connection
            .add_transceiver_from_kind(RtpCodecKind::Video, None)
            .await?;
    } else {
        peer_connection.create_data_channel("whip-test", None).await?;
    }

    let offer = peer_connection.create_offer(None).await?;
    peer_connection.set_local_description(offer).await?;
    if !*gather_rx.borrow_and_update() {
        let _ = tokio::time::timeout(Duration::from_secs(5), gather_rx.changed()).await;
    }
    let desc = peer_connection
        .local_description()
        .await
        .ok_or_else(|| anyhow::anyhow!("no local description after gather"))?;
    Ok(desc.sdp)
}

/// WHIP/WHEP 主链路：POST 合法 offer → 201（answer SDP / Location /
/// Content-Type / 候选内嵌）；session_count 增减；DELETE 200 → 404。
/// WHIP 推流在位时 WHEP answer 带 a=ssrc（共享房间接流）。
#[tokio::test]
async fn whip_whep_full_flow() -> anyhow::Result<()> {
    if !udp_available() {
        eprintln!("skipping WHIP/WHEP flow: UDP sockets are unavailable");
        return Ok(());
    }
    let (addr, whip, whep, _shutdown) = start_server().await?;
    assert_eq!(whip.session_count(), 0);
    assert_eq!(whep.session_count(), 0);

    // ---- WHIP：推流端点 ----
    let offer = make_offer_sdp(false).await?;
    assert!(offer.contains("m=application"), "offer must carry data channel");
    let (status, headers, body) =
        http_request(&addr, "POST", "/whip", Some("application/sdp"), offer.as_bytes()).await?;
    assert_eq!(status, 201, "WHIP POST must return 201, got: {status} {body:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/sdp"),
        "answer content-type must be application/sdp"
    );
    let location = headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("201 response must carry Location header"))?;
    assert!(
        location.starts_with("/whip/"),
        "Location must be under mount: {location}"
    );
    let session_id = location.trim_start_matches("/whip/").to_string();
    assert!(!session_id.is_empty());
    let answer = String::from_utf8(body)?;
    assert!(answer.starts_with("v=0"), "answer must be SDP text");
    assert!(answer.contains("m=application"), "answer must echo media section");
    // 非 trickle：answer 内嵌全部 ICE 候选
    assert!(
        answer.contains("a=candidate:"),
        "answer must embed ICE candidates (non-trickle)"
    );
    assert_eq!(whip.session_count(), 1, "session_count must grow after POST");

    // ---- WHEP：无发布者时也 201（空媒体 answer） ----
    let whep_offer = make_offer_sdp(true).await?;
    let (status, headers, body) = http_request(
        &addr,
        "POST",
        "/whep",
        Some("application/sdp"),
        whep_offer.as_bytes(),
    )
    .await?;
    assert_eq!(status, 201, "WHEP POST (no publisher) must still return 201");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/sdp")
    );
    let whep_answer = String::from_utf8(body)?;
    assert!(whep_answer.contains("m=video"), "WHEP answer must carry video section");
    let whep_location = headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("WHEP 201 must carry Location header"))?;
    let whep_session_id = whep_location.trim_start_matches("/whep/").to_string();
    assert!(!whep_session_id.is_empty());
    assert_eq!(whep.session_count(), 1, "WHEP session_count must grow after POST");

    // ---- 房间衔接：发布者推流后，新建 WHEP 会话的 answer 接到转发轨道 ----
    // WHIP 会话的 PeerConnection 尚未真正连接（无对端连通），转发器已在位、
    // publishing=true 已满足 forward_track 前置条件，answer 即含注入轨道 ssrc。
    let whep_offer2 = make_offer_sdp(true).await?;
    let (status, headers2, body) = http_request(
        &addr,
        "POST",
        "/whep",
        Some("application/sdp"),
        whep_offer2.as_bytes(),
    )
    .await?;
    assert_eq!(status, 201, "WHEP POST (with publisher) must return 201");
    let whep_answer2 = String::from_utf8(body)?;
    assert!(
        whep_answer2.contains("a=ssrc:"),
        "WHEP answer with live publisher must carry forwarded track ssrc\n{whep_answer2}"
    );
    assert_eq!(whep.session_count(), 2);
    let second_whep_location = headers2
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("WHEP 201 must carry Location header"))?;

    // ---- DELETE：已知 id → 200；重复 DELETE → 404 ----
    let (status, _, _) =
        http_request(&addr, "DELETE", &format!("/whip/{session_id}"), None, b"").await?;
    assert_eq!(status, 200, "DELETE known session must return 200");
    assert_eq!(whip.session_count(), 0, "session_count must drop after DELETE");
    let (status, _, _) =
        http_request(&addr, "DELETE", &format!("/whip/{session_id}"), None, b"").await?;
    assert_eq!(status, 404, "DELETE unknown session must return 404");

    let (status, _, _) = http_request(&addr, "DELETE", &whep_location, None, b"").await?;
    assert_eq!(status, 200, "DELETE WHEP session must return 200");
    assert_eq!(whep.session_count(), 1);

    // 清理剩余会话，避免共享房间跨测试残留发布者
    let (status, _, _) = http_request(&addr, "DELETE", &second_whep_location, None, b"").await?;
    assert_eq!(status, 200);
    assert_eq!(whep.session_count(), 0);
    Ok(())
}

/// 非法请求：垃圾 body → 400；非 application/sdp 的 Content-Type → 406
#[tokio::test]
async fn invalid_ingest_rejected() -> anyhow::Result<()> {
    if !udp_available() {
        eprintln!("skipping invalid ingest: UDP sockets are unavailable");
        return Ok(());
    }
    let (addr, whip, _whep, _shutdown) = start_server().await?;

    // 垃圾 SDP body（合法 content-type）→ 400
    let (status, _, _) = http_request(
        &addr,
        "POST",
        "/whip",
        Some("application/sdp"),
        b"this is not an sdp",
    )
    .await?;
    assert_eq!(status, 400, "garbage SDP body must be 400");

    // 空 body → 400
    let (status, _, _) =
        http_request(&addr, "POST", "/whip", Some("application/sdp"), b"").await?;
    assert_eq!(status, 400, "empty SDP body must be 400");

    // JSON content-type → 406
    let (status, _, _) = http_request(
        &addr,
        "POST",
        "/whip",
        Some("application/json"),
        br#"{"sdp":"v=0"}"#,
    )
    .await?;
    assert_eq!(status, 406, "non-SDP content-type must be 406");

    // 缺失 Content-Type → 406
    let (status, _, _) =
        http_request(&addr, "POST", "/whip", None, b"v=0\r\n").await?;
    assert_eq!(status, 406, "missing content-type must be 406");

    assert_eq!(whip.session_count(), 0, "failed ingests must not create sessions");
    Ok(())
}

/// 路径语义：挂载外路径 → None（普通 404 路由）；挂载内未知方法 → 405；
/// PATCH（trickle）→ 405；OPTIONS → 200；同前缀相似路径不误吞。
#[tokio::test]
async fn path_and_method_semantics() -> anyhow::Result<()> {
    let (addr, _whip, _whep, _shutdown) = start_server().await?;

    // 多段路径不匹配挂载 → 处理器返回 None → 普通 404 路由
    let (status, _, _) =
        http_request(&addr, "POST", "/whip/a/b", Some("application/sdp"), b"v=0").await?;
    assert_eq!(status, 404, "path outside mount must fall through to 404 router");

    // 前缀相似路径不属本挂载
    let (status, _, _) =
        http_request(&addr, "GET", "/whipabc", None, b"").await?;
    assert_eq!(status, 404, "similar-prefix path must not be captured");

    // OPTIONS → 200
    let (status, _, _) = http_request(&addr, "OPTIONS", "/whip", None, b"").await?;
    assert_eq!(status, 200, "OPTIONS must return 200");

    // PATCH → 405（trickle 不实现）
    let (status, _, _) =
        http_request(&addr, "PATCH", "/whip", Some("application/sdp"), b"a=candidate:x").await?;
    assert_eq!(status, 405, "PATCH (trickle) must be 405");

    // 挂载内不支持的方法 → 405（处理器接管挂载命名空间）
    let (status, _, _) = http_request(&addr, "GET", "/whip", None, b"").await?;
    assert_eq!(status, 405, "GET on mount root must be 405");
    Ok(())
}

/// with_mount 自定义挂载路径 + normalize 归一化（尾斜杠等价）
#[tokio::test]
async fn custom_mount_path() -> anyhow::Result<()> {
    if !udp_available() {
        eprintln!("skipping custom mount: UDP sockets are unavailable");
        return Ok(());
    }
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let whep = potato::webrtc::WhipWhepHandler::with_mount("/live/pull", false);
    assert_eq!(whep.session_count(), 0);

    let mut srv = potato::HttpServer::new(addr.clone());
    {
        let whep = whep.clone();
        srv.configure(move |ctx| {
            let whep = whep.clone();
            ctx.use_custom_async(move |req| {
                let whep = whep.clone();
                Box::pin(async move { whep.handle_request(req).await })
            });
        })?;
    }
    let _shutdown = srv.shutdown_signal()?;
    let addr_for_log = addr.clone();
    tokio::spawn(async move {
        if let Err(e) = srv.serve_http().await {
            eprintln!("[{addr_for_log}] serve_http error: {e}");
        }
    });
    wait_server_ready(&addr).await?;

    let offer = make_offer_sdp(true).await?;
    let (status, headers, _body) =
        http_request(&addr, "POST", "/live/pull", Some("application/sdp"), offer.as_bytes()).await?;
    assert_eq!(status, 201, "custom mount POST must return 201");
    let location = headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Location header missing"))?;
    assert!(
        location.starts_with("/live/pull/"),
        "Location must use custom mount: {location}"
    );
    let (status, _, _) = http_request(&addr, "DELETE", &location, None, b"").await?;
    assert_eq!(status, 200);
    assert_eq!(whep.session_count(), 0);
    Ok(())
}

/// 直接构造单测（不经 HTTP）：构造即零会话
#[test]
fn handler_construction_semantics() {
    let whip = potato::webrtc::WhipWhepHandler::new(true);
    let whep = potato::webrtc::WhipWhepHandler::new(false);
    assert_eq!(whip.session_count(), 0);
    assert_eq!(whep.session_count(), 0);
}

/// use_whip_room / use_whep_room 钩子接线（feature `media`）：路径首参
/// 即挂载点，协议形状断言（OPTIONS/PATCH/406/回落）与
/// path_and_method_semantics 同口径，全部发生在 PeerConnection 创建前，
/// 不依赖 UDP。
#[cfg(all(feature = "media", feature = "webrtc"))]
#[tokio::test]
async fn room_hooks_mount_semantics() -> anyhow::Result<()> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let mut srv = potato::HttpServer::new(addr.clone());
    srv.configure(|ctx| {
        ctx.use_whip_room("/whip-room");
        ctx.use_whep_room("/whep-room");
    })?;
    let _shutdown = srv.shutdown_signal()?;
    let addr_for_log = addr.clone();
    tokio::spawn(async move {
        if let Err(e) = srv.serve_http().await {
            eprintln!("[{addr_for_log}] serve_http error: {e}");
        }
    });
    wait_server_ready(&addr).await?;

    // OPTIONS → 200（两个钩子各自挂载生效）
    let (status, _, _) = http_request(&addr, "OPTIONS", "/whip-room", None, b"").await?;
    assert_eq!(status, 200, "use_whip_room OPTIONS must be 200");
    let (status, _, _) = http_request(&addr, "OPTIONS", "/whep-room", None, b"").await?;
    assert_eq!(status, 200, "use_whep_room OPTIONS must be 200");

    // PATCH（trickle）→ 405
    let (status, _, _) =
        http_request(&addr, "PATCH", "/whip-room", Some("application/sdp"), b"a=x").await?;
    assert_eq!(status, 405, "PATCH (trickle) must be 405");

    // JSON content-type POST → 406（room 形态挂载本体接受单段语义）
    let (status, _, _) = http_request(
        &addr,
        "POST",
        "/whep-room",
        Some("application/json"),
        br#"{"sdp":"v=0"}"#,
    )
    .await?;
    assert_eq!(status, 406, "non-SDP content-type must be 406");

    // 挂载内不支持的方法 → 405
    let (status, _, _) = http_request(&addr, "GET", "/whip-room", None, b"").await?;
    assert_eq!(status, 405, "GET on mount root must be 405");

    // 前缀相似路径与挂载外路径不误吞 → 404 回落普通路由
    let (status, _, _) = http_request(&addr, "OPTIONS", "/whip-roomx", None, b"").await?;
    assert_eq!(status, 404, "similar-prefix path must not be captured");
    let (status, _, _) = http_request(&addr, "OPTIONS", "/elsewhere", None, b"").await?;
    assert_eq!(status, 404, "path outside mounts must fall through");
    Ok(())
}
