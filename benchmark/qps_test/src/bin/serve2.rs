// serve2 <端口> — potato 压测服务端
// /hello  : 静态模板快路径（宏自动登记要求：零参、同步、-> &'static str、
//           单一字符串字面量函数体；async 形态不登记模板，故此处用同步 fn）
// /pipe   : 普通管线（-> String，不命中模板）
// 以下四条为 web-frameworks-benchmark（the-benchmarker/web-frameworks）
// 受测路由的同形复刻（当前 SHARED_ROUTES = GET / + POST /user，
// /user/{id} 与 /serialization 为 v2 全量切换后的受测路由，先备着）：
// 处理逻辑与榜单仓 rust/potato/src/main.rs 逐行同源，仅去掉 serde/sha2
// 依赖未覆盖的两条 POST 路由（deserialization/upload 未受测不加）。
#[potato::http_get("/hello")]
fn hello() -> &'static str {
    "Hello, World!"
}

// 模板路径 × 空 body：与 / （管线空响应）构成「路径形态」单变量对照，
// 验证「GET / 改 &'static str 模板登记」提案的本地收益
#[potato::http_get("/tpl")]
fn tpl() -> &'static str {
    ""
}

#[potato::http_get("/pipe")]
async fn pipe() -> String {
    "Hello, World!".to_string()
}

fn code(status: u16) -> potato::HttpResponse {
    let mut r = potato::HttpResponse::empty();
    r.http_code = status;
    r
}

/// ultraspeed 模式响应不带默认头，JSON 响应需显式补 Content-Type
fn json(mut r: potato::HttpResponse) -> potato::HttpResponse {
    r.add_header("Content-Type".into(), "application/json".into());
    r
}

#[potato::http_get("/")]
const fn wfb_index() -> potato::HttpResponse {
    potato::HttpResponse::const_empty()
}

#[potato::http_post("/user")]
const fn wfb_create_user() -> potato::HttpResponse {
    potato::HttpResponse::const_empty()
}

