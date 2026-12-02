#![cfg(all(feature = "std", feature = "masque"))]
//! RFC 9298 MASQUE CONNECT-UDP 端到端回环测试：
//! potato h3 服务端 `use_connect_udp` + `pump_to_udp` 接本地 UDP echo，
//! 测试内自建 quinn/h3 客户端发起 `:protocol = connect-udp` 扩展 CONNECT，
//! 经 QUIC DATAGRAM（Quarter Stream ID + Context ID 0 封装，RFC 9297 §2.1 /
//! RFC 9298 §5）与 echo 双向收发；另覆盖目标地址解析失败（404）路径。
//!
//! 说明：`:protocol = websocket`（RFC 9220）用例无法在本组合下构造——h3
//! 0.0.8 的 qpack 解码只接受 webtransport/connect-udp 两个 `:protocol` 值，
//! 其他取值在库层即按 H3_MESSAGE_ERROR 拒绝，服务端 501 分支作为防御保留。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::HttpServer;
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(23100);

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
async fn start_connect_udp_server(_echo_port: u16) -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(move |ctx| {
        ctx.use_connect_udp("/.well-known/masque/udp", move |session| async move {
            // 目标由 :path well-known 模板解析；回环成功本身即证明解析与
            // 路由正确，此处仅挂泵（handler 返回即会话结束）
            let _ = session.target();
            let _ = session.pump_to_udp().await;
        });
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http3_without_encrypt().await;
    });
    sleep(Duration::from_millis(400)).await;
    Ok(port)
}

/// 跳过服务器证书验证（测试自签名环境）：签名仍走标准算法验证，
/// 仅证书链信任放行。
#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// 建 QUIC 连接并完成 CONNECT-UDP 扩展 CONNECT。
/// 返回 (QUIC 端点, 连接, h3 发送端, Quarter Stream ID)。
/// 端点与 h3 发送端必须由调用方持有（任一 drop 都会关闭连接）。
async fn connect_udp_session(
    server_addr: SocketAddr,
    server_port: u16,
    target_path: &str,
) -> anyhow::Result<(
    quinn::Endpoint,
    quinn::Connection,
    h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    u64,
)> {
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_crypto = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification(provider)))
        .with_no_client_auth();
    client_crypto.alpn_protocols = vec![b"h3".to_vec()];
    let client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)?,
    ));
    endpoint.set_default_client_config(client_config);

    let quinn_conn = endpoint
        .connect(server_addr, "localhost")?
        .await
        .map_err(|e| anyhow::anyhow!("QUIC connect failed: {e}"))?;

    // h3 客户端：开启数据报与扩展 CONNECT 协商（SETTINGS_H3_DATAGRAM）
    let (mut driver, mut send_request): (
        _,
        h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    ) = h3::client::builder()
        .enable_datagram(true)
        .enable_extended_connect(true)
        .build(h3_quinn::Connection::new(quinn_conn.clone()))
        .await
        .map_err(|e| anyhow::anyhow!("h3 client init failed: {e}"))?;
    tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    // 扩展 CONNECT 请求：scheme/authority/path 经绝对 URI 拆伪头；
    // :protocol 走 h3::ext::Protocol 的 extensions 通道（h3 0.0.8 编码侧
    // 只认 extensions，headers 字面量会产生重复伪头）
    let uri: http::Uri = format!("https://localhost:{server_port}{target_path}").parse()?;
    let mut req = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri(uri)
        .body(())?;
    req.extensions_mut().insert(h3::ext::Protocol::CONNECT_UDP);

    let mut stream = send_request
        .send_request(req)
        .await
        .map_err(|e| anyhow::anyhow!("send CONNECT failed: {e}"))?;
    let response = timeout(Duration::from_secs(5), stream.recv_response())
        .await
        .map_err(|_| anyhow::anyhow!("CONNECT response timeout"))?
        .map_err(|e| anyhow::anyhow!("recv CONNECT response failed: {e}"))?;

    // RFC 9298 §3.5：成功响应须 2xx 并带 capsule-protocol: ?1
    assert!(
        response.status().is_success(),
        "unexpected status {}",
        response.status()
    );
    let capsule_flag = response
        .headers()
        .get("capsule-protocol")
        .and_then(|v| v.to_str().ok());
    assert_eq!(capsule_flag, Some("?1"), "capsule-protocol header missing");

    // CONNECT 流是本连接首个客户端双向流（控制/qpack 流均为单向），
    // QUIC 流 ID 低两位（client=0、bi=0）为 0，index 即流 ID/4
    let quarter = stream.id().index();
    Ok((endpoint, quinn_conn, send_request, quarter))
}

