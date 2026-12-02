#![cfg(feature = "std")]
//! Batch A 快赢项回归测试：Basic/Bearer 认证解析、标准状态构造器与
//! Retry-After/RateLimit/Server-Timing 头、Alt-Svc 默认头注入、MJPEG
//! 组帧。

use base64::Engine;
use potato::{HttpMethod, HttpRequest, HttpResponse};

fn auth_header(value: &str) -> HttpRequest {
    let mut req = HttpRequest::new();
    req.set_header("Authorization", value);
    req
}

#[test]
fn basic_auth_credentials_roundtrip() {
    let creds = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
    let req = auth_header(&format!("Basic {creds}"));
    assert_eq!(
        req.basic_auth_credentials(),
        Some(("alice".to_string(), "s3cret".to_string()))
    );
}

#[test]
fn basic_auth_scheme_case_insensitive() {
    let creds = base64::engine::general_purpose::STANDARD.encode("u:p");
    let req = auth_header(&format!("bAsIc {creds}"));
    assert_eq!(
        req.basic_auth_credentials(),
        Some(("u".to_string(), "p".to_string()))
    );
}

#[test]
fn basic_auth_rejects_garbage() {
    // 非法 base64
    let req = auth_header("Basic !!not-base64!!");
    assert_eq!(req.basic_auth_credentials(), None);
    // 缺失冒号
    let creds = base64::engine::general_purpose::STANDARD.encode("no-colon");
    let req = auth_header(&format!("Basic {creds}"));
    assert_eq!(req.basic_auth_credentials(), None);
    // scheme 残缺（无空白分隔）
    let req = auth_header("BasicXXX");
    assert_eq!(req.basic_auth_credentials(), None);
    // 无头
    assert_eq!(HttpRequest::new().basic_auth_credentials(), None);
}

#[test]
fn bearer_token_parses() {
    let req = auth_header("Bearer tok_123");
    assert_eq!(req.bearer_token(), Some("tok_123"));
    let req = auth_header("bearer\ttok_456");
    assert_eq!(req.bearer_token(), Some("tok_456"));
    let req = auth_header("Bearertok");
    assert_eq!(req.bearer_token(), None);
}

fn response_header(res: &HttpResponse, name: &str) -> Option<String> {
    let bytes = String::from_utf8_lossy(&res.as_bytes(potato::CompressMode::None, None))
        .into_owned();
    let mut found = None;
    for line in bytes.lines().take(20) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case(name) {
                found = Some(v.trim().to_string());
            }
        }
        if line.is_empty() {
            break;
        }
    }
    found
}

#[test]
fn status_constructors_and_chainable_headers() {
    let res = HttpResponse::too_many_requests()
        .retry_after_secs(30)
        .rate_limit("100", "0", "30")
        .server_timing("db;dur=53");
    assert_eq!(res.http_code, 429);
    assert_eq!(response_header(&res, "Retry-After").as_deref(), Some("30"));
    assert_eq!(
        response_header(&res, "RateLimit-Limit").as_deref(),
        Some("100")
    );
    assert_eq!(
        response_header(&res, "RateLimit-Remaining").as_deref(),
        Some("0")
    );
    assert_eq!(response_header(&res, "RateLimit-Reset").as_deref(), Some("30"));
    assert_eq!(
        response_header(&res, "Server-Timing").as_deref(),
        Some("db;dur=53")
    );

    let res = HttpResponse::precondition_required();
    assert_eq!(res.http_code, 428);

    let res = HttpResponse::service_unavailable().retry_after_secs(5);
    assert_eq!(res.http_code, 503);
    assert_eq!(response_header(&res, "Retry-After").as_deref(), Some("5"));
}

#[test]
fn unauthorized_basic_challenges_with_realm() {
    let res = HttpResponse::unauthorized_basic("My \"App\"");
    assert_eq!(res.http_code, 401);
    // realm 内引号转义为单引号，保证头值合法
    assert_eq!(
        response_header(&res, "WWW-Authenticate").as_deref(),
        Some("Basic realm=\"My 'App'\"")
    );
}

#[test]
fn mjpeg_frame_format() {
    let jpeg: &[u8] = &[0xff, 0xd8, b'j', b'p', b'g', 0xff, 0xd9];
    let frame = HttpResponse::mjpeg_frame(jpeg);
    assert!(frame.starts_with(b"--frame\r\n"));
    let header_end = frame.windows(4).position(|w| w == b"\r\n\r\n").expect("header end");
    let header = String::from_utf8_lossy(&frame[..header_end]).into_owned();
    assert!(header.contains("Content-Type: image/jpeg"));
    assert!(header.contains("Content-Length: 7"));
    assert_eq!(&frame[header_end + 4..frame.len() - 2], jpeg);
    assert!(frame.ends_with(b"\r\n"));
}

#[tokio::test]
async fn alt_svc_header_injected_into_default_headers() {
    potato::ServerConfig::set_alt_svc("h3=\":41900\"");
    let mut server = potato::HttpServer::new("127.0.0.1:21900");
    let _ = server.alt_svc("h3=\":41900\"");
    server
        .configure(|ctx| {
            ctx.use_handlers();
        })
        .expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let mut stream = tokio::net::TcpStream::connect("127.0.0.1:21900")
        .await
        .expect("connect");
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(b"GET /alt-svc-probe HTTP/1.1\r\nHost: t\r\n\r\n")
        .await
        .expect("write");
    let mut buf = vec![0u8; 8192];
    let n = tokio::time::timeout(std::time::Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("timeout")
        .expect("read");
    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(text.contains("Alt-Svc: h3=\":41900\""), "resp: {text}");
}

#[test]
fn http_method_patch_exists_for_helper_batch() {
    // 方法枚举覆盖回归：标准头辅助批次涉及的 428/429 语义与 PATCH 共存
    assert_eq!(HttpMethod::PATCH.to_string(), "PATCH");
}
