#![cfg(all(feature = "std", feature = "tunnel"))]
//! 隧道（Responses over WebSocket 反向代理）端到端回归：hub+agent 全链路
//! GET/POST 透传（方法/路径/查询串/自定义头/body 原样保留）、1.5MB 大 body
//! 分帧完整性、未声明前缀不接管（404 回落）、agent 离线 502、token 错误
//! 不重试（serve_http 报错退出 + 外部 502）、`HttpServer::tunnel` 构造器
//! 地址校验（ws:// / wss:// 前缀）。参考 test_tus.rs 裸 TCP 断言模式。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use potato::HttpServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(25400);

const READ_TIMEOUT: Duration = Duration::from_secs(10);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 响应解析产物：状态行 + 小写头名 -> 值 + body 字节。
struct RawResponse {
    status: String,
    headers: std::collections::HashMap<String, String>,
    body: Vec<u8>,
}

/// 头表拆分：状态行 + 头（小写键），返回值含 head 结束偏移。
fn split_head(
    buf: &[u8],
) -> Option<(String, std::collections::HashMap<String, String>, usize)> {
    let pos = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..pos]);
    let mut lines = head.lines();
    let status = lines.next()?.to_string();
    let mut headers = std::collections::HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((status, headers, pos + 4))
}

/// 单发一收：写请求，按 Content-Length 收齐（无 CL 读到连接关闭）。
async fn exchange(addr: &str, request: impl AsRef<[u8]>) -> anyhow::Result<RawResponse> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request.as_ref()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some((_, headers, head_end)) = split_head(&buf) {
            if let Some(cl) = headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
            {
                if buf.len() >= head_end + cl {
                    break;
                }
            }
        }
    }
    let (status, headers, head_end) =
        split_head(&buf).ok_or_else(|| anyhow::anyhow!("no response head"))?;
    Ok(RawResponse {
        status,
        headers,
        body: buf[head_end..].to_vec(),
    })
}

/// 启动 hub（`use_tunnel("/ws", token→prefix)`），返回 hub 地址。
async fn start_hub(token: &str, prefix: &str) -> String {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = HttpServer::new(&addr);
    let (token, prefix) = (token.to_string(), prefix.to_string());
    let _ = server.configure(move |ctx| {
        // configure 回调是 Fn（可多次调用），route 借用副本拷出即可
        ctx.use_tunnel("/ws", |t| {
            t.route(token.as_str(), prefix.as_str());
        });
    });
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    addr
}

/// 启动 agent（`HttpServer::tunnel` 主动外连 hub）：回声处理器把路径/
/// 查询串/X-Probe 头/方法拼进 X-Echo-Path 响应头，body 原样回声，供透传
/// 断言。返回任务句柄（token 错误测试等待其报错退出）。
async fn start_agent(
    hub_addr: &str,
    token: &str,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let url = format!("ws://{hub_addr}/ws?token={token}");
    let mut server = HttpServer::tunnel(url);
    let _ = server.configure(|ctx| {
        ctx.use_custom_sync(|req| {
            let path = req.url_path.as_str().to_string();
            let query = req
                .url_query_raw
                .as_ref()
                .map(|q| q.as_str().to_string())
                .unwrap_or_default();
            let probe = req.get_header("X-Probe").unwrap_or("missing").to_string();
            let method = if matches!(req.method, potato::HttpMethod::GET) {
                "GET"
            } else {
                "OTHER"
            };
            let mut res = potato::HttpResponse::text(String::from_utf8_lossy(&req.body));
            res.add_header(
                "X-Echo-Path".into(),
                format!("{path}|{query}|{probe}|{method}").into(),
            );
            Some(res)
        });
    });
    tokio::spawn(async move { server.serve_http().await })
}

/// 轮询等隧道就绪（agent 连上 hub、声明前缀转发 200 为止），10s 超时。
async fn wait_tunnel_ready(hub_addr: &str, path: &str) -> anyhow::Result<()> {
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: hub.test\r\nX-Probe: ready\r\nConnection: close\r\n\r\n"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if Instant::now() > deadline {
            anyhow::bail!("tunnel not ready within 10s: {path}");
        }
        match exchange(hub_addr, req.as_bytes()).await {
            Ok(res) if res.status.contains(" 200 ") => return Ok(()),
            _ => sleep(Duration::from_millis(100)).await,
        }
    }
}

/// 端到端：GET/POST 经隧道全链路透传（方法/路径/查询串/自定义头/body）。
#[tokio::test]
async fn tunnel_e2e_get_post_transparency() {
    let token = "tok-e2e";
    let hub = start_hub(token, "/v1").await;
    let agent = start_agent(&hub, token).await;
    wait_tunnel_ready(&hub, "/v1/echo")
        .await
        .expect("agent online");

    // GET：路径/查询串/自定义头/方法透传
    let res = exchange(
        &hub,
        b"GET /v1/echo?a=1&b=two HTTP/1.1\r\nHost: hub.test\r\nX-Probe: p1\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 200 "), "status={}", res.status);
    let echo = res.headers.get("x-echo-path").cloned().unwrap_or_default();
    assert_eq!(echo, "/v1/echo|a=1&b=two|p1|GET", "echo={echo}");

    // POST：body 透传
    let res = exchange(
        &hub,
        b"POST /v1/echo HTTP/1.1\r\nHost: hub.test\r\nX-Probe: p2\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello-tunnel",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 200 "), "status={}", res.status);
    assert_eq!(res.body, b"hello-tunnel".to_vec());
    let echo = res.headers.get("x-echo-path").cloned().unwrap_or_default();
    assert_eq!(echo, "/v1/echo||p2|OTHER", "echo={echo}");
    agent.abort();
}

