//! potato gRPC / gRPC-Web 运行时支持（feature `grpc`）。
//!
//! 与 tonic 等库的核心差异（设计正本 design.md「gRPC / gRPC-Web 支持」节）：
//! - google.protobuf well-known types 一概映射为原生 Rust 类型；
//! - 非流式接口参数全部打散（客户端与服务端对称），不传整包 request
//!   struct；返回值不打散；
//! - 服务是 Controller 风格接口：`potato-build` 生成 service trait，
//!   服务端 = 用户 struct 实现该 trait + `#[potato::grpc]` 标注注册；
//!   客户端 = 生成的 `XxxClient` 实现同一 trait（可 mock）；
//! - 实现方法体内经 `self.grpc_ctx()` 获取客户端 IP / metadata 等上下文。
//!
//! 传输：原生 gRPC（仅 HTTP/2，`serve_http2` TLS 与 `serve_http2_without_encrypt` 明文）+
//! gRPC-Web（h1/h2 均可，浏览器接入）；gRPC 分发只认注册表内的精确
//! 路径表，content-type 非 grpc 家族或路径未注册一律回落普通 HTTP
//! 管线，同端口普通路由零影响。

pub mod client;
pub mod compress;
pub mod context;
pub mod decode_error;
pub mod registry;
pub mod server_common;
pub mod server_h1;
pub mod server_h2;
pub mod status;
pub mod streaming;
pub mod well_known;
pub mod wire;

pub use client::GrpcChannel;
pub use context::{current_grpc_context, GrpcCtxAccess, GrpcContext, Transport};
pub use decode_error::DecodeError;
pub use registry::{BoxGrpcFuture, GrpcDispatch, GrpcResponse, GrpcServiceFlag, MessageCodec};
pub use status::{Result, Status};
pub use streaming::Streaming;
pub use well_known::{Any, WellKnown, WellKnownMessage};

pub(crate) use registry::startup_prepare;
pub(crate) use server_common::is_grpc_content_type;
pub(crate) use server_h1::try_handle_h1;
pub(crate) use server_h2::{try_handle_h2, H2GrpcOutcome};

/// base64 标准编码（gRPC-Web +text、-bin metadata、Any JSON 透传、
/// 生成代码的 bytes 字段 JSON 转码）
pub fn base64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// base64 标准解码（容忍 URL-safe 字符差异不做，规范为标准字母表）
pub fn base64_decode(data: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

/// 消息载荷 gzip 解压（`grpc-encoding: gzip` / 帧压缩标志对应）；解压失败
/// 返回 `Err` 不 panic。公开薄入口：诊断工具与 fuzz 走同一实现。
pub fn decompress_message(payload: &[u8]) -> Result<Vec<u8>> {
    compress::gzip_decompress(payload)
}

// 生成代码使用的 serde 缺省跳过判定（proto3 隐式 presence：默认值在
// JSON 上省略，与 wire 编码一致）

macro_rules! opt_absent_num {
    ($name:ident, $ty:ty) => {
        pub fn $name(v: &Option<$ty>) -> bool {
            match v {
                None => true,
                Some(v) => *v == 0 as $ty,
            }
        }
    };
}

opt_absent_num!(opt_absent_i32, i32);
opt_absent_num!(opt_absent_i64, i64);
opt_absent_num!(opt_absent_u32, u32);
opt_absent_num!(opt_absent_u64, u64);
opt_absent_num!(opt_absent_f32, f32);
opt_absent_num!(opt_absent_f64, f64);

pub fn opt_absent_string(v: &Option<String>) -> bool {
    match v {
        None => true,
        Some(s) => s.is_empty(),
    }
}

pub fn opt_absent_bytes(v: &Option<Vec<u8>>) -> bool {
    match v {
        None => true,
        Some(b) => b.is_empty(),
    }
}

pub fn opt_absent_bool(v: &Option<bool>) -> bool {
    match v {
        None => true,
        Some(b) => !*b,
    }
}

// ===== 生成代码的 canonical proto JSON 数值转码辅助 =====

/// int32 JSON 解码（数字优先，字符串兜底）。
pub fn json_i32(v: &serde_json::Value) -> std::result::Result<i32, String> {
    if let Some(n) = v.as_i64() {
        return i32::try_from(n).map_err(|_| "int32 out of range".to_string());
    }
    if let Some(s) = v.as_str() {
        return s.parse::<i32>().map_err(|_| "invalid int32".to_string());
    }
    Err("expected int32".to_string())
}

/// int64 JSON 解码（canonical 为字符串形态，数字形态兼容）。
pub fn json_i64(v: &serde_json::Value) -> std::result::Result<i64, String> {
    if let Some(n) = v.as_i64() {
        return Ok(n);
    }
    if let Some(s) = v.as_str() {
        return s.parse::<i64>().map_err(|_| "invalid int64".to_string());
    }
    Err("expected int64".to_string())
}

/// uint32 JSON 解码。
pub fn json_u32(v: &serde_json::Value) -> std::result::Result<u32, String> {
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).map_err(|_| "uint32 out of range".to_string());
    }
    if let Some(s) = v.as_str() {
        return s.parse::<u32>().map_err(|_| "invalid uint32".to_string());
    }
    Err("expected uint32".to_string())
}

/// uint64 JSON 解码（canonical 为字符串形态，数字形态兼容）。
pub fn json_u64(v: &serde_json::Value) -> std::result::Result<u64, String> {
    if let Some(n) = v.as_u64() {
        return Ok(n);
    }
    if let Some(s) = v.as_str() {
        return s.parse::<u64>().map_err(|_| "invalid uint64".to_string());
    }
    Err("expected uint64".to_string())
}

/// f64 JSON 编码（非有限值走 canonical 字符串形态）。
pub fn json_f64(v: f64) -> serde_json::Value {
    if v.is_finite() {
        serde_json::Value::from(v)
    } else if v.is_nan() {
        serde_json::Value::String("NaN".to_string())
    } else if v > 0.0 {
        serde_json::Value::String("Infinity".to_string())
    } else {
        serde_json::Value::String("-Infinity".to_string())
    }
}

/// f32 JSON 编码。
pub fn json_f32(v: f32) -> serde_json::Value {
    if v.is_finite() {
        serde_json::Value::from(v)
    } else if v.is_nan() {
        serde_json::Value::String("NaN".to_string())
    } else if v > 0.0 {
        serde_json::Value::String("Infinity".to_string())
    } else {
        serde_json::Value::String("-Infinity".to_string())
    }
}

/// f64 JSON 解码（canonical 字符串形态 + 数字形态）。
pub fn parse_json_f64(v: &serde_json::Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    match v.as_str() {
        Some("NaN") => Some(f64::NAN),
        Some("Infinity") => Some(f64::INFINITY),
        Some("-Infinity") => Some(f64::NEG_INFINITY),
        Some(s) => s.parse().ok(),
        None => None,
    }
}

/// f32 JSON 解码。
pub fn parse_json_f32(v: &serde_json::Value) -> Option<f32> {
    if let Some(n) = v.as_f64() {
        return Some(n as f32);
    }
    match v.as_str() {
        Some("NaN") => Some(f32::NAN),
        Some("Infinity") => Some(f32::INFINITY),
        Some("-Infinity") => Some(f32::NEG_INFINITY),
        Some(s) => s.parse().ok(),
        None => None,
    }
}
