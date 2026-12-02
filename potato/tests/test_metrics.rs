#![cfg(all(feature = "std", feature = "metrics"))]
//! metrics 模块测试：注册/渲染格式快照、并发 inc、histogram 分桶、
//! label 转义与 /metrics HTTP 端点。测试端口取 21550-21599 段
//! （已 grep 全 tests/ 确认无字面端口冲突）。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::metrics::{Counter, Gauge, Histogram, Registry};
use potato::{HttpResponse, HttpServer};

/// 21500-21599 段测试端口分配。
static PORT_COUNTER: AtomicU16 = AtomicU16::new(21550);

fn next_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn handles_are_send_sync() {
    assert_send_sync::<Registry>();
    assert_send_sync::<Counter>();
    assert_send_sync::<Gauge>();
    assert_send_sync::<Histogram>();
}

#[test]
fn counter_inc_and_same_series_handle() {
    let reg = Registry::new();
    let a = reg.counter("task_total", "Tasks processed.", &[("queue", "mail")]);
    // 同 name + 同 label 组合返回同一 series 句柄
    let b = reg.counter("task_total", "Tasks processed.", &[("queue", "mail")]);
    a.inc();
    a.inc_by(2.5);
    assert_eq!(b.get(), 3.5);
    // 不同 label 组合是不同 series
    let other = reg.counter("task_total", "Tasks processed.", &[("queue", "sms")]);
    assert_eq!(other.get(), 0.0);
    // 无标签 series 独立计数
    let bare = reg.counter("task_total", "Tasks processed.", &[]);
    bare.inc();
    assert_eq!(bare.get(), 1.0);
    assert_eq!(b.get(), 3.5);
}

#[test]
fn gauge_set_inc_dec() {
    let reg = Registry::new();
    let g = reg.gauge("inflight_requests", "In-flight requests.", &[("route", "/x")]);
    g.set(2.5);
    assert_eq!(g.get(), 2.5);
    g.inc();
    g.dec();
    g.inc();
    assert_eq!(g.get(), 3.5);
}

#[test]
fn render_text_format() {
    let reg = Registry::new();
    let c = reg.counter(
        "http_requests_total",
        "Total HTTP requests.",
        &[("method", "GET"), ("code", "200")],
    );
    c.inc_by(3.0);
    let g = reg.gauge("cache_entries", "Entries cached.", &[]);
    g.set(12.0);
    // family 按 name 排序：cache_entries 在 http_requests_total 之前
    let text = reg.render();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("# HELP cache_entries Entries cached."));
    assert_eq!(lines.next(), Some("# TYPE cache_entries gauge"));
    assert_eq!(lines.next(), Some("cache_entries 12"));
    assert_eq!(
        lines.next(),
        Some("# HELP http_requests_total Total HTTP requests.")
    );
    assert_eq!(lines.next(), Some("# TYPE http_requests_total counter"));
    // label 对按名排序：code 在 method 前
    assert_eq!(
        lines.next(),
        Some("http_requests_total{code=\"200\",method=\"GET\"} 3")
    );
    assert_eq!(lines.next(), None);
}

#[test]
fn label_value_escaping() {
    let reg = Registry::new();
    let tricky = "a\"b\\c\nd";
    let c = reg.counter("esc_total", "Escaping.", &[("weird", tricky)]);
    c.inc();
    let text = reg.render();
    // " -> \" 、\ -> \\ 、换行 -> \n
    assert!(
        text.contains("esc_total{weird=\"a\\\"b\\\\c\\nd\"} 1"),
        "got: {text}"
    );
}

#[test]
fn histogram_bucket_accounting() {
    let reg = Registry::new();
    // 故意乱序传桶：内部应升序规整为 0.1 / 0.5 / 1.0
    let h = reg.histogram(
        "req_duration_seconds",
        "Request duration.",
        &[("route", "/api")],
        &[1.0, 0.5, 0.1],
    );
    h.observe(0.05);
    h.observe(0.3);
    h.observe(2.0);
    let text = reg.render();
    assert!(text.contains("# HELP req_duration_seconds Request duration."));
    assert!(text.contains("# TYPE req_duration_seconds histogram"));
    // 累积语义：counts[i] 含更低桶
    assert!(text.contains("req_duration_seconds_bucket{route=\"/api\",le=\"0.1\"} 1"));
    assert!(text.contains("req_duration_seconds_bucket{route=\"/api\",le=\"0.5\"} 2"));
    assert!(text.contains("req_duration_seconds_bucket{route=\"/api\",le=\"1\"} 2"));
    assert!(text.contains("req_duration_seconds_bucket{route=\"/api\",le=\"+Inf\"} 3"));
    let count_line = text
        .lines()
        .find(|l| l.starts_with("req_duration_seconds_count"))
        .expect("count line");
    assert_eq!(count_line, "req_duration_seconds_count{route=\"/api\"} 3");
    // sum 用容差断言（f64 加法顺序无关紧要，此处值固定）
    let sum_line = text
        .lines()
        .find(|l| l.starts_with("req_duration_seconds_sum"))
        .expect("sum line");
    let sum_v: f64 = sum_line
        .rsplit(' ')
        .next()
        .expect("sum value")
        .parse()
        .expect("sum parse");
    assert!((sum_v - 2.35).abs() < 1e-9, "sum line: {sum_line}");
}

