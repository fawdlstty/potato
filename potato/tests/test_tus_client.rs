#![cfg(all(feature = "std", feature = "tus"))]
//! tus 客户端端到端测试：起本地 potato TusServer（LocalFsStorage），经
//! TusClient 走全流程。覆盖：OPTIONS 能力发现、创建（含 Upload-Metadata
//! base64 与 defer-length）、单块追加（错误 offset 409 报错）、分块断点
//! 续传（跨客户端以服务器 offset 恢复）、HEAD 进度查询、DELETE 后 404。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::client::tus::{TusClient, TusMetadata};
use potato::tus::{LocalFsStorage, TusServer, TusStorage};
use potato::HttpServer;
use tokio::time::sleep;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31600);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 每测试独立临时目录，末尾自行清理。
fn make_storage_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "potato-tus-client-{}-{}-{}",
        std::process::id(),
        tag,
        get_test_port()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 启动挂载 tus 服务的测试服务器，返回 (基地址, 服务句柄, 存储目录)。
async fn start_tus_server(
    tag: &str,
    max_size: Option<u64>,
) -> anyhow::Result<(String, Arc<TusServer<LocalFsStorage>>, PathBuf)> {
    let dir = make_storage_dir(tag);
    let mut tus = TusServer::new("/files", LocalFsStorage::new(dir.clone()));
    if let Some(max) = max_size {
        tus.with_max_size(max);
    }
    let tus = Arc::new(tus);
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = HttpServer::new(&addr);
    let _ = server.configure({
        let tus = tus.clone();
        move |ctx| {
            let tus = tus.clone();
            ctx.use_custom_async(move |req| {
                let tus = tus.clone();
                Box::pin(async move { tus.handle_request(req).await })
            });
        }
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((addr, tus, dir))
}

/// OPTIONS 发现 + 创建（metadata base64 / defer-length）+ 单块追加 +
/// 错误 offset 报错 + HEAD 进度 + upload 续传补完 + DELETE。
#[tokio::test]
async fn capabilities_create_and_chunked_upload_flow() -> anyhow::Result<()> {
    let (addr, tus, dir) = start_tus_server("flow", Some(4096)).await?;
    let mut client = TusClient::new(format!("http://{addr}/files")).with_request_timeout(
        Duration::from_secs(10),
    );

    // OPTIONS 能力发现
    let caps = client.capabilities().await?;
    assert_eq!(caps.version, "1.0.0");
    assert!(caps.extensions.iter().any(|e| e == "termination"));
    assert_eq!(caps.max_size, Some(4096));

    // 创建（metadata：带值 base64 + 无值两形态）
    let payload: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
    let location = client
        .create(
            payload.len() as u64,
            &[
                TusMetadata::with_value("filename", "report.bin"),
                TusMetadata::new("is-confidential"),
            ],
        )
        .await?;
    assert!(location.contains("/files/"), "unexpected location: {location}");
    let id = location.rsplit('/').next().unwrap_or_default().to_string();
    assert!(!id.is_empty());

    // defer-length 创建冒烟
    let def_location = client.create_deferred(&[]).await?;
    assert!(def_location.contains("/files/"));

    // HEAD 初始进度
    let (offset, length) = client.offset(&location).await?;
    assert_eq!((offset, length), (0, Some(payload.len() as u64)));

    // 两块手动追加
    let n1 = client.upload_chunk(&location, 0, &payload[..100]).await?;
    assert_eq!(n1, 100);
    let n2 = client
        .upload_chunk(&location, 100, &payload[100..250])
        .await?;
    assert_eq!(n2, 250);
    let (offset, _) = client.offset(&location).await?;
    assert_eq!(offset, 250);

    // 错误 offset → 服务端 409 → 客户端报错
    let err = client
        .upload_chunk(&location, 999, b"xx")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("409"), "unexpected error: {err}");

    // upload 断点续传补完（从服务器权威 offset 250 继续，64B 分块）
    let final_offset = client.upload(&location, &payload, 64).await?;
    assert_eq!(final_offset, payload.len() as u64);
    let stored = tus.storage().read_all(&id).await?.expect("uploaded data");
    assert_eq!(stored, payload);

    // DELETE → 204；后续查询报 404 错误
    client.delete(&location).await?;
    assert!(client.offset(&location).await.is_err());
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// 断点续传：先经另一客户端（独立连接）传前缀，再以全新 TusClient upload
/// —— 以 HEAD 查得的服务器 offset 为恢复点补完；空 payload 上传直接完成。
#[tokio::test]
async fn resumable_upload_recovers_from_server_offset() -> anyhow::Result<()> {
    let (addr, tus, dir) = start_tus_server("resume", None).await?;
    let base = format!("http://{addr}/files");

    let payload: Vec<u8> = (0..1000u32).map(|i| ((i * 7) % 256) as u8).collect();
    let mut first = TusClient::new(&base);
    let location = first.create(payload.len() as u64, &[]).await?;
    let id = location.rsplit('/').next().unwrap_or_default().to_string();

    // 模拟先前的部分上传（独立客户端/连接）
    first.upload_chunk(&location, 0, &payload[..300]).await?;

    // 全新客户端 upload：HEAD 查得 offset 300 后续传补完
    let mut second = TusClient::new(&base);
    let done = second.upload(&location, &payload, 128).await?;
    assert_eq!(done, payload.len() as u64);
    let stored = tus.storage().read_all(&id).await?.expect("uploaded data");
    assert_eq!(stored, payload);

    // 空 payload：HEAD offset 0 == 数据长度 0，直接完成
    let empty_location = second.create(0, &[]).await?;
    let empty_id = empty_location
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let done = second.upload(&empty_location, &[], 64).await?;
    assert_eq!(done, 0);
    let stored = tus.storage().read_all(&empty_id).await?.expect("empty upload");
    assert!(stored.is_empty());
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
