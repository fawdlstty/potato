#![cfg(all(feature = "grpc", feature = "http2"))]
//! potato-build 生成客户端（`XxxClient`）unary / server-streaming / metadata
//! 面回归：真实 h2c socket 打生成 stub——unary 成功往返、服务端 Status 错误
//! 传播（unary trailers-only 与流内两种形态）、authorization metadata 经
//! with_metadata 到服务端 grpc_ctx 可读、server-streaming 逐消息解码。
//! （client-streaming / bidi / per-RPC grpc-timeout 见
//! test_grpc_streaming_client.rs；Connect / Health / Reflection /
//! gRPC-Web 客户端见 test_grpc_client_protocols.rs。）

mod streaming_fixture;

use potato::grpc::Status;
use streaming_fixture::{start_h2c_server, StreamOps, StreamOpsClient};

#[tokio::test]
async fn generated_client_unary_roundtrip() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let back = client.upper("ab".to_string(), 3).await?;
    assert_eq!(back.text.as_deref(), Some("ababab"));
    assert_eq!(back.repeat, Some(3));
    Ok(())
}

#[tokio::test]
async fn generated_client_unary_error_status() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let err = client
        .forbidden("x".to_string(), 1)
        .await
        .expect_err("forbidden must fail");
    assert_eq!(err.code, Status::PERMISSION_DENIED, "got: {err}");
    assert_eq!(err.message, "forbidden by policy");
    Ok(())
}

/// 调用级 with_metadata（authorization）经 GrpcChannel 请求头到达服务端，
/// handler 经 grpc_ctx() 读回。
#[tokio::test]
async fn generated_client_authorization_metadata_reaches_server() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let back = client
        .with_metadata(&[("authorization", "Bearer tok-123")])
        .who_am_i("ignored".to_string(), 0)
        .await?;
    assert_eq!(back.text.as_deref(), Some("Bearer tok-123"));

    // 不带 metadata：服务端读不到（"missing"）
    let back = client.who_am_i("ignored".to_string(), 0).await?;
    assert_eq!(back.text.as_deref(), Some("missing"));
    Ok(())
}

#[tokio::test]
async fn generated_client_server_streaming_roundtrip() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let mut stream = client.stream_count("s".to_string(), 4).await?;
    let mut indices = Vec::new();
    while let Some(item) = stream.recv().await {
        let msg = item?;
        indices.push(msg.index.expect("index"));
        assert_eq!(msg.text.as_deref(), Some("s"));
    }
    assert_eq!(indices, vec![0, 1, 2, 3]);
    Ok(())
}

/// server-streaming 首帧前错误（服务端返回 Err）：trailers-only 形态，
/// 错误在调用级 Result 直接返回（不进流项）
#[tokio::test]
async fn generated_client_server_streaming_error_propagates() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = StreamOpsClient::connect(&format!("http://{addr}"))?;

    let err = client
        .forbidden_stream("x".to_string(), 1)
        .await
        .expect_err("forbidden stream must fail");
    assert_eq!(err.code, Status::PERMISSION_DENIED, "got: {err}");
    assert_eq!(err.message, "stream forbidden");
    Ok(())
}
