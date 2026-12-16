#[cfg(feature = "http2")]
mod http2;
#[cfg(feature = "http3")]
mod http3;
#[cfg(feature = "masque")]
mod masque;

use crate::utils::enums::HttpConnection;
use crate::utils::path::strip_path_prefix;
use crate::utils::refstr::HeaderItem;
// HeaderOrHipStr 仅 h2/h3 桥接助手使用，随 http2/http3 feature 编译
#[cfg(any(feature = "http2", feature = "http3"))]
use crate::utils::refstr::HeaderOrHipStr;
use crate::utils::tcp_stream::HttpStream;
use crate::CompressMode;
use crate::{
    HttpHandler, HttpMethod, HttpRequest, HttpRequestTargetForm, HttpResponse, HttpResponseBody,
    PreflightResult,
};
use crate::{RequestHandlerFlag, TransferSession};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::UNIX_EPOCH;
use tokio::net::TcpListener;
use tokio::select;
use tokio::sync::{oneshot, Mutex, Notify};
use tokio::time::{interval, Duration};
#[cfg(any(feature = "tls", feature = "http3"))]
use tokio_rustls::rustls;
#[cfg(any(feature = "tls", feature = "http3"))]
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
#[cfg(feature = "tls")]
use tokio_rustls::TlsAcceptor;

// ===================== 批合并机制（响应批量写出） =====================
//
// 动机：HTTP/1.1 keep-alive 连接上的流水线请求（一次 read 吐出多个完整
// 请求）逐响应 write 时每响应一次系统调用。内核网络栈是主要瓶颈时，把
// 同一连接上连续就绪的多个响应依次序列化进连续批缓冲、flush 时单次
// write 打包写出，可显著降低 syscall 次数提升 QPS。
//
// 写序安全红线（全部满足才正确）：
// 1. 任何可能阻塞的 socket 读、或解析路径内的插写（100-Continue）之前，
//    必须先 flush 待发响应——否则响应滞留至死锁或写序错乱。
//    冲刷时机内嵌在解析读路径（[`crate::full::HttpRequest`] 的
//    from_stream_impl_into 持 ResponseBatcher 引用）：buf 已含完整请求时
//    解析直接成功（零冲刷零探测），仅在解析 Partial 需阻塞读、或
//    100-Continue 插写前才冲刷（[`buf_holds_complete_request`] 保留供
//    fuzz 一致性断言）。
// 2. Stream 体（chunked 流式）与超大 Data 体不入队，冲刷后直写兜底，
//    保留 write_to_stream 的零拷贝写路径。
// 3. 队列 FIFO，响应顺序与 HTTP 语义一致。

/// 单响应载荷入队上限：超过则放弃合并直写（避免大块 memcpy 与队头延迟）
const BATCH_MAX_PAYLOAD: usize = 16 * 1024;
/// 批量总字节阈值：达到即冲刷
const BATCH_MAX_BYTES: usize = 32 * 1024;
/// 批内响应数上限：防极端小响应把批拖长（510 沿用 writev 的 IOV_MAX 裕量）
const BATCH_MAX_PIECES: usize = 510;

/// 同连接响应合并写出器。批内响应依次序列化进单一连续缓冲 `buf`
/// 尾部（[`HttpResponse::as_bytes_into`] 追加直写），flush 时一次
/// `write_all` 写出——相比多段 writev 免去 IoSlice 组装（含 unsafe
/// 生存期改写）与内核 iovec 逐段遍历，回收池/分片管理整套省略。
pub(crate) struct ResponseBatcher {
    /// 批缓冲：跨 flush 复用容量（flush 后 clear 保留容量）。峰值
    /// < BATCH_MAX_BYTES + 单响应上限（push 先于 should_flush 检查）
    buf: Vec<u8>,
    /// 批内响应计数：防极端小响应把批拖到片数上限之外
    pending_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueOutcome {
    /// 已入队（稍后随批写出）
    Queued,
    /// 不适合入队：调用方需先 `flush` 再走 `write_to_stream` 直写
    Direct,
}

impl ResponseBatcher {
    fn new() -> Self {
        // 惰性容量：keep-alive 直写稳态（batch 全程为空）不需要预分配，
        // 48KB 预留只在首个响应真正入队时按需增长（跨 flush 复用容量
        // 语义不变）
        Self {
            buf: Vec::new(),
            pending_count: 0,
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.buf.is_empty()
    }

    fn should_flush(&self) -> bool {
        self.buf.len() >= BATCH_MAX_BYTES || self.pending_count >= BATCH_MAX_PIECES
    }

    /// 尝试把响应入队。仅接受小尺寸 Data 体响应；Stream 体与超限载荷
    /// 返回 [`QueueOutcome::Direct`]（保留零拷贝直写路径）。
    fn queue_response(
        &mut self,
        res: &HttpResponse,
        cmode: CompressMode,
        method: Option<HttpMethod>,
    ) -> QueueOutcome {
        let payload_len = match &res.body {
            HttpResponseBody::Data(data) => data.len(),
            HttpResponseBody::Stream(_) => return QueueOutcome::Direct,
        };
        if payload_len > BATCH_MAX_PAYLOAD {
            return QueueOutcome::Direct;
        }
        // 追加直写序列化进连续批缓冲（as_bytes_into 与 as_bytes 字节同源）
        res.as_bytes_into(&mut self.buf, cmode, method);
        self.pending_count += 1;
        QueueOutcome::Queued
    }

    /// 预构造字节直入批（静态响应模板快路径）：拷入连续批缓冲，
    /// 超限退回直写。
    fn queue_bytes(&mut self, bytes: &[u8]) -> QueueOutcome {
        if bytes.len() > BATCH_MAX_PAYLOAD {
            return QueueOutcome::Direct;
        }
        self.buf.extend_from_slice(bytes);
        self.pending_count += 1;
        QueueOutcome::Queued
    }

    pub(crate) async fn flush(&mut self, stream: &mut HttpStream) -> anyhow::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        stream.write_all(&self.buf).await?;
        self.buf.clear();
        self.pending_count = 0;
        Ok(())
    }
}

/// 探测 buf 中是否已缓冲一个完整请求（头解析完成、非 chunked/非 Expect、
/// body 按 Content-Length 已齐）。用于 flush 决策：返回 false 意味着下一轮
/// 解析可能阻塞在 socket 读上（或触发 100-Continue 插写），必须先冲刷
/// 待发响应。仅做 httparse 头解析与原始头扫描，不做 HttpRequest 转换，
/// 头解析错误一律按 false 处理（真解析稍后产生错误响应，顺序安全）。
/// doc(hidden)：仅供 fuzz target 做探测/真解析一致性断言，不属公开 API。
#[doc(hidden)]
pub fn buf_holds_complete_request(buf: &[u8]) -> bool {
    if buf.is_empty() {
        return false;
    }
    let mut headers = [httparse::EMPTY_HEADER; 48];
    let mut req = httparse::Request::new(&mut headers);
    let hdr_len = match httparse::ParserConfig::default().parse_request(&mut req, buf) {
        Ok(httparse::Status::Complete(n)) => n,
        _ => return false,
    };
    let mut content_length = 0usize;
    for h in req.headers.iter() {
        if h.name.is_empty() {
            break;
        }
        // chunked body 长度未知、Expect 会触发插写：一律视为不完整
        if h.name.eq_ignore_ascii_case("Transfer-Encoding")
            || h.name.eq_ignore_ascii_case("Expect")
        {
            return false;
        }
        if h.name.eq_ignore_ascii_case("Content-Length") {
            match std::str::from_utf8(h.value).ok().and_then(|v| v.trim().parse().ok()) {
                Some(v) => content_length = v,
                None => return false,
            }
        }
    }
    hdr_len.checked_add(content_length).is_some_and(|n| n <= buf.len())
}

/// 绑定监听端口。
///
/// `reuse_port == false`（默认）：走 `TcpListener::bind` 平台原生行为
/// （非 Windows 平台底层已默认设 SO_REUSEADDR，重启时 TIME_WAIT 不阻塞重绑）。
/// `reuse_port == true`：额外启用 SO_REUSEPORT，支持新旧进程并行监听同一
/// 地址端口实现平滑重启。SO_REUSEPORT 必须与 SO_REUSEADDR 配套设置：
/// 前者负责多套接字共存（内核按四元组负载均衡），后者负责 TIME_WAIT 期重绑。
async fn bind_reuse_listener(addr: SocketAddr, reuse_port: bool) -> anyhow::Result<TcpListener> {
    bind_reuse_listener_pinned(addr, reuse_port, None).await
}

/// `incoming_cpu`（Linux，内核协同）：对该 listener 设置
/// SO_INCOMING_CPU，内核把其接收连接的 RX 软中断处理定向到指定核——
/// 与 per-core worker 绑核配套，消除跨核 IPI 与缓存迁移。设置失败
/// 静默忽略（内核/虚拟网卡不支持时不影响服务）。
async fn bind_reuse_listener_pinned(
    addr: SocketAddr,
    reuse_port: bool,
    // 非 Linux 平台不消费该参数（SO_INCOMING_CPU 仅 Linux 支持），前缀下划线消警
    _incoming_cpu: Option<u32>,
) -> anyhow::Result<TcpListener> {
    if !reuse_port {
        return Ok(TcpListener::bind(addr).await?);
    }
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    socket.set_reuseaddr(true)?;
    // 与 tokio TcpSocket::set_reuseport 的平台门控保持一致；
    // Windows 下 reuse_port 恒为 false（set_reuseport 入口已拦截），不会走到这里
    #[cfg(all(
        unix,
        not(target_os = "solaris"),
        not(target_os = "illumos"),
        not(target_os = "cygwin"),
        not(target_os = "nuttx"),
    ))]
    socket.set_reuseport(true)?;
    socket.bind(addr)?;
    #[cfg(target_os = "linux")]
    if let Some(cpu) = _incoming_cpu {
        // SO_INCOMING_CPU=49（Linux uapi，libc crate 未暴露该常量）；
        // tokio TcpSocket 实现 AsRawFd，bind 后 listen 前设置即可生效
        const SO_INCOMING_CPU: std::os::raw::c_int = 49;
        let v: std::os::raw::c_int = cpu as std::os::raw::c_int;
        unsafe {
            let _ = libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&socket),
                libc::SOL_SOCKET,
                SO_INCOMING_CPU,
                (&v as *const std::os::raw::c_int).cast(),
                std::mem::size_of::<std::os::raw::c_int>() as libc::socklen_t,
            );
        }
    }
    Ok(socket.listen(128)?)
}

/// Windows 环回加速（Win8+）：对监听套接字设置 SIO_LOOPBACK_FAST_PATH，
/// 其接受的连接继承该标记，环回 TCP 走快速路径（更低延迟、更少 CPU）。
/// 仅当监听地址为环回时设置；老系统返回 WSAEOPNOTSUPP，失败静默忽略。
/// 必须在 bind 之前调用才生效。
#[cfg(windows)]
fn set_loopback_fast_path(socket: &tokio::net::TcpSocket, addr: SocketAddr) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::WSAIoctl;
    if !addr.ip().is_loopback() {
        return;
    }
    // mstcpip.h: SIO_LOOPBACK_FAST_PATH = _WSAIOW(IOC_VENDOR, 16) = 0x98000010
    const SIO_LOOPBACK_FAST_PATH: u32 = 0x9800_0010;
    // 入参为 BOOL（DWORD）：TRUE 启用
    let enable: u32 = 1;
    let mut bytes_returned: u32 = 0;
    unsafe {
        let _ = WSAIoctl(
            socket.as_raw_socket() as usize,
            SIO_LOOPBACK_FAST_PATH,
            &enable as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
            core::ptr::null_mut(),
            0,
            &mut bytes_returned,
            core::ptr::null_mut(),
            None,
        );
    }
}

/// per-core 分发形态：绑定为 std listener（不经调用方 runtime 的 IO
/// driver 注册），供专用 accept 线程以非阻塞轮询方式收取连接。
/// Windows 环回地址附加 SIO_LOOPBACK_FAST_PATH（bind 前设置）。
fn bind_std_listener(addr: SocketAddr) -> anyhow::Result<std::net::TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    #[cfg(windows)]
    set_loopback_fast_path(&socket, addr);
    // 与 std::net::TcpListener::bind 的平台默认对齐：Unix 设 SO_REUSEADDR
    // （tokio TcpSocket 不像 std 那样默认设置）。否则同端口上一轮连接的
    // TIME_WAIT（60s 窗口）会让 bind EADDRINUSE——per-core 测试端口固定
    // 从 15400 起步连续跑必撞，serve 静默失败只表现成客户端连接拒绝。
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    Ok(socket.listen(1024)?.into_std()?)
}

/// CORS配置
#[derive(Debug, Clone)]
pub struct CorsConfig {
    pub origin: Option<String>,         // Access-Control-Allow-Origin
    pub methods: Option<String>,        // Access-Control-Allow-Methods
    pub headers: Option<String>,        // Access-Control-Allow-Headers
    pub max_age: Option<String>,        // Access-Control-Max-Age
    pub credentials: bool,              // Access-Control-Allow-Credentials
    pub expose_headers: Option<String>, // Access-Control-Expose-Headers
}

impl CorsConfig {
    /// 创建最小限制默认配置
    pub fn default_minimal() -> Self {
        Self {
            origin: Some("*".to_string()),
            methods: None, // 自动计算
            headers: Some("*".to_string()),
            max_age: Some("86400".to_string()),
            credentials: false,
            expose_headers: None,
        }
    }
}

impl PipeContext {
    /// 是否注册了 WebTransport 挂载（MoQ 内部转 use_webtransport，同被
    /// 覆盖）：运行时仅 h3 承载，非 h3 入口下静默不可用——供 serve_*
    /// 入口前置告警（interfaces.md 差距 #7 显式化）。
    #[cfg(feature = "webtransport")]
    pub fn has_webtransport_routes(&self) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, PipeContextItem::WebTransport(_)))
    }

    pub(crate) fn cors_config(&self) -> Option<&CorsConfig> {
        self.items.iter().find_map(|item| match item {
            PipeContextItem::Cors(config) => Some(config),
            _ => None,
        })
    }

    pub(crate) fn request_limits(&self) -> Option<(usize, usize)> {
        self.items.iter().find_map(|item| match item {
            PipeContextItem::LimitSize(header, body) => Some((*header, *body)),
            _ => None,
        })
    }

    fn allowed_cors_origin<'a>(
        &self,
        config: &'a CorsConfig,
        origin: Option<&'a str>,
    ) -> Option<&'a str> {
        let origin = origin?.trim();
        if origin.is_empty() {
            return None;
        }
        let configured = config.origin.as_deref()?.trim();
        if configured == "*" {
            // 允许任意 Origin：无凭证时直接回 `*`；带凭证时按 CORS 规范
            // 不能用 `*`，镜像请求 Origin（与 tower-http allow_origin(Any)
            // + allow_credentials(true) 语义一致）
            return Some(if config.credentials { origin } else { "*" });
        }
        list_contains(configured, origin).then_some(origin)
    }

    pub(crate) fn apply_cors_headers(&self, res: &mut HttpResponse, req: &HttpRequest) {
        let Some(config) = self.cors_config() else {
            return;
        };
        let Some(origin) = self.allowed_cors_origin(config, req.get_header("Origin")) else {
            return;
        };
        Self::add_cors_headers(
            res,
            config,
            origin,
            config.methods.as_deref(),
            config.headers.as_deref(),
        );
        if let Some(expose_headers) = config.expose_headers.as_deref() {
            res.add_header(
                "Access-Control-Expose-Headers".into(),
                expose_headers.to_owned().into(),
            );
        }
    }

    /// CORS 响应头对公共产出（正常响应、preflight 与 h2 gRPC-Web 注入共用；
    /// Allow-Methods/Allow-Headers 的值来源两侧不同——正常响应取配置原值、
    /// preflight 回显请求值——由调用方注入）
    fn cors_header_pairs(
        config: &CorsConfig,
        origin: &str,
        methods: Option<&str>,
        headers: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut pairs = vec![(
            "Access-Control-Allow-Origin".to_string(),
            origin.to_owned(),
        )];
        if let Some(methods) = methods {
            pairs.push(("Access-Control-Allow-Methods".to_string(), methods.to_owned()));
        }
        if let Some(headers) = headers {
            pairs.push(("Access-Control-Allow-Headers".to_string(), headers.to_owned()));
        }
        if let Some(max_age) = config.max_age.as_deref() {
            pairs.push(("Access-Control-Max-Age".to_string(), max_age.to_owned()));
        }
        if config.credentials {
            pairs.push((
                "Access-Control-Allow-Credentials".to_string(),
                "true".to_string(),
            ));
        }
        if let Some(expose_headers) = config.expose_headers.as_deref() {
            pairs.push((
                "Access-Control-Expose-Headers".to_string(),
                expose_headers.to_owned(),
            ));
        }
        pairs
    }

    fn add_cors_headers(
        res: &mut HttpResponse,
        config: &CorsConfig,
        origin: &str,
        methods: Option<&str>,
        headers: Option<&str>,
    ) {
        for (name, value) in Self::cors_header_pairs(config, origin, methods, headers) {
            res.add_header(name.into(), value.into());
        }
    }

    /// gRPC-Web over h2 响应的 CORS 头对：h1 侧复用 `apply_cors_headers`
    /// 直接写 HttpResponse，h2 侧响应是 `http::Response` 形态，由 gRPC 拦截
    /// 层取本头对注入响应头。无 CORS 配置 / 请求无 Origin / Origin 不在
    /// 允许列表时返回空（不注入任何头）。
    /// 仅 full/grpc 面（server_h2.rs）消费；窄 feature 面（如 ts 的
    /// std/tls/websocket）构建时不进面，allow 压制 dead_code 误报。
    #[allow(dead_code)]
    pub(crate) fn grpc_web_cors_header_pairs(&self, req: &HttpRequest) -> Vec<(String, String)> {
        let Some(config) = self.cors_config() else {
            return Vec::new();
        };
        let Some(origin) = self.allowed_cors_origin(config, req.get_header("Origin")) else {
            return Vec::new();
        };
        Self::cors_header_pairs(
            config,
            origin,
            config.methods.as_deref(),
            config.headers.as_deref(),
        )
    }

    fn cors_preflight(&self, req: &HttpRequest) -> Option<HttpResponse> {
        let config = self.cors_config()?;
        let origin = self.allowed_cors_origin(config, req.get_header("Origin"))?;
        let method = req.get_header("Access-Control-Request-Method")?.trim();
        if method.is_empty() {
            return None;
        }
        if let Some(methods) = config.methods.as_deref().map(str::trim) {
            if methods != "*" && !list_contains(methods, method) {
                return None;
            }
        }
        let requested_headers = req.get_header("Access-Control-Request-Headers");
        if let Some(headers) = config.headers.as_deref().map(str::trim) {
            if headers != "*" {
                for header in requested_headers.into_iter().flat_map(split_header_list) {
                    if !list_contains(headers, header) {
                        return None;
                    }
                }
            }
        }

        let mut res = HttpResponse::empty().with_status(204);
        Self::add_cors_headers(
            &mut res,
            config,
            origin,
            Some(method),
            requested_headers.map(str::trim).filter(|v| !v.is_empty()),
        );
        Some(res)
    }
}

// bench-phases 基准测量专用：连接循环三阶段用户态累计（纳秒）。
// 由 benchmark crate 的显式 feature 开启；正常构建零开销（字段与分支均不存在）。
#[cfg(feature = "bench-phases")]
pub mod bench_phases {
    use std::sync::atomic::{AtomicU64, Ordering};
    pub static READ_PARSE_NS: AtomicU64 = AtomicU64::new(0);
    pub static DISPATCH_NS: AtomicU64 = AtomicU64::new(0);
    pub static WRITE_NS: AtomicU64 = AtomicU64::new(0);
    pub static REQUESTS: AtomicU64 = AtomicU64::new(0);
    #[inline]
    pub fn add(stage: &AtomicU64, from: std::time::Instant) {
        stage.fetch_add(from.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    /// 首次使用时启动 2s 周期转储线程（stderr），进程级累计换算每请求 µs
    pub fn ensure_dumper() {
        static DUMPER: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        DUMPER.get_or_init(|| {
            std::thread::spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let r = REQUESTS.swap(0, Ordering::Relaxed);
                let a = READ_PARSE_NS.swap(0, Ordering::Relaxed);
                let d = DISPATCH_NS.swap(0, Ordering::Relaxed);
                let w = WRITE_NS.swap(0, Ordering::Relaxed);
                if r == 0 {
                    continue;
                }
                eprintln!(
                    "PHASE_WINDOW reqs={r} read_parse={:.2}us dispatch={:.2}us write={:.2}us",
                    a as f64 / r as f64 / 1000.0,
                    d as f64 / r as f64 / 1000.0,
                    w as f64 / r as f64 / 1000.0
                );
            });
        });
    }
}

/// 每 server 连接任务作用域：计数、完成通知与任务集按 PipeContext（即
/// server 实例）隔离，停机 drain 只作用于本 server，同进程多 server 并存
/// 时互不影响对方在途连接。
#[derive(Default)]
pub(crate) struct ConnectionScope {
    /// 本 server 活跃连接数（配额检查与 drain 等待依据）
    active: AtomicUsize,
    /// active 归零时 notify，供 drain 等待
    drained: Notify,
    /// 本 server 的连接/握手任务集
    tasks: StdMutex<tokio::task::JoinSet<()>>,
}

struct ConnectionGuard(Arc<PipeContext>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let scope = &self.0.connections;
        if scope.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            scope.drained.notify_waiters();
        }
    }
}

fn split_header_list(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|v| !v.is_empty())
}

fn list_contains(value: &str, expected: &str) -> bool {
    split_header_list(value).any(|item| item.eq_ignore_ascii_case(expected))
}

// ===================== h2/h3 共用件（http2.rs / http3.rs 共用） =====================

/// h2/h3 请求方法名 → HttpMethod（与 h1 解析侧同一方法集合）
#[cfg(any(feature = "http2", feature = "http3"))]
fn h2_method_to_http_method(method: &http::Method) -> anyhow::Result<HttpMethod> {
    Ok(match method.as_str() {
        "GET" => HttpMethod::GET,
        "PUT" => HttpMethod::PUT,
        "COPY" => HttpMethod::COPY,
        "HEAD" => HttpMethod::HEAD,
        "LOCK" => HttpMethod::LOCK,
        "MOVE" => HttpMethod::MOVE,
        "POST" => HttpMethod::POST,
        "MKCOL" => HttpMethod::MKCOL,
        "PATCH" => HttpMethod::PATCH,
        "DELETE" => HttpMethod::DELETE,
        "UNLOCK" => HttpMethod::UNLOCK,
        "OPTIONS" => HttpMethod::OPTIONS,
        "PROPFIND" => HttpMethod::PROPFIND,
        "PROPPATCH" => HttpMethod::PROPPATCH,
        "REPORT" => HttpMethod::REPORT,
        "MKCALENDAR" => HttpMethod::MKCALENDAR,
        "MKADDRESSBOOK" => HttpMethod::MKADDRESSBOOK,
        "TRACE" => HttpMethod::TRACE,
        _ => anyhow::bail!("Unsupported HTTP method: {method}"),
    })
}

/// h2/h3 响应禁头（连接管理类，HTTP/1.1 专属语义不适用于多路复用协议）
#[cfg(any(feature = "http2", feature = "http3"))]
fn is_h2_h3_forbidden_response_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("upgrade")
        || name.eq_ignore_ascii_case("te")
        || name.eq_ignore_ascii_case("trailer")
}

/// h2/h3 trailer 禁头判定：full 侧 is_forbidden_trailer_field 名单
/// （大小写不敏感）+ h2/h3 额外的 www-authenticate
#[cfg(any(feature = "http2", feature = "http3"))]
fn is_forbidden_trailer_for_h2_h3(name: &str) -> bool {
    crate::full::is_forbidden_trailer_field(&name.to_ascii_lowercase())
        || name.eq_ignore_ascii_case("www-authenticate")
}

/// h2/h3 body 抑制：1xx（非 101 场景由调用方界定）/204/304 或 HEAD 请求
#[cfg(any(feature = "http2", feature = "http3"))]
fn should_suppress_response_body(status: u16, request_method: HttpMethod) -> bool {
    (100..200).contains(&status)
        || status == 204
        || status == 304
        || request_method == HttpMethod::HEAD
}

/// h2/h3 共用：目标/查询串/头表/Host 权源构建 HttpRequest 主体。
/// Host 头与 :authority 不一致时返回 Err(())（调用方按各自协议回 400）。
#[cfg(any(feature = "http2", feature = "http3"))]
fn build_h2_like_request(
    method: HttpMethod,
    uri: &http::Uri,
    headers: &http::HeaderMap,
    version: u8,
    client_addr: SocketAddr,
) -> Result<HttpRequest, ()> {
    use crate::utils::string::StringExt as _;
    let mut req = HttpRequest::new();
    req.method = method;
    req.target_form = HttpRequestTargetForm::Origin;
    req.version = version;
    req.client_addr = Some(client_addr);

    let path_and_query = uri.path_and_query().map(|v| v.as_str()).unwrap_or("/");
    match path_and_query.split_once('?') {
        Some((path, query)) => {
            req.url_path = path.into();
            req.url_query = query
                .split('&')
                .map(|s| s.split_once('=').unwrap_or((s, "")))
                .map(|(a, b)| (a.url_decode().into(), b.url_decode().into()))
                .collect();
        }
        None => {
            req.url_path = path_and_query.into();
        }
    }

    let authority = uri.authority().map(|v| v.as_str().to_string());
    for (key, value) in headers.iter() {
        if let Ok(value) = value.to_str() {
            req.headers
                .insert(HeaderOrHipStr::from_str(key.as_str()), value.into());
        }
    }
    if let Some(authority) = authority {
        if let Some(host) = req.get_header("Host") {
            if !host.eq_ignore_ascii_case(&authority) {
                return Err(());
            }
        }
        req.headers
            .insert(HeaderOrHipStr::from_str("Host"), authority.into());
    }
    Ok(req)
}

