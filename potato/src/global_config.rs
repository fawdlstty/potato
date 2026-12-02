use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

static SERVER_JWT_SECRET: LazyLock<RwLock<Option<String>>> = LazyLock::new(|| RwLock::new(None));
static SERVER_WS_PING_DURATION: LazyLock<RwLock<Duration>> =
    LazyLock::new(|| RwLock::new(Duration::from_secs(60)));
static SERVER_MAX_HEADER_COUNT: AtomicUsize = AtomicUsize::new(48);
static SERVER_MAX_HEADER_BYTES: AtomicUsize = AtomicUsize::new(16 * 1024);
static SERVER_MAX_BODY_BYTES: AtomicUsize = AtomicUsize::new(100 * 1024 * 1024); // 100MB default
static SERVER_MAX_CONNECTIONS: AtomicUsize = AtomicUsize::new(64 * 1024);
static SERVER_WS_MAX_FRAME_SIZE: AtomicUsize = AtomicUsize::new(16 * 1024 * 1024); // 16MB per frame
static SERVER_WS_MAX_MESSAGE_SIZE: AtomicUsize = AtomicUsize::new(64 * 1024 * 1024); // 64MB per message
/// WebSocket permessage-deflate 扩展（RFC 7692，opt-in，默认关）：开启后
/// 服务端 upgrade 对携带 offer 的连接接受扩展（简化语义
/// `permessage-deflate; server_no_context_takeover`，消息级 raw deflate），
/// 客户端 `Websocket::connect` 亦随此开关在请求头携带 offer。
static SERVER_WS_PERMESSAGE_DEFLATE: AtomicBool = AtomicBool::new(false);
static SERVER_REQUEST_TIMEOUT_NANOS: AtomicU64 = AtomicU64::new(60 * 1_000_000_000);
static SERVER_TLS_HANDSHAKE_TIMEOUT: LazyLock<RwLock<Duration>> =
    LazyLock::new(|| RwLock::new(Duration::from_secs(10)));
/// ultraspeed 模式（opt-in）：响应省略全部默认附加头（Date/Server/
/// Content-Type/Pragma/Cache-Control），只保留协议必需的 Connection，
/// 序列化形态为「状态行 + Connection + Content-Length + body」。
/// 须在服务开始前设置（静态模板等响应字节按首次构建时刻的形态固化）。
static SERVER_ULTRASPEED: AtomicBool = AtomicBool::new(false);

/// Alt-Svc 广告值（opt-in，须在服务开始前设置）：设置后每个默认头响应
/// 附带 `Alt-Svc: <value>`，用于向客户端通告同主机的 HTTP/3 等替代服务
/// （如 `h3=":443"`）。OnceLock 只写一次：响应热路径读取为一次原子+
/// 引用，无锁开销。
static SERVER_ALT_SVC: LazyLock<OnceLock<String>> = LazyLock::new(OnceLock::new);

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    sub: String,
    exp: u64,
}

pub struct ServerConfig;
impl ServerConfig {
    pub async fn set_jwt_secret(secret: impl Into<String>) {
        let secret = secret.into();
        assert!(!secret.is_empty(), "JWT secret must not be empty");
        *SERVER_JWT_SECRET.write().await = Some(secret);
    }

