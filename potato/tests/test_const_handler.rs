//! `const fn` 路由快扫行为测试（const 关键字即常函数担保）：
//! 1. 标记路由的请求行快扫命中旁路解析/分发全链，响应字节与全量链逐字节
//!    一致（语义等价：同服务器内以危险头触发回落取全量链基准比对）；
//! 2. 任何可能改变响应/连接语义的请求形态（query、请求体、Expect、
//!    Connection: close、压缩协商、未登记路径）一律失配回落全量链；
//! 3. 流水线形态下逐请求快扫命中且响应按序完整。

use std::sync::atomic::{AtomicU16, Ordering};

use potato::HttpServer;

static PORT: AtomicU16 = AtomicU16::new(18710);

fn get_test_port() -> u16 {
    PORT.fetch_add(1, Ordering::Relaxed)
}

/// GET 常函数路由（唯一路径防与其他测试的路由/模板冲突）
#[potato::http_get("/__potato_const_pin__")]
const fn const_pin() -> potato::HttpResponse {
    potato::HttpResponse::const_text("const-pin-body")
}

/// POST 常函数路由（非 GET 方法同样登记快扫）
#[potato::http_post("/__potato_const_post__")]
const fn const_post_pin() -> potato::HttpResponse {
    potato::HttpResponse::const_text("const-post-body")
}

async fn spawn_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = HttpServer::new(&addr);
    let _ = server.configure(|ctx| ctx.use_handlers());
    tokio::spawn(async move { server.serve_http().await });
    // 就绪等待：服务端 bind 完成前 connect 会 refused，轮询直至可连
    let mut ready = false;
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(ready, "server should bind within 2s");
    Ok(addr)
}

/// 发送原始请求字节并按 Content-Length 读完整终态响应（1xx 中间响应
/// 不算终态，跳过后继续读；读到对端关闭兜底）
async fn raw_request(addr: &str, req: &[u8]) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    use tokio::io::AsyncWriteExt;
    stream.write_all(req).await?;
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        // 先按已收到的头判断是否读满终态响应，避免依赖连接关闭
        if final_response_complete(&buf) {
            break;
        }
        let n = tokio::time::timeout(std::time::Duration::from_secs(3), stream.read(&mut chunk)).await;
        match n {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(e)) => return Err(e.into()),
        }
    }
    Ok(buf)
}

fn find_head_end(buf: &[u8], from: usize) -> Option<usize> {
    if buf.len() < from + 4 {
        return None;
    }
    for i in from + 3..buf.len() {
        if buf[i] == b'\n' && buf[i - 1] == b'\r' && buf[i - 2] == b'\n' && buf[i - 3] == b'\r' {
            return Some(i + 1);
        }
    }
    None
}

/// 判断 buf 是否已含完整终态响应：状态行 1xx 的中间响应（如
/// 100-continue）无终态体，越过它继续判定下一个响应
fn final_response_complete(buf: &[u8]) -> bool {
    let mut pos = 0;
    loop {
        let Some(head_end) = find_head_end(buf, pos) else {
            return false;
        };
        let head = String::from_utf8_lossy(&buf[pos..head_end]);
        let interim = head.len() > 9 && head.starts_with("HTTP/1.") && head.as_bytes()[9] == b'1';
        let cl = head
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if !interim {
            return buf.len() >= head_end + cl;
        }
        pos = head_end;
    }
}

