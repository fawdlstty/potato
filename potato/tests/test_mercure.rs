#![cfg(all(feature = "std", feature = "mercure"))]
//! Mercure hub 端到端测试：HTTP 层手写请求断言（TcpStream 直连，参考
//! test_pipeline_flush 模式）。覆盖：无 topic 400、无/无效 JWT 401、
//! 发布→订阅收到事件、topic 过滤、private 过滤、Last-Event-ID 回放
//! （头 + 查询参数两形态）、POST 发布鉴权与分发（200/401/400）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use potato::mercure::MercureHub;
use potato::serde::Serialize;
use potato::HttpServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(21700);

const SECRET: &str = "mercure-test-secret";
const READ_TIMEOUT: Duration = Duration::from_secs(5);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// JWT 顶层 claim 形态：{"mercure": {"subscribe": [...], "publish": [...]}}
#[derive(Serialize)]
struct TokenClaims<'a> {
    mercure: MercurePayload<'a>,
    exp: usize,
}

#[derive(Serialize)]
struct MercurePayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    subscribe: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publish: Option<Vec<&'a str>>,
}

fn make_token(subscribe: Option<Vec<&str>>, publish: Option<Vec<&str>>) -> String {
    use potato::mercure::jsonwebtoken::{encode, EncodingKey, Header};
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_secs() as usize
        + 3600;
    let claims = TokenClaims {
        mercure: MercurePayload { subscribe, publish },
        exp,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .expect("encode jwt")
}

/// 启动挂载 hub 的测试服务器，返回 (地址, hub 共享句柄)。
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

/// 响应解析产物：状态行 + 小写头名 -> 值 + 原始字节。
struct RawResponse {
    status: String,
    headers: HashMap<String, String>,
    raw: Vec<u8>,
}

fn split_head(buf: &[u8]) -> Option<(String, HashMap<String, String>)> {
    let pos = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..pos]);
    let mut lines = head.lines();
    let status = lines.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((status, headers))
}

fn response_body(raw: &[u8]) -> String {
    match raw.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(pos) => String::from_utf8_lossy(&raw[pos + 4..]).to_string(),
        None => String::new(),
    }
}

/// 单发一收：写请求，读到 Content-Length 齐整或连接关闭为止。
async fn http_exchange(addr: &str, request: impl AsRef<[u8]>) -> anyhow::Result<RawResponse> {
    let request = request.as_ref();
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some((_, headers)) = split_head(&buf) {
            let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(0) + 4;
            let content_length = headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head_end + content_length {
                break;
            }
        }
    }
    let (status, headers) = split_head(&buf).ok_or_else(|| anyhow::anyhow!("no response head"))?;
    Ok(RawResponse {
        status,
        headers,
        raw: buf,
    })
}

