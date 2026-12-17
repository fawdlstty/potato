#![cfg(feature = "std")]
//! 虚拟主机路由（#18 Host 分流）与静态 103 Early Hints（#16）回归：
//! 精确/单层通配 vhost 命中与回落、Host 大小写不敏感、103 中间响应
//! 注入形态与 1.0 请求豁免。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use potato::{HttpResponse, HttpServer, PipeContext};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(22100);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[potato::http_get("/vhost-who")]
async fn vhost_who() -> HttpResponse {
    HttpResponse::text("default-route")
}

// 静态模板边界样本：零参同步 -> &'static str 字面量 GET handler，路由宏
// 自动登记 StaticTemplateFlag（本测试二进制内触发模板快路径装配）
#[potato::http_get("/tpl-vhost")]
fn tpl_vhost_route() -> &'static str {
    "tpl-template-body"
}

async fn start_server(configure: impl Fn(&mut PipeContext)) -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(configure)?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(port)
}

/// 裸 socket 发请求并读到「两个完整响应」（103 + 最终响应场景）。
async fn raw_request_two_responses(
    port: u16,
    host: &str,
    request_line: &str,
) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let req = format!(
        "{request_line}\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    // Connection: close：读到关连接即拿全两个响应
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 裸 socket 单请求读单个响应（读到空即为关连接结束）。
async fn raw_request_one_response(port: u16, host: &str, path: &str) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[tokio::test]
async fn early_hints_103_injected_for_http11_get() -> anyhow::Result<()> {
    let port = start_server(|ctx| {
        ctx.use_early_hints(&["</style.css>; rel=preload"]);
        ctx.use_handlers();
    })
    .await?;
    let raw = raw_request_two_responses(port, "localhost", "GET /vhost-who HTTP/1.1").await?;
    assert!(
        raw.starts_with("HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n"),
        "103 block malformed: {raw:.120}"
    );
    assert!(raw.contains("HTTP/1.1 200"), "final response missing: {raw}");
    assert!(raw.contains("default-route"), "body missing: {raw}");
    Ok(())
}

#[tokio::test]
async fn early_hints_skipped_for_http10() -> anyhow::Result<()> {
    let port = start_server(|ctx| {
        ctx.use_early_hints(&["</style.css>; rel=preload"]);
        ctx.use_handlers();
    })
    .await?;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    stream
        .write_all(b"GET /vhost-who HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let raw = String::from_utf8_lossy(&buf);
    assert!(
        !raw.contains("103 Early Hints"),
        "1.0 request must not receive early hints: {raw}"
    );
    assert!(raw.contains("default-route"));
    Ok(())
}

#[tokio::test]
async fn vhost_exact_wildcard_and_fallback() -> anyhow::Result<()> {
    let port = start_server(|ctx| {
        ctx.use_handlers();
        ctx.use_vhost("special.example.com", |inner| {
            inner.use_custom_sync(|_req| Some(HttpResponse::text("vhost-special")));
        });
        ctx.use_vhost("*.wild.test", |inner| {
            inner.use_custom_sync(|_req| Some(HttpResponse::text("vhost-wild")));
        });
    })
    .await?;

    // 精确命中
    let raw = raw_request_one_response(port, "special.example.com", "/vhost-who").await?;
    assert!(raw.contains("vhost-special"), "exact vhost miss: {raw}");
    // Host 大小写不敏感
    let raw = raw_request_one_response(port, "SPECIAL.EXAMPLE.COM", "/vhost-who").await?;
    assert!(raw.contains("vhost-special"), "case-insensitive miss: {raw}");
    // 单层通配命中
    let raw = raw_request_one_response(port, "a.wild.test", "/vhost-who").await?;
    assert!(raw.contains("vhost-wild"), "wildcard miss: {raw}");
    // 两层标签不命中单层通配 → 回落默认路由
    let raw = raw_request_one_response(port, "a.b.wild.test", "/vhost-who").await?;
    assert!(raw.contains("default-route"), "deep label should fall back: {raw}");
    // 未注册 host → 回落默认路由
    let raw = raw_request_one_response(port, "other.example.com", "/vhost-who").await?;
    assert!(raw.contains("default-route"), "unregistered host should fall back: {raw}");
    // Host 带端口仍匹配（剥端口）
    let raw = raw_request_one_response(port, "special.example.com:8443", "/vhost-who").await?;
    assert!(raw.contains("vhost-special"), "host with port miss: {raw}");
    Ok(())
}

#[tokio::test]
async fn vhost_instance_not_bypassed_by_template_fast_path() -> anyhow::Result<()> {
    // 模板边界回归：挂载 vhost 的实例 tpl_allowed = false（
    // allows_static_templates 带 vhosts 判定），GET 请求不得被模板快路径
    // 按 url_path 全局命中绕过 vhost 分流直接应答
    let port = start_server(|ctx| {
        ctx.use_handlers();
        ctx.use_vhost("tpl.example.com", |inner| {
            inner.use_custom_sync(|req| {
                if req.url_path.as_str() == "/tpl-vhost" {
                    Some(HttpResponse::text("vhost-inner-answer"))
                } else {
                    None
                }
            });
        });
    })
    .await?;

    // vhost 命中的 GET 必须由内层处理器应答，而非模板体
    let raw = raw_request_one_response(port, "tpl.example.com", "/tpl-vhost").await?;
    assert!(
        raw.contains("vhost-inner-answer"),
        "vhost inner handler miss: {raw:.200}"
    );
    assert!(
        !raw.contains("tpl-template-body"),
        "template fast path bypassed vhost: {raw:.200}"
    );

    // 非 vhost 主机同路径走普通路由，语义一致
    let raw = raw_request_one_response(port, "other.example.com", "/tpl-vhost").await?;
    assert!(
        raw.contains("tpl-template-body"),
        "plain host route miss: {raw:.200}"
    );
    Ok(())
}
