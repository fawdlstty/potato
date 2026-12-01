#![cfg(feature = "std")]
/// 钉住宏包装层「async 且无 max_concurrency + SessionCache」形态的 Cookie 应用：
/// 该形态的展开此前漏掉结尾的 apply_cookies（Set-Cookie 不写入响应），
/// 展开逻辑统一后必须生效，本测试防止回归。
use potato::{HttpRequest, HttpResponse, HttpServer, SessionCache};
use std::time::Duration;
use tokio::time::sleep;

#[tokio::test]
async fn test_async_no_semaphore_session_cookie_applied() -> anyhow::Result<()> {
    #[potato::http_get("/cookie/async-apply")]
    async fn cookie_handler(_req: &mut HttpRequest, cache: &mut SessionCache) -> HttpResponse {
        // async handler、无 max_concurrency、无 preprocess/postprocess：
        // 命中宏展开统一体的默认形态，Set-Cookie 必须出现在响应里
        cache.set_cookie("pinned", "apply_cookies");
        HttpResponse::text("ok")
    }

    SessionCache::set_jwt_secret(b"test-secret-key").await;
    let test_token = SessionCache::generate_token(9527, Duration::from_secs(3600)).await?;

    let port = 18200;
    let server_addr = format!("127.0.0.1:{port}");
    let mut server = HttpServer::new(&server_addr);
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;

    let url = format!("http://{}/cookie/async-apply", server_addr);
    let response = potato::get!(&url, Authorization = format!("Bearer {}", test_token)).await?;

    assert_eq!(response.http_code, 200);
    assert!(
        response.headers.contains_key("Set-Cookie"),
        "async 无信号量形态的 handler 必须把 SessionCache cookie 写入响应"
    );
    let cookie = response
        .headers
        .get("Set-Cookie")
        .expect("Set-Cookie existence checked above")
        .clone();
    assert!(
        cookie.contains("pinned=apply_cookies"),
        "unexpected Set-Cookie content: {cookie}"
    );

    server_handle.abort();
    Ok(())
}
