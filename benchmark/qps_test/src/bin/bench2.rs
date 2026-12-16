// bench2 [端口] [连接数] [秒数] [depth] [路径] [方法]
//   默认: 18080 128 5 1 /hello GET
// keep-alive 长连接流水线压测客户端：每连接一次写 depth 个预构造 GET 请求，
// 按 Content-Length 精确分帧解析 depth 个响应（状态行校验 200、CL 必须存在、
// 按体长精确切帧，禁止裸按 \r\n\r\n 当响应结束）。
// 目标地址可用 env BENCH_BIND_IP 覆盖（默认 127.0.0.1）。
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn arg_or(idx: usize, default: &str) -> String {
    std::env::args().nth(idx).unwrap_or_else(|| default.to_string())
}

/// 未解析缓冲：data 为已读字节，pos 为消费游标
struct Buf {
    data: Vec<u8>,
    pos: usize,
}

impl Buf {
    fn new() -> Self {
        Buf { data: Vec::with_capacity(16 * 1024), pos: 0 }
    }

    fn compact(&mut self) {
        if self.pos > 0 {
            self.data.copy_within(self.pos.., 0);
            self.data.truncate(self.data.len() - self.pos);
            self.pos = 0;
        }
    }
}

/// 在 hay 里找 needle 首次出现的下标
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// 在头区（不含末尾 \r\n\r\n）里大小写不敏感地找 `header:` 的值
fn find_header_value<'a>(hdr: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let mut start = 0usize;
    loop {
        let rest = &hdr[start..];
        let line_end = find(rest, b"\r\n").unwrap_or(rest.len());
        let line = &rest[..line_end];
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let key = &line[..colon];
            if key.len() == name.len()
                && key.iter()
                    .zip(name.as_bytes())
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                let val = &line[colon + 1..];
                return Some(val);
            }
        }
        if line_end == rest.len() {
            return None;
        }
        start += line_end + 2;
    }
}

/// 补读一段到 buf（复用调用方的 scratch，避免每读一次 memset）
async fn read_more<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Buf,
    scratch: &mut [u8],
) {
    buf.compact();
    let n = stream.read(scratch).await.expect("read failed");
    if n == 0 {
        panic!(
            "connection closed by peer with unparsed data (pos={} pending={})",
            buf.pos,
            buf.data.len() - buf.pos
        );
    }
    buf.data.extend_from_slice(&scratch[..n]);
}

/// 严格分帧读取并校验一个响应：状态行 200、Content-Length 必须存在、
/// 按头区 + CL 精确切体。任何不符立即 panic 报详情。
async fn parse_one_response<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Buf,
    scratch: &mut [u8],
) {
    loop {
        let hay = &buf.data[buf.pos..];
        if let Some(hdr_end_rel) = find(hay, b"\r\n\r\n") {
            let hdr = &hay[..hdr_end_rel];
            // 状态行 = 头区第一行
            let line_len = find(hdr, b"\r\n").unwrap_or(hdr.len());
            let status_line = std::str::from_utf8(&hdr[..line_len])
                .unwrap_or_else(|_| panic!("status line not utf8: {:?}", &hdr[..line_len]));
            let mut parts = status_line.split(' ');
            let ver = parts.next().unwrap_or("");
            let code = parts.next().unwrap_or("");
            if !ver.starts_with("HTTP/1.") {
                panic!("unexpected HTTP version: {:?}", status_line);
            }
            if code != "200" {
                panic!(
                    "non-200 status {:?}; headers={:?}",
                    status_line,
                    String::from_utf8_lossy(hdr)
                );
            }
            let cl_raw = find_header_value(hdr, "content-length")
                .unwrap_or_else(|| {
                    panic!(
                        "missing Content-Length header; status={:?} headers={:?}",
                        status_line,
                        String::from_utf8_lossy(hdr)
                    )
                });
            let cl: usize = std::str::from_utf8(cl_raw)
                .unwrap_or_else(|_| panic!("Content-Length not utf8"))
                .trim()
                .parse()
                .unwrap_or_else(|_| {
                    panic!("bad Content-Length {:?}", String::from_utf8_lossy(cl_raw))
                });
            let total_end = buf.pos + hdr_end_rel + 4 + cl;
            if buf.data.len() < total_end {
                read_more(stream, buf, scratch).await;
                continue;
            }
            // 精确切帧：跳过头区 + CL 字节
            buf.pos = total_end;
            if buf.pos == buf.data.len() {
                buf.data.clear();
                buf.pos = 0;
            }
            return;
        } else {
            read_more(stream, buf, scratch).await;
        }
    }
}

/// 单连接：deadline 前循环「一次写 depth 个请求 → 精确解析 depth 个响应」
async fn run_conn(
    addr: String,
    req: Arc<Vec<u8>>,
    depth: usize,
    deadline: Instant,
) -> u64 {
    let mut stream = TcpStream::connect(&addr).await.expect("connect failed");
    stream.set_nodelay(true).expect("set_nodelay failed");
    let mut buf = Buf::new();
    let mut scratch = vec![0u8; 16 * 1024];
    let mut count: u64 = 0;
    // deadline 只在批间检查；在途的 depth 个请求必须完整解析（计完整响应数）
    while Instant::now() < deadline {
        let batch: Vec<u8> = req.repeat(depth);
        stream.write_all(&batch).await.expect("write failed");
        for _ in 0..depth {
            parse_one_response(&mut stream, &mut buf, &mut scratch).await;
            count += 1;
        }
    }
    count
}

fn main() {
    let port: u16 = arg_or(1, "18080").parse().expect("bad port");
    let conns: usize = arg_or(2, "128").parse().expect("bad conns");
    let secs: u64 = arg_or(3, "5").parse().expect("bad secs");
    let depth: usize = arg_or(4, "1").parse().expect("bad depth");
    let path: String = arg_or(5, "/hello");

    let ip = std::env::var("BENCH_BIND_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr = format!("{}:{}", ip, port);

    // 预构造请求字节（HTTP/1.1、Host、keep-alive、Accept-Encoding: identity）。
    // BENCH_METHOD=POST 切 POST 空体 + Content-Type: text/plain，与榜单仓
    // .load_scripts/user_post.lua 同形（common.configure 的 identity 头同补）；
    // 默认 GET，与 default.lua 形态一致。
    let method = std::env::args()
        .nth(6)
        .or_else(|| std::env::var("BENCH_METHOD").ok())
        .unwrap_or_else(|| "GET".to_string());
    let req = Arc::new(match method.as_str() {
        "POST" => format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/plain\r\n\
             Accept-Encoding: identity\r\nConnection: keep-alive\r\n\r\n",
            path, addr
        )
        .into_bytes(),
        _ => format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: identity\r\n\
             Connection: keep-alive\r\n\r\n",
            path, addr
        )
        .into_bytes(),
    });

    let deadline = Instant::now() + Duration::from_secs(secs);

    // 客户端 worker 数：默认 8；WFB 同形实验用 BENCH_WORKERS 调到与 zrk -t 同档
    let workers: usize = std::env::var("BENCH_WORKERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(8);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let total: u64 = runtime.block_on(async {
        let mut handles = Vec::with_capacity(conns);
        for _ in 0..conns {
            let req = req.clone();
            let addr = addr.clone();
            handles.push(tokio::spawn(run_conn(addr, req, depth, deadline)));
        }
        let mut total: u64 = 0;
        for h in handles {
            total += h.await.expect("conn task panicked");
        }
        total
    });

    println!("QPS {}", total / secs);
}
