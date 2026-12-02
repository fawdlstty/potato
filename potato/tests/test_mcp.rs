#![cfg(all(feature = "std", feature = "mcp"))]
//! MCP（Model Context Protocol）Streamable HTTP 传输模块端到端测试。
//!
//! 覆盖 2025-06-18 传输行为：initialize 握手与会话头、无效会话 404、
//! 通知 202、tools/list、tools/call 成败两态、ping、未知 method -32601、
//! 解析失败 -32700、batch -32600、resources 读取、DELETE 会话终止、
//! GET 保活 SSE 与路径不匹配回落。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::mcp::{tool_handler_sync, McpServer};
use potato::{HttpMethod, HttpRequest, HttpServer};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(21600);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 注册演示工具/资源/提示词的服务端。
fn demo_server() -> Arc<McpServer> {
    let mut mcp = McpServer::new("/mcp", "potato-mcp-test", "0.1.0");
    mcp.instructions("测试服务器：覆盖工具/资源/提示词基础能力。");
    mcp.tool(
        "echo",
        "回显输入消息",
        json!({"type": "object", "properties": {"message": {"type": "string"}}}),
        tool_handler_sync(|args| {
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Ok(json!({"echo": message}))
        }),
    );
    mcp.tool(
        "fail_always",
        "恒定返回业务失败的演示工具",
        json!({"type": "object"}),
        tool_handler_sync(|_args| Err("boom: business failure".to_owned())),
    );
    mcp.resource(
        "file:///docs/readme.md",
        "readme",
        "text/markdown",
        "# potato mcp\n静态资源正文。",
    );
    mcp.prompt(
        "greet",
        "问候模板",
        vec![json!({"role": "user", "content": {"type": "text", "text": "你好"}})],
    );
    Arc::new(mcp)
}

