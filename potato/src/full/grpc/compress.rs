//! grpc 消息载荷压缩（grpc-encoding: gzip）与 base64 辅助。

use super::status::Status;
use std::io::{Read, Write};

/// gzip 压缩（grpc-encoding: gzip）
pub(crate) fn gzip_compress(data: &[u8]) -> Result<Vec<u8>, Status> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(data)
        .and_then(|_| encoder.finish())
        .map_err(|e| Status::internal(format!("gzip compress failed: {e}")))
}

/// gzip 解压（MultiGzDecoder 容忍拼接流）
pub(crate) fn gzip_decompress(data: &[u8]) -> Result<Vec<u8>, Status> {
    let mut decoder = flate2::read::MultiGzDecoder::new(data);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| Status::internal(format!("gzip decompress failed: {e}")))?;
    Ok(out)
}

/// `grpc-accept-encoding` 头是否声明支持 gzip
pub(crate) fn accepts_gzip(header_value: Option<&str>) -> bool {
    header_value
        .map(|v| v.split(',').any(|p| p.trim().eq_ignore_ascii_case("gzip")))
        .unwrap_or(false)
}

/// 解析请求侧 `grpc-encoding` 头：identity/缺席 = None；gzip = Some(true)；
/// 其他 = 不支持。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestCompression {
    Identity,
    Gzip,
    Unsupported(String),
}

pub(crate) fn parse_request_encoding(value: Option<&str>) -> RequestCompression {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => RequestCompression::Identity,
        Some(v) if v.eq_ignore_ascii_case("identity") => RequestCompression::Identity,
        Some(v) if v.eq_ignore_ascii_case("gzip") => RequestCompression::Gzip,
        Some(v) => RequestCompression::Unsupported(v.to_string()),
    }
}

/// gRPC-Web 尾帧里 `grpc-message` 的最小 percent-encoding（规范要求非
/// ASCII 与控制字符转义；保持 ASCII 可打印原样）。
pub(crate) fn percent_encode_message(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    for b in msg.bytes() {
        match b {
            b'%' => out.push_str("%25"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_roundtrip() {
        let data = b"hello hello hello hello grpc gzip".repeat(8);
        let compressed = gzip_compress(&data).unwrap();
        assert!(compressed.len() < data.len());
        assert_eq!(gzip_decompress(&compressed).unwrap(), data);
        assert!(gzip_decompress(b"not gzip").is_err());
    }

    #[test]
    fn accept_encoding_parsing() {
        assert!(accepts_gzip(Some("gzip")));
        assert!(accepts_gzip(Some("identity, gzip, snappy")));
        assert!(accepts_gzip(Some("GZIP")));
        assert!(!accepts_gzip(Some("identity")));
        assert!(!accepts_gzip(None));
    }

    #[test]
    fn request_encoding_parsing() {
        assert_eq!(parse_request_encoding(None), RequestCompression::Identity);
        assert_eq!(parse_request_encoding(Some("gzip")), RequestCompression::Gzip);
        assert_eq!(
            parse_request_encoding(Some("snappy")),
            RequestCompression::Unsupported("snappy".to_string())
        );
    }

    #[test]
    fn percent_encoding() {
        assert_eq!(percent_encode_message("plain-ok"), "plain-ok");
        assert_eq!(percent_encode_message("a%b"), "a%25b");
        assert_eq!(percent_encode_message("中文"), "%E4%B8%AD%E6%96%87");
    }
}