/// h2/h3 共用：框架响应头按禁头过滤 + 控制字符清洗后追加到
/// `http::Response` builder（headers 与 multi_headers 两循环一并处理）。
#[cfg(any(feature = "http2", feature = "http3"))]
fn push_h2_like_response_headers(
    builder: http::response::Builder,
    res: &HttpResponse,
) -> http::response::Builder {
    let mut builder = builder;
    for (key, value) in res.headers.iter() {
        if is_h2_h3_forbidden_response_header(key) {
            continue;
        }
        // 清洗控制字符，与 h1 路径行为一致；非法值不再丢弃整个响应
        let sanitized = crate::full::sanitize_header_str(value);
        builder = builder.header(key.as_ref(), sanitized.as_ref());
    }
    for (key, value) in res.multi_headers.iter() {
        if is_h2_h3_forbidden_response_header(key) {
            continue;
        }
        let sanitized = crate::full::sanitize_header_str(value);
        builder = builder.header(key.as_ref(), sanitized.as_ref());
    }
    builder
}

/// h2/h3 共用：框架 trailers 按禁头过滤后构建 http::HeaderMap
#[cfg(any(feature = "http2", feature = "http3"))]
fn build_h2_like_trailers(res: &HttpResponse) -> http::HeaderMap {
    let mut trailers = http::HeaderMap::new();
    for (key, value) in res.trailers.iter() {
        if is_forbidden_trailer_for_h2_h3(key) {
            continue;
        }
        if let Ok(name) = http::header::HeaderName::from_bytes(key.as_bytes()) {
            if let Ok(value) = http::HeaderValue::from_str(value) {
                trailers.insert(name, value);
            }
        }
    }
    trailers
}

/// 初始化 rustls CryptoProvider（幂等；TLS/h2/h3 各入口共用）：
/// aws-lc-rs 后端 + 后量子优先（ML-KEM 密钥交换 / ML-DSA 证书签名验签）
#[cfg(any(feature = "tls", feature = "http3"))]
fn init_rustls_crypto_provider() {
    crate::crypto::install_default_crypto_provider();
}

type AsyncCustomHandler = dyn Fn(&mut HttpRequest) -> Pin<Box<dyn Future<Output = Option<HttpResponse>> + Send + '_>>
    + Send
    + Sync;

type SyncCustomHandler = dyn Fn(&mut HttpRequest) -> Option<HttpResponse> + Send + Sync;

/// 全局预处理函数类型（`#[potato::preprocess]` 宏标注的函数签名）
pub type GlobalPreprocessHandler = for<'a> fn(
    &'a mut HttpRequest,
) -> Pin<
    Box<dyn Future<Output = anyhow::Result<Option<HttpResponse>>> + Send + 'a>,
>;

/// 全局后处理函数类型（`#[potato::postprocess]` 宏标注的函数签名）
pub type GlobalPostprocessHandler = for<'a> fn(
    &'a mut HttpRequest,
    &'a mut HttpResponse,
) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// 预处理 handler 即函数指针本身（类型别名，公开命名保留）
pub type PreprocessHandler = GlobalPreprocessHandler;
/// 后处理 handler 即函数指针本身（同上）
pub type PostprocessHandler = GlobalPostprocessHandler;

// WebTransport remains experimental until its session protocol is complete.
#[cfg(feature = "webtransport")]
pub use http3::{WebTransportHandler, WebTransportSession, WebTransportStream};

// RFC 9298 CONNECT-UDP / RFC 9486 CONNECT-IP 会话（h3 数据报 + h1/h2
// capsule 隧道三传输统一表面，见 masque 模块）
#[cfg(feature = "masque")]
pub use masque::{
    ConnectIpHandler, ConnectIpMessage, ConnectIpSession, ConnectUdpHandler, ConnectUdpSession,
};

#[derive(Clone)]
pub enum CustomHandler {
    Sync(Arc<SyncCustomHandler>),
    Async(Arc<AsyncCustomHandler>),
}

static HANDLERS: LazyLock<HashMap<&'static str, HashMap<HttpMethod, &'static RequestHandlerFlag>>> =
    LazyLock::new(|| {
        let mut handlers = HashMap::with_capacity(16);
        for flag in inventory::iter::<RequestHandlerFlag> {
            let by_method = handlers
                .entry(flag.path)
                .or_insert_with(|| HashMap::with_capacity(16));
            if by_method.insert(flag.method, flag).is_some() {
                // 同路径同方法的后注册项会覆盖先注册项，这里提示避免静默丢失
                eprintln!(
                    "[potato] warning: duplicate route registration for {} {:?}; the later one overwrites the earlier one",
                    flag.path, flag.method
                );
            }
        }
        handlers
    });

