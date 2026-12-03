#![cfg(all(feature = "std", feature = "a2a"))]
//! A2A（Agent-to-Agent）协议模块端到端测试。
//!
//! 覆盖：Agent Card 双路径发现、message/send 完成/失败 Task、
//! message/stream SSE 两帧、tasks/get 命中与 -32001、tasks/cancel
//! 终态 -32000、参数缺失 -32602、未知 method -32601、坏 JSON -32700、
//! 通知 202 与非挂载路径 None 回落。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::a2a::{message_handler_sync, A2aServer};
use potato::{HttpMethod, HttpRequest, HttpServer};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(23000);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 注册演示技能与消息 handler 的服务端：输入含 "fail" 时业务失败，
/// 否则原样回显。
fn demo_server() -> Arc<A2aServer> {
    let mut a2a = A2aServer::new("/a2a", "demo-agent", "演示代理：覆盖发现与消息任务。", "0.1.0");
    a2a.skill("translate", "翻译", "中英互译", &["translation"]);
    a2a.skill_examples("translate", &["hello → 你好"]);
    a2a.skill("echo", "回显", "原样回显输入文本", &["echo"]);
    a2a.on_message(message_handler_sync(|text| {
        if text.contains("fail") {
            Err(anyhow::anyhow!("boom: business failure"))
        } else {
            Ok(format!("echo: {text}"))
        }
    }));
    Arc::new(a2a)
}

/// 起一个挂了 A2aServer（经 use_a2a 管线项）的 HTTP 服务，返回地址与服务端句柄。
async fn start_server() -> anyhow::Result<(String, Arc<A2aServer>)> {
    let addr = format!("127.0.0.1:{}", next_test_port());
    let a2a = demo_server();
    let mut server = HttpServer::new(&addr);
    let mounted = a2a.clone();
    let _ = server.configure(move |ctx| {
        let mounted = mounted.clone();
        ctx.use_a2a("/a2a", mounted);
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((addr, a2a))
}

// ---------- 裸 TCP HTTP 辅助（与 test_mcp.rs 同款） ----------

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
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: a2a.test\r\nConnection: close\r\n");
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

fn json_post(path: &str, body: &Value) -> String {
    build_request("POST", path, &[], Some(&body.to_string()))
}

fn rpc_body(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// 用户文本消息 params。
fn user_message(text: &str) -> Value {
    json!({
        "message": {
            "role": "user",
            "parts": [{"kind": "text", "text": text}],
            "messageId": "msg-client-1",
        }
    })
}

/// message/send 并断言完成态，返回 result（Task）。
async fn send_message(addr: &str, id: i64, text: &str) -> anyhow::Result<Value> {
    let resp = send_raw(addr, &json_post("/a2a", &rpc_body(id, "message/send", user_message(text)))).await?;
    anyhow::ensure!(resp.status == 200, "message/send status {}", resp.status);
    let body = resp.json();
    anyhow::ensure!(body["id"] == id, "echo id mismatch: {body}");
    Ok(body["result"].clone())
}

/// 提取 SSE body 里全部 data 帧的 JSON。
fn sse_frames(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect()
}

// ---------- 用例 ----------

/// Agent Card 发现：新路径 agent-card.json 与旧路径 agent.json 同响应。
#[tokio::test]
async fn agent_card_discovery() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;

    let mut card = None;
    for path in ["/a2a/.well-known/agent-card.json", "/a2a/.well-known/agent.json"] {
        let resp = send_raw(&addr, &build_request("GET", path, &[], None)).await?;
        assert_eq!(resp.status, 200, "GET {path} status");
        assert_eq!(resp.header("content-type"), Some("application/json"));
        let body = resp.json();
        assert_eq!(body["name"], "demo-agent");
        assert_eq!(body["description"], "演示代理：覆盖发现与消息任务。");
        assert_eq!(body["version"], "0.1.0");
        assert_eq!(body["url"], "");
        assert_eq!(body["capabilities"]["streaming"], true);
        assert_eq!(body["capabilities"]["pushNotifications"], false);
        assert_eq!(body["defaultInputModes"][0], "text");
        assert_eq!(body["defaultOutputModes"][0], "text");
        let skills = body["skills"].as_array().ok_or_else(|| anyhow::anyhow!("skills missing: {body}"))?;
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0]["id"], "translate");
        assert_eq!(skills[0]["name"], "翻译");
        assert_eq!(skills[0]["tags"][0], "translation");
        assert_eq!(skills[0]["examples"][0], "hello → 你好");
        assert_eq!(skills[1]["id"], "echo");
        card = Some(body);
    }
    // 双路径响应一致
    let resp = send_raw(&addr, &build_request("GET", "/a2a/.well-known/agent-card.json", &[], None)).await?;
    assert_eq!(resp.json(), card.unwrap());
    Ok(())
}

