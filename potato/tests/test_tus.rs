#![cfg(all(feature = "std", feature = "tus"))]
//! tus 1.0.0 端到端测试：HTTP 层手写请求断言（TcpStream 直连，参考
//! test_pipeline_flush 模式）。覆盖：OPTIONS 发现、POST 创建 201 +
//! Location、PATCH 两段追加 + offset 409 分支、HEAD 查询、DELETE 后 404、
//! 错误 Content-Type 415、版本 412、超限 413、defer-length 补声明、
//! 挂载外路径回落、LocalFsStorage 路径穿越 id 拒绝。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::tus::{LocalFsStorage, TusServer, TusStorage};
use potato::HttpServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(21800);

const READ_TIMEOUT: Duration = Duration::from_secs(5);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 响应解析产物：状态行 + 小写头名 -> 值。
struct RawResponse {
    status: String,
    headers: std::collections::HashMap<String, String>,
}

fn split_head(buf: &[u8]) -> Option<(String, std::collections::HashMap<String, String>)> {
    let pos = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..pos]);
    let mut lines = head.lines();
    let status = lines.next()?.to_string();
    let mut headers = std::collections::HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((status, headers))
}

/// 单发一收：写请求，读到 Content-Length 齐整或连接关闭为止。HEAD 响应
/// 无 body（Content-Length 仅是假想长度），读到头即结束。
async fn http_exchange(addr: &str, request: impl AsRef<[u8]>) -> anyhow::Result<RawResponse> {
    let request = request.as_ref();
    let is_head = request.starts_with(b"HEAD ");
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some((_, headers)) = split_head(&buf) {
            let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(0) + 4;
            if is_head {
                break;
            }
            let content_length = headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head_end + content_length {
                break;
            }
        }
    }
    let (status, headers) = split_head(&buf).ok_or_else(|| anyhow::anyhow!("no response head"))?;
    Ok(RawResponse { status, headers })
}

/// 每测试独立临时目录（端口计数保证唯一），末尾自行清理。
fn make_storage_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "potato-tus-{}-{}-{}",
        std::process::id(),
        tag,
        get_test_port()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 启动挂载 tus 服务的测试服务器，返回 (地址, 服务句柄, 存储目录)。
