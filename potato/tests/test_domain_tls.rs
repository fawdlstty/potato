#![cfg(feature = "std")]
//! 证书与协议入口（阶段 2）集成回归：
//! - serve([Proto::...]) 显式协议清单：[Http1] 明文 / [Https1,Https2] TLS
//!   ALPN 各自应答 / [Http1,Https2] 同端口明文 TLS 混跑嗅探分流 /
//!   [Http1,Http2] 明文 preface 嗅探分流 / [Http1,Http3] h3 同端口并跑
//! - 启动期校验：Https 无证书报错、空清单报错
//! - cert() 前置各形态：单域名 / 域名数组 SAN / 通配 / 多张共存 / "*" 默认
//!   证书 / 重复 "*" 报错 / IP 字面量报错
//! - 多证书 SNI 分发 / SNI 缺失回落默认 / 通配证书单层匹配
//! - cert_bytes 内存往返与同域换新 / watch_certs 文件热重载（表热替换）
//! - ACME 组通配域名启动报错 / 一致性检查 warn 不阻断

#[cfg(feature = "tls")]
use std::sync::atomic::{AtomicU16, Ordering};
#[cfg(feature = "tls")]
use std::time::Duration;
#[cfg(feature = "tls")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "tls")]
use tokio::net::TcpStream;
#[cfg(feature = "tls")]
use tokio::time::{sleep, timeout};

#[cfg(feature = "tls")]
use tokio_rustls::rustls;
#[cfg(feature = "tls")]
use tokio_rustls::rustls::pki_types::CertificateDer;

// 端口分段约定：仓库各测试文件占用独立段（见各 tests 文件 PORT_COUNTER
// 起始值），本文件取空闲段 25600
#[cfg(feature = "tls")]
static PORT_COUNTER: AtomicU16 = AtomicU16::new(25600);

#[cfg(feature = "tls")]
fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// ===== 测试路由（进程级全局表；一致性检查 warn 样本含域名路由） =====

#[cfg(feature = "tls")]
#[potato::http_get("/tls-shared")]
async fn tls_shared() -> potato::HttpResponse {
    potato::HttpResponse::text("tls-shared-ok")
}

#[cfg(feature = "tls")]
#[potato::http_get("/tls-consistency", domain = "consistency.example.com")]
async fn tls_consistency() -> potato::HttpResponse {
    potato::HttpResponse::text("consistency-ok")
}

#[cfg(all(feature = "tls", feature = "http3"))]
#[potato::http_get("/h3-unified")]
async fn h3_unified() -> potato::HttpResponse {
    potato::HttpResponse::text("h3-unified-ok")
}

// ===== 证书脚手架（rcgen 现场自签） =====

#[cfg(feature = "tls")]
fn gen_cert(domains: Vec<String>) -> anyhow::Result<rcgen::CertifiedKey<rcgen::KeyPair>> {
    Ok(rcgen::generate_simple_self_signed(domains)?)
}

/// 证书落盘临时文件（返回路径与证书 der 供指纹比对）
#[cfg(feature = "tls")]
fn write_cert_files(
    domains: Vec<String>,
    tag: &str,
) -> anyhow::Result<(String, String, CertificateDer<'static>)> {
    let cert = gen_cert(domains)?;
    let dir = std::env::temp_dir().join(format!("potato_domain_tls_{tag}_{}", get_test_port()));
    std::fs::create_dir_all(&dir)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem())?;
    std::fs::write(&key_path, cert.signing_key.serialize_pem())?;
    Ok((
        cert_path.to_string_lossy().into_owned(),
        key_path.to_string_lossy().into_owned(),
        cert.cert.der().clone(),
    ))
}

// ===== 不校验证书的 TLS 客户端（自定义 SNI + ALPN + 证书指纹断言） =====

/// 接受任意服务端证书的 verifier（测试只关心服务端选了哪张证书）
#[cfg(feature = "tls")]
#[derive(Debug)]
struct AcceptAnyCert {
    schemes: Vec<rustls::SignatureScheme>,
}

#[cfg(feature = "tls")]
impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.schemes.clone()
    }
}

#[cfg(feature = "tls")]
fn no_verify_client_config(alpn: Vec<Vec<u8>>) -> anyhow::Result<rustls::ClientConfig> {
    let provider = potato::crypto::default_crypto_provider_arc();
    let schemes = provider.signature_verification_algorithms.supported_schemes();
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAnyCert { schemes }))
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    Ok(config)
}

