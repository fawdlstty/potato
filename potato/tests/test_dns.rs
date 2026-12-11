#![cfg(all(feature = "std", feature = "dns"))]
//! DNS 查询统一模块端到端测试。
//!
//! 覆盖：#[dns_query] 宏标注（窄形态文本 IP / 标准协议形态 DohRecord）、
//! 客户端 dns_query / dns_query_records（DoH GET 形态）、NXDOMAIN /
//! NODATA / SERVFAIL 分诊、Cache-Control 头、JSON API 形态
//! （Google/Cloudflare 风格 `?name=`）、DnsServer UDP+TCP 往返
//! （宏生成 resolver 复用）、shutdown 信号排空。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::dns::{DohRecord, RecordType};
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(28500);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 窄形态 handler：文本 IP（零分配），None = NXDOMAIN。
#[potato::dns_query("/dns-query")]
async fn dns_query(host: &str) -> Option<&'static str> {
    match host {
        "my.test" => Some("192.0.2.10"),
        "gw.test" => Some("192.0.2.11"),
        _ => None,
    }
}

/// 标准协议形态 handler：声明 RecordType 形参注入查询类型。
#[potato::dns_query("/dns-query-full")]
async fn dns_query_full(
    host: &str,
    rtype: RecordType,
) -> Option<Vec<DohRecord>> {
    match (host, rtype) {
        ("my.test", RecordType::A) => Some(vec!["192.0.2.10".into()]),
        ("my.test", RecordType::Txt) => Some(vec![DohRecord::txt(["v=spf1 -all"]).ttl(300)]),
        ("my.test", RecordType::Mx) => Some(vec![DohRecord::mx(10, "mx1.my.test")]),
        // NODATA 演示：域名存在但无该类型记录
        ("my.test", RecordType::Aaaa) => Some(vec![]),
        _ => None,
    }
}

/// Result 包装形态：Err 映射 SERVFAIL。
#[potato::dns_query("/dns-query-fail")]
async fn dns_query_fail(host: &str) -> anyhow::Result<Option<&'static str>> {
    match host {
        "boom.test" => Err(anyhow::anyhow!("resolver exploded")),
        "my.test" => Ok(Some("192.0.2.10")),
        _ => Ok(None),
    }
}

/// 等待端口就绪（快速轮询 TCP 连通）。
/// 单次探测套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
/// SYN 会被静默丢弃直到 OS 级超时，不设上限会把探测拖到 ~130s
async fn wait_port(port: u16) {
    for _ in 0..50 {
        let attempt = tokio::net::TcpStream::connect(("127.0.0.1", port));
        if tokio::time::timeout(Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("port {port} never became ready");
}

#[tokio::test]
async fn doh_client_roundtrip_narrow() {
    let port = next_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move { server.serve_http().await });
    wait_port(port).await;

    let url = format!("http://127.0.0.1:{port}/dns-query");
    // 命中：文本 IP 解析成 IPv4
    let ip = potato::dns_query(&url, "my.test").await.unwrap();
    assert_eq!(ip, Some(std::net::IpAddr::V4("192.0.2.10".parse().unwrap())));
    // NXDOMAIN
    let missing = potato::dns_query(&url, "no.test").await.unwrap();
    assert_eq!(missing, None);
    // 大小写不敏感（qname 统一小写）
    let upper = potato::dns_query(&url, "MY.TEST").await.unwrap();
    assert_eq!(upper, ip);
}

#[tokio::test]
async fn doh_client_records_and_nodata() {
    let port = next_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move { server.serve_http().await });
    wait_port(port).await;

    let url = format!("http://127.0.0.1:{port}/dns-query-full");
    // TXT 命中（TTL 300）
    let records = potato::dns_query_records(&url, "my.test", RecordType::Txt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].ttl, 300);
    // MX 命中
    let records = potato::dns_query_records(&url, "my.test", RecordType::Mx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(records.len(), 1);
    // NODATA：宽 handler 对 Aaaa 无记录
    let records = potato::dns_query_records(&url, "my.test", RecordType::Aaaa)
        .await
        .unwrap()
        .unwrap();
    assert!(records.is_empty());
    // NXDOMAIN
    let missing = potato::dns_query_records(&url, "no.test", RecordType::A)
        .await
        .unwrap();
    assert!(missing.is_none());
}

#[tokio::test]
async fn doh_result_wrapper_servfail() {
    let port = next_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move { server.serve_http().await });
    wait_port(port).await;

    let url = format!("http://127.0.0.1:{port}/dns-query-fail");
    // handler Err → SERVFAIL → 客户端 Err
    let err = potato::dns_query(&url, "boom.test").await;
    assert!(err.is_err());
    // Ok(None) → NXDOMAIN
    let missing = potato::dns_query(&url, "no.test").await.unwrap();
    assert_eq!(missing, None);
    // Ok(Some) 正常
    let ip = potato::dns_query(&url, "my.test").await.unwrap();
    assert!(ip.is_some());
}

