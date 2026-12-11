//! gRPC 请求上下文：task-local 注入，实现方法经 `self.grpc_ctx()` 获取。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// 请求到达的传输形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// 原生 gRPC over HTTP/2
    H2,
    /// gRPC-Web over HTTP/1.1
    GrpcWebH1,
    /// gRPC-Web over HTTP/2
    GrpcWebH2,
    /// gRPC-JSON 转码（google.api.http 注解的 REST+JSON 形态）
    Rest,
}

#[derive(Debug, Clone)]
struct Inner {
    client_addr: Option<SocketAddr>,
    /// 全量请求头（metadata），保持原始大小写；同名多值后写覆盖先写
    headers: Vec<(String, String)>,
    transport: Transport,
    /// `grpc-timeout` 头解析结果
    timeout: Option<Duration>,
}

/// 一次 gRPC 请求的上下文句柄（廉价克隆，方法体内直接取用）。
///
/// 仅在经 gRPC 分发链调用时有效（task-local 覆盖整个分发任务，流式
/// 多帧期间持续有效）；绕过分发直接调用实现方法会 panic 并给出明确
/// 信息（与 std 线程上下文类 API 惯例一致）。
#[derive(Clone)]
pub struct GrpcContext {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GrpcContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcContext")
            .field("client_addr", &self.inner.client_addr)
            .field("transport", &self.inner.transport)
            .field("timeout", &self.inner.timeout)
            .field("headers", &self.inner.headers)
            .finish()
    }
}

impl GrpcContext {
    pub(crate) fn new(
        client_addr: Option<SocketAddr>,
        headers: Vec<(String, String)>,
        transport: Transport,
    ) -> Self {
        let timeout = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("grpc-timeout"))
            .and_then(|(_, v)| parse_grpc_timeout(v));
        GrpcContext {
            inner: Arc::new(Inner {
                client_addr,
                headers,
                transport,
                timeout,
            }),
        }
    }

    /// 客户端 IP:port
    pub fn client_addr(&self) -> Option<SocketAddr> {
        self.inner.client_addr
    }

    /// metadata = http 头，大小写不敏感
    pub fn header(&self, name: &str) -> Option<&str> {
        self.inner
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// 全量头迭代
    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> + Clone + '_ {
        self.inner
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// `-bin` 后缀二进制 metadata 的 base64 解码辅助（gRPC 规范形态，
    /// 允许按 `,` 分段携带）；普通头直接 `header()` 取字符串。
    pub fn header_bytes(&self, name: &str) -> Option<Vec<u8>> {
        let value = self.header(name)?;
        if name.ends_with("-bin") {
            let compact: String = value.chars().filter(|c| !c.is_ascii_whitespace() && *c != ',').collect();
            crate::full::grpc::base64_decode(&compact)
        } else {
            Some(value.as_bytes().to_vec())
        }
    }

    /// `grpc-timeout` 头解析结果
    pub fn grpc_timeout(&self) -> Option<Duration> {
        self.inner.timeout
    }

    /// 传输形态
    pub fn transport(&self) -> Transport {
        self.inner.transport
    }
}

/// 解析 `grpc-timeout` 头：数值 + 单位（H/M/S/m/u/n，大小写敏感，
/// M 为分钟 S 为秒，gRPC 规范）。
pub fn parse_grpc_timeout(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.len() < 2 {
        return None;
    }
    let (digits, unit) = value.split_at(value.len() - 1);
    let n: u64 = digits.parse().ok()?;
    let mul = match unit {
        "H" => 3_600_000u64,
        "M" => 60_000,
        "S" => 1_000,
        "m" => 1,
        "u" => 0, // 微秒按毫秒向下取整后处理不了 —— 单独分支
        "n" => 0,
        _ => return None,
    };
    if mul == 0 {
        let micros = match unit {
            "u" => n / 1_000,
            _ => n / 1_000_000,
        };
        return Some(Duration::from_millis(micros));
    }
    Some(Duration::from_millis(n.checked_mul(mul)?))
}

tokio::task_local! {
    static GRPC_CTX: GrpcContext;
}

/// 取当前分发任务注入的 [`GrpcContext`]（`#[potato::grpc]` 生成的
/// `GrpcCtxAccess::grpc_ctx` 内部调用本函数）。
pub fn current_grpc_context() -> GrpcContext {
    GRPC_CTX.try_with(Clone::clone).unwrap_or_else(|_| {
        panic!(
            "potato::grpc::GrpcContext is only available inside gRPC dispatch: \
             call self.grpc_ctx() from within a #[potato::grpc] service method"
        )
    })
}

/// 在任务作用域内注入上下文后执行分发 future（宏生成的包装层调用）。
pub(crate) async fn run_with_context<T>(
    ctx: GrpcContext,
    fut: impl std::future::Future<Output = T>,
) -> T {
    GRPC_CTX.scope(ctx, fut).await
}

/// 为 `#[potato::grpc]` 标注的实现类型生成：提供 `grpc_ctx()` 入口。
pub trait GrpcCtxAccess {
    /// 取当前请求上下文；仅在 gRPC 分发链内调用有效（否则 panic）。
    fn grpc_ctx(&self) -> GrpcContext;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_timeout_parsing() {
        assert_eq!(parse_grpc_timeout("8S"), Some(Duration::from_secs(8)));
        assert_eq!(parse_grpc_timeout("100m"), Some(Duration::from_millis(100)));
        assert_eq!(parse_grpc_timeout("5M"), Some(Duration::from_secs(300)));
        assert_eq!(parse_grpc_timeout("2H"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_grpc_timeout("1500u"), Some(Duration::from_millis(1)));
        assert_eq!(parse_grpc_timeout("1500n"), Some(Duration::from_millis(0)));
        assert_eq!(parse_grpc_timeout("8x"), None);
        assert_eq!(parse_grpc_timeout("abc"), None);
        assert_eq!(parse_grpc_timeout(""), None);
    }

    #[test]
    fn header_lookups_case_insensitive() {
        let ctx = GrpcContext::new(
            None,
            vec![
                ("Content-Type".to_string(), "application/grpc".to_string()),
                ("X-Bin".to_string(), "aGVsbG8=".to_string()),
                ("grpc-timeout".to_string(), "3S".to_string()),
            ],
            Transport::H2,
        );
        assert_eq!(ctx.header("content-type"), Some("application/grpc"));
        assert_eq!(ctx.header("CONTENT-TYPE"), Some("application/grpc"));
        assert_eq!(ctx.header("missing"), None);
        assert_eq!(ctx.grpc_timeout(), Some(Duration::from_secs(3)));
        assert_eq!(ctx.transport(), Transport::H2);
        assert_eq!(ctx.header_bytes("x-bin"), Some(b"hello".to_vec()));
        assert_eq!(
            ctx.header_bytes("content-type"),
            Some(b"application/grpc".to_vec())
        );
        let all: Vec<(&str, &str)> = ctx.headers().collect();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn task_local_scope() {
        let ctx = GrpcContext::new(None, vec![], Transport::GrpcWebH1);
        let got = run_with_context(ctx, async { current_grpc_context() }).await;
        assert_eq!(got.transport(), Transport::GrpcWebH1);
        let result = std::panic::catch_unwind(current_grpc_context);
        assert!(result.is_err());
    }
}