/// 以指定 SNI + ALPN 建立 TLS 连接，返回（流，协商 ALPN，服务端证书链）
#[cfg(feature = "tls")]
async fn tls_connect_sni(
    port: u16,
    server_name: &str,
    alpn: Vec<Vec<u8>>,
) -> anyhow::Result<(
    tokio_rustls::client::TlsStream<TcpStream>,
    Option<Vec<u8>>,
    Option<Vec<CertificateDer<'static>>>,
)> {
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(
        no_verify_client_config(alpn)?,
    ));
    let stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let name = rustls::pki_types::ServerName::try_from(server_name.to_string())?.to_owned();
    let conn = timeout(Duration::from_secs(5), connector.connect(name, stream)).await??;
    let negotiated = conn.get_ref().1.alpn_protocol().map(|p| p.to_vec());
    let peer_certs = conn
        .get_ref()
        .1
        .peer_certificates()
        .map(|certs| certs.to_vec());
    Ok((conn, negotiated, peer_certs))
}

/// TLS 连接上发 HTTP/1.1 请求读完整响应
#[cfg(feature = "tls")]
async fn tls_h1_get(
    port: u16,
    server_name: &str,
    host: &str,
    path: &str,
) -> anyhow::Result<(Option<Vec<u8>>, String)> {
    let (mut conn, negotiated, _) = tls_connect_sni(port, server_name, vec![b"http/1.1".to_vec()])
        .await
        .map_err(|e| anyhow::anyhow!("tls connect({server_name}) failed: {e}"))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    conn.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        // 服务端 Connection: close 直接关流（不发 close_notify），已有
        // 数据后的读错误按 EOF 处理
        let n = match timeout(Duration::from_secs(3), conn.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            _ => break,
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok((negotiated, String::from_utf8_lossy(&buf).into_owned()))
}

/// 服务端按 SNI 选中的证书（端实体 der）断言辅助
#[cfg(feature = "tls")]
fn end_entity_cert<'a>(
    certs: &'a Option<Vec<CertificateDer<'static>>>,
) -> &'a CertificateDer<'static> {
    certs
        .as_ref()
        .and_then(|c| c.first())
        .expect("server must present a certificate")
}

// ===== 统一 serve 启动脚手架 =====

#[cfg(feature = "tls")]
async fn start_unified(
    protocols: Vec<potato::Proto>,
    setup: impl FnOnce(&mut potato::HttpServer) -> anyhow::Result<()>,
) -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    setup(&mut server)?;
    tokio::spawn(async move {
        let _ = server.serve(protocols).await;
    });
    sleep(Duration::from_millis(500)).await;
    Ok(port)
}

/// 明文 h1 单请求（裸 socket）
#[cfg(feature = "tls")]
async fn raw_get(port: u16, host: &str, path: &str) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

// ===== serve([Proto::...]) 显式协议清单 =====

#[cfg(feature = "tls")]
#[tokio::test]
async fn serve_http1_plaintext_list() -> anyhow::Result<()> {
    let port = start_unified(vec![potato::Proto::Http1], |_| Ok(())).await?;
    let raw = raw_get(port, "any.example.org", "/tls-shared").await?;
    assert!(raw.contains("tls-shared-ok"), "plain h1 miss: {raw}");
    Ok(())
}

// h2 请求面与 Https2 变体随 http2 feature（default features 无 http2，
// 本测试在 full 门下运行）
#[cfg(all(feature = "tls", feature = "http2"))]
#[tokio::test]
async fn serve_https1_https2_alpn_responds() -> anyhow::Result<()> {
    let (cert, key, der) = write_cert_files(vec!["localhost".to_string()], "alpn44")?;
    let port = start_unified(
        vec![potato::Proto::Https1, potato::Proto::Https2],
        |server| {
            server.cert("localhost", &cert, &key)?;
            Ok(())
        },
    )
    .await?;

    // ALPN 提供 h2 → 协商 h2 → h2 请求应答
    let (conn, negotiated, _) =
        tls_connect_sni(port, "localhost", vec![b"h2".to_vec(), b"http/1.1".to_vec()]).await?;
    assert_eq!(negotiated.as_deref(), Some(&b"h2"[..]), "alpn must pick h2");
    let (mut send_request, connection) = h2::client::handshake(conn).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = http::Request::builder()
        .uri("https://localhost/tls-shared")
        .body(())?;
    let (response, _req_body) = send_request.send_request(request, true)?;
    let response = timeout(Duration::from_secs(5), response).await??;
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    let mut recv = response.into_body();
    while let Some(chunk) = recv.data().await {
        body.extend_from_slice(&chunk?);
    }
    assert_eq!(body, b"tls-shared-ok", "h2 response body miss");

    // ALPN 仅提供 http/1.1 → 协商 http/1.1 → h1 请求应答
    let (negotiated, raw) = tls_h1_get(port, "localhost", "localhost", "/tls-shared").await?;
    assert_eq!(
        negotiated.as_deref(),
        Some(&b"http/1.1"[..]),
        "alpn must pick http/1.1"
    );
    assert!(raw.contains("tls-shared-ok"), "tls h1 response miss: {raw}");
    let _ = der;
    Ok(())
}