    pub(crate) async fn jwt_secret() -> anyhow::Result<String> {
        SERVER_JWT_SECRET
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("JWT secret is not initialized"))
    }

    pub async fn set_ws_ping_duration(dur: Duration) {
        *SERVER_WS_PING_DURATION.write().await = dur;
    }

    pub async fn get_ws_ping_duration() -> Duration {
        *SERVER_WS_PING_DURATION.read().await
    }

    pub fn set_max_header_count(limit: usize) {
        SERVER_MAX_HEADER_COUNT.store(limit.max(1), Ordering::Relaxed);
    }

    pub fn get_max_header_count() -> usize {
        SERVER_MAX_HEADER_COUNT.load(Ordering::Relaxed)
    }

    pub fn set_max_header_bytes(limit: usize) {
        SERVER_MAX_HEADER_BYTES.store(limit.max(1), Ordering::Relaxed);
    }

    pub fn get_max_header_bytes() -> usize {
        SERVER_MAX_HEADER_BYTES.load(Ordering::Relaxed)
    }

    pub fn set_max_body_bytes(limit: usize) {
        SERVER_MAX_BODY_BYTES.store(limit.max(1), Ordering::Relaxed);
    }

    pub fn get_max_body_bytes() -> usize {
        SERVER_MAX_BODY_BYTES.load(Ordering::Relaxed)
    }

    pub fn set_max_connections(limit: usize) {
        SERVER_MAX_CONNECTIONS.store(limit.max(1), Ordering::Relaxed);
    }

    pub fn get_max_connections() -> usize {
        SERVER_MAX_CONNECTIONS.load(Ordering::Relaxed)
    }

    pub fn set_ws_max_frame_size(limit: usize) {
        SERVER_WS_MAX_FRAME_SIZE.store(limit.max(1), Ordering::Relaxed);
    }

    pub fn get_ws_max_frame_size() -> usize {
        SERVER_WS_MAX_FRAME_SIZE.load(Ordering::Relaxed)
    }

    pub fn set_ws_max_message_size(limit: usize) {
        SERVER_WS_MAX_MESSAGE_SIZE.store(limit.max(1), Ordering::Relaxed);
    }

    pub fn get_ws_max_message_size() -> usize {
        SERVER_WS_MAX_MESSAGE_SIZE.load(Ordering::Relaxed)
    }

    /// 开关 WebSocket permessage-deflate 扩展（RFC 7692，默认关）：
    /// - 服务端：upgrade 握手读到 `Sec-WebSocket-Extensions: permessage-deflate`
    ///   offer 且开关开启时接受扩展，响应头返回
    ///   `permessage-deflate; server_no_context_takeover`（简化语义：服务端
    ///   每消息独立压缩不保上下文；窗口参数协商忽略——15-bit 窗口可解任意
    ///   小窗口流）；数据消息整消息 raw deflate 压缩/解压，控制帧不压缩。
    /// - 客户端：`Websocket::connect` 随同一开关在请求头携带 offer，并按
    ///   响应头确认服务端接受后才启用压缩。
    ///
    /// 须在握手前设置；运行中途翻转只影响此后新建立的连接。
    pub fn set_ws_permessage_deflate(enabled: bool) {
        // 握手路径每连接一次原子读，Relaxed 足够（无跨变量序依赖）
        SERVER_WS_PERMESSAGE_DEFLATE.store(enabled, Ordering::Relaxed);
    }

    pub fn get_ws_permessage_deflate() -> bool {
        SERVER_WS_PERMESSAGE_DEFLATE.load(Ordering::Relaxed)
    }

    pub async fn set_request_timeout(dur: Duration) {
        // 存纳秒原子量：请求热路径每请求读取，避免异步锁开销
        //（u64 纳秒上限约 584 年，Duration 截断风险可忽略）
        SERVER_REQUEST_TIMEOUT_NANOS.store(dur.as_nanos() as u64, Ordering::Relaxed);
    }

    pub async fn get_request_timeout() -> Duration {
        Duration::from_nanos(SERVER_REQUEST_TIMEOUT_NANOS.load(Ordering::Relaxed))
    }

    pub async fn set_tls_handshake_timeout(dur: Duration) {
        *SERVER_TLS_HANDSHAKE_TIMEOUT.write().await = dur;
    }

    pub async fn get_tls_handshake_timeout() -> Duration {
        *SERVER_TLS_HANDSHAKE_TIMEOUT.read().await
    }

    /// 开关 ultraspeed 模式：开启后响应不再附带任何默认附加头
    /// （Date/Server/Content-Type/Pragma/Cache-Control），仅保留协议必需的
    /// Connection，序列化形态为「状态行 + Connection + Content-Length +
    /// body」。用户显式 `add_header` 的头不受影响，照常输出。
    ///
    /// 设置须发生在服务开始前：静态模板快路径等预构建字节按首次构建时刻
    /// 的形态固化，运行中途翻转只影响此后新构建的响应，已固化字节不变。
    pub fn set_ultraspeed(enabled: bool) {
        // 响应构造热路径每响应一次原子读，Relaxed 足够（无跨变量序依赖）
        SERVER_ULTRASPEED.store(enabled, Ordering::Relaxed);
    }

    pub fn get_ultraspeed() -> bool {
        SERVER_ULTRASPEED.load(Ordering::Relaxed)
    }

    /// 设置 Alt-Svc 广告值（opt-in，须在服务开始前调用，首次设置后固定）：
    /// 设置后每个默认头响应附带 `Alt-Svc: <value>`，向客户端通告同主机的
    /// 替代服务（HTTP/3 场景典型值 `h3=":443"`）。传空字符串视为清除。
    pub fn set_alt_svc(value: impl Into<String>) {
        let value = value.into();
        if value.is_empty() {
            return;
        }
        let _ = SERVER_ALT_SVC.set(value);
    }

    pub(crate) fn alt_svc() -> Option<&'static str> {
        SERVER_ALT_SVC.get().map(|s| s.as_str())
    }
}

