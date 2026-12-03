#![cfg(all(
    feature = "std",
    feature = "jsonrpc",
    feature = "mcp",
    feature = "a2a",
    feature = "mercure",
    feature = "tus",
    feature = "webrtc"
))]
//! 路径灵活性集成测试（红线二：挂载点即路径真源）。
//!
//! 覆盖：`use_mcp` / `use_jsonrpc` 的 `path` 参数覆盖 server 构造默认挂载
//! （同 server 重复注册时后写覆盖先写，构造默认路径不再接管）；webrtc
//! builder `ws_path` 覆盖后新路径接管 WS 信令握手、构造默认 "/ws" 不再
//! 接管；a2a / mercure / tus 的 `set_mount_path` 单元级覆盖（发现路径、
//! mercure-hub 发现 Link 头、tus Location 头与路径匹配同源生效）。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::jsonrpc::{rpc_handler_sync, JsonRpcServer};
use potato::mcp::{tool_handler_sync, McpServer};
use potato::mercure::MercureHub;
use potato::tus::{LocalFsStorage, TusServer};
use potato::a2a::A2aServer;
use potato::{HttpMethod, HttpRequest, HttpServer};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(21850);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

async fn spawn_server(addr: &str, configure: impl Fn(&mut potato::PipeContext)) -> anyhow::Result<()> {
    let mut server = HttpServer::new(addr);
    let _ = server.configure(configure);
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(())
}

// ---------- 裸 TCP HTTP 辅助（与 test_jsonrpc.rs 同款） ----------

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// 读一段响应：按 header 结束符或 Content-Length 收尾（101 握手响应无
/// body，读到 header 结束即返回）。
async fn read_response_head(stream: &mut TcpStream) -> anyhow::Result<(u16, String, Vec<u8>)> {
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
    let content_length: usize = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    let mut body: Vec<u8> = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "connection closed mid-body");
        body.extend_from_slice(&chunk[..n]);
    }
    Ok((status, head, body))
}

async fn send_raw(addr: &str, raw: &str) -> anyhow::Result<(u16, String, Value)> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw.as_bytes()).await?;
    let (status, head, body) = read_response_head(&mut stream).await?;
    let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Ok((status, head, json))
}

