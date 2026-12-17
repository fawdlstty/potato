#![cfg(feature = "std")]
//! 域名路由（宏路由域名化）集成回归：
//! - `#[potato::domain]` 域名站点采纳（tests/domains/ 集中形态，单文件与
//!   目录两形态、域内子文件零标注自动归属）
//! - 路由宏 `domain = "..."` 参数（同路径双域分流、`*.x` 单层通配、显式
//!   参数压模块归属）
//! - 域内可见「本域路由 + 共享路由」，其他域路由不可见；未命中 404
//! - Host 剥端口、大小写不敏感、无 Host 请求走共享兜底
//! - IP 站点（#[domain(ip)]）：任意合法 IP 字面量命中、IPv6 方括号归一、
//!   req.domain() 返回字面量、与域名站点并存互不干扰
//! - h2 `:authority` 同口径分流（h2c prior knowledge）
//! - vhost 组内与域表口径一致

mod domains;

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use potato::HttpResponse;

// 端口分段约定：仓库各测试文件占用独立段（见各 tests 文件 PORT_COUNTER
// 起始值），本文件取空闲段 22600
static PORT_COUNTER: AtomicU16 = AtomicU16::new(22600);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// ===== 路由宏 domain 参数形态（显式标注；同路径双域分流） =====

#[potato::http_get("/dual", domain = "www.example2.com")]
async fn dual_www() -> HttpResponse {
    HttpResponse::html("dual-www")
}

#[potato::http_get("/dual", domain = "api.example2.com")]
async fn dual_api() -> HttpResponse {
    HttpResponse::text("dual-api")
}

// 泛域名参数形态（*.x 单层通配照常工作）
#[potato::http_get("/tenant/{name}", domain = "*.tenant.example2.com")]
async fn tenant_param(name: String) -> String {
    format!("tenant-param: {name}")
}

// 共享路由（不声明 domain：全域兜底）
#[potato::http_get("/shared-health")]
async fn shared_health() -> HttpResponse {
    HttpResponse::text("shared-ok")
}

// h2 :authority 分流样本
#[cfg(feature = "http2")]
#[potato::http_get("/h2-who", domain = "h2a.example.com")]
async fn h2_who_a() -> HttpResponse {
    HttpResponse::text("h2-a")
}

#[cfg(feature = "http2")]
#[potato::http_get("/h2-who", domain = "h2b.example.com")]
async fn h2_who_b() -> HttpResponse {
    HttpResponse::text("h2-b")
}

#[cfg(feature = "http2")]
#[potato::http_get("/h2-shared")]
async fn h2_shared() -> HttpResponse {
    HttpResponse::text("h2-shared")
}

// controller 级 domain 参数样本（impl 块 controller：controller 级 domain
// 作用全部方法，方法级声明可覆盖）
#[potato::controller]
struct DomainCtrl {}

#[potato::controller("/ctrl", domain = "ctrl.example.com")]
impl DomainCtrl {
    // controller 级 domain 作用全部方法
    #[potato::http_get("/ping")]
    pub async fn ping() -> potato::HttpResponse {
        potato::HttpResponse::text("ctrl-ping")
    }

    // 方法级 domain 覆盖 controller 级
    #[potato::http_get("/other", domain = "other.example.com")]
    pub async fn other() -> potato::HttpResponse {
        potato::HttpResponse::text("ctrl-other")
    }
}

// ===== 测试脚手架 =====

/// 默认管线形态（PipeContext::new 自带 Handlers）起一个明文 h1 服务。
async fn start_default_server() -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(port)
}

async fn start_server(configure: impl Fn(&mut potato::PipeContext)) -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(configure)?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(port)
}

/// 裸 socket 单请求读单个响应（读到空即为关连接结束）。
async fn raw_request(port: u16, host: Option<&str>, request_line: &str) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let host_line = match host {
        Some(host) => format!("Host: {host}\r\n"),
        None => String::new(),
    };
    let req = format!("{request_line}\r\n{host_line}Connection: close\r\n\r\n");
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

async fn get(port: u16, host: &str, path: &str) -> anyhow::Result<String> {
    raw_request(port, Some(host), &format!("GET {path} HTTP/1.1")).await
}

// ===== 域名站点：精确命中 / 模块归属 / 剥端口 / 大小写 =====

