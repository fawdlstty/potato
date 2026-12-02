#![cfg(feature = "grpc")]
//! 内置 gRPC 健康检查服务回归：自动注册、Check 状态语义（SERVING/
//! NOT_SERVING/未登记 NOT_FOUND）、Watch 状态变化推送、整体空服务名。

use potato::grpc::health::{set_not_serving, set_serving};

// include! 生成物每 crate 编译单元一份名义类型：断言用本测试本地 pb 副本的
// ServingStatus（客户端响应类型即它），potato::grpc::health 的同名 re-export
// 是 potato 内部副本，二者不可互比。
use pb::grpc::health::v1::health_check_response::ServingStatus;

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

use pb::grpc::health::v1::{Health, HealthClient};

static PORT_COUNTER: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(22800);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

async fn start_h2c_server() -> anyhow::Result<String> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    // h2c 就绪探测：直接依赖生成客户端的重试语义，这里只给启动窗口
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Ok(addr)
}

#[tokio::test]
async fn health_check_semantics() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = HealthClient::connect(&format!("http://{addr}"))?;

    // 未登记服务 → NOT_FOUND Status
    let err = client
        .check("no-such-service".to_string())
        .await
        .expect_err("unknown service must fail");
    assert_eq!(err.code, potato::grpc::Status::NOT_FOUND, "got: {err}");

    // 整体（空服务名）默认 SERVING
    let resp = client.check(String::new()).await?;
    assert_eq!(resp.status, Some(ServingStatus::SERVING));

    // 登记业务服务 → SERVING；标 NOT_SERVING → 生效
    set_serving("business.svc").await;
    let resp = client.check("business.svc".to_string()).await?;
    assert_eq!(resp.status, Some(ServingStatus::SERVING));
    set_not_serving("business.svc").await;
    let resp = client.check("business.svc".to_string()).await?;
    assert_eq!(resp.status, Some(ServingStatus::NOT_SERVING));
    Ok(())
}

#[tokio::test]
async fn health_watch_pushes_status_changes() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = HealthClient::connect(&format!("http://{addr}"))?;

    // 未登记服务 Watch：首帧 SERVICE_UNKNOWN（流不结束）
    let mut stream = client.watch("watch.svc".to_string()).await?;
    let first = stream.recv().await.expect("first watch frame")?;
    assert_eq!(first.status, Some(ServingStatus::SERVICE_UNKNOWN));

    // 登记 SERVING → 推送变化帧
    set_serving("watch.svc").await;
    let second = tokio::time::timeout(std::time::Duration::from_secs(3), stream.recv())
        .await
        .expect("watch update timeout")
        .expect("stream alive")?;
    assert_eq!(second.status, Some(ServingStatus::SERVING));
    Ok(())
}
