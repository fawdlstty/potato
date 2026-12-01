#![cfg(feature = "std")]
/// limit_size 宏 header= 参数生效测试：header 限制此前被宏解析后丢弃，
/// 现已接线进生成代码（handler 级双重保险检查），本测试钉住 413 行为。
use potato::{HttpRequest, HttpResponse, HttpServer};
use std::time::Duration;
use tokio::time::sleep;

#[tokio::test]
async fn test_limit_size_header_param() -> anyhow::Result<()> {
    #[potato::http_get("/header_limit")]
    #[potato::limit_size(header = 128, body = 1024 * 1024)]
    async fn header_limit(req: &mut HttpRequest) -> HttpResponse {
        HttpResponse::text("ok")
    }

    let port = 18201;
    let server_addr = format!("127.0.0.1:{port}");
    let mut server = HttpServer::new(&server_addr);
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;

    let url = format!("http://{}/header_limit", server_addr);

    // 小 header：正常通过
    let res = potato::get!(&url, Custom("X-Small") = "ok").await?;
    assert_eq!(res.http_code, 200, "small header request should pass");

    // 大 header（4096 字节 >> 128 限制）：413
    let big = "a".repeat(4096);
    let res = potato::get!(&url, Custom("X-Big") = big).await?;
    assert_eq!(res.http_code, 413, "oversized header should be rejected");

    server_handle.abort();
    Ok(())
}