fn post_request(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: path.test\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn ws_handshake_request(path: &str) -> String {
    // Sec-WebSocket-Key 为 16 字节样本的 base64（24 字符），满足 RFC 6455
    format!(
        "GET {path} HTTP/1.1\r\nHost: path.test\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    )
}

fn response_header(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

// ---------- (a) use_mcp(path, server) ----------

/// use_mcp 指定 path 后请求在新路径被接管；构造默认路径不再接管（同
/// server 也注册过默认路径时后写覆盖先写）。
#[tokio::test]
async fn use_mcp_path_overrides_constructor_mount() -> anyhow::Result<()> {
    let mcp = {
        let mut mcp = McpServer::new("/mcp", "potato-path-flex", "0.1.0");
        mcp.tool(
            "echo",
            "回显",
            json!({"type": "object"}),
            tool_handler_sync(|_args| Ok(json!({"echo": "hi"}))),
        );
        Arc::new(mcp)
    };
    let addr = format!("127.0.0.1:{}", next_test_port());
    let mounted = mcp.clone();
    spawn_server(&addr, move |ctx| {
        // 同一 server 注册两次：后写（/mcp-flex）覆盖先写（/mcp）
        ctx.use_mcp("/mcp", mounted.clone());
        ctx.use_mcp("/mcp-flex", mounted.clone());
    })
    .await?;

    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18"},
    });
    let (status, head, body) = send_raw(&addr, &post_request("/mcp-flex", &init.to_string())).await?;
    assert_eq!(status, 200);
    assert_eq!(body["result"]["serverInfo"]["name"], "potato-path-flex");
    assert!(
        response_header(&head, "Mcp-Session-Id").is_some(),
        "initialize 响应应带会话 id"
    );

    // 构造默认路径 /mcp 不再接管：管线项虽有残留注册，但 server 挂载已
    // 被覆盖，请求回落普通路由 → 404
    let (status, _, _) = send_raw(&addr, &post_request("/mcp", &init.to_string())).await?;
    assert_eq!(status, 404);
    Ok(())
}

// ---------- (b) use_jsonrpc(path, server) ----------

/// use_jsonrpc 指定 path 后请求在新路径被接管；构造默认路径不再接管。
#[tokio::test]
async fn use_jsonrpc_path_overrides_constructor_mount() -> anyhow::Result<()> {
    let rpc = {
        let mut rpc = JsonRpcServer::new("/rpc");
        rpc.method(
            "add",
            rpc_handler_sync(|params| {
                let a = params.get("a").and_then(Value::as_i64).unwrap_or(0);
                let b = params.get("b").and_then(Value::as_i64).unwrap_or(0);
                Ok(json!({"sum": a + b}))
            }),
        );
        Arc::new(rpc)
    };
    let addr = format!("127.0.0.1:{}", next_test_port());
    let mounted = rpc.clone();
    spawn_server(&addr, move |ctx| {
        ctx.use_jsonrpc("/rpc", mounted.clone());
        ctx.use_jsonrpc("/rpc-moved", mounted.clone());
    })
    .await?;

    let add = json!({"jsonrpc": "2.0", "id": 1, "method": "add", "params": {"a": 2, "b": 40}});
    let (status, _, body) = send_raw(&addr, &post_request("/rpc-moved", &add.to_string())).await?;
    assert_eq!(status, 200);
    assert_eq!(body["result"]["sum"], 42);

    let (status, _, _) = send_raw(&addr, &post_request("/rpc", &add.to_string())).await?;
    assert_eq!(status, 404);
    Ok(())
}

// ---------- (c) webrtc builder ws_path 覆盖 ----------

/// ws_path("/rtc") 覆盖后 GET /rtc 接管信令（WS 握手 101）；构造默认
/// "/ws" 不再接管（回落普通路由 404）。
#[tokio::test]
async fn webrtc_ws_path_override_takes_over_signaling() -> anyhow::Result<()> {
    let addr = format!("127.0.0.1:{}", next_test_port());
    spawn_server(&addr, |ctx| {
        ctx.use_webrtc().ws_path("/rtc").finish();
    })
    .await?;

    // 新路径：握手升级成功（101 Switching Protocols）
    let mut stream = TcpStream::connect(&addr).await?;
    stream.write_all(ws_handshake_request("/rtc").as_bytes()).await?;
    let (status, head, _) = read_response_head(&mut stream).await?;
    assert_eq!(status, 101, "GET /rtc 应完成 WS 升级握手");
    assert!(
        response_header(&head, "Sec-WebSocket-Accept").is_some(),
        "101 响应应带 Sec-WebSocket-Accept"
    );
    drop(stream);

    // 构造默认 /ws 不再接管（本 server 从未注册 "/ws"，回落 404）
    let mut stream = TcpStream::connect(&addr).await?;
    stream.write_all(ws_handshake_request("/ws").as_bytes()).await?;
    let (status, _, _) = read_response_head(&mut stream).await?;
    assert_ne!(status, 101);
    assert_eq!(status, 404);
    Ok(())
}

// ---------- a2a / mercure / tus：set_mount_path 单元级覆盖 ----------

/// a2a：挂载覆盖后 `{mount}/.well-known/agent-card.json` 发现路径与挂载
/// 本体一并迁移，构造默认路径不再接管。
#[tokio::test]
async fn a2a_set_mount_path_moves_discovery_and_mount() {
    let a2a = Arc::new(A2aServer::new("/a2a", "demo-agent", "演示", "0.1.0"));
    a2a.set_mount_path("/agents");

    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = "/agents/.well-known/agent-card.json".into();
    let res = a2a.handle_request(&mut req).await.expect("发现路径应接管");
    assert_eq!(res.http_code, 200);

    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = "/a2a/.well-known/agent-card.json".into();
    assert!(
        a2a.handle_request(&mut req).await.is_none(),
        "构造默认发现路径应回落"
    );

    // 挂载本体（空 body POST → -32700 协议错误响应，接管证明）
    let mut req = HttpRequest::new();
    req.method = HttpMethod::POST;
    req.url_path = "/agents".into();
    assert!(a2a.handle_request(&mut req).await.is_some());
    let mut req = HttpRequest::new();
    req.method = HttpMethod::POST;
    req.url_path = "/a2a".into();
    assert!(a2a.handle_request(&mut req).await.is_none());
}

/// mercure：挂载覆盖后订阅/发布路径与 mercure-hub 发现 Link 头同源生效。
#[tokio::test]
async fn mercure_set_mount_path_moves_mount_and_link_header() {
    let mut hub = MercureHub::new("/hub", "path-flex-secret");
    hub.allow_anonymous(true, false);
    let hub = Arc::new(hub);
    hub.set_mount_path("/events");

    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = "/events".into();
    req.url_query_raw = Some("topic=news".into());
    let res = hub.handle_request(&mut req).await.expect("新挂载应接管");
    let link = res
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Link"))
        .map(|(_, v)| v.clone())
        .expect("订阅响应应带 mercure-hub Link");
    assert!(link.contains("/events"), "Link 头应读覆盖后的挂载: {link}");

    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = "/hub".into();
    req.url_query_raw = Some("topic=news".into());
    assert!(hub.handle_request(&mut req).await.is_none(), "构造默认挂载应回落");
}

/// tus：挂载覆盖后 OPTIONS 探测与 POST 创建（Location 头）一并迁移。
#[tokio::test]
async fn tus_set_mount_path_moves_mount_and_location_header() {
    let dir = std::env::temp_dir().join(format!("potato-path-flex-tus-{}", next_test_port()));
    let tus = Arc::new(TusServer::new("/files", LocalFsStorage::new(dir.clone())));
    tus.set_mount_path("/uploads");

    // OPTIONS 探测：新路径 204，旧默认回落
    let mut req = HttpRequest::new();
    req.method = HttpMethod::OPTIONS;
    req.url_path = "/uploads".into();
    let res = tus.handle_request(&mut req).await.expect("OPTIONS 新挂载应接管");
    assert_eq!(res.http_code, 204);

    let mut req = HttpRequest::new();
    req.method = HttpMethod::OPTIONS;
    req.url_path = "/files".into();
    assert!(tus.handle_request(&mut req).await.is_none(), "构造默认挂载应回落");

    // POST 创建：201 + Location 读覆盖后的挂载
    let mut req = HttpRequest::new();
    req.method = HttpMethod::POST;
    req.url_path = "/uploads".into();
    req.headers.insert("Upload-Length".into(), "10".into());
    let res = tus.handle_request(&mut req).await.expect("POST 新挂载应接管");
    assert_eq!(res.http_code, 201);
    let location = res
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Location"))
        .map(|(_, v)| v.clone())
        .expect("创建响应应带 Location");
    assert!(
        location.starts_with("/uploads/"),
        "Location 应读覆盖后的挂载: {location}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
