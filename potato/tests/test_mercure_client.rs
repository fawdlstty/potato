#![cfg(all(feature = "std", feature = "mercure"))]
//! Mercure 客户端端到端测试：起本地 potato MercureHub，经
//! MercurePublisher / MercureSubscriber 走全流程。覆盖：发布返回 hub 分配
//! 事件 id（表单编码 + JWT 本地签发授权 + 错误密钥 401）、订阅实时收到
//! 发布事件（Bearer JWT、private/type/retry 字段）、Last-Event-ID 断点
//! 恢复回放（外部令牌形态）、无效令牌订阅报错。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::client::mercure::{MercureEvent, MercurePublisher, MercureSubscriber, MercureUpdate};
use potato::mercure::MercureHub;
use potato::serde::Serialize;
use potato::HttpServer;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31700);

const SECRET: &str = "mercure-client-test-secret";
const WAIT: Duration = Duration::from_secs(10);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 启动挂载 hub 的测试服务器，返回 (基地址, hub 共享句柄)。
async fn start_server(hub: MercureHub) -> anyhow::Result<(String, Arc<MercureHub>)> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let hub = Arc::new(hub);
    let mut server = HttpServer::new(&addr);
    let _ = server.configure({
        let hub = hub.clone();
        move |ctx| {
            let hub = hub.clone();
            ctx.use_custom_async(move |req| {
                let hub = hub.clone();
                Box::pin(async move { hub.handle_request(req).await })
            });
        }
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((addr, hub))
}

/// 订阅专用外部令牌（仅 subscribe claim，测外部令牌注入形态）
#[derive(Serialize)]
struct SubscribeClaims<'a> {
    mercure: SubscribePayload<'a>,
    exp: usize,
}

#[derive(Serialize)]
struct SubscribePayload<'a> {
    subscribe: Vec<&'a str>,
}

fn make_subscribe_token(selectors: &[&str]) -> String {
    use potato::mercure::jsonwebtoken::{encode, EncodingKey, Header};
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock before epoch")
        .as_secs() as usize
        + 3600;
    encode(
        &Header::default(),
        &SubscribeClaims {
            mercure: SubscribePayload {
                subscribe: selectors.to_vec(),
            },
            exp,
        },
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .expect("encode jwt")
}

/// 发布返回 hub 分配的事件 id（表单编码 + JWT 本地签发授权）；错误密钥
/// 发布报 401；同一 publisher 连续发布 id 单调不同。
#[tokio::test]
async fn publish_returns_server_assigned_event_id() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let hub_url = format!("http://{addr}/hub");
    let publisher = MercurePublisher::new(&hub_url).with_jwt(SECRET, &["/books/*"]);
    let id1 = publisher.publish("/books/1", "first update").await?;
    let id2 = publisher.publish("/books/1", "second update").await?;
    assert!(
        !id1.is_empty() && id1.chars().all(|c| c.is_ascii_digit()),
        "event id should be numeric: {id1:?}"
    );
    assert_ne!(id1, id2, "event ids must differ");

    // 错误密钥签发的 JWT → hub 401 → 客户端报错
    let bad = MercurePublisher::new(&hub_url).with_jwt("wrong-secret", &["/books/*"]);
    let err = bad.publish("/books/1", "x").await.unwrap_err();
    assert!(
        err.to_string().contains("401"),
        "unexpected error: {err}"
    );

    // 缺 topic 的更新客户端侧前置拦截
    let empty = MercurePublisher::new(&hub_url);
    assert!(empty.publish_with(MercureUpdate::default()).await.is_err());
    Ok(())
}

