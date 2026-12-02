#![cfg(all(feature = "std", feature = "masque"))]
//! h1/h2 capsule 隧道端到端测试（RFC 9298 CONNECT-UDP / RFC 9486
//! CONNECT-IP 的 h1/h2 承载形态，RFC 9297 §4.4 DATAGRAM capsule）：
//!
//! 1. h1 CONNECT-UDP：GET + Connection: Upgrade + Upgrade: connect-udp +
//!    绝对形式 well-known 目标（RFC 9298 §3.2）→ 101 + Capsule-Protocol:
//!    ?1，DATAGRAM capsule 载荷经 pump_to_udp 到本地 UDP echo 回环；
//! 2. h1 CONNECT-IP：同款升级握手（RFC 9484 §4）打 /.well-known/masque/ip，
//!    IP 包 DATAGRAM capsule 回环（handler 回显）；
//! 3. h1 目标解析失败（well-known 路径缺端口段）→ 404；
//! 4. h1 未注册 Upgrade 路径回落普通管线（404）；普通 CONNECT 隧道语义
//!    不受影响（无处理器 → 501）；
//! 5. h2 CONNECT-UDP：扩展 CONNECT（:protocol=connect-udp）+ 200 +
//!    capsule-protocol: ?1，DATAGRAM capsule 经 h2 流回环；
//! 6. h2 CONNECT-IP：同款承载，IP 包回环。
//!
//! h3 承载已有 test_connect_udp.rs 覆盖；h3 CONNECT-IP 形态受 h3 0.0.8
//! `:protocol` 白名单限制（库层仅放行 webtransport/connect-udp），分发臂
//! 保留待上游放行，本文件不构造该形态。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::utils::capsule::{decode_datagram_capsule_value, encode_datagram_capsule, CapsuleDecoder};
use potato::HttpServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(23800);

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

/// 起 h1 capsule 服务器：CONNECT-UDP 走 pump_to_udp 直连 echo；CONNECT-IP
/// 走会话级 IP 包回显。
async fn start_h1_capsule_server(_echo_port: u16) -> anyhow::Result<u16> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = HttpServer::new(&addr);
    server.configure(move |ctx| {
        ctx.use_connect_udp("/.well-known/masque/udp", move |session| async move {
            let _ = session.pump_to_udp().await;
        });
        ctx.use_connect_ip("/.well-known/masque/ip", |session| async move {
            loop {
                match session.recv().await {
                    Ok(potato::ConnectIpMessage::IpPacket(pkt)) => {
                        let _ = session.send_ip_packet(&pkt).await;
                    }
                    Ok(potato::ConnectIpMessage::Capsule(_)) => {}
                    Err(_) => break,
                }
            }
        });
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(port)
}

/// h1 capsule 握手（RFC 9298 §3.2 / RFC 9484 §4 形态）：GET + 绝对形式
/// 目标 URI + Connection: Upgrade + Upgrade: {protocol} + Capsule-Protocol:
/// ?1 → 读响应头，返回（流，状态行，Upgrade 响应头）。
async fn h1_capsule_handshake(
    proxy_port: u16,
    target_path: &str,
    protocol: &str,
) -> anyhow::Result<(TcpStream, String, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).await?;
    let request = format!(
        "GET https://proxy.test{target_path} HTTP/1.1\r\nHost: proxy.test\r\nConnection: Upgrade\r\nUpgrade: {protocol}\r\nCapsule-Protocol: ?1\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            anyhow::bail!("connection closed during handshake");
        }
        head.extend_from_slice(&buf[..n]);
        if find_head_end(&head).is_some() {
            break;
        }
        if head.len() > 8192 {
            anyhow::bail!("handshake head too large");
        }
    }
    let end = find_head_end(&head).expect("head end");
    let head_text = String::from_utf8_lossy(&head[..end]).to_string();
    let status_line = head_text
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let upgrade_header = head_text
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("upgrade:"))
        .map(|l| l["upgrade:".len()..].trim().to_string())
        .unwrap_or_default();
    Ok((stream, status_line, upgrade_header))
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// capsule 帧写便捷函数（DATAGRAM，Context ID 0）。
async fn write_datagram(
    stream: &mut TcpStream,
    payload: &[u8],
) -> anyhow::Result<()> {
    let frame = encode_datagram_capsule(payload);
    stream.write_all(&frame.encode()).await?;
    stream.flush().await?;
    Ok(())
}

/// 从流上读一个 DATAGRAM capsule 载荷（跨读取凑帧）。
async fn read_datagram(stream: &mut TcpStream) -> anyhow::Result<Vec<u8>> {
    let mut decoder = CapsuleDecoder::new(256 * 1024);
    let mut buf = [0u8; 4096];
    loop {
        if let Some(frame) = decoder.next_frame()? {
            if frame.ty == potato::utils::capsule::types::DATAGRAM {
                if let Some(payload) = decode_datagram_capsule_value(&frame.payload)? {
                    return Ok(payload);
                }
            }
            continue;
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            anyhow::bail!("capsule stream closed");
        }
        decoder.extend(&buf[..n]);
    }
}

