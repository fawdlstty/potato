//! gRPC 服务注册表与分发接口。
//!
//! `#[potato::grpc]` 宏为每个服务实现生成：dyn-safe 分发包装 +
//! `LazyLock<Arc<dyn GrpcDispatch>>` 惰性实例 + `inventory::submit!`
//! 注册条目（`GrpcServiceFlag`）。本模块在首次使用时收集全部条目建表，
//! 并做 gRPC 路径与普通 HTTP 路由的启动期冲突检测。

use super::context::GrpcContext;
use super::status::{Result, Status};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::sync::mpsc;

/// 请求/响应消息的编解码形态（由请求 content-type 后缀协商）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageCodec {
    /// proto 二进制（默认）
    Proto,
    /// proto JSON（content-type `+json` 后缀）
    Json,
}

/// 分发的逻辑响应：单消息 / 服务端流（已编码的载荷字节）/ 错误。
///
/// 传输层（原生 h2 与 gRPC-Web）只负责加帧、压缩与 trailers，不关心
/// 具体消息类型；`MessageCodec` 决定载荷是 proto 二进制还是 JSON。
pub enum GrpcResponse {
    Message(Vec<u8>),
    /// 服务端流：逐消息载荷通道（tokio 标准 mpsc 接收端），发送端全部
    /// drop 后传输层收尾写 trailers
    Stream(mpsc::Receiver<Result<Vec<u8>>>),
    Error(Status),
}

impl std::fmt::Debug for GrpcResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GrpcResponse::Message(b) => write!(f, "GrpcResponse::Message({} bytes)", b.len()),
            GrpcResponse::Stream(_) => f.write_str("GrpcResponse::Stream(..)"),
            GrpcResponse::Error(s) => write!(f, "GrpcResponse::Error({s})"),
        }
    }
}

pub type BoxGrpcFuture<'a> = Pin<Box<dyn Future<Output = GrpcResponse> + Send + 'a>>;

pub(crate) type GrpcDispatchRef = Arc<dyn GrpcDispatch>;

/// dyn-safe 分发接口：宏生成的包装类型实现本 trait，全链路唯一一次
/// 装箱在此。路径表来自生成 trait 的 `GRPC_PATHS` 关联常量。
pub trait GrpcDispatch: Send + Sync + 'static {
    /// 本服务注册的全部方法路径（`/package.Service/Method`）。
    fn paths(&self) -> &'static [&'static str];
    /// 按路径分发：解帧后的单消息载荷进，逻辑响应出。
    fn dispatch(
        &self,
        path: &str,
        ctx: GrpcContext,
        codec: MessageCodec,
        payload: Vec<u8>,
    ) -> BoxGrpcFuture<'_>;
    /// 该路径是否为 client-streaming 方法（true = 请求侧走
    /// [`GrpcDispatch::dispatch_streaming`]，响应侧形态不变）。
    /// 默认 false（未覆盖即无 client-streaming 方法）。
    fn is_client_streaming(&self, _path: &str) -> bool {
        false
    }
    /// client-streaming 分发：解码前（原始帧载荷字节）的逐消息通道进，
    /// 逻辑响应出（unary 响应 = Message；bidi = Stream；错误 = Error，
    /// 响应写出与 unary/server-streaming 完全同形）。默认实现排空输入
    /// 并回 UNIMPLEMENTED。
    fn dispatch_streaming(
        &self,
        _path: &str,
        _ctx: GrpcContext,
        _codec: MessageCodec,
        requests: mpsc::Receiver<Result<Vec<u8>>>,
    ) -> BoxGrpcFuture<'_> {
        Box::pin(async move {
            let mut requests = requests;
            while requests.recv().await.is_some() {}
            GrpcResponse::Error(Status::unimplemented("no such grpc method"))
        })
    }
}

/// `inventory` 注册条目：路径表 + 惰性分发实例指针 + 转码规则表。属性里
/// 的构造表达式延迟到首次 gRPC/REST 请求才执行。
pub struct GrpcServiceFlag {
    pub paths: &'static [&'static str],
    pub dispatch: &'static LazyLock<Arc<dyn GrpcDispatch>>,
    /// `google.api.http` 转码规则（potato-build 生成的 trait 关联常量；
    /// 无注解服务为空表）
    pub transcoding: &'static [super::transcode::TranscodingRule],
}

impl GrpcServiceFlag {
    /// 无转码规则的服务（宏未升级前的形态保持可用）。
    pub const fn new(
        paths: &'static [&'static str],
        dispatch: &'static LazyLock<Arc<dyn GrpcDispatch>>,
    ) -> Self {
        GrpcServiceFlag { paths, dispatch, transcoding: &[] }
    }

    /// 带转码规则（`#[potato::grpc]` 宏生成的注册条目走本入口）。
    pub const fn with_transcoding(
        paths: &'static [&'static str],
        dispatch: &'static LazyLock<Arc<dyn GrpcDispatch>>,
        transcoding: &'static [super::transcode::TranscodingRule],
    ) -> Self {
        GrpcServiceFlag { paths, dispatch, transcoding }
    }
}