/// 起一个挂了 McpServer 的 HTTP 服务，返回地址与服务端句柄。
async fn start_server() -> anyhow::Result<(String, Arc<McpServer>)> {
    let addr = format!("127.0.0.1:{}", next_test_port());
    let mcp = demo_server();
    let mut server = HttpServer::new(&addr);
    let mounted = mcp.clone();
    let _ = server.configure(move |ctx| {
        let mounted = mounted.clone();
        // use_custom 的 Fut 要求 'static，而 handle_request 借用 req，
        // 故走 HRTB 形态的 use_custom_async（同一 custom 管线项）。
        ctx.use_custom_async(move |req: &mut HttpRequest| {
            let mcp = mounted.clone();
            Box::pin(async move { mcp.handle_request(req).await })
        });
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((addr, mcp))
}

// ---------- 裸 TCP HTTP 辅助 ----------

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

/// 读完整 HTTP 响应：按 Content-Length 或 chunked 终止符收尾
/// （服务端 keep-alive 不关连接，不能读到 EOF）。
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
    let chunked = lower.contains("transfer-encoding: chunked");
    let content_length: usize = lower
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    loop {
        let done = if chunked {
            buf[header_end..].ends_with(b"0\r\n\r\n")
        } else {
            buf.len() >= header_end + content_length
        };
        if done {
            break;
        }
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

fn build_request(method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> String {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: mcp.test\r\nConnection: close\r\n");
    for (key, value) in headers {
        req.push_str(key);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    if let Some(body) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    if let Some(body) = body {
        req.push_str(body);
    }
    req
}

fn json_post(path: &str, session: Option<&str>, body: &Value) -> String {
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(sid) = session {
        headers.push(("Mcp-Session-Id", sid));
    }
    build_request("POST", path, &headers, Some(&body.to_string()))
}

fn rpc_body(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// initialize 握手取会话 id。
async fn open_session(addr: &str) -> anyhow::Result<String> {
    open_session_with_version(addr, "2025-06-18").await
}

async fn open_session_with_version(addr: &str, requested: &str) -> anyhow::Result<String> {
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": requested,
            "capabilities": {},
            "clientInfo": {"name": "mcp-test-client", "version": "0"},
        },
    });
    let resp = send_raw(addr, &json_post("/mcp", None, &init)).await?;
    anyhow::ensure!(resp.status == 200, "initialize status {}", resp.status);
    resp.header("Mcp-Session-Id")
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("initialize response missing Mcp-Session-Id header"))
}

async fn notify_initialized(addr: &str, sid: &str) -> anyhow::Result<RawResp> {
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    send_raw(addr, &json_post("/mcp", Some(sid), &note)).await
}

async fn rpc(
    addr: &str,
    sid: &str,
    id: i64,
    method: &str,
    params: Value,
) -> anyhow::Result<RawResp> {
    send_raw(addr, &json_post("/mcp", Some(sid), &rpc_body(id, method, params))).await
}

// ---------- 用例 ----------

/// initialize 握手：会话头 + serverInfo + protocolVersion echo/回落。
#[tokio::test]
async fn initialize_handshake() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;

    // 当前版本 echo
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}},
    });
    let resp = send_raw(&addr, &json_post("/mcp", None, &init)).await?;
    assert_eq!(resp.status, 200);
    let sid = resp
        .header("Mcp-Session-Id")
        .ok_or_else(|| anyhow::anyhow!("missing Mcp-Session-Id header"))?;
    assert!(!sid.is_empty());
    assert_eq!(
        resp.header("content-type"),
        Some("application/json"),
        "initialize 应默认回 JSON 形态"
    );
    let body = resp.json();
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(body["result"]["serverInfo"]["name"], "potato-mcp-test");
    assert_eq!(body["result"]["serverInfo"]["version"], "0.1.0");
    assert_eq!(body["result"]["capabilities"]["tools"]["listChanged"], false);
    assert_eq!(body["result"]["instructions"], "测试服务器：覆盖工具/资源/提示词基础能力。");

    // 上一代版本同样 echo
    let sid_old = open_session_with_version(&addr, "2025-03-26").await?;
    assert!(!sid_old.is_empty());
    let ping = rpc(&addr, &sid_old, 2, "ping", json!({})).await?;
    assert_eq!(ping.json()["result"], json!({}));

    // 不认识的版本回落最新
    let mut fallback = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "initialize",
        "params": {"protocolVersion": "1999-01-01", "capabilities": {}},
    });
    let resp = send_raw(&addr, &json_post("/mcp", None, &fallback)).await?;
    assert_eq!(resp.json()["result"]["protocolVersion"], "2025-06-18");

    // params 缺 protocolVersion 也回落最新
    *fallback.get_mut("params").unwrap() = json!({});
    let resp = send_raw(&addr, &json_post("/mcp", None, &fallback)).await?;
    assert_eq!(resp.json()["result"]["protocolVersion"], "2025-06-18");
    Ok(())
}

/// 无效/缺失 Mcp-Session-Id 的非 initialize 请求 → 404。
#[tokio::test]
async fn invalid_session_returns_404() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;

    let unknown = send_raw(&addr, &json_post("/mcp", Some("bogus-session"), &rpc_body(1, "ping", json!({})))).await?;
    assert_eq!(unknown.status, 404);

    let missing = send_raw(&addr, &json_post("/mcp", None, &rpc_body(2, "ping", json!({})))).await?;
    assert_eq!(missing.status, 404);

    // GET/DELETE 同样要求有效会话
    let get_unknown = send_raw(&addr, &build_request("GET", "/mcp", &[("Mcp-Session-Id", "bogus")], None)).await?;
    assert_eq!(get_unknown.status, 404);
    let get_missing = send_raw(&addr, &build_request("GET", "/mcp", &[], None)).await?;
    assert_eq!(get_missing.status, 404);
    let delete_unknown = send_raw(&addr, &build_request("DELETE", "/mcp", &[("Mcp-Session-Id", "bogus")], None)).await?;
    assert_eq!(delete_unknown.status, 404);
    Ok(())
}

/// notifications/initialized（无 id）→ 202 Accepted 空 body。
#[tokio::test]
async fn notification_returns_202() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;
    let resp = notify_initialized(&addr, &sid).await?;
    assert_eq!(resp.status, 202);
    assert_eq!(resp.body, "");
    Ok(())
}

