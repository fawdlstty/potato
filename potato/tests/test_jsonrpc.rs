#![cfg(all(feature = "std", feature = "jsonrpc"))]
//! JSON-RPC 2.0 泛化模块测试。
//!
//! 信封单元测试：parse_body 四路分支（合法/-32700/-32600 batch/形态不符）、
//! success/error 响应封装与 id 语义（通知 None、显式 null）、错误码常量
//! 服务端区间。端到端：同步/异步方法调用、协议错误回带 id、未知方法
//! -32601、通知 202、非 POST 405、路径不匹配 None 回落、use_jsonrpc
//! 管线挂载、重复注册覆盖。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::jsonrpc::{
    error_response, parse_body, rpc_handler_sync, success_response, JsonRpcServer, RpcError,
    SERVER_ERROR_END, SERVER_ERROR_START,
};
use potato::{HttpMethod, HttpRequest, HttpServer};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(21630);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// ---------- 信封单元测试 ----------

#[test]
fn parse_body_accepts_valid_request() {
    let body = br#"{"jsonrpc":"2.0","id":7,"method":"add","params":{"a":1,"b":2}}"#;
    let rpc = parse_body(body).expect("valid request should parse");
    assert_eq!(rpc.method, "add");
    assert_eq!(rpc.params["a"], 1);
    assert_eq!(rpc.id, Some(json!(7)));
}