#[cfg(all(feature = "tls", feature = "http2"))]
#[tokio::test]
async fn serve_http1_https2_mixed_sniffing() -> anyhow::Result<()> {
    let (cert, key, _) = write_cert_files(vec!["localhost".to_string()], "mix44")?;
    let port = start_unified(
        vec![potato::Proto::Http1, potato::Proto::Https2],
        |server| {
            server.cert("localhost", &cert, &key)?;
            Ok(())
        },
    )
    .await?;

    // 明文 h1 连接（首字节非 0x16）→ 明文 h1 应答
    let raw = raw_get(port, "plain.example.org", "/tls-shared").await?;
    assert!(raw.contains("tls-shared-ok"), "plaintext fallthrough miss: {raw}");

    // TLS 连接（首字节 0x16）→ 握手 + ALPN h2 → h2 应答
    let (conn, negotiated, _) =
        tls_connect_sni(port, "localhost", vec![b"h2".to_vec(), b"http/1.1".to_vec()]).await?;
    assert_eq!(negotiated.as_deref(), Some(&b"h2"[..]));
    let (mut send_request, connection) = h2::client::handshake(conn).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = http::Request::builder()
        .uri("https://localhost/tls-shared")
        .body(())?;
    let (response, _) = send_request.send_request(request, true)?;
    let response = timeout(Duration::from_secs(5), response).await??;
    assert_eq!(response.status(), 200);
    Ok(())
}

#[cfg(all(feature = "tls", feature = "http2"))]
#[tokio::test]
async fn serve_http1_http2_preface_sniffing() -> anyhow::Result<()> {
    let port = start_unified(vec![potato::Proto::Http1, potato::Proto::Http2], |_| Ok(())).await?;

    // 明文 h1 → 应答
    let raw = raw_get(port, "any.example.org", "/tls-shared").await?;
    assert!(raw.contains("tls-shared-ok"), "h1 in mixed list miss: {raw}");

    // h2c prior knowledge（首行 PRI * HTTP/2.0）→ preface 嗅探分派 h2c
    let stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let (mut send_request, connection) = h2::client::handshake(stream).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = http::Request::builder()
        .uri("http://h2c.example.org/tls-shared")
        .body(())?;
    let (response, _) = send_request.send_request(request, true)?;
    let response = timeout(Duration::from_secs(5), response).await??;
    assert_eq!(response.status(), 200, "h2c sniffed request must succeed");
    let mut body = Vec::new();
    let mut recv = response.into_body();
    while let Some(chunk) = recv.data().await {
        body.extend_from_slice(&chunk?);
    }
    assert_eq!(body, b"tls-shared-ok", "h2c response body miss");
    Ok(())
}