#[tokio::test]
async fn h1_connect_udp_capsule_roundtrip() -> anyhow::Result<()> {
    let echo_port = start_udp_echo().await?;
    let proxy_port = start_h1_capsule_server(echo_port).await?;

    let target = format!("/.well-known/masque/udp/127.0.0.1/{echo_port}/");
    let (mut stream, status, upgrade_header) =
        h1_capsule_handshake(proxy_port, &target, "connect-udp").await?;
    assert!(
        status.contains(" 101 "),
        "capsule upgrade handshake must succeed: {status}"
    );
    assert_eq!(upgrade_header, "connect-udp", "101 must echo Upgrade");

    // 三个往返载荷（含空载荷），全部原样回环
    for payload in [b"hello-udp".to_vec(), vec![0xde, 0xad, 0xbe, 0xef], Vec::new()] {
        write_datagram(&mut stream, &payload).await?;
        let echoed = timeout(Duration::from_secs(5), read_datagram(&mut stream)).await??;
        assert_eq!(echoed, payload);
    }
    Ok(())
}

#[tokio::test]
async fn h1_connect_ip_capsule_roundtrip() -> anyhow::Result<()> {
    let proxy_port = start_h1_capsule_server(0).await?;
    let (mut stream, status, _) =
        h1_capsule_handshake(proxy_port, "/.well-known/masque/ip", "connect-ip").await?;
    assert!(status.contains(" 101 "), "handshake failed: {status}");

    // 伪 IP 包回环（0x45 开头的 IPv4 形态字节串；handler 不解析只回显）
    for pkt in [
        vec![0x45u8, 0, 0, 40, 1, 2, 3, 4],
        vec![0x60u8, 0x12, 0x34],
    ] {
        write_datagram(&mut stream, &pkt).await?;
        let echoed = timeout(Duration::from_secs(5), read_datagram(&mut stream)).await??;
        assert_eq!(echoed, pkt);
    }
    Ok(())
}

#[tokio::test]
async fn h1_connect_udp_bad_target_returns_404() -> anyhow::Result<()> {
    let proxy_port = start_h1_capsule_server(0).await?;
    // 注册前缀命中但端口段缺失：代理拒绝该 target（与 h3 分发 404 一致）
    let (_, status, _) =
        h1_capsule_handshake(proxy_port, "/.well-known/masque/udp/127.0.0.1", "connect-udp")
            .await?;
    assert!(
        status.contains(" 404 "),
        "bad target must be rejected: {status}"
    );
    Ok(())
}

#[tokio::test]
async fn h1_unregistered_upgrade_falls_to_normal_pipeline() -> anyhow::Result<()> {
    let proxy_port = start_h1_capsule_server(0).await?;
    // 未命中任何 capsule 注册表：Upgrade 请求按普通请求走管线 → 404
    let (_, status, _) = h1_capsule_handshake(
        proxy_port,
        "/.well-known/masque/udp-other/x/1/",
        "connect-udp",
    )
    .await?;
    assert!(
        status.contains(" 404 "),
        "unregistered upgrade path must fall to normal pipeline 404: {status}"
    );
    // 普通 CONNECT 隧道语义不受影响：authority-form CONNECT 无隧道处理器 → 501
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).await?;
    stream
        .write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com\r\n\r\n")
        .await?;
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
        if find_head_end(&head).is_some() {
            break;
        }
    }
    let head_text = String::from_utf8_lossy(&head).to_string();
    assert!(
        head_text.starts_with("HTTP/1.1 501"),
        "plain CONNECT must still hit tunnel pipeline 501: {head_text}"
    );
    Ok(())
}

// ---------- h2 承载（masque + http2 feature 组合） ----------

#[cfg(feature = "http2")]
mod over_h2 {
    use super::*;
    use bytes::{Buf, Bytes};
    use h2::client;

    async fn start_h2_capsule_server(_echo_port: u16) -> anyhow::Result<u16> {
        let port = get_test_port();
        let addr = format!("127.0.0.1:{port}");
        let mut server = HttpServer::new(&addr);
        server.configure(move |ctx| {
            ctx.use_connect_udp("/.well-known/masque/udp", move |session| async move {
                let _ = session.pump_to_udp().await;
            });
            ctx.use_connect_ip("/.well-known/masque/ip", |session| async move {
                loop {
                    match session.recv().await {
                        Ok(potato::ConnectIpMessage::IpPacket(pkt)) => {
                            let _ = session.send_ip_packet(&pkt).await;
                        }
                        Ok(potato::ConnectIpMessage::Capsule(_)) => {}
                        Err(_) => break,
                    }
                }
            });
        })?;
        tokio::spawn(async move {
            let _ = server.serve_http2_without_encrypt().await;
        });
        sleep(Duration::from_millis(300)).await;
        Ok(port)
    }

