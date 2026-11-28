//! proto 解码错误类型（生成代码与 well-known 解码共用）。

use std::fmt;

/// proto3 wire 解码错误。生成代码只构造这些变体；`Display` 面向人类阅读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    UnexpectedEof,
    InvalidVarint,
    InvalidTag,
    InvalidUtf8,
    WireTypeMismatch {
        field: u32,
        expected: u8,
        got: u8,
    },
    DepthExceeded,
    TruncatedFrame,
    InvalidWellKnown(String),
}

impl DecodeError {
    pub fn unexpected_eof() -> Self {
        DecodeError::UnexpectedEof
    }
    pub fn invalid_varint() -> Self {
        DecodeError::InvalidVarint
    }
    pub fn invalid_tag() -> Self {
        DecodeError::InvalidTag
    }
    pub fn invalid_utf8() -> Self {
        DecodeError::InvalidUtf8
    }
    pub fn depth_exceeded() -> Self {
        DecodeError::DepthExceeded
    }
    pub fn truncated_frame() -> Self {
        DecodeError::TruncatedFrame
    }
    pub fn wire_mismatch(field: u32, expected: u8, got: u8) -> Self {
        DecodeError::WireTypeMismatch {
            field,
            expected,
            got,
        }
    }
    pub fn invalid_well_known(msg: impl Into<String>) -> Self {
        DecodeError::InvalidWellKnown(msg.into())
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::UnexpectedEof => write!(f, "unexpected end of input"),
            DecodeError::InvalidVarint => write!(f, "invalid varint"),
            DecodeError::InvalidTag => write!(f, "invalid field tag"),
            DecodeError::InvalidUtf8 => write!(f, "invalid utf-8 in string field"),
            DecodeError::WireTypeMismatch {
                field,
                expected,
                got,
            } => write!(
                f,
                "wire type mismatch on field {field}: expected {expected}, got {got}"
            ),
            DecodeError::DepthExceeded => write!(f, "nesting depth limit exceeded"),
            DecodeError::TruncatedFrame => write!(f, "truncated grpc frame"),
            DecodeError::InvalidWellKnown(msg) => write!(f, "invalid well-known value: {msg}"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_forms() {
        let e = DecodeError::wire_mismatch(3, 0, 2);
        assert!(e.to_string().contains("field 3"));
        assert!(DecodeError::invalid_well_known("bad time").to_string().contains("bad time"));
        assert!(DecodeError::truncated_frame().to_string().contains("frame"));
    }
}
