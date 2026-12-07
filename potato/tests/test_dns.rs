#![cfg(all(feature = "std", feature = "dns"))]
//! DNS 查询统一模块端到端测试。
//!
//! 覆盖：#[dns_query] 宏标注（窄形态文本 IP / 标准协议形态 DohRecord）、
//! 客户端 dns_query / dns_query_records（DoH GET 形态）、NXDOMAIN /
//! NODATA / SERVFAIL 分诊、Cache-Control 头、DnsServer UDP+TCP 往返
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
async fn dns_server_udp_roundtrip() {
    let port = next_test_port();
    let mut srv = potato::DnsServer::new(format!("127.0.0.1:{port}"));
    let stop = srv.shutdown_signal().unwrap();
    let task = tokio::spawn(async move {
        srv.serve(potato::dns::to_resolver(dns_query_resolver)).await
    });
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
    let task = tokio::spawn(async move {
        srv.serve(potato::dns::to_resolver(dns_query_full_resolver))
            .await
    });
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
