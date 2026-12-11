#![cfg(feature = "std")]
#![cfg(feature = "media")]
//! 流媒体管理 API（MediaApiHandler）集成测试：GET /list（JSON 流列表）、
//! POST /kick（按 scope 踢发布者 / 观看者）、方法错配 405、挂载内外
//! 路径语义与 mount 归一化。直调 handler（无网络端口，与 test_media_flv
//! 同模式）。
//!
//! 媒体总线是进程单例：并行用例共用同一总线，流 path 带 "api-*" 用例
//! 前缀保证全文件唯一；流列表断言一律按 path 过滤，不断言总数。

use potato::media::{MediaApiHandler, MediaProtocol, MediaRequest};
use potato::{HttpMethod, HttpRequest};

/// 直调 handler 的请求构造（body 为 JSON 字符串或 None）
fn api_request(method: HttpMethod, path: &str, body: Option<&str>) -> HttpRequest {
    let mut req = HttpRequest::new();
    req.method = method;
    req.url_path = path.into();
    req.client_addr = Some("127.0.0.1:24100".parse().expect("addr"));
    if let Some(b) = body {
        req.body = b.as_bytes().into();
    }
    req
}

/// 直调并断言有响应
async fn call(
    handler: &MediaApiHandler,
    method: HttpMethod,
    path: &str,
    body: Option<&str>,
) -> potato::HttpResponse {
    let mut req = api_request(method, path, body);
    handler
        .handle_request(&mut req)
        .await
        .unwrap_or_else(|| panic!("mounted path {path} must answer"))
}

/// 响应体文本（错误与 JSON 响应均为 data body）
fn body_text(res: &potato::HttpResponse) -> String {
    match &res.body {
        potato::HttpResponseBody::Data(d) => String::from_utf8_lossy(d).to_string(),
        _ => panic!("response must be data body"),
    }
}

