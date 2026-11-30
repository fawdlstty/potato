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
    Stream(Pin<Box<dyn futures_core::Stream<Item = Result<Vec<u8>>> + Send>>),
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
}

/// `inventory` 注册条目：路径表 + 惰性分发实例指针。属性里的构造
/// 表达式延迟到首次 gRPC 请求才执行。
pub struct GrpcServiceFlag {
    pub paths: &'static [&'static str],
    pub dispatch: &'static LazyLock<Arc<dyn GrpcDispatch>>,
}

impl GrpcServiceFlag {
    pub const fn new(
        paths: &'static [&'static str],
        dispatch: &'static LazyLock<Arc<dyn GrpcDispatch>>,
    ) -> Self {
        GrpcServiceFlag { paths, dispatch }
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

/// 路径精确查找（未命中即回落普通 HTTP 管线）。
pub(crate) fn lookup_dispatch(path: &str) -> Option<Arc<dyn GrpcDispatch>> {
    GRPC_SERVICES.get(path).map(|flag| Arc::clone(&**flag.dispatch) as Arc<dyn GrpcDispatch>)
}

/// 注册的方法路径总数（诊断用）。
pub fn service_path_count() -> usize {
    GRPC_SERVICES.len()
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
        assert!(service_path_count() >= 1);
        let d = lookup_dispatch("/test.pkg.Echo/Echo").expect("echo service registered");
        assert_eq!(d.paths(), &["/test.pkg.Echo/Echo"]);
        assert!(lookup_dispatch("/test.pkg.Echo/Nope").is_none());
    }
}