#[tokio::test]
async fn exact_domain_hit_and_module_ownership_file_form() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // 精确域命中（单文件形态域内 mod.rs 级路由，零标注自动归属）
    let raw = get(port, "example1.com", "/").await?;
    assert!(raw.contains("site1-home"), "exact domain miss: {raw}");

    // 单文件形态子文件（example1_com/inner.rs）自动归属
    let raw = get(port, "example1.com", "/inner").await?;
    assert!(raw.contains("site1-inner"), "submodule ownership miss: {raw}");

    // req.domain() 访问器：返回去端口后的 Host 匹配键
    let raw = get(port, "example1.com", "/who").await?;
    assert!(raw.contains("example1.com"), "req.domain() miss: {raw}");

    // 带端口剥端口
    let raw = get(port, "example1.com:8043", "/who").await?;
    assert!(
        raw.contains("example1.com"),
        "port stripping miss: {raw}"
    );
    assert!(!raw.contains("8043"), "port leaked into req.domain(): {raw}");

    // 大小写不敏感
    let raw = get(port, "EXAMPLE1.COM", "/who").await?;
    assert!(
        raw.contains("EXAMPLE1.COM"),
        "case-insensitive match miss: {raw}"
    );
    Ok(())
}

#[tokio::test]
async fn module_ownership_dir_form_and_dynamic() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // 目录形态（api_example1_com/mod.rs）域内路由
    let raw = get(port, "api.example1.com", "/users").await?;
    assert!(raw.contains("users-list"), "dir-form ownership miss: {raw}");

    // 目录形态子文件动态路由（users_extra.rs /users/{id}）
    let raw = get(port, "api.example1.com", "/users/42").await?;
    assert!(raw.contains("user #42"), "dir-form dynamic miss: {raw}");

    // 域内可见本域路由 + 共享路由，其他域路由不可见
    let raw = get(port, "api.example1.com", "/inner").await?;
    assert!(raw.contains("404"), "other-domain route visible: {raw}");
    let raw = get(port, "api.example1.com", "/shared-health").await?;
    assert!(raw.contains("shared-ok"), "shared route not visible: {raw}");

    // 域未匹配路径 → 404（不落其他域）
    let raw = get(port, "example1.com", "/users").await?;
    assert!(raw.contains("404"), "cross-domain leak on exact site: {raw}");
    Ok(())
}

// ===== 路由宏 domain 参数：同路径双域分流 / 泛域名 / 冲突 =====

#[tokio::test]
async fn dual_domain_same_path_split() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    let raw = get(port, "www.example2.com", "/dual").await?;
    assert!(raw.contains("dual-www"), "www split miss: {raw}");
    let raw = get(port, "api.example2.com", "/dual").await?;
    assert!(raw.contains("dual-api"), "api split miss: {raw}");

    // 未声明 domain 的共享路由兜底：任意 host（含未注册域）可见
    let raw = get(port, "www.example2.com", "/shared-health").await?;
    assert!(raw.contains("shared-ok"), "shared fallback miss: {raw}");
    let raw = get(port, "unknown.example.org", "/dual").await?;
    assert!(
        raw.contains("404"),
        "domain routes leaked into shared fallback: {raw}"
    );
    Ok(())
}

#[tokio::test]
async fn wildcard_domain_single_label() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // 模块归属泛域名：单层标签命中
    let raw = get(port, "acme.tenant.example1.com", "/tenant-info").await?;
    assert!(
        raw.contains("tenant acme.tenant.example1.com"),
        "wildcard module-form miss: {raw}"
    );
    // 另一标签同表
    let raw = get(port, "beta.tenant.example1.com", "/tenant-info").await?;
    assert!(raw.contains("tenant beta."), "second wildcard label miss: {raw}");

    // 两层标签不命中单层通配（vhost_matches 同款语义）→ 落共享 → 404
    let raw = get(port, "a.b.tenant.example1.com", "/tenant-info").await?;
    assert!(raw.contains("404"), "deep label should not match: {raw}");

    // 裸 apex（无额外标签）不命中通配 → 404
    let raw = get(port, "tenant.example1.com", "/tenant-info").await?;
    assert!(raw.contains("404"), "apex should not match wildcard: {raw}");

    // 参数形态泛域名 + 动态路由
    let raw = get(port, "zoe.tenant.example2.com", "/tenant/zoe").await?;
    assert!(
        raw.contains("tenant-param: zoe"),
        "wildcard param-form miss: {raw}"
    );
    Ok(())
}

#[tokio::test]
async fn conflict_explicit_domain_wins_over_module() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // 显式 domain = "conflict.example1.com" 压过模块归属（example1.com）
    let raw = get(port, "conflict.example1.com", "/conflict").await?;
    assert!(raw.contains("explicit-wins"), "explicit domain miss: {raw}");

    // 模块归属域下该路由不可见（收集期 warn 以显式为准）
    let raw = get(port, "example1.com", "/conflict").await?;
    assert!(
        raw.contains("404"),
        "conflict route leaked into module domain: {raw}"
    );
    Ok(())
}