/// tools/list 回注册表（name/description/inputSchema）。
#[tokio::test]
async fn tools_list() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;
    let resp = rpc(&addr, &sid, 10, "tools/list", json!({})).await?;
    assert_eq!(resp.status, 200);
    let body = resp.json();
    let tools = body["result"]["tools"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("tools/list missing array: {body}"))?;
    assert_eq!(tools.len(), 2);
    let echo = tools
        .iter()
        .find(|tool| tool["name"] == "echo")
        .ok_or_else(|| anyhow::anyhow!("echo tool missing"))?;
    assert_eq!(echo["description"], "回显输入消息");
    assert_eq!(echo["inputSchema"]["type"], "object");
    assert!(tools.iter().any(|tool| tool["name"] == "fail_always"));
    Ok(())
}

/// tools/call 成功态：isError false + content 文本帧。
#[tokio::test]
async fn tools_call_success() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;
    let resp = rpc(
        &addr,
        &sid,
        20,
        "tools/call",
        json!({"name": "echo", "arguments": {"message": "hello"}}),
    )
    .await?;
    assert_eq!(resp.status, 200);
    let body = resp.json();
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(body["result"]["content"][0]["type"], "text");
    assert_eq!(body["result"]["content"][0]["text"], r#"{"echo":"hello"}"#);
    Ok(())
}

/// tools/call 业务失败态：协议层 200，result.isError true + 错误文本。
#[tokio::test]
async fn tools_call_business_error() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;
    let resp = rpc(
        &addr,
        &sid,
        21,
        "tools/call",
        json!({"name": "fail_always", "arguments": {}}),
    )
    .await?;
    assert_eq!(resp.status, 200);
    let body = resp.json();
    assert!(body.get("error").is_none(), "业务失败不应是 JSON-RPC error: {body}");
    assert_eq!(body["result"]["isError"], true);
    assert_eq!(body["result"]["content"][0]["text"], "boom: business failure");

    // 未知工具是协议错误 -32602
    let resp = rpc(&addr, &sid, 22, "tools/call", json!({"name": "nope"})).await?;
    assert_eq!(resp.json()["error"]["code"], -32602);
    Ok(())
}

/// ping → result {}。
#[tokio::test]
async fn ping_returns_empty_result() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;
    let resp = rpc(&addr, &sid, 30, "ping", json!({})).await?;
    let body = resp.json();
    assert_eq!(body["id"], 30);
    assert_eq!(body["result"], json!({}));
    Ok(())
}

/// 未知 method → -32601 Method not found。
#[tokio::test]
async fn unknown_method_returns_32601() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;
    let resp = rpc(&addr, &sid, 40, "sample/makeVapor", json!({})).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32601);
    assert_eq!(body["id"], 40);
    Ok(())
}

/// 非法 JSON → -32700；batch 数组 → -32600；jsonrpc 版本不符 → -32600。
#[tokio::test]
async fn parse_and_batch_errors() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;

    let resp = send_raw(&addr, &build_request("POST", "/mcp", &[("Mcp-Session-Id", &sid)], Some("not json"))).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32700);
    assert_eq!(body["id"], Value::Null);

    let resp = send_raw(
        &addr,
        &json_post("/mcp", Some(&sid), &json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}])),
    )
    .await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32600);

    let resp = send_raw(
        &addr,
        &json_post("/mcp", Some(&sid), &json!({"jsonrpc": "1.0", "id": 2, "method": "ping"})),
    )
    .await?;
    assert_eq!(resp.json()["error"]["code"], -32600);
    Ok(())
}

/// resources/list 与 resources/read。
#[tokio::test]
async fn resources_list_and_read() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;

    let resp = rpc(&addr, &sid, 50, "resources/list", json!({})).await?;
    let body = resp.json();
    let resources = body["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0]["uri"], "file:///docs/readme.md");
    assert_eq!(resources[0]["name"], "readme");
    assert_eq!(resources[0]["mimeType"], "text/markdown");

    let resp = rpc(&addr, &sid, 51, "resources/read", json!({"uri": "file:///docs/readme.md"})).await?;
    let body = resp.json();
    let contents = body["result"]["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["uri"], "file:///docs/readme.md");
    assert_eq!(contents[0]["mimeType"], "text/markdown");
    assert!(contents[0]["text"].as_str().unwrap().contains("potato mcp"));

    // 未知 uri → -32602
    let resp = rpc(&addr, &sid, 52, "resources/read", json!({"uri": "file:///nope"})).await?;
    assert_eq!(resp.json()["error"]["code"], -32602);
    Ok(())
}

/// prompts/list 与 prompts/get 静态模板回放。
#[tokio::test]
async fn prompts_list_and_get() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;

    let resp = rpc(&addr, &sid, 60, "prompts/list", json!({})).await?;
    let body = resp.json();
    assert_eq!(body["result"]["prompts"][0]["name"], "greet");

    let resp = rpc(&addr, &sid, 61, "prompts/get", json!({"name": "greet"})).await?;
    let body = resp.json();
    assert_eq!(body["result"]["description"], "问候模板");
    assert_eq!(body["result"]["messages"][0]["role"], "user");

    let resp = rpc(&addr, &sid, 62, "prompts/get", json!({"name": "nope"})).await?;
    assert_eq!(resp.json()["error"]["code"], -32602);
    Ok(())
}