#[potato::http_get("/user/{id}")]
fn wfb_get_user(id: String) -> potato::HttpResponse {
    if id.len() == 8 && id.bytes().all(|b| b.is_ascii_digit()) {
        json(potato::HttpResponse::json(format!(r#"{{"id":"{id}"}}"#)))
    } else {
        code(400)
    }
}

#[potato::http_get("/serialization")]
fn wfb_serialization(req: &mut potato::HttpRequest) -> potato::HttpResponse {
    use potato::utils::string::StringExt;
    let Some(q) = req.raw_query() else { return code(400) };
    let mut parts = q.split('&');
    let Some((name, value)) = parts.next().and_then(|s| s.split_once('=')) else {
        return code(400);
    };
    if parts.next().is_some() || name.url_decode() != "seed" {
        return code(400);
    }
    let seed = value.url_decode();
    if seed.len() != 8 || !seed.bytes().all(|b| b.is_ascii_lowercase()) {
        return code(400);
    }
    let mut body = String::with_capacity(2 + 100 * (14 + seed.len()));
    body.push('[');
    for _ in 0..100 {
        body.push_str(r#"{"seed":""#);
        body.push_str(&seed);
        body.push_str("\"},");
    }
    body.pop();
    body.push(']');
    json(potato::HttpResponse::json(body))
}

// SIGPROF 进程内 PC 采样器（perf_event_paranoid=4 下的 perf 替代，仅本实验台用）：
// setitimer(ITIMER_PROF) 每 1ms 中断一次，handler 记录被中断的用户态 RIP 进
// 无锁 ring buffer；进程退出时打印样本与 PIE 基址，用 addr2line 离线聚合函数名。
// 环境变量 SERVE2_PROF=1 启用；SERVE2_PROF_N 控制缓冲条数（默认 262144，2 的幂）。
#[cfg(target_os = "linux")]
mod prof {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

    static SAMPLE_COUNT: AtomicUsize = AtomicUsize::new(0);
    static RING_LEN: AtomicUsize = AtomicUsize::new(0);
    static RING_IDX: AtomicUsize = AtomicUsize::new(0);
    static RING: AtomicPtr<u64> = AtomicPtr::new(std::ptr::null_mut());
    static BASE_ADDR: AtomicU64 = AtomicU64::new(0);
    static STOP_FLAG: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn handler(_: libc::c_int, _: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        // SAFETY: 仅读 ucontext 的被中断 RIP；x86_64 Linux gregs[16]=REG_RIP
        let rip = unsafe {
            let uc = uctx as *mut libc::ucontext_t;
            (*uc).uc_mcontext.gregs[16] as u64
        };
        let len = RING_LEN.load(Ordering::Relaxed);
        if len == 0 {
            return;
        }
        let i = RING_IDX.fetch_add(1, Ordering::Relaxed) & (len - 1);
        let ptr = RING.load(Ordering::Relaxed);
        if !ptr.is_null() {
            // 并发写同槽位可容忍（采样统计允许撕裂/覆盖）
            unsafe { *ptr.add(i) = rip };
            SAMPLE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 启动采样（base = PIE 加载基址，供 RIP→文件偏移换算）
    pub fn start(base: u64) {
        let len: usize = std::env::var("SERVE2_PROF_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n: &usize| n.is_power_of_two() && *n >= 1024)
            .unwrap_or(262144);
        let layout = std::alloc::Layout::array::<u64>(len).expect("prof layout");
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) as *mut u64 };
        assert!(!ptr.is_null(), "prof alloc failed");
        RING.store(ptr, Ordering::SeqCst);
        RING_LEN.store(len, Ordering::Relaxed);
        BASE_ADDR.store(base, Ordering::Relaxed);
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut());
            let tv = libc::timeval { tv_sec: 0, tv_usec: 1000 };
            let it = libc::itimerval { it_interval: tv, it_value: tv };
            libc::setitimer(libc::ITIMER_PROF, &it, std::ptr::null_mut());
        }
    }

    extern "C" fn sigint_handler(_: libc::c_int, _: *mut libc::siginfo_t, _: *mut libc::c_void) {
        // 异步安全：只关 timer + 置标志，dump 交给 watcher 线程
        unsafe {
            let zero = libc::itimerval {
                it_interval: libc::timeval { tv_sec: 0, tv_usec: 0 },
                it_value: libc::timeval { tv_sec: 0, tv_usec: 0 },
            };
            libc::setitimer(libc::ITIMER_PROF, &zero, std::ptr::null_mut());
        }
        STOP_FLAG.store(1, Ordering::SeqCst);
    }

    /// 注册 SIGINT → 置停止标志（dump 由 [`watch_and_dump_on_stop`] 完成）
    pub fn arm_sigint() {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = sigint_handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }
    }

    /// 轮询停止标志：置位后 dump 样本并退出进程
    pub fn watch_and_dump_on_stop() {
        loop {
            if STOP_FLAG.load(Ordering::SeqCst) == 1 {
                stop_and_dump();
                std::process::exit(0);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// 停止并输出样本（RIP - 基址 = 文件偏移，供 addr2line -e 二进制聚合）
    pub fn stop_and_dump() {
        unsafe {
            let zero = libc::itimerval {
                it_interval: libc::timeval { tv_sec: 0, tv_usec: 0 },
                it_value: libc::timeval { tv_sec: 0, tv_usec: 0 },
            };
            libc::setitimer(libc::ITIMER_PROF, &zero, std::ptr::null_mut());
        }
        let n = SAMPLE_COUNT.load(Ordering::Relaxed);
        let len = RING_LEN.load(Ordering::Relaxed);
        let ptr = RING.load(Ordering::Relaxed);
        let base = BASE_ADDR.load(Ordering::Relaxed);
        if n == 0 || ptr.is_null() {
            eprintln!("[prof] no samples");
            return;
        }
        // 聚合：RIP → 计数；并发样本允许覆盖，按非零项聚合
        let mut hist: HashMap<u64, usize> = HashMap::new();
        for i in 0..len {
            let rip = unsafe { *ptr.add(i) };
            if rip == 0 {
                continue;
            }
            *hist.entry(rip.wrapping_sub(base)).or_insert(0) += 1;
        }
        eprintln!("[prof] samples={n} base=0x{base:x}");
        let mut rows: Vec<(u64, usize)> = hist.into_iter().collect();
        rows.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        for (off, c) in rows.iter().take(400) {
            eprintln!("[prof] {c:>7} 0x{off:x}");
        }
        let layout = std::alloc::Layout::array::<u64>(len).expect("prof layout");
        unsafe { std::alloc::dealloc(ptr as *mut u8, layout) };
    }
}

fn prof_base_addr() -> u64 {
    // PIE 基址：第一个 LOAD 段（maps 首行，r--p）的映射起点——vaddr = RIP - base
    // 与 ELF 链接地址一致；不能取 r-xp 段起点（差 p_offset 对齐量，addr2line 全空）
    std::fs::read_to_string("/proc/self/maps")
        .ok()
        .and_then(|m| {
            m.lines()
                .next()
                .filter(|l| l.contains("serve2"))
                .and_then(|l| l.split('-').next())
                .and_then(|s| u64::from_str_radix(s, 16).ok())
        })
        .unwrap_or(0)
}

fn main() {
    // 采样器最先启动（SIGPROF 的 PC 采样含 runtime 启动阶段，退出前停止）
    #[cfg(target_os = "linux")]
    let profiling = std::env::var_os("SERVE2_PROF").as_deref() == Some(std::ffi::OsStr::new("1"));
    #[cfg(target_os = "linux")]
    if profiling {
        prof::start(prof_base_addr());
        prof::arm_sigint();
        std::thread::spawn(prof::watch_and_dump_on_stop);
    }

    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(18080);
    // 默认 127.0.0.1（原生 Linux 环回）；SRV_BIND_IP 可覆盖（WSL2 走 docker0 口径用）
    let ip = std::env::var("SRV_BIND_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr = format!("{}:{}", ip, port);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async move {
        let mut server = potato::HttpServer::new(addr);
        // 极简响应头模式（须在 serve 前设置；响应/模板字节形态按开启时刻固化）
        server.ultraspeed(true);
        if let Err(e) = server.serve_http().await {
            eprintln!("serve_http error: {e:#}");
            std::process::exit(1);
        }
    });

    #[cfg(target_os = "linux")]
    if profiling {
        prof::stop_and_dump();
    }
}
