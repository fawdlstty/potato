#![cfg(all(feature = "std", feature = "webfinger"))]
//! WebFinger（RFC 7033）模块端到端测试。
//!
//! 覆盖：JRD 正常响应（subject 回显/aliases/properties/links、
//! application/jrd+json + CORS 头）、rel 参数过滤、%XX 编码解码、
//! resource 缺失/空值 400、未知资源 404、非 GET 405、路径不匹配
//! None 回落、异步 resolver、空 subject 回填查询原文。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::webfinger::{resolver_sync, LinkDescriptor, ResourceDescriptor, WebfingerServer};
use potato::{HttpMethod, HttpRequest, HttpServer};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(21680);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 演示 resolver：acct:alice@example.com 有完整描述（异步形态），
/// acct:bob@example.com 空 subject（服务端回填查询原文）。
fn demo_resolver() -> potato::webfinger::ResourceResolver {
    std::sync::Arc::new(|resource: &str| {
        let resource = resource.to_owned();
        Box::pin(async move {
            match resource.as_str() {
                "acct:alice@example.com" => Some(
                    ResourceDescriptor::new("acct:alice@example.com")
                        .alias("https://example.com/users/alice")
                        .property(
                            "http://webfinger.net/example/name",
                            "Alice Example",
                        )
                        .link(
                            LinkDescriptor::new("http://webfinger.net/rel/profile-page")
                                .href("https://example.com/users/alice")
                                .type_("text/html"),
                        )
                        .link(
                            LinkDescriptor::new("self")
                                .href("https://example.com/api/alice")
                                .type_("application/activity+json"),
                        ),
                ),
                "acct:bob@example.com" => Some(ResourceDescriptor::default()),
                _ => None,
            }
        })
    })
}

/// 起一个挂了 WebfingerServer（经 use_webfinger 管线项）的 HTTP 服务。
async fn start_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", next_test_port());
    let mut wf = WebfingerServer::new();
    wf.on_resource(demo_resolver());
    let mut server = HttpServer::new(&addr);
    let mounted = std::sync::Arc::new(wf);
    let _ = server.configure(move |ctx| {
        let mounted = mounted.clone();
        ctx.use_webfinger(mounted);
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(addr)
}

struct RawResp {
    status: u16,
    headers: String,
    body: String,
}

impl RawResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case(name) {
                Some(value.trim())
            } else {
                None
            }
        })
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// 读完整 HTTP 响应：按 Content-Length 收尾（服务端 keep-alive 不关连接）。
async fn read_full_response(stream: &mut TcpStream) -> anyhow::Result<RawResp> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find_sub(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "connection closed before response headers complete");
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("bad status line: {head}"))?;
    let lower = head.to_ascii_lowercase();
    let content_length: usize = lower
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "connection closed mid-body");
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(RawResp {
        status,
        headers: head,
        body: String::from_utf8_lossy(&buf[header_end..]).into_owned(),
    })
}

async fn send_raw(addr: &str, raw: &str) -> anyhow::Result<RawResp> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw.as_bytes()).await?;
    read_full_response(&mut stream).await
}

fn build_request(method: &str, path: &str) -> String {
    format!("{method} {path} HTTP/1.1\r\nHost: wf.test\r\nConnection: close\r\n\r\n")
}

const WF_PATH: &str = "/.well-known/webfinger";

/// 正常查询：200 + application/jrd+json + CORS + 完整 JRD 字段。
#[tokio::test]
async fn resource_lookup_returns_jrd() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let resp = send_raw(
        &addr,
        &build_request("GET", &format!("{WF_PATH}?resource=acct:alice@example.com")),
    )
    .await?;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-type"), Some("application/jrd+json"));
    assert_eq!(resp.header("access-control-allow-origin"), Some("*"));

    let body = resp.json();
    assert_eq!(body["subject"], "acct:alice@example.com");
    assert_eq!(body["aliases"][0], "https://example.com/users/alice");
    assert_eq!(body["properties"]["http://webfinger.net/example/name"], "Alice Example");
    let links = body["links"].as_array().ok_or_else(|| anyhow::anyhow!("links missing: {body}"))?;
    assert_eq!(links.len(), 2);
    assert_eq!(links[0]["rel"], "http://webfinger.net/rel/profile-page");
    assert_eq!(links[0]["href"], "https://example.com/users/alice");
    assert_eq!(links[0]["type"], "text/html");
    assert_eq!(links[1]["rel"], "self");
    assert_eq!(links[1]["type"], "application/activity+json");
    Ok(())
}