/// HTTP/3 数据报手工封装（quarter + Context ID 0 + UDP 载荷）。
fn wrap_h3_datagram(quarter: u64, udp_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + udp_payload.len());
    potato::utils::capsule::encode_varint(quarter, &mut out);
    potato::utils::capsule::encode_varint(0, &mut out);
    out.extend_from_slice(udp_payload);
    out
}

#[tokio::test]
async fn connect_udp_end_to_end_pump_roundtrip() {
    let echo_port = start_udp_echo().await.expect("udp echo");
    let server_port = start_connect_udp_server(echo_port)
        .await
        .expect("h3 server");
    let server_addr: SocketAddr = format!("127.0.0.1:{server_port}").parse().unwrap();
    let path = format!("/.well-known/masque/udp/127.0.0.1/{echo_port}/");

    let (_endpoint, quinn_conn, _send_request, quarter) = timeout(
        Duration::from_secs(10),
        connect_udp_session(server_addr, server_port, &path),
    )
    .await
    .expect("session setup timeout")
    .expect("session setup failed");

    // 双向回环：客户端 → CONNECT-UDP → UDP echo → 回程
    for round in 0u8..3 {
        let payload = format!("masque-udp-echo-{round}").into_bytes();
        let frame = wrap_h3_datagram(quarter, &payload);
        quinn_conn
            .send_datagram(frame.clone().into())
            .expect("send datagram");

        let echoed = timeout(Duration::from_secs(5), quinn_conn.read_datagram())
            .await
            .expect("echo datagram timeout")
            .expect("read datagram");
        // 解封装：校验 quarter / Context ID 前缀后比对载荷
        let (got_quarter, n) =
            potato::utils::capsule::decode_varint(&echoed).unwrap().unwrap();
        assert_eq!(got_quarter, quarter);
        let (ctx, cn) = potato::utils::capsule::decode_varint(&echoed[n..])
            .unwrap()
            .unwrap();
        assert_eq!(ctx, 0);
        assert_eq!(&echoed[n + cn..], &payload[..]);
    }
}

#[tokio::test]
async fn connect_udp_target_parse_failure_returns_404() {
    let echo_port = start_udp_echo().await.expect("udp echo");
    let server_port = start_connect_udp_server(echo_port)
        .await
        .expect("h3 server");
    let server_addr: SocketAddr = format!("127.0.0.1:{server_port}").parse().unwrap();

    // path 非 well-known 模板且 :authority 无端口（不可解析目标）→ 404。
    // 请求经同一 CONNECT-UDP 协议建立，仅目标解析失败。
    let result = timeout(
        Duration::from_secs(10),
        raw_connect_status(server_addr, server_port, "/not-masque-path"),
    )
    .await
    .expect("request timeout");
    let status = result.expect("request failed");
    assert_eq!(status, 404);
}

/// 直发扩展 CONNECT 并返回响应状态码（不做 datagram 回环）。
async fn raw_connect_status(
    server_addr: SocketAddr,
    _server_port: u16,
    path: &str,
) -> anyhow::Result<u16> {
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_crypto = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification(provider)))
        .with_no_client_auth();
    client_crypto.alpn_protocols = vec![b"h3".to_vec()];
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)?,
    )));
    let quinn_conn = endpoint.connect(server_addr, "localhost")?.await?;

    let (mut driver, mut send_request): (
        _,
        h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    ) = h3::client::builder()
        .enable_datagram(true)
        .enable_extended_connect(true)
        .build(h3_quinn::Connection::new(quinn_conn.clone()))
        .await?;
    tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    // authority 不带端口：模板不匹配时 legacy 兼容通道也无法解析出目标
    let uri: http::Uri = format!("https://localhost{path}").parse()?;
    let mut req = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri(uri)
        .body(())?;
    req.extensions_mut().insert(h3::ext::Protocol::CONNECT_UDP);

    let mut stream = send_request.send_request(req).await?;
    let response = timeout(Duration::from_secs(5), stream.recv_response())
        .await
        .map_err(|_| anyhow::anyhow!("response timeout"))??;
    Ok(response.status().as_u16())
}