#[test]
fn histogram_default_buckets_and_same_series() {
    let reg = Registry::new();
    // 空切片回落默认桶；两次注册同 label 返回同一 series
    let h = reg.histogram("default_buckets", "Defaults.", &[], &[]);
    let h2 = reg.histogram("default_buckets", "Defaults.", &[], &[99.0]);
    h.observe(0.02);
    h2.observe(0.003);
    let text = reg.render();
    assert!(text.contains("default_buckets_bucket{le=\"0.005\"} 1"));
    assert!(text.contains("default_buckets_bucket{le=\"0.01\"} 1"));
    assert!(text.contains("default_buckets_bucket{le=\"0.025\"} 2"));
    assert!(text.contains("default_buckets_bucket{le=\"10\"} 2"));
    assert!(text.contains("default_buckets_bucket{le=\"+Inf\"} 2"));
    assert!(text.contains("default_buckets_count 2"));
}

#[test]
fn concurrent_counter_increments() {
    let reg = Arc::new(Registry::new());
    let c = reg.counter("concurrent_total", "Concurrent incs.", &[("worker", "a")]);
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let c = c.clone();
            std::thread::spawn(move || {
                for _ in 0..1000 {
                    c.inc();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker thread");
    }
    assert_eq!(c.get(), 8000.0);
    // inc_by 小数并发同样无损
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let c = c.clone();
            std::thread::spawn(move || {
                for _ in 0..1000 {
                    c.inc_by(0.5);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker thread");
    }
    assert_eq!(c.get(), 10000.0);
}

#[test]
fn concurrent_histogram_observe() {
    let reg = Arc::new(Registry::new());
    let h = reg.histogram("conc_hist", "Concurrent observes.", &[], &[1.0]);
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let h = h.clone();
            std::thread::spawn(move || {
                for _ in 0..500 {
                    h.observe(0.5);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("worker thread");
    }
    let text = reg.render();
    assert!(text.contains("conc_hist_bucket{le=\"1\"} 2000"), "got: {text}");
    assert!(text.contains("conc_hist_bucket{le=\"+Inf\"} 2000"));
    assert!(text.contains("conc_hist_count 2000"));
}

#[test]
fn global_registry_is_singleton() {
    assert!(std::ptr::eq(Registry::global(), Registry::global()));
    let c = Registry::global().counter(
        "global_probe_total",
        "Probe counter on global registry.",
        &[("case", "singleton")],
    );
    let before = c.get();
    c.inc();
    assert_eq!(c.get(), before + 1.0);
}

#[tokio::test]
async fn metrics_http_endpoint() -> anyhow::Result<()> {
    let port = next_port();
    let server_addr = format!("127.0.0.1:{port}");
    let registry = Arc::new(Registry::new());
    let c = registry.counter("http_probe_total", "Probe counter.", &[("src", "http")]);
    c.inc();
    let h = registry.histogram(
        "http_probe_duration_seconds",
        "Probe duration.",
        &[],
        &[0.1, 1.0],
    );
    h.observe(0.25);

    let reg_for_mw = registry.clone();
    let mut server = HttpServer::new(&server_addr);
    let _ = server.configure(move |ctx| {
        ctx.use_handlers();
        // configure 要求 Fn 闭包：每次调用 clone 一份进中间件
        let reg = reg_for_mw.clone();
        ctx.use_custom_sync(move |req| {
            if req.url_path == "/metrics" {
                Some(HttpResponse::text(reg.render()))
            } else {
                None
            }
        });
    });
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(&server_addr).await?;
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: metrics.test\r\nConnection: close\r\n\r\n")
        .await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Duration::from_secs(3);
    loop {
        let n = tokio::time::timeout(deadline, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if text.contains("http_probe_total") && text.contains("# TYPE") {
            break;
        }
    }
    server_handle.abort();
    let text = String::from_utf8_lossy(&buf).to_string();
    assert!(text.starts_with("HTTP/1.1 200 OK"), "got: {text}");
    assert!(text.contains("# HELP http_probe_total Probe counter."));
    assert!(text.contains("http_probe_total{src=\"http\"} 1"));
    assert!(text.contains("# TYPE http_probe_duration_seconds histogram"));
    assert!(text.contains("http_probe_duration_seconds_bucket{le=\"0.1\"} 0"));
    assert!(text.contains("http_probe_duration_seconds_bucket{le=\"1\"} 1"));
    Ok(())
}