#[cfg(all(feature = "tls", feature = "http3"))]
#[tokio::test]
async fn serve_http1_http3_unified_parallel() -> anyhow::Result<()> {
    use bytes::Buf;
    // 无证书清单：TCP 侧明文 h1 + UDP 侧 h3 rcgen 自签名兜底
    let port = start_unified(vec![potato::Proto::Http1, potato::Proto::Http3], |_| Ok(())).await?;

    // TCP 侧明文 h1 照常应答
    let raw = raw_get(port, "any.example.org", "/tls-shared").await?;
    assert!(raw.contains("tls-shared-ok"), "h1 beside h3 miss: {raw}");

    // UDP 侧 h3 请求（QUIC 必带 TLS；服务端自签名，客户端跳过校验）
    let provider = potato::crypto::default_crypto_provider_arc();
    let schemes = provider.signature_verification_algorithms.supported_schemes();
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAnyCert { schemes }))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h3".to_vec()];
    let mut endpoint =
        h3_quinn::quinn::Endpoint::client("[::]:0".parse()?).map_err(|e| anyhow::anyhow!("{e}"))?;
    endpoint.set_default_client_config(h3_quinn::quinn::ClientConfig::new(std::sync::Arc::new(
        h3_quinn::quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)?,
    )));
    let connecting = endpoint
        .connect(format!("127.0.0.1:{port}").parse()?, "localhost")
        .map_err(|e| anyhow::anyhow!("quic connect failed: {e}"))?;
    let quic_conn = timeout(Duration::from_secs(10), connecting).await??;
    let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(quic_conn))
        .await
        .map_err(|e| anyhow::anyhow!("h3 client init failed: {e}"))?;
    let driver_handle = tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });
    let req = http::Request::builder()
        .method("GET")
        .uri("https://localhost/h3-unified")
        .body(())?;
    let mut stream = send_request
        .send_request(req)
        .await
        .map_err(|e| anyhow::anyhow!("h3 send_request failed: {e}"))?;
    stream.finish().await?;
    let resp = timeout(Duration::from_secs(10), stream.recv_response()).await??;
    assert_eq!(resp.status(), http::StatusCode::OK);
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await? {
        body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }
    assert_eq!(body, b"h3-unified-ok".to_vec(), "h3 response body miss");
    driver_handle.abort();
    endpoint.wait_idle().await;
    Ok(())
}

// ===== 启动期校验 =====

#[cfg(feature = "tls")]
#[tokio::test]
async fn https_without_cert_fails_to_start() {
    let mut server = potato::HttpServer::new("127.0.0.1:0");
    let err = server
        .serve([potato::Proto::Https1])
        .await
        .expect_err("Https1 without certificate must fail");
    assert!(
        err.to_string().contains("cert"),
        "error must point at cert(): {err}"
    );
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn empty_protocol_list_fails_to_start() {
    let mut server = potato::HttpServer::new("127.0.0.1:0");
    let err = server
        .serve([])
        .await
        .expect_err("empty protocol list must fail");
    assert!(
        err.to_string().contains("empty"),
        "error must mention empty list: {err}"
    );
}

// ===== cert() 前置各形态 =====

#[cfg(feature = "tls")]
#[tokio::test]
async fn cert_host_forms_and_validation() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("127.0.0.1:0");

    // 单域名 / 域名数组 SAN / 通配 / "*" 默认证书：多张共存
    let (c1, k1, _) = write_cert_files(vec!["single.example.com".to_string()], "form1")?;
    server.cert("single.example.com", &c1, &k1)?;
    let (c2, k2, _) = write_cert_files(
        vec!["a.san.example.com".to_string(), "b.san.example.com".to_string()],
        "form2",
    )?;
    server.cert(["a.san.example.com", "b.san.example.com"], &c2, &k2)?;
    let (c3, k3, _) = write_cert_files(vec!["*.wild.example.com".to_string()], "form3")?;
    server.cert("*.wild.example.com", &c3, &k3)?;
    let (c4, k4, _) = write_cert_files(vec!["127.0.0.1".to_string()], "form4")?;
    server.cert("*", &c4, &k4)?;

    // 重复 "*" 报错
    let err = server.cert("*", &c4, &k4).expect_err("duplicate \"*\" must fail");
    assert!(
        err.to_string().contains("duplicate default certificate"),
        "duplicate star message miss: {err}"
    );

    // IP 字面量报错（IPv4 / IPv6）
    let err = server
        .cert("192.168.1.5", &c1, &k1)
        .expect_err("ip literal must fail");
    assert!(err.to_string().contains("IP literal"), "ip message miss: {err}");
    assert!(server.cert("::1", &c1, &k1).is_err(), "ipv6 literal must fail");

    // cert_bytes 内存注入往返
    let cert = gen_cert(vec!["mem.example.com".to_string()])?;
    server.cert_bytes(
        "mem.example.com",
        cert.cert.pem(),
        cert.signing_key.serialize_pem(),
    )?;
    Ok(())
}

// ===== 多证书 SNI 分发 / 回落 =====

