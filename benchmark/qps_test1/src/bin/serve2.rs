//! serve2 <potato|raw> <port>
//!
//! potato 变体：potato 框架 hello world（12 线程 tokio 服务端）。
//! raw 变体：同款 tokio 多线程 runtime 手写极简 HTTP——读请求到 \r\n\r\n
//! 丢弃（支持一条连接内流水线多请求），写固定 hello 响应（含静态 Date 头）。
//! 两个变体均 HTTP/1.1 keep-alive。
//!
//! 设 POTATO_ALLOC_LOG=1 时每 2s 向 stderr 打印累计 allocs/deallocs/bytes
//! 及相对上次的 delta（自定义 GlobalAlloc 计数）。
//! potato 变体固定开启 ultraspeed 极简头模式（直接调用，不走环境变量）：
//! 响应仅 Connection + Content-Length，无 Date/Server/Content-Type/
//! Pragma/Cache-Control（bench 对齐极简基准字节形态用）。

use std::sync::Arc;

// 项11 分配器 ABBA：默认 System 外包原子计数（POTATO_ALLOC_LOG=1 打印）；
// --features jemalloc 时切 tikv-jemallocator（不加计数层，直接全局替换）
#[cfg(not(feature = "jemalloc"))]
#[global_allocator]
static GLOBAL_ALLOC: worker::CountingAlloc = worker::CountingAlloc;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL_ALLOC: potato::JemallocAllocator = potato::JemallocAllocator;

const BODY: &str = "Hello, World!";

// 零参同步 &'static str const 别名体：路由宏自动登记静态模板（方案C 自动化
// 加宽后 bare path 别名同样命中，默认管线形态实例零配置走快路径）；
// POTATO_TEMPLATE=1 时另有显式登记（幂等）
#[potato::http_get("/hello")]
fn hello() -> &'static str {
    BODY
}

// 普通管线通道：返回 String（非 &'static str，不命中静态模板），供
// bench2 第 5 参 /pipe 测量真实 handler 形态（模板快路径之外）的热路径
#[potato::http_get("/pipe")]
fn pipe() -> String {
    BODY.to_owned()
}

fn serve_threads() -> usize {
    std::env::var("SERVE_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(12)
}

fn raw_response_bytes() -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: keep-alive\r\nServer: serve2-raw\r\n\
         Date: {}\r\n\r\n{}",
        BODY.len(),
        worker::rfc1123_date_now(),
        BODY
    )
    .into_bytes()
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let variant = args
        .next()
        .unwrap_or_else(|| "potato".to_string())
        .to_ascii_lowercase();
    let port: u16 = args
        .next()
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(18080);

    worker::spawn_alloc_logger_if_enabled();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(serve_threads())
        .enable_all()
        .build()?;
    if variant.starts_with("potato") && std::env::var("POTATO_TEMPLATE").as_deref() == Ok("1") {
        potato::register_static_template("/hello", potato::HttpMethod::GET, BODY);
    }
    match variant.as_str() {
        "potato" => runtime.block_on(serve_potato(port)),
        // https 变体：self-signed 证书落在 /tmp/potato_tls_bench/，供
        // bench2（BENCH_TLS=1）加载为信任根
        "potato-tls" => runtime.block_on(serve_potato_tls(port)),
        "raw" => runtime.block_on(serve_raw(port)),
        other => {
            anyhow::bail!("unknown variant {other:?}, expected `potato`, `potato-tls` or `raw`");
        }
    }
}

async fn serve_potato(port: u16) -> anyhow::Result<()> {
    println!("serve2 potato listening on 0.0.0.0:{port} (GET /hello, ultraspeed)");
    let mut server = potato::HttpServer::new(format!("0.0.0.0:{port}"));
    // ultraspeed 极简头模式直接写死调用（不走环境变量）：响应仅 Connection +
    // Content-Length。须在服务开始前设置（模板字节按首次构建时刻形态固化）
    server.ultraspeed(true);
    server.serve_http().await
}

/// https 变体：rcgen 生成 self-signed 证书（SAN=localhost）落盘
/// /tmp/potato_tls_bench/（已存在则复用），bench2 以其为信任根。
async fn serve_potato_tls(port: u16) -> anyhow::Result<()> {
    let dir = std::path::Path::new("/tmp/potato_tls_bench");
    std::fs::create_dir_all(dir)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    if !cert_path.exists() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        std::fs::write(&cert_path, cert.cert.pem())?;
        std::fs::write(&key_path, cert.signing_key.serialize_pem())?;
    }
    let cert = cert_path.to_string_lossy().to_string();
    let key = key_path.to_string_lossy().to_string();
    println!("serve2 potato-tls listening on 0.0.0.0:{port} (GET /hello, https)");
    let mut server = potato::HttpServer::new(format!("0.0.0.0:{port}"));
    server.serve_https(&cert, &key).await
}

/// 从 buffer 里找下一个完整请求结尾（"\r\n\r\n"），返回绝对下标。
fn find_request_end(buf: &[u8], from: usize) -> Option<usize> {
    if buf.len() < 4 || from > buf.len() - 4 {
        return None;
    }
    (from..=buf.len() - 4).find(|&i| &buf[i..i + 4] == b"\r\n\r\n")
}

async fn serve_raw(port: u16) -> anyhow::Result<()> {
    let rsp = Arc::new(raw_response_bytes());
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    println!("serve2 raw listening on 0.0.0.0:{port} (GET /hello)");
    loop {
        let (stream, _) = listener.accept().await?;
        let rsp = rsp.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = stream;
            let mut chunk = [0u8; 16384];
            // 未凑齐完整请求的尾巴跨 read 保留，保证流水线下响应数与请求数严格一致
            let mut carry: Vec<u8> = Vec::with_capacity(16 * 1024);
            // 响应聚合缓冲跨 read 复用（clear+extend 零再分配），维持 raw 零分配参考口径
            let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
            loop {
                let n = match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                carry.extend_from_slice(&chunk[..n]);
                let mut scanned = 0usize;
                let mut count = 0usize;
                while let Some(pos) = find_request_end(&carry, scanned) {
                    count += 1;
                    scanned = pos + 4;
                }
                if count == 0 {
                    continue;
                }
                carry.drain(..scanned);
                out.clear();
                for _ in 0..count {
                    out.extend_from_slice(&rsp);
                }
                if stream.write_all(&out).await.is_err() {
                    break;
                }
            }
        });
    }
}
