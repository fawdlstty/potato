//! benchmark 实验台共享工具：计数分配器、RFC1123 Date 格式化。

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 累计分配次数
pub static ALLOCS: AtomicUsize = AtomicUsize::new(0);
/// 累计释放次数
pub static DEALLOCS: AtomicUsize = AtomicUsize::new(0);
/// 累计分配字节数
pub static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

/// System 分配器外面包一层原子计数：allocs/deallocs/bytes。
pub struct CountingAlloc;

/// 尺寸直方图桶上界（POTATO_ALLOC_LOG=2 时逐桶计数，定位每请求分配构成）
const HISTO_BOUNDS: [usize; 21] = [
    8, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 2048, 4096, 8192, 16384,
    65536, 262144, usize::MAX,
];
pub static HISTO: [AtomicUsize; 21] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

fn histo_bucket(size: usize) -> usize {
    HISTO_BOUNDS
        .iter()
        .position(|&b| size <= b)
        .unwrap_or(HISTO_BOUNDS.len())
}

/// POTATO_ALLOC_LOG=3：分配采样回溯（每 SAMPLING_STRIDE 次分配抓一次栈，
/// 定位每请求分配调用点）。抓栈在分配线程内完成（thread_local 防重入），
/// 样本由日志线程每 2s 排空聚合打印。
pub static SAMPLES: std::sync::Mutex<Vec<(usize, backtrace::Backtrace)>> =
    std::sync::Mutex::new(Vec::new());
const SAMPLING_STRIDE: usize = 65536;

thread_local! {
    static CAPTURING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            let n = ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            HISTO[histo_bucket(layout.size())].fetch_add(1, Ordering::Relaxed);
            // 采样抓栈：CAPTURING 防重入（backtrace 内部分配再次进入本钩子）
            if n % SAMPLING_STRIDE == 0 && !CAPTURING.with(|c| c.get()) {
                CAPTURING.with(|c| c.set(true));
                let bt = backtrace::Backtrace::new();
                if let Ok(mut v) = SAMPLES.lock() {
                    if v.len() < 8192 {
                        v.push((layout.size(), bt));
                    }
                }
                CAPTURING.with(|c| c.set(false));
            }
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        DEALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

/// POTATO_ALLOC_LOG=1 时起一个后台线程，每 2s 向 stderr 打印
/// 累计 allocs/deallocs/bytes 与距上次打印的 delta；=2 时另附尺寸直方图
/// delta（按 HISTO_BOUNDS 逐桶计数，定位每请求分配构成）；=3 时打印
/// 采样分配回溯聚合（top 签名 + 次数）。
pub fn spawn_alloc_logger_if_enabled() {
    let mode = std::env::var("POTATO_ALLOC_LOG").ok();
    let histo = matches!(mode.as_deref(), Some("2"));
    let sampling = matches!(mode.as_deref(), Some("3"));
    if mode.as_deref() != Some("1") && !histo && !sampling {
        return;
    }
    std::thread::Builder::new()
        .name("alloc-log".into())
        .spawn(move || {
            let mut last = (0usize, 0usize, 0usize);
            let mut last_histo = [0usize; 21];
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let allocs = ALLOCS.load(Ordering::Relaxed);
                let deallocs = DEALLOCS.load(Ordering::Relaxed);
                let bytes = ALLOC_BYTES.load(Ordering::Relaxed);
                eprintln!(
                    "[alloc-log] allocs={} (+{}) deallocs={} (+{}) bytes={} (+{})",
                    allocs,
                    allocs - last.0,
                    deallocs,
                    deallocs - last.1,
                    bytes,
                    bytes - last.2
                );
                if histo {
                    let parts: Vec<String> = HISTO
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let v = c.load(Ordering::Relaxed);
                            let d = v - last_histo[i];
                            last_histo[i] = v;
                            format!("{}:{}", HISTO_BOUNDS[i], d)
                        })
                        .collect();
                    eprintln!("[alloc-histo] {}", parts.join(" "));
                }
                if sampling {
                    let drained: Vec<(usize, backtrace::Backtrace)> = match SAMPLES.lock() {
                        Ok(mut v) => std::mem::take(&mut *v),
                        Err(_) => Vec::new(),
                    };
                    // 聚合：跳过分配器自身帧，取首个业务签名前 6 帧
                    let mut agg: std::collections::HashMap<String, (usize, usize)> =
                        std::collections::HashMap::new();
                    for (size, bt) in drained {
                        let mut frames_sig: Vec<String> = Vec::new();
                        for frame in bt.frames() {
                            let mut best: Option<String> = None;
                            for sym in frame.symbols() {
                                if let Some(name) = sym.name() {
                                    let n = format!("{name}");
                                    if n.contains("CountingAlloc")
                                        || n.contains("backtrace")
                                        || n.contains("__rust_alloc")
                                        || n.contains("malloc")
                                        || n.contains("GlobalAlloc")
                                    {
                                        continue;
                                    }
                                    let loc = sym
                                        .filename()
                                        .and_then(|f| f.file_name())
                                        .map(|f| f.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    let line =
                                        sym.lineno().map(|l| l.to_string()).unwrap_or_default();
                                    best = Some(format!("{n} @ {loc}:{line}"));
                                    break;
                                }
                            }
                            if let Some(b) = best {
                                frames_sig.push(b);
                                if frames_sig.len() >= 6 {
                                    break;
                                }
                            }
                        }
                        let key = format!("size={size} | {}", frames_sig.join(" <- "));
                        let e = agg.entry(key).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += size;
                    }
                    let mut rows: Vec<_> = agg.into_iter().collect();
                    rows.sort_by_key(|(_, c)| std::cmp::Reverse(c.0));
                    for (key, (cnt, bytes)) in rows.iter().take(14) {
                        eprintln!("[alloc-sample] x{cnt} bytes~{bytes}  {key}");
                    }
                    eprintln!(
                        "[alloc-sample] --- drained {} samples (stride {SAMPLING_STRIDE}) ---",
                        rows.iter().map(|(_, c)| c.0).sum::<usize>()
                    );
                }
                last = (allocs, deallocs, bytes);
            }
        })
        .expect("spawn alloc logger");
}

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// 启动时刻格式化一次 RFC1123 Date（例：`Wed, 26 Nov 2026 08:00:00 GMT`）。
/// 1970-01-01 是周四，days%7 直接索引 WEEKDAYS。
pub fn rfc1123_date_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before epoch")
        .as_secs();
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[(days % 7) as usize],
        d,
        MONTHS[(month - 1) as usize],
        year,
        h,
        m,
        s
    )
}
