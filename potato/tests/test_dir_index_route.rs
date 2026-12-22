#![cfg(feature = "std")]
/// 目录索引回退：存在 `/admin/index.html` 时访问 `/admin`（含 `/admin/`
/// 与子目录挂载形态）直接命中该文件；磁盘路由与内嵌路由（含 zstd）双侧覆盖
use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;
use std::time::UNIX_EPOCH;

use potato::server::PipeContext;
use potato::{HttpMethod, HttpRequest, HttpServer};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(27800);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn static_get_request(path: &str) -> HttpRequest {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = path.into();
    req
}

fn unique_temp_dir(tag: &str) -> anyhow::Result<std::path::PathBuf> {
    let unique = std::time::SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = env::temp_dir().join(format!("potato-dir-index-{tag}-{unique}"));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn make_admin_site(tag: &str) -> anyhow::Result<std::path::PathBuf> {
    let root = unique_temp_dir(tag)?;
    let admin_dir = root.join("admin");
    let sub_dir = admin_dir.join("sub");
    let empty_dir = root.join("empty");
    fs::create_dir_all(&sub_dir)?;
    fs::create_dir_all(&empty_dir)?;
    fs::write(root.join("index.html"), b"root index")?;
    fs::write(admin_dir.join("index.html"), b"admin index")?;
    fs::write(sub_dir.join("index.html"), b"sub index")?;
    Ok(root)
}

/// 磁盘路由：/admin、/admin/、多级子目录、根路径均命中 index.html，
/// 缺 index 的目录仍 404，查询串不影响命中。
#[tokio::test]
async fn test_location_route_serves_dir_index() -> anyhow::Result<()> {
    let root = make_admin_site("disk")?;
    let mut ctx = PipeContext::new();
    ctx.use_location_route("/", root.to_string_lossy().to_string(), false);

    for (desc, path, expect) in [
        ("GET /admin", "/admin", (200u16, "admin index".as_bytes())),
        ("GET /admin/", "/admin/", (200, b"admin index".as_slice())),
        ("GET /admin/sub", "/admin/sub", (200, b"sub index".as_slice())),
        ("GET /", "/", (200, b"root index".as_slice())),
        ("GET /noindex/", "/noindex/", (404, b"".as_slice())),
        ("GET /empty/", "/empty/", (404, b"".as_slice())),
    ] {
        let mut req = static_get_request(path);
        let res = PipeContext::handle_request(&ctx, &mut req, 0).await;
        assert_eq!(res.http_code, expect.0, "{desc} status");
        if expect.0 == 200 {
            let body = match res.body {
                potato::HttpResponseBody::Data(data) => data,
                potato::HttpResponseBody::Stream(_) => vec![],
                potato::HttpResponseBody::Static { data, .. } => data.to_vec(),
            };
            assert_eq!(body, expect.1.to_vec(), "{desc} body");
        }
    }

    // 查询串不影响目录索引命中
    let mut req = static_get_request("/admin");
    req.url_query_raw = Some("x=1".into());
    let res = PipeContext::handle_request(&ctx, &mut req, 0).await;
    assert_eq!(res.http_code, 200, "GET /admin?x=1");

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

/// 内嵌路由（根挂载）：资产表为 load_embed 口径（文件键 + index.html 父
/// 目录键），/admin 与 /admin/ 均命中，MIME 按回退键判为 text/html。
#[tokio::test]
async fn test_embedded_route_dir_index_root_mount() -> anyhow::Result<()> {
    let mut assets: HashMap<String, Cow<'static, [u8]>> = HashMap::new();
    assets.insert(
        "admin/index.html".to_string(),
        Cow::Borrowed(b"embed admin index" as &'static [u8]),
    );
    // load_embed 会为 index.html 额外挂父目录键
    assets.insert(
        "admin".to_string(),
        Cow::Borrowed(b"embed admin index" as &'static [u8]),
    );

    let mut ctx = PipeContext::new();
    ctx.use_embedded_route("/", assets);

    for path in ["/admin", "/admin/", "/admin/index.html"] {
        let mut req = static_get_request(path);
        let res = PipeContext::handle_request(&ctx, &mut req, 0).await;
        assert_eq!(res.http_code, 200, "GET {path}");
        assert_eq!(
            res.get_header("Content-Type"),
            Some("text/html"),
            "GET {path} content type"
        );
        let body = match res.body {
            potato::HttpResponseBody::Data(data) => data,
            potato::HttpResponseBody::Stream(_) => vec![],
            potato::HttpResponseBody::Static { data, .. } => data.to_vec(),
        };
        assert_eq!(body, b"embed admin index".to_vec(), "GET {path} body");
    }
    Ok(())
}

/// 内嵌路由（子目录挂载）：资产表键为 `index.html` + 父键 `""`（挂载后
/// 变 `/admin/index.html` 与 `/admin/`），访问 `/admin` 无尾斜杠也命中。
#[tokio::test]
async fn test_embedded_route_dir_index_subdir_mount() -> anyhow::Result<()> {
    let mut assets: HashMap<String, Cow<'static, [u8]>> = HashMap::new();
    assets.insert(
        "index.html".to_string(),
        Cow::Borrowed(b"mounted admin index" as &'static [u8]),
    );
    assets.insert(
        "".to_string(),
        Cow::Borrowed(b"mounted admin index" as &'static [u8]),
    );

    let mut ctx = PipeContext::new();
    ctx.use_embedded_route("/admin", assets);

    for path in ["/admin", "/admin/", "/admin/index.html"] {
        let mut req = static_get_request(path);
        let res = PipeContext::handle_request(&ctx, &mut req, 0).await;
        assert_eq!(res.http_code, 200, "GET {path}");
        let body = match res.body {
            potato::HttpResponseBody::Data(data) => data,
            potato::HttpResponseBody::Stream(_) => vec![],
            potato::HttpResponseBody::Static { data, .. } => data.to_vec(),
        };
        assert_eq!(body, b"mounted admin index".to_vec(), "GET {path} body");
    }
    Ok(())
}

/// 内嵌 zstd 路由：debug 直读装配（load_embed_zstd_fs）+ 挂载 `/`，
/// /admin 与 /admin/ 命中 admin/index.html。
#[cfg(feature = "embed-zstd")]
#[tokio::test]
async fn test_embedded_route_zstd_dir_index() -> anyhow::Result<()> {
    let root = make_admin_site("zstd")?;
    let assets = potato::load_embed_zstd_fs(root.to_string_lossy().as_ref());

    let mut ctx = PipeContext::new();
    ctx.use_embedded_route_zstd("/", assets);

    for path in ["/admin", "/admin/", "/admin/index.html"] {
        let mut req = static_get_request(path);
        let res = PipeContext::handle_request(&ctx, &mut req, 0).await;
        assert_eq!(res.http_code, 200, "GET {path}");
        let body = match res.body {
            potato::HttpResponseBody::Data(data) => data,
            potato::HttpResponseBody::Stream(_) => vec![],
            potato::HttpResponseBody::Static { data, .. } => data.to_vec(),
        };
        assert_eq!(body, b"admin index".to_vec(), "GET {path} body");
    }

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

/// 端到端：真实服务器 + 内嵌路由，GET /admin 直接返回 index 内容。
#[tokio::test]
async fn test_embedded_dir_index_end_to_end() -> anyhow::Result<()> {
    let port = get_test_port();
    let server_addr = format!("127.0.0.1:{port}");
    let mut server = HttpServer::new(&server_addr);
    let mut assets: HashMap<String, Cow<'static, [u8]>> = HashMap::new();
    assets.insert(
        "admin/index.html".to_string(),
        Cow::Borrowed(b"e2e admin index" as &'static [u8]),
    );
    assets.insert(
        "admin".to_string(),
        Cow::Borrowed(b"e2e admin index" as &'static [u8]),
    );
    let _ = server.configure(|ctx| {
        ctx.use_embedded_route("/", assets.clone());
    });

    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    for path in ["/admin", "/admin/"] {
        let url = format!("http://{server_addr}{path}");
        let res = potato::get(&url, vec![]).await?;
        assert_eq!(res.http_code, 200, "GET {path}");
        let body = match res.body {
            potato::HttpResponseBody::Data(data) => data,
            potato::HttpResponseBody::Stream(_) => vec![],
            potato::HttpResponseBody::Static { data, .. } => data.to_vec(),
        };
        assert_eq!(body, b"e2e admin index".to_vec(), "GET {path} body");
    }

    server_handle.abort();
    Ok(())
}

/// 端到端：真实服务器 + 磁盘路由，GET /admin（无尾斜杠）直接返回 index 内容。
#[tokio::test]
async fn test_location_dir_index_end_to_end() -> anyhow::Result<()> {
    let port = get_test_port();
    let server_addr = format!("127.0.0.1:{port}");
    let root = make_admin_site("e2e-disk")?;
    let mut server = HttpServer::new(&server_addr);
    let static_root = root.canonicalize()?.to_string_lossy().to_string();
    let _ = server.configure(|ctx| {
        ctx.use_location_route("/", static_root.clone(), false);
    });

    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let url = format!("http://{server_addr}/admin");
    let res = potato::get(&url, vec![]).await?;
    assert_eq!(res.http_code, 200);
    let body = match res.body {
        potato::HttpResponseBody::Data(data) => data,
        potato::HttpResponseBody::Stream(_) => vec![],
        potato::HttpResponseBody::Static { data, .. } => data.to_vec(),
    };
    assert_eq!(body, b"admin index".to_vec());

    server_handle.abort();
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