async fn start_tus_server(
    tag: &str,
    max_size: Option<u64>,
) -> anyhow::Result<(String, Arc<TusServer<LocalFsStorage>>, PathBuf)> {
    let dir = make_storage_dir(tag);
    let mut tus = TusServer::new("/files", LocalFsStorage::new(dir.clone()));
    if let Some(max) = max_size {
        tus.with_max_size(max);
    }
    let tus = Arc::new(tus);
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = HttpServer::new(&addr);
    let _ = server.configure({
        let tus = tus.clone();
        move |ctx| {
            let tus = tus.clone();
            ctx.use_custom_async(move |req| {
                let tus = tus.clone();
                Box::pin(async move { tus.handle_request(req).await })
            });
        }
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((addr, tus, dir))
}

async fn create_upload(
    addr: &str,
    length: Option<u64>,
    defer: bool,
    metadata: Option<&str>,
    version: Option<&str>,
) -> anyhow::Result<RawResponse> {
    let mut req = String::from("POST /files HTTP/1.1\r\nHost: tus.test\r\n");
    if let Some(v) = version {
        req.push_str(&format!("Tus-Resumable: {v}\r\n"));
    }
    if let Some(l) = length {
        req.push_str(&format!("Upload-Length: {l}\r\n"));
    }
    if defer {
        req.push_str("Upload-Defer-Length: 1\r\n");
    }
    if let Some(m) = metadata {
        req.push_str(&format!("Upload-Metadata: {m}\r\n"));
    }
    req.push_str("Content-Length: 0\r\n\r\n");
    http_exchange(addr, req.as_bytes()).await
}

fn patch_request(target: &str, offset: u64, body: &[u8], content_type: &str) -> Vec<u8> {
    let head = format!(
        "PATCH {target} HTTP/1.1\r\nHost: tus.test\r\nTus-Resumable: 1.0.0\r\nUpload-Offset: {offset}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn simple_request(method: &str, target: &str, extra: &str) -> Vec<u8> {
    format!(
        "{method} {target} HTTP/1.1\r\nHost: tus.test\r\nTus-Resumable: 1.0.0\r\n{extra}\r\n"
    )
    .into_bytes()
}

/// OPTIONS 能力发现：204 + Tus-Version / Tus-Extension(termination) /
/// Tus-Max-Size / Tus-Resumable。
#[tokio::test]
async fn options_discovery() -> anyhow::Result<()> {
    let (addr, _tus, dir) = start_tus_server("options", Some(1024)).await?;
    let res = http_exchange(&addr, b"OPTIONS /files HTTP/1.1\r\nHost: tus.test\r\n\r\n").await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("tus-version").map(String::as_str), Some("1.0.0"));
    assert_eq!(res.headers.get("tus-resumable").map(String::as_str), Some("1.0.0"));
    assert_eq!(res.headers.get("tus-extension").map(String::as_str), Some("termination"));
    assert_eq!(res.headers.get("tus-max-size").map(String::as_str), Some("1024"));
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// 完整生命周期：创建（201 + Location）→ 两段 PATCH 追加 → HEAD 进度
/// → DELETE → 404。
#[tokio::test]
async fn create_patch_head_delete_full_flow() -> anyhow::Result<()> {
    let (addr, tus, dir) = start_tus_server("flow", None).await?;

    let res = create_upload(&addr, Some(10), false, Some("filename d29ybGQ="), None).await?;
    assert!(res.status.contains(" 201 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("tus-resumable").map(String::as_str), Some("1.0.0"));
    let location = res
        .headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Location header"))?;
    assert!(location.starts_with("/files/"), "unexpected Location: {location}");
    let id = location["/files/".len()..].to_string();

    // HEAD 初始态
    let res = http_exchange(&addr, &simple_request("HEAD", &location, "")).await?;
    assert!(res.status.contains(" 200 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("upload-offset").map(String::as_str), Some("0"));
    assert_eq!(res.headers.get("upload-length").map(String::as_str), Some("10"));
    assert_eq!(res.headers.get("cache-control").map(String::as_str), Some("no-store"));

    // 两段追加
    let res = http_exchange(&addr, &patch_request(&location, 0, b"hello", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("upload-offset").map(String::as_str), Some("5"));
    let res = http_exchange(&addr, &patch_request(&location, 5, b"world", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("upload-offset").map(String::as_str), Some("10"));

    // HEAD 完成态
    let res = http_exchange(&addr, &simple_request("HEAD", &location, "")).await?;
    assert_eq!(res.headers.get("upload-offset").map(String::as_str), Some("10"));
    assert_eq!(res.headers.get("upload-length").map(String::as_str), Some("10"));

    // 存储侧读回全量数据
    let data = tus.storage().read_all(&id).await?.expect("uploaded data");
    assert_eq!(data, b"helloworld");

    // DELETE → 204；HEAD → 404；重复 DELETE → 404
    let res = http_exchange(&addr, &simple_request("DELETE", &location, "")).await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    let res = http_exchange(&addr, &simple_request("HEAD", &location, "")).await?;
    assert!(res.status.contains(" 404 "), "unexpected status: {}", res.status);
    let res = http_exchange(&addr, &simple_request("DELETE", &location, "")).await?;
    assert!(res.status.contains(" 404 "), "unexpected status: {}", res.status);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// PATCH 协议错误分支：错误 Content-Type → 415；Upload-Offset 与当前
/// offset 不等 → 409；缺失 Upload-Offset → 400；未知 id → 404。
#[tokio::test]
async fn patch_protocol_errors() -> anyhow::Result<()> {
    let (addr, _tus, dir) = start_tus_server("errors", None).await?;
    let res = create_upload(&addr, Some(10), false, None, None).await?;
    assert!(res.status.contains(" 201 "), "unexpected status: {}", res.status);
    let location = res
        .headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Location header"))?;

    // 错误 Content-Type → 415（未产生副作用）
    let res = http_exchange(&addr, &patch_request(&location, 0, b"hello", "text/plain")).await?;
    assert!(res.status.contains(" 415 "), "unexpected status: {}", res.status);

    // offset 不等当前值 → 409
    let res = http_exchange(&addr, &patch_request(&location, 5, b"hello", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 409 "), "unexpected status: {}", res.status);

    // 缺失 Upload-Offset → 400
    let req = format!(
        "PATCH {location} HTTP/1.1\r\nHost: tus.test\r\nTus-Resumable: 1.0.0\r\nContent-Type: application/offset+octet-stream\r\nContent-Length: 2\r\n\r\nhi"
    );
    let res = http_exchange(&addr, req.as_bytes()).await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);

    // 正常追加到 offset 5 后，回退 offset → 409
    let res = http_exchange(&addr, &patch_request(&location, 0, b"hello", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    let res = http_exchange(&addr, &patch_request(&location, 3, b"XX", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 409 "), "unexpected status: {}", res.status);

    // 未知 id → 404
    let res = http_exchange(&addr, &patch_request("/files/no-such-id", 0, b"hi", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 404 "), "unexpected status: {}", res.status);
    let res = http_exchange(&addr, &simple_request("HEAD", "/files/no-such-id", "")).await?;
    assert!(res.status.contains(" 404 "), "unexpected status: {}", res.status);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// defer-length：POST Upload-Defer-Length: 1 → PATCH 首包补 Upload-Length
/// 声明 → HEAD 可见 → 传满后读回全量。
#[tokio::test]
async fn defer_length_flow() -> anyhow::Result<()> {
    let (addr, tus, dir) = start_tus_server("defer", None).await?;
    let res = create_upload(&addr, None, true, None, None).await?;
    assert!(res.status.contains(" 201 "), "unexpected status: {}", res.status);
    let location = res
        .headers
        .get("location")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing Location header"))?;

    // 声明前 HEAD：无 Upload-Length
    let res = http_exchange(&addr, &simple_request("HEAD", &location, "")).await?;
    assert!(!res.headers.contains_key("upload-length"), "length declared early");

    // 首包带 Upload-Length 补声明
    let req = format!(
        "PATCH {location} HTTP/1.1\r\nHost: tus.test\r\nTus-Resumable: 1.0.0\r\nUpload-Offset: 0\r\nUpload-Length: 6\r\nContent-Type: application/offset+octet-stream\r\nContent-Length: 3\r\n\r\nabc"
    );
    let res = http_exchange(&addr, req.as_bytes()).await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("upload-offset").map(String::as_str), Some("3"));

    let res = http_exchange(&addr, &simple_request("HEAD", &location, "")).await?;
    assert_eq!(res.headers.get("upload-length").map(String::as_str), Some("6"));

    let res = http_exchange(&addr, &patch_request(&location, 3, b"def", "application/offset+octet-stream")).await?;
    assert!(res.status.contains(" 204 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("upload-offset").map(String::as_str), Some("6"));

    let data = tus.storage().read_all("nope").await?;
    assert!(data.is_none(), "unknown id should read None");
    let id = location["/files/".len()..].to_string();
    let data = tus.storage().read_all(&id).await?.expect("uploaded data");
    assert_eq!(data, b"abcdef");
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// 创建参数校验：Upload-Length 与 Upload-Defer-Length 互斥 → 400；两者
/// 皆缺 → 400；Upload-Length 非数字 → 400；非法 Upload-Metadata → 400。
#[tokio::test]
async fn create_validation_errors() -> anyhow::Result<()> {
    let (addr, _tus, dir) = start_tus_server("create-errors", None).await?;

    let res = create_upload(&addr, Some(10), true, None, None).await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);

    let res = create_upload(&addr, None, false, None, None).await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);

    let res = create_upload(&addr, Some(10), false, Some("filename ###"), None).await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);

    // 非数字 Upload-Length
    let req = "POST /files HTTP/1.1\r\nHost: tus.test\r\nUpload-Length: abc\r\nContent-Length: 0\r\n\r\n";
    let res = http_exchange(&addr, req.as_bytes()).await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);

    // 合法 metadata 正常创建
    let res = create_upload(&addr, Some(3), false, Some("filename dGVzdA=="), None).await?;
    assert!(res.status.contains(" 201 "), "unexpected status: {}", res.status);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// 超过 Tus-Max-Size → 413。
#[tokio::test]
async fn max_size_enforced() -> anyhow::Result<()> {
    let (addr, _tus, dir) = start_tus_server("maxsize", Some(8)).await?;
    let res = create_upload(&addr, Some(100), false, None, None).await?;
    assert!(res.status.contains(" 413 "), "unexpected status: {}", res.status);
    let res = create_upload(&addr, Some(8), false, None, None).await?;
    assert!(res.status.contains(" 201 "), "unexpected status: {}", res.status);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Tus-Resumable 版本不匹配 → 412（缺失则宽容放行）。
#[tokio::test]
async fn version_mismatch_412() -> anyhow::Result<()> {
    let (addr, _tus, dir) = start_tus_server("version", None).await?;
    let res = http_exchange(
        &addr,
        b"OPTIONS /files HTTP/1.1\r\nHost: tus.test\r\nTus-Resumable: 0.2.2\r\n\r\n",
    )
    .await?;
    assert!(res.status.contains(" 412 "), "unexpected status: {}", res.status);
    let res = create_upload(&addr, Some(1), false, None, Some("0.2.2")).await?;
    assert!(res.status.contains(" 412 "), "unexpected status: {}", res.status);
    // 缺失 Tus-Resumable 头宽容放行（OPTIONS 用例已覆盖成功路径）
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// 挂载外路径不接管：前缀相似路径与陌生路径均回落路由（无 Tus-Resumable
/// 头）；挂载点本体收到 GET → 405（挂载接管）。
#[tokio::test]
async fn non_mount_paths_fall_through() -> anyhow::Result<()> {
    let (addr, _tus, dir) = start_tus_server("nonmount", None).await?;

    // 前缀相似（/filesabc）不属于本挂载 → None 回落
    let res = http_exchange(&addr, b"GET /filesabc HTTP/1.1\r\nHost: tus.test\r\n\r\n").await?;
    assert!(!res.headers.contains_key("tus-resumable"), "should not be handled by tus");
    // 深层路径（/files/a/b）不接管
    let res = http_exchange(&addr, b"GET /files/a/b HTTP/1.1\r\nHost: tus.test\r\n\r\n").await?;
    assert!(!res.headers.contains_key("tus-resumable"), "should not be handled by tus");
    // 陌生路径不接管
    let res = http_exchange(&addr, b"GET /other HTTP/1.1\r\nHost: tus.test\r\n\r\n").await?;
    assert!(!res.headers.contains_key("tus-resumable"), "should not be handled by tus");
    // 挂载本体 GET → 405（带 Tus-Resumable，挂载已接管）
    let res = http_exchange(&addr, b"GET /files HTTP/1.1\r\nHost: tus.test\r\n\r\n").await?;
    assert!(res.status.contains(" 405 "), "unexpected status: {}", res.status);
    assert_eq!(res.headers.get("tus-resumable").map(String::as_str), Some("1.0.0"));
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// LocalFsStorage 路径穿越 id 拒绝：仅允许 [A-Za-z0-9_-]；offset/长度
/// 防御性校验；remove 后 status 为 None。
#[tokio::test]
async fn local_fs_storage_rejects_path_traversal() -> anyhow::Result<()> {
    let dir = make_storage_dir("traversal");
    let storage = LocalFsStorage::new(&dir);

    assert!(storage.create("../escape", Some(1), None).await.is_err());
    assert!(storage.create("a/b", Some(1), None).await.is_err());
    assert!(storage.create("..", Some(1), None).await.is_err());
    assert!(storage.create("", Some(1), None).await.is_err());
    assert!(storage.create("has space", Some(1), None).await.is_err());
    assert!(storage.create("ok_id-1", Some(4), None).await.is_ok());

    // offset 不匹配（存储层防御）
    assert!(storage.append("ok_id-1", 1, b"x").await.is_err());
    let new_offset = storage.append("ok_id-1", 0, b"data").await?;
    assert_eq!(new_offset, 4);
    let status = storage.status("ok_id-1").await?.expect("upload exists");
    assert_eq!(status, (4, Some(4)));
    let data = storage.read_all("ok_id-1").await?.expect("uploaded data");
    assert_eq!(data, b"data");

    // 超声明长度 append → Err
    storage.create("overrun", Some(2), None).await?;
    assert!(storage.append("overrun", 0, b"xxx").await.is_err());

    // remove 后 status/read_all 为 None
    storage.remove("ok_id-1").await?;
    assert!(storage.status("ok_id-1").await?.is_none());
    assert!(storage.read_all("ok_id-1").await?.is_none());
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