/// message/send：即刻完成 Task（id/contextId/status/history）。
#[tokio::test]
async fn message_send_completes_task() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let task = send_message(&addr, 1, "你好").await?;

    assert!(task["id"].as_str().is_some_and(|id| id.starts_with("task-")), "task id: {task}");
    assert!(task["contextId"].as_str().is_some_and(|id| id.starts_with("ctx-")));
    assert_eq!(task["status"]["state"], "completed");
    let history = task["history"].as_array().ok_or_else(|| anyhow::anyhow!("history missing: {task}"))?;
    assert_eq!(history.len(), 2);
    // 用户消息原样回放，agent 回复为 handler 输出
    assert_eq!(history[0]["role"], "user");
    assert_eq!(history[0]["parts"][0]["text"], "你好");
    assert_eq!(history[0]["messageId"], "msg-client-1");
    assert_eq!(history[1]["role"], "agent");
    assert_eq!(history[1]["parts"][0]["kind"], "text");
    assert_eq!(history[1]["parts"][0]["text"], "echo: 你好");
    assert!(history[1]["messageId"].as_str().is_some_and(|id| id.starts_with("msg-")));

    // 多 text part 拼接为单条输入
    let params = json!({
        "message": {
            "role": "user",
            "parts": [
                {"kind": "text", "text": "第一段"},
                {"kind": "text", "text": "第二段"},
            ],
        }
    });
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(2, "message/send", params))).await?;
    let task = resp.json()["result"].clone();
    assert_eq!(task["history"][1]["parts"][0]["text"], "echo: 第一段\n第二段");

    // 消息自带 contextId 时沿用
    let params = json!({
        "message": {
            "role": "user",
            "parts": [{"kind": "text", "text": "你好"}],
            "messageId": "m2",
            "contextId": "ctx-given",
        }
    });
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(3, "message/send", params))).await?;
    assert_eq!(resp.json()["result"]["contextId"], "ctx-given");
    Ok(())
}

/// message/stream：SSE 两帧（submitted → 终态），发完即收。
#[tokio::test]
async fn message_stream_sse_two_frames() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(1, "message/stream", user_message("流式")))).await?;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.header("content-type"),
        Some("text/event-stream"),
        "message/stream 应回 SSE"
    );
    let frames = sse_frames(&resp.body);
    anyhow::ensure!(frames.len() == 2, "应恰好两帧 SSE，实际 {}: {}", frames.len(), resp.body);
    assert_eq!(frames[0]["result"]["status"]["state"], "submitted");
    assert_eq!(frames[0]["result"]["history"].as_array().map(Vec::len), Some(1));
    assert_eq!(frames[1]["result"]["status"]["state"], "completed");
    assert_eq!(frames[1]["result"]["history"][1]["parts"][0]["text"], "echo: 流式");
    // 两帧同一任务
    assert_eq!(frames[0]["result"]["id"], frames[1]["result"]["id"]);
    Ok(())
}

/// 业务失败：返回 failed Task（非 JSON-RPC error），错误文本入 status.message。
#[tokio::test]
async fn message_send_business_failure() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(1, "message/send", user_message("fail please")))).await?;
    assert_eq!(resp.status, 200);
    let body = resp.json();
    assert!(body.get("error").is_none(), "业务失败不应是 JSON-RPC error: {body}");
    let task = &body["result"];
    assert_eq!(task["status"]["state"], "failed");
    assert_eq!(task["status"]["message"]["parts"][0]["text"], "boom: business failure");
    assert_eq!(task["history"][1]["parts"][0]["text"], "boom: business failure");

    // 失败任务同样可 tasks/get 回放
    let task_id = task["id"].as_str().unwrap().to_owned();
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(2, "tasks/get", json!({"taskId": task_id})))).await?;
    assert_eq!(resp.json()["result"]["status"]["state"], "failed");
    Ok(())
}

