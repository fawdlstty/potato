//! gRPC 客户端协议回归共用夹具（test_grpc_streaming_client.rs 与
// test_grpc_client_protocols.rs 共用；子目录模块不会成为独立测试二进制）。
//!
//! StreamOps 服务的参考实现 + h2c / h1 测试服务器起动 + OUT_DIR 生成类型
//! 转出口（测试文件统一经本模块的 pb 别名使用生成类型，避免多份 include!
//! 名义类型不一致）。
// 各测试二进制只用夹具的一个子集：未用项允许 dead_code/unused
#![allow(dead_code, unused_imports)]
#![cfg(feature = "grpc")]

pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

pub use pb::streaming::v1::{
    ChatMsg, CountMsg, StreamOps, StreamOpsClient, TextMsg, UploadItem, UploadSummary,
};

use potato::grpc::{GrpcCtxAccess, Result, Status, Streaming};
use std::sync::atomic::{AtomicU16, Ordering};

/// h2c / h1 测试端口计数器（24500-24599，低于 CI 临时端口段 32768 起，
/// 见 test_port_range_guard.rs 的约定；h2c 与 h1 各测试串行起动不冲突）
static PORT_COUNTER: AtomicU16 = AtomicU16::new(24500);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// h2c 就绪探测（端口 accept 即视为就绪）
/// 单次探测套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
/// SYN 会被静默丢弃直到 OS 级超时，不设上限会把探测拖到 ~130s
async fn wait_port(addr: &str) {
    for _ in 0..100 {
        let attempt = tokio::net::TcpStream::connect(addr);
        if tokio::time::timeout(std::time::Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("grpc test server did not come up at {addr}");
}

/// StreamOps 参考实现：宏完成 GrpcDispatch 包装与 inventory 注册。
pub struct StreamOpsImpl;

#[potato::grpc(StreamOpsImpl)]
impl StreamOps for StreamOpsImpl {
    /// client-streaming：聚合求和；value < 0 回 INVALID_ARGUMENT
    async fn upload_sum(&self, mut requests: Streaming<UploadItem>) -> Result<UploadSummary> {
        let mut count = 0i32;
        let mut total = 0i64;
        let mut tag = String::new();
        while let Some(item) = requests.recv().await {
            let item = item?;
            let value = item.value.unwrap_or_default();
            if value < 0 {
                return Err(Status::invalid_argument(format!(
                    "negative value {value}"
                )));
            }
            count += 1;
            total += value as i64;
            tag = item.tag.unwrap_or_default();
        }
        Ok(UploadSummary {
            count: Some(count),
            total: Some(total),
            tag: Some(tag),
        })
    }

    /// bidi：逐消息回显
    async fn echo_chat(&self, mut requests: Streaming<ChatMsg>) -> Result<Streaming<ChatMsg>> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ChatMsg>>(8);
        tokio::spawn(async move {
            while let Some(item) = requests.recv().await {
                let Ok(msg) = item else { continue };
                let echo = ChatMsg {
                    from: Some("server".to_string()),
                    text: Some(format!("echo: {}", msg.text.unwrap_or_default())),
                };
                if tx.send(Ok(echo)).await.is_err() {
                    return;
                }
            }
        });
        Ok(rx)
    }

    /// unary：文本重复 repeat 次
    async fn upper(&self, text: String, repeat: i32) -> Result<TextMsg> {
        Ok(TextMsg {
            text: Some(text.repeat(repeat.max(0) as usize)),
            repeat: Some(repeat),
        })
    }

    /// server-streaming：repeat 次逐消息下发
    async fn stream_count(&self, text: String, repeat: i32) -> Result<Streaming<CountMsg>> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<CountMsg>>(8);
        for i in 0..repeat.max(0) {
            if tx
                .send(Ok(CountMsg {
                    index: Some(i),
                    text: Some(text.clone()),
                }))
                .await
                .is_err()
            {
                break;
            }
        }
        Ok(rx)
    }

    /// unary 错误形态：恒回 PERMISSION_DENIED
    async fn forbidden(&self, _text: String, _repeat: i32) -> Result<TextMsg> {
        Err(Status::permission_denied("forbidden by policy"))
    }

    /// server-streaming 错误形态：首帧前即回 PERMISSION_DENIED
    async fn forbidden_stream(&self, _text: String, _repeat: i32) -> Result<Streaming<CountMsg>> {
        Err(Status::permission_denied("stream forbidden"))
    }

    /// grpc-timeout 回归：恒睡 2s
    async fn slow(&self, _text: String, _repeat: i32) -> Result<TextMsg> {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        Ok(TextMsg {
            text: Some("done".to_string()),
            repeat: Some(0),
        })
    }

    /// authorization metadata 回归：请求 authorization 头回显进 text
    ///（缺失回 "missing"）
    async fn who_am_i(&self, _text: String, _repeat: i32) -> Result<TextMsg> {
        let auth = self
            .grpc_ctx()
            .header("authorization")
            .unwrap_or("missing")
            .to_string();
        Ok(TextMsg {
            text: Some(auth),
            repeat: Some(0),
        })
    }
}

/// 起动 h2c 明文 gRPC 服务器（原生 gRPC / Connect 客户端回归用），
/// 返回 `127.0.0.1:port` 地址。
pub async fn start_h2c_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    wait_port(&addr).await;
    Ok(addr)
}

/// 起动带 CORS 配置（origin/headers/expose_headers 全 `*`）的 h2c gRPC
/// 服务器（gRPC-Web over h2 浏览器跨域回归用），返回 `127.0.0.1:port` 地址。
pub async fn start_h2c_cors_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_cors(potato::CorsConfig {
            origin: Some("*".to_string()),
            methods: Some("*".to_string()),
            headers: Some("*".to_string()),
            max_age: Some("86400".to_string()),
            credentials: false,
            expose_headers: Some("*".to_string()),
        });
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    wait_port(&addr).await;
    Ok(addr)
}

/// 起动带凭据态 CORS 配置（origin=`*` + credentials=true，响应按请求
/// Origin 镜像）的 h1 gRPC-Web 服务器，返回 `127.0.0.1:port` 地址。
pub async fn start_h1_cors_credentials_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_cors(potato::CorsConfig {
            origin: Some("*".to_string()),
            methods: Some("*".to_string()),
            headers: Some("*".to_string()),
            max_age: Some("86400".to_string()),
            credentials: true,
            expose_headers: Some("*".to_string()),
        });
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    wait_port(&addr).await;
    Ok(addr)
}

/// 起动 h1 服务器（gRPC-Web 客户端回归用），返回 `127.0.0.1:port` 地址。
pub async fn start_h1_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    wait_port(&addr).await;
    Ok(addr)
}

/// 消息 -> proto 编码字节（Connect unary / gRPC-Web 请求侧）
pub fn encode_msg(msg: &TextMsg) -> Vec<u8> {
    let mut buf = Vec::with_capacity(msg.encoded_len());
    msg.encode(&mut buf);
    buf
}