inventory::collect!(GrpcServiceFlag);

type ServiceMap = HashMap<&'static str, &'static GrpcServiceFlag>;

static GRPC_SERVICES: LazyLock<ServiceMap> = LazyLock::new(|| {
    let mut map: ServiceMap = HashMap::new();
    for flag in inventory::iter::<GrpcServiceFlag>() {
        for path in flag.paths {
            if map.insert(path, flag).is_some() {
                eprintln!(
                    "[potato] warning: duplicate gRPC path registration for {path}; the later one overwrites the earlier one"
                );
            }
            // 启动期冲突检测：gRPC 路径与普通 HTTP 路由同名即报错防歧义
            if crate::server::http_route_path_exists(path) {
                panic!(
                    "[potato] gRPC path `{path}` conflicts with an already registered HTTP route; \
                     gRPC paths live under `/package.Service/Method` and must not collide with plain HTTP paths"
                );
            }
        }
    }
    GRPC_ENABLED.store(!map.is_empty(), Ordering::Release);
    map
});

static GRPC_ENABLED: AtomicBool = AtomicBool::new(false);

/// 服务开始前强制初始化注册表（幂等）：收集 inventory 条目、执行
/// gRPC/HTTP 路径冲突检测。serve 入口统一调用。
pub(crate) fn startup_prepare() {
    LazyLock::force(&GRPC_SERVICES);
}

/// 注册表非空（存在 gRPC 服务）——拦截点的零成本短路开关。
/// `startup_prepare`（serve 入口统一调用）置位；inventory 条目是静态
/// 注册，服务开始后不可能新增，运行期只需读一个原子布尔。
#[inline]
pub(crate) fn grpc_enabled() -> bool {
    GRPC_ENABLED.load(Ordering::Acquire)
}

/// 路径查找（未命中即回落普通 HTTP 管线）：注册键为 dotted 形态
///（`/.pkg.Svc/Method`，potato 服务端口径），精确命中直返；标准 gRPC wire
/// 路径（`/pkg.Svc/Method`，tonic 客户端 / 浏览器 grpc-web / potato 生成
/// 客户端发射形态）未命中时试一次标准→dotted 回落——客户端双形态发射全部
/// 可达，dotted 直连原语义零变化。普通 HTTP 路径（无 `.Service/Method`
/// 结构）两次查询皆落空，行为不变。
pub(crate) fn lookup_dispatch(path: &str) -> Option<Arc<dyn GrpcDispatch>> {
    if let Some(flag) = GRPC_SERVICES.get(path) {
        return Some(Arc::clone(&**flag.dispatch) as Arc<dyn GrpcDispatch>);
    }
    if let Some(rest) = path.strip_prefix('/') {
        if !rest.starts_with('.') {
            if let Some(flag) = GRPC_SERVICES.get(format!("/.{rest}").as_str()) {
                return Some(Arc::clone(&**flag.dispatch) as Arc<dyn GrpcDispatch>);
            }
        }
    }
    None
}

/// 请求路径 -> dotted 注册键规范形态：分发实现（宏生成 match、手写
/// dispatch）统一按 dotted 形态收 path——标准 gRPC wire 形态的请求
/// （tonic 客户端 / 浏览器 grpc-web / potato 生成客户端发射）经 lookup
/// 回落命中后在此归一，宏生成的 `PATH_*` 常量 match 无需感知双形态；
/// dotted 直连幂等原样。
pub(crate) fn normalize_dispatch_path(path: &str) -> String {
    match path.strip_prefix('/') {
        Some(rest) if !rest.starts_with('.') => format!("/.{rest}"),
        _ => path.to_string(),
    }
}

/// 由注册条目取分发实例（惰性构造表达式在此强制执行；与 gRPC lookup 的
/// Arc 提升同语义）。转码路由命中后经此拿 dispatch。
pub(crate) fn lookup_dispatch_for_flag(flag: &GrpcServiceFlag) -> GrpcDispatchRef {
    Arc::clone(flag.dispatch) as Arc<dyn GrpcDispatch>
}

// ===== gRPC-JSON 转码路由表 =====

/// 一条已解析的转码路由：静态规则 + 惰性分发指针 + 运行期解析的模板段。
pub(crate) struct TranscodeRouteEntry {
    pub rule: &'static super::transcode::TranscodingRule,
    pub flag: &'static GrpcServiceFlag,
    pub segs: Vec<super::transcode::TemplateSeg>,
}

