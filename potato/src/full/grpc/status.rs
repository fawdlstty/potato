//! gRPC 状态码与错误模型。
//!
//! [`Status`] 对齐标准 gRPC 16 个状态码；用户方法返回 `Err(Status)` 后由
//! 传输层写进 `grpc-status` / `grpc-message`（原生 h2 trailers 或 gRPC-Web
//! 尾帧）。

use std::fmt;

/// gRPC 调用统一返回类型：`Err` 即 [`Status`]（错误码）。
///
/// 生成 trait / 客户端接口与 grpc 模块公开 API 一概用单参数形态
/// `Result<T>`；非 Status 错误仍写全形 `std::result::Result<T, E>`。
pub type Result<T> = std::result::Result<T, Status>;

/// gRPC 调用状态：`code` 对齐标准 16 个 gRPC 状态码常量，`message` 为
/// 人类可读错误描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub code: u32,
    pub message: String,
}

impl Status {
    pub const OK: u32 = 0;
    pub const CANCELLED: u32 = 1;
    pub const UNKNOWN: u32 = 2;
    pub const INVALID_ARGUMENT: u32 = 3;
    pub const DEADLINE_EXCEEDED: u32 = 4;
    pub const NOT_FOUND: u32 = 5;
    pub const ALREADY_EXISTS: u32 = 6;
    pub const PERMISSION_DENIED: u32 = 7;
    pub const RESOURCE_EXHAUSTED: u32 = 8;
    pub const FAILED_PRECONDITION: u32 = 9;
    pub const ABORTED: u32 = 10;
    pub const OUT_OF_RANGE: u32 = 11;
    pub const UNIMPLEMENTED: u32 = 12;
    pub const INTERNAL: u32 = 13;
    pub const UNAVAILABLE: u32 = 14;
    pub const DATA_LOSS: u32 = 15;
    pub const UNAUTHENTICATED: u32 = 16;

    pub fn new(code: u32, message: impl Into<String>) -> Self {
        Status {
            code,
            message: message.into(),
        }
    }

    pub const fn is_ok(&self) -> bool {
        self.code == Self::OK
    }

    /// grpc-status: 0 的成功状态（无消息文本）
    pub const fn ok_message() -> Self {
        Status {
            code: Self::OK,
            message: String::new(),
        }
    }

    /// `code` 的规范名（CANCELLED / NOT_FOUND / ...），用于日志与测试。
    pub fn code_name(&self) -> &'static str {
        match self.code {
            Self::OK => "OK",
            Self::CANCELLED => "CANCELLED",
            Self::UNKNOWN => "UNKNOWN",
            Self::INVALID_ARGUMENT => "INVALID_ARGUMENT",
            Self::DEADLINE_EXCEEDED => "DEADLINE_EXCEEDED",
            Self::NOT_FOUND => "NOT_FOUND",
            Self::ALREADY_EXISTS => "ALREADY_EXISTS",
            Self::PERMISSION_DENIED => "PERMISSION_DENIED",
            Self::RESOURCE_EXHAUSTED => "RESOURCE_EXHAUSTED",
            Self::FAILED_PRECONDITION => "FAILED_PRECONDITION",
            Self::ABORTED => "ABORTED",
            Self::OUT_OF_RANGE => "OUT_OF_RANGE",
            Self::UNIMPLEMENTED => "UNIMPLEMENTED",
            Self::INTERNAL => "INTERNAL",
            Self::UNAVAILABLE => "UNAVAILABLE",
            Self::DATA_LOSS => "DATA_LOSS",
            Self::UNAUTHENTICATED => "UNAUTHENTICATED",
            _ => "UNKNOWN",
        }
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(Self::CANCELLED, message)
    }
    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new(Self::UNKNOWN, message)
    }
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(Self::INVALID_ARGUMENT, message)
    }
    pub fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self::new(Self::DEADLINE_EXCEEDED, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(Self::NOT_FOUND, message)
    }
    pub fn already_exists(message: impl Into<String>) -> Self {
        Self::new(Self::ALREADY_EXISTS, message)
    }
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(Self::PERMISSION_DENIED, message)
    }
    pub fn resource_exhausted(message: impl Into<String>) -> Self {
        Self::new(Self::RESOURCE_EXHAUSTED, message)
    }
    pub fn failed_precondition(message: impl Into<String>) -> Self {
        Self::new(Self::FAILED_PRECONDITION, message)
    }
    pub fn aborted(message: impl Into<String>) -> Self {
        Self::new(Self::ABORTED, message)
    }
    pub fn out_of_range(message: impl Into<String>) -> Self {
        Self::new(Self::OUT_OF_RANGE, message)
    }
    pub fn unimplemented(message: impl Into<String>) -> Self {
        Self::new(Self::UNIMPLEMENTED, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(Self::INTERNAL, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(Self::UNAVAILABLE, message)
    }
    pub fn data_loss(message: impl Into<String>) -> Self {
        Self::new(Self::DATA_LOSS, message)
    }
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(Self::UNAUTHENTICATED, message)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.code_name(), self.code)?;
        if !self.message.is_empty() {
            write!(f, ": {}", self.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for Status {}

/// HTTP 状态码到 gRPC 状态码的映射（gRPC-over-HTTP/2 规范表）。
pub(crate) fn status_from_http_code(code: u16) -> u32 {
    match code {
        400 => Status::INTERNAL,
        401 => Status::UNAUTHENTICATED,
        403 => Status::PERMISSION_DENIED,
        404 => Status::UNIMPLEMENTED,
        429 | 502 | 503 | 504 => Status::UNAVAILABLE,
        _ => Status::UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_names_and_constructors() {
        assert_eq!(Status::unimplemented("x").code, Status::UNIMPLEMENTED);
        assert_eq!(Status::internal("boom").code_name(), "INTERNAL");
        assert!(Status::new(Status::OK, "").is_ok());
        assert!(!Status::not_found("").is_ok());
        assert_eq!(status_from_http_code(503), Status::UNAVAILABLE);
        assert_eq!(status_from_http_code(418), Status::UNKNOWN);
    }
}