#[cfg(feature = "tls")]
#[tokio::test]
async fn multi_cert_sni_dispatch() -> anyhow::Result<()> {
    let (cert_a, key_a, der_a) =
        write_cert_files(vec!["a.sni.example.com".to_string()], "snia")?;
    let (cert_b, key_b, der_b) =
        write_cert_files(vec!["b.sni.example.com".to_string()], "snib")?;
    let port = start_unified(
        vec![potato::Proto::Https1],
        |server| {
            server.cert("a.sni.example.com", &cert_a, &key_a)?;
            server.cert("b.sni.example.com", &cert_b, &key_b)?;
            Ok(())
        },
    )
    .await?;

    let (_, _, certs) = tls_connect_sni(port, "a.sni.example.com", vec![]).await?;
    assert_eq!(
        end_entity_cert(&certs),
        &der_a,
        "SNI a must receive cert A"
    );
    let (_, _, certs) = tls_connect_sni(port, "b.sni.example.com", vec![]).await?;
    assert_eq!(
        end_entity_cert(&certs),
        &der_b,
        "SNI b must receive cert B"
    );
    Ok(())
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn sni_missing_falls_back_to_default() -> anyhow::Result<()> {
    let (cert_a, key_a, der_a) =
        write_cert_files(vec!["a.fallback.example.com".to_string()], "fb1")?;
    let (cert_d, key_d, der_d) =
        write_cert_files(vec!["default.internal".to_string(), "127.0.0.1".to_string()], "fb2")?;
    let port = start_unified(
        vec![potato::Proto::Https1],
        |server| {
            server.cert("a.fallback.example.com", &cert_a, &key_a)?;
            server.cert("*", &cert_d, &key_d)?;
            Ok(())
        },
    )
    .await?;

    // SNI 未命中 → 默认证书
    let (_, _, certs) = tls_connect_sni(port, "unknown.example.net", vec![]).await?;
    assert_eq!(end_entity_cert(&certs), &der_d, "miss must fall to default");
    // SNI 命中 → 对应证书
    let (_, _, certs) = tls_connect_sni(port, "a.fallback.example.com", vec![]).await?;
    assert_eq!(end_entity_cert(&certs), &der_a, "hit must use exact cert");
    // 无 SNI（IP 直连 ServerName 不发 SNI，RFC 6066）→ 默认证书
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(
        no_verify_client_config(vec![])?,
    ));
    let stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let name = rustls::pki_types::ServerName::from(std::net::IpAddr::from([
        127, 0, 0, 1,
    ]))
    .to_owned();
    let conn = timeout(Duration::from_secs(5), connector.connect(name, stream)).await??;
    let certs = conn.get_ref().1.peer_certificates().map(|c| c.to_vec());
    assert_eq!(
        end_entity_cert(&certs),
        &der_d,
        "no-SNI (IP) connection must fall to default cert"
    );
    Ok(())
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn wildcard_cert_matches_single_label() -> anyhow::Result<()> {
    // 先登记一张精确证书（兼任缺省第一张/未命中回落），再登记通配证书
    let (cert_base, key_base, der_base) =
        write_cert_files(vec!["base.wildcard.com".to_string()], "wc0")?;
    let (cert_w, key_w, der_w) =
        write_cert_files(vec!["*.tenant.wildcard.com".to_string()], "wc1")?;
    let port = start_unified(
        vec![potato::Proto::Https1],
        |server| {
            server.cert("base.wildcard.com", &cert_base, &key_base)?;
            server.cert("*.tenant.wildcard.com", &cert_w, &key_w)?;
            Ok(())
        },
    )
    .await?;

    // 单层标签命中通配
    let (_, _, certs) = tls_connect_sni(port, "x.tenant.wildcard.com", vec![]).await?;
    assert_eq!(end_entity_cert(&certs), &der_w, "wildcard single-label miss");

    // 两层标签不命中通配 → 回落第一张（缺省默认），不得误用通配证书
    let (_, _, certs) = tls_connect_sni(port, "x.y.tenant.wildcard.com", vec![]).await?;
    assert_ne!(
        end_entity_cert(&certs),
        &der_w,
        "wildcard must not match two labels"
    );
    assert_eq!(
        end_entity_cert(&certs),
        &der_base,
        "two-label miss must fall back to the first certificate"
    );
    Ok(())
}

// ===== cert_bytes 换新 / watch_certs 热重载 =====

#[cfg(feature = "tls")]
#[tokio::test]
async fn cert_bytes_same_domain_replaces() -> anyhow::Result<()> {
    let first = gen_cert(vec!["swap.bytes.example.com".to_string()])?;
    let second = gen_cert(vec!["swap.bytes.example.com".to_string()])?;
    let der_first = first.cert.der().clone();
    let der_second = second.cert.der().clone();
    let port = start_unified(
        vec![potato::Proto::Https1],
        |server| {
            server.cert_bytes(
                "swap.bytes.example.com",
                first.cert.pem(),
                first.signing_key.serialize_pem(),
            )?;
            // 同域再次调用即换新
            server.cert_bytes(
                "swap.bytes.example.com",
                second.cert.pem(),
                second.signing_key.serialize_pem(),
            )?;
            Ok(())
        },
    )
    .await?;

    let (_, _, certs) = tls_connect_sni(port, "swap.bytes.example.com", vec![]).await?;
    assert_eq!(
        end_entity_cert(&certs),
        &der_second,
        "same-domain reinsert must serve the newer certificate"
    );
    let _ = der_first;
    Ok(())
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn watch_certs_hot_reload_swaps_table() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("potato_watch_certs_{}", get_test_port()));
    std::fs::create_dir_all(&dir)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");

    let v1 = gen_cert(vec!["watch.example.com".to_string()])?;
    let v2 = gen_cert(vec!["watch.example.com".to_string()])?;
    let der_v1 = v1.cert.der().clone();
    let der_v2 = v2.cert.der().clone();

    std::fs::write(&cert_path, v1.cert.pem())?;
    std::fs::write(&key_path, v1.signing_key.serialize_pem())?;

    let port = {
        let cert_path = cert_path.to_string_lossy().into_owned();
        let key_path = key_path.to_string_lossy().into_owned();
        start_unified(
            vec![potato::Proto::Https1],
            |server| {
                server.cert("watch.example.com", &cert_path, &key_path)?;
                server.watch_certs(true)?;
                Ok(())
            },
        )
        .await?
    };

    // 初次握手取 v1
    let (_, _, certs) = tls_connect_sni(port, "watch.example.com", vec![]).await?;
    assert_eq!(end_entity_cert(&certs), &der_v1, "initial cert must be v1");

    // 覆盖文件（mtime 轮询热重载 → 表整表替换 → 新握手取 v2）
    sleep(Duration::from_millis(1200)).await;
    std::fs::write(&cert_path, v2.cert.pem())?;
    std::fs::write(&key_path, v2.signing_key.serialize_pem())?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut got_v2 = false;
    while tokio::time::Instant::now() < deadline {
        sleep(Duration::from_millis(500)).await;
        match tls_connect_sni(port, "watch.example.com", vec![]).await {
            Ok((_, _, certs)) => {
                if end_entity_cert(&certs) == &der_v2 {
                    got_v2 = true;
                    break;
                }
            }
            Err(_) => continue,
        }
    }
    assert!(got_v2, "hot reload must serve the new certificate for new handshakes");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ===== ACME 组 / 一致性检查 =====

#[cfg(feature = "acme")]
#[tokio::test]
async fn cert_acme_wildcard_domain_rejected() {
    let mut server = potato::HttpServer::new("127.0.0.1:0");
    let err = server
        .cert_acme(["*.acme.example.com"], "mail@example.com")
        .expect_err("wildcard ACME group must fail (HTTP-01 cannot issue wildcards)");
    assert!(
        err.to_string().contains("wildcard"),
        "wildcard message miss: {err}"
    );
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn consistency_warning_is_not_blocking() -> anyhow::Result<()> {
    // 路由域名（consistency.example.com）无任何证书 → serve 启动期 warn
    // 一条但不阻断；明文清单照常应答（含域名路由本身）
    let port = start_unified(vec![potato::Proto::Http1], |_| Ok(())).await?;
    let raw = raw_get(port, "consistency.example.com", "/tls-consistency").await?;
    assert!(raw.contains("consistency-ok"), "domain route miss: {raw}");
    let raw = raw_get(port, "other.example.org", "/tls-shared").await?;
    assert!(raw.contains("tls-shared-ok"), "shared route miss: {raw}");
    Ok(())
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn plaintext_list_with_cert_warns_but_serves() -> anyhow::Result<()> {
    // 全明文清单 + 证书已设 → 启动期 warn「证书闲置」一条但不报错不阻断
    let cert = gen_cert(vec!["idle.example.com".to_string()])?;
    let port = start_unified(
        vec![potato::Proto::Http1],
        |server| {
            server.cert_bytes(
                "idle.example.com",
                cert.cert.pem(),
                cert.signing_key.serialize_pem(),
            )?;
            Ok(())
        },
    )
    .await?;
    let raw = raw_get(port, "idle.example.com", "/tls-shared").await?;
    assert!(raw.contains("tls-shared-ok"), "plain serve with idle certs miss: {raw}");
    Ok(())
}