// ============================================================
// 1. GET /list：JSON 流列表（publishing / protocol / viewers 按 path 断言）
// ============================================================
#[tokio::test]
async fn media_api_list_reports_streams() {
    let _pub1 = potato::push!("api-list/a").await.expect("publish ok");
    let _pub2 = potato::push!("api-list/b").await.expect("publish ok");
    let _sub = potato::media::subscribe(&MediaRequest::play("api-list/a", MediaProtocol::HttpFlv))
        .await
        .expect("subscribe ok");

    let handler = MediaApiHandler::new("/media");
    let res = call(&handler, HttpMethod::GET, "/media/list", None).await;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.get_header("Content-Type"), Some("application/json"));

    let value: potato::serde_json::Value =
        potato::serde_json::from_str(&body_text(&res)).expect("list must be json");
    let arr = value.as_array().expect("array of StreamInfo");
    let find = |path: &str| {
        arr.iter()
            .find(|i| i.get("path").and_then(|v| v.as_str()) == Some(path))
            .expect("stream entry present in list")
    };
    let a = find("api-list/a");
    assert_eq!(a.get("publishing").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(a.get("protocol").and_then(|v| v.as_str()), Some("rtmp"));
    assert_eq!(a.get("viewers").and_then(|v| v.as_u64()), Some(1));
    let b = find("api-list/b");
    assert_eq!(b.get("publishing").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(b.get("viewers").and_then(|v| v.as_u64()), Some(0));
}

// ============================================================
// 2. POST /kick scope=publisher：流下线（订阅通道关闭、entry 移除）
// ============================================================
#[tokio::test]
async fn media_api_kick_publisher_takes_stream_down() {
    let pub_handle = potato::push!("api-kick/a").await.expect("publish ok");
    let mut sub =
        potato::media::subscribe(&MediaRequest::play("api-kick/a", MediaProtocol::HttpFlv))
            .await
            .expect("subscribe ok");

    let handler = MediaApiHandler::new("/media");
    let res = call(
        &handler,
        HttpMethod::POST,
        "/media/kick",
        Some(r#"{"path":"api-kick/a","scope":"publisher"}"#),
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(body_text(&res), r#"{"kicked":true}"#);

    // 踢发布者 = 流下线：订阅通道关闭
    assert!(
        sub.recv().await.is_none(),
        "subscriber channel must close"
    );
    assert!(
        !potato::media::path_exists("api-kick/a"),
        "entry must be removed after publisher kick"
    );

    // 再次 kick 同 path → 404 "stream not found"
    let res = call(
        &handler,
        HttpMethod::POST,
        "/media/kick",
        Some(r#"{"path":"api-kick/a"}"#),
    )
    .await;
    assert_eq!(res.http_code, 404);
    assert_eq!(body_text(&res), "stream not found");
    drop(pub_handle);
}

// ============================================================
// 3. POST /kick scope=viewers：断全部观看者，发布者保留
// ============================================================
#[tokio::test]
async fn media_api_kick_viewers_keeps_publisher() {
    let pub_handle = potato::push!("api-kick/b").await.expect("publish ok");
    let mut sub1 =
        potato::media::subscribe(&MediaRequest::play("api-kick/b", MediaProtocol::HttpFlv))
            .await
            .expect("subscribe ok");
    let mut sub2 =
        potato::media::subscribe(&MediaRequest::play("api-kick/b", MediaProtocol::WsFlv))
            .await
            .expect("subscribe ok");

    let handler = MediaApiHandler::new("/media");
    let res = call(
        &handler,
        HttpMethod::POST,
        "/media/kick",
        Some(r#"{"path":"api-kick/b","scope":"viewers"}"#),
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(body_text(&res), r#"{"kicked":2}"#);

    assert!(sub1.recv().await.is_none(), "viewer 1 must be disconnected");
    assert!(sub2.recv().await.is_none(), "viewer 2 must be disconnected");

    // 发布者保留：path 仍在且 publishing = true，viewers 归零
    assert!(potato::media::path_exists("api-kick/b"));
    let streams = potato::media::streams().await;
    let info = streams
        .iter()
        .find(|i| i.path == "api-kick/b")
        .expect("stream still listed");
    assert!(info.publishing, "publisher must survive viewers kick");
    let res = call(&handler, HttpMethod::GET, "/media/list", None).await;
    let value: potato::serde_json::Value =
        potato::serde_json::from_str(&body_text(&res)).expect("list must be json");
    let entry = value
        .as_array()
        .expect("array")
        .iter()
        .find(|i| i.get("path").and_then(|v| v.as_str()) == Some("api-kick/b"))
        .expect("entry present");
    assert_eq!(entry.get("viewers").and_then(|v| v.as_u64()), Some(0));
    drop(pub_handle);
}

// ============================================================
// 4. POST /kick 错误形态：缺 path / 非法 body / 未知 scope → 400
// ============================================================
#[tokio::test]
async fn media_api_kick_error_shapes() {
    let _pub = potato::push!("api-err/s").await.expect("publish ok");
    let handler = MediaApiHandler::new("/media");

    // body 非 JSON → 400
    let res = call(
        &handler,
        HttpMethod::POST,
        "/media/kick",
        Some("not-json"),
    )
    .await;
    assert_eq!(res.http_code, 400);

    // 缺 path 字段 → 400
    let res = call(
        &handler,
        HttpMethod::POST,
        "/media/kick",
        Some(r#"{"scope":"publisher"}"#),
    )
    .await;
    assert_eq!(res.http_code, 400);
    assert!(body_text(&res).contains("path"), "hint names the field");

    // 未知 scope（path 在位，先过存在性检查）→ 400
    let res = call(
        &handler,
        HttpMethod::POST,
        "/media/kick",
        Some(r#"{"path":"api-err/s","scope":"both"}"#),
    )
    .await;
    assert_eq!(res.http_code, 400);
    assert!(body_text(&res).contains("unknown scope"));
}

// ============================================================
// 5. 方法错配与路径语义：405 / 404 / None 回落 / mount 归一化
// ============================================================
#[tokio::test]
async fn media_api_method_and_path_fallthrough() {
    let handler = MediaApiHandler::new("/media");

    // 方法错配 → 405
    let res = call(&handler, HttpMethod::GET, "/media/kick", None).await;
    assert_eq!(res.http_code, 405, "GET /kick must be 405");
    let res = call(&handler, HttpMethod::POST, "/media/list", Some("{}")).await;
    assert_eq!(res.http_code, 405, "POST /list must be 405");

    // 挂载内未知子路径 / 裸挂载根 → 404
    let res = call(&handler, HttpMethod::GET, "/media/nope", None).await;
    assert_eq!(res.http_code, 404);
    let res = call(&handler, HttpMethod::GET, "/media", None).await;
    assert_eq!(res.http_code, 404);

    // 挂载外 / 前缀相似 → None 回落管线
    let mut req = api_request(HttpMethod::GET, "/other/list", None);
    assert!(handler.handle_request(&mut req).await.is_none(), "unmounted path falls through");
    let mut req = api_request(HttpMethod::GET, "/mediaabc/list", None);
    assert!(
        handler.handle_request(&mut req).await.is_none(),
        "prefix-similar path falls through"
    );

    // mount 归一化："media"（无前导 '/'）等价 "/media"
    let handler2 = MediaApiHandler::new("media");
    let res = call(&handler2, HttpMethod::GET, "/media/list", None).await;
    assert_eq!(res.http_code, 200);
}