/// 打开 SSE 订阅连接并读到响应头。订阅注册完成于响应头写出之前，
/// 头到达即可安全向 hub 推事件。
async fn open_sse(addr: &str, request: impl AsRef<[u8]>) -> anyhow::Result<(TcpStream, RawResponse)> {
    let request = request.as_ref();
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while split_head(&buf).is_none() {
        let n = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            anyhow::bail!("connection closed before sse response head");
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let (status, headers) = split_head(&buf).expect("head presence checked above");
    Ok((
        stream,
        RawResponse {
            status,
            headers,
            raw: buf,
        },
    ))
}

/// 持续读取直到缓冲中出现 needle。
async fn read_until(stream: &mut TcpStream, buf: &mut Vec<u8>, needle: &str) -> anyhow::Result<()> {
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(buf).contains(needle) {
        let n = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            anyhow::bail!("connection closed while waiting for {needle:?}");
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(())
}

fn authed_get(target: &str, token: &str) -> Vec<u8> {
    format!("GET {target} HTTP/1.1\r\nHost: mercure.test\r\nAuthorization: Bearer {token}\r\n\r\n")
        .into_bytes()
}

fn form_post(target: &str, body: &str, token: Option<&str>) -> Vec<u8> {
    let mut req = format!(
        "POST {target} HTTP/1.1\r\nHost: mercure.test\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    req.push_str("\r\n");
    let mut bytes = req.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

/// 无 topic 参数 → 400（先于鉴权检查）。
#[tokio::test]
async fn missing_topic_returns_400() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let res = http_exchange(&addr, b"GET /hub HTTP/1.1\r\nHost: mercure.test\r\n\r\n").await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);
    Ok(())
}

/// 未携带 JWT 且未开 anonymous → 401；携带无效 JWT 同样 401。
#[tokio::test]
async fn subscribe_without_jwt_returns_401() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let res = http_exchange(
        &addr,
        b"GET /hub?topic=/books/42 HTTP/1.1\r\nHost: mercure.test\r\n\r\n",
    )
    .await?;
    assert!(res.status.contains(" 401 "), "unexpected status: {}", res.status);

    let res = http_exchange(&addr, &authed_get("/hub?topic=/books/42", "not-a-jwt")).await?;
    assert!(res.status.contains(" 401 "), "unexpected status: {}", res.status);
    Ok(())
}

/// 发布 → 订阅者收到事件：SSE 响应头（200 / text/event-stream /
/// mercure-hub 发现 Link）+ 事件块含 id 与 data，subscriber_count 跟随。
#[tokio::test]
async fn publish_then_subscriber_receives() -> anyhow::Result<()> {
    let (addr, hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let token = make_token(Some(vec!["/books/*"]), None);
    let (mut stream, res) = open_sse(&addr, &authed_get("/hub?topic=/books/42", &token)).await?;
    assert!(res.status.contains(" 200 "), "unexpected status: {}", res.status);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("text/event-stream")
    );
    assert!(
        res.headers
            .get("link")
            .is_some_and(|v| v.contains("</hub>") && v.contains("rel=\"mercure-hub\"")),
        "missing hub discovery link: {:?}",
        res.headers.get("link")
    );
    assert_eq!(hub.subscriber_count(), 1, "subscriber should be registered");

    let id = hub.publish(&["/books/42"], "hello mercure");
    let mut buf = res.raw;
    read_until(&mut stream, &mut buf, "hello mercure").await?;
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains(&format!("id: {id}")), "event id missing in: {text}");
    assert!(text.contains("data: hello mercure"), "event data missing in: {text}");
    Ok(())
}

/// topic 过滤：选择器 /books/* 之外的事件（含尾段越界的 /books/42/reviews）
/// 静默不投递，用后续收到的标记事件证明连接活跃。
#[tokio::test]
async fn topic_filtering_silently_drops() -> anyhow::Result<()> {
    let (addr, hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let token = make_token(Some(vec!["/books/*"]), None);
    let (mut stream, res) = open_sse(&addr, &authed_get("/hub?topic=/books/42", &token)).await?;

    hub.publish(&["/news"], "never-see-news");
    hub.publish(&["/books/42/reviews"], "never-see-reviews");
    hub.publish(&["/books/42"], "marker-books");
    let mut buf = res.raw;
    read_until(&mut stream, &mut buf, "marker-books").await?;
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("data: marker-books"), "marker missing in: {text}");
    assert!(!text.contains("never-see-news"), "unauthorized topic leaked: {text}");
    assert!(!text.contains("never-see-reviews"), "deep topic leaked: {text}");
    Ok(())
}

