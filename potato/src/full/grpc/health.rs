//! gRPC 标准健康检查服务（grpc.health.v1，feature `grpc`）。
//!
//! 随 grpc feature 编译期生成（`potato/proto/health.proto` 经 build.rs
//! 进 OUT_DIR）并经 inventory 自动注册——所有 potato gRPC 服务器无需任何
//! 配置即具备 `/grpc.health.v1.Health/Check` 与 `/Watch`；业务方经
//! [`set_serving`] / [`set_not_serving`] / [`set_status`] 维护状态。
//!
//! 语义对照官方健康检查规范：
//! - 空服务名（`""`）为整体健康状态，默认 `SERVING`；
//! - 未登记的非空服务名：`Check` 返回 `NOT_FOUND` Status（规范推荐行为）；
//! - `Watch` 持续推送状态变化（`tokio::sync::watch` 广播），客户端断开
//!   即自然结束。

use std::collections::HashMap;
use std::sync::LazyLock;
use tokio::sync::{mpsc, watch, RwLock};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

pub use pb::grpc::health::v1::health_check_response::ServingStatus;
use pb::grpc::health::v1::{Health, HealthCheckRequest, HealthCheckResponse};

/// 健康检查客户端便捷入口：对任意 potato gRPC 服务器（或任何
/// grpc.health.v1 兼容服务）发起 Check / Watch，基于
/// [`GrpcChannel`](crate::grpc::GrpcChannel) 的 invoke 收发。生成类型
/// 留在本模块内部，调用方只拿 [`ServingStatus`] 与流。
pub mod client {
    use super::pb;
    use super::{HealthCheckRequest, HealthCheckResponse, ServingStatus};
    use crate::grpc::{map_decode, GrpcChannel, Result, Streaming, Status};

    /// 路径常量挂在生成客户端上（Client 侧 PATH_* 为标准 gRPC wire 发射
    /// 形态，与 tonic 等标准服务端路由互通；trait 同名常量为 dotted 注册键）
    use pb::grpc::health::v1::HealthClient;

    fn encode_request(service: &str) -> Vec<u8> {
        let request = HealthCheckRequest {
            service: Some(service.to_string()),
        };
        let mut buf = Vec::with_capacity(request.encoded_len());
        request.encode(&mut buf);
        buf
    }

    fn decode_status(payload: Vec<u8>) -> Result<ServingStatus> {
        let response = HealthCheckResponse::decode(&payload)
            .map_err(|e| Status::internal(format!("decode health response failed: {e}")))?;
        Ok(response.status.unwrap_or(ServingStatus::UNKNOWN))
    }

    /// 健康检查：返回服务当前状态。未登记服务按规范回 NOT_FOUND Status
    /// （与服务端 `Check` 语义一致，可区分「未登记」与「NOT_SERVING」）。
    pub async fn check(channel: &GrpcChannel, service: &str) -> Result<ServingStatus> {
        let payload = channel
            .invoke_unary(HealthClient::PATH_CHECK, encode_request(service))
            .await?;
        decode_status(payload)
    }

    /// 健康状态监听：持续推送状态变化（未登记服务按规范持续推
    /// SERVICE_UNKNOWN，流不结束）。返回 `Streaming<ServingStatus>`。
    pub async fn watch(
        channel: &GrpcChannel,
        service: &str,
    ) -> Result<Streaming<ServingStatus>> {
        let stream = channel
            .invoke_server_streaming(HealthClient::PATH_WATCH, encode_request(service))
            .await?;
        Ok(map_decode(stream, decode_status))
    }
}

/// 服务名 → 状态总表（含整体 `""`）。RwLock 走 tokio 异步锁：Watch 在
/// 持锁写路径上与异步任务交互，避免 std 锁跨 await。
static HEALTH_STATUSES: LazyLock<RwLock<HashMap<String, ServingStatus>>> =
    LazyLock::new(|| RwLock::new(HashMap::from([(
        String::new(),
        ServingStatus::SERVING,
    )])));

/// 状态变更广播源：Watch 流的更新信号。载荷为 ()——订阅者收到信号后
/// 重读总表，避免每次变更克隆整表。
static STATUS_CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

/// 设置服务健康状态（登记不存在的服务）。`""` 为整体状态。
pub async fn set_status(service: impl Into<String>, status: ServingStatus) {
    let mut map = HEALTH_STATUSES.write().await;
    map.insert(service.into(), status);
    let _ = STATUS_CHANGED.send(());
}

/// 便捷入口：标记服务 `SERVING`。
pub async fn set_serving(service: impl Into<String>) {
    set_status(service, ServingStatus::SERVING).await;
}

/// 便捷入口：标记服务 `NOT_SERVING`。
pub async fn set_not_serving(service: impl Into<String>) {
    set_status(service, ServingStatus::NOT_SERVING).await;
}

/// 移除服务登记（`Check` 将回到 `NOT_FOUND`；整体 `""` 不可移除）。
pub async fn clear(service: &str) {
    if service.is_empty() {
        return;
    }
    let mut map = HEALTH_STATUSES.write().await;
    map.remove(service);
    let _ = STATUS_CHANGED.send(());
}

async fn current_status(service: &str) -> Option<ServingStatus> {
    HEALTH_STATUSES.read().await.get(service).copied()
}

/// 内置健康检查服务实现（inventory 自动注册，无需用户配置）。
struct HealthService;

#[potato::grpc(HealthService)]
impl pb::grpc::health::v1::Health for HealthService {
    async fn check(&self, service: String) -> crate::grpc::Result<HealthCheckResponse> {
        match current_status(&service).await {
            Some(status) => Ok(HealthCheckResponse {
                status: Some(status),
            }),
            // 规范推荐：未登记服务返回 NOT_FOUND（gRPC Status），客户端
            // 据此区分「未登记」与「NOT_SERVING」
            None => Err(crate::grpc::Status::not_found(format!(
                "unknown service {service:?}"
            ))),
        }
    }

    async fn watch(
        &self,
        service: String,
    ) -> crate::grpc::Result<crate::grpc::Streaming<HealthCheckResponse>> {
        let mut rx = STATUS_CHANGED.subscribe();
        let (tx, rx_out) = mpsc::channel::<crate::grpc::Result<HealthCheckResponse>>(8);

        // 首帧：当前状态（未登记服务按规范以 SERVICE_UNKNOWN 状态持续
        // 推送，流不结束——与 Check 的 NOT_FOUND 语义相区分）
        let mut last = current_status(&service)
            .await
            .unwrap_or(ServingStatus::SERVICE_UNKNOWN);
        if tx
            .send(Ok(HealthCheckResponse {
                status: Some(last),
            }))
            .await
            .is_err()
        {
            // 首帧即失败 = 客户端已断开：直接回收发送端结束流
            return Ok(mpsc::channel(1).1);
        }

        // 后续帧：状态变化时推送
        tokio::spawn(async move {
            loop {
                if rx.changed().await.is_err() {
                    return;
                }
                let Some(status) = current_status(&service).await else {
                    continue;
                };
                if status == last {
                    continue;
                }
                last = status;
                if tx
                    .send(Ok(HealthCheckResponse {
                        status: Some(status),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(rx_out)
    }
}