static HANDLERS_FLAT: LazyLock<FxHashMap<(&'static str, HttpMethod), &'static RequestHandlerFlag>> =
    LazyLock::new(|| {
        let mut handlers = FxHashMap::with_capacity_and_hasher(64, Default::default());
        for flag in inventory::iter::<RequestHandlerFlag> {
            if handlers
                .insert((flag.path, flag.method), flag)
                .is_some()
            {
                eprintln!(
                    "[potato] warning: duplicate route registration for {} {:?}; the later one overwrites the earlier one",
                    flag.path, flag.method
                );
            }
        }
        handlers
    });

/// 普通 HTTP 精确路由表中是否存在该路径（任意方法）。gRPC 注册表在
/// 启动期做路径冲突检测用（gRPC 路径 `/pkg.Service/Method` 与 HTTP
/// 路由同名即报错防歧义）。
#[cfg(feature = "grpc")]
pub(crate) fn http_route_path_exists(path: &str) -> bool {
    HANDLERS_FLAT.keys().any(|(p, _)| *p == path)
}

/// 动态路由模式段：固定段精确比较，参数段捕获任意非空段
enum RouteSegment {
    Static(&'static str),
    Param(&'static str), // 参数名，借用自 pattern 字符串
}

struct DynamicRoute {
    method: HttpMethod,
    flag: &'static RequestHandlerFlag,
    segments: Vec<RouteSegment>,
}

/// 含 `{name}` 段的路由模式表，按段数分组。
/// init 时一次性解析 pattern，请求期只做固定段精确比较，无正则无运行时解析
static DYNAMIC_HANDLERS: LazyLock<HashMap<usize, Vec<DynamicRoute>>> = LazyLock::new(|| {
    let mut map: HashMap<usize, Vec<DynamicRoute>> = HashMap::with_capacity(8);
    for flag in inventory::iter::<RequestHandlerFlag> {
        let Some(segments) = parse_dynamic_pattern(flag.path) else {
            continue;
        };
        let count = segments.len();
        let bucket = map.entry(count).or_default();
        if bucket
            .iter()
            .any(|route| route.flag.path == flag.path && route.method == flag.method)
        {
            eprintln!(
                "[potato] warning: duplicate dynamic route registration for {} {:?}; the later one is ignored",
                flag.path, flag.method
            );
            continue;
        }
        bucket.push(DynamicRoute {
            method: flag.method,
            flag,
            segments,
        });
    }
    map
});

/// 把含 `{name}` 的路径模式拆成段；不含参数的路径返回 None（走精确匹配表）。
/// 与宏侧 parse_path_params 同一套规则：参数必须占满整段
fn parse_dynamic_pattern(path: &'static str) -> Option<Vec<RouteSegment>> {
    if !path.contains('{') {
        return None;
    }
    let mut segments = Vec::with_capacity(path.split('/').count());
    for seg in path.split('/') {
        if seg.starts_with('{') && seg.ends_with('}') && seg.len() >= 3 {
            segments.push(RouteSegment::Param(&seg[1..seg.len() - 1]));
        } else if seg.contains('{') || seg.contains('}') {
            // 宏在编译期已拦截非法 pattern，这里是运行期兜底
            eprintln!("[potato] warning: invalid dynamic route pattern `{path}` ignored");
            return None;
        } else {
            segments.push(RouteSegment::Static(seg));
        }
    }
    Some(segments)
}

/// 动态路由匹配：按段数查表，固定段精确比较、参数段捕获非空段。
/// 命中时把 (参数名, 起始偏移, 结束偏移) 追加进 params（url_path 字节区间）
// ===== 静态响应模板 =====
/// 未登记模板时经原子开关零开销短路；登记后命中的 GET 请求（keep-alive、
/// 无压缩协商、无请求体）跳过管线分发/响应构造/序列化，直接写预构造字节。
/// 等价边界：仅覆盖默认管线形态（无 CORS/预处理/后处理等管线项的服务）；
/// 带管线项的服务不得登记模板。模板条目通常 1~2 条，线性扫优于哈希。
static STATIC_TEMPLATES_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// 已登记模板：(路径, 方法, 静态体)。
type StaticTemplateEntry = (&'static str, HttpMethod, &'static str);
/// 已构建模板：(路径, 方法, [Date 值前缀, Date 值后缀])，字节首次命中时
/// 用正常序列化机制构建后泄漏驻留。
type BuiltTemplateEntry = (&'static str, HttpMethod, (&'static [u8], &'static [u8]));

static STATIC_TEMPLATES: LazyLock<std::sync::RwLock<Vec<StaticTemplateEntry>>> =
    LazyLock::new(|| {
        // 宏自动登记条目（零参 sync `-> &'static str` GET handler 的字面量
        // 体，路由宏展开时提交）：收集进同一模板表，非空即置位快路径开关
        // （显式登记 API 在此之后运行时 push，各自置位）
        let templates: Vec<StaticTemplateEntry> = inventory::iter::<StaticTemplateFlag>()
            .map(|f| (f.path, HttpMethod::GET, f.body))
            .collect();
        if !templates.is_empty() {
            STATIC_TEMPLATES_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        std::sync::RwLock::new(templates)
    });

/// 已构建 pieces 快照：不可变泄漏表 + 原子指针（读侧无锁）。稳态每请求
/// 一次 Acquire 原子读直查（零 CAS、零锁）；重建仅在模板首命中时发生
/// （发布锁内 double-check），旧快照有意泄漏不回收——条目全部是 'static
/// 字节段，快照总量以模板登记数为界，发布事件有限，无泄漏增长风险。
/// `covers_all`：entries 已含全部登记条目（merged.len() == 表 len）。置位后
/// 快照内 miss 即表内 miss——WFB/静态模板混挂场景下未命中模板的请求
/// （如 POST/动态路径）不再每请求进 RwLock 读锁重扫（闭环压测热点实测
/// ~11% 采样耗在 miss 重扫上）。
struct BuiltTemplatePieces {
    entries: Vec<BuiltTemplateEntry>,
    covers_all: bool,
}

static STATIC_TEMPLATE_PIECES: std::sync::atomic::AtomicPtr<BuiltTemplatePieces> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// 快照发布互斥（仅写侧）：防并发重建互相覆盖丢条目。
static STATIC_TEMPLATE_PIECES_PUBLISH: LazyLock<std::sync::Mutex<()>> =
    LazyLock::new(|| std::sync::Mutex::new(()));

/// 登记静态响应模板：`body` 为响应体字面量；响应头集合取
/// [`HttpResponse::html`] 默认形态（Date/Server/Connection/Content-Type/
/// Pragma/Cache-Control/Content-Length）。登记动作须发生在 [`HttpServer`]
/// 开始服务之前；命中快路径的请求不再经过 CORS/预处理/后处理等管线项，
/// 带附加管线项的服务登记了也不会命中（连接级守卫强制，见
/// [`PipeContext::allows_static_templates`]）。
pub fn register_static_template(path: &'static str, method: HttpMethod, body: &'static str) {
    STATIC_TEMPLATES.write().unwrap().push((path, method, body));
    STATIC_TEMPLATES_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 宏自动登记的静态响应模板条目：`#[get("/path")]` 修饰
/// 的零参同步 `-> &'static str` handler 且函数体为单一字符串字面量时，
/// 路由宏在展开期自动提交本条目；服务开始前由
/// [`static_templates_prepare`] 强制初始化模板表时收集。命中受连接级
/// 默认管线形态守卫约束（见 [`PipeContext::allows_static_templates`]）。
pub struct StaticTemplateFlag {
    pub path: &'static str,
    pub body: &'static str,
}

impl StaticTemplateFlag {
    pub const fn new(path: &'static str, body: &'static str) -> Self {
        StaticTemplateFlag { path, body }
    }
}

inventory::collect!(StaticTemplateFlag);

/// 服务开始前强制初始化模板表（含宏自动登记条目），非空时置位快路径
/// 开关。仅显式登记的场景（登记已自行置位）调用为幂等空转。
pub(crate) fn static_templates_prepare() {
    let templates = STATIC_TEMPLATES.read().unwrap();
    if !templates.is_empty() {
        STATIC_TEMPLATES_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 当前模板表条目数（含宏自动登记与显式登记）：测试观测用。
pub fn static_template_count() -> usize {
    STATIC_TEMPLATES.read().unwrap().len()
}

/// 查模板字节（Date 前缀/后缀），首次命中时用正常序列化机制构建。
fn static_template_pieces(
    path: &str,
    method: HttpMethod,
) -> Option<(&'static [u8], &'static [u8])> {
    // 稳态快速路径：无锁快照直查（每请求一次 Acquire 原子读，无锁无
    // CAS，per-core 多 worker 下无共享竞争点）。miss 才进模板表读锁
    // + 发布锁回填。
    {
        // SAFETY：指针只由发布端以 Release 写入，且指向 Box::leak 的
        // 'static 表——从不回收、从不改写，任意时刻解引用均合法
        // （并发读读无冲突）。
        let snapshot = STATIC_TEMPLATE_PIECES.load(std::sync::atomic::Ordering::Acquire);
        if !snapshot.is_null() {
            let built = unsafe { &*snapshot };
            let entries: &[BuiltTemplateEntry] = built.entries.as_slice();
            if let Some((_, _, v)) = entries
                .iter()
                .find(|(p, m, _)| *p == path && *m == method)
            {
                return Some(*v);
            }
            if built.covers_all {
                // 快照已含全部登记条目：表内必无此 (path, method)，免锁返回
                return None;
            }
        }
    }
    let static_key = {
        let templates = STATIC_TEMPLATES.read().unwrap();
        let static_key = templates
            .iter()
            .find(|(p, m, _)| *p == path && *m == method)
            .map(|(p, m, b)| (*p, *m, *b));
        let Some(static_key) = static_key else {
            // 表内无此条目。若全部登记条目均已构建（快照 entries.len() 达到
            // 表长），补发布一份带完备标记的快照：此后该 (path, method) 的
            // miss 走快照快路径零锁返回——否则未命中模板的请求（WFB 场景
            // 的主测路由）将每请求拿 RwLock 读锁重扫（实测 ~11% 采样热点）。
            // 表长读取在锁内完成，drop 后再进发布锁（两锁无嵌套）。
            let table_len = templates.len();
            drop(templates);
            let publish = STATIC_TEMPLATE_PIECES_PUBLISH.lock().unwrap();
            // SAFETY：同上，快照指针永不悬垂。
            let old_snapshot = STATIC_TEMPLATE_PIECES.load(std::sync::atomic::Ordering::Acquire);
            if !old_snapshot.is_null() {
                let old = unsafe { &*old_snapshot };
                if !old.covers_all && old.entries.len() == table_len {
                    let leaked: &'static mut BuiltTemplatePieces =
                        Box::leak(Box::new(BuiltTemplatePieces {
                            entries: old.entries.clone(),
                            covers_all: true,
                        }));
                    STATIC_TEMPLATE_PIECES.store(
                        leaked as *mut BuiltTemplatePieces,
                        std::sync::atomic::Ordering::Release,
                    );
                }
            }
            drop(publish);
            return None;
        };
        drop(templates);
        static_key
    };

    let bytes = crate::HttpResponse::html(static_key.2.to_string())
        .as_bytes(crate::CompressMode::None, Some(method));
    let pieces: (&'static [u8], &'static [u8]) =
        match bytes.windows(6).position(|w| w == b"Date: ") {
        // 默认形态：Date 值恒为 29 字节 RFC1123（%a, %d %b %Y %H:%M:%S GMT），
        // 拆成「Date: 前缀 + 当前日期 + 后缀」两段，写出端补当前日期
        Some(pos) => (
            Box::leak(bytes[..pos + 6].to_vec().into_boxed_slice()),
            Box::leak(bytes[pos + 35..].to_vec().into_boxed_slice()),
        ),
        // ultraspeed 形态无 Date 头：整段字节全静态（前缀=全字节、后缀=空段），
        // 写出端按空后缀跳过 Date 补插
        None => (Box::leak(bytes.into_boxed_slice()), &[] as &'static [u8]),
    };
    // 表长在锁内取（登记须发生在服务开始前，运行期恒定）：merged 达到表长
    // 即快照完备，后续 miss 免锁
    let table_len = STATIC_TEMPLATES.read().unwrap().len();
    // 发布新快照：发布锁内 double-check（并发同模板构建只发布一份，先到
    // 者已被后者快照收录则直接复用），旧快照整体泄漏不回收。
    let publish = STATIC_TEMPLATE_PIECES_PUBLISH.lock().unwrap();
    // SAFETY：同上，快照指针永不悬垂。
    let old_snapshot = STATIC_TEMPLATE_PIECES.load(std::sync::atomic::Ordering::Acquire);
    let old: &[BuiltTemplateEntry] = if old_snapshot.is_null() {
        &[]
    } else {
        unsafe { &*old_snapshot }.entries.as_slice()
    };
    if let Some((_, _, v)) = old
        .iter()
        .find(|(p, m, _)| *p == static_key.0 && *m == static_key.1)
    {
        return Some(*v);
    }
    let mut merged = old.to_vec();
    merged.push((static_key.0, static_key.1, pieces));
    let covers_all = merged.len() >= table_len;
    let leaked: &'static mut BuiltTemplatePieces =
        Box::leak(Box::new(BuiltTemplatePieces { entries: merged, covers_all }));
    STATIC_TEMPLATE_PIECES.store(
        leaked as *mut BuiltTemplatePieces,
        std::sync::atomic::Ordering::Release,
    );
    drop(publish);
    Some(pieces)
}

fn match_dynamic_handlers(
    url_path: &str,
    method: HttpMethod,
    params: &mut Vec<(&'static str, u32, u32)>,
) -> Option<&'static RequestHandlerFlag> {
    let seg_count = url_path.split('/').count();
    let bucket = DYNAMIC_HANDLERS.get(&seg_count)?;
    for route in bucket {
        if route.method != method {
            continue;
        }
        params.clear();
        if match_route_segments(route, url_path, params) {
            return Some(route.flag);
        }
    }
    params.clear();
    None
}

/// 单条动态路由的逐段匹配；zip 长度由段数分桶保证一致
fn match_route_segments(
    route: &DynamicRoute,
    url_path: &str,
    params: &mut Vec<(&'static str, u32, u32)>,
) -> bool {
    let mut offset = 0usize;
    for (pseg, rseg) in route.segments.iter().zip(url_path.split('/')) {
        match pseg {
            RouteSegment::Static(s) => {
                if *s != rseg {
                    return false;
                }
            }
            RouteSegment::Param(name) => {
                if rseg.is_empty() {
                    return false;
                }
                params.push((name, offset as u32, (offset + rseg.len()) as u32));
            }
        }
        offset += rseg.len() + 1;
    }
    true
}

/// 收集与路径匹配的全部动态路由方法（OPTIONS Allow 列表用）
fn match_dynamic_methods(url_path: &str) -> Vec<HttpMethod> {
    let seg_count = url_path.split('/').count();
    let Some(bucket) = DYNAMIC_HANDLERS.get(&seg_count) else {
        return vec![];
    };
    let mut params = Vec::with_capacity(4);
    let mut methods = vec![];
    for route in bucket {
        params.clear();
        if match_route_segments(route, url_path, &mut params) {
            methods.push(route.method);
        }
    }
    methods
}

pub enum PipeContextItem {
    Handlers,
    LocationRoute((String, String, bool)),
    EmbeddedRoute(HashMap<String, Cow<'static, [u8]>>),
    /// zstd 内嵌静态资源（feature `embed-zstd`）：与 [`PipeContextItem::EmbeddedRoute`]
    /// 同语义，条目为构建期压缩字节 + 惰性解压缓存（Arc 共享，管线克隆
    /// 不丢缓存）。
    #[cfg(feature = "embed-zstd")]
    EmbeddedRouteZstd(crate::EmbeddedZstdMap),
    FinalRoute(HttpResponse),
    Cors(CorsConfig),
    Custom(CustomHandler),
    /// CONNECT 隧道处理器：正向代理语义，处理器可经
    /// [`HttpRequest::upgrade_tunnel`](crate::HttpRequest::upgrade_tunnel)
    /// 接管底层连接（写 200 后流被拿走，h1 连接循环直接终止不再写响应）。
    ConnectTunnel(CustomHandler),
    Preprocess(PreprocessHandler),
    Postprocess(PostprocessHandler),
    LimitSize(usize, usize), // (max_header_bytes, max_body_bytes)
    TransferRate(u64, u64),  // (入站速率限制 bits/sec, 出站速率限制 bits/sec)
    ReverseProxy(String, String, bool),
    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    Jemalloc(String),
    #[cfg(feature = "webdav")]
    Webdav((String, dav_server::DavHandler)),
    #[cfg(feature = "webtransport")]
    WebTransport((String, Arc<WebTransportHandler>)),
    /// CONNECT-UDP 会话处理器：`:protocol = connect-udp`（h2/h3 扩展
    /// CONNECT）或 CONNECT + `/.well-known/masque/udp/...` 目标（h1 capsule
    /// 隧道）按 URL 路径前缀匹配后交给处理器（RFC 9298 MASQUE）。
    #[cfg(feature = "masque")]
    ConnectUdp((String, Arc<ConnectUdpHandler>)),
    /// CONNECT-IP 会话处理器：`:protocol = connect-ip`（h2 扩展 CONNECT；
    /// h3 待上游白名单放行）或 CONNECT + `/.well-known/masque/ip` 目标
    /// （h1 capsule 隧道）按 URL 路径前缀匹配（RFC 9486 MASQUE）。
    #[cfg(feature = "masque")]
    ConnectIp((String, Arc<ConnectIpHandler>)),
    /// WebRTC WebSocket 信令管线项：挂载路径 + 信令处理器。挂载路径来自
    /// 构造时 [`crate::webrtc::WebRTCConfig::ws_path`]（默认 "/ws"），分发
    /// 按本项存储的路径精确匹配（GET），路径真源在管线项上。
    #[cfg(feature = "webrtc")]
    WebRTC((String, Arc<crate::webrtc::WebRtcSignalingHandler>)),
    /// 隧道 agent 连入端点（feature `tunnel`）：挂载路径 + 路由表。GET +
    /// WS 升级请求命中路径后进入 agent 会话（hello 校验 token → 注册
    /// prefix 路由 → 隧道会话循环）。
    #[cfg(feature = "tunnel")]
    TunnelAgentEndpoint(String, Arc<crate::tunnel::TunnelRegistry>),
    /// 隧道外部请求转发（feature `tunnel`）：URL 命中声明前缀集合之一时
    /// 经隧道虚拟流转发（保持原始路径）——前缀已声明但 agent 离线回 502，
    /// 未声明的前缀不接管（管线继续）。
    #[cfg(feature = "tunnel")]
    TunnelForward(Vec<String>, Arc<crate::tunnel::TunnelRegistry>),
}

// 手动实现 Clone，因为 WebTransportHandler 不能 Clone
impl Clone for PipeContextItem {
    fn clone(&self) -> Self {
        match self {
            PipeContextItem::Handlers => PipeContextItem::Handlers,
            PipeContextItem::LocationRoute(v) => PipeContextItem::LocationRoute(v.clone()),
            PipeContextItem::EmbeddedRoute(v) => PipeContextItem::EmbeddedRoute(v.clone()),
            #[cfg(feature = "embed-zstd")]
            PipeContextItem::EmbeddedRouteZstd(v) => PipeContextItem::EmbeddedRouteZstd(v.clone()),
            PipeContextItem::FinalRoute(v) => PipeContextItem::FinalRoute(v.clone()),
            PipeContextItem::Cors(v) => PipeContextItem::Cors(v.clone()),
            PipeContextItem::Custom(v) => PipeContextItem::Custom(v.clone()),
            PipeContextItem::ConnectTunnel(v) => PipeContextItem::ConnectTunnel(v.clone()),
            PipeContextItem::Preprocess(v) => PipeContextItem::Preprocess(*v),
            PipeContextItem::Postprocess(v) => PipeContextItem::Postprocess(*v),
            PipeContextItem::LimitSize(h, b) => PipeContextItem::LimitSize(*h, *b),
            PipeContextItem::TransferRate(r1, r2) => PipeContextItem::TransferRate(*r1, *r2),
            PipeContextItem::ReverseProxy(v1, v2, v3) => {
                PipeContextItem::ReverseProxy(v1.clone(), v2.clone(), *v3)
            }
            #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
            PipeContextItem::Jemalloc(v) => PipeContextItem::Jemalloc(v.clone()),
            #[cfg(feature = "webdav")]
            PipeContextItem::Webdav(v) => PipeContextItem::Webdav(v.clone()),
            #[cfg(feature = "webtransport")]
            PipeContextItem::WebTransport(v) => PipeContextItem::WebTransport(v.clone()),
            #[cfg(feature = "masque")]
            PipeContextItem::ConnectUdp(v) => PipeContextItem::ConnectUdp(v.clone()),
            #[cfg(feature = "masque")]
            PipeContextItem::ConnectIp(v) => PipeContextItem::ConnectIp(v.clone()),
            #[cfg(feature = "webrtc")]
            PipeContextItem::WebRTC(v) => {
                PipeContextItem::WebRTC((v.0.clone(), Arc::clone(&v.1)))
            }
            #[cfg(feature = "tunnel")]
            PipeContextItem::TunnelAgentEndpoint(path, registry) => {
                PipeContextItem::TunnelAgentEndpoint(path.clone(), Arc::clone(registry))
            }
            #[cfg(feature = "tunnel")]
            PipeContextItem::TunnelForward(prefixes, registry) => {
                PipeContextItem::TunnelForward(prefixes.clone(), Arc::clone(registry))
            }
        }
    }
}

/// 请求处理管线：`configure` 回调里注册的管线项按注册序依次尝试接管，
/// 命中即返回。同一路径注册多个管线项时**先注册者生效**（后续注册项
/// 不接管）；`use_jsonrpc`/`use_mcp`/`use_a2a`/`use_mercure`/`use_tus`
/// 的 `path` 参数会覆盖 server 构造时的默认挂载路径（同一 server 多次
/// 注册时后写覆盖先写）。
pub struct PipeContext {
    items: Vec<PipeContextItem>,
    disable_compress: bool,
    /// 每 server 连接作用域（任务集/计数/drain 通知），随实例隔离
    connections: ConnectionScope,
    /// 静态 103 Early Hints 字节块（注册时预构建）：启用后 h1 连接循环对
    /// 每个 1.1 GET/HEAD 请求在分发前直写该块（批冲刷保序后）。
    early_hint_bytes: Option<Vec<u8>>,
    /// 虚拟主机路由表：Host（去端口）匹配 pattern 命中后，请求整条改由
    /// 内层 PipeContext 管线处理（递归一层，内层 vhosts 忽略）。
    vhosts: Vec<(String, Arc<PipeContext>)>,
}

#[cfg(all(test, feature = "webtransport"))]
mod pipe_context_tests {
    use super::*;

    #[cfg(feature = "webtransport")]
    #[test]
    fn webtransport_items_clone_without_panic() {
        let mut ctx = PipeContext::empty();
        ctx.use_webtransport("/wt", |_session| async {});
        let cloned = ctx.clone_items();
        assert!(matches!(
            cloned.first(),
            Some(PipeContextItem::WebTransport(_))
        ));
    }
}

impl Default for PipeContext {
    fn default() -> Self {
        Self::new()
    }
}

impl PipeContext {
    /// 是否为默认管线形态（仅 Handlers，无 CORS/预处理/后处理/静态文件
    /// 路由等附加管线项）。静态响应模板快路径跳过全部管线项，仅此形态
    /// 允许命中——带附加管线项的实例命中模板会静默改变响应语义，连接
    /// 建立时按本判定门控（每连接判定一次，请求路径零开销）。
    pub(crate) fn allows_static_templates(&self) -> bool {
        self.items
            .iter()
            .all(|i| matches!(i, PipeContextItem::Handlers))
    }

    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    pub(crate) fn init_jemalloc_if_configured(&self) -> anyhow::Result<()> {
        if self
            .items
            .iter()
            .any(|item| matches!(item, PipeContextItem::Jemalloc(_)))
        {
            crate::init_jemalloc()?;
        }
        Ok(())
    }

    fn sanitize_location_route_path(loc_path: &str, request_suffix: &str) -> Option<PathBuf> {
        let mut path = PathBuf::from(loc_path);
        for component in Path::new(request_suffix).components() {
            match component {
                Component::CurDir => {}
                Component::Normal(part) => path.push(part),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        Some(path)
    }

    fn path_stays_inside_root(path: &Path, root: &Path) -> bool {
        std::fs::canonicalize(path)
            .map(|resolved| resolved.starts_with(root))
            .unwrap_or(false)
    }

    fn static_file_etag(meta: &Metadata) -> Option<String> {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| crate::etag_string(d.as_secs(), meta.len()))
    }

    /// 静态文件/嵌入资源共用的缓存校验头写出（Last-Modified + 可选 ETag），
    /// 日期串/ETag 形态与 full 侧 from_mem_file 同源（http_date_string/
    /// etag_string）。
    fn add_validators(res: &mut HttpResponse, meta: Option<&Metadata>, etag: Option<&str>) {
        if let Some(meta) = meta {
            if let Some(date_str) = meta.modified().ok().and_then(crate::full::http_date_string) {
                res.add_header("Last-Modified".into(), date_str.into());
            }
        }
        if let Some(etag) = etag {
            res.add_header("ETag".into(), etag.to_string().into());
        }
    }

    /// If-Range 判定（静态文件与嵌入资源共用）：
    /// Range 头缺席不启用；If-Range 缺席启用；引号形态比对 ETag、日期形态
    /// 比对 Last-Modified 秒值。meta/etag 以 Option 传参兼容两侧形态
    /// （嵌入资源 etag 恒存在传 Some）。
    fn should_apply_range(req: &HttpRequest, meta: Option<&Metadata>, etag: Option<&str>) -> bool {
        if req.get_header_key(HeaderItem::Range).is_none() {
            return false;
        }
        let Some(if_range) = req.get_header_key(HeaderItem::If_Range) else {
            return true;
        };
        let if_range = if_range.trim();
        if if_range.is_empty() {
            return false;
        }
        if if_range.starts_with('"') {
            return etag.is_some_and(|tag| tag == if_range);
        }
        let Some(modified_secs) = meta
            .and_then(|meta| meta.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
        else {
            return false;
        };
        match crate::parse_http_date(if_range) {
            Ok(since_timestamp) => modified_secs <= since_timestamp,
            Err(_) => false,
        }
    }

    async fn read_file_range(path: &str, start: u64, end: u64) -> anyhow::Result<Vec<u8>> {
        // The blocking filesystem calls run on the blocking pool so slow
        // disks cannot stall async worker threads.
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            let mut file = std::fs::File::open(&path)?;
            file.seek(SeekFrom::Start(start))?;
            let read_len_u64 = end - start + 1;
            let read_len = usize::try_from(read_len_u64)?;
            let mut buffer = vec![0u8; read_len];
            file.read_exact(&mut buffer)?;
            Ok(buffer)
        })
        .await?
    }

    /// 多区间一次性读出（multipart/byteranges 内存路径）：单文件句柄逐
    /// 区间 seek + 精确读，阻塞池执行。区间数与总字节数由调用方先行钳制。
    async fn read_file_ranges(
        path: &str,
        ranges: Vec<crate::utils::range::ByteRange>,
    ) -> anyhow::Result<Vec<(crate::utils::range::ByteRange, Vec<u8>)>> {
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            let mut file = std::fs::File::open(&path)?;
            let mut parts = Vec::with_capacity(ranges.len());
            for r in ranges {
                let mut buffer = vec![0u8; r.len() as usize];
                file.seek(SeekFrom::Start(r.start))?;
                file.read_exact(&mut buffer)?;
                parts.push((r, buffer));
            }
            Ok(parts)
        })
        .await?
    }

    /// 静态文件 MIME 推断（多区间/流式路径共用；与 from_mem_file 的扩展名
    /// 表同源，少一个 xlsx 形态）。
    fn static_file_mime(path: &str) -> &'static str {
        match path.split('.').next_back() {
            Some("css") => "text/css",
            Some("csv") => "text/csv",
            Some("htm") => "text/html",
            Some("html") => "text/html",
            Some("js") => "application/javascript",
            Some("json") => "application/json",
            Some("pdf") => "application/pdf",
            Some("xml") => "application/xml",
            _ => "application/octet-stream",
        }
    }

    /// 内嵌路由目录索引回退键探测：把请求路径按目录语义归一（`/admin`、
    /// `/admin/`、`/` 三形态统一为 `{base}index.html` / `{base}index.htm`），
    /// 逐个探测资产表。命中返回 index 键（同时用于 MIME 判定与响应路径，
    /// 使 MIME 按真实文件名而非目录 URL 判定），无命中返回 None。仅目录
    /// 形态 URL（末段无扩展名）会调用本函数，文件形态 URL 不产生开销。
    fn embedded_dir_index_key<V>(items: &HashMap<String, V>, url_path: &str) -> Option<String> {
        let base = if url_path.ends_with('/') {
            url_path.to_string()
        } else {
            format!("{url_path}/")
        };
        for name in ["index.html", "index.htm"] {
            let key = format!("{base}{name}");
            if items.contains_key(&key) {
                return Some(key);
            }
        }
        None
    }

    /// Serve a byte range of a file as a chunked stream. File reads happen on
    /// the blocking pool through a small bounded channel, so neither memory
    /// (only a few chunks are in flight) nor the async workers are tied up by
    /// huge files.
    ///
    /// **Known limitation:** a client that accepts data extremely slowly can
    /// pin its blocking reader thread while the channel is full; the pool
    /// (default ~512 threads) bounds the total impact. Clients that disconnect
    /// release the thread immediately via the `is_closed` check.
    fn stream_file_range(path: &str, start: u64, len: u64, http_code: u16) -> HttpResponse {
        const STREAM_CHUNK_SIZE: usize = 256 * 1024;
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let path = path.to_string();
        let _reader = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let Ok(mut file) = std::fs::File::open(&path) else {
                return;
            };
            if file.seek(SeekFrom::Start(start)).is_err() {
                return;
            }
            let mut remaining = len;
            let mut buf = vec![0u8; STREAM_CHUNK_SIZE];
            while remaining > 0 {
                if tx.is_closed() {
                    break;
                }
                let to_read = remaining.min(buf.len() as u64) as usize;
                match file.read(&mut buf[..to_read]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        remaining -= n as u64;
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        HttpResponse::chunked(rx).with_status(http_code)
    }

    /// 多区间 multipart/byteranges 流式响应（RFC 9110 §14.4）：总区间字节
    /// 超过内存上限时使用，阻塞池单文件句柄逐区间 seek 泵数据，段头与段
    /// 数据经同一 channel 保序写出（chunked 承载，与 [`Self::stream_file_range`]
    /// 同款背压/断连语义）。
    fn stream_file_multipart(
        path: &str,
        ranges: &[crate::utils::range::ByteRange],
        total_size: u64,
        content_type: &str,
    ) -> HttpResponse {
        const STREAM_CHUNK_SIZE: usize = 256 * 1024;
        let boundary = crate::full::byteranges_boundary();
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let path = path.to_string();
        let ranges = ranges.to_vec();
        let content_type = content_type.to_string();
        let boundary_bytes = boundary.clone();
        let _reader = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek};
            let Ok(mut file) = std::fs::File::open(&path) else {
                return;
            };
            for r in ranges {
                let head = format!(
                    "--{boundary_bytes}\r\nContent-Type: {content_type}\r\nContent-Range: {}\r\n\r\n",
                    r.content_range_value(total_size)
                );
                if tx.blocking_send(head.into_bytes()).is_err() {
                    return;
                }
                if file.seek(SeekFrom::Start(r.start)).is_err() {
                    return;
                }
                let mut remaining = r.len();
                let mut buf = vec![0u8; STREAM_CHUNK_SIZE];
                while remaining > 0 {
                    if tx.is_closed() {
                        return;
                    }
                    let to_read = remaining.min(buf.len() as u64) as usize;
                    match file.read(&mut buf[..to_read]) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            remaining -= n as u64;
                            if tx.blocking_send(buf[..n].to_vec()).is_err() {
                                return;
                            }
                        }
                    }
                }
                if tx.blocking_send(b"\r\n".to_vec()).is_err() {
                    return;
                }
            }
            let _ = tx.blocking_send(format!("--{boundary_bytes}--\r\n").into_bytes());
        });
        let mut res = HttpResponse::chunked(rx).with_status(206);
        res.add_header(
            "Content-Type".into(),
            Cow::Owned(format!("multipart/byteranges; boundary={boundary}")),
        );
        res
    }

    fn static_streaming_limit() -> u64 {
        crate::global_config::ServerConfig::get_max_body_bytes() as u64
    }

    async fn from_static_file(req: &HttpRequest, path: &str, meta: &Metadata) -> HttpResponse {
        let etag = Self::static_file_etag(meta);
        match req.check_precondition_headers(Some(meta), etag.as_deref()) {
            PreflightResult::NotModified => {
                let mut res = HttpResponse::empty().with_status(304);
                Self::add_validators(&mut res, Some(meta), etag.as_deref());
                return res;
            }
            PreflightResult::PreconditionFailed => {
                let mut res = HttpResponse::error("Precondition Failed").with_status(412);
                Self::add_validators(&mut res, Some(meta), etag.as_deref());
                return res;
            }
            PreflightResult::Proceed => {}
        }

        if Self::should_apply_range(req, Some(meta), etag.as_deref()) {
            if let Some(range_header) = req.get_header_key(HeaderItem::Range) {
                match crate::utils::range::parse_bytes_ranges(range_header, meta.len()) {
                    crate::utils::range::RangeSpec::Ignore => {}
                    crate::utils::range::RangeSpec::Unsatisfiable => {
                        let mut res = HttpResponse::empty().with_status(416);
                        res.add_header(
                            "Content-Range".into(),
                            format!("bytes */{}", meta.len()).into(),
                        );
                        res.add_header("Accept-Ranges".into(), "bytes".into());
                        Self::add_validators(&mut res, Some(meta), etag.as_deref());
                        return res;
                    }
                    crate::utils::range::RangeSpec::Satisfiable(ranges) => {
                        match ranges.as_slice() {
                            [only] => {
                                let (start, end) = (only.start, only.end);
                                let read_len = end - start + 1;
                                if read_len > Self::static_streaming_limit() {
                                    // Oversized range: stream instead of materializing
                                    // the whole range in memory.
                                    let mut res =
                                        Self::stream_file_range(path, start, read_len, 206);
                                    res.add_header(
                                        "Content-Range".into(),
                                        format!("bytes {start}-{end}/{}", meta.len()).into(),
                                    );
                                    res.add_header("Accept-Ranges".into(), "bytes".into());
                                    Self::add_validators(&mut res, Some(meta), etag.as_deref());
                                    return res;
                                }
                                let data = match Self::read_file_range(path, start, end).await {
                                    Ok(data) => data,
                                    Err(err) => {
                                        eprintln!("[potato] static file read error: {err}");
                                        return HttpResponse::error("Failed to read file");
                                    }
                                };
                                let mut res = HttpResponse::partial_content(
                                    Self::static_file_mime(path),
                                    *only,
                                    meta.len(),
                                    data,
                                );
                                Self::add_validators(&mut res, Some(meta), etag.as_deref());
                                return res;
                            }
                            multi => {
                                // 多区间：总量超限走 multipart 流式，否则
                                // 单文件句柄一次性读出组包
                                let total_len: u64 = multi.iter().map(|r| r.len()).sum();
                                let content_type = Self::static_file_mime(path);
                                let mut res = if total_len > Self::static_streaming_limit() {
                                    Self::stream_file_multipart(
                                        path,
                                        multi,
                                        meta.len(),
                                        content_type,
                                    )
                                } else {
                                    let parts =
                                        match Self::read_file_ranges(path, multi.to_vec()).await {
                                            Ok(parts) => parts,
                                            Err(err) => {
                                                eprintln!("[potato] static file read error: {err}");
                                                return HttpResponse::error("Failed to read file");
                                            }
                                        };
                                    HttpResponse::multipart_byteranges(
                                        content_type,
                                        meta.len(),
                                        &parts,
                                    )
                                };
                                res.add_header("Accept-Ranges".into(), "bytes".into());
                                Self::add_validators(&mut res, Some(meta), etag.as_deref());
                                return res;
                            }
                        }
                    }
                }
            }
        }

        if meta.len() > Self::static_streaming_limit() {
            // Oversized whole-file request: stream it, do not buffer it.
            let mut res = Self::stream_file_range(path, 0, meta.len(), 200);
            res.add_header("Content-Type".into(), Self::static_file_mime(path).into());
            res.add_header("Accept-Ranges".into(), "bytes".into());
            Self::add_validators(&mut res, Some(meta), etag.as_deref());
            return res;
        }

        let mut res = HttpResponse::from_file(path, false, Some(meta.clone()));
        res.add_header("Accept-Ranges".into(), "bytes".into());
        res
    }

    pub fn new() -> Self {
        // hls 关闭时唯一 mut 使用（http_live 装配段）被剔除，压 unused_mut
        #[allow(unused_mut)]
        let mut ctx = Self {
            items: vec![PipeContextItem::Handlers],
            disable_compress: false,
            connections: ConnectionScope::default(),
            early_hint_bytes: None,
            vhosts: Vec::new(),
        };
        // #[http_live] 声明式直播挂载（feature `hls`）：编译期 inventory
        // 登记，这里自动装配成管线项（写了即挂载，configure 零手挂）
        #[cfg(feature = "hls")]
        for item in crate::media::hls::http_live_items() {
            ctx.items.push(PipeContextItem::Custom(item));
        }
        ctx
    }

    pub fn empty() -> Self {
        Self {
            items: vec![],
            disable_compress: false,
            connections: ConnectionScope::default(),
            early_hint_bytes: None,
            vhosts: Vec::new(),
        }
    }

    pub fn clone_items(&self) -> Vec<PipeContextItem> {
        self.items.clone()
    }

    /// Enables macro-registered HTTP handlers in the request pipeline.
    ///
    /// Controller and OpenAPI routes register automatically; this call is only
    /// needed to make normal `http_*` handlers part of request processing.
    pub fn use_handlers(&mut self) {
        self.items.push(PipeContextItem::Handlers);
    }

    /// 关闭基于 Accept-Encoding 的响应压缩协商：开启后响应恒不压缩、
    /// 不发送 Content-Encoding 头。响应由前置反代统一压缩、或基准测试
    /// 要求响应保持未压缩（如 TFB v2 契约）时使用。
    pub fn set_disable_compress(&mut self, disable: bool) {
        self.disable_compress = disable;
    }

    pub fn use_location_route(
        &mut self,
        url_path: impl Into<String>,
        loc_path: impl Into<String>,
        allow_symlink_escape: bool,
    ) {
        let (url_path, loc_path) = (url_path.into(), loc_path.into());
        self.items.push(PipeContextItem::LocationRoute((
            url_path,
            loc_path,
            allow_symlink_escape,
        )));
    }

    pub fn use_embedded_route(
        &mut self,
        url_path: impl Into<String>,
        assets: HashMap<String, Cow<'static, [u8]>>,
    ) {
        let mut ret = HashMap::with_capacity(16);
        let url_path = {
            let mut url_path: String = url_path.into();
            if url_path.ends_with('/') {
                url_path.pop();
            }
            url_path
        };
        for (key, value) in assets.into_iter() {
            ret.insert(format!("{url_path}/{key}"), value);
        }
        self.items.push(PipeContextItem::EmbeddedRoute(ret));
    }

    /// zstd 内嵌静态资源路由（feature `embed-zstd`）：与
    /// [`Self::use_embedded_route`] 同语义，资源以构建期压缩形态持有，
    /// 请求命中才解压（`embed_dir_zstd!` 产物经 `load_embed_zstd` 装配）。
    #[cfg(feature = "embed-zstd")]
    pub fn use_embedded_route_zstd(&mut self, url_path: impl Into<String>, assets: crate::EmbeddedZstdMap) {
        let mut ret = crate::EmbeddedZstdMap::with_capacity(16);
        let url_path = {
            let mut url_path: String = url_path.into();
            if url_path.ends_with('/') {
                url_path.pop();
            }
            url_path
        };
        for (key, value) in assets.into_iter() {
            ret.insert(format!("{url_path}/{key}"), value);
        }
        self.items.push(PipeContextItem::EmbeddedRouteZstd(ret));
    }

    pub fn use_custom<F, Fut>(&mut self, callback: F)
    where
        F: Fn(&mut HttpRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<HttpResponse>> + Send + 'static,
    {
        self.items
            .push(PipeContextItem::Custom(CustomHandler::Async(Arc::new(
                move |req| {
                    let fut = callback(req);
                    Box::pin(fut)
                },
            ))));
    }

    pub fn use_custom_sync<F>(&mut self, callback: F)
    where
        F: Fn(&mut HttpRequest) -> Option<HttpResponse> + Send + Sync + 'static,
    {
        self.items
            .push(PipeContextItem::Custom(CustomHandler::Sync(Arc::new(
                callback,
            ))));
    }

    /// 注册 CONNECT 隧道处理器（正向代理语义，详见
    /// [`PipeContextItem::ConnectTunnel`]）。CONNECT 请求行目标是
    /// authority 形态（`host:port`，解析层存于 `req.url_path`），回调内
    /// 对放行的目标调用
    /// [`HttpRequest::connect_tunnel_to`](crate::HttpRequest::connect_tunnel_to)
    /// （一键接管 + 连目标 + 双向泵），或 [`HttpRequest::upgrade_tunnel`]
    /// 自行泵流；拒绝的请求返回 None 回落下一个处理器（耗尽后 501）。
    ///
    /// ```rust,ignore
    /// server.configure(|ctx| {
    ///     ctx.use_connect_tunnel(|req| async move {
    ///         let authority = req.url_path.to_string(); // host:port
    ///         if authority.ends_with(":443") {          // 仅放行 443
    ///             let _ = req.connect_tunnel_to(&authority).await;
    ///         }
    ///         None
    ///     });
    /// });
    /// ```
    pub fn use_connect_tunnel<F>(&mut self, callback: F)
    where
        F: for<'a> Fn(
                &'a mut HttpRequest,
            )
                -> std::pin::Pin<Box<dyn Future<Output = Option<HttpResponse>> + Send + 'a>>
            + Send
            + Sync
            + 'static,
    {
        self.items
            .push(PipeContextItem::ConnectTunnel(CustomHandler::Async(Arc::new(
                callback,
            ))));
    }

    pub fn use_custom_async<F>(&mut self, callback: F)
    where
        F: for<'a> Fn(
                &'a mut HttpRequest,
            )
                -> Pin<Box<dyn Future<Output = Option<HttpResponse>> + Send + 'a>>
            + Send
            + Sync
            + 'static,
    {
        self.items
            .push(PipeContextItem::Custom(CustomHandler::Async(Arc::new(
                callback,
            ))));
    }

    /// 添加全局预处理函数
    ///
    /// 预处理函数在所有路由处理之前执行，可以用于认证检查、日志记录等。
    /// 如果返回 `Some(response)`，则直接返回该响应，跳过后续所有处理。
    ///
    /// # 参数
    /// * `handler` - 通过 `#[potato::preprocess]` 宏标注的预处理函数
    ///
    /// # 示例
    /// ```rust,ignore
    /// #[potato::preprocess]
    /// async fn my_preprocess(req: &mut HttpRequest) -> Option<HttpResponse> {
    ///     // 预处理逻辑
    ///     None
    /// }
    ///
    /// server.configure(|ctx| {
    ///     ctx.use_preprocess(my_preprocess);
    ///     ctx.use_handlers();
    /// });
    /// ```
    pub fn use_preprocess(&mut self, handler: GlobalPreprocessHandler) {
        self.items.push(PipeContextItem::Preprocess(handler));
    }

    /// 添加全局后处理函数
    ///
    /// 后处理函数在 handler 生成响应后执行，可以修改响应内容（如添加响应头）。
    ///
    /// # 参数
    /// * `handler` - 通过 `#[potato::postprocess]` 宏标注的后处理函数
    ///
    /// # 示例
    /// ```rust,ignore
    /// #[potato::postprocess]
    /// async fn my_postprocess(req: &mut HttpRequest, res: &mut HttpResponse) {
    ///     res.add_header("X-Custom".into(), "value".into());
    /// }
    ///
    /// server.configure(|ctx| {
    ///     ctx.use_postprocess(my_postprocess);
    ///     ctx.use_handlers();
    /// });
    /// ```
    pub fn use_postprocess(&mut self, handler: GlobalPostprocessHandler) {
        self.items.push(PipeContextItem::Postprocess(handler));
    }

    /// Enables CORS handling for all HTTP responses and preflight requests.
    pub fn use_cors(&mut self, config: CorsConfig) {
        self.items.push(PipeContextItem::Cors(config));
    }

    /// 启用静态 103 Early Hints（RFC 8297，h1 专用）：对每个 HTTP/1.1
    /// GET/HEAD 请求在分发前直写一个 `103 Early Hints` 中间响应，`links`
    /// 为 Link 头值列表（如 `"</style.css>; rel=preload; as=style"`）。
    /// 浏览器据此提前加载关键资源，后端 handler 的耗时不再阻塞资源发现。
    ///
    /// 形态为全 server 静态注入（注册时预构建字节、请求期零分配直写），
    /// 不做按路由区分；仅需对部分路由生效时，请把不同 103 集合的流量
    /// 拆到不同 server 实例。h2/h3 上 103 不可用（h2 crate 无 interim
    /// 发送面），仅 h1 连接循环注入。
    pub fn use_early_hints(&mut self, links: &[&str]) {
        let mut buf = Vec::with_capacity(48 + links.iter().map(|l| l.len() + 10).sum::<usize>());
        buf.extend_from_slice(b"HTTP/1.1 103 Early Hints\r\n");
        for link in links {
            buf.extend_from_slice(b"Link: ");
            buf.extend_from_slice(link.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        buf.extend_from_slice(b"\r\n");
        self.early_hint_bytes = Some(buf);
    }

    /// 挂载 Prometheus 文本格式指标端点（feature `metrics`）：GET
    /// `{path}` 精确命中时返回 `registry.render()`（Content-Type
    /// `text/plain; version=0.0.4`）。registry 由调用方持有并预先注册
    /// 指标家族（[`potato::metrics::Registry`]）。
    #[cfg(feature = "metrics")]
    pub fn use_metrics(&mut self, path: impl Into<String>, registry: crate::metrics::Registry) {
        let path = path.into();
        let registry = std::sync::Arc::new(registry);
        self.use_custom_async(move |req| {
            let registry = std::sync::Arc::clone(&registry);
            let path = path.clone();
            Box::pin(async move {
                if req.url_path == path {
                    let mut res = potato::HttpResponse::text(registry.render());
                    res.add_header(
                        "Content-Type".into(),
                        "text/plain; version=0.0.4".into(),
                    );
                    Some(res)
                } else {
                    None
                }
            })
        });
    }

    /// 挂载 JSON-RPC 2.0 通用服务端（feature `jsonrpc`）：请求路径精确
    /// 命中挂载路径时交 [`potato::jsonrpc::JsonRpcServer::handle_request`]
    /// 处理（None 回落普通管线）。`path` 为挂载路径，覆盖 server 构造时
    /// 的默认挂载（后写覆盖先写），自动归一化。HRTB 形态同
    /// [`Self::use_mcp`]。
    #[cfg(feature = "jsonrpc")]
    pub fn use_jsonrpc(
        &mut self,
        path: impl Into<String>,
        server: std::sync::Arc<crate::jsonrpc::JsonRpcServer>,
    ) {
        server.set_mount_path(path);
        self.use_custom_async(move |req| {
            let server = std::sync::Arc::clone(&server);
            Box::pin(async move { server.handle_request(req).await })
        });
    }

    /// 挂载 WebFinger（RFC 7033）发现端点（feature `webfinger`）：请求
    /// 路径精确命中 `/.well-known/webfinger` 时交
    /// [`potato::webfinger::WebfingerServer::handle_request`] 处理（None
    /// 回落普通管线）。HRTB 形态同 [`Self::use_mcp`]。
    #[cfg(feature = "webfinger")]
    pub fn use_webfinger(&mut self, server: std::sync::Arc<crate::webfinger::WebfingerServer>) {
        self.use_custom_async(move |req| {
            let server = std::sync::Arc::clone(&server);
            Box::pin(async move { server.handle_request(req).await })
        });
    }

    /// 挂载 MCP Streamable HTTP 服务器（feature `mcp`）：请求路径精确命中
    /// 挂载路径时交 [`potato::mcp::McpServer::handle_request`] 处理（None
    /// 回落普通管线）。`path` 为挂载路径，覆盖 server 构造时的默认挂载
    /// （后写覆盖先写），自动归一化。worker 侧实测：`use_custom` 的
    /// Future 带 'static 约束与借用 req 的 async fn 不兼容，这里走 HRTB
    /// 形态的 [`Self::use_custom_async`]。
    #[cfg(feature = "mcp")]
    pub fn use_mcp(
        &mut self,
        path: impl Into<String>,
        server: std::sync::Arc<crate::mcp::McpServer>,
    ) {
        server.set_mount_path(path);
        self.use_custom_async(move |req| {
            let server = std::sync::Arc::clone(&server);
            Box::pin(async move { server.handle_request(req).await })
        });
    }

    /// 挂载 A2A（Agent-to-Agent）服务器（feature `a2a`）：请求路径命中
    /// 挂载路径或其 `.well-known/agent-card.json` 发现路径时交
    /// [`potato::a2a::A2aServer::handle_request`] 处理（None 回落普通
    /// 管线）。`path` 为挂载路径，覆盖 server 构造时的默认挂载（后写覆盖
    /// 先写），自动归一化。与 [`Self::use_mcp`] 同款 HRTB 形态（Future
    /// 借用 req，不能走带 'static 约束的 [`Self::use_custom`]）。
    #[cfg(feature = "a2a")]
    pub fn use_a2a(
        &mut self,
        path: impl Into<String>,
        server: std::sync::Arc<crate::a2a::A2aServer>,
    ) {
        server.set_mount_path(path);
        self.use_custom_async(move |req| {
            let server = std::sync::Arc::clone(&server);
            Box::pin(async move { server.handle_request(req).await })
        });
    }

    /// 挂载 Mercure hub（feature `mercure`）：SSE 订阅/发布端点，路径
    /// 精确命中挂载路径时交 [`potato::mercure::MercureHub::handle_request`]
    /// 处理（None 回落普通管线）。`path` 为挂载路径，覆盖 hub 构造时的
    /// 默认挂载（后写覆盖先写），自动归一化。HRTB 形态同
    /// [`Self::use_mcp`]。
    #[cfg(feature = "mercure")]
    pub fn use_mercure(
        &mut self,
        path: impl Into<String>,
        hub: std::sync::Arc<crate::mercure::MercureHub>,
    ) {
        hub.set_mount_path(path);
        self.use_custom_async(move |req| {
            let hub = std::sync::Arc::clone(&hub);
            Box::pin(async move { hub.handle_request(req).await })
        });
    }

    /// 挂载 tus 断点续传服务器（feature `tus`）：路径精确命中挂载路径时
    /// 交 [`potato::tus::TusServer::handle_request`] 处理（None 回落普通
    /// 管线）。`path` 为挂载路径，覆盖 server 构造时的默认挂载（后写覆盖
    /// 先写），自动归一化（POST 响应的 `Location` 头一并生效）。HRTB
    /// 形态同 [`Self::use_mcp`]。
    #[cfg(feature = "tus")]
    pub fn use_tus<S: crate::tus::TusStorage + Send + Sync + 'static>(
        &mut self,
        path: impl Into<String>,
        server: std::sync::Arc<crate::tus::TusServer<S>>,
    ) {
        server.set_mount_path(path);
        self.use_custom_async(move |req| {
            let server = std::sync::Arc::clone(&server);
            Box::pin(async move { server.handle_request(req).await })
        });
    }

    /// 注册虚拟主机路由：请求 `Host` 头（去端口后）匹配 `pattern` 时整条
    /// 改由 `configure` 构建的内层管线处理（可注册 use_custom/
    /// use_location_route 等全部管线项；`use_handlers` 收编的宏路由是
    /// 进程级全局表，宏路由不做 vhost 隔离）。
    ///
    /// pattern 形态：精确 host（`api.example.com`）或单层通配前缀
    /// （`*.example.com`，匹配 `a.example.com` 不匹配 `a.b.example.com`）。
    /// 内层上下文再注册 vhost 不生效（只递归一层）。
    pub fn use_vhost(
        &mut self,
        pattern: impl Into<String>,
        configure: impl FnOnce(&mut PipeContext),
    ) {
        let mut inner = PipeContext::empty();
        configure(&mut inner);
        self.vhosts.push((pattern.into(), Arc::new(inner)));
    }

    /// vhost 匹配：host 已去端口；`*.x` 单层通配只吃一层标签。
    fn vhost_matches(pattern: &str, host: &str) -> bool {
        if let Some(suffix) = pattern.strip_prefix("*.") {
            return host
                .strip_suffix(suffix)
                .and_then(|head| head.strip_suffix('.'))
                .is_some_and(|label| !label.is_empty() && !label.contains('.'));
        }
        pattern.eq_ignore_ascii_case(host)
    }

    /// 剥 Host 头端口（IPv4/域名形态；IPv6 字面量原样返回，vhost 匹配
    /// 场景以域名为主，不作 IPv6 展开处理）。
    fn vhost_host_key(host: &str) -> &str {
        match host.rsplit_once(':') {
            Some((h, port)) if !h.contains(':') && !port.is_empty() && port.parse::<u16>().is_ok() => h,
            _ => host,
        }
    }

    /// 添加请求体大小限制中间件
    ///
    /// # 参数
    /// * `max_header_bytes` - Header 总大小限制 (字节)
    /// * `max_body_bytes` - Body 总大小限制 (字节)
    ///
    /// # 示例
    /// ```rust,no_run
    /// let mut server = potato::HttpServer::new("127.0.0.1:8080");
    /// server.configure(|ctx| {
    ///     ctx.use_limit_size(1024 * 1024, 50 * 1024 * 1024); // 1MB header, 50MB body
    ///     ctx.use_handlers();
    /// });
    /// ```
    pub fn use_limit_size(&mut self, max_header_bytes: usize, max_body_bytes: usize) {
        self.items.push(PipeContextItem::LimitSize(
            max_header_bytes.max(1),
            max_body_bytes.max(1),
        ));
    }

    /// 添加传输速率限制中间件
    ///
    /// # 参数
    /// * `inbound_rate_bits_per_sec` - 入站最大传输速率（bits/sec），接收请求数据的速率限制
    /// * `outbound_rate_bits_per_sec` - 出站最大传输速率（bits/sec），发送响应数据的速率限制
    ///
    /// # Panics
    ///
    /// Panics if either rate limit is zero. Use `try_use_transfer_limit` for a non-panicking version.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// let mut server = potato::HttpServer::new("127.0.0.1:8080");
    /// server.configure(|ctx| {
    ///     ctx.use_transfer_limit(10_000_000, 20_000_000); // 入站 10 Mbps，出站 20 Mbps
    ///     ctx.use_handlers();
    /// });
    /// ```
    pub fn use_transfer_limit(
        &mut self,
        inbound_rate_bits_per_sec: u64,
        outbound_rate_bits_per_sec: u64,
    ) {
        // 校验与入队逻辑与 try_ 版共用；失败即 panic（文档承诺的语义）
        if let Err(msg) =
            self.try_use_transfer_limit(inbound_rate_bits_per_sec, outbound_rate_bits_per_sec)
        {
            panic!("{msg}");
        }
    }

    /// Sets transfer rate limits for inbound and outbound traffic with error handling.
    ///
    /// # Returns
    ///
    /// Returns an error if either rate limit is zero.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// let mut server = potato::HttpServer::new("127.0.0.1:8080");
    /// server.configure(|ctx| {
    ///     if let Err(e) = ctx.try_use_transfer_limit(10_000_000, 20_000_000) {
    ///         eprintln!("Failed to set transfer limit: {}", e);
    ///     }
    ///     ctx.use_handlers();
    /// });
    /// ```
    pub fn try_use_transfer_limit(
        &mut self,
        inbound_rate_bits_per_sec: u64,
        outbound_rate_bits_per_sec: u64,
    ) -> Result<(), String> {
        if inbound_rate_bits_per_sec == 0 {
            return Err("Inbound transfer rate limit must be greater than 0".to_string());
        }
        if outbound_rate_bits_per_sec == 0 {
            return Err("Outbound transfer rate limit must be greater than 0".to_string());
        }
        self.items.push(PipeContextItem::TransferRate(
            inbound_rate_bits_per_sec,
            outbound_rate_bits_per_sec,
        ));
        Ok(())
    }

    pub fn use_reverse_proxy(
        &mut self,
        url_path: impl Into<String>,
        proxy_url: impl Into<String>,
        modify_content: bool,
    ) {
        self.items.push(PipeContextItem::ReverseProxy(
            url_path.into(),
            proxy_url.into(),
            modify_content,
        ));
    }

    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    /// Expose a jemalloc heap profile endpoint. **Security note:** the profile
    /// reveals process memory layout — protect the route with `use_preprocess`
    /// authentication and avoid enabling it on production instances exposed
    /// to the public internet.
    pub fn use_jemalloc(&mut self, url_path: impl Into<String>) {
        self.items.push(PipeContextItem::Jemalloc(url_path.into()));
    }

    #[cfg(feature = "openapi")]
    fn openapi_index_json() -> String {
        use crate::utils::number::HttpCodeExt;
        let mut any_use_auth = false;
        static AUTHOR_REGEX: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"([[:word:]]+)\s*<([^>]+)>"));
        let contact = {
            match AUTHOR_REGEX
                .as_ref()
                .ok()
                .and_then(|re| re.captures(env!("CARGO_PKG_AUTHORS")))
            {
                Some(caps) => {
                    let name = caps.get(1).map_or("", |m| m.as_str());
                    let email = caps.get(2).map_or("", |m| m.as_str());
                    serde_json::json!({ "name": name, "email": email })
                }
                None => serde_json::json!({}),
            }
        };
        let (tags, paths) = {
            let mut tags = HashMap::with_capacity(16);
            let mut paths = std::collections::HashMap::with_capacity(16);
            for flag in inventory::iter::<RequestHandlerFlag> {
                if !flag.doc.show {
                    continue;
                }
                let mut response_http_codes = vec![200, 500];
                let mut root_cur_path = serde_json::json!({
                    "summary": flag.doc.summary,
                    "description": flag.doc.desp,
                });
                let otag = {
                    // 优先使用 flag.doc.tag（controller 名称）
                    if !flag.doc.tag.is_empty() {
                        Some(flag.doc.tag.to_string())
                    } else {
                        // 回退：基于路径推导
                        let mut otag = None;
                        if let Some(idx) = flag.path.rfind('/') {
                            if idx > 0 {
                                otag = Some(flag.path[1..idx].replace('/', "_"));
                            }
                        }
                        otag
                    }
                };
                if let Some(tag) = otag {
                    tags.insert(tag.clone(), "");
                    root_cur_path["tags"] = serde_json::json!([tag]);
                };
                let arg_pairs = {
                    let mut arg_pairs = vec![];
                    if let Ok(args) = serde_json::from_str::<serde_json::Value>(flag.doc.args) {
                        if let Some(args) = args.as_array() {
                            for arg in args.iter() {
                                let arg_name = arg["name"].as_str().unwrap_or("");
                                let arg_required = arg["required"].as_bool().unwrap_or(true);
                                let arg_in = arg["in"].as_str().unwrap_or("");
                                let arg_type = {
                                    let arg_type = arg["type"].as_str().unwrap_or("");
                                    match arg_type.starts_with('i') || arg_type.starts_with('u') {
                                        true => "number",
                                        false if arg_type == "PostFile" => "file",
                                        false => "string",
                                    }
                                };
                                arg_pairs.push((
                                    arg_name.to_string(),
                                    arg_type.to_string(),
                                    arg_required,
                                    arg_in.to_string(),
                                ));
                            }
                        }
                    }
                    arg_pairs
                };
                {
                    // 路径参数（in=path）所有方法都渲染为 parameters，不进 query/requestBody
                    let mut parameters = vec![];
                    for (arg_name, arg_type, _arg_required, arg_in) in arg_pairs.iter() {
                        if arg_in == "path" {
                            parameters.push(serde_json::json!({
                                "name": arg_name,
                                "in": "path",
                                "description": "",
                                "required": true,
                                "schema": { "type": arg_type },
                            }));
                        }
                    }
                    if !parameters.is_empty() {
                        root_cur_path["parameters"] = serde_json::Value::Array(parameters);
                    }
                }
                let body_arg_pairs: Vec<_> = arg_pairs
                    .iter()
                    .filter(|(.., arg_in)| arg_in != "path")
                    .collect();
                if !body_arg_pairs.is_empty() {
                    if flag.method == HttpMethod::GET {
                        let mut parameters = vec![];
                        for (arg_name, arg_type, arg_required, _arg_in) in body_arg_pairs.iter() {
                            parameters.push(serde_json::json!({
                                "name": arg_name,
                                "in": "query",
                                "description": "",
                                "required": arg_required,
                                "schema": { "type": arg_type },
                            }));
                        }
                        if !parameters.is_empty() {
                            match root_cur_path.get_mut("parameters") {
                                Some(existing) => {
                                    if let Some(arr) = existing.as_array_mut() {
                                        arr.extend(parameters);
                                    }
                                }
                                None => {
                                    root_cur_path["parameters"] =
                                        serde_json::Value::Array(parameters)
                                }
                            }
                        }
                    } else {
                        let mut properties = serde_json::json!({});
                        let mut required = vec![];
                        for (arg_name, arg_type, arg_required, _arg_in) in body_arg_pairs.iter() {
                            properties[arg_name] = match arg_type == "file" {
                                true => {
                                    serde_json::json!({ "type": "string", "format": "binary" })
                                }
                                false => serde_json::json!({ "type": arg_type }),
                            };
                            if *arg_required {
                                required.push(arg_name);
                            }
                        }
                        // TODO add file
                        root_cur_path["requestBody"]["content"] = serde_json::json!({
                            "multipart/form-data": {
                                "schema": {
                                    "type": "object",
                                    "properties": properties,
                                    "required": required
                                }
                            }
                        });
                    }
                }
                if flag.doc.auth {
                    root_cur_path["security"] = serde_json::json!([{ "bearerAuth": [] }]);
                    response_http_codes = vec![200u16, 401, 500];
                    any_use_auth = true;
                }
                for http_code in response_http_codes.into_iter() {
                    let http_code_str = http_code.to_string();
                    root_cur_path["responses"][http_code_str]["description"] =
                        http_code.http_code_to_desp().into();
                }
                paths
                    .entry(flag.path)
                    .or_insert_with(|| HashMap::with_capacity(16))
                    .insert(flag.method.to_string().to_lowercase(), root_cur_path);
            }
            let mut tags: Vec<_> = tags.into_iter().collect::<Vec<_>>();
            tags.sort_by(|a, b| a.0.cmp(&b.0));
            let tags: Vec<_> = tags
                .into_iter()
                .map(|(k, v)| serde_json::json!({"name": k, "description": v}))
                .collect();
            (tags, paths)
        };
        let mut root = serde_json::json!({
            "openapi": "3.1.0",
            "info": {
                "title": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
                "description": env!("CARGO_PKG_DESCRIPTION"),
                "contact": contact,
            },
            "paths": paths,
            "tags": tags,
        });
        if any_use_auth {
            root["components"]["securitySchemes"]["bearerAuth"] = serde_json::json!({
                "description": "Bearer token using a JWT",
                "type": "http",
                "scheme": "Bearer",
                "bearerFormat": "JWT",
            });
        }
        serde_json::to_string(&root).unwrap_or("{}".to_string())
    }

    #[cfg(feature = "openapi")]
    /// Mount the OpenAPI document and Swagger UI. **Security note:** the
    /// generated document discloses every route and its parameters; guard it
    /// with `use_preprocess` authentication on production deployments.
    pub fn use_openapi(&mut self, url_path: impl Into<String>) {
        #[derive(rust_embed::Embed)]
        #[folder = "swagger_res"]
        struct DocAsset;

        let mut ret = HashMap::with_capacity(16);
        let url_path = {
            let mut url_path: String = url_path.into();
            if !url_path.ends_with('/') {
                url_path.push('/');
            }
            url_path
        };
        ret.insert(format!("{url_path}index.json"), {
            let bytes = Self::openapi_index_json().into_bytes();
            let static_bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
            Cow::Borrowed(static_bytes)
        });
        for name in DocAsset::iter() {
            if name == "swagger-initializer.js" {
                ret.insert(
                    format!("{url_path}{name}"),
                    Cow::Borrowed(
                        r#"window.onload = function() {
  window.ui = SwaggerUIBundle({
    url: "index.json",
    dom_id: '#swagger-ui',
    deepLinking: true,
    presets: [ SwaggerUIBundle.presets.apis, SwaggerUIStandalonePreset ],
    plugins: [ SwaggerUIBundle.plugins.DownloadUrl ],
    layout: "StandaloneLayout"
  });
};"#
                        .as_bytes(),
                    ),
                );
            } else if let Some(file) = DocAsset::get(&name) {
                if name.ends_with("index.htm") || name.ends_with("index.html") {
                    if let Some(path) = std::path::Path::new(&format!("{url_path}{name}")).parent()
                    {
                        if let Some(path) = path.to_str() {
                            let mut path = path.to_string();
                            if !path.ends_with('/') {
                                path.push('/');
                            }
                            ret.insert(path, file.data.clone());
                        }
                    }
                }
                ret.insert(format!("{url_path}{name}"), file.data);
            }
        }
        self.items.push(PipeContextItem::EmbeddedRoute(ret));
    }

    /// 挂载 WebDAV（本地文件系统后端）。`url_path` 为 URL 前缀，
    /// `local_path` 为落盘根目录。
    ///
    /// 启用 `caldav`/`carddav` feature 后，`/calendars/`、`/addressbooks/`
    /// 前缀下的集合分别按日历/通讯录集合语义工作（MKCALENDAR/
    /// MKADDRESSBOOK/REPORT 可用）。注意：memfs 后端会自动创建这两个
    /// 根目录，localfs 不会——需先在 `local_path` 下手工建好 `calendars/`
    /// 与 `addressbooks/` 目录，否则建集合因父目录缺失回 409。
    #[cfg(feature = "webdav")]
    pub fn use_webdav_localfs(
        &mut self,
        url_path: impl Into<String>,
        local_path: impl Into<String>,
    ) {
        let dav_server = dav_server::DavHandler::builder()
            .filesystem(dav_server::localfs::LocalFs::new(
                local_path.into(),
                true,
                false,
                false,
            ))
            .locksystem(dav_server::fakels::FakeLs::new())
            .build_handler();
        self.items
            .push(PipeContextItem::Webdav((url_path.into(), dav_server)));
    }

    /// 挂载 WebDAV（内存文件系统后端）
    #[cfg(feature = "webdav")]
    pub fn use_webdav_memfs(&mut self, url_path: impl Into<String>) {
        let dav_server = dav_server::DavHandler::builder()
            .filesystem(dav_server::memfs::MemFs::new())
            .locksystem(dav_server::fakels::FakeLs::new())
            .build_handler();
        self.items
            .push(PipeContextItem::Webdav((url_path.into(), dav_server)));
    }

    #[cfg(feature = "webtransport")]
    pub fn use_webtransport<F, Fut>(&mut self, url_path: impl Into<String>, handler: F)
    where
        F: Fn(WebTransportSession) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.items.push(PipeContextItem::WebTransport((
            url_path.into(),
            Arc::new(Box::new(move |session| Box::pin(handler(session)))),
        )));
    }

    /// 注册 CONNECT-UDP 会话处理器（RFC 9298 MASQUE）。URL 路径前缀匹配
    /// 语义与 [`Self::use_webtransport`] 一致；h3 承载（`:protocol` 扩展
    /// CONNECT + HTTP 数据报）与 h1/h2 承载（capsule 隧道，h1 为 CONNECT +
    /// well-known 目标路径，h2 为扩展 CONNECT + DATAGRAM capsule）三传输
    /// 共用同一注册表与会话类型。会话目标地址解析自请求 `:path` 的
    /// well-known 模板（兼容旧 draft 的 `:authority` 形态）。代理场景典型
    /// 用法：
    /// `ctx.use_connect_udp("/.well-known/masque/udp", |s| async move { let _ = s.pump_to_udp().await; });`
    #[cfg(feature = "masque")]
    pub fn use_connect_udp<F, Fut>(&mut self, url_path: impl Into<String>, handler: F)
    where
        F: Fn(ConnectUdpSession) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.items.push(PipeContextItem::ConnectUdp((
            url_path.into(),
            Arc::new(Box::new(move |session| Box::pin(handler(session)))),
        )));
    }

    /// 注册 CONNECT-IP 会话处理器（RFC 9486 MASQUE，IP 层代理）。URL 路径
    /// 前缀匹配语义同 [`Self::use_connect_udp`]；h2 承载（扩展 CONNECT +
    /// DATAGRAM capsule）与 h1 承载（CONNECT + `/.well-known/masque/ip`）
    /// 本期可用，h3 承载受上游 h3 crate `:protocol` 白名单限制待放行。
    /// 载荷为 IP 包（Context ID 0），地址/路由协商经控制 capsule
    /// （ADDRESS_ASSIGN / ADDRESS_REQUEST / ROUTE_ADVERTISEMENT，编解码
    /// 助手见 [`crate::utils::capsule`]）；TUN 设备对接由 handler 承担。
    #[cfg(feature = "masque")]
    pub fn use_connect_ip<F, Fut>(&mut self, url_path: impl Into<String>, handler: F)
    where
        F: Fn(ConnectIpSession) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.items.push(PipeContextItem::ConnectIp((
            url_path.into(),
            Arc::new(Box::new(move |session| Box::pin(handler(session)))),
        )));
    }

    /// 注册 WebRTC WebSocket 信令管线项（feature `webrtc`），返回
    /// builder 链式配置。信令路径默认 "/ws"，可经
    /// [`crate::webrtc::WebRTCBuilder::ws_path`] 覆盖；finish 时路径随
    /// 管线项存储，分发按该路径精确匹配（GET）。
    #[cfg(feature = "webrtc")]
    pub fn use_webrtc(&mut self) -> crate::webrtc::WebRTCBuilder<'_> {
        crate::webrtc::WebRTCBuilder::new(self)
    }

    #[cfg(feature = "webrtc")]
    pub(crate) fn add_webrtc(
        &mut self,
        ws_path: String,
        handler: Arc<crate::webrtc::WebRtcSignalingHandler>,
    ) {
        self.items.push(PipeContextItem::WebRTC((ws_path, handler)));
    }

    /// 注册流媒体管理 API 端点（feature `media`）：`GET {path}/list` 返回
    /// 流列表 JSON（path/发布者/轨道/观看数/统计）、`POST {path}/kick` 踢流
    /// （body JSON `{"path":"app/stream","scope":"publisher"|"viewers"}`）。
    /// 挂载 path 在此处指定（红线二）；控制面鉴权不在本方法内置，复用全局
    /// `use_preprocess` 钩子按需拦截。
    #[cfg(feature = "media")]
    pub fn use_media_api(&mut self, url_path: impl Into<String>) {
        let handler = crate::media::MediaApiHandler::new(url_path);
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 挂载隧道（feature `tunnel`）：`{path}` 为 agent 连入端点（WS 升级
    /// 与 token 校验），`builder` 里声明的每条 `route(token, prefix)` 把持有
    /// 该 token 的 agent 服务暴露在 `{prefix}` 前缀下（外部请求按前缀路由
    /// 到对应 agent，保持原始路径转发）。
    ///
    /// # Panics
    ///
    /// 管线已注册 [`Self::use_transfer_limit`] 时 panic：隧道转发流不支持
    /// 限速（吞吐在 agent 与 hub 之间的单条 WS 连接上复用，按流限速语义
    /// 无法成立），文案保持 "rate-limited stream does not support tunnel
    /// relay"。限速后注册（`use_tunnel` 之前未挂限速）由转发臂运行期兜底
    /// 回 500，同文案。
    #[cfg(feature = "tunnel")]
    pub fn use_tunnel(
        &mut self,
        path: impl Into<String>,
        build: impl FnOnce(&mut crate::tunnel::TunnelRoutes),
    ) {
        if self
            .items
            .iter()
            .any(|item| matches!(item, PipeContextItem::TransferRate(_, _)))
        {
            panic!(
                "use_tunnel conflicts with use_transfer_limit: rate-limited stream does not \
                 support tunnel relay"
            );
        }
        let registry = crate::tunnel::build_tunnel_registry(build);
        let prefixes = registry.declared_prefixes();
        self.items.push(PipeContextItem::TunnelAgentEndpoint(
            path.into(),
            Arc::clone(&registry),
        ));
        self.items.push(PipeContextItem::TunnelForward(prefixes, registry));
    }

    /// 注册 WHIP 推流端点（feature `media` + `webrtc`，总线形态）：
    /// `POST {path}/{app}/{stream}` 携 SDP offer 建 WebRTC 上行，RTP 解包
    /// 注入进程媒体总线（鉴权走流级 publish_auth 钩子，AuthReject 原样
    /// 透出 403/410）；`DELETE {path}/{app}/{stream}/{session_id}` 结束
    /// 会话。挂载 path 在此处指定（红线二）；URL query 参数透传给钩子。
    #[cfg(all(feature = "media", feature = "webrtc"))]
    pub fn use_whip(&mut self, url_path: impl Into<String>) {
        let handler = crate::webrtc::WhipWhepHandler::with_hub(url_path, true);
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 注册 WHEP 拉流端点（feature `media` + `webrtc`，总线形态）：
    /// `POST {path}/{app}/{stream}` 携 SDP offer 建 WebRTC 下行（总线包
    /// 打包 RTP 推送；无可传编码时按产品口径回 415——AAC 不转码，提示
    /// 走 HTTP-FLV/HLS）。其余鉴权与路径语义同 [`Self::use_whip`]。
    #[cfg(all(feature = "media", feature = "webrtc"))]
    pub fn use_whep(&mut self, url_path: impl Into<String>) {
        let handler = crate::webrtc::WhipWhepHandler::with_hub(url_path, false);
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 注册 WHIP 推流端点（feature `media` + `webrtc`，room 形态 legacy）：
    /// `POST {path}` 携 SDP offer 建推流会话、`DELETE {path}/{session_id}`
    /// 销毁，推拉流经进程级单例房间（[`crate::webrtc`] 模块文档的 room
    /// 形态口径，含 VP8 转发）与 WebSocket 信令 SFU 衔接。挂载 path 在
    /// 此处指定（覆盖处理器默认 `/whip`）；其余语义同 [`Self::use_whip`]。
    /// 新部署建议用 hub 形态（[`Self::use_whip`]）。
    #[cfg(all(feature = "media", feature = "webrtc"))]
    pub fn use_whip_room(&mut self, url_path: impl Into<String>) {
        let handler = crate::webrtc::WhipWhepHandler::with_mount(url_path, true);
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 注册 WHEP 拉流端点（feature `media` + `webrtc`，room 形态 legacy）：
    /// `POST {path}` 携 SDP offer 订阅房间内发布者、`DELETE
    /// {path}/{session_id}` 销毁。挂载 path 在此处指定（覆盖处理器默认
    /// `/whep`）；其余语义同 [`Self::use_whip_room`]。
    #[cfg(all(feature = "media", feature = "webrtc"))]
    pub fn use_whep_room(&mut self, url_path: impl Into<String>) {
        let handler = crate::webrtc::WhipWhepHandler::with_mount(url_path, false);
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 注册 DVR 点播端点（feature `vod`）：`GET {path}/list?path&start&end`
    /// 返回录像 timespans JSON、`GET {path}/get?path&start&duration` 输出
    /// fMP4 直进 `<video>`、`GET {path}/hls?session=...` 返回已完成录像的
    /// HLS-VOD playlist。录像本体由 [`crate::media::vod::Recorder`] 旁路
    /// 落盘，本端点只读 [`crate::media::vod::VodSource`] 目录。
    #[cfg(feature = "vod")]
    pub fn use_vod(
        &mut self,
        url_path: impl Into<String>,
        source: crate::media::vod::VodSource,
    ) {
        let handler = crate::media::vod::VodEndpointHandler::new(source, url_path);
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 注册 DVR 点播端点（feature `vod`，带可选鉴权钩子）：路由与响应
    /// 语义同 [`Self::use_vod`]；额外在方法与挂载路由判定后、业务处理前
    /// 过 `auth_hook`（形态照 [`crate::media::MediaHub::play_auth`] 异步
    /// 钩子，见 [`crate::media::vod::VodAuthHook`]：play 语义
    /// [`crate::media::MediaRequest`]、protocol Vod，`list`/`get` 的
    /// path 字段取请求 `path` query 参数，query 全量进 url_params），
    /// 拒绝按 AuthReject.status 原样透出（403 无效 / 410 过期）。
    #[cfg(feature = "vod")]
    pub fn use_vod_with_auth<F, Fut>(
        &mut self,
        url_path: impl Into<String>,
        source: crate::media::vod::VodSource,
        auth_hook: F,
    ) where
        F: Fn(crate::media::MediaRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), crate::media::AuthReject>> + Send + 'static,
    {
        let handler = crate::media::vod::VodEndpointHandler::with_auth(
            source,
            url_path,
            std::sync::Arc::new(move |mreq| Box::pin(auth_hook(mreq))),
        );
        self.use_custom_async(move |req| {
            let handler = std::sync::Arc::clone(&handler);
            Box::pin(async move { handler.handle_request(req).await })
        });
    }

    /// 注册 MoQ 会话端点（feature `moq`，实验，拍板⑥不进生产路径）：
    /// WebTransport 会话经自研最小子集（potato-to-potato 定位，draft
    /// 兼容性局限见 [`crate::media::moq`]）衔接进程媒体总线（协议 Moq）。
    /// 挂载 path 与 [`Self::use_webtransport`] 同语义；会话 URL query 不
    /// 透出（WebTransportSession 不携带请求头），总线钩子收到的
    /// url_params 为空，鉴权按流路径裁决。
    #[cfg(all(feature = "media", feature = "moq"))]
    pub fn use_moq(&mut self, url_path: impl Into<String>) {
        self.use_webtransport(url_path, move |session| async move {
            let _ = crate::media::moq::MoqSession::serve(session).await;
        });
    }

    pub async fn handle_request(
        self2: &PipeContext,
        req: &mut HttpRequest,
        skip: usize,
    ) -> HttpResponse {
        // vhost 路由：Host（去端口）命中内层管线即整条接管；命中后改由
        // 内层 ctx 走同一分发体（内层不再查自身 vhosts，天然防环），
        // 未命中任一 pattern 落回本层。不用 async 递归（自引用 future
        // 编译器无法证明 Send），拆成 vhost 解析 + dispatch_once 两段。
        if !self2.vhosts.is_empty() {
            if let Some(host) = req.get_header_host() {
                let host_key = Self::vhost_host_key(host);
                for (pattern, inner) in &self2.vhosts {
                    if Self::vhost_matches(pattern, host_key) {
                        return Self::dispatch_once(inner.as_ref(), req, skip).await;
                    }
                }
            }
        }
        Self::dispatch_once(self2, req, skip).await
    }

    /// 单层管线分发（CORS 预检 + 管线条目循环），vhost 命中后的内层
    /// 处理与本层回落共用。
    async fn dispatch_once(
        self2: &PipeContext,
        req: &mut HttpRequest,
        skip: usize,
    ) -> HttpResponse {
        // 无 CORS 配置时不做 Origin/Access-Control-Request-Method 头查找
        // （每请求两次哈希查找纯开销）；无配置时预检分支本无意义，
        // apply_cors_headers 也直接返回。
        let has_cors = self2.cors_config().is_some();
        let mut response = if has_cors
            && req.method == HttpMethod::OPTIONS
            && req.get_header("Origin").is_some()
            && req.get_header("Access-Control-Request-Method").is_some()
        {
            self2.cors_preflight(req).unwrap_or_else(|| {
                HttpResponse::text("CORS preflight rejected").with_status(403)
            })
        } else {
            Self::handle_request_inner(self2, req, skip).await
        };
        if has_cors {
            self2.apply_cors_headers(&mut response, req);
        }
        response
    }

    async fn handle_request_inner(
        self2: &PipeContext,
        req: &mut HttpRequest,
        skip: usize,
    ) -> HttpResponse {
        if req.method == HttpMethod::CONNECT {
            // CONNECT 隧道注册表：逐个尝试，处理器以 upgrade_tunnel 接管
            // 底层连接（req.stream 被取走）或返回响应都视为已处理；全部
            // 放弃才回落 501。接管形态下 h1 连接循环检查 req.stream.is_none()
            // 终止，不再向已升级的连接写任何 HTTP 响应。
            // （RFC 9298 §3.2 的 h1 CONNECT-UDP 不是 CONNECT 方法，走下方
            // ConnectUdp/ConnectIp 管线臂的 Upgrade 握手分发。）
            for item in &self2.items {
                if let PipeContextItem::ConnectTunnel(handler) = item {
                    let res = match handler {
                        CustomHandler::Sync(f) => f(req),
                        CustomHandler::Async(f) => f(req).await,
                    };
                    if req.stream.is_none() {
                        return HttpResponse::new();
                    }
                    if let Some(res) = res {
                        return res;
                    }
                }
            }
            return HttpResponse::text("CONNECT method is not implemented").with_status(501);
        }

        let postprocess_handlers = self2.items.as_slice();
        let has_postprocess = postprocess_handlers
            .iter()
            .any(|item| matches!(item, PipeContextItem::Postprocess(_)));

        macro_rules! maybe_execute_postprocess {
            ($response:expr) => {
                if has_postprocess {
                    execute_postprocess(&postprocess_handlers, req, &mut $response).await;
                }
            };
        }

        async fn execute_postprocess(
            handlers: &[PipeContextItem],
            req: &mut HttpRequest,
            res: &mut HttpResponse,
        ) {
            for handler in handlers {
                if let PipeContextItem::Postprocess(handler) = handler {
                    if let Err(e) = handler(req, res).await {
                        eprintln!("[Postprocess] Error: {}", e);
                    }
                }
            }
        }

        // HEAD→GET 回退公共执行体：以 GET 语义调用 handler、还原方法并清空
        // body（HEAD 只保留头），再走 postprocess 返回。精确表与动态路由两
        // 处回退共用。用嵌套 fn 而非闭包：&mut 参数需高阶生命周期，
        // 闭包 + async块 推断不出 HRTB。
        async fn run_get_fallback(
            handler_ref: HttpHandler,
            req: &mut HttpRequest,
            has_postprocess: bool,
            postprocess_handlers: &[PipeContextItem],
        ) -> HttpResponse {
            req.method = HttpMethod::GET;
            let mut res = match handler_ref {
                HttpHandler::Async(handler) => handler(req).await,
                HttpHandler::Sync(handler) => handler(req),
            };
            req.method = HttpMethod::HEAD;
            res.body = crate::HttpResponseBody::Data(vec![]);
            if has_postprocess {
                execute_postprocess(postprocess_handlers, req, &mut res).await;
            }
            res
        }

        for (_idx, item) in self2.items.iter().enumerate().skip(skip) {
            match item {
                PipeContextItem::Postprocess(_) => {
                    // Postprocess 已在函数开始时收集,在此跳过
                    continue;
                }
                // CONNECT 隧道在函数开头的 CONNECT 分支统一处理
                PipeContextItem::ConnectTunnel(_) => continue,
                PipeContextItem::Cors(_) => continue,
                PipeContextItem::Handlers => {
                    // 先查精确匹配表（静态路由热路径），未命中再按段匹配动态路由
                    let mut handler_ref = HANDLERS_FLAT
                        .get(&(&req.url_path[..], req.method))
                        .map(|p| p.handler);
                    if handler_ref.is_none() {
                        req.url_path_params.clear();
                        handler_ref = match_dynamic_handlers(
                            &req.url_path[..],
                            req.method,
                            &mut req.url_path_params,
                        )
                        .map(|p| p.handler);
                    }
                    if let Some(handler_ref) = handler_ref {
                        let mut res = match handler_ref {
                            HttpHandler::Async(handler) => handler(req).await,
                            HttpHandler::Sync(handler) => handler(req),
                        };
                        maybe_execute_postprocess!(res);
                        return res;
                    } else {
                        if req.method == HttpMethod::HEAD {
                            if let Some(get_handler_ref) = HANDLERS_FLAT
                                .get(&(&req.url_path[..], HttpMethod::GET))
                                .map(|p| p.handler)
                            {
                                return run_get_fallback(
                                    get_handler_ref,
                                    req,
                                    has_postprocess,
                                    postprocess_handlers,
                                )
                                .await;
                            }
                            // 动态路由 GET 回退（HEAD /user/1 -> GET /user/{id}）
                            req.url_path_params.clear();
                            if let Some(get_handler_ref) = match_dynamic_handlers(
                                &req.url_path[..],
                                HttpMethod::GET,
                                &mut req.url_path_params,
                            )
                            .map(|p| p.handler)
                            {
                                return run_get_fallback(
                                    get_handler_ref,
                                    req,
                                    has_postprocess,
                                    postprocess_handlers,
                                )
                                .await;
                            }

                            // If no GET fallback exists, continue the pipeline so
                            // other route handlers (static/custom/proxy) can answer HEAD.
                            continue;
                        } else if req.method == HttpMethod::OPTIONS {
                            let mut res2 = HttpResponse::html("");
                            let methods_str: Cow<'static, str> = {
                                let mut options: HashSet<_> =
                                    [HttpMethod::OPTIONS].into_iter().collect();
                                if req.target_form == HttpRequestTargetForm::Asterisk {
                                    options.extend(HANDLERS_FLAT.keys().map(|(_, method)| *method));
                                    if HANDLERS_FLAT
                                        .keys()
                                        .any(|(_, method)| *method == HttpMethod::GET)
                                    {
                                        options.insert(HttpMethod::HEAD);
                                    }
                                } else {
                                    if let Some(handlers) = HANDLERS.get(&req.url_path[..]) {
                                        options.extend(handlers.keys().copied());
                                    }
                                    // 动态路由按段匹配聚合 Allow 方法
                                    for method in match_dynamic_methods(&req.url_path[..]) {
                                        options.insert(method);
                                    }
                                    if options.contains(&HttpMethod::GET) {
                                        options.insert(HttpMethod::HEAD);
                                    }
                                }
                                options
                                    .into_iter()
                                    .map(|m| m.to_string())
                                    .collect::<Vec<_>>()
                                    .join(",")
                                    .into()
                            };

                            res2.add_header("Allow".into(), methods_str);
                            maybe_execute_postprocess!(res2);
                            return res2;
                        } else {
                            // #[git_clone]/#[git_push] 宏路由（feature `git`）：
                            // 通用精确/动态表未命中后按 git smart HTTP 请求
                            // 形态（模板前缀 + 末段 + service）分发；未命中
                            // 返回 None 继续管线。经 Handlers 管线项随
                            // use_handlers() 统一收编，无 git 专属接线。
                            #[cfg(feature = "git")]
                            {
                                req.url_path_params.clear();
                                if let Some(mut res) = crate::git::dispatch_git(req).await {
                                    maybe_execute_postprocess!(res);
                                    return res;
                                }
                            }
                            continue;
                        }
                    }
                }
                PipeContextItem::LocationRoute((url_path, loc_path, allow_symlink_escape)) => {
                    let Some(req_suffix) = strip_path_prefix(&req.url_path, url_path) else {
                        continue;
                    };
                    let canonical_root = if *allow_symlink_escape {
                        None
                    } else {
                        // 根目录 canonicalize 失败时必须拒绝请求而不是跳过
                        // 包含检查，否则路径穿越防护静默失效
                        match std::fs::canonicalize(loc_path) {
                            Ok(root) => Some(root),
                            Err(err) => {
                                eprintln!(
                                    "[potato] static root {loc_path} unavailable: {err}"
                                );
                                let mut res = HttpResponse::error("Not Found").with_status(404);
                                maybe_execute_postprocess!(res);
                                return res;
                            }
                        }
                    };
                    let req_suffix = req_suffix.trim_start_matches('/');
                    let path = match Self::sanitize_location_route_path(loc_path, req_suffix) {
                        Some(path) => path,
                        None => {
                            let mut res = HttpResponse::error("url path over directory");
                            maybe_execute_postprocess!(res);
                            return res;
                        }
                    };
                    if let Ok(meta) = std::fs::metadata(&path) {
                        if meta.is_file() {
                            if let Some(root) = canonical_root.as_ref() {
                                if !Self::path_stays_inside_root(&path, root) {
                                    let mut res = HttpResponse::error("url path over directory");
                                    maybe_execute_postprocess!(res);
                                    return res;
                                }
                            }
                            if let Some(path) = path.to_str() {
                                let mut res = Self::from_static_file(req, path, &meta).await;
                                maybe_execute_postprocess!(res);
                                return res;
                            }
                        } else if meta.is_dir() {
                            if let Some(root) = canonical_root.as_ref() {
                                if !Self::path_stays_inside_root(&path, root) {
                                    let mut res = HttpResponse::error("url path over directory");
                                    maybe_execute_postprocess!(res);
                                    return res;
                                }
                            }
                            let mut tmp_path = path.clone();
                            tmp_path.push("index.htm");
                            if let Ok(tmp_meta) = std::fs::metadata(&tmp_path) {
                                if tmp_meta.is_file() {
                                    if let Some(root) = canonical_root.as_ref() {
                                        if !Self::path_stays_inside_root(&tmp_path, root) {
                                            let mut res =
                                                HttpResponse::error("url path over directory");
                                            maybe_execute_postprocess!(res);
                                            return res;
                                        }
                                    }
                                    if let Some(path) = tmp_path.to_str() {
                                        let mut res = Self::from_static_file(req, path, &tmp_meta).await;
                                        maybe_execute_postprocess!(res);
                                        return res;
                                    }
                                }
                            }
                            let mut tmp_path = path.clone();
                            tmp_path.push("index.html");
                            if let Ok(tmp_meta) = std::fs::metadata(&tmp_path) {
                                if tmp_meta.is_file() {
                                    if let Some(root) = canonical_root.as_ref() {
                                        if !Self::path_stays_inside_root(&tmp_path, root) {
                                            let mut res =
                                                HttpResponse::error("url path over directory");
                                            maybe_execute_postprocess!(res);
                                            return res;
                                        }
                                    }
                                    if let Some(path) = tmp_path.to_str() {
                                        let mut res = Self::from_static_file(req, path, &tmp_meta).await;
                                        maybe_execute_postprocess!(res);
                                        return res;
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                PipeContextItem::EmbeddedRoute(embedded_items) => {
                    // 目录索引回退：URL 呈目录形态（末段无扩展名，含 `/`、
                    // `/admin/`、`/admin` 三形态）时优先按 {base}index.html/
                    // index.htm 探测，命中键用于 MIME 判定与响应路径；文件
                    // 形态 URL（末段带扩展名）直接精确命中，零额外开销。
                    let url = &req.url_path[..];
                    let looks_like_file =
                        url.rsplit('/').next().is_some_and(|seg| seg.contains('.'));
                    let mut index_fallback: Option<String> = None;
                    let item = if looks_like_file {
                        embedded_items.get(url)
                    } else {
                        index_fallback = Self::embedded_dir_index_key(embedded_items, url);
                        index_fallback
                            .as_deref()
                            .and_then(|key| embedded_items.get(key))
                            .or_else(|| embedded_items.get(url))
                    };
                    if let Some(item) = item {
                        let hit_path: &str = index_fallback.as_deref().unwrap_or(url);
                        let meta = std::env::current_exe()
                            .ok()
                            .and_then(|p| std::fs::metadata(&p).ok());

                        // Generate ETag (based on content hash and file size)
                        let etag = {
                            use std::collections::hash_map::DefaultHasher;
                            use std::hash::{Hash, Hasher};
                            let mut hasher = DefaultHasher::new();
                            item.hash(&mut hasher);
                            let content_hash = hasher.finish();
                            crate::etag_string(content_hash, item.len() as u64)
                        };

                        match req.check_precondition_headers(meta.as_ref(), Some(etag.as_str())) {
                            PreflightResult::NotModified => {
                                let mut res = HttpResponse::empty().with_status(304);
                                Self::add_validators(&mut res, meta.as_ref(), Some(etag.as_str()));
                                maybe_execute_postprocess!(res);
                                return res;
                            }
                            PreflightResult::PreconditionFailed => {
                                let mut res =
                                    HttpResponse::error("Precondition Failed").with_status(412);
                                Self::add_validators(&mut res, meta.as_ref(), Some(etag.as_str()));
                                maybe_execute_postprocess!(res);
                                return res;
                            }
                            PreflightResult::Proceed => {
                            }
                        }

                        if Self::should_apply_range(req, meta.as_ref(), Some(etag.as_str()))
                        {
                            if let Some(range_header) = req.get_header_key(HeaderItem::Range) {
                                match crate::utils::range::parse_bytes_ranges(
                                    range_header,
                                    item.len() as u64,
                                ) {
                                    crate::utils::range::RangeSpec::Ignore => {}
                                    crate::utils::range::RangeSpec::Unsatisfiable => {
                                        let mut res = HttpResponse::empty().with_status(416);
                                        res.add_header(
                                            "Content-Range".into(),
                                            format!("bytes */{}", item.len()).into(),
                                        );
                                        res.add_header("Accept-Ranges".into(), "bytes".into());
                                        Self::add_validators(
                                            &mut res,
                                            meta.as_ref(),
                                            Some(etag.as_str()),
                                        );
                                        maybe_execute_postprocess!(res);
                                        return res;
                                    }
                                    crate::utils::range::RangeSpec::Satisfiable(ranges) => {
                                        let mut res = match ranges.as_slice() {
                                            [only] => {
                                                let data = item[only.start as usize
                                                    ..=only.end as usize]
                                                    .to_vec();
                                                HttpResponse::partial_content(
                                                    Self::static_file_mime(hit_path),
                                                    *only,
                                                    item.len() as u64,
                                                    data,
                                                )
                                            }
                                            multi => {
                                                let parts = multi
                                                    .iter()
                                                    .map(|r| {
                                                        (
                                                            *r,
                                                            item[r.start as usize
                                                                ..=r.end as usize]
                                                                .to_vec(),
                                                        )
                                                    })
                                                    .collect::<Vec<_>>();
                                                HttpResponse::multipart_byteranges(
                                                    Self::static_file_mime(hit_path),
                                                    item.len() as u64,
                                                    &parts,
                                                )
                                            }
                                        };
                                        res.add_header("Accept-Ranges".into(), "bytes".into());
                                        Self::add_validators(
                                            &mut res,
                                            meta.as_ref(),
                                            Some(etag.as_str()),
                                        );
                                        maybe_execute_postprocess!(res);
                                        return res;
                                    }
                                }
                            }
                        }

                        let mut ret =
                            HttpResponse::from_mem_file(hit_path, item.to_vec(), false, None);
                        ret.add_header("Accept-Ranges".into(), "bytes".into());
                        Self::add_validators(&mut ret, meta.as_ref(), Some(etag.as_str()));
                        maybe_execute_postprocess!(ret);
                        return ret;
                    }
                    continue;
                }
                // 与 EmbeddedRoute 分支同构，数据源为 zstd 惰性解压条目；
                // 304/412/416 协商路径只读 ETag/长度，不解压。
                #[cfg(feature = "embed-zstd")]
                PipeContextItem::EmbeddedRouteZstd(embedded_items) => {
                    // 目录索引回退：与 EmbeddedRoute 分支同口径（目录形态 URL
                    // 优先探测 index.html/index.htm），命中键用于 MIME 判定
                    // 与响应路径；文件形态 URL 直接精确命中，零额外开销。
                    let url = &req.url_path[..];
                    let looks_like_file =
                        url.rsplit('/').next().is_some_and(|seg| seg.contains('.'));
                    let mut index_fallback: Option<String> = None;
                    let item = if looks_like_file {
                        embedded_items.get(url)
                    } else {
                        index_fallback = Self::embedded_dir_index_key(embedded_items, url);
                        index_fallback
                            .as_deref()
                            .and_then(|key| embedded_items.get(key))
                            .or_else(|| embedded_items.get(url))
                    };
                    if let Some(item) = item {
                        let hit_path: &str = index_fallback.as_deref().unwrap_or(url);
                        let meta = std::env::current_exe()
                            .ok()
                            .and_then(|p| std::fs::metadata(&p).ok());
                        let etag = item.etag().to_string();

                        match req.check_precondition_headers(meta.as_ref(), Some(etag.as_str())) {
                            PreflightResult::NotModified => {
                                let mut res = HttpResponse::empty().with_status(304);
                                Self::add_validators(&mut res, meta.as_ref(), Some(etag.as_str()));
                                maybe_execute_postprocess!(res);
                                return res;
                            }
                            PreflightResult::PreconditionFailed => {
                                let mut res =
                                    HttpResponse::error("Precondition Failed").with_status(412);
                                Self::add_validators(&mut res, meta.as_ref(), Some(etag.as_str()));
                                maybe_execute_postprocess!(res);
                                return res;
                            }
                            PreflightResult::Proceed => {
                            }
                        }

                        let data = item.bytes();
                        if Self::should_apply_range(req, meta.as_ref(), Some(etag.as_str()))
                        {
                            if let Some(range_header) = req.get_header_key(HeaderItem::Range) {
                                match crate::utils::range::parse_bytes_ranges(
                                    range_header,
                                    item.len(),
                                ) {
                                    crate::utils::range::RangeSpec::Ignore => {}
                                    crate::utils::range::RangeSpec::Unsatisfiable => {
                                        let mut res = HttpResponse::empty().with_status(416);
                                        res.add_header(
                                            "Content-Range".into(),
                                            format!("bytes */{}", item.len()).into(),
                                        );
                                        res.add_header("Accept-Ranges".into(), "bytes".into());
                                        Self::add_validators(
                                            &mut res,
                                            meta.as_ref(),
                                            Some(etag.as_str()),
                                        );
                                        maybe_execute_postprocess!(res);
                                        return res;
                                    }
                                    crate::utils::range::RangeSpec::Satisfiable(ranges) => {
                                        let mut res = match ranges.as_slice() {
                                            [only] => {
                                                let data = data
                                                    [only.start as usize..=only.end as usize]
                                                    .to_vec();
                                                HttpResponse::partial_content(
                                                    Self::static_file_mime(hit_path),
                                                    *only,
                                                    item.len(),
                                                    data,
                                                )
                                            }
                                            multi => {
                                                let parts = multi
                                                    .iter()
                                                    .map(|r| {
                                                        (
                                                            *r,
                                                            data[r.start as usize
                                                                ..=r.end as usize]
                                                                .to_vec(),
                                                        )
                                                    })
                                                    .collect::<Vec<_>>();
                                                HttpResponse::multipart_byteranges(
                                                    Self::static_file_mime(hit_path),
                                                    item.len(),
                                                    &parts,
                                                )
                                            }
                                        };
                                        res.add_header("Accept-Ranges".into(), "bytes".into());
                                        Self::add_validators(
                                            &mut res,
                                            meta.as_ref(),
                                            Some(etag.as_str()),
                                        );
                                        maybe_execute_postprocess!(res);
                                        return res;
                                    }
                                }
                            }
                        }

                        let mut ret =
                            HttpResponse::from_mem_file(hit_path, data.to_vec(), false, None);
                        ret.add_header("Accept-Ranges".into(), "bytes".into());
                        Self::add_validators(&mut ret, meta.as_ref(), Some(etag.as_str()));
                        maybe_execute_postprocess!(ret);
                        return ret;
                    }
                    continue;
                }
                PipeContextItem::FinalRoute(res) => {
                    let mut res = res.clone();
                    maybe_execute_postprocess!(res);
                    return res;
                }
                PipeContextItem::LimitSize(_max_header, max_body) => {
                    let body_len = req.body.len();
                    if body_len > *max_body {
                        let mut res = HttpResponse::text(format!(
                            "Payload Too Large: body size {} bytes exceeds limit {} bytes",
                            body_len, max_body
                        ))
                        .with_status(413);
                        maybe_execute_postprocess!(res);
                        return res;
                    }
                    // Header 大小已在解析阶段检查，此处为双重保险
                    continue;
                }
                PipeContextItem::TransferRate(_inbound_rate, _outbound_rate) => {
                    // 速率限制在连接层处理，此处不需要额外处理
                    continue;
                }
                PipeContextItem::Custom(handler) => match handler {
                    CustomHandler::Sync(handler) => match handler.as_ref()(req) {
                        Some(mut res) => {
                            maybe_execute_postprocess!(res);
                            return res;
                        }
                        None => continue,
                    },
                    CustomHandler::Async(handler) => match handler.as_ref()(req).await {
                        Some(mut res) => {
                            maybe_execute_postprocess!(res);
                            return res;
                        }
                        None => continue,
                    },
                },
                PipeContextItem::Preprocess(handler) => {
                    match handler(req).await {
                        Ok(Some(mut response)) => {
                            maybe_execute_postprocess!(response);
                            return response;
                        }
                        Ok(None) => {} // 继续处理
                        Err(e) => {
                            let mut res = HttpResponse::error(format!("Preprocess error: {e}"));
                            maybe_execute_postprocess!(res);
                            return res;
                        }
                    }
                }
                PipeContextItem::ReverseProxy(path, proxy_url, modify_content) => {
                    if strip_path_prefix(&req.url_path, path).is_none() {
                        continue;
                    }

                    let mut transfer_session =
                        TransferSession::from_reverse_proxy(path.clone(), proxy_url.clone());

                    match transfer_session.transfer(req, *modify_content).await {
                        Ok(mut response) => {
                            maybe_execute_postprocess!(response);
                            return response;
                        }
                        Err(err) => {
                            eprintln!("[potato] reverse proxy error: {err}");
                            let mut res = HttpResponse::error("Bad Gateway: upstream request failed")
                                .with_status(502);
                            maybe_execute_postprocess!(res);
                            return res;
                        }
                    }
                }

                #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
                PipeContextItem::Jemalloc(path) => {
                    if path == &req.url_path[..] {
                        let mut res = match crate::dump_jemalloc_profile().await {
                            Ok(data) => {
                                // Generate ETag (based on content hash and file size)
                                let etag = {
                                    use std::collections::hash_map::DefaultHasher;
                                    use std::hash::{Hash, Hasher};
                                    let mut hasher = DefaultHasher::new();
                                    data.hash(&mut hasher);
                                    let content_hash = hasher.finish();
                                    Some(crate::etag_string(content_hash, data.len() as u64))
                                };

                                match req.check_precondition_headers(None, etag.as_deref()) {
                                    PreflightResult::NotModified => {
                                        HttpResponse::empty().with_status(304)
                                    }
                                    PreflightResult::PreconditionFailed => {
                                        HttpResponse::error("Precondition Failed").with_status(412)
                                    }
                                    PreflightResult::Proceed => HttpResponse::from_mem_file(
                                        "profile.pdf",
                                        data,
                                        false,
                                        None,
                                    ),
                                }
                            }
                            Err(err) => {
                                eprintln!("[potato] jemalloc profile dump error: {err}");
                                HttpResponse::error("Failed to dump profile")
                            }
                        };
                        maybe_execute_postprocess!(res);
                        return res;
                    }
                }
                #[cfg(feature = "webdav")]
                PipeContextItem::Webdav((path, dav_server)) => {
                    use crate::utils::string::StringExt;
                    use futures_util::StreamExt;
                    let Some(adjusted_path) = strip_path_prefix(&req.url_path, path) else {
                        continue;
                    };
                    let new_req = {
                        let mut new_req = http::Request::new(match req.body.len() {
                            0 => dav_server::body::Body::empty(),
                            _ => {
                                let bytes = bytes::Bytes::copy_from_slice(&req.body[..]);
                                dav_server::body::Body::from(bytes)
                            }
                        });

                        if let Ok(method) =
                            http::Method::from_bytes(req.method.to_string().as_bytes())
                        {
                            *new_req.method_mut() = method;
                        }
                        *new_req.version_mut() = match req.version {
                            9 => http::Version::HTTP_09,
                            10 => http::Version::HTTP_10,
                            11 => http::Version::HTTP_11,
                            20 => http::Version::HTTP_2,
                            30 => http::Version::HTTP_3,
                            _ => http::Version::HTTP_11,
                        };
                        // Ensure the path starts with / for valid URI
                        let final_path = if adjusted_path.is_empty() {
                            "/"
                        } else {
                            adjusted_path
                        };

                        // Try to get original URI and preserve scheme/authority if available
                        match req.get_uri(false) {
                            Ok(original_uri) => {
                                *new_req.uri_mut() = match http::uri::Builder::new()
                                    .scheme(
                                        original_uri.scheme().map(|s| s.as_str()).unwrap_or("http"),
                                    )
                                    .authority(
                                        original_uri
                                            .authority()
                                            .map(|a| a.as_str())
                                            .unwrap_or("127.0.0.1"),
                                    )
                                    .path_and_query(final_path)
                                    .build()
                                {
                                    Ok(uri) => uri,
                                    Err(e) => {
                                        eprintln!("[potato] WebDAV URI build error: {e}");
                                        return HttpResponse::error("Bad Request");
                                    }
                                };
                            }
                            Err(_) => {
                                // If original URI is not available, construct with path only
                                *new_req.uri_mut() = match http::uri::Builder::new()
                                    .path_and_query(final_path)
                                    .build()
                                {
                                    Ok(uri) => uri,
                                    Err(e) => {
                                        eprintln!("[potato] WebDAV URI build error: {e}");
                                        return HttpResponse::error("Bad Request");
                                    }
                                };
                            }
                        };
                        for (k, v) in req.headers.iter() {
                            // Destination 与请求 URI 同一命名空间（dav-server
                            // 收到的路径已剥挂载前缀）：绝对 URL 先取 path
                            // 段，再剥同一前缀，否则 COPY/MOVE 的目标父集合
                            // 判定必失败（409 Conflict）
                            let value = if k.to_str().eq_ignore_ascii_case("destination") {
                                let raw: &str = v;
                                let path_only = match raw.find("://") {
                                    Some(pos) => raw[pos + 3..]
                                        .find('/')
                                        .map(|slash| &raw[pos + 3 + slash..])
                                        .unwrap_or("/"),
                                    None => raw,
                                };
                                match strip_path_prefix(path_only, path) {
                                    Some(stripped) => format!(
                                        "{}{stripped}",
                                        &raw[..raw.len() - path_only.len()]
                                    ),
                                    None => v.to_string(),
                                }
                            } else {
                                v.to_string()
                            };
                            if let (Ok(name), Ok(value)) = (
                                http::HeaderName::from_bytes(k.to_str().as_bytes()),
                                http::HeaderValue::from_str(&value),
                            ) {
                                new_req.headers_mut().append(name, value);
                            }
                        }
                        new_req
                    };
                    let res = {
                        let mut new_res = dav_server.handle(new_req).await;
                        let mut res = HttpResponse::empty();
                        let headers: Vec<(String, String)> = new_res
                            .headers()
                            .iter()
                            .map(|(k, v)| {
                                (
                                    k.as_str().http_std_case(),
                                    v.to_str().unwrap_or("").to_string(),
                                )
                            })
                            .collect();
                        for (k, v) in headers {
                            res.append_header(k.into(), v.into());
                        }
                        res.http_code = new_res.status().as_u16();
                        res.version = format!("{:?}", new_res.version()).into();
                        let body = new_res.body_mut();
                        let mut body_data = Vec::new();
                        while let Some(Ok(part)) = body.next().await {
                            body_data.extend(part.iter());
                        }
                        res.body = crate::HttpResponseBody::Data(body_data);
                        res
                    };
                    let mut res = res;
                    maybe_execute_postprocess!(res);
                    return res;
                }
                #[cfg(feature = "webrtc")]
                PipeContextItem::WebRTC((ws_path, handler)) => {
                    if req.method == HttpMethod::GET && req.url_path == ws_path.as_str() {
                        handler
                            .handle_websocket(req)
                            .await
                            .unwrap_or_else(|err| eprintln!("WebRTC signaling error: {err}"));
                        return HttpResponse::empty();
                    }
                }
                // 隧道 agent 连入端点：GET + WS 升级请求按挂载路径精确命中
                #[cfg(feature = "tunnel")]
                PipeContextItem::TunnelAgentEndpoint(ws_path, registry) => {
                    if req.method == HttpMethod::GET
                        && req.url_path == ws_path.as_str()
                        && req.is_websocket()
                    {
                        crate::tunnel::handle_agent_endpoint(registry, req).await;
                        return HttpResponse::empty();
                    }
                }
                // 隧道外部请求转发：URL 命中声明前缀即经虚拟流转发。
                // 限速兜底：限速晚于 use_tunnel 注册时这里拦下（注册期已在
                // use_tunnel 内 panic），隧道转发流不支持限速。
                #[cfg(feature = "tunnel")]
                PipeContextItem::TunnelForward(prefixes, registry) => {
                    if self2
                        .items
                        .iter()
                        .any(|item| matches!(item, PipeContextItem::TransferRate(_, _)))
                    {
                        let mut res = HttpResponse::text(
                            "rate-limited stream does not support tunnel relay",
                        )
                        .with_status(500);
                        maybe_execute_postprocess!(res);
                        return res;
                    }
                    if let Some(res) =
                        crate::tunnel::maybe_forward_tunneled(prefixes, registry, req).await
                    {
                        return res;
                    }
                }
                #[cfg(feature = "webtransport")]
                PipeContextItem::WebTransport(_) => {
                    // WebTransport 在 HTTP/3 层处理，这里不会到达
                    // CONNECT 请求已经在 serve_http3_impl 中处理
                }
                // RFC 9298 §3.2 / RFC 9484 §4 h1 形态：Upgrade 握手请求
                // （GET + Upgrade: connect-udp|connect-ip）流经管线时在此
                // 拦截接管（升级分支附着流后分发）。h2/h3 走各自传输的
                // 扩展 CONNECT 分发，不经此路径。
                #[cfg(feature = "masque")]
                PipeContextItem::ConnectUdp((prefix, handler)) => {
                    if let Some(res) =
                        masque::maybe_handle_h1_capsule_udp(req, prefix, handler).await
                    {
                        return res;
                    }
                }
                #[cfg(feature = "masque")]
                PipeContextItem::ConnectIp((prefix, handler)) => {
                    if let Some(res) =
                        masque::maybe_handle_h1_capsule_ip(req, prefix, handler).await
                    {
                        return res;
                    }
                }
            }
        }

        HttpResponse::not_found()
    }
}

pub struct HttpServer {
    addr: String,
    pipe_ctx: Arc<PipeContext>,
    serving: bool,
    shutdown_grace: Duration,
    shutdown_signal: Option<oneshot::Receiver<()>>,
    reuse_port: bool,
    #[cfg(feature = "acme")]
    acme_manager: Option<crate::acme::AcmeManager>,
    #[cfg(feature = "acme")]
    acme_acceptor: Option<crate::acme::DynamicTlsAcceptor>,
    #[cfg(feature = "acme")]
    acme_challenge_listener: Option<TcpListener>,
}

/// 每核拓扑的每连接处理入口（同步调用，内部自行派发任务）
type PerCoreConnHandler =
    Arc<dyn Fn(Arc<PipeContext>, SocketAddr, tokio::net::TcpStream) + Send + Sync>;

/// worker/accept 线程退出计数守卫：最后一个退出者发一次通知，等待端据此
/// 判定全部线程退出。绑定失败等提前返回路径同样计入，避免等待挂死。
struct WorkerExitGuard(Arc<(std::sync::atomic::AtomicUsize, tokio::sync::Notify)>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if self.0.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            self.0.1.notify_one();
        }
    }
}

impl HttpServer {
    pub(crate) fn spawn_connection<F>(pipe_ctx: &Arc<PipeContext>, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        #[cfg(feature = "bench-phases")]
        bench_phases::ensure_dumper();
        let scope = &pipe_ctx.connections;
        // Refuse new connections beyond the configured cap so a connection
        // flood cannot exhaust memory/file descriptors (the caller drops the
        // socket, closing it).
        if scope.active.load(Ordering::Acquire)
            >= crate::global_config::ServerConfig::get_max_connections()
        {
            return;
        }
        scope.active.fetch_add(1, Ordering::AcqRel);
        // 守卫持有独立 Arc 引用，避免任务集锁借用与任务捕获冲突
        let guard_ctx = Arc::clone(pipe_ctx);
        let guarded = async move {
            let _connection_guard = ConnectionGuard(guard_ctx);
            future.await;
        };
        let mut tasks = scope.tasks.lock().unwrap_or_else(|e| e.into_inner());
        while tasks.try_join_next().is_some() {}
        tasks.spawn(guarded);
    }

    /// Spawn a task on the per-server connection JoinSet without consuming a
    /// connection slot. Used for intermediate phases (TLS handshake wrappers)
    /// and h2/h3 request streams, where the carrying connection is already
    /// counted and stream counts are bounded separately. All call sites sit
    /// behind tls/http2/http3/acme, all of which enable `tls`.
    #[cfg_attr(not(feature = "tls"), allow(dead_code))]
    pub(crate) fn spawn_connection_untracked<F>(pipe_ctx: &Arc<PipeContext>, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = pipe_ctx
            .connections
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while tasks.try_join_next().is_some() {}
        tasks.spawn(future);
    }

    async fn drain_connections(pipe_ctx: &Arc<PipeContext>, grace: Duration) {
        let scope = &pipe_ctx.connections;
        let deadline = tokio::time::Instant::now() + grace;
        while scope.active.load(Ordering::Acquire) > 0 {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = scope.drained.notified() => {}
            }
        }

        {
            let mut tasks = scope.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.abort_all();
            while tasks.try_join_next().is_some() {}
        }
        while scope.active.load(Ordering::Acquire) > 0 {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = scope.drained.notified() => {}
            }
        }
        let mut tasks = scope.tasks.lock().unwrap_or_else(|e| e.into_inner());
        while tasks.try_join_next().is_some() {}
    }

    pub fn set_shutdown_grace(&mut self, grace: Duration) {
        self.shutdown_grace = grace;
    }

    /// 启用/禁用端口复用（SO_REUSEPORT + SO_REUSEADDR），默认禁用。
    ///
    /// 启用后（`enable = true`）：
    /// - 监听套接字同时设置 SO_REUSEADDR 与 SO_REUSEPORT，支持新旧进程
    ///   并行监听同一地址端口（内核按四元组哈希负载均衡，Linux 3.9+），
    ///   用于平滑重启/多实例部署；
    /// - 内核要求绑定同一地址端口的所有套接字均启用 SO_REUSEPORT 才能共存，
    ///   因此新旧进程需同时启用本选项；
    /// - SO_REUSEPORT 总是配套 SO_REUSEADDR：后者负责 TIME_WAIT 期重绑，
    ///   避免重启后偶发 "Address already in use"。
    ///
    /// 平台差异：仅 Unix 平台支持（排除 Solaris/Illumos/Cygwin/NuttX）；
    /// Windows 无 SO_REUSEPORT 语义，调用启用时直接返回错误。
    pub fn set_reuseport(&mut self, enable: bool) -> anyhow::Result<()> {
        if self.serving {
            anyhow::bail!("server configuration cannot be changed while serving");
        }
        if enable && !Self::reuseport_supported() {
            anyhow::bail!(
                "set_reuseport is not supported on this platform: \
                 SO_REUSEPORT does not exist on Windows"
            );
        }
        self.reuse_port = enable;
        Ok(())
    }

    /// 与 tokio `TcpSocket::set_reuseport` 的平台门控保持一致
    const fn reuseport_supported() -> bool {
        cfg!(all(
            unix,
            not(target_os = "solaris"),
            not(target_os = "illumos"),
            not(target_os = "cygwin"),
            not(target_os = "nuttx"),
        ))
    }

    /// 开关 ultraspeed 模式（opt-in 极简头模式）：开启后本服务产生的响应
    /// 不再附带任何默认附加头（Date/Server/Connection/Content-Type/
    /// Pragma/Cache-Control 全部不发），响应形态为「状态行 +
    /// Content-Length + body」，用于对字节量敏感的极致吞吐场景。
    /// HTTP/1.1 默认持久连接（RFC 7230），keep-alive 无需回显头；
    /// Connection: close 由连接循环在非持久连接上单独补写。HTTP/1.0
    /// keep-alive 客户端因收不到 keep-alive 头会按非持久处理（功能降级
    /// 非错误）。用户在 handler 里显式 `add_header`/`append_header` 的头
    /// 不受影响，照常输出。
    ///
    /// 设置须发生在 [`HttpServer::serve_http`] 等服务开始之前：响应构造与
    /// 静态模板快路径按首次构建时刻的开关状态固化字节形态，运行中途翻转
    /// 只影响此后新构建的响应。本方法作用于进程级全局开关（见
    /// [`crate::global_config::ServerConfig::set_ultraspeed`]），多实例
    /// 共享同一状态。
    pub fn ultraspeed(&mut self, enabled: bool) -> &mut Self {
        crate::global_config::ServerConfig::set_ultraspeed(enabled);
        self
    }

    /// 设置 Alt-Svc 广告头（进程级全局，须在服务开始前调用；详见
    /// [`crate::global_config::ServerConfig::set_alt_svc`]）：设置后每个
    /// 默认头响应附带 `Alt-Svc: <value>`，典型值 `h3=":443"` 通告 HTTP/3
    /// 替代服务。传空字符串视为不设置。
    pub fn alt_svc(&mut self, value: impl Into<String>) -> &mut Self {
        crate::global_config::ServerConfig::set_alt_svc(value);
        self
    }

    async fn finish_serve<F>(
        serve: F,
        shutdown_signal: Option<oneshot::Receiver<()>>,
        grace: Duration,
        pipe_ctx: &Arc<PipeContext>,
    ) -> anyhow::Result<()>
    where
        F: Future<Output = anyhow::Result<()>>,
    {
        match shutdown_signal {
            Some(shutdown_signal) => {
                select! {
                    result = serve => result,
                    _ = shutdown_signal => {
                        Self::drain_connections(pipe_ctx, grace).await;
                        Ok(())
                    }
                }
            }
            None => serve.await,
        }
    }

    pub fn new(addr: impl Into<String>) -> Self {
        HttpServer {
            addr: addr.into(),
            pipe_ctx: Arc::new(PipeContext::new()),
            serving: false,
            shutdown_grace: Duration::from_secs(30),
            shutdown_signal: None,
            reuse_port: false,
            #[cfg(feature = "acme")]
            acme_manager: None,
            #[cfg(feature = "acme")]
            acme_acceptor: None,
            #[cfg(feature = "acme")]
            acme_challenge_listener: None,
        }
    }

    /// 启动后台SessionCache清理任务
    /// 该任务会定期清理过期的session缓存
    fn start_session_cache_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static CLEANUP_STARTED: AtomicBool = AtomicBool::new(false);

        // 确保只启动一次
        if CLEANUP_STARTED.swap(true, Ordering::Relaxed) {
            return;
        }

        tokio::spawn(async {
            let mut interval = interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                crate::SessionCache::cleanup_expired_sessions();
            }
        });
    }

    pub fn configure(&mut self, callback: impl Fn(&mut PipeContext)) -> anyhow::Result<()> {
        if self.serving {
            anyhow::bail!("server configuration cannot be changed while serving");
        }
        let mut ctx = PipeContext::empty();
        callback(&mut ctx);
        self.pipe_ctx = Arc::new(ctx);
        Ok(())
    }

    // ------------------------------------------------------------------
    // 隧道地址分流（feature `tunnel`）：ws:// / wss:// 地址的 serve_* 语义
    // ------------------------------------------------------------------

    /// 地址是否为隧道形态（ws:// / wss:// 开头）：本地不监听端口，服务经
    /// 云端 Hub 反向导出
    #[cfg(feature = "tunnel")]
    pub(crate) fn is_tunnel_addr(&self) -> bool {
        self.addr.starts_with("ws://") || self.addr.starts_with("wss://")
    }

    /// 隧道模式构造器（feature `tunnel`，2026-12-14 主人要求命名准确化）：
    /// 不绑定本地地址起监听，而是主动外连云端 Hub 的 WebSocket 地址
    /// （`ws(s)://host/path?token=...`）把本服务反向导出——`new` 的语义是
    /// 「绑定本地地址起监听」，本地监听（含 `--health-port` 一类健康口）
    /// 请用 [`Self::new`]；token 从 URL query 取（可与其他 query 共存），
    /// `configure`/`shutdown_signal` 等既有方法照常可用，`serve_http` 进入
    /// 隧道会话循环（断线指数退避重连）。
    ///
    /// # Panics
    ///
    /// 地址不以 `ws://` / `wss://` 开头时 panic：隧道地址形态错误属配置
    /// 错误，启动期显式失败优于静默回落（文案与 [`crate::tunnel`] 侧
    /// `parse_tunnel_addr` 一致）。
    #[cfg(feature = "tunnel")]
    pub fn tunnel(addr: impl Into<String>) -> Self {
        let addr = addr.into();
        if !addr.starts_with("ws://") && !addr.starts_with("wss://") {
            panic!("tunnel address must start with ws:// or wss://: {addr}");
        }
        Self::new(addr)
    }

    #[cfg(feature = "tunnel")]
    pub(crate) fn addr_snapshot(&self) -> String {
        self.addr.clone()
    }

    #[cfg(feature = "tunnel")]
    pub(crate) fn pipe_ctx_snapshot(&self) -> Arc<PipeContext> {
        Arc::clone(&self.pipe_ctx)
    }

    /// 带证书入口遇隧道地址明确报错：TLS 由云端承担，agent 端永远不需要
    /// 证书（wss 走既有客户端 TLS 栈）
    #[cfg(feature = "tunnel")]
    fn reject_tunnel_addr(&self, entry: &str) -> anyhow::Result<()> {
        if self.is_tunnel_addr() {
            anyhow::bail!(
                "`{entry}` requires a local listen address; tunnel addresses (ws://) must use serve_http/serve_tunnel — TLS is terminated by the cloud hub"
            );
        }
        Ok(())
    }

    /// 显式隧道入口别名（与 ws 地址写法的 serve_http 等价）
    #[cfg(feature = "tunnel")]
    pub async fn serve_tunnel(&mut self) -> anyhow::Result<()> {
        if !self.is_tunnel_addr() {
            anyhow::bail!("serve_tunnel requires a ws:// or wss:// address");
        }
        self.serving = true;
        let result = crate::tunnel::serve_tunnel_entry(self).await;
        self.serving = false;
        result
    }

    pub fn shutdown_signal(&mut self) -> anyhow::Result<oneshot::Sender<()>> {
        if self.shutdown_signal.is_some() {
            anyhow::bail!("signal already set");
        }
        let (tx, rx) = oneshot::channel();
        self.shutdown_signal = Some(rx);
        Ok(tx)
    }

    /// 非 h3 入口前置告警：挂载了 WebTransport/MoQ 但本入口（h1/h2）
    /// 无法承载，运行时将静默不可用（差距 #7 显式化）。
    #[cfg(feature = "webtransport")]
    fn warn_webtransport_entry(&self, entry: &str) {
        if self.pipe_ctx.has_webtransport_routes() {
            eprintln!(
                "[potato] warning: WebTransport/MoQ routes are mounted but `{entry}` cannot carry them (h3-only); use serve_http3[_without_encrypt] instead"
            );
        }
    }

    pub async fn serve_http(&mut self) -> anyhow::Result<()> {
        // 隧道地址（ws:// / wss://）自动分流：本地不监听端口，服务经云端
        // Hub 反向导出（route/挂载照常书写）
        #[cfg(feature = "tunnel")]
        if self.is_tunnel_addr() {
            return crate::tunnel::serve_tunnel_entry(self).await;
        }
        #[cfg(feature = "webtransport")]
        self.warn_webtransport_entry("serve_http");
        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let grace = self.shutdown_grace;
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let result =
            Self::finish_serve(self.serve_http_impl(), shutdown_signal, grace, &pipe_ctx).await;
        self.serving = false;
        result
    }

    #[cfg(feature = "tls")]
    pub async fn serve_https(&mut self, cert_file: &str, key_file: &str) -> anyhow::Result<()> {
        #[cfg(feature = "tunnel")]
        self.reject_tunnel_addr("serve_https")?;
        #[cfg(feature = "webtransport")]
        self.warn_webtransport_entry("serve_https");
        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let grace = self.shutdown_grace;
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let result = Self::finish_serve(
            self.serve_https_impl(cert_file, key_file),
            shutdown_signal,
            grace,
            &pipe_ctx,
        )
        .await;
        self.serving = false;
        result
    }

    #[cfg(feature = "http2")]
    pub async fn serve_http2(&mut self, cert_file: &str, key_file: &str) -> anyhow::Result<()> {
        #[cfg(feature = "tunnel")]
        self.reject_tunnel_addr("serve_http2")?;
        #[cfg(feature = "webtransport")]
        self.warn_webtransport_entry("serve_http2");
        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let addr = self.addr.clone();
        let grace = self.shutdown_grace;
        let result = Self::finish_serve(
            http2::serve_http2_impl(&addr, cert_file, key_file, pipe_ctx, self.reuse_port),
            shutdown_signal,
            grace,
            &self.pipe_ctx,
        )
        .await;
        self.serving = false;
        result
    }

    /// 启动明文 HTTP/2 服务器（无加密模式，h2 prior knowledge，跳过 TLS/ALPN）。
    ///
    /// 内网 gRPC 明文 h2c 是主流部署形态；本入口与 [`Self::serve_http2`]
    /// 共用同一请求处理路径（gRPC 拦截点同源），普通 HTTP/2 请求照常
    /// 服务。停机语义与其他 serve_* 一致。
    #[cfg(feature = "http2")]
    pub async fn serve_http2_without_encrypt(&mut self) -> anyhow::Result<()> {
        #[cfg(feature = "webtransport")]
        self.warn_webtransport_entry("serve_http2_without_encrypt");
        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let addr = self.addr.clone();
        let grace = self.shutdown_grace;
        let result = Self::finish_serve(
            http2::serve_http2_without_encrypt_impl(&addr, pipe_ctx, self.reuse_port),
            shutdown_signal,
            grace,
            &self.pipe_ctx,
        )
        .await;
        self.serving = false;
        result
    }

    #[cfg(feature = "http3")]
    pub async fn serve_http3(&mut self, cert_file: &str, key_file: &str) -> anyhow::Result<()> {
        #[cfg(feature = "tunnel")]
        self.reject_tunnel_addr("serve_http3")?;
        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let addr = self.addr.clone();
        let grace = self.shutdown_grace;
        let result = Self::finish_serve(
            http3::serve_http3_impl(&addr, cert_file, key_file, pipe_ctx),
            shutdown_signal,
            grace,
            &self.pipe_ctx,
        )
        .await;
        self.serving = false;
        result
    }

    /// 启动 HTTP/3 服务器（无加密模式，使用 http:// 协议）
    #[cfg(feature = "http3")]
    pub async fn serve_http3_without_encrypt(&mut self) -> anyhow::Result<()> {
        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let addr = self.addr.clone();
        let grace = self.shutdown_grace;
        let result = Self::finish_serve(
            http3::serve_http3_without_encrypt_impl(&addr, pipe_ctx),
            shutdown_signal,
            grace,
            &self.pipe_ctx,
        )
        .await;
        self.serving = false;
        result
    }

    #[cfg(feature = "acme")]
    pub async fn serve_acme(
        &mut self,
        domain: impl Into<String>,
        email: impl Into<String>,
    ) -> anyhow::Result<()> {
        let opts = crate::acme::AcmeOptions::new(domain, email);
        self.serve_acme_with_opts(opts).await
    }

    #[cfg(feature = "acme")]
    pub async fn serve_acme_with_opts(
        &mut self,
        opts: crate::acme::AcmeOptions,
    ) -> anyhow::Result<()> {
        let acme_manager = crate::acme::AcmeManager::new(opts).await?;
        let challenge_listener =
            bind_reuse_listener(SocketAddr::from(([0, 0, 0, 0], 80)), self.reuse_port).await?;
        self.acme_manager = Some(acme_manager.clone());
        self.acme_challenge_listener = Some(challenge_listener);

        // HTTP-01 challenge responses are now reachable before the first signing request.
        let acme_acceptor = match acme_manager.load_tls_acceptor().await? {
            Some(acceptor) => acceptor,
            None => {
                let (cert_pem, key_pem) = acme_manager.obtain_certificate().await?;
                crate::acme::DynamicTlsAcceptor::new(&cert_pem, &key_pem)?
            }
        };

        let manager_clone = acme_manager.clone();
        let acceptor_clone = acme_acceptor.clone();
        tokio::spawn(async move {
            if let Err(e) = manager_clone.start_renewal_loop(acceptor_clone).await {
                eprintln!("[ACME] Renewal loop error: {e}");
            }
        });

        self.acme_acceptor = Some(acme_acceptor);

        self.serving = true;
        let shutdown_signal = self.shutdown_signal.take();
        let grace = self.shutdown_grace;
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let result =
            Self::finish_serve(self.serve_acme_impl(), shutdown_signal, grace, &pipe_ctx).await;
        self.serving = false;
        result
    }

    pub(crate) fn spawn_http1_connection(
        pipe_ctx: Arc<PipeContext>,
        client_addr: SocketAddr,
        stream: HttpStream,
    ) {
        let rate_limit = pipe_ctx.items.iter().find_map(|item| {
            if let PipeContextItem::TransferRate(inbound, outbound) = item {
                Some((*inbound, *outbound))
            } else {
                None
            }
        });

        let mut stream: HttpStream = if let Some((inbound_rate, outbound_rate)) = rate_limit {
            HttpStream::RateLimited(crate::utils::tcp_stream::RateLimitedStream::new(
                stream,
                inbound_rate,
                outbound_rate,
            ))
        } else {
            stream
        };

        let request_limits = pipe_ctx.request_limits();
        let conn_ctx = Arc::clone(&pipe_ctx);
        Self::spawn_connection(&pipe_ctx, async move {
            let mut buf: Vec<u8> = Vec::with_capacity(4096);
            // 游标化消费缓冲：buf[pos..] 为未消费残留，advance 统一推进
            // （残留耗尽 clear 零 memmove、超水位一次 drain），见 HttpBufCursor
            let mut cursor = crate::full::HttpBufCursor::new(&mut buf);
            // httparse 头槽连接级复用：解析函数把槽按 MaybeUninit 对待
            // （httparse 1.10 保证旧值从不被读、解析后切片收缩到本次写入数），
            // 跨请求复用免去每请求 ~1.5KB 栈数组初始化
            let mut header_slots = [httparse::EMPTY_HEADER; 48];
            // 静态模板快路径的拼装缓冲（Date 前缀+当前日期+后缀），连接级复用
            let mut tpl_scratch = Vec::<u8>::with_capacity(512);
            // 静态模板快路径的实例级守卫：仅默认管线形态（无 CORS/预处理/
            // 后处理等附加管线项）允许命中，每连接判定一次（请求路径零开销）
            let tpl_allowed = conn_ctx.allows_static_templates();
            // 静态 103 Early Hints 字节块（opt-in）：每连接读一次引用，
            // 请求路径零开销
            let early_hint_bytes = conn_ctx.early_hint_bytes.as_deref();
            let mut req = HttpRequest::new();
            // 批合并：待发响应批量队列
            let mut batch = ResponseBatcher::new();
            // 每连接一根读超时 Sleep（避免每请求经 timeout() 新建 Sleep 带来的
            // TimerEntry 分配与时间轮操作）。重臂策略见循环内：距上次重臂不足
            // SLACK 时完全跳过 reset，把每连接的 reset 频率从每请求一次降到
            // 至多每 SLACK 一次
            let mut request_read_sleep = std::pin::pin!(tokio::time::sleep(
                crate::global_config::ServerConfig::get_request_timeout().await
            ));
            let mut last_rearm = tokio::time::Instant::now();
            loop {
                // Cap the whole per-request read phase (headers + body). This
                // bounds idle keep-alive connections and defeats Slowloris
                // style slow reads; WebSocket upgrades switch protocols before
                // the next iteration and are not affected.
                let request_timeout = crate::global_config::ServerConfig::get_request_timeout().await;
                // read future 的 buf/stream 借用须在结果产出后立刻结束
                // （后续写路径还要用 stream），故包一层块作用域；语义等价于
                // timeout(request_timeout, read).await。
                #[cfg(feature = "bench-phases")]
                let t_read = std::time::Instant::now();
                let outcome = {
                    let read = HttpRequest::from_stream_with_limits_into(
                        &mut cursor,
                        &mut stream,
                        request_limits.map(|(header, _)| header),
                        request_limits.map(|(_, body)| body),
                        &mut req,
                        Some(&mut batch),
                        &mut header_slots,
                    );
                    tokio::pin!(read);
                    // Err(None) = 超时；Err(Some(msg)) = 解析错误
                    // 读快路径（闭环热路径常态）：请求字节已随本次唤醒到达
                    // （或 cursor 残留含完整请求）时一次 poll 即完成，免去
                    // Instant::now + 懒重臂判断 + select 钟仲裁——钟分支只在
                    // 真正挂起等待字节时才进入。poll_fn 借当前任务 waker 试
                    // 一次；Pending 再走慢路径（语义与原先逐请求仲裁一致）。
                    let fast = std::future::poll_fn(|cx| match read.as_mut().poll(cx) {
                        std::task::Poll::Ready(r) => std::task::Poll::Ready(Some(r)),
                        std::task::Poll::Pending => std::task::Poll::Ready(None),
                    })
                    .await;
                    match fast {
                        Some(result) => match result {
                            Ok(n) => Ok(n),
                            Err(err) => Err(Some(err.to_string())),
                        },
                        None => {
                            // 读阶段超时懒重臂（持续请求热路径）：每请求仍取一次
                            // Instant::now 判断，但距上次重臂不足 SLACK 时沿用现有
                            // armed deadline 跳过 reset——持续流量下空闲预算始终
                            // ≥ timeout-SLACK，空闲语义从「timeout 整」放宽为
                            // 「timeout-SLACK ~ timeout」（SLACK=min(timeout/4,1s)，
                            // 默认 10s 级超时下窗口偏差 <0.25s）。安全性：Sleep 已
                            // 触发 ⟹ now-last_rearm ≥ timeout ≥ SLACK，重臂条件必然
                            // 成立，不会把已触发的 Sleep 留给下一次 select 误杀活跃
                            // 连接。biased select 先读后钟，poll 顺序与 timeout()
                            // 等价；超时分支丢弃未完成的 read future，语义同 timeout
                            // 的超时路径。
                            let now = tokio::time::Instant::now();
                            if now.saturating_duration_since(last_rearm)
                                >= (request_timeout / 4).min(std::time::Duration::from_secs(1))
                            {
                                request_read_sleep.as_mut().reset(now + request_timeout);
                                last_rearm = now;
                            }
                            tokio::select! {
                                biased;
                                result = &mut read => match result {
                                    Ok(n) => Ok(n),
                                    Err(err) => Err(Some(err.to_string())),
                                },
                                _ = &mut request_read_sleep => Err(None),
                            }
                        }
                    }
                };
                let n = match outcome {
                    Ok(n) => {
                        #[cfg(feature = "bench-phases")]
                        bench_phases::add(&bench_phases::READ_PARSE_NS, t_read);
                        n
                    }
                    // 对端在本请求尚无任何字节时正常关闭（keep-alive 空闲
                    // 断连）：静默结束连接，不记错误日志、不回包
                    Err(Some(ref err_msg)) if err_msg.contains("idle connection closed") => {
                        break;
                    }
                    Err(Some(err_msg)) => {
                        eprintln!("[potato] request parse error: {err_msg}");
                        let mut res = if err_msg.contains("request body too large") {
                            HttpResponse::text("Payload Too Large").with_status(413)
                        } else if err_msg.contains("Expect header") {
                            HttpResponse::html("Expectation Failed").with_status(417)
                        } else if err_msg.contains("unsupported Transfer-Encoding") {
                            HttpResponse::html("Unsupported Transfer-Encoding").with_status(501)
                        } else {
                            HttpResponse::bad_request("Bad Request")
                        };
                        res.add_header("Connection".into(), "close".into());
                        // 先冲刷此前积压的正常响应，再补错误响应，保住写序
                        let _ = batch.flush(&mut stream).await;
                        let _ = res
                            .write_to_stream(&mut stream, CompressMode::None, None)
                            .await;
                        break;
                    }
                    // Timed out waiting for a complete request: close the
                    // connection without a response.
                    Err(None) => {
                        // 超时出口：读 future 内嵌的冲刷若被超时掐断
                        // （如对端不读导致 writev 长时间挂起），批内待发
                        // 响应尚未落盘，关连接前补一次冲刷尝试（写失败静默、
                        // 连接随即销毁；与解析错误出口的冲刷同款，「任何阻塞
                        // 读前必冲刷」红线在超时路径同样成立）。
                        if batch.has_pending() {
                            let _ = batch.flush(&mut stream).await;
                        }
                        break;
                    }
                };
                req.client_addr = Some(client_addr);
                let cmode = if conn_ctx.disable_compress {
                    CompressMode::None
                } else {
                    req.get_header_accept_encoding()
                };
                let conn = req.get_header_connection();
                // 静态 103 Early Hints（注册时预构建字节，opt-in）：先冲刷
                // 此前积压响应保写序，再对 1.1 GET/HEAD 直写中间响应。
                if let Some(eh) = early_hint_bytes {
                    if req.version >= 11
                        && matches!(req.method, HttpMethod::GET | HttpMethod::HEAD)
                    {
                        if batch.has_pending() && batch.flush(&mut stream).await.is_err() {
                            break;
                        }
                        if stream.write_all(eh).await.is_err() {
                            break;
                        }
                    }
                }
                // 静态响应模板快路径：未登记模板时原子开关短路，零开销。
                // 命中门控（GET、keep-alive、无压缩协商、无请求体）→ 跳过
                // 管线分发与序列化，预构造字节补当前 Date 写出。
                if STATIC_TEMPLATES_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
                    && tpl_allowed
                    && cmode == CompressMode::None
                    && conn == HttpConnection::KeepAlive
                    && req.method == HttpMethod::GET
                    && req.body.is_empty()
                {
                    if let Some((prefix, suffix)) =
                        static_template_pieces(&req.url_path, req.method)
                    {
                        let direct = !batch.has_pending() && cursor.consumed_to_end(n);
                        tpl_scratch.clear();
                        tpl_scratch.extend_from_slice(prefix);
                        // 空后缀 = ultraspeed 形态（无 Date 头），整段静态
                        // 直出；非空后缀补当前日期后再接尾段
                        if !suffix.is_empty() {
                            tpl_scratch.extend_from_slice(crate::full::now_http_date_bytes());
                        }
                        tpl_scratch.extend_from_slice(suffix);
                        if direct {
                            if stream.write_all(&tpl_scratch).await.is_err() {
                                break;
                            }
                        } else {
                            match batch.queue_bytes(&tpl_scratch) {
                                QueueOutcome::Queued => {
                                    if batch.should_flush()
                                        && batch.flush(&mut stream).await.is_err()
                                    {
                                        break;
                                    }
                                }
                                QueueOutcome::Direct => {
                                    if batch.flush(&mut stream).await.is_err() {
                                        break;
                                    }
                                    if stream.write_all(&tpl_scratch).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        cursor.advance(n);
                        continue;
                    }
                }
                // RFC 9298 §3.2 / RFC 9484 §4：CONNECT-UDP / CONNECT-IP 的
                // h1 形态是 GET + Connection: Upgrade + Upgrade:
                // connect-udp|connect-ip 的升级握手，与 websocket 升级同一
                // 拦截位；未命中注册表则按普通请求走管线。
                #[cfg(feature = "masque")]
                let capsule_upgrade = conn == HttpConnection::Upgrade
                    && masque::capsule_upgrade_protocol(&req).is_some();
                #[cfg(not(feature = "masque"))]
                let capsule_upgrade = false;
                if conn == HttpConnection::Upgrade && (req.is_websocket() || capsule_upgrade) {
                    // 升级握手续接同一 socket：先冲刷此前积压的响应，保写序
                    if batch.flush(&mut stream).await.is_err() {
                        break;
                    }
                    let stream = Arc::new(Mutex::new(stream));
                    req.stream = Some(Arc::clone(&stream));
                    let mut res = PipeContext::handle_request(conn_ctx.as_ref(), &mut req, 0).await;
                    if req.stream.is_none() {
                        // upgrade_websocket already took the stream and wrote
                        // the 101 handshake; the socket now speaks the
                        // upgraded protocol and must not receive an HTTP
                        // response.
                        break;
                    }
                    if conn != HttpConnection::KeepAlive {
                        res.add_header("Connection".into(), "close".into());
                    }
                    let mut stream_guard = stream.lock().await;
                    if res
                        .write_to_stream(&mut stream_guard, cmode, Some(req.method))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    break;
                }
                // CONNECT 隧道接管：附着连接流后分发，隧道处理器经
                // upgrade_tunnel/connect_tunnel_to 拿走流（200 已由处理器
                // 写出）；分发返回后 req.stream 残留（未接管，如 501 回落）
                // 则 take 回唯一引用写出响应并关连接。接管形态下连接不再
                // 讲 HTTP，直接终止。
                if req.method == HttpMethod::CONNECT {
                    if batch.flush(&mut stream).await.is_err() {
                        break;
                    }
                    // 单引用 Arc 附流：隧道处理器 take 后即唯一引用，可
                    // 还原 owned 流拆读写半部（见 upgrade_tunnel）
                    req.stream = Some(Arc::new(Mutex::new(stream)));
                    let mut res = PipeContext::handle_request(conn_ctx.as_ref(), &mut req, 0).await;
                    if let Some(stream_arc) = req.stream.take() {
                        let mut stream_guard = stream_arc.lock().await;
                        if res
                            .write_to_stream(
                                &mut stream_guard,
                                CompressMode::None,
                                Some(req.method),
                            )
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    break;
                }
                #[cfg(feature = "bench-phases")]
                let t_dispatch = std::time::Instant::now();
                // gRPC-Web h1 拦截点：content-type 是 grpc-web 家族且路径
                // 在 gRPC 注册表内才接管；原生 gRPC（application/grpc）在
                // h1 上不算 gRPC 请求，与未命中路径一并回落普通管线。
                #[cfg(feature = "grpc")]
                let mut res = match crate::grpc::try_handle_h1(conn_ctx.as_ref(), &mut req).await {
                    Some(res) => res,
                    None => PipeContext::handle_request(conn_ctx.as_ref(), &mut req, 0).await,
                };
                #[cfg(not(feature = "grpc"))]
                let mut res = PipeContext::handle_request(conn_ctx.as_ref(), &mut req, 0).await;
                #[cfg(feature = "bench-phases")]
                bench_phases::add(&bench_phases::DISPATCH_NS, t_dispatch);
                if conn != HttpConnection::KeepAlive {
                    res.add_header("Connection".into(), "close".into());
                }
                // 批合并（流水线感知直写快路径）：
                // 批空且 buf 已被当前请求耗尽（buf.len()==n，纯字节比较零解析
                // 成本，keep-alive 单请求常态）→ 响应直写，退化为独立读写：
                // write_to_stream 走栈上头块+头体两段零拷贝 writev，省掉
                // as_bytes 堆分配+头体 memcpy 和批处理往返；否则照旧入队
                // 攒批，冲刷交给 should_flush / 循环头守卫 /
                // 关闭路径（流水线批次仍单 write 合并打包含末尾响应，不拆批）。
                // 写序安全：批空直写不可能乱序；入队后的冲刷时机由解析读
                // 路径内嵌冲刷兜底（buf 不含完整请求时下一步读可能阻塞或
                // 触发 100-Continue 插写，读路径会先冲刷）。
                let direct_write = !batch.has_pending()
                    && cursor.consumed_to_end(n)
                    && matches!(&res.body, HttpResponseBody::Data(d) if d.len() <= BATCH_MAX_PAYLOAD);
                #[cfg(feature = "bench-phases")]
                let t_write = std::time::Instant::now();
                if direct_write {
                    if res
                        .write_to_stream(&mut stream, cmode, Some(req.method))
                        .await
                        .is_err()
                    {
                        break;
                    }
                } else {
                    match batch.queue_response(&res, cmode, Some(req.method)) {
                        QueueOutcome::Queued => {
                            if batch.should_flush() && batch.flush(&mut stream).await.is_err() {
                                break;
                            }
                        }
                        QueueOutcome::Direct => {
                            if batch.flush(&mut stream).await.is_err() {
                                break;
                            }
                            if res
                                .write_to_stream(&mut stream, cmode, Some(req.method))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                // 响应内存归还线程本地池（每请求热路径）：头表/体缓冲已
                // 序列化完毕，mem::take 后 res 以空默认成员 drop 零成本。
                // 靠后于全部写路径，此时 res 不再被引用。
                #[cfg(feature = "bench-phases")]
                {
                    bench_phases::add(&bench_phases::WRITE_NS, t_write);
                    bench_phases::REQUESTS.fetch_add(1, Ordering::Relaxed);
                }
                res.recycle_into_pool();
                cursor.advance(n);
                if conn != HttpConnection::KeepAlive {
                    // 连接关闭前冲刷最后的待发响应
                    if batch.flush(&mut stream).await.is_err() {
                        break;
                    }
                    break;
                }
            }
        });
    }

    #[cfg(feature = "tls")]
    fn tls_acceptor_with_alpn(
        cert_file: &str,
        key_file: &str,
        alpn: Option<Vec<Vec<u8>>>,
    ) -> anyhow::Result<TlsAcceptor> {
        init_rustls_crypto_provider();

        let certs = CertificateDer::pem_file_iter(cert_file)?.collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_file(key_file)?;
        let provider = crate::crypto::default_crypto_provider_arc();
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
        if let Some(alpn) = alpn {
            config.alpn_protocols = alpn;
        }
        Ok(TlsAcceptor::from(Arc::new(config)))
    }

    async fn serve_http_impl(&mut self) -> anyhow::Result<()> {
        #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
        self.pipe_ctx.init_jemalloc_if_configured()?;

        let addr: SocketAddr = self.addr.parse()?;
        // 静态模板表预热：强制初始化并收集宏自动登记条目（幂等）
        static_templates_prepare();
        // gRPC 注册表预热：收集 inventory 条目并做 gRPC/HTTP 路径冲突检测
        #[cfg(feature = "grpc")]
        crate::grpc::startup_prepare();
        let pipe_ctx = Arc::clone(&self.pipe_ctx);

        // 每核 current-thread 拓扑（plain h1 release 默认启用，2026-12-16：
        // 闭环压测实证吞吐约束在「每请求唤醒延迟链」而非服务端 CPU 饱和——
        // 本机 20 核 d1 三档并发 per-core 比共享监听 +8.4%/+13.4%/+13.7%
        // （360k/450k/474k vs 332k/396k/416k QPS），debug 构建保持共享监听
        // 便于调试）。环境变量 POTATO_PER_CORE 显式覆盖（=0 关闭，其余值
        // 含 =1 开启）。默认形态为中央 accept 分发（serve_per_core_dispatched，
        // 无 SO_REUSEPORT 依赖、连接按 round-robin 均衡分布）；POTATO_PER_CORE_
        // BALANCED=0 显式退回 SO_REUSEPORT 形态（内核四元组哈希分配忙闲不均：
        // 实测 64 连接 20 worker 有 6 个全空闲、最忙/中位 2.6 倍）。
        if Self::per_core_enabled_with_default(!cfg!(debug_assertions)) {
            let handle_conn: PerCoreConnHandler = Arc::new(|pipe_ctx, client_addr, stream| {
                Self::spawn_http1_connection(pipe_ctx, client_addr, HttpStream::from_tcp(stream));
            });
            if Self::per_core_balanced_dispatch() || !Self::reuseport_supported() {
                // 分发形态不依赖 SO_REUSEPORT，各平台统一可用
                return Self::serve_per_core_dispatched(addr, pipe_ctx, handle_conn).await;
            }
            return Self::serve_per_core(addr, pipe_ctx, handle_conn).await;
        }

        Self::start_session_cache_cleanup();

        let listener = bind_reuse_listener(addr, self.reuse_port).await?;

        loop {
            let (stream, client_addr) = listener.accept().await?;
            _ = stream.set_nodelay(true);
            Self::spawn_http1_connection(
                Arc::clone(&pipe_ctx),
                client_addr,
                HttpStream::from_tcp(stream),
            );
        }
    }

    fn per_core_enabled() -> bool {
        Self::per_core_enabled_with_default(!cfg!(debug_assertions))
    }

    /// 每核拓扑开关：POTATO_PER_CORE 显式设置优先（=0 关闭，其余值含 =1
    /// 开启）；未设置时取调用方按协议入口给的默认值。默认值分化依据
    /// （2026-12-16 修订，推翻 2026-12-09「plain h1 默认共享」的结论）：
    /// 闭环压测的吞吐上限在「每请求唤醒延迟链」而非服务端 CPU 饱和——
    /// per-core 连接终身单线程亲和（无 run-queue 原子操作与跨线程唤醒），
    /// 本机 20 核 d1 三档并发吞吐 +8.4%/+13.4%/+13.7%，代价是 CPU/req 略高
    /// （SO_REUSEPORT 哈希不均导致连接在 worker 间分布偏斜，CPU 侧重于忙
    /// worker 缓存压力）；该偏斜由默认的分发形态（per_core_balanced_dispatch）
    /// 消除。plain h1 release 默认启用，debug 保持共享监听便于调试；
    /// TLS/h2 入口维持 release 默认启用（握手与长连接 worker 亲和的既有
    /// ABBA 优势 TLS d1 +32~36%/d8 +13% 保持）。
    fn per_core_enabled_with_default(default_enabled: bool) -> bool {
        if let Some(v) = std::env::var_os("POTATO_PER_CORE") {
            return v != *std::ffi::OsStr::new("0");
        }
        default_enabled
    }

    /// 每核拓扑形态开关：POTATO_PER_CORE_BALANCED 显式设置优先（=0 退回
    /// SO_REUSEPORT 形态，其余值含 =1 用中央 accept 分发形态）；未设置时
    /// 默认分发形态。分发形态把连接分配从「内核四元组哈希」换成「中央
    /// accept 线程 round-robin 均衡投递」，消除内核哈希忙闲不均（实测 64
    /// 连接 20 worker 有 6 个 worker 全空闲），闭环压测吞吐以最忙 worker
    /// 的队列延迟为上限，均衡分布直接抬升该上限。
    fn per_core_balanced_dispatch() -> bool {
        if let Some(v) = std::env::var_os("POTATO_PER_CORE_BALANCED") {
            return v != *std::ffi::OsStr::new("0");
        }
        true
    }

    fn per_core_worker_count() -> usize {
        std::env::var("POTATO_PER_CORE_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            })
    }

    /// per-core 内核协同（Linux，实验，POTATO_PER_CORE_PIN=1 启用）：
    /// 把当前 worker 线程绑到进程可用核列表的第 `worker_idx` 核，返回
    /// 该核号（供 listener SO_INCOMING_CPU 配套）。读取 sched_getaffinity
    /// 掩码而非直接用 worker_idx，保证 taskset 段位（如 20-31）下映射正确。
    /// env 未启用或系统调用失败返回 None（不绑核）。
    #[cfg(target_os = "linux")]
    fn pin_worker_cpu(worker_idx: usize) -> Option<u32> {
        if std::env::var_os("POTATO_PER_CORE_PIN").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return None;
        }
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return None;
            }
            let mut picked = None;
            let mut seen = 0usize;
            for cpu in 0..libc::CPU_SETSIZE as usize {
                if libc::CPU_ISSET(cpu, &set) {
                    if seen == worker_idx {
                        picked = Some(cpu);
                        break;
                    }
                    seen += 1;
                }
            }
            let cpu = picked?;
            let mut pin: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu, &mut pin);
            if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &pin) != 0 {
                return None;
            }
            Some(cpu as u32)
        }
    }

    /// 每核 current-thread 拓扑（SO_REUSEPORT 形态）：每工作线程一个独立
    /// current-thread runtime 与 SO_REUSEPORT 监听，accept 与该连接全部
    /// 请求-响应处理终身留在同一线程（tokio 多线程调度器的 run-queue
    /// 原子操作与跨线程唤醒全部消失，线程本地池命中率 100%）。
    ///
    /// 默认形态已切换为中央 accept 分发（[`Self::serve_per_core_dispatched`]，
    /// 消除内核四元组哈希分配忙闲不均）；仅 POTATO_PER_CORE_BALANCED=0 时
    /// 才进入本函数的 SO_REUSEPORT 形态，供形态对照与回退使用。
    ///
    /// `handle_conn` 决定每连接的处理入口（同步调用，内部自行派发任务）：
    /// http1 直入 [`Self::spawn_http1_connection`]，TLS/h2 入口先握手再分派，
    /// 握手任务落在本 worker 的本地 runtime（accept 不被握手阻塞）。
    ///
    /// 停机语义：本 future 挂起在「全部 worker 退出」通知上，不阻塞调用方
    /// 执行器线程；被 [`Self::finish_serve`] 的 select 丢弃时 stop 发送端
    /// 释放，各 worker 的 `changed()` 解除阻塞并退出 accept 循环。
    /// 全部 worker 绑定失败时报错返回，与共享拓扑的绑定失败语义对齐。
    pub(crate) async fn serve_per_core(
        addr: SocketAddr,
        pipe_ctx: Arc<PipeContext>,
        handle_conn: PerCoreConnHandler,
    ) -> anyhow::Result<()> {
        if Self::per_core_balanced_dispatch() {
            return Self::serve_per_core_dispatched(addr, pipe_ctx, handle_conn).await;
        }
        let workers = Self::per_core_worker_count();
        // 保活到本 future 结束：被 select 丢弃时释放，触发各 worker 退出
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        // worker 退出计数：最后一个退出者发一次通知；守卫保证绑定失败等
        // 提前返回路径也计入，避免等待挂死
        let exit_state = Arc::new((
            std::sync::atomic::AtomicUsize::new(workers),
            tokio::sync::Notify::new(),
        ));
        let bind_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = Vec::with_capacity(workers);
        for worker_idx in 0..workers {
            let pipe_ctx = Arc::clone(&pipe_ctx);
            let handle_conn = Arc::clone(&handle_conn);
            let stop_rx = stop_rx.clone();
            let exit_state = Arc::clone(&exit_state);
            let bind_failed = Arc::clone(&bind_failed);
            let handle = std::thread::Builder::new()
                .name(format!("potato-core-{worker_idx}"))
                .spawn(move || {
                    let _exit_guard = WorkerExitGuard(exit_state);
                    // 内核协同（实验）：POTATO_PER_CORE_PIN=1 时绑核 + listener
                    // SO_INCOMING_CPU 同核（RX 软中断与 worker 同核）
                    #[cfg(target_os = "linux")]
                    let pin_cpu = Self::pin_worker_cpu(worker_idx);
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            eprintln!("[potato] per-core runtime build failed: {e}");
                            return;
                        }
                    };
                    rt.block_on(async move {
                        #[cfg(target_os = "linux")]
                        let listener = match bind_reuse_listener_pinned(addr, true, pin_cpu).await {
                            Ok(l) => l,
                            Err(e) => {
                                eprintln!("[potato] per-core bind failed: {e}");
                                bind_failed.store(true, std::sync::atomic::Ordering::Release);
                                return;
                            }
                        };
                        #[cfg(not(target_os = "linux"))]
                        let listener = match bind_reuse_listener(addr, true).await {
                            Ok(l) => l,
                            Err(e) => {
                                eprintln!("[potato] per-core bind failed: {e}");
                                bind_failed.store(true, std::sync::atomic::Ordering::Release);
                                return;
                            }
                        };
                        if worker_idx == 0 {
                            // SessionCache 清理任务挂在 0 号 worker 的 runtime 上
                            Self::start_session_cache_cleanup();
                        }
                        let mut stop_rx = stop_rx;
                        loop {
                            let (stream, client_addr) = tokio::select! {
                                accepted = listener.accept() => match accepted {
                                    Ok(v) => v,
                                    Err(e) => {
                                        eprintln!("[potato] per-core accept error: {e}");
                                        break;
                                    }
                                },
                                // serve future 被丢弃（停机信号）→ 发送端释放
                                _ = stop_rx.changed() => break,
                            };
                            _ = stream.set_nodelay(true);
                            handle_conn(Arc::clone(&pipe_ctx), client_addr, stream);
                        }
                    });
                })
                .expect("spawn per-core worker thread");
            handles.push(handle);
        }
        drop(stop_rx);
        exit_state.1.notified().await;
        if bind_failed.load(std::sync::atomic::Ordering::Acquire) {
            // 走到这里意味着全部 worker 已退出且有人绑定失败
            anyhow::bail!("per-core topology: all workers failed to bind {addr}");
        }
        for handle in handles {
            let _ = handle.join();
        }
        Ok(())
    }

    /// 每核 current-thread 拓扑（中央 accept 分发形态，全平台统一默认）：
    /// 单个监听 socket + 专用 accept 线程，收取的连接按 round-robin 分发到
    /// N 个 per-core current-thread runtime，连接终身钉死在单一 runtime——
    /// 无工作窃取、无跨线程唤醒。与 actix-server 的专用 accept 线程 +
    /// worker 单线程 runtime 拓扑同构；相比 SO_REUSEPORT 形态去掉了对内核
    /// 四元组哈希负载均衡的依赖（内核哈希忙闲不均：实测 64 连接 20 worker
    /// 有 6 个全空闲、最忙/中位 2.6 倍）。
    ///
    /// accept 采用非阻塞轮询 + 1ms 空闲小睡：新连接风暴期间连续 drain 不
    /// 睡眠，空闲期以每毫秒一次的廉价轮询换取停机信号的可响应性（连接
    /// 建立是一次性成本，闭环/长连接场景该延迟不进请求路径）。
    ///
    /// 停机语义与 [`Self::serve_per_core`] 对齐：serve future 被丢弃时
    /// stop 发送端释放，accept 线程退出、队列发送端随之清空，各 worker
    /// recv 结束退出；全部线程计入退出计数，最后一个退出者唤醒等待端。
    pub(crate) async fn serve_per_core_dispatched(
        addr: SocketAddr,
        pipe_ctx: Arc<PipeContext>,
        handle_conn: PerCoreConnHandler,
    ) -> anyhow::Result<()> {
        let workers = Self::per_core_worker_count();
        // 保活到本 future 结束：被 select 丢弃时释放，触发 accept/worker 退出
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        // 退出计数 = worker 线程 + accept 线程
        let exit_state = Arc::new((
            std::sync::atomic::AtomicUsize::new(workers + 1),
            tokio::sync::Notify::new(),
        ));
        let std_listener = bind_std_listener(addr)?;

        // per-worker 有界分发队列（连接在队列中等待期间不占用任何 runtime）
        let mut rxs = Vec::with_capacity(workers);
        let mut txs = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (tx, rx) = tokio::sync::mpsc::channel::<(std::net::TcpStream, SocketAddr)>(1024);
            txs.push(tx);
            rxs.push(rx);
        }

        let mut handles = Vec::with_capacity(workers);
        for worker_idx in 0..workers {
            let pipe_ctx = Arc::clone(&pipe_ctx);
            let handle_conn = Arc::clone(&handle_conn);
            let exit_state = Arc::clone(&exit_state);
            let mut rx = rxs.remove(0);
            let handle = std::thread::Builder::new()
                .name(format!("potato-core-{worker_idx}"))
                .spawn(move || {
                    let _exit_guard = WorkerExitGuard(exit_state);
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            eprintln!("[potato] per-core runtime build failed: {e}");
                            return;
                        }
                    };
                    rt.block_on(async move {
                        if worker_idx == 0 {
                            // SessionCache 清理任务挂在 0 号 worker 的 runtime 上
                            Self::start_session_cache_cleanup();
                        }
                        while let Some((std_stream, client_addr)) = rx.recv().await {
                            // 接受端已设非阻塞；from_std 必须在目标 runtime 内调用
                            // （注册到本 worker 的 IO driver，连接终身同线程）
                            let stream =
                                match tokio::net::TcpStream::from_std(std_stream) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        eprintln!("[potato] per-core conn register failed: {e}");
                                        continue;
                                    }
                                };
                            handle_conn(Arc::clone(&pipe_ctx), client_addr, stream);
                        }
                    });
                })
                .expect("spawn per-core worker thread");
            handles.push(handle);
        }

        // 专用 accept 线程：round-robin try_send，全部队列满时阻塞投递兜底
        // （accept 线程暂歇形成自然背压）；非 WouldBlock 错误退出循环。
        {
            let exit_state = Arc::clone(&exit_state);
            let stop_rx = stop_rx.clone();
            let handle = std::thread::Builder::new()
                .name("potato-accept".to_string())
                .spawn(move || {
                    let _exit_guard = WorkerExitGuard(exit_state);
                    let _ = std_listener.set_nonblocking(true);
                    let mut next = 0usize;
                    loop {
                        match std_listener.accept() {
                            Ok((stream, client_addr)) => {
                                let _ = stream.set_nodelay(true);
                                let _ = stream.set_nonblocking(true);
                                // Option 承载投递失败时的连接回收（round-robin 换 worker 重试）
                                let mut item = Some((stream, client_addr));
                                for _ in 0..txs.len() {
                                    let Some(v) = item.take() else { break };
                                    next = (next + 1) % txs.len();
                                    match txs[next].try_send(v) {
                                        Ok(()) => break,
                                        Err(tokio::sync::mpsc::error::TrySendError::Full(w)) => {
                                            item = Some(w);
                                        }
                                        // 该 worker 已退出（极端场景）：取回连接换下一个投递
                                        Err(tokio::sync::mpsc::error::TrySendError::Closed(w)) => {
                                            item = Some(w);
                                        }
                                    }
                                }
                                if let Some(v) = item {
                                    // 全队列满：阻塞投递兜底（accept 线程暂歇形成自然背压）
                                    if txs[next].blocking_send(v).is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                // 停机信号或发送端全部释放 → 退出
                                if stop_rx.has_changed().unwrap_or(true) {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            Err(e) => {
                                eprintln!("[potato] per-core accept error: {e}");
                                break;
                            }
                        }
                    }
                })
                .expect("spawn per-core accept thread");
            handles.push(handle);
        }
        drop(stop_rx);
        exit_state.1.notified().await;
        for handle in handles {
            let _ = handle.join();
        }
        Ok(())
    }

    #[cfg(feature = "tls")]
    async fn serve_https_impl(&mut self, cert_file: &str, key_file: &str) -> anyhow::Result<()> {
        #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
        self.pipe_ctx.init_jemalloc_if_configured()?;

        let addr: SocketAddr = self.addr.parse()?;
        // 静态模板表预热：强制初始化并收集宏自动登记条目（幂等）
        static_templates_prepare();
        // gRPC 注册表预热（TLS h1 上的 gRPC-Web 拦截点同源）
        #[cfg(feature = "grpc")]
        crate::grpc::startup_prepare();

        // 每核 current-thread 拓扑（实验）：TLS 握手任务同样
        // 落在 worker 本地 runtime（accept 不被握手阻塞），握手完成后的
        // 请求-响应处理终身单线程。平台不支持 SO_REUSEPORT 时静默回退
        // 共享监听拓扑。
        if Self::per_core_enabled() && Self::reuseport_supported() {
            let acceptor = Self::tls_acceptor_with_alpn(cert_file, key_file, None)?;
            let pipe_ctx = Arc::clone(&self.pipe_ctx);
            let handle_conn: PerCoreConnHandler =
                Arc::new(move |pipe_ctx, client_addr, stream| {
                    let acceptor = acceptor.clone();
                    // 握手阶段不占连接配额（真正的连接由内层
                    // spawn_http1_connection 计数）
                    let conn_ctx = Arc::clone(&pipe_ctx);
                    Self::spawn_connection_untracked(&pipe_ctx, async move {
                        // Bound the TLS handshake so clients can't hold handshake
                        // state open indefinitely.
                        let handshake = tokio::time::timeout(
                            crate::global_config::ServerConfig::get_tls_handshake_timeout().await,
                            acceptor.accept(stream),
                        )
                        .await;
                        let stream = match handshake {
                            Ok(Ok(stream)) => stream,
                            _ => return,
                        };
                        Self::spawn_http1_connection(
                            conn_ctx,
                            client_addr,
                            HttpStream::from_server_tls(stream),
                        );
                    });
                });
            return Self::serve_per_core(addr, pipe_ctx, handle_conn).await;
        }

        // Windows 无 SO_REUSEPORT：TLS 同样走专用 accept 线程 + worker
        // current-thread runtime 拓扑（握手任务落 worker 本地 runtime）。
        #[cfg(windows)]
        if Self::per_core_enabled() {
            let acceptor = Self::tls_acceptor_with_alpn(cert_file, key_file, None)?;
            let pipe_ctx = Arc::clone(&self.pipe_ctx);
            let handle_conn: PerCoreConnHandler =
                Arc::new(move |pipe_ctx, client_addr, stream| {
                    let acceptor = acceptor.clone();
                    // 握手阶段不占连接配额（真正的连接由内层
                    // spawn_http1_connection 计数）
                    let conn_ctx = Arc::clone(&pipe_ctx);
                    Self::spawn_connection_untracked(&pipe_ctx, async move {
                        let handshake = tokio::time::timeout(
                            crate::global_config::ServerConfig::get_tls_handshake_timeout().await,
                            acceptor.accept(stream),
                        )
                        .await;
                        let stream = match handshake {
                            Ok(Ok(stream)) => stream,
                            _ => return,
                        };
                        Self::spawn_http1_connection(
                            conn_ctx,
                            client_addr,
                            HttpStream::from_server_tls(stream),
                        );
                    });
                });
            return Self::serve_per_core_dispatched(addr, pipe_ctx, handle_conn).await;
        }

        let listener = bind_reuse_listener(addr, self.reuse_port).await?;
        let acceptor = Self::tls_acceptor_with_alpn(cert_file, key_file, None)?;
        let pipe_ctx = Arc::clone(&self.pipe_ctx);

        loop {
            let (stream, client_addr) = listener.accept().await?;
            _ = stream.set_nodelay(true);
            let acceptor = acceptor.clone();
            let pipe_ctx2 = Arc::clone(&pipe_ctx);
            // 握手阶段不占连接配额（真正的连接由内层 spawn_http1_connection 计数）
            Self::spawn_connection_untracked(&pipe_ctx, async move {
                // Bound the TLS handshake so clients can't hold handshake
                // state open indefinitely.
                let handshake = tokio::time::timeout(
                    crate::global_config::ServerConfig::get_tls_handshake_timeout().await,
                    acceptor.accept(stream),
                )
                .await;
                let stream = match handshake {
                    Ok(Ok(stream)) => stream,
                    _ => return,
                };
                Self::spawn_http1_connection(
                    pipe_ctx2,
                    client_addr,
                    HttpStream::from_server_tls(stream),
                );
            });
        }
    }

    #[cfg(feature = "acme")]
    async fn serve_acme_impl(&mut self) -> anyhow::Result<()> {
        #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
        self.pipe_ctx.init_jemalloc_if_configured()?;

        let addr: SocketAddr = self.addr.parse()?;
        let listener = bind_reuse_listener(addr, self.reuse_port).await?;
        let challenge_listener = self
            .acme_challenge_listener
            .take()
            .ok_or_else(|| anyhow::anyhow!("ACME HTTP-01 listener not initialized"))?;
        let acme_acceptor = self
            .acme_acceptor
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("ACME acceptor not initialized"))?;
        let pipe_ctx = Arc::clone(&self.pipe_ctx);
        let acme_manager = self
            .acme_manager
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("ACME manager not initialized"))?;
        let acme_manager_clone = acme_manager.clone();

        loop {
            tokio::select! {
                accepted = challenge_listener.accept() => {
                    let (stream, _) = accepted?;
                    _ = stream.set_nodelay(true);
                    let acme_manager2 = acme_manager_clone.clone();
                    Self::spawn_connection(&pipe_ctx, async move {
                        Self::handle_acme_challenge_only(acme_manager2, stream).await;
                    });
                }
                accepted = listener.accept() => {
                    let (stream, client_addr) = accepted?;
                    _ = stream.set_nodelay(true);
                    let acceptor = acme_acceptor.get_acceptor().await;
                    let pipe_ctx2 = Arc::clone(&pipe_ctx);
                    let acme_manager2 = acme_manager_clone.clone();
                    let acceptor_clone = acceptor.clone();

                    // 握手阶段不占连接配额（真正的连接由内层
                    // handle_acme_or_normal → spawn_http1_connection 计数）
                    Self::spawn_connection_untracked(&pipe_ctx, async move {
                        let handshake = tokio::time::timeout(
                            crate::global_config::ServerConfig::get_tls_handshake_timeout().await,
                            acceptor_clone.accept(stream),
                        )
                        .await;
                        let stream = match handshake {
                            Ok(Ok(stream)) => stream,
                            _ => return,
                        };

                        Self::handle_acme_or_normal(
                            pipe_ctx2,
                            client_addr,
                            HttpStream::from_server_tls(stream),
                            &acme_manager2,
                        )
                        .await;
                    });
                }
            }
        }
    }

    /// ACME HTTP-01 挑战响应构造（两处挑战入口共用）：按 token 查活跃挑战，
    /// 命中返回完整 200 响应串，未命中返回 None（调用方按各自语义收尾：
    /// 独立挑战口回 404，混合口回落正常请求路径）。
    #[cfg(feature = "acme")]
    async fn acme_challenge_response(
        acme_manager: &crate::acme::AcmeManager,
        token: &str,
    ) -> Option<String> {
        acme_manager
            .get_challenges()
            .await
            .into_iter()
            .find(|challenge| challenge.token == token)
            .map(|challenge| {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    challenge.key_authorization.len(),
                    challenge.key_authorization
                )
            })
    }

    #[cfg(feature = "acme")]
    async fn handle_acme_challenge_only(
        acme_manager: crate::acme::AcmeManager,
        mut stream: tokio::net::TcpStream,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut buf = vec![0u8; 4096];
        // 空闲/慢速连接同样受请求超时约束，防止占满全局连接配额
        let read = tokio::time::timeout(
            crate::global_config::ServerConfig::get_request_timeout().await,
            stream.read(&mut buf),
        )
        .await;
        let n = match read {
            Ok(Ok(n)) => n,
            _ => return,
        };
        if n == 0 {
            return;
        }
        let request = String::from_utf8_lossy(&buf);
        let token = request
            .split_whitespace()
            .nth(1)
            .and_then(|target| target.strip_prefix("/.well-known/acme-challenge/"))
            .unwrap_or_default()
            .split(['?', ' '])
            .next()
            .unwrap_or_default();

        if let Some(response) = Self::acme_challenge_response(&acme_manager, token).await {
            let _ = stream.write_all(response.as_bytes()).await;
            return;
        }

        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    }

    #[cfg(feature = "acme")]
    async fn handle_acme_or_normal(
        pipe_ctx: Arc<PipeContext>,
        client_addr: SocketAddr,
        mut stream: HttpStream,
        acme_manager: &crate::acme::AcmeManager,
    ) {
        let mut buf = vec![0u8; 4096];
        // 首读同样包请求超时，防止空闲连接永久占用连接槽
        let first_read = tokio::time::timeout(
            crate::global_config::ServerConfig::get_request_timeout().await,
            stream.read(&mut buf),
        )
        .await;
        let n = match first_read {
            Ok(Ok(n)) => n,
            _ => return,
        };

        if n == 0 {
            return;
        }

        let initial_data = String::from_utf8_lossy(&buf[..n]);
        if initial_data.contains("/.well-known/acme-challenge/") {
            if let Some(path_start) = initial_data.find("/.well-known/acme-challenge/") {
                let path_end = initial_data[path_start..]
                    .find(|c: char| c.is_whitespace() || c == ' ')
                    .map(|e| path_start + e)
                    .unwrap_or(initial_data.len());
                let full_path = &initial_data[path_start..path_end];
                let token = &full_path["/.well-known/acme-challenge/".len()..];

                if let Some(response) = Self::acme_challenge_response(acme_manager, token).await {
                    let _ = stream.write_all(response.as_bytes()).await;
                    return;
                }
            }
        }

        // WithPreRead 包装流：首读数据回塞流头部，交给标准 h1 处理
        Self::spawn_http1_connection(
            pipe_ctx,
            client_addr,
            HttpStream::with_pre_read(stream, buf[..n].to_vec()),
        );
    }
}

