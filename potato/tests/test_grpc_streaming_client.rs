#![cfg(all(feature = "grpc", feature = "http2"))]
//! gRPC client-streaming / bidi-streaming 客户端回归（todo_client.md
//! item 21）：生成客户端双流式签名 -> GrpcChannel 逐帧请求发送 ->
//! 服务端逐消息接收 dispatch 的真实 h2c 链路。
//!
//! - client-streaming unary 响应（聚合）；
//! - 处理器返回 Status 的错误传播；
//! - 请求流 `Err` 项 = 调用方以该 Status 中止本 RPC；
//! - bidi 并发双向泵；
//! - per-RPC `grpc-timeout`（with_timeout）服务端 DEADLINE_EXCEEDED。

mod streaming_fixture;

use potato::grpc::Status;
use streaming_fixture::{pb, start_h2c_server, StreamOps, StreamOpsClient, UploadItem};

fn item(value: i32, tag: &str) -> UploadItem {
    UploadItem {
        value: Some(value),
        tag: Some(tag.to_string()),
    }
}

#[tokio::test]
async fn client_streaming_sum_roundtrip() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    // 容量须 ≥ 全部消息：消费端（客户端泵）在 upload_sum 被调用后才启动，
    // 先发满再调用会在容量耗尽时自锁
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    for v in 1..=5 {
        tx.send(Ok(item(v, &format!("t{v}")))).await?;
    }
    drop(tx);
    let summary = client.upload_sum(rx).await?;
    assert_eq!(summary.count, Some(5));
    assert_eq!(summary.total, Some(15));
    assert_eq!(summary.tag.as_deref(), Some("t5"));
    Ok(())
}

#[tokio::test]
async fn client_streaming_handler_status_propagates() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tx.send(Ok(item(1, "ok"))).await?;
    tx.send(Ok(item(-3, "bad"))).await?;
    drop(tx);
    let err = client
        .upload_sum(rx)
        .await
        .expect_err("negative value must fail");
    assert_eq!(err.code, Status::INVALID_ARGUMENT, "got: {err}");
    assert!(err.message.contains("-3"));
    Ok(())
}

/// 请求流中的 `Err` 项 = 调用方以该 Status 中止：客户端立即回传该状态，
/// 不等服务端响应。
#[tokio::test]
async fn client_streaming_request_stream_abort() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tx.send(Ok(item(1, "ok"))).await?;
    tx.send(Err(Status::permission_denied("caller aborts")))
        .await?;
    drop(tx);
    let err = client
        .upload_sum(rx)
        .await
        .expect_err("request-stream Err must abort the call");
    assert_eq!(err.code, Status::PERMISSION_DENIED, "got: {err}");
    assert_eq!(err.message, "caller aborts");
    Ok(())
}

#[tokio::test]
async fn bidi_echo_concurrent_pump() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let (tx, rx) =
        tokio::sync::mpsc::channel::<potato::grpc::Result<pb::streaming::v1::ChatMsg>>(4);
    let mut stream = client.echo_chat(rx).await?;

    // 发送与接收并发：请求侧持续 send_data，响应侧逐消息收取
    let send_task = tokio::spawn(async move {
        for i in 0..6 {
            let msg = pb::streaming::v1::ChatMsg {
                from: Some(format!("client{i}")),
                text: Some(format!("hello-{i}")),
            };
            tx.send(Ok(msg)).await.map_err(|e| e.to_string())?;
        }
        drop(tx);
        Ok::<(), String>(())
    });

    let mut got = Vec::new();
    while let Some(item) = stream.recv().await {
        got.push(item?);
        if got.len() == 6 {
            break;
        }
    }
    send_task
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    assert_eq!(got.len(), 6);
    for (i, msg) in got.iter().enumerate() {
        assert_eq!(msg.from.as_deref(), Some("server"));
        assert_eq!(msg.text.as_deref(), Some(format!("echo: hello-{i}").as_str()));
    }
    Ok(())
}

#[tokio::test]
async fn per_rpc_grpc_timeout_deadline_exceeded() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    // 不带超时：慢方法正常返回（2s 服务端睡醒窗口）
    let ok = client
        .slow("x".to_string(), 0)
        .await
        .expect("slow call must succeed");
    assert_eq!(ok.text.as_deref(), Some("done"));

    // 带 100ms 超时：服务端按 grpc-timeout 回 DEADLINE_EXCEEDED
    let err = client
        .with_timeout(std::time::Duration::from_millis(100))
        .slow("x".to_string(), 0)
        .await
        .expect_err("timeout must fire");
    assert_eq!(err.code, Status::DEADLINE_EXCEEDED, "got: {err}");
    Ok(())
}