/// tasks/get：命中回放终态 Task；未命中 -32001。
#[tokio::test]
async fn tasks_get_hit_and_miss() -> anyhow::Result<()> {
    let (addr, a2a) = start_server().await?;
    let task = send_message(&addr, 1, "回放").await?;
    assert_eq!(a2a.task_count(), 1);

    let task_id = task["id"].as_str().unwrap().to_owned();
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(2, "tasks/get", json!({"taskId": task_id})))).await?;
    let body = resp.json();
    assert_eq!(body["result"], task, "tasks/get 应回放同一 Task");

    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(3, "tasks/get", json!({"taskId": "task-none"})))).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32001);
    assert_eq!(body["error"]["message"], "Task not found");

    // 缺 taskId → -32602
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(4, "tasks/get", json!({})))).await?;
    assert_eq!(resp.json()["error"]["code"], -32602);
    Ok(())
}

/// tasks/cancel：终态任务 -32000；未命中 -32001。
#[tokio::test]
async fn tasks_cancel_semantics() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let task = send_message(&addr, 1, "取消").await?;
    let task_id = task["id"].as_str().unwrap().to_owned();

    // 同步实现即刻终态 → 不可取消
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(2, "tasks/cancel", json!({"taskId": task_id})))).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32000);
    assert_eq!(body["error"]["message"], "Task not cancelable");

    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(3, "tasks/cancel", json!({"taskId": "task-none"})))).await?;
    assert_eq!(resp.json()["error"]["code"], -32001);
    Ok(())
}

/// 参数缺失：无 message / 无 parts / message/stream 缺参数 → -32602。
#[tokio::test]
async fn missing_params_rejected() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;

    for method in ["message/send", "message/stream"] {
        let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(1, method, json!({})))).await?;
        assert_eq!(resp.json()["error"]["code"], -32602, "{method} 缺 message");

        let no_parts = json!({"message": {"role": "user"}});
        let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(2, method, no_parts))).await?;
        assert_eq!(resp.json()["error"]["code"], -32602, "{method} 缺 parts");
    }
    Ok(())
}

/// 未知 method → -32601。
#[tokio::test]
async fn unknown_method_returns_32601() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let resp = send_raw(&addr, &json_post("/a2a", &rpc_body(1, "skills/list", json!({})))).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32601);
    assert_eq!(body["id"], 1);
    Ok(())
}

/// 非法 JSON → -32700；jsonrpc 版本不符 → -32600。
#[tokio::test]
async fn parse_and_request_errors() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;

    let resp = send_raw(&addr, &build_request("POST", "/a2a", &[], Some("not json"))).await?;
    let body = resp.json();
    assert_eq!(body["error"]["code"], -32700);
    assert_eq!(body["id"], Value::Null);

    let resp = send_raw(
        &addr,
        &json_post("/a2a", &json!({"jsonrpc": "1.0", "id": 2, "method": "message/send"})),
    )
    .await?;
    assert_eq!(resp.json()["error"]["code"], -32600);
    Ok(())
}

/// 通知（无 id）→ 202 Accepted 空 body。
#[tokio::test]
async fn notification_returns_202() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let note = json!({"jsonrpc": "2.0", "method": "message/send", "params": user_message("notify")});
    let resp = send_raw(&addr, &json_post("/a2a", &note)).await?;
    assert_eq!(resp.status, 202);
    assert_eq!(resp.body, "");
    Ok(())
}

/// 非挂载路径 → None 回落普通路由；well-known 未知子路径同样回落；匹配则 Some。
#[tokio::test]
async fn path_mismatch_falls_through() {
    let a2a = demo_server();

    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = "/other".into();
    assert!(a2a.handle_request(&mut req).await.is_none());

    // 旧路径全名以外的前缀不命中（如 agent-card.json.bak）
    req.url_path = "/a2a/.well-known/agent-card.json.bak".into();
    assert!(a2a.handle_request(&mut req).await.is_none());

    req.url_path = "/a2a/.well-known/agent-card.json".into();
    assert!(a2a.handle_request(&mut req).await.is_some());

    req.url_path = "/a2a".into();
    req.method = HttpMethod::POST;
    assert!(a2a.handle_request(&mut req).await.is_some());
}