#[tokio::test]
async fn doh_cache_control_on_get() {
    let port = next_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move { server.serve_http().await });
    wait_port(port).await;

    // GET 形态（dns_query 内部即 GET）：响应头带按 TTL 的 Cache-Control
    let dns_param = {
        // 构造 A 查询 wire 并 base64url（客户端同款路径，直接经
        // dns_query_records 验证头存在：这里改用原始 GET 校验响应头）
        use base64::Engine;
        let mut wire = vec![0u8, 0, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in "my.test".split('.') {
            wire.push(label.len() as u8);
            wire.extend_from_slice(label.as_bytes());
        }
        wire.extend_from_slice(&[0, 0, 1, 0, 0, 1]);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&wire)
    };
    let mut res = potato::get!(
        format!("http://127.0.0.1:{port}/dns-query?dns={dns_param}"),
        Accept = "application/dns-message"
    )
    .await
    .unwrap();
    assert_eq!(res.http_code, 200);
    let cache = res
        .headers
        .get("Cache-Control")
        .map(|v| v.to_string())
        .unwrap_or_default();
    assert_eq!(cache, "max-age=60", "GET 形态应带 Cache-Control: max-age=<TTL>");
    assert!(!res.body.data().await.is_empty());
}

#[tokio::test]
async fn doh_json_api_forms() {
    let port = next_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move { server.serve_http().await });
    wait_port(port).await;

    // JSON API 命中（Google/Cloudflare 风格 ?name=，无需任何额外标注）
    let mut res = potato::get!(
        format!("http://127.0.0.1:{port}/dns-query?name=my.test&type=A"),
        Accept = "application/dns-json"
    )
    .await
    .unwrap();
    assert_eq!(res.http_code, 200);
    let content_type = res
        .headers
        .get("Content-Type")
        .map(|v| v.to_string())
        .unwrap_or_default();
    assert_eq!(content_type, "application/dns-json");
    let body = res.body.data().await;
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    assert_eq!(v["Status"], 0);
    assert_eq!(v["RD"], true);
    assert_eq!(v["Question"][0]["name"], "my.test.");
    assert_eq!(v["Answer"][0]["data"], "192.0.2.10");

    // JSON NXDOMAIN：Status=3 无 Answer 键
    let mut res = potato::get!(
        format!("http://127.0.0.1:{port}/dns-query?name=no.test"),
        Accept = "application/dns-json"
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(res.body.data().await).unwrap();
    assert_eq!(v["Status"], 3);
    assert!(v.get("Answer").is_none());

    // type 名称形态（MX 走宽 handler 端点）
    let mut res = potato::get!(
        format!("http://127.0.0.1:{port}/dns-query-full?name=my.test&type=MX"),
        Accept = "application/dns-json"
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(res.body.data().await).unwrap();
    assert_eq!(v["Answer"][0]["data"], "10 mx1.my.test.");

    // 缺参数 → 400（JSON Accept 语义）
    let res = potato::get!(
        format!("http://127.0.0.1:{port}/dns-query"),
        Accept = "application/dns-json"
    )
    .await
    .unwrap();
    assert_eq!(res.http_code, 400);
}

#[tokio::test]
async fn dns_server_udp_roundtrip() {
    let port = next_test_port();
    let mut srv = potato::DnsServer::new(format!("127.0.0.1:{port}"));
    let stop = srv.shutdown_signal().unwrap();
    let task = tokio::spawn(async move { srv.serve().await });
    sleep(Duration::from_millis(150)).await;

    // 客户端经 dns:// UDP 往返（复用 #[dns_query] 的宏生成 resolver）
    let url = format!("dns://127.0.0.1:{port}");
    let ip = potato::dns_query(&url, "my.test").await.unwrap();
    assert_eq!(ip, Some(std::net::IpAddr::V4("192.0.2.10".parse().unwrap())));
    // NXDOMAIN 经 UDP 分诊为 None
    let missing = potato::dns_query(&url, "no.test").await.unwrap();
    assert_eq!(missing, None);

    // 优雅关闭：drop sender 触发 shutdown，serve 返回
    drop(stop);
    timeout(Duration::from_secs(3), task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn dns_server_tcp_roundtrip() {
    let port = next_test_port();
    let mut srv = potato::DnsServer::new(format!("127.0.0.1:{port}"));
    let task = tokio::spawn(async move { srv.serve().await });
    sleep(Duration::from_millis(150)).await;

    // TCP 直发 2 字节长度前缀的 A 查询（宽 handler，192.0.2.10）
    let mut query = vec![0xAB, 0xCD, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in "my.test".split('.') {
        query.push(label.len() as u8);
        query.extend_from_slice(label.as_bytes());
    }
    query.extend_from_slice(&[0, 0, 1, 0, 0, 1]); // QTYPE=A QCLASS=IN

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut framed = Vec::with_capacity(query.len() + 2);
    framed.extend_from_slice(&(query.len() as u16).to_be_bytes());
    framed.extend_from_slice(&query);
    stream.write_all(&framed).await.unwrap();

    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await.unwrap();
    let mut body = vec![0u8; u16::from_be_bytes(len_buf) as usize];
    stream.read_exact(&mut body).await.unwrap();
    // ID 回显 + RCODE=0 + ANCOUNT=1
    assert_eq!(&body[0..2], &[0xAB, 0xCD]);
    assert_eq!(body[3] & 0x0F, 0);
    assert_eq!(u16::from_be_bytes([body[6], body[7]]), 1);

    drop(stream);
    task.abort();
    let _ = task.await;
}

// ---------- DoT / DoQ（tls:// 与 quic:// 加密承载） ----------

/// 自签证书落盘（SAN 含 localhost 与 127.0.0.1；rcgen 自动识别 IP 形态）。
fn create_secure_dns_cert_files() -> anyhow::Result<(String, String)> {
    let cert = rcgen::generate_simple_self_signed(vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
    ])?;
    let temp_dir = std::env::temp_dir().join(format!("potato_secure_dns_test_{}", next_test_port()));
    std::fs::create_dir_all(&temp_dir)?;
    let cert_path = temp_dir.join("cert.pem");
    let key_path = temp_dir.join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem())?;
    std::fs::write(&key_path, cert.signing_key.serialize_pem())?;
    Ok((
        cert_path.to_string_lossy().into_owned(),
        key_path.to_string_lossy().into_owned(),
    ))
}

/// 测试用客户端 TLS 配置（自签证书场景跳过校验）。
fn insecure_client_tls() -> potato::client::ClientTlsConfig {
    potato::client::ClientTlsConfig::new().with_dangerous_skip_verification()
}

#[tokio::test]
async fn dot_server_roundtrip() {
    let (cert, key) = create_secure_dns_cert_files().unwrap();
    let port = next_test_port();
    let mut srv = potato::DotServer::new(format!("127.0.0.1:{port}"));
    let stop = srv.shutdown_signal().unwrap();
    let task = tokio::spawn(async move { srv.serve(&cert, &key).await });
    wait_port(port).await;

    // 客户端经 tls:// DoT 往返（复用 #[dns_query] 的宏生成 resolver）
    let tls = insecure_client_tls();
    let url = format!("tls://127.0.0.1:{port}");
    let ip = potato::dns_query_with_tls(&url, "my.test", Some(&tls))
        .await
        .unwrap();
    assert_eq!(ip, Some(std::net::IpAddr::V4("192.0.2.10".parse().unwrap())));
    // NXDOMAIN 经 DoT 分诊为 None
    let missing = potato::dns_query_with_tls(&url, "no.test", Some(&tls))
        .await
        .unwrap();
    assert_eq!(missing, None);
    // 指定记录类型形态（宽 handler 未注册进 inventory 首条，窄 resolver
    // 对 TXT 查询过滤为 NODATA → Some(空)）
    let records = potato::dns_query_records_with_tls(&url, "my.test", RecordType::Txt, Some(&tls))
        .await
        .unwrap();
    assert_eq!(records, Some(Vec::new()));

    // 优雅关闭：drop sender 触发 shutdown，serve 返回
    drop(stop);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[cfg(feature = "doq")]
#[tokio::test]
async fn doq_server_roundtrip() {
    let (cert, key) = create_secure_dns_cert_files().unwrap();
    let port = next_test_port();
    let mut srv = potato::DoqServer::new(format!("127.0.0.1:{port}"));
    let stop = srv.shutdown_signal().unwrap();
    let task = tokio::spawn(async move { srv.serve(&cert, &key).await });
    // QUIC 端口是 UDP，TCP 探测不适用：同 DnsServer UDP 测试用短等待
    sleep(Duration::from_millis(300)).await;

    // 客户端经 quic:// DoQ 往返（每查询一个 stream 事务）
    let tls = insecure_client_tls();
    let url = format!("quic://127.0.0.1:{port}");
    let ip = potato::dns_query_with_tls(&url, "my.test", Some(&tls))
        .await
        .unwrap();
    assert_eq!(ip, Some(std::net::IpAddr::V4("192.0.2.10".parse().unwrap())));
    // NXDOMAIN 经 DoQ 分诊为 None
    let missing = potato::dns_query_with_tls(&url, "no.test", Some(&tls))
        .await
        .unwrap();
    assert_eq!(missing, None);
    // TXT 查询 → 窄 resolver 过滤 NODATA → Some(空)
    let records = potato::dns_query_records_with_tls(&url, "my.test", RecordType::Txt, Some(&tls))
        .await
        .unwrap();
    assert_eq!(records, Some(Vec::new()));

    // 优雅关闭：drop sender 触发 shutdown，serve 返回
    drop(stop);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
