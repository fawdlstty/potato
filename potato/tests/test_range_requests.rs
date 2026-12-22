#![cfg(feature = "std")]
//! HTTP Range Requests（RFC 9110 §14）集成测试：
//! 1. 多区间 multipart/byteranges（内存路径）：每段 Content-Range + 载荷
//!    与源文件逐一对应，段序与区间序一致；
//! 2. 多区间流式路径（文件总量超过 max_body_bytes 上限时走 chunked 泵），
//!    语义与内存路径等价；
//! 3. 单区间/后缀区间 Content-Range 精确性；
//! 4. 全越界 → 416 + `Content-Range: bytes */{size}`；
//! 5. 语法非法（last-pos < first-pos 等）→ 整头忽略回 200 完整响应
//!    （RFC 9110 §14.1.1 invalid → ignore）；
//! 6. If-Range 不匹配 → 200 完整响应。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::{HttpResponseBody, HttpServer, ServerConfig};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(23700);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 内容模式化的大文件：第 i 字节 = (i % 251) as u8，任何区间切片都可独立验证。
fn patterned_content(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

struct StaticFixture {
    addr: String,
    handle: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

/// 起 h1 静态服务器：`/static/` → 临时目录。
async fn start_static_server() -> anyhow::Result<StaticFixture> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let dir = std::env::temp_dir().join(format!("potato-range-multipart-{port}"));
    fs::create_dir_all(&dir)?;
    let static_root = dir.canonicalize()?.to_string_lossy().to_string();
    let mut server = HttpServer::new(&addr);
    let _ = server.configure(|ctx| {
        ctx.use_location_route("/static/", static_root.clone(), false);
    });
    let handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(StaticFixture { addr, handle, dir })
}

impl Drop for StaticFixture {
    fn drop(&mut self) {
        self.handle.abort();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 解析 multipart/byteranges 响应体：按 boundary 逐段提取
/// `(Content-Range 值, 载荷)`。段载荷以 CRLF--boundary 收尾，CRLF 属界线
/// 分隔符，剥离。
fn parse_multipart_parts(body: &[u8], content_type: &str) -> Vec<(String, Vec<u8>)> {
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .expect("multipart content type must carry boundary");
    let boundary = boundary.split(';').next().unwrap_or(boundary);
    let delim = format!("--{boundary}");
    let mut parts = Vec::new();
    let mut rest = body;
    while let Some(pos) = find_sub(rest, delim.as_bytes()) {
        let after_delim = &rest[pos + delim.len()..];
        // 终界线 `--boundary--`：结束
        if after_delim.starts_with(b"--") {
            break;
        }
        let after_delim = after_delim.strip_prefix(b"\r\n").unwrap_or(after_delim);
        let head_end = find_sub(after_delim, b"\r\n\r\n").expect("part header terminator");
        let head = String::from_utf8_lossy(&after_delim[..head_end]).to_string();
        let full_payload = &after_delim[head_end + 4..];
        let next_delim = find_sub(full_payload, delim.as_bytes()).expect("next boundary");
        let payload = &full_payload[..next_delim - 2];
        let content_range = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("content-range:"))
            .map(|l| l["content-range:".len()..].trim().to_string())
            .expect("part must carry Content-Range");
        parts.push((content_range, payload.to_vec()));
        // 从下一界线处继续（含其前置 CRLF）
        rest = &full_payload[next_delim - 2..];
    }
    parts
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// 便捷 GET（带自定义头）。
async fn get_range(url: &str, range: &str, extra: &[(&str, &str)]) -> anyhow::Result<potato::HttpResponse> {
    let mut headers = vec![potato::Headers::Custom((
        "Range".to_string(),
        range.to_string(),
    ))];
    for (k, v) in extra {
        headers.push(potato::Headers::Custom((k.to_string(), v.to_string())));
    }
    potato::get(url, headers).await
}

fn body_bytes(res: potato::HttpResponse) -> Vec<u8> {
    // 客户端对普通（含 chunked）响应整读为 Data；Stream 仅 SSE 路径产生，
    // 本文件不涉 SSE
    match res.body {
        HttpResponseBody::Data(data) => data,
        HttpResponseBody::Static { data, .. } => data.to_vec(),
        HttpResponseBody::Stream(_) => panic!("unexpected stream body (SSE path)"),
    }
}

#[tokio::test]
async fn multi_range_materialized_multipart_byteranges() -> anyhow::Result<()> {
    let fixture = start_static_server().await?;
    let content = patterned_content(4096);
    fs::write(fixture.dir.join("multi.bin"), &content)?;

    let url = format!("http://{}/static/multi.bin", fixture.addr);
    let res = get_range(&url, "bytes=100-109, 0-9, 50-59", &[]).await?;
    assert_eq!(res.http_code, 206);
    let ct = res.get_header("Content-Type").unwrap_or("").to_string();
    assert!(
        ct.starts_with("multipart/byteranges; boundary="),
        "unexpected content type: {ct}"
    );
    assert_eq!(res.get_header("Accept-Ranges"), Some("bytes"));

    let body = body_bytes(res);
    // 乱序请求区间 → 服务端排序后按序产出：0-9 / 50-59 / 100-109
    let expected_ranges = [
        (0u64, 9u64),
        (50, 59),
        (100, 109),
    ];
    let parts = parse_multipart_parts(&body, &ct);
    assert_eq!(parts.len(), 3, "expected 3 parts, got {}", parts.len());
    for (i, (content_range, payload)) in parts.iter().enumerate() {
        let (s, e) = expected_ranges[i];
        assert_eq!(content_range, &format!("bytes {s}-{e}/4096"), "part {i}");
        assert_eq!(payload, &content[s as usize..=e as usize], "part {i} payload");
    }
    Ok(())
}

#[tokio::test]
async fn multi_range_streaming_over_limit_matches_materialized() -> anyhow::Result<()> {
    let fixture = start_static_server().await?;
    let content = patterned_content(512 * 1024);
    fs::write(fixture.dir.join("big.bin"), &content)?;

    // 全局上限临时压小以触发流式 multipart 路径（结束时还原）
    let original_limit = ServerConfig::get_max_body_bytes();
    ServerConfig::set_max_body_bytes(64 * 1024);
    let url = format!("http://{}/static/big.bin", fixture.addr);
    let requested = "bytes=300000-300999,10-19,100000-100099";
    let res = get_range(&url, requested, &[]).await;
    ServerConfig::set_max_body_bytes(original_limit);
    let res = res?;

    assert_eq!(res.http_code, 206);
    let ct = res.get_header("Content-Type").unwrap_or("").to_string();
    assert!(ct.starts_with("multipart/byteranges; boundary="));
    let body = body_bytes(res);
    let expected_ranges = [(10u64, 19u64), (100000u64, 100099u64), (300000u64, 300999u64)];
    let parts = parse_multipart_parts(&body, &ct);
    assert_eq!(parts.len(), 3);
    for (i, (content_range, payload)) in parts.iter().enumerate() {
        let (s, e) = expected_ranges[i];
        assert_eq!(content_range, &format!("bytes {s}-{e}/{}", content.len()));
        assert_eq!(payload, &content[s as usize..=e as usize]);
    }
    Ok(())
}

#[tokio::test]
async fn suffix_range_partial_content() -> anyhow::Result<()> {
    let fixture = start_static_server().await?;
    let content = patterned_content(1000);
    fs::write(fixture.dir.join("suffix.bin"), &content)?;

    let url = format!("http://{}/static/suffix.bin", fixture.addr);
    let res = get_range(&url, "bytes=-100", &[]).await?;
    assert_eq!(res.http_code, 206);
    assert_eq!(
        res.get_header("Content-Range"),
        Some("bytes 900-999/1000")
    );
    assert_eq!(body_bytes(res), content[900..]);
    Ok(())
}

#[tokio::test]
async fn unsatisfiable_returns_416_with_star_range() -> anyhow::Result<()> {
    let fixture = start_static_server().await?;
    fs::write(fixture.dir.join("four16.bin"), b"payload")?;

    let url = format!("http://{}/static/four16.bin", fixture.addr);
    let res = get_range(&url, "bytes=99999-", &[]).await?;
    assert_eq!(res.http_code, 416);
    assert_eq!(res.get_header("Content-Range"), Some("bytes */7"));
    Ok(())
}

#[tokio::test]
async fn invalid_range_spec_returns_full_200() -> anyhow::Result<()> {
    let fixture = start_static_server().await?;
    let content = b"invalid-range-body";
    fs::write(fixture.dir.join("invalid.bin"), content)?;

    let url = format!("http://{}/static/invalid.bin", fixture.addr);
    // last-pos < first-pos 属语法非法：整头忽略（RFC 9110 §14.1.1）→ 200
    let res = get_range(&url, "bytes=5-2", &[]).await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(body_bytes(res), content.to_vec());
    // 非法单位同样整头忽略
    let res = get_range(&url, "items=0-1", &[]).await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(body_bytes(res), content.to_vec());
    Ok(())
}

#[tokio::test]
async fn if_range_mismatch_serves_full() -> anyhow::Result<()> {
    let fixture = start_static_server().await?;
    let content = b"if-range-body-0123456789";
    fs::write(fixture.dir.join("ifr.bin"), content)?;

    let url = format!("http://{}/static/ifr.bin", fixture.addr);
    // If-Range 与实际 ETag 不符 → Range 失效，回 200 完整响应
    let res = get_range(&url, "bytes=0-3", &[("If-Range", "\"definitely-stale\"")]).await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(body_bytes(res), content.to_vec());
    Ok(())
}