// ===== controller 级 domain 参数（作用全部方法 / 方法级覆盖） =====

#[tokio::test]
async fn controller_domain_param() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // controller 级 domain 作用全部方法
    let raw = get(port, "ctrl.example.com", "/ctrl/ping").await?;
    assert!(raw.contains("ctrl-ping"), "controller domain miss: {raw}");
    let raw = get(port, "other.example.com", "/ctrl/ping").await?;
    assert!(raw.contains("404"), "controller route leaked: {raw}");

    // 方法级 domain 覆盖 controller 级
    let raw = get(port, "other.example.com", "/ctrl/other").await?;
    assert!(raw.contains("ctrl-other"), "method-level override miss: {raw}");
    let raw = get(port, "ctrl.example.com", "/ctrl/other").await?;
    assert!(
        raw.contains("404"),
        "override leaked to controller domain: {raw}"
    );
    Ok(())
}

// ===== 共享兜底 / 未匹配 404 / 无 Host =====

#[tokio::test]
async fn shared_fallback_and_404() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // 域名未命中 = 共享路由照常应答
    let raw = get(port, "unregistered.example.net", "/shared-health").await?;
    assert!(raw.contains("shared-ok"), "unregistered host fallback: {raw}");

    // 域内未匹配路径（共享也无）→ 404
    let raw = get(port, "example1.com", "/nowhere").await?;
    assert!(raw.contains("404"), "unmatched path should 404: {raw}");

    // 无 Host 请求视为未命中：共享路由可见、域名路由不可见。
    // HTTP/1.1 缺 Host 在解析期即被拒（RFC 7230 §5.4，400 先于分发），
    // 无 Host 场景经 HTTP/1.0 请求覆盖
    let raw = raw_request(port, None, "GET /shared-health HTTP/1.0").await?;
    assert!(raw.contains("shared-ok"), "no-Host shared miss: {raw}");
    let raw = raw_request(port, None, "GET / HTTP/1.0").await?;
    assert!(raw.contains("404"), "no-Host must not hit domain routes: {raw}");
    Ok(())
}

// ===== 域内 HEAD 回退与 OPTIONS Allow =====

#[tokio::test]
async fn domain_head_fallback_and_options_allow() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // 域内 HEAD 回退（本域仅 GET /head-opts）
    let raw = raw_request(port, Some("example1.com"), "HEAD /head-opts HTTP/1.1").await?;
    assert!(
        raw.starts_with("HTTP/1.1 200"),
        "domain HEAD fallback miss: {raw:.200}"
    );

    // 域内 OPTIONS Allow 聚合（GET 自动补 HEAD）
    let raw = raw_request(port, Some("example1.com"), "OPTIONS /head-opts HTTP/1.1").await?;
    assert!(raw.contains("HTTP/1.1 200"), "OPTIONS miss: {raw:.200}");
    let allow = raw
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("allow:"))
        .unwrap_or("")
        .to_string();
    assert!(allow.contains("GET"), "Allow missing GET: {allow}");
    assert!(allow.contains("HEAD"), "Allow missing HEAD: {allow}");
    assert!(allow.contains("OPTIONS"), "Allow missing OPTIONS: {allow}");
    assert!(!allow.contains("POST"), "Allow unexpected POST: {allow}");

    // 域层对一无所知的路径不截 OPTIONS：落到共享表聚合（共享表有
    // GET /shared-health）→ Allow: OPTIONS,GET,HEAD
    let raw = raw_request(port, Some("example1.com"), "OPTIONS /shared-health HTTP/1.1").await?;
    let allow = raw
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("allow:"))
        .unwrap_or("")
        .to_string();
    assert!(
        allow.contains("GET") && allow.contains("OPTIONS"),
        "cross-layer OPTIONS Allow miss: {allow}"
    );
    Ok(())
}

// ===== vhost 组内可见性（与域表口径一致） =====