/// DELETE 终止会话：session_count 归零，旧 id 再用 404。
#[tokio::test]
async fn delete_terminates_session() -> anyhow::Result<()> {
    let (addr, mcp) = start_server().await?;
    assert_eq!(mcp.session_count(), 0);

    let sid = open_session(&addr).await?;
    assert_eq!(mcp.session_count(), 1);

    let resp = notify_initialized(&addr, &sid).await?;
    assert_eq!(resp.status, 202);

    let delete = build_request("DELETE", "/mcp", &[("Mcp-Session-Id", &sid)], None);
    let resp = send_raw(&addr, &delete).await?;
    assert_eq!(resp.status, 200);
    assert_eq!(mcp.session_count(), 0);

    // 终止后旧会话 id 再用 → 404
    let resp = rpc(&addr, &sid, 70, "ping", json!({})).await?;
    assert_eq!(resp.status, 404);
    Ok(())
}

/// Accept 只含 text/event-stream 的 POST → 单 message 帧 SSE 后正常结束。
#[tokio::test]
async fn post_with_sse_accept_returns_event_stream() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}},
    });
    let req = build_request(
        "POST",
        "/mcp",
        &[("Accept", "text/event-stream")],
        Some(&init.to_string()),
    );
    let resp = send_raw(&addr, &req).await?;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.header("content-type"),
        Some("text/event-stream"),
        "Accept 只含 text/event-stream 时应回 SSE"
    );
    let sid = resp
        .header("Mcp-Session-Id")
        .ok_or_else(|| anyhow::anyhow!("SSE initialize missing session header"))?;
    assert!(!sid.is_empty());
    assert!(resp.body.contains("event: message"), "SSE body: {}", resp.body);
    let data_line = resp
        .body
        .lines()
        .find(|line| line.starts_with("data: "))
        .ok_or_else(|| anyhow::anyhow!("missing data line"))?;
    let payload: Value = serde_json::from_str(&data_line["data: ".len()..])?;
    assert_eq!(payload["result"]["serverInfo"]["name"], "potato-mcp-test");
    Ok(())
}

/// GET 带有效会话 → 保活 SSE 长连（首帧 `: keepalive` 立即到达）。
#[tokio::test]
async fn get_with_session_streams_keepalive() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let sid = open_session(&addr).await?;

    let req = build_request(
        "GET",
        "/mcp",
        &[("Accept", "text/event-stream"), ("Mcp-Session-Id", &sid)],
        None,
    );
    let mut stream = TcpStream::connect(&addr).await?;
    stream.write_all(req.as_bytes()).await?;

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_sub(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "closed before GET SSE headers");
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "GET SSE status: {head}");
    assert!(head.contains("content-type: text/event-stream"));

    // interval 首跳立即：首个保活注释帧马上到达
    let mut body = Vec::new();
    loop {
        if find_sub(&body, b": keepalive").is_some() {
            break;
        }
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "closed before keepalive frame");
        body.extend_from_slice(&chunk[..n]);
    }
    drop(stream);
    Ok(())
}

/// 路径不匹配挂载路径 → None 回落普通路由；匹配则 Some。
#[tokio::test]
async fn path_mismatch_falls_through() {
    let mcp = demo_server();
    let mut req = HttpRequest::new();
    req.method = HttpMethod::POST;
    req.url_path = "/other".into();
    assert!(mcp.handle_request(&mut req).await.is_none());

    req.url_path = "/mcp".into();
    assert!(mcp.handle_request(&mut req).await.is_some());
}