#[test]
fn parse_body_defaults_params_to_null_and_detects_notification() {
    let rpc = parse_body(br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#).unwrap();
    assert_eq!(rpc.params, Value::Null);
    assert_eq!(rpc.id, Some(Value::Null), "显式 null id 是请求不是通知");

    let note = parse_body(br#"{"jsonrpc":"2.0","method":"ping"}"#).unwrap();
    assert_eq!(note.id, None, "无 id 字段是通知");
}

#[test]
fn parse_body_rejects_bad_json_and_shape() {
    let err = parse_body(b"not json").unwrap_err();
    assert_eq!(err.code, -32700);
    assert_eq!(err.message, "Parse error");

    // 合法 JSON 但 batch 数组 → -32600
    let err = parse_body(br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#).unwrap_err();
    assert_eq!(err.code, -32600);
    assert!(err.message.contains("batch"));

    // jsonrpc 版本不符 / method 缺失 → -32600
    assert_eq!(parse_body(br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#).unwrap_err().code, -32600);
    assert_eq!(parse_body(br#"{"jsonrpc":"2.0","id":1}"#).unwrap_err().code, -32600);
}

#[test]
fn response_envelopes_shape_and_id() {
    let result = success_response(Some(&json!(42)), json!({"sum": 3}));
    assert_eq!(result["jsonrpc"], "2.0");
    assert_eq!(result["id"], 42);
    assert_eq!(result["result"]["sum"], 3);
    assert!(result.get("error").is_none());

    let err = error_response(None, &RpcError::new(-32600, "Invalid Request"));
    assert_eq!(err["id"], Value::Null, "id 未知序列化为 null");
    assert_eq!(err["error"]["code"], -32600);
    assert_eq!(err["error"]["message"], "Invalid Request");
    assert!(err.get("result").is_none());

    // 通知 id（None）序列化为 null、显式 null id（Some(Null)）同样 null
    assert_eq!(success_response(Some(&Value::Null), json!({}))["id"], Value::Null);
}

#[test]
fn server_error_code_range_constants() {
    assert_eq!(SERVER_ERROR_START, -32000);
    assert_eq!(SERVER_ERROR_END, -32099);
}

// ---------- 端到端 ----------

/// 演示服务端：add（同步）/ slow_add（异步）/ boom（恒协议错误）。
fn demo_server() -> JsonRpcServer {
    let mut rpc = JsonRpcServer::new("/rpc");
    rpc.method(
        "add",
        rpc_handler_sync(|params| {
            let a = params.get("a").and_then(Value::as_i64).unwrap_or(0);
            let b = params.get("b").and_then(Value::as_i64).unwrap_or(0);
            Ok(json!({"sum": a + b}))
        }),
    )
    .method(
        "slow_add",
        std::sync::Arc::new(|params| {
            Box::pin(async move {
                let (a, b) = (
                    params.get("a").and_then(Value::as_i64).unwrap_or(0),
                    params.get("b").and_then(Value::as_i64).unwrap_or(0),
                );
                sleep(Duration::from_millis(50)).await;
                Ok(json!({"sum": a + b}))
            })
        }),
    )
    .method(
        "boom",
        rpc_handler_sync(|_params| Err(RpcError::new(-32001, "custom server error"))),
    );
    rpc
}

/// 起一个挂了 JsonRpcServer（经 use_jsonrpc 管线项）的 HTTP 服务。
async fn start_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", next_test_port());
    let server_rpc = std::sync::Arc::new(demo_server());
    let mut server = HttpServer::new(&addr);
    let mounted = server_rpc.clone();
    let _ = server.configure(move |ctx| {
        let mounted = mounted.clone();
        ctx.use_jsonrpc("/rpc", mounted);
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

fn build_request(method: &str, path: &str, body: Option<&str>) -> String {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: rpc.test\r\nConnection: close\r\n");
    if let Some(body) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    if let Some(body) = body {
        req.push_str(body);
    }
    req
}

fn rpc_post(id: Option<Value>, method: &str, params: Value) -> String {
    let mut body = json!({"jsonrpc": "2.0", "method": method, "params": params});
    if let Some(id) = id {
        body["id"] = id;
    }
    build_request("POST", "/rpc", Some(&body.to_string()))
}

/// 同步与异步方法调用：result 回带 id、params 透传。
#[tokio::test]
async fn method_call_success() -> anyhow::Result<()> {
    let addr = start_server().await?;

    let resp = send_raw(&addr, &rpc_post(Some(json!(1)), "add", json!({"a": 2, "b": 40}))).await?;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-type"), Some("application/json"));
    let body = resp.json();
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["sum"], 42);
    assert!(body.get("error").is_none());

    // 异步 handler（含 sleep）走同一分发
    let resp = send_raw(&addr, &rpc_post(Some(json!("str-id")), "slow_add", json!({"a": 20, "b": 2}))).await?;
    assert_eq!(resp.json()["result"]["sum"], 22);
    assert_eq!(resp.json()["id"], "str-id", "id 支持 string 形态");

    // params 缺省 → Null 透传给 handler
    let resp = send_raw(
        &addr,
        &build_request(
            "POST",
            "/rpc",
            Some(r#"{"jsonrpc":"2.0","id":3,"method":"add"}"#),
        ),
    )
    .await?;
    assert_eq!(resp.json()["result"]["sum"], 0);
    Ok(())
}

/// handler 协议错误：error 对象回带请求 id。
#[tokio::test]
async fn handler_protocol_error() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let resp = send_raw(&addr, &rpc_post(Some(json!(9)), "boom", json!({}))).await?;
    assert_eq!(resp.status, 200);
    let body = resp.json();
    assert_eq!(body["id"], 9);
    assert_eq!(body["error"]["code"], -32001);
    assert_eq!(body["error"]["message"], "custom server error");
    assert!(body.get("result").is_none());
    Ok(())
}

/// 未知方法 → -32601；重复注册后注册覆盖先注册。
#[tokio::test]
async fn unknown_method_and_reregistration() -> anyhow::Result<()> {
    let server_rpc_val = {
        let mut s = demo_server();
        s.method("add", rpc_handler_sync(|_params| Ok(json!({"sum": -1}))));
        std::sync::Arc::new(s)
    };
    let addr = {
        let addr = format!("127.0.0.1:{}", next_test_port());
        let mut server = HttpServer::new(&addr);
        let mounted = server_rpc_val;
        let _ = server.configure(move |ctx| {
            let mounted = mounted.clone();
            ctx.use_jsonrpc("/rpc", mounted);
        });
        tokio::spawn(async move {
            let _ = server.serve_http().await;
        });
        sleep(Duration::from_millis(300)).await;
        addr
    };

    let resp = send_raw(&addr, &rpc_post(Some(json!(4)), "nope", json!({}))).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32601);
    assert_eq!(body["id"], 4);

    // 后注册覆盖先注册
    let resp = send_raw(&addr, &rpc_post(Some(json!(5)), "add", json!({"a": 1, "b": 2}))).await?;
    assert_eq!(resp.json()["result"]["sum"], -1);

    Ok(())
}

/// 通知（无 id）→ 202 Accepted 空 body；非 POST → 405。
#[tokio::test]
async fn notification_202_and_method_not_allowed() -> anyhow::Result<()> {
    let addr = start_server().await?;

    let resp = send_raw(&addr, &rpc_post(None, "add", json!({"a": 1, "b": 1}))).await?;
    assert_eq!(resp.status, 202);
    assert_eq!(resp.body, "");

    let resp = send_raw(&addr, &build_request("GET", "/rpc", None)).await?;
    assert_eq!(resp.status, 405);
    let resp = send_raw(&addr, &build_request("DELETE", "/rpc", None)).await?;
    assert_eq!(resp.status, 405);
    Ok(())
}

/// 坏 JSON -32700（id null）、batch -32600、形态不符 -32600（端到端）。
#[tokio::test]
async fn parse_and_shape_errors() -> anyhow::Result<()> {
    let addr = start_server().await?;

    let resp = send_raw(&addr, &build_request("POST", "/rpc", Some("not json"))).await?;
    assert_eq!(resp.status, 200, "协议错误走 200 + error 对象");
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32700);
    assert_eq!(body["id"], Value::Null);

    let resp = send_raw(&addr, &rpc_post(Some(json!(1)), "add", json!({}))).await?;
    assert_eq!(resp.json()["result"]["sum"], 0, "健全性：正常请求仍可达");

    let resp = send_raw(
        &addr,
        &build_request("POST", "/rpc", Some(r#"[{"jsonrpc":"2.0","id":1,"method":"add"}]"#)),
    )
    .await?;
    assert_eq!(resp.json()["error"]["code"], -32600);

    let resp = send_raw(
        &addr,
        &build_request("POST", "/rpc", Some(r#"{"jsonrpc":"2.0","id":2}"#)),
    )
    .await?;
    assert_eq!(resp.json()["error"]["code"], -32600);
    Ok(())
}

/// 路径不匹配 → None 回落普通路由；挂载路径归一化（补斜杠/去尾斜杠）。
#[tokio::test]
async fn path_mismatch_falls_through() {
    let rpc = demo_server();
    let mut req = HttpRequest::new();
    req.method = HttpMethod::POST;
    req.url_path = "/other".into();
    assert!(rpc.handle_request(&mut req).await.is_none());

    req.url_path = "/rpc".into();
    assert!(rpc.handle_request(&mut req).await.is_some());

    // 归一化：new("/rpc/") 与 new("rpc") 等价挂载 "/rpc"
    assert!(JsonRpcServer::new("/rpc/").handle_request(&mut req).await.is_some());
    assert_eq!(JsonRpcServer::new("rpc").method_count(), 0);
}