/// 未声明前缀不接管：管线继续（无其他挂载回落 404），/v11 边界不命中 /v1。
#[tokio::test]
async fn tunnel_undeclared_prefix_not_taken_over() {
    let token = "tok-prefix";
    let hub = start_hub(token, "/v1").await;
    let agent = start_agent(&hub, token).await;
    wait_tunnel_ready(&hub, "/v1/echo")
        .await
        .expect("agent online");

    // 声明前缀正常接管
    let res = exchange(
        &hub,
        b"GET /v1/echo HTTP/1.1\r\nHost: hub.test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 200 "), "status={}", res.status);
    // 未声明前缀不接管：回落管线 404
    let res = exchange(
        &hub,
        b"GET /other/path HTTP/1.1\r\nHost: hub.test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 404 "), "status={}", res.status);
    // /v11x 前缀边界不命中 /v1（按 / 分段匹配）
    let res = exchange(
        &hub,
        b"GET /v11x HTTP/1.1\r\nHost: hub.test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 404 "), "status={}", res.status);
    agent.abort();
}

/// agent 离线（从未连入）：声明前缀 502，body 注明 token 离线。
#[tokio::test]
async fn tunnel_agent_offline_returns_502() {
    let token = "tok-offline";
    let hub = start_hub(token, "/v1").await;
    sleep(Duration::from_millis(300)).await; // hub 起监听
    let res = exchange(
        &hub,
        b"GET /v1/x HTTP/1.1\r\nHost: hub.test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 502 "), "status={}", res.status);
    let text = String::from_utf8_lossy(&res.body).into_owned();
    assert!(
        text.contains("tunnel agent 'tok-offline' offline"),
        "body={text}"
    );
}

/// token 错误：hello 收 HelloErr → serve_http 报错退出（不重试），hub 侧
/// 从未上线 → 声明前缀 502。
#[tokio::test]
async fn tunnel_wrong_token_no_retry() {
    let hub = start_hub("tok-right", "/v1").await;
    let agent = start_agent(&hub, "tok-wrong").await;
    let result = timeout(Duration::from_secs(10), agent)
        .await
        .expect("agent task should end")
        .expect("join ok");
    let err = result.expect_err("serve_http must fail on auth error");
    assert!(
        err.to_string().contains("tunnel auth failed"),
        "err={err}"
    );
    let res = exchange(
        &hub,
        b"GET /v1/x HTTP/1.1\r\nHost: hub.test\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert!(res.status.contains(" 502 "), "status={}", res.status);
}

/// 构造器地址校验：非 ws:// / wss:// 地址启动期 panic（配置错误显式失败）。
#[test]
#[should_panic(expected = "tunnel address must start with ws:// or wss://")]
fn tunnel_constructor_rejects_http_addr() {
    let _ = HttpServer::tunnel("http://127.0.0.1:25480");
}

#[test]
#[should_panic(expected = "tunnel address must start with ws:// or wss://")]
fn tunnel_constructor_rejects_bare_host_addr() {
    let _ = HttpServer::tunnel("127.0.0.1:25481");
}

/// ws:// / wss:// 地址构造不 panic（仅构造，不 serve）。
#[test]
fn tunnel_constructor_accepts_ws_addrs() {
    let _ = HttpServer::tunnel("ws://127.0.0.1:25482/ws?token=t");
    let _ = HttpServer::tunnel("wss://cloud.example/ws?token=t&name=n1");
}

/// 大 body 完整性：1.5MB 模式化 body（超过 32KB 单帧上限，47 帧）经隧道
/// 分帧转发后原样回声，字节级比对无损。
#[tokio::test]
async fn tunnel_big_body_roundtrip_integrity() {
    let token = "tok-big";
    let hub = start_hub(token, "/v1").await;
    let agent = start_agent(&hub, token).await;
    wait_tunnel_ready(&hub, "/v1/echo")
        .await
        .expect("agent online");

    const TOTAL: usize = 1_500_000;
    let pattern = b"potato-tunnel-0123456789-";
    let mut body = Vec::with_capacity(TOTAL);
    while body.len() < TOTAL {
        let take = (TOTAL - body.len()).min(pattern.len());
        body.extend_from_slice(&pattern[..take]);
    }
    let head = format!(
        "POST /v1/echo HTTP/1.1\r\nHost: hub.test\r\nX-Probe: big\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut req = Vec::with_capacity(head.len() + body.len());
    req.extend_from_slice(head.as_bytes());
    req.extend_from_slice(&body);
    let res = exchange(&hub, req).await.unwrap();
    assert!(res.status.contains(" 200 "), "status={}", res.status);
    assert_eq!(res.body.len(), body.len(), "echo body length mismatch");
    assert_eq!(res.body, body, "echo body bytes mismatch");
    let echo = res.headers.get("x-echo-path").cloned().unwrap_or_default();
    assert_eq!(echo, "/v1/echo||big|OTHER", "echo={echo}");
    agent.abort();
}
