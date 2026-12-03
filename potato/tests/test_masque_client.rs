#![cfg(all(feature = "std", feature = "masque"))]
//! MASQUE CONNECT-UDP 客户端（RFC 9298）端到端回环测试：
//!
//! 1. `connect_udp_client_roundtrip`：potato h3 服务端 `use_connect_udp` +
//!    `pump_to_udp` 接本地 UDP echo，`ConnectUdpClient` 经 well-known 模板
//!    目标建会话（`:protocol = connect-udp` 扩展 CONNECT + capsule-protocol
//!    应答头校验），经 QUIC DATAGRAM（Quarter Stream ID + Context ID 0 封装）
//!    三轮双向收发；校验 `target()` / `quarter_stream_id()` 表面。
//! 2. `connect_udp_client_rejects_zero_port`：目标端口 0 的客户端侧拒绝。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::client::masque::ConnectUdpClient;
use potato::HttpServer;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31600);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 本地 UDP echo：收到的数据报原样回发。
async fn start_udp_echo() -> anyhow::Result<u16> {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let port = sock.local_addr()?.port();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((n, peer)) => {
                    if sock.send_to(&buf[..n], peer).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    Ok(port)
}

/// 起 potato h3 服务器（自签名模式）：CONNECT-UDP 注册路径命中后经
/// `pump_to_udp` 直连 UDP echo。
async fn start_connect_udp_server() -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(move |ctx| {
        ctx.use_connect_udp("/.well-known/masque/udp", move |session| async move {
            if let Err(e) = session.pump_to_udp().await {
                eprintln!("[masque-server] pump_to_udp error: {e}");
            }
        });
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http3_without_encrypt().await;
    });
    sleep(Duration::from_millis(500)).await;
    Ok(port)
}

/// 跳过服务器证书验证（测试自签名环境）
fn skip_verify_tls() -> potato::client::ClientTlsConfig {
    potato::client::ClientTlsConfig::new().with_dangerous_skip_verification()
}

#[tokio::test]
async fn connect_udp_client_roundtrip() -> anyhow::Result<()> {
    let echo_port = start_udp_echo().await?;
    let proxy_port = start_connect_udp_server().await?;
    let proxy_url = format!("https://127.0.0.1:{proxy_port}/");

    let client = timeout(
        Duration::from_secs(10),
        ConnectUdpClient::connect_with_tls(&proxy_url, "127.0.0.1", echo_port, skip_verify_tls()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("connect timeout"))?
    .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;

    // 会话表面：目标与 Quarter Stream ID（CONNECT 流 = 本连接首个客户端
    // 双向流，index 恒 0，与服务端派发口径一致）
    assert_eq!(client.target(), ("127.0.0.1", echo_port));
    assert_eq!(client.quarter_stream_id(), 0);
    // 客户端端点绑 [::]:0 时回程地址可能呈 v6-mapped 形态
    // （::ffff:127.0.0.1 对 Ipv6Addr::is_loopback 为 false，须映射回 v4 再判）
    let loopback = match client.proxy_addr().ip() {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    };
    assert!(loopback, "proxy addr must be loopback");

    // 双向回环：客户端 → CONNECT-UDP → UDP echo → 回程
    for round in 0u8..3 {
        let payload = format!("masque-client-echo-{round}").into_bytes();
        client.send_datagram(&payload)?;
        let echoed = timeout(Duration::from_secs(5), client.recv_datagram())
            .await
            .map_err(|_| anyhow::anyhow!("echo datagram timeout"))??;
        assert_eq!(echoed, payload, "round {round} echo mismatch");
    }

    // 空载荷数据报合法（RFC 9297 §2 允许零长 UDP 载荷）
    client.send_datagram(b"")?;
    let echoed = timeout(Duration::from_secs(5), client.recv_datagram())
        .await
        .map_err(|_| anyhow::anyhow!("empty datagram echo timeout"))??;
    assert!(echoed.is_empty());

    client.close(0, "test done");
    Ok(())
}

#[tokio::test]
async fn connect_udp_client_rejects_zero_port() {
    let proxy_port = start_connect_udp_server().await.expect("h3 server");
    let proxy_url = format!("https://127.0.0.1:{proxy_port}/");
    let result = timeout(
        Duration::from_secs(10),
        ConnectUdpClient::connect_with_tls(&proxy_url, "127.0.0.1", 0, skip_verify_tls()),
    )
    .await
    .expect("connect timeout");
    assert!(result.is_err(), "target port 0 must be rejected client-side");
}
