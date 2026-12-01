//! micro_bench [iters] — 热路径原语微基准（项级 A/B 判定用）
//!
//! 纯用户态循环计时，绕开线上跑分的桌面噪声（绑单核 + nice -20 下运行）：
//! - resp：响应构造 + 6 头序列化（default_headers/Date/头表/回收池/as_bytes）
//! - parse：请求头解析（httparse + 头循环 + 特判头缓存/target 解析）
//! 输出 `STAGE ns_per_iter <值>`，两次构建同窗紧邻交替取中位即为项级判定。

use std::hint::black_box;
use std::time::Instant;

use potato::{CompressMode, HttpMethod, HttpRequest};

const BODY: &str = "Hello, World!";
const REQUEST: &[u8] =
    b"GET /hello HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\nUser-Agent: micro\r\n\r\n";

fn bench_resp(iters: u64) -> f64 {
    let method = Some(HttpMethod::GET);
    let start = Instant::now();
    let mut sink = 0usize;
    for _ in 0..iters {
        let mut res = potato::HttpResponse::html(BODY);
        res.add_header("Content-Type".into(), "text/html; charset=utf-8".into());
        let bytes = res.as_bytes(CompressMode::None, method);
        sink += bytes.len();
    }
    let elapsed = start.elapsed();
    black_box(sink);
    elapsed.as_nanos() as f64 / iters as f64
}

fn bench_parse(iters: u64) -> f64 {
    let start = Instant::now();
    let mut sink = 0usize;
    for _ in 0..iters {
        let Some((req, consumed)) = HttpRequest::from_headers_part(REQUEST).expect("parse ok")
        else {
            panic!("partial parse");
        };
        sink += consumed + req.url_path.len();
    }
    let elapsed = start.elapsed();
    black_box(sink);
    elapsed.as_nanos() as f64 / iters as f64
}

fn bench_primitives(iters: u64) -> (f64, f64) {
    // 原语 1：SystemTime::now（vDSO clock_gettime，default_headers 旧路径）
    let mut sink = 0u64;
    let start = Instant::now();
    for _ in 0..iters {
        sink += std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|t| t.as_secs())
            .unwrap_or(0);
    }
    let now_ns = start.elapsed().as_nanos() as f64 / iters as f64;
    // 原语 2：原子秒戳读（cached_date_secs 新路径）
    static A: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let start = Instant::now();
    for _ in 0..iters {
        sink += A.load(std::sync::atomic::Ordering::Relaxed);
    }
    let atomic_ns = start.elapsed().as_nanos() as f64 / iters as f64;
    black_box(sink);
    (now_ns, atomic_ns)
}

fn main() {
    let iters: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000);
    // 热身：池/ticker/页缓存稳定后再计时
    bench_resp(20_000);
    bench_parse(20_000);
    // 双轮取中位，抑制单轮频率毛刺
    let r1 = bench_resp(iters);
    let r2 = bench_resp(iters);
    let p1 = bench_parse(iters);
    let p2 = bench_parse(iters);
    println!("STAGE resp {} {}", r1, r2);
    println!("STAGE parse {} {}", p1, p2);
    let (now_ns, atomic_ns) = bench_primitives(iters);
    println!("STAGE prim {now_ns} {atomic_ns}");
}