/// rel 参数过滤：只留命中的 link；无命中时省略 links 字段。
#[tokio::test]
async fn rel_parameter_filters_links() -> anyhow::Result<()> {
    let addr = start_server().await?;

    let resp = send_raw(
        &addr,
        &build_request(
            "GET",
            &format!("{WF_PATH}?resource=acct:alice@example.com&rel=self"),
        ),
    )
    .await?;
    let body = resp.json();
    let links = body["links"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["rel"], "self");

    // rel 可重复出现（并集语义）
    let resp = send_raw(
        &addr,
        &build_request(
            "GET",
            &format!(
                "{WF_PATH}?resource=acct:alice@example.com&rel=self&rel=http%3A%2F%2Fwebfinger.net%2Frel%2Fprofile-page"
            ),
        ),
    )
    .await?;
    assert_eq!(resp.json()["links"].as_array().unwrap().len(), 2);

    // 无命中 → links 字段省略
    let resp = send_raw(
        &addr,
        &build_request(
            "GET",
            &format!("{WF_PATH}?resource=acct:alice@example.com&rel=nonexistent"),
        ),
    )
    .await?;
    let body = resp.json();
    assert!(body.get("links").is_none(), "无命中 links 应省略: {body}");
    assert_eq!(body["subject"], "acct:alice@example.com");
    Ok(())
}

/// %XX 编码的 resource 参数解码后交 resolver。
#[tokio::test]
async fn percent_encoded_resource_decoded() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let resp = send_raw(
        &addr,
        &build_request("GET", &format!("{WF_PATH}?resource=acct%3Aalice%40example.com")),
    )
    .await?;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["subject"], "acct:alice@example.com");
    Ok(())
}

/// 空 subject 的描述由服务端回填查询原文。
#[tokio::test]
async fn empty_subject_backfilled_with_query() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let resp = send_raw(
        &addr,
        &build_request("GET", &format!("{WF_PATH}?resource=acct:bob@example.com")),
    )
    .await?;
    assert_eq!(resp.status, 200);
    let body = resp.json();
    assert_eq!(body["subject"], "acct:bob@example.com");
    // 空描述的 aliases/properties/links 均省略
    assert!(body.get("aliases").is_none());
    assert!(body.get("properties").is_none());
    assert!(body.get("links").is_none());
    Ok(())
}

/// resource 缺失/空值 → 400；未知资源 → 404。
#[tokio::test]
async fn missing_and_unknown_resource() -> anyhow::Result<()> {
    let addr = start_server().await?;

    let resp = send_raw(&addr, &build_request("GET", WF_PATH)).await?;
    assert_eq!(resp.status, 400);

    let resp = send_raw(&addr, &build_request("GET", &format!("{WF_PATH}?rel=self"))).await?;
    assert_eq!(resp.status, 400);

    let resp = send_raw(&addr, &build_request("GET", &format!("{WF_PATH}?resource="))).await?;
    assert_eq!(resp.status, 400);

    let resp = send_raw(
        &addr,
        &build_request("GET", &format!("{WF_PATH}?resource=acct:ghost@example.com")),
    )
    .await?;
    assert_eq!(resp.status, 404);
    Ok(())
}

/// 读响应头（HEAD 响应有 Content-Length 无 body，不能按 CL 读 body）。
async fn read_head_only(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(pos) = find_sub(&buf, b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&buf[..pos + 4]).into_owned());
        }
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "connection closed before response headers complete");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// 非 GET → 405；路径不匹配 → None 回落普通路由（同步 resolver 形态）。
#[tokio::test]
async fn method_not_allowed_and_fallthrough() -> anyhow::Result<()> {
    let addr = start_server().await?;

    let resp = send_raw(&addr, &build_request("POST", WF_PATH)).await?;
    assert_eq!(resp.status, 405);
    // HEAD 响应无 body，只读状态行
    let mut stream = TcpStream::connect(&addr).await?;
    stream.write_all(build_request("HEAD", WF_PATH).as_bytes()).await?;
    let head = read_head_only(&mut stream).await?;
    assert!(head.starts_with("HTTP/1.1 405"), "HEAD should be 405: {head}");

    let mut wf = WebfingerServer::new();
    wf.on_resource(resolver_sync(|resource| {
        (resource == "acct:sync@example.com").then(|| ResourceDescriptor::new("acct:sync@example.com"))
    }));
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = "/other".into();
    assert!(wf.handle_request(&mut req).await.is_none());

    req.url_path = WF_PATH.into();
    req.url_query_raw = Some("resource=acct:sync@example.com".into());
    let res = wf.handle_request(&mut req).await.expect("mounted path should handle");
    assert_eq!(res.http_code, 200);
    Ok(())
}
