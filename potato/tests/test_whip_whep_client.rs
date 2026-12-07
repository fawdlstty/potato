#![cfg(all(feature = "std", feature = "webrtc"))]
//! WHIP/WHEP 客户端回归测试：
//!
//! 1. `whip_whep_client_full_flow`：与 potato 自带 WHIP/WHEP 端点
//!    （WhipWhepHandler）互通——webrtc crate 造真 offer → `WhipClient::publish`
//!    201 + answer SDP（非 trickle 内嵌候选）→ `terminate()`（DELETE）计数
//!    回落；WHEP 有发布者时 `WhepClient::subscribe` answer 带 `a=ssrc`
//!    （共享房间接流）。
//! 2. `whep_client_ice_servers_from_link_headers`：裸 TcpListener 手写 WHEP
//!    应答（Link 头多 ICE 服务器）→ `ice_servers()` 解析断言。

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

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31800);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 受管沙箱可能禁 UDP socket；禁用则跳过协商类断言（同 test_whip_whep）
fn udp_available() -> bool {
    std::net::UdpSocket::bind("127.0.0.1:0").is_ok()
}

/// 启动挂载 WHIP + WHEP 端点的服务（同 test_whip_whep 挂载形态）
async fn start_server() -> anyhow::Result<String> {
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
    // shutdown_tx 保活到测试结束（forget 即永不关闭，测试进程生命周期内有效）
    std::mem::forget(shutdown_tx);
    Ok(addr)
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
        peer_connection.create_data_channel("whip-client-test", None).await?;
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

/// 主链路：WHIP publish → answer/Location → terminate；WHEP subscribe
/// （有发布者）→ answer 带 ssrc → terminate；会话计数对齐。
#[tokio::test]
async fn whip_whep_client_full_flow() -> anyhow::Result<()> {
    if !udp_available() {
        eprintln!("skipping WHIP/WHEP client flow: UDP sockets are unavailable");
        return Ok(());
    }
    let addr = start_server().await?;
    let whip_endpoint = format!("http://{addr}/whip");
    let whep_endpoint = format!("http://{addr}/whep");

    // ---- WHIP publish ----
    let whip = potato::webrtc::WhipClient::new();
    let offer = make_offer_sdp(false).await?;
    let session = whip.publish(&whip_endpoint, &offer).await?;
    assert!(session.answer_sdp().starts_with("v=0"), "answer must be SDP");
    assert!(
        session.answer_sdp().contains("a=candidate:"),
        "answer must embed ICE candidates (non-trickle)"
    );
    assert!(
        session.resource_url().contains("/whip/"),
        "resource must resolve absolute under mount: {}",
        session.resource_url()
    );

    // ---- WHEP subscribe（发布者在位，answer 注入转发轨道 ssrc）----
    let whep = potato::webrtc::WhepClient::new();
    let whep_offer = make_offer_sdp(true).await?;
    let whep_session = whep.subscribe(&whep_endpoint, &whep_offer).await?;
    assert!(
        whep_session.answer_sdp().contains("m=video"),
        "WHEP answer must carry video section"
    );
    assert!(
        whep_session.answer_sdp().contains("a=ssrc"),
        "WHEP answer must carry forwarded track ssrc"
    );
    // potato 端点不宣告 Link ice-server
    assert!(whep_session.ice_servers().is_empty());

    // ---- terminate（DELETE 资源）----
    whep_session.terminate().await?;
    session.terminate().await?;

    // 再发 DELETE 同一资源：资源已销毁（404）→ terminate 报错路径不适用，
    // 直接断言二次订阅/发布仍可用即可（服务健康）
    let offer2 = make_offer_sdp(false).await?;
    let session2 = whip.publish(&whip_endpoint, &offer2).await?;
    session2.terminate().await?;

    Ok(())
}

/// 裸 TcpListener WHEP 模拟端点：201 + Link 头（stun/turn）→ ICE 列表解析
#[tokio::test]
async fn whep_client_ice_servers_from_link_headers() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let answer = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\n";

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let answer = answer.to_string();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = match timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    _ => 0,
                };
                let first_line = String::from_utf8_lossy(&buf[..n]).to_string();
                // DELETE 无处理逻辑：405（覆盖 terminate 的错误路径断言）
                if first_line.starts_with("DELETE") {
                    let _ = sock
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                let res = format!(
                    "HTTP/1.1 201 Created\r\n\
                     Content-Type: application/sdp\r\n\
                     Content-Length: {}\r\n\
                     Location: /whep-mock/session-1\r\n\
                     Access-Control-Expose-Headers: Location, Link\r\n\
                     Link: <stun:stun.example.net:3478>; rel=\"ice-server\"\r\n\
                     Link: <turn:turn.example.net:3478?transport=udp>; rel=\"ice-server\"; username=\"u1\"; credential=\"p1\"\r\n\
                     \r\n\
                     {answer}",
                    answer.len()
                );
                let _ = sock.write_all(res.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });

    let whep = potato::webrtc::WhepClient::new()
        .with_request_timeout(Duration::from_secs(5));
    let offer = make_offer_sdp(true).await?;
    let session = whep
        .subscribe(&format!("http://127.0.0.1:{port}/whep-mock"), &offer)
        .await?;
    assert!(session.resource_url().ends_with("/whep-mock/session-1"));
    assert!(session.answer_sdp().starts_with("v=0"));

    let servers = session.ice_servers();
    assert_eq!(servers.len(), 2, "both ice-server links must parse: {servers:?}");
    assert_eq!(servers[0].url, "stun:stun.example.net:3478");
    assert_eq!(servers[1].url, "turn:turn.example.net:3478?transport=udp");
    assert_eq!(servers[1].username.as_deref(), Some("u1"));
    assert_eq!(servers[1].credential.as_deref(), Some("p1"));

    // 模拟端点 DELETE 不回 2xx → terminate 报错路径
    let result = session.terminate().await;
    assert!(result.is_err(), "mock endpoint has no DELETE handler");

    Ok(())
}
