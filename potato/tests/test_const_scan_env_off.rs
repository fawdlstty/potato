//! 快扫关闭态测试（独立测试文件 = 独立进程，env 设置不影响其他测试）：
//! `POTATO_CONST_SCAN=0` 显式关闭时，常函数路由全部走全量链，
//! 响应语义不变。

use std::sync::atomic::{AtomicU16, Ordering};

use potato::HttpServer;

static PORT: AtomicU16 = AtomicU16::new(18720);

#[potato::http_get("/__potato_const_envoff__")]
const fn const_envoff_pin() -> potato::HttpResponse {
    potato::HttpResponse::const_text("const-envoff-body")
}

#[tokio::test]
async fn env_off_disables_scan_semantics_unchanged() -> anyhow::Result<()> {
    // edition2024 起 set_var 为 unsafe；本文件独占进程内 env，安全
    unsafe { std::env::set_var("POTATO_CONST_SCAN", "0") };

    let addr = format!("127.0.0.1:{}", PORT.load(Ordering::Relaxed));
    let mut server = HttpServer::new(&addr);
    let _ = server.configure(|ctx| ctx.use_handlers());
    let handle = tokio::spawn(async move { server.serve_http().await });

    // 就绪重试
    let mut res = None;
    for _ in 0..50 {
        let url = format!("http://{addr}/__potato_const_envoff__");
        if let Ok(r) = potato::get!(url.as_str()).await {
            res = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let res = res.expect("server should answer");
    assert_eq!(res.http_code, 200);
    match &res.body {
        potato::HttpResponseBody::Data(data) => {
            assert_eq!(String::from_utf8_lossy(data), "const-envoff-body")
        }
        _ => panic!("expected Data body"),
    }

    unsafe { std::env::remove_var("POTATO_CONST_SCAN") };
    handle.abort();
    Ok(())
}