/// 订阅实时收到发布事件：Bearer JWT 授权建立 SSE，public 与 private
/// （含 type/retry 字段）两条更新依次送达，事件 id 与发布返回一致。
#[tokio::test]
async fn subscriber_receives_published_events() -> anyhow::Result<()> {
    let (addr, hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let hub_url = format!("http://{addr}/hub");
    let publisher = MercurePublisher::new(&hub_url)
        .with_jwt(SECRET, &["/chat/*"])
        .with_token_ttl(Duration::from_secs(60));

    let mut subscriber = MercureSubscriber::new(&hub_url, &["/chat/room-1"])
        .with_jwt(SECRET, &["/chat/*"])
        .with_retry_delay(Duration::from_millis(100))
        .with_max_retries(5);
    let handle = tokio::spawn(async move {
        let first = subscriber.next_event().await?;
        let second = subscriber.next_event().await?;
        let third = subscriber.next_event().await?;
        let last_id = subscriber.last_event_id().map(str::to_string);
        Ok::<(MercureEvent, MercureEvent, MercureEvent, Option<String>), anyhow::Error>((
            first,
            second,
            third,
            last_id,
        ))
    });
    // 等订阅注册完成（subscriber_count 变 1）
    let deadline = std::time::Instant::now() + WAIT;
    while hub.subscriber_count() == 0 && std::time::Instant::now() < deadline {
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hub.subscriber_count(), 1, "subscriber should be registered");

    let id1 = publisher.publish("/chat/room-1", "hello-room").await?;
    let id2 = publisher
        .publish_with(
            MercureUpdate::new(vec!["/chat/room-1".to_string()], "sealed-note").private(),
        )
        .await?;
    let id3 = publisher
        .publish_with(
            MercureUpdate::new(vec!["/chat/room-1".to_string()], "typed-note")
                .with_event_type("notification")
                .with_retry_ms(3000),
        )
        .await?;

    let (first, second, third, last_id) = timeout(WAIT, handle).await???;
    assert_eq!(first.data, "hello-room", "first event data mismatch");
    assert_eq!(first.id.as_deref(), Some(id1.as_str()), "first event id mismatch");
    assert_eq!(second.data, "sealed-note", "second event data mismatch");
    assert_eq!(second.id.as_deref(), Some(id2.as_str()), "second event id mismatch");
    assert_eq!(third.data, "typed-note", "third event data mismatch");
    assert_eq!(third.event_type.as_deref(), Some("notification"));
    assert_eq!(third.retry, Some(Duration::from_millis(3000)));
    assert_eq!(third.id.as_deref(), Some(id3.as_str()));
    assert_eq!(last_id.as_deref(), Some(id3.as_str()), "last_event_id tracking");
    Ok(())
}

/// Last-Event-ID 断点恢复：订阅方持应用侧持久化的旧事件 id 首连，服务端
/// 从该 id 之后回放（外部令牌注入形态）；后续事件按 topic 过滤。
#[tokio::test]
async fn last_event_id_resume_replays_history() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let hub_url = format!("http://{addr}/hub");
    let publisher = MercurePublisher::new(&hub_url).with_jwt(SECRET, &["/hist/*"]);
    let id1 = publisher.publish("/hist/a", "h1").await?;
    let id2 = publisher.publish("/hist/a", "h2").await?;
    let _id3 = publisher.publish("/hist/b", "h3").await?;
    let id4 = publisher.publish("/hist/a", "h4").await?;

    let token = make_subscribe_token(&["/hist/*"]);
    let mut subscriber = MercureSubscriber::new(&hub_url, &["/hist/a"])
        .with_token(token)
        .with_last_event_id(&id1)
        .with_retry_delay(Duration::from_millis(100))
        .with_max_retries(3);

    let e1 = timeout(WAIT, subscriber.next_event()).await??;
    assert_eq!((e1.id.as_deref(), e1.data.as_str()), (Some(id2.as_str()), "h2"));
    let e2 = timeout(WAIT, subscriber.next_event()).await??;
    assert_eq!((e2.id.as_deref(), e2.data.as_str()), (Some(id4.as_str()), "h4"));
    assert_eq!(subscriber.last_event_id(), Some(id4.as_str()));
    Ok(())
}

/// 无效令牌订阅 → hub 401 → next_event 报错（连接失败不上抛重连）。
#[tokio::test]
async fn subscribe_with_invalid_token_errors() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let hub_url = format!("http://{addr}/hub");
    let mut subscriber = MercureSubscriber::new(&hub_url, &["/x"])
        .with_token("garbage-token")
        .with_max_retries(1);
    let err = timeout(WAIT, subscriber.next_event())
        .await?
        .unwrap_err();
    assert!(
        err.to_string().contains("401") || err.to_string().contains("status"),
        "unexpected error: {err}"
    );
    Ok(())
}
