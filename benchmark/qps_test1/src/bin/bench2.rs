//! bench2 [port] [conns] [secs] [depth]
//!
//! 压测客户端：depth = 每连接流水线深度（一次 write 发 depth 个请求再读
//! depth 个响应；depth=1 即请求-响应严格串行）。BENCH_THREADS=8 个负载
//! 线程，连接均分到线程，每线程一个 current-thread tokio runtime。
//! 按 Content-Length 精确分帧校验响应（帧不完整/缺头即 panic），
//! 统计成功响应数算 QPS，结束时打印一行 `QPS <数值>`。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use tokio_rustls::TlsConnector;

// 请求模板已参数化（路径可变，见 main）：GET {path} HTTP/1.1 + Host + Connection

/// BENCH_TLS=1 时的连接流：明文 TCP 或 TLS（信任根取 serve2 potato-tls
/// 生成的 /tmp/potato_tls_bench/cert.pem，SNI=localhost）
enum BenchStream {
    Plain(tokio::net::TcpStream),
    Tls(tokio_rustls::client::TlsStream<tokio::net::TcpStream>),
}

impl tokio::io::AsyncRead for BenchStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            BenchStream::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            BenchStream::Tls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for BenchStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            BenchStream::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            BenchStream::Tls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            BenchStream::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            BenchStream::Tls(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            BenchStream::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            BenchStream::Tls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// BENCH_TLS=1 时构建 TlsConnector；证书缺失即 panic（先起 serve2 potato-tls）
fn build_tls_connector_if_enabled() -> Option<Arc<TlsConnector>> {
    if std::env::var("BENCH_TLS").as_deref() != Ok("1") {
        return None;
    }
    // harness 未钉单一 provider 特性组合时手动安装（与 potato 服务端同款）
    {
        use tokio_rustls::rustls::crypto::CryptoProvider;
        let _ = CryptoProvider::install_default(tokio_rustls::rustls::crypto::ring::default_provider());
    }
    let cert_path = std::env::var("POTATO_TLS_CERT")
        .unwrap_or_else(|_| "/tmp/potato_tls_bench/cert.pem".to_string());
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(&cert_path)
        .unwrap_or_else(|e| panic!("read tls cert {cert_path} failed: {e}"))
    {
        roots
            .add(cert.expect("bad cert in pem"))
            .expect("add root cert failed");
    }
    let config = tokio_rustls::rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Some(Arc::new(TlsConnector::from(Arc::new(config))))
}

async fn connect_stream(
    port: u16,
    connector: Option<&TlsConnector>,
) -> BenchStream {
    // BENCH_BIND_IP：mirrored 网络下 127/8 环回被劫持（RTT ~600µs+）时，
    // 改绑 docker0 等真实 Linux 接口直测（服务端绑 0.0.0.0 天然可达）
    let host = std::env::var("BENCH_BIND_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .unwrap_or_else(|e| panic!("connect {host}:{port} failed: {e}"));
    tcp.set_nodelay(true).ok();
    match connector {
        None => BenchStream::Plain(tcp),
        Some(c) => {
            let name = ServerName::try_from("localhost")
                .expect("server name")
                .to_owned();
            BenchStream::Tls(
                c.connect(name, tcp)
                    .await
                    .unwrap_or_else(|e| panic!("tls handshake failed: {e}")),
            )
        }
    }
}

fn arg_or(args: &mut impl Iterator<Item = String>, default: u64) -> u64 {
    args.next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let port = arg_or(&mut args, 18080) as u16;
    let conns = arg_or(&mut args, 128) as usize;
    let secs = arg_or(&mut args, 3);
    let depth = arg_or(&mut args, 1) as usize;
    // 第 5 参数可选：请求路径（默认 /hello；/pipe = potato 普通管线通道）
    let path = args
        .next()
        .filter(|s| s.starts_with('/'))
        .unwrap_or_else(|| "/hello".to_string());
    let threads = std::env::var("BENCH_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8)
        .max(1);
    let threads = threads.min(conns.max(1));

    // depth 份请求拼进一个缓冲，depth>1 时一次写出
    let single = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n"
    );
    let mut req = Vec::with_capacity(single.len() * depth);
    for _ in 0..depth {
        req.extend_from_slice(single.as_bytes());
    }
    let req = Arc::new(req);

    let total = Arc::new(AtomicU64::new(0));
    let deadline = Instant::now() + Duration::from_secs(secs);

    let base = conns / threads;
    let extra = conns % threads;
    let connector = build_tls_connector_if_enabled();
    let mut handles = Vec::with_capacity(threads);
    for t in 0..threads {
        let nconn = base + if t < extra { 1 } else { 0 };
        let req = req.clone();
        let total = total.clone();
        let connector = connector.clone();
        handles.push(std::thread::Builder::new()
            .name(format!("bench-{t}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("bench runtime build failed");
                rt.block_on(run_conns(
                    port,
                    nconn,
                    depth,
                    deadline,
                    &total,
                    &req,
                    connector,
                ));
            })
            .expect("bench thread spawn failed"));
    }
    for h in handles {
        h.join().expect("bench thread panicked");
    }

    let responses = total.load(Ordering::Relaxed);
    let qps = responses as f64 / secs as f64;
    println!("QPS {qps:.2}");
}

async fn run_conns(
    port: u16,
    nconn: usize,
    depth: usize,
    deadline: Instant,
    total: &Arc<AtomicU64>,
    req: &[u8],
    connector: Option<Arc<TlsConnector>>,
) {
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..nconn {
        let req = req.to_vec();
        let total = total.clone();
        let connector = connector.clone();
        set.spawn(conn_loop(port, depth, deadline, total, req, connector));
    }
    while let Some(res) = set.join_next().await {
        res.expect("bench conn task panicked");
    }
}

async fn conn_loop(
    port: u16,
    depth: usize,
    deadline: Instant,
    total: Arc<AtomicU64>,
    req: Vec<u8>,
    connector: Option<Arc<TlsConnector>>,
) {
    let mut stream = connect_stream(port, connector.as_deref()).await;
    let mut rbuf: Vec<u8> = Vec::with_capacity(64 * 1024);
    loop {
        if Instant::now() >= deadline {
            break;
        }
        stream
            .write_all(&req)
            .await
            .unwrap_or_else(|e| panic!("write failed: {e}"));
        for _ in 0..depth {
            read_one_frame(&mut stream, &mut rbuf).await;
        }
        total.fetch_add(depth as u64, Ordering::Relaxed);
    }
}

/// 读取直到从 rbuf 切出一个按 Content-Length 定界的完整响应帧。
/// 分帧失败（找不到 \r\n\r\n、缺 Content-Length、状态行异常）即 panic。
async fn read_one_frame<S: tokio::io::AsyncRead + Unpin>(stream: &mut S, rbuf: &mut Vec<u8>) {
    let hend = loop {
        if let Some(p) = find_header_end(rbuf) {
            break p;
        }
        let before = rbuf.len();
        let n = stream
            .read_buf(rbuf)
            .await
            .expect("read failed");
        if n == 0 {
            panic!("server closed connection mid-response (have {} bytes)", before);
        }
    };
    let cl = parse_content_length(&rbuf[..hend])
        .unwrap_or_else(|| panic!("no Content-Length header in {} bytes of headers", hend));
    let frame_len = hend + 4 + cl;
    while rbuf.len() < frame_len {
        let n = stream
            .read_buf(rbuf)
            .await
            .expect("read failed");
        if n == 0 {
            panic!(
                "response truncated: need {} bytes, got {}",
                frame_len,
                rbuf.len()
            );
        }
    }
    let line_end = rbuf[..hend]
        .iter()
        .position(|&b| b == b'\r')
        .unwrap_or(hend);
    let status = &rbuf[..line_end.min(hend)];
    assert!(
        status.starts_with(b"HTTP/") && find_subslice(status, b" 200").is_some(),
        "bad status line: {}",
        String::from_utf8_lossy(&rbuf[..line_end.min(hend)]),
    );
    rbuf.drain(..frame_len);
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    find_subslice(buf, b"\r\n\r\n")
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

fn parse_content_length(headers: &[u8]) -> Option<usize> {
    let mut lines = headers.split(|&b| b == b'\n');
    lines.next(); // 丢弃状态行
    for line in lines {
        let line = if line.last() == Some(&b'\r') {
            &line[..line.len() - 1]
        } else {
            line
        };
        let colon = match line.iter().position(|&b| b == b':') {
            Some(c) => c,
            None => continue,
        };
        let name = trim_ascii(&line[..colon]);
        if !name.eq_ignore_ascii_case(b"content-length") {
            continue;
        }
        let value = trim_ascii(&line[colon + 1..]);
        return std::str::from_utf8(value).ok()?.parse().ok();
    }
    None
}

fn trim_ascii(buf: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = buf.len();
    while start < end && (buf[start] as char).is_ascii_whitespace() {
        start += 1;
    }
    while end > start && (buf[end - 1] as char).is_ascii_whitespace() {
        end -= 1;
    }
    &buf[start..end]
}