#[cfg(test)]
mod ultraspeed_template_tests {
    use super::*;
    use crate::global_config::{ServerConfig, ULTRASPEED_TEST_LOCK};

    /// ultraspeed 模式模板 pieces 形态锚：开关置位期构建的模板无 Date 头，
    /// 整段字节进前缀、后缀为空段（写出端据此跳过 Date 补插），响应形态
    /// 为「状态行 + Connection + Content-Length + body」；开关恢复后
    /// 的构建保持默认 Date 前缀/后缀两段结构。两阶段取测试锁串行化，防
    /// 并行翻开关测试对全局态交叉污染；唯一路径防模板缓存条目串扰。
    #[test]
    fn ultraspeed_then_default_template_pieces_forms() {
        const TPL_PATH_US: &str = "/__ultraspeed_tpl_pieces_test__";
        const TPL_PATH_DEF: &str = "/__default_tpl_pieces_test__";
        register_static_template(TPL_PATH_US, HttpMethod::GET, "tpl-body");
        register_static_template(TPL_PATH_DEF, HttpMethod::GET, "tpl-body");

        // 阶段一：开关置位期构建 → 全静态极简形态
        let us_pieces = std::cell::RefCell::new(None);
        {
            let _guard = ULTRASPEED_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ServerConfig::set_ultraspeed(true);
            *us_pieces.borrow_mut() = static_template_pieces(TPL_PATH_US, HttpMethod::GET);
            ServerConfig::set_ultraspeed(false);
        }
        let (us_prefix, us_suffix) = us_pieces
            .into_inner()
            .expect("registered template must resolve");
        assert!(
            us_suffix.is_empty(),
            "ultraspeed template must not need Date patching"
        );
        let text = String::from_utf8_lossy(us_prefix);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(!text.contains("Date: "));
        assert!(!text.contains("Server: "));
        assert!(!text.contains("Content-Type: "));
        assert!(!text.contains("Pragma"));
        assert!(!text.contains("Cache-Control"));
        assert!(!text.contains("Connection: "));
        assert!(text.contains("Content-Length: 8\r\n"));
        assert!(text.ends_with("\r\n\r\ntpl-body"));

        // 阶段二：开关还原后构建 → 默认 Date 前缀/后缀两段结构
        let def_pieces = std::cell::RefCell::new(None);
        {
            let _guard = ULTRASPEED_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *def_pieces.borrow_mut() = static_template_pieces(TPL_PATH_DEF, HttpMethod::GET);
        }
        let (def_prefix, def_suffix) = def_pieces
            .into_inner()
            .expect("registered template must resolve");
        assert!(
            !def_suffix.is_empty(),
            "default template must keep Date patching suffix"
        );
        assert!(
            String::from_utf8_lossy(def_prefix).ends_with("Date: "),
            "prefix must end at Date value start"
        );
    }
}