    /// h2 扩展 CONNECT 握手 + capsule 流句柄。
    struct H2CapsuleConn {
        send_stream: h2::SendStream<Bytes>,
        body: h2::RecvStream,
        decoder: CapsuleDecoder,
        _conn: tokio::task::JoinHandle<()>,
    }

    async fn h2_capsule_handshake(
        proxy_port: u16,
        protocol: &'static str,
        target_path: &str,
    ) -> anyhow::Result<(u16, Option<H2CapsuleConn>)> {
        let tcp = TcpStream::connect(("127.0.0.1", proxy_port)).await?;
        let (mut sender, connection) = client::handshake(tcp).await?;
        let conn = tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri(format!("https://proxy.test{target_path}"))
            .extension(h2::ext::Protocol::from_static(protocol))
            .body(())
            .unwrap();
        let (response_future, send_stream) = sender.send_request(request, false)?;
        let response = timeout(Duration::from_secs(5), response_future).await??;
        let status = response.status().as_u16();
        let conn = if status == 200 {
            assert!(
                response
                    .headers()
                    .get("capsule-protocol")
                    .map(|v| v == "?1" || v == "1")
                    .unwrap_or(false),
                "extended CONNECT response must carry capsule-protocol: ?1"
            );
            Some(H2CapsuleConn {
                send_stream,
                body: response.into_body(),
                decoder: CapsuleDecoder::new(256 * 1024),
                _conn: conn,
            })
        } else {
            None
        };
        Ok((status, conn))
    }

    impl H2CapsuleConn {
        async fn write_datagram(&mut self, payload: &[u8]) -> anyhow::Result<()> {
            let frame = encode_datagram_capsule(payload);
            self.send_stream
                .send_data(Bytes::from(frame.encode()), false)?;
            Ok(())
        }

        async fn read_datagram(&mut self) -> anyhow::Result<Vec<u8>> {
            loop {
                if let Some(frame) = self.decoder.next_frame()? {
                    if frame.ty == potato::utils::capsule::types::DATAGRAM {
                        if let Some(payload) = decode_datagram_capsule_value(&frame.payload)? {
                            return Ok(payload);
                        }
                    }
                    continue;
                }
                // h2 data() 返回 Option<Result<Bytes, Error>>：None = 流结束
                let chunk = timeout(Duration::from_secs(5), self.body.data()).await?;
                let Some(chunk) = chunk else {
                    anyhow::bail!("h2 capsule stream closed");
                };
                let mut chunk = chunk.map_err(|e| anyhow::anyhow!("{e}"))?;
                let bytes = chunk.copy_to_bytes(chunk.remaining());
                self.decoder.extend(&bytes);
            }
        }
    }

    #[tokio::test]
    async fn h2_connect_udp_capsule_roundtrip() -> anyhow::Result<()> {
        let echo_port = start_udp_echo().await?;
        let proxy_port = start_h2_capsule_server(echo_port).await?;
        let target = format!("/.well-known/masque/udp/127.0.0.1/{echo_port}/");
        let (status, conn) = h2_capsule_handshake(proxy_port, "connect-udp", &target).await?;
        assert_eq!(status, 200);
        let mut conn = conn.expect("200 must return a capsule conn");

        for payload in [b"over-h2".to_vec(), Vec::new()] {
            conn.write_datagram(&payload).await?;
            let echoed =
                timeout(Duration::from_secs(5), conn.read_datagram()).await??;
            assert_eq!(echoed, payload);
        }
        Ok(())
    }

    #[tokio::test]
    async fn h2_connect_ip_capsule_roundtrip() -> anyhow::Result<()> {
        let proxy_port = start_h2_capsule_server(0).await?;
        let (status, conn) =
            h2_capsule_handshake(proxy_port, "connect-ip", "/.well-known/masque/ip").await?;
        assert_eq!(status, 200);
        let mut conn = conn.expect("200 must return a capsule conn");

        let pkt = vec![0x45u8, 0, 0, 40, 9, 8, 7, 6];
        conn.write_datagram(&pkt).await?;
        let echoed = timeout(Duration::from_secs(5), conn.read_datagram()).await??;
        assert_eq!(echoed, pkt);
        Ok(())
    }

    #[tokio::test]
    async fn h2_connect_udp_unregistered_path_404() -> anyhow::Result<()> {
        let proxy_port = start_h2_capsule_server(0).await?;
        // 未注册路径：代理未授权语义 404（与 h3 分发一致），不再是 RST
        let (status, conn) =
            h2_capsule_handshake(proxy_port, "connect-udp", "/.well-known/masque/udp-other/x/1/")
                .await?;
        assert_eq!(status, 404, "unregistered path must 404, not RST");
        assert!(conn.is_none());
        Ok(())
    }
}
