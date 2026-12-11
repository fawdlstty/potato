#![cfg(all(feature = "std", feature = "webdav"))]
//! WebDAV 客户端回归测试：potato 自带 WebDAV 服务端（memfs + fakels）
//! 对 DavClient 全方法族互通——OPTIONS 能力、MKCOL/PUT/GET、PROPFIND
//! （207 Multi-Status 解析：集合/文件 href + 属性）、COPY/MOVE/DELETE、
//! LOCK/UNLOCK（locktoken 提取 + 重锁）。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::client::dav::{DavClient, DavDepth};
use potato::HttpServer;
use tokio::net::TcpStream;
use tokio::time::{sleep, Duration as TokioDuration};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31700);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 启动挂载 memfs WebDAV 的服务（挂载点 /dav）
async fn start_dav_server() -> anyhow::Result<String> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let mut srv = HttpServer::new(addr.clone());
    srv.configure(|ctx| {
        ctx.use_webdav_memfs("/dav");
    })?;
    let shutdown_tx = srv.shutdown_signal()?;
    let addr_for_log = addr.clone();
    tokio::spawn(async move {
        if let Err(e) = srv.serve_http().await {
            eprintln!("[{addr_for_log}] serve_http error: {e}");
        }
    });
    wait_server_ready(&addr).await?;
    // shutdown_tx 必须保活到测试结束（drop 即触发服务关闭）
    std::mem::forget(shutdown_tx);
    Ok(addr)
}

async fn wait_server_ready(addr: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("server not ready within 5s: {addr}");
        }
        // 单次探测套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
        // SYN 会被静默丢弃直到 OS 级超时，不设上限会把探测拖到 ~130s
        let attempt = TcpStream::connect(addr);
        if tokio::time::timeout(TokioDuration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(());
        }
        sleep(TokioDuration::from_millis(50)).await;
    }
}

/// 主链路：OPTIONS → MKCOL → PUT/GET → PROPFIND(207) → COPY → MOVE →
/// DELETE（每步状态码与内容断言）
#[tokio::test]
async fn dav_client_basic_roundtrip() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let base = format!("http://{addr}/dav/");
    let mut dav = DavClient::new(&base)?;

    // OPTIONS：DAV 能力头（memfs + fakels = class 1, 2）
    let dav_header = dav.options().await?;
    assert!(
        dav_header.iter().any(|c| c == "1"),
        "DAV class 1 expected, got {dav_header:?}"
    );

    // MKCOL 集合
    assert_eq!(dav.mkcol("col1").await?, 201, "MKCOL must create collection");

    // PUT / GET 内容往返
    assert_eq!(dav.put("col1/hello.txt", b"hello dav").await?, 201);
    let (code, body) = dav.get("col1/hello.txt").await?;
    assert_eq!(code, 200);
    assert_eq!(body, b"hello dav".to_vec());

    // PROPFIND Depth 1：207 + 根集合与直接子级（dav-server 的 href 为去挂载
    // 前缀形态，带尾斜杠；Depth 1 只列直接子级，不含 col1 内部文件）。
    // caldav/carddav feature 下 memfs 启动自动建 /calendars 与 /addressbooks
    // 两个集合根，条目数随之 +2
    let ms = dav.propfind("", DavDepth::One, None).await?;
    assert!(
        ms.items
            .iter()
            .any(|i| i.href.trim_end_matches('/').ends_with("/col1") && i.is_collection),
        "collection entry expected in {:?}",
        ms.items.iter().map(|i| &i.href).collect::<Vec<_>>()
    );
    let extra_roots = usize::from(cfg!(feature = "caldav")) + usize::from(cfg!(feature = "carddav"));
    assert_eq!(
        ms.items.len(),
        2 + extra_roots,
        "depth 1 root must list root + col1 (+ caldav/carddav roots): {:?}",
        ms.items.iter().map(|i| &i.href).collect::<Vec<_>>()
    );

    // 集合内 Depth 1：文件条目 + 至少一条 live 属性
    let ms_col = dav.propfind("col1", DavDepth::One, None).await?;
    let file_entry = ms_col
        .items
        .iter()
        .find(|i| i.href.trim_end_matches('/').ends_with("/col1/hello.txt"))
        .unwrap_or_else(|| {
            panic!(
                "file entry expected, items: {:?}",
                ms_col
                    .items
                    .iter()
                    .map(|i| (&i.href, i.is_collection))
                    .collect::<Vec<_>>()
            )
        });
    assert!(!file_entry.is_collection);
    assert!(
        file_entry.prop("getcontentlength").is_some()
            || file_entry.prop("getlastmodified").is_some()
            || file_entry.prop("getetag").is_some(),
        "file entry must carry at least one live prop: {file_entry:?}"
    );

    // Depth 0：仅集合本体
    let ms0 = dav.propfind("col1", DavDepth::Zero, None).await?;
    assert_eq!(ms0.items.len(), 1, "depth 0 must return the resource itself");

    // COPY → 副本内容一致
    assert_eq!(dav.copy("col1/hello.txt", "col1/copy.txt", true).await?, 201);
    let (code, body) = dav.get("col1/copy.txt").await?;
    assert_eq!(code, 200);
    assert_eq!(body, b"hello dav".to_vec());

    // MOVE（非覆盖目标已存在 = F → 412）
    assert_eq!(
        dav.move_resource("col1/hello.txt", "col1/copy.txt", false).await?,
        412,
        "MOVE with Overwrite:F onto existing target must be 412"
    );
    // MOVE 到新目标 → 201，原资源消失
    assert_eq!(
        dav.move_resource("col1/copy.txt", "col1/moved.txt", true).await?,
        201
    );
    assert_eq!(dav.get("col1/copy.txt").await?.0, 404);
    assert_eq!(dav.get("col1/moved.txt").await?.1, b"hello dav".to_vec());

    // DELETE → 204 → 404
    assert_eq!(dav.delete("col1/moved.txt").await?, 204);
    assert_eq!(dav.get("col1/moved.txt").await?.0, 404);

    Ok(())
}