#[tokio::test]
async fn vhost_group_visibility() -> anyhow::Result<()> {
    let port = start_server(|ctx| {
        ctx.use_vhost("example1.com", |inner| {
            inner.use_custom_sync(|req| {
                if req.url_path.as_str() == "/vhost-only" {
                    Some(HttpResponse::text("vhost-inner"))
                } else {
                    None
                }
            });
            inner.use_handlers();
        });
    })
    .await?;

    // vhost 内层自定义处理器应答
    let raw = get(port, "example1.com", "/vhost-only").await?;
    assert!(raw.contains("vhost-inner"), "vhost custom miss: {raw}");

    // vhost 内层 Handlers 臂查同一套域表：域内路由可见
    let raw = get(port, "example1.com", "/").await?;
    assert!(raw.contains("site1-home"), "domain route in vhost miss: {raw}");

    // 共享路由可见
    let raw = get(port, "example1.com", "/shared-health").await?;
    assert!(raw.contains("shared-ok"), "shared route in vhost miss: {raw}");

    // 其他域路由不可见
    let raw = get(port, "example1.com", "/users").await?;
    assert!(raw.contains("404"), "other-domain route visible in vhost: {raw}");
    Ok(())
}

// ===== IP 站点（#[domain(ip)]） =====

#[tokio::test]
async fn ip_site_hit_port_strip_and_coexist() -> anyhow::Result<()> {
    let port = start_default_server().await?;

    // IP 精确命中（带端口剥端口；req.domain() 返回实际 IP 字面量）
    let raw = get(port, "127.0.0.1:9911", "/status").await?;
    assert!(
        raw.contains("intranet-ok 127.0.0.1"),
        "ip site miss (port strip): {raw}"
    );

    // 无端口的 IPv4 形态
    let raw = get(port, "10.1.2.3", "/status").await?;
    assert!(
        raw.contains("intranet-ok 10.1.2.3"),
        "ip site miss (plain ipv4): {raw}"
    );

    // IPv6 方括号口径：剥端口 + 剥方括号，req.domain() 返回 "::1"
    let raw = get(port, "[::1]:8080", "/status").await?;
    assert!(
        raw.contains("intranet-ok ::1"),
        "ipv6 bracket host miss: {raw}"
    );

    // IP 与域名声明并存互不干扰：域名路由对 IP 请求不可见
    let raw = get(port, "10.1.2.3", "/").await?;
    assert!(
        raw.contains("404"),
        "domain home leaked into ip site: {raw}"
    );

    // 未命中 ip 模块路由 = 共享路由兜底
    let raw = get(port, "10.1.2.3", "/shared-health").await?;
    assert!(raw.contains("shared-ok"), "ip shared fallback miss: {raw}");

    // 域名请求不受 ip 站点影响
    let raw = get(port, "example1.com", "/").await?;
    assert!(raw.contains("site1-home"), "domain hit after ip coexist: {raw}");
    Ok(())
}

// ===== h2 :authority 分流（h2c prior knowledge，同口径） =====

#[cfg(feature = "http2")]
async fn h2_get_with_authority(
    port: u16,
    authority: &str,
    path: &str,
) -> anyhow::Result<(u16, String)> {
    let tcp = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let (mut sender, connection) = h2::client::handshake(tcp).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = http::Request::builder()
        .method("GET")
        .uri(format!("http://{authority}{path}"))
        .body(())
        .map_err(|e| anyhow::anyhow!("request build error: {e}"))?;
    let (response_future, _) = sender.send_request(request, true)?;
    let response = timeout(Duration::from_secs(5), response_future).await??;
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut buf = Vec::new();
    loop {
        let chunk = match timeout(Duration::from_secs(5), body.data()).await? {
            Some(chunk) => chunk?,
            None => break,
        };
        let len = chunk.len();
        buf.extend_from_slice(&chunk);
        let _ = body.flow_control().release_capacity(len);
    }
    Ok((status, String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn h2_authority_domain_split() -> anyhow::Result<()> {
    let port = get_test_port();
    let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    sleep(Duration::from_millis(300)).await;

    // :authority 分流（服务端把 :authority 归一进 Host，剥端口同口径）
    let (status, body) = h2_get_with_authority(port, "h2a.example.com", "/h2-who").await?;
    assert_eq!(status, 200, "h2a status: {status}");
    assert!(body.contains("h2-a"), "h2a split miss: {body}");

    let (status, body) = h2_get_with_authority(port, "h2b.example.com", "/h2-who").await?;
    assert_eq!(status, 200, "h2b status: {status}");
    assert!(body.contains("h2-b"), "h2b split miss: {body}");

    // 未命中域 = 共享路由兜底
    let (status, body) = h2_get_with_authority(port, "other.example.com", "/h2-shared").await?;
    assert_eq!(status, 200, "h2 shared status: {status}");
    assert!(body.contains("h2-shared"), "h2 shared fallback miss: {body}");
    Ok(())
}
