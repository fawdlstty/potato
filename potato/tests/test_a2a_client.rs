#![cfg(all(feature = "std", feature = "a2a"))]
//! A2A 客户端端到端测试：起本地 A2aServer → A2aClient 全流程调用。
//!
//! 覆盖 Agent Card 发现、message/send 完成/失败 Task、contextId 沿用与
//! messageId 生成、message/stream SSE 两帧消费、tasks/get 回放、
//! tasks/cancel 终态 -32000 与未知任务 -32001、未知方法 -32601 上抛。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::a2a::{message_handler_sync, A2aClient, A2aServer};
use potato::HttpServer;
use serde_json::json;
use tokio::time::sleep;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24400);

fn next_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 注册演示技能与消息 handler 的服务端（与 test_a2a.rs 同款）：输入含
/// "fail" 时业务失败，否则原样回显。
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

/// 起一个挂了 A2aServer（use_a2a 管线项）的 HTTP 服务，返回地址与服务端句柄。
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

/// Agent Card 发现 + message/send 完成/失败 Task + tasks/get/cancel 与
/// 错误码上抛。
#[tokio::test]
async fn card_and_message_flow() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let mut client = A2aClient::new(format!("http://{addr}/a2a"));

    let card = client.fetch_agent_card().await?;
    assert_eq!(card["name"], "demo-agent");
    assert_eq!(card["capabilities"]["streaming"], true);
    assert_eq!(card["skills"].as_array().map(|skills| skills.len()), Some(2));

    // 完成任务：终态 completed + 回复文本提取
    let task = client.message_send("hello world", None).await?;
    assert_eq!(task["status"]["state"], "completed");
    assert_eq!(A2aClient::reply_text(&task), "echo: hello world");
    let task_id = task["id"].as_str().expect("task id").to_owned();
    assert!(task_id.starts_with("task-"));

    // 业务失败任务：协议层成功响应，终态 failed（失败文本在 status.message
    // 与 history 的 agent 消息中）
    let failed = client.message_send("please fail now", None).await?;
    assert_eq!(failed["status"]["state"], "failed");
    assert!(
        A2aClient::reply_text(&failed).contains("boom"),
        "unexpected reply: {}",
        A2aClient::reply_text(&failed)
    );

    // tasks/get 回放终态快照
    let got = client.tasks_get(&task_id).await?;
    assert_eq!(got["id"], json!(task_id));
    assert_eq!(got["status"]["state"], "completed");

    // 终态任务不可取消 → -32000；未知任务 → -32001；未知方法 → -32601
    let err = client.tasks_cancel(&task_id).await.unwrap_err();
    assert!(err.to_string().contains("-32000"), "unexpected error: {err}");
    let err = client
        .tasks_get("task-0000000000000000")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("-32001"), "unexpected error: {err}");
    let err = client.request("bogus/method", json!({})).await.unwrap_err();
    assert!(err.to_string().contains("-32601"), "unexpected error: {err}");
    Ok(())
}

/// contextId 沿用 + messageId 生成 + message/stream SSE 两帧消费与终态回放。
#[tokio::test]
async fn context_and_stream_flow() -> anyhow::Result<()> {
    let (addr, _a2a) = start_server().await?;
    let mut client = A2aClient::new(format!("http://{addr}/a2a"));

    // 客户端提供的 contextId 被服务端沿用；messageId 由客户端生成
    let first = client.message_send("first", Some("ctx-123")).await?;
    assert_eq!(first["contextId"], "ctx-123");
    assert!(first["history"][0]["messageId"].as_str().is_some());
    let second = client.message_send("second", Some("ctx-123")).await?;
    assert_eq!(second["contextId"], "ctx-123");
    assert_ne!(
        first["history"][0]["messageId"],
        second["history"][0]["messageId"]
    );

    // message/stream：submitted 快照帧 + 终态 Task 帧
    let (submitted, final_task) = client
        .message_stream("stream me", Some("ctx-9"))
        .await?;
    let submitted = submitted.expect("stream should yield submitted frame");
    assert_eq!(submitted["status"]["state"], "submitted");
    assert_eq!(submitted["contextId"], "ctx-9");
    assert_eq!(final_task["status"]["state"], "completed");
    assert_eq!(A2aClient::reply_text(&final_task), "echo: stream me");

    // 终态任务已落库可回放
    let got = client
        .tasks_get(final_task["id"].as_str().expect("task id"))
        .await?;
    assert_eq!(got["status"]["state"], "completed");
    Ok(())
}