/// LOCK/UNLOCK 全周期（token 提取 → 独立锁发放 → 解锁 204 → 解锁后重新
/// 加锁）。注：potato 服务端挂载的锁系统为 dav-server fakels——恒发放锁、
/// 不做互斥判定（无 423 路径），互斥断言需真锁系统（memls），此处按
/// fakels 语义校验客户端 LOCK/UNLOCK 往返。
#[tokio::test]
async fn dav_client_lock_unlock_cycle() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let mut dav = DavClient::new(format!("http://{addr}/dav/"))?;
    assert_eq!(dav.put("lock.txt", b"locked-body").await?, 201);

    // 加独占写锁（dav-server fakels 的 token 形态为 opaquetoken:uuid/0/E）
    let lock = dav
        .lock("lock.txt", DavDepth::Zero, 60, "potato-dav-test")
        .await?;
    assert!(
        lock.token.starts_with("opaquetoken:") || lock.token.starts_with("opaquelocktoken:"),
        "lock token expected, got {}",
        lock.token
    );

    // fakels 不互斥：第二把锁也发放（token 独立）
    let second = dav
        .lock("lock.txt", DavDepth::Zero, 60, "second-owner")
        .await?;
    assert_ne!(second.token, lock.token, "each lock must mint a fresh token");

    // 解锁 → 204；解锁后重新加锁成功
    assert_eq!(dav.unlock("lock.txt", &lock.token).await?, 204);
    let relock = dav
        .lock("lock.txt", DavDepth::Zero, 30, "potato-dav-test")
        .await?;
    assert!(
        relock.token.starts_with("opaquetoken:") || relock.token.starts_with("opaquelocktoken:")
    );
    assert_eq!(dav.unlock("lock.txt", &relock.token).await?, 204);

    Ok(())
}

/// PROPPATCH 属性写入（207 应答解析）
#[tokio::test]
async fn dav_client_proppatch_roundtrip() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let mut dav = DavClient::new(format!("http://{addr}/dav/"))?;
    assert_eq!(dav.put("props.txt", b"x").await?, 201);

    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="http://example.com/ns">
  <D:set>
    <D:prop>
      <Z:author>potato</Z:author>
    </D:prop>
  </D:set>
</D:propertyupdate>"#;
    let ms = dav.proppatch("props.txt", body).await?;
    assert_eq!(ms.items.len(), 1, "PROPPATCH 207 must carry one response");
    // dav-server 对 set 属性回 propstat 200（href 形态含挂载前缀）
    assert!(
        ms.items[0].href.ends_with("/props.txt"),
        "unexpected href: {}",
        ms.items[0].href
    );

    // 写入的属性经 PROPFIND 可见（局部名 author）
    let ms2 = dav.propfind("props.txt", DavDepth::Zero, None).await?;
    assert_eq!(
        ms2.items[0].prop("author"),
        Some("potato"),
        "custom prop must round-trip: {:?}",
        ms2.items[0].props
    );
    Ok(())
}
