#![cfg(all(feature = "std", feature = "mcp"))]
//! MCP 客户端端到端测试：起本地 McpServer → McpClient 全流程调用。
//!
//! 覆盖 JSON 形态全流程（initialize 协商/ping/tools/resources/prompts/
//! close 与会话失效 404 上抛）、SSE 响应形态（Accept 只含
//! text/event-stream 的单帧解析与错误码上抛）、GET 事件流打开与连接
//! 接管后的会话复用。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::mcp::{tool_handler_sync, McpClient, McpServer};
use potato::HttpServer;
use serde_json::{json, Value};
use tokio::time::sleep;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24200);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 注册演示工具/资源/提示词的服务端（注册表与 test_mcp.rs 同款）。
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

/// 起一个挂了 McpServer（use_mcp 管线项）的 HTTP 服务，返回地址与服务端句柄。
async fn start_server() -> anyhow::Result<(String, Arc<McpServer>)> {
    let addr = format!("127.0.0.1:{}", next_test_port());
    let mcp = demo_server();
    let mut server = HttpServer::new(&addr);
    let mounted = mcp.clone();
    let _ = server.configure(move |ctx| {
        let mounted = mounted.clone();
        ctx.use_mcp("/mcp", mounted);
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((addr, mcp))
}

/// JSON 形态全流程：initialize 协商 → 通知 → ping → tools → resources →
/// prompts → close → 会话失效 404 上抛。
#[tokio::test]
async fn full_flow_over_json() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let mut client = McpClient::new(format!("http://{addr}/mcp"));
    assert!(client.session_id().is_none());

    let init = client
        .initialize("2025-06-18", "potato-test-client", "0.1.0")
        .await?;
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "potato-mcp-test");
    assert_eq!(init["serverInfo"]["version"], "0.1.0");
    assert!(client.session_id().is_some_and(|sid| !sid.is_empty()));
    assert_eq!(client.protocol_version(), Some("2025-06-18"));

    client.ping().await?;

    let tools = client.list_tools().await?;
    let tools = tools["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().any(|tool| tool["name"] == "echo"));

    // 成功工具：content text 帧拼接
    let text = client
        .call_tool_text("echo", json!({"message": "hello"}))
        .await?;
    assert_eq!(text, r#"{"echo":"hello"}"#);

    // 业务失败工具：协议内 isError=true，不是 Err
    let failed = client.call_tool("fail_always", json!({})).await?;
    assert_eq!(failed["isError"], true);
    assert_eq!(failed["content"][0]["text"], "boom: business failure");

    let resources = client.read_resource("file:///docs/readme.md").await?;
    assert_eq!(resources["contents"][0]["uri"], "file:///docs/readme.md");
    assert!(
        resources["contents"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("potato mcp")),
        "unexpected resource: {resources}"
    );

    let prompts = client.list_prompts().await?;
    assert_eq!(prompts["prompts"][0]["name"], "greet");
    let prompt = client.get_prompt("greet").await?;
    assert_eq!(prompt["messages"][0]["role"], "user");

    // close 终止会话后清空本地状态，再调用 → 服务端 404 上抛
    client.close().await?;
    assert!(client.session_id().is_none());
    assert!(client.protocol_version().is_none());
    let err = client.ping().await.unwrap_err();
    assert!(err.to_string().contains("404"), "unexpected error: {err}");
    Ok(())
}

/// SSE 响应形态：Accept 只含 text/event-stream 时响应以单帧 SSE 到达，
/// 客户端解析结果与 JSON 形态一致；错误响应（-32601）同形态上抛。
#[tokio::test]
async fn sse_response_transport() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let mut client = McpClient::new(format!("http://{addr}/mcp")).with_sse_responses();

    // initialize 的会话头在 SSE 响应上同样回带
    let init = client.initialize("2025-06-18", "sse-client", "0.1.0").await?;
    assert_eq!(init["serverInfo"]["name"], "potato-mcp-test");
    assert!(client.session_id().is_some_and(|sid| !sid.is_empty()));

    let text = client
        .call_tool_text("echo", json!({"message": "sse"}))
        .await?;
    assert_eq!(text, r#"{"echo":"sse"}"#);

    // 未知 method 的错误响应同为 SSE 形态：错误码照常上抛
    let err = client
        .request("sample/makeVapor", json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("-32601"), "unexpected error: {err}");

    // 未知工具是协议错误 -32602
    let err = client.call_tool("nope", json!({})).await.unwrap_err();
    assert!(err.to_string().contains("-32602"), "unexpected error: {err}");

    client.close().await?;
    Ok(())
}

/// GET 事件流（需有效会话）打开成功；流接管连接后客户端后续请求自动
/// 重建连接，会话照常可用；未 initialize 时打开即报错。
#[tokio::test]
async fn event_stream_open_and_reuse() -> anyhow::Result<()> {
    let (addr, _mcp) = start_server().await?;
    let mut client = McpClient::new(format!("http://{addr}/mcp"));
    client
        .initialize("2025-06-18", "stream-client", "0.1.0")
        .await?;

    let stream = client.open_event_stream().await?;
    drop(stream);
    client.ping().await?;

    let mut fresh = McpClient::new(format!("http://{addr}/mcp"));
    let err = fresh
        .open_event_stream()
        .await
        .err()
        .expect("open_event_stream should fail before initialize");
    assert!(
        err.to_string().contains("initialize"),
        "unexpected error: {err}"
    );
    Ok(())
}