static TRANSCODING_ROUTES: LazyLock<Vec<TranscodeRouteEntry>> = LazyLock::new(|| {
    // 先强制 gRPC 注册表初始化（冲突检测先行执行，语义与 gRPC 路由一致）
    LazyLock::force(&GRPC_SERVICES);
    let mut out = Vec::new();
    for flag in inventory::iter::<GrpcServiceFlag>() {
        for rule in flag.transcoding {
            // 无变量模板与普通 HTTP 精确路由同名即冲突（转码拦截先于普通
            // 管线，静默遮蔽会吃掉用户路由）；动态模板无法静态判定，
            // 以「转码优先」口径运行（见 design.md）
            if !rule.template.contains('{') && !rule.template.contains("**")
                && crate::server::http_route_path_exists(rule.template)
            {
                panic!(
                    "[potato] gRPC transcoding template `{}` conflicts with an already registered HTTP route",
                    rule.template
                );
            }
            let segs = match super::transcode::parse_template(rule.template) {
                Ok(segs) => segs,
                Err(status) => panic!(
                    "[potato] gRPC transcoding template `{}` is invalid: {}",
                    rule.template, status.message
                ),
            };
            out.push(TranscodeRouteEntry { rule, flag, segs });
        }
    }
    out
});

/// 转码路由表（空表返回 None，供拦截点零成本短路）。
pub(crate) fn transcoding_routes() -> Option<&'static [TranscodeRouteEntry]> {
    let routes = &*TRANSCODING_ROUTES;
    (!routes.is_empty()).then_some(routes.as_slice())
}

/// 转码路由可能命中（拦截点的廉价预判：表非空 + 可转码方法）。h2 拦截
/// 门用它放行 GET/PUT/PATCH/DELETE 等非 POST 请求进 grpc 拦截层。
pub(crate) fn transcode_may_handle(method: Option<&str>, path: &str) -> bool {
    let Some(method) = method else {
        return false;
    };
    let Some(routes) = transcoding_routes() else {
        return false;
    };
    routes
        .iter()
        .any(|e| e.rule.http_method == method && super::transcode::path_may_match(&e.segs, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoDispatch;

    impl GrpcDispatch for EchoDispatch {
        fn paths(&self) -> &'static [&'static str] {
            &["/test.pkg.Echo/Echo"]
        }
        fn dispatch(
            &self,
            _path: &str,
            _ctx: GrpcContext,
            _codec: MessageCodec,
            mut payload: Vec<u8>,
        ) -> BoxGrpcFuture<'_> {
            payload.extend_from_slice(b"!");
            Box::pin(async move { GrpcResponse::Message(payload) })
        }
    }

    static ECHO_DISPATCH: LazyLock<Arc<dyn GrpcDispatch>> =
        LazyLock::new(|| Arc::new(EchoDispatch) as Arc<dyn GrpcDispatch>);

    inventory::submit! {
        GrpcServiceFlag::new(&["/test.pkg.Echo/Echo"], &ECHO_DISPATCH)
    }

    #[test]
    fn registry_collects_inventory_entries() {
        startup_prepare();
        assert!(grpc_enabled());
        let d = lookup_dispatch("/test.pkg.Echo/Echo").expect("echo service registered");
        assert_eq!(d.paths(), &["/test.pkg.Echo/Echo"]);
        assert!(lookup_dispatch("/test.pkg.Echo/Nope").is_none());
    }

    /// 仅注册 dotted 键的服务：标准 gRPC wire 路径经标准→dotted 回落命中；
    /// dotted 直连原语义不变；普通 HTTP 路径不受回落影响。
    struct DottedOnlyDispatch;

    impl GrpcDispatch for DottedOnlyDispatch {
        fn paths(&self) -> &'static [&'static str] {
            &["/.test.pkg.Dotted/Echo"]
        }
        fn dispatch(
            &self,
            _path: &str,
            _ctx: GrpcContext,
            _codec: MessageCodec,
            mut payload: Vec<u8>,
        ) -> BoxGrpcFuture<'_> {
            payload.extend_from_slice(b"!");
            Box::pin(async move { GrpcResponse::Message(payload) })
        }
    }

    static DOTTED_ONLY_DISPATCH: LazyLock<Arc<dyn GrpcDispatch>> =
        LazyLock::new(|| Arc::new(DottedOnlyDispatch) as Arc<dyn GrpcDispatch>);

    inventory::submit! {
        GrpcServiceFlag::new(&["/.test.pkg.Dotted/Echo"], &DOTTED_ONLY_DISPATCH)
    }

    #[test]
    fn standard_path_falls_back_to_dotted_key() {
        startup_prepare();
        // dotted 直连：精确命中（不经回落）
        let dotted = lookup_dispatch("/.test.pkg.Dotted/Echo").expect("dotted direct hit");
        assert_eq!(dotted.paths(), &["/.test.pkg.Dotted/Echo"]);
        // 标准路径：精确未命中 → 标准→dotted 回落命中同一 dispatch
        let standard = lookup_dispatch("/test.pkg.Dotted/Echo").expect("standard fallback hit");
        assert_eq!(standard.paths(), &["/.test.pkg.Dotted/Echo"]);
        // 方法不存在：精确与回落皆落空
        assert!(lookup_dispatch("/test.pkg.Dotted/Nope").is_none());
        // 普通 HTTP 路径形态不受回落影响（"/.hello" 查无此键）
        assert!(lookup_dispatch("/hello").is_none());
        // 仅 dotted 段形态（"/.x"）：无服务注册，落空
        assert!(lookup_dispatch("/.test.pkg.Nobody/Echo").is_none());
    }
}