/// private 过滤：持有效 JWT 的订阅者收到 private；anonymous 订阅者收不到
/// private 但能收到 public（以标记事件证明连接活跃）。
#[tokio::test]
async fn private_events_filtered() -> anyhow::Result<()> {
    // 持有效 JWT：private 可达
    let (addr, hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let token = make_token(Some(vec!["/books/*"]), None);
    let (mut stream, res) = open_sse(&addr, &authed_get("/hub?topic=/books/7", &token)).await?;
    hub.publish_private(&["/books/7"], "private-book");
    let mut buf = res.raw;
    read_until(&mut stream, &mut buf, "private-book").await?;
    assert!(String::from_utf8_lossy(&buf).contains("data: private-book"));

    // anonymous 订阅者：public 可达，private 不可达
    let mut anon = MercureHub::new("/hub", SECRET);
    anon.allow_anonymous(true, false);
    let (addr2, anon_hub) = start_server(anon).await?;
    let (mut stream2, res2) =
        open_sse(&addr2, b"GET /hub?topic=/news HTTP/1.1\r\nHost: mercure.test\r\n\r\n").await?;
    anon_hub.publish(&["/news"], "public-first");
    anon_hub.publish_private(&["/news"], "private-secret");
    anon_hub.publish(&["/news"], "public-marker");
    let mut buf2 = res2.raw;
    read_until(&mut stream2, &mut buf2, "public-marker").await?;
    let text2 = String::from_utf8_lossy(&buf2);
    assert!(text2.contains("data: public-first"), "public event missing in: {text2}");
    assert!(!text2.contains("private-secret"), "private leaked to anonymous: {text2}");
    Ok(())
}

/// Last-Event-ID 回放：头形态（头优先）与查询参数形态（缺失回落）。
#[tokio::test]
async fn last_event_id_replay() -> anyhow::Result<()> {
    let (addr, hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let token = make_token(Some(vec!["*"]), None);
    let id1 = hub.publish(&["/hist/a"], "hist-1");
    let id2 = hub.publish(&["/hist/a"], "hist-2");
    let _id3 = hub.publish(&["/hist/b"], "hist-3");
    let _id4 = hub.publish(&["/hist/a"], "hist-4");
    assert_ne!(id1, id2, "event ids must be unique");

    // 头形态：id1 之后回放 → hist-2、hist-4（hist-3 因 topic 不符被滤）
    let (mut stream, res) = open_sse(
        &addr,
        &format!(
            "GET /hub?topic=/hist/a HTTP/1.1\r\nHost: mercure.test\r\nAuthorization: Bearer {token}\r\nLast-Event-ID: {id1}\r\n\r\n"
        ),
    )
    .await?;
    let mut buf = res.raw;
    read_until(&mut stream, &mut buf, "hist-4").await?;
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("data: hist-2"), "replayed hist-2 missing in: {text}");
    assert!(text.contains("data: hist-4"), "replayed hist-4 missing in: {text}");
    assert!(!text.contains("hist-1"), "replay start id leaked in: {text}");
    assert!(!text.contains("hist-3"), "unsubscribed topic replayed in: {text}");
    drop(stream);

    // 查询参数形态：id2 之后回放 → 仅 hist-4
    let (mut stream2, res2) = open_sse(
        &addr,
        &authed_get(&format!("/hub?topic=/hist/a&Last-Event-ID={id2}"), &token),
    )
    .await?;
    let mut buf2 = res2.raw;
    read_until(&mut stream2, &mut buf2, "hist-4").await?;
    let text2 = String::from_utf8_lossy(&buf2);
    assert!(text2.contains("data: hist-4"), "query param replay missing in: {text2}");
    assert!(!text2.contains("hist-2"), "query param replay start leaked in: {text2}");
    Ok(())
}

/// POST 发布：claim 匹配 → 200 + 响应体为事件 id，订阅者收到；
/// 无 JWT → 401；缺 topic → 400。
#[tokio::test]
async fn post_publish_auth_and_delivery() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let sub_token = make_token(Some(vec!["/books/*"]), None);
    let (mut stream, sse_res) =
        open_sse(&addr, &authed_get("/hub?topic=/books/1", &sub_token)).await?;

    let pub_token = make_token(None, Some(vec!["/books/*"]));
    let post_body = "topic[]=/books/1&data=posted-hello";
    let post_res = http_exchange(&addr, &form_post("/hub", post_body, Some(&pub_token))).await?;
    assert!(post_res.status.contains(" 200 "), "unexpected status: {}", post_res.status);
    let event_id = response_body(&post_res.raw).trim().to_string();
    assert!(
        !event_id.is_empty() && event_id.chars().all(|c| c.is_ascii_digit()),
        "body should be event id: {event_id:?}"
    );

    // 订阅者收到事件且 id 与 POST 响应体一致
    let mut sub_buf = sse_res.raw;
    read_until(&mut stream, &mut sub_buf, "posted-hello").await?;
    let text = String::from_utf8_lossy(&sub_buf);
    assert!(text.contains(&format!("id: {event_id}")), "posted event id mismatch in: {text}");

    // 无 JWT → 401；缺 topic → 400
    let res = http_exchange(&addr, &form_post("/hub", post_body, None)).await?;
    assert!(res.status.contains(" 401 "), "unexpected status: {}", res.status);
    let res = http_exchange(&addr, &form_post("/hub", "data=no-topic", Some(&pub_token))).await?;
    assert!(res.status.contains(" 400 "), "unexpected status: {}", res.status);
    Ok(())
}

/// 未支持的挂载方法（PUT）→ 405。
#[tokio::test]
async fn unsupported_method_returns_405() -> anyhow::Result<()> {
    let (addr, _hub) = start_server(MercureHub::new("/hub", SECRET)).await?;
    let req = b"PUT /hub HTTP/1.1\r\nHost: mercure.test\r\nContent-Length: 0\r\n\r\n";
    let res = http_exchange(&addr, req).await?;
    assert!(res.status.contains(" 405 "), "unexpected status: {}", res.status);
    Ok(())
}