/// 测试专用：ultraspeed 全局开关的翻转临界区互斥锁。开关是进程级全局态，
/// 多个翻开关的测试并行运行时以此串行化「置位→构造→还原」窗口，避免
/// 交叉污染彼此的形态断言（不翻开关的测试不受影响，无需取锁）。
#[cfg(test)]
pub(crate) static ULTRASPEED_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct ServerAuth;
impl ServerAuth {
    pub async fn jwt_issue(payload: String, expire: Duration) -> anyhow::Result<String> {
        let secret = ServerConfig::jwt_secret().await?;
        let secret = &secret[..];
        let claims = Claims {
            sub: payload,
            exp: (SystemTime::now() + expire)
                .duration_since(UNIX_EPOCH)?
                .as_secs(),
        };
        let header = jsonwebtoken::Header::default();
        let key = jsonwebtoken::EncodingKey::from_secret(secret.as_bytes());
        Ok(jsonwebtoken::encode(&header, &claims, &key)?)
    }

    pub async fn jwt_check(token: &str) -> anyhow::Result<String> {
        let secret = ServerConfig::jwt_secret().await?;
        let secret = &secret[..];
        let decoding_key = jsonwebtoken::DecodingKey::from_secret(secret.as_bytes());
        let validation = jsonwebtoken::Validation::default();
        let claims = jsonwebtoken::decode::<Claims>(token, &decoding_key, &validation)?.claims;
        // 直接比较秒数，避免极大 exp 触发 SystemTime + Duration 溢出 panic
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        match claims.exp > now {
            true => Ok(claims.sub),
            false => Err(anyhow::Error::msg("token expired")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{decode, DecodingKey, Validation};

    #[tokio::test]
    async fn jwt_exp_uses_rfc7519_seconds() -> anyhow::Result<()> {
        ServerConfig::set_jwt_secret("jwt-numericdate-test").await;
        let token =
            ServerAuth::jwt_issue("test-user".to_string(), Duration::from_secs(3600)).await?;

        let mut validation = Validation {
            validate_exp: false,
            ..Default::default()
        };
        validation.required_spec_claims.clear();
        let claims = decode::<Claims>(
            &token,
            &DecodingKey::from_secret("jwt-numericdate-test".as_bytes()),
            &validation,
        )?
        .claims;

        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let exp_delta = i128::from(claims.exp) - i128::from(now);
        assert!(
            (3_590..=3_610).contains(&exp_delta),
            "JWT exp should use NumericDate seconds, got delta {exp_delta}"
        );
        assert_eq!(ServerAuth::jwt_check(&token).await?, "test-user");
        Ok(())
    }
}