/// 响应字节归一（剥 Date/Server 行），用于扫描命中与回落的逐字节比对
fn normalized(resp: &[u8]) -> String {
    let text = String::from_utf8_lossy(resp);
    text.lines()
        .filter(|l| {
            let lower = l.to_ascii_lowercase();
            !lower.starts_with("date:") && !lower.starts_with("server:")
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[tokio::test]
async fn scan_hit_bytes_equal_full_chain() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    // 命中请求：与 bench 同形的精确请求行 + 最小合法头
    let hit = raw_request(
        &addr,
        b"GET /__potato_const_pin__ HTTP/1.1\r\nHost: test\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    assert!(hit.starts_with(b"HTTP/1.1 200 OK\r\n"), "hit should be 200");
    assert!(hit.windows(14).any(|w| w == b"const-pin-body"));
    // 回落基准：AE 未知编码（不恰为 identity）触发头巡视失配 → 全量链；
    // 未知编码使全量链压缩协商为 None，响应字节与命中路径严格可比
    let fallback = raw_request(
        &addr,
        b"GET /__potato_const_pin__ HTTP/1.1\r\nHost: test\r\nAccept-Encoding: x-noenc\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    assert!(
        fallback.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "fallback should be 200"
    );
    assert_eq!(
        normalized(&hit),
        normalized(&fallback),
        "scan-hit bytes must equal full-chain bytes (Date/Server stripped)"
    );
    Ok(())
}

#[tokio::test]
async fn post_const_route_scan_hit() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    let res = raw_request(
        &addr,
        b"POST /__potato_const_post__ HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    assert!(
        res.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "POST got: {}",
        String::from_utf8_lossy(&res)
    );
    assert!(res.windows(15).any(|w| w == b"const-post-body"));
    Ok(())
}

#[tokio::test]
async fn query_miss_falls_back_to_full_chain() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    // query 使请求行失配 → 回落；全量链按同语义 200
    let res = raw_request(
        &addr,
        b"GET /__potato_const_pin__?x=1 HTTP/1.1\r\nHost: test\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    assert!(res.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(res.windows(14).any(|w| w == b"const-pin-body"));
    Ok(())
}

#[tokio::test]
async fn unregistered_path_goes_full_chain_404() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    let res = raw_request(
        &addr,
        b"GET /__potato_const_nothing__ HTTP/1.1\r\nHost: test\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    assert!(
        res.starts_with(b"HTTP/1.1 404"),
        "unregistered path must fall through to the router (404)"
    );
    Ok(())
}

#[tokio::test]
async fn expect_header_falls_back_with_100_continue() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    // Expect 触发回落：全量链对有体请求插写 100-continue 后再 200——扫描
    // 命中路径不可能产出 100-continue，此形态本身即回落证明（CL:0 时
    // 全量链不插写 100-continue，故必须带体）
    let res = raw_request(
        &addr,
        b"POST /__potato_const_post__ HTTP/1.1\r\nHost: test\r\nExpect: 100-continue\r\nContent-Length: 5\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\nhello",
    )
    .await?;
    assert!(
        res.windows(12).any(|w| w == b"100 Continue"),
        "Expect request must fall through to the full chain (interim response)"
    );
    assert!(res.windows(15).any(|w| w == b"const-post-body"));
    Ok(())
}

#[tokio::test]
async fn body_request_falls_back_and_serves() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    // 有体请求（CL>0）必须回落全量链读体；零参 handler 不消费体仍 200
    let res = raw_request(
        &addr,
        b"POST /__potato_const_post__ HTTP/1.1\r\nHost: test\r\nContent-Length: 5\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\nhello",
    )
    .await?;
    assert!(res.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(res.windows(15).any(|w| w == b"const-post-body"));
    Ok(())
}

#[tokio::test]
async fn connection_close_falls_back_and_closes() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    let res = raw_request(
        &addr,
        b"GET /__potato_const_pin__ HTTP/1.1\r\nHost: test\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert!(res.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(res.windows(14).any(|w| w == b"const-pin-body"));
    assert!(
        res.to_ascii_lowercase().windows(17).any(|w| w == b"connection: close"),
        "close request must be answered by the full chain honoring close semantics"
    );
    Ok(())
}

#[tokio::test]
async fn compression_request_falls_back_without_ce() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    let res = raw_request(
        &addr,
        b"GET /__potato_const_pin__ HTTP/1.1\r\nHost: test\r\nAccept-Encoding: gzip\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    assert!(res.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(res.windows(14).any(|w| w == b"const-pin-body"));
    assert!(
        !res.to_ascii_lowercase().windows(16).any(|w| w == b"content-encoding"),
        "compression negotiation must fall back (no CE header on empty-compressible body)"
    );
    Ok(())
}

#[tokio::test]
async fn pipelined_scan_hits_answer_in_order() -> anyhow::Result<()> {
    let addr = spawn_server().await?;
    // 两请求一次写入（同一连接流水线）：逐请求快扫命中，响应按序完整
    let mut pipelined = Vec::new();
    for _ in 0..2 {
        pipelined.extend_from_slice(
            b"GET /__potato_const_pin__ HTTP/1.1\r\nHost: test\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n\r\n",
        );
    }
    let res = raw_request(&addr, &pipelined).await?;
    let hits = res.windows(12).filter(|w| w == b"HTTP/1.1 200").count();
    assert_eq!(hits, 2, "both pipelined scan-hit requests must be answered");
    assert_eq!(
        res.windows(14).filter(|w| w == b"const-pin-body").count(),
        2,
        "both responses must carry the constant body"
    );
    Ok(())
}
