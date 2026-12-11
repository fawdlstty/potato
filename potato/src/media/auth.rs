//! 鉴权三件套：进程内钩子上下文、URL 签名（nginx secure_link 语义）、
//! HMAC-SHA256（底层 aws-lc-rs）。

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;

/// 媒体协议（鉴权上下文与流信息里的协议标识）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaProtocol {
    /// RTMP 推拉流
    Rtmp,
    /// WHIP 推流
    Whip,
    /// WHEP 拉流
    Whep,
    /// HTTP-FLV 拉流
    HttpFlv,
    /// WS-FLV 拉流
    WsFlv,
    /// HLS 拉流
    Hls,
    /// RTSP 推拉流
    Rtsp,
    /// Media over QUIC（实验）
    Moq,
    /// DVR 录制旁路（vod 录制器的 hub 订阅侧协议标识）
    Vod,
}

impl fmt::Display for MediaProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            MediaProtocol::Rtmp => "rtmp",
            MediaProtocol::Whip => "whip",
            MediaProtocol::Whep => "whep",
            MediaProtocol::HttpFlv => "http_flv",
            MediaProtocol::WsFlv => "ws_flv",
            MediaProtocol::Hls => "hls",
            MediaProtocol::Rtsp => "rtsp",
            MediaProtocol::Moq => "moq",
            MediaProtocol::Vod => "vod",
        };
        f.write_str(s)
    }
}

/// 鉴权动作：发布 / 观看
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaAction {
    /// 推流
    Publish,
    /// 拉流
    Play,
}

/// 鉴权请求上下文（发布/观看共用）
#[derive(Clone)]
pub struct MediaRequest {
    /// 发布或观看
    pub action: MediaAction,
    /// 归一化 "app/stream"
    pub path: String,
    /// 应用名（路径首段）
    pub app: String,
    /// 流名（路径剩余段）
    pub stream: String,
    /// 协议侧从 URL query / tcUrl 提取后传入
    pub url_params: HashMap<String, String>,
    /// 对端地址
    pub remote_addr: Option<std::net::SocketAddr>,
    /// 协议标识
    pub protocol: MediaProtocol,
    /// GOP cache 开关（None = 总线内部默认开；仅 publish 有意义）
    pub gop_cache: Option<bool>,
    /// 断连续推窗口毫秒（None = 内部默认 0 = 下线即清；仅 publish 有意义）
    pub continue_push_ms: Option<u64>,
    /// on_publish webhook URL（http://；None = 无外呼；仅 publish 有意义）
    pub on_publish_webhook: Option<String>,
    /// 推流鉴权钩子（None = 无；仅 publish 有意义，随流存续）
    pub publish_auth: Option<AuthHook>,
    /// 拉流鉴权钩子（None = 无；仅 publish 有意义，随流存续）
    pub play_auth: Option<AuthHook>,
}

impl fmt::Debug for MediaRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 钩子为不可 Debug 的 Arc<dyn Fn>，只打印存在性
        f.debug_struct("MediaRequest")
            .field("action", &self.action)
            .field("path", &self.path)
            .field("app", &self.app)
            .field("stream", &self.stream)
            .field("url_params", &self.url_params)
            .field("remote_addr", &self.remote_addr)
            .field("protocol", &self.protocol)
            .field("gop_cache", &self.gop_cache)
            .field("continue_push_ms", &self.continue_push_ms)
            .field("on_publish_webhook", &self.on_publish_webhook)
            .field(
                "publish_auth",
                &self.publish_auth.as_ref().map(|_| "AuthHook(..)"),
            )
            .field(
                "play_auth",
                &self.play_auth.as_ref().map(|_| "AuthHook(..)"),
            )
            .finish()
    }
}

impl MediaRequest {
    /// 构造发布请求。路径解析失败（非 "app/stream" 形态）时 app/path
    /// 同串、stream 空（鉴权钩子可按需拒绝）。
    pub fn publish(path: impl Into<String>, protocol: MediaProtocol) -> Self {
        Self::build(MediaAction::Publish, path, protocol)
    }

    /// 构造观看请求（路径解析规则同 [`MediaRequest::publish`]）
    pub fn play(path: impl Into<String>, protocol: MediaProtocol) -> Self {
        Self::build(MediaAction::Play, path, protocol)
    }

    /// 内部构造：解析 "app/stream"，失败时 app/path 同串、stream 空
    fn build(action: MediaAction, path: impl Into<String>, protocol: MediaProtocol) -> Self {
        let raw = path.into();
        let trimmed = raw.trim_matches('/');
        let (path, app, stream) =
            match super::track::TrackTable::split_stream_path(trimmed) {
                Ok((app, stream)) => (format!("{app}/{stream}"), app, stream),
                Err(_) => (trimmed.to_string(), trimmed.to_string(), String::new()),
            };
        Self {
            action,
            path,
            app,
            stream,
            url_params: HashMap::new(),
            remote_addr: None,
            protocol,
            gop_cache: None,
            continue_push_ms: None,
            on_publish_webhook: None,
            publish_auth: None,
            play_auth: None,
        }
    }

    /// 从 query 串（"a=1&b=2"，可带前导 '?'）解析键值对：`%XX` 解码；
    /// 无值键 value = ""。
    pub fn parse_query(query: &str) -> HashMap<String, String> {
        let query = query.strip_prefix('?').unwrap_or(query);
        let mut map = HashMap::new();
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            map.insert(percent_decode(k), percent_decode(v));
        }
        map
    }
}

/// `%XX` 百分号解码：非法序列原样保留；解码结果按 UTF-8 宽松还原
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16));
            let lo = bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16));
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 鉴权拒绝（403 无效 / 410 过期）
#[derive(Clone, Debug)]
pub struct AuthReject {
    /// HTTP 语义状态码：403 = 无效，410 = 过期
    pub status: u16,
    /// 拒绝原因
    pub reason: String,
}

impl AuthReject {
    /// 403 无效（签名不符 / 参数缺失 / 主动拒绝等）
    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self {
            status: 403,
            reason: reason.into(),
        }
    }

    /// 410 过期
    pub fn expired(reason: impl Into<String>) -> Self {
        Self {
            status: 410,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for AuthReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.status, self.reason)
    }
}

/// 鉴权钩子：异步裁决发布/观看请求，`Err(AuthReject)` 即拒绝
pub type AuthHook = std::sync::Arc<
    dyn Fn(MediaRequest) -> Pin<Box<dyn Future<Output = Result<(), AuthReject>> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// 把「`Fn(MediaRequest) -> Future<Output = Result<(), AuthReject>>`」形态
/// 的闭包装配成 [`AuthHook`]（push!/MediaRequest 钩子参数的标准入口）。
pub fn auth_hook<F, Fut>(f: F) -> AuthHook
where
    F: Fn(MediaRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), AuthReject>> + Send + 'static,
{
    std::sync::Arc::new(move |req| Box::pin(f(req)))
}

/// 当前 unix 毫秒
pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// HMAC-SHA256（底层 aws-lc-rs）：
/// H(K') = SHA256((K' ^ opad) || SHA256((K' ^ ipad) || m))
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    crate::crypto::hmac_sha256(key, message)
}

/// URL 签名（nginx secure_link 语义）。
///
/// 串格式 `auth={expire_unix:x}:{base64url_nopad(hmac_sha256(secret, message))}`，
/// `message = "{expire_unix:x}:{path}"`；`ip` 参与时 message 追加
/// ":{ip}"。返回 "auth=..." query 片段（不含 '?'）。
pub fn sign_url(secret: &str, path: &str, ttl: Duration, ip: Option<IpAddr>) -> String {
    let expire = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() + ttl.as_secs())
        .unwrap_or(ttl.as_secs());
    let expire_str = format!("{expire:x}");
    let message = build_sign_message(&expire_str, path, ip);
    let mac = hmac_sha256(secret.as_bytes(), message.as_bytes());
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac);
    format!("auth={expire_str}:{sig}")
}

/// 校验 URL 签名：缺参 / 格式坏 / 签名不符 → forbidden（403）；过期 →
/// expired（410）。签名比对用恒定时间比较（异或折叠累计）。
pub fn verify_url(
    params: &HashMap<String, String>,
    secret: &str,
    path: &str,
    ip: Option<IpAddr>,
) -> Result<(), AuthReject> {
    let Some(raw) = params.get("auth") else {
        return Err(AuthReject::forbidden("missing auth param"));
    };
    let Some((expire_str, sig_str)) = raw.split_once(':') else {
        return Err(AuthReject::forbidden("malformed auth param"));
    };
    let Ok(expire) = u64::from_str_radix(expire_str, 16) else {
        return Err(AuthReject::forbidden("malformed expire in auth param"));
    };
    let Ok(mac) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig_str) else {
        return Err(AuthReject::forbidden("malformed signature in auth param"));
    };
    if mac.len() != 32 {
        return Err(AuthReject::forbidden("signature length mismatch"));
    }
    let message = build_sign_message(expire_str, path, ip);
    let expected = hmac_sha256(secret.as_bytes(), message.as_bytes());
    if !constant_time_eq(&mac, &expected) {
        return Err(AuthReject::forbidden("signature mismatch"));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if expire < now {
        return Err(AuthReject::expired("auth expired"));
    }
    Ok(())
}

/// 组装签名 message：`{expire_unix:x}:{path}`，ip 参与时追加 ":{ip}"
fn build_sign_message(expire_str: &str, path: &str, ip: Option<IpAddr>) -> String {
    match ip {
        Some(ip) => format!("{expire_str}:{path}:{ip}"),
        None => format!("{expire_str}:{path}"),
    }
}

/// 恒定时间字节比较（异或折叠累计，长度差异同样参与）
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        // RFC 4231 Test Case 1
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test Case 2
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test Case 3
        assert_eq!(
            hex(&hmac_sha256(&[0xaa; 20], &[0xcd; 50])),
            "9273d2ea787f93906de88d5d9fbcd3c4a51eb4f1decc8a8e7f802fbe7121e6bc"
        );
        // Test Case 4
        assert_eq!(
            hex(&hmac_sha256(
                &(1u8..=25).collect::<Vec<u8>>(),
                &[0xcd; 50]
            )),
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
        );
        // Test Case 6（密钥 > 64B：先散列）
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // Test Case 7（密钥与数据均超块长）
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm."
            )),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let params = parse_auth_param(&sign_url("s3cret", "live/test", Duration::from_secs(60), None));
        assert!(verify_url(&params, "s3cret", "live/test", None).is_ok());
        // ip 参与：签名侧带 ip 时校验侧必须同 ip
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let params = parse_auth_param(&sign_url("s3cret", "live/test", Duration::from_secs(60), Some(ip)));
        assert!(verify_url(&params, "s3cret", "live/test", Some(ip)).is_ok());
        // ip 不符 → 403
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
        let err = verify_url(&params, "s3cret", "live/test", Some(other)).unwrap_err();
        assert_eq!(err.status, 403);
        // path 不符 → 403
        let params = parse_auth_param(&sign_url("s3cret", "live/test", Duration::from_secs(60), None));
        assert_eq!(verify_url(&params, "s3cret", "live/other", None).unwrap_err().status, 403);
        // secret 不符 → 403
        assert_eq!(verify_url(&params, "wrong", "live/test", None).unwrap_err().status, 403);
    }

    #[test]
    fn verify_rejects_malformed() {
        let mut params = HashMap::new();
        // 缺参 → 403
        assert_eq!(verify_url(&params, "k", "p", None).unwrap_err().status, 403);
        // 格式坏（无冒号 / expire 非十六进制 / 签名非 base64url / 长度不足）
        for raw in ["no-colon", "zz:AAAA", "1:!!!" , "1:AAAA"] {
            params.insert("auth".to_string(), raw.to_string());
            assert_eq!(
                verify_url(&params, "k", "p", None).unwrap_err().status,
                403,
                "case {raw}"
            );
        }
    }

    #[test]
    fn verify_reports_expired_as_410() {
        // 手工构造合法签名但过期时间在过去（unix epoch 附近）
        let expire_str = "1";
        let message = format!("{expire_str}:live/test");
        let mac = hmac_sha256(b"s3cret", message.as_bytes());
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac);
        let mut params = HashMap::new();
        params.insert("auth".to_string(), format!("{expire_str}:{sig}"));
        let err = verify_url(&params, "s3cret", "live/test", None).unwrap_err();
        assert_eq!(err.status, 410);
    }

    #[test]
    fn parse_query_decoding() {
        let mut q = MediaRequest::parse_query("?a=1&b=2");
        assert_eq!(q.get("a").map(String::as_str), Some("1"));
        assert_eq!(q.get("b").map(String::as_str), Some("2"));
        // %XX 解码
        q = MediaRequest::parse_query("k=hello%20world&n%61me=x");
        assert_eq!(q.get("k").map(String::as_str), Some("hello world"));
        assert_eq!(q.get("name").map(String::as_str), Some("x"));
        // 无值键 value = ""
        q = MediaRequest::parse_query("flag&v=3");
        assert_eq!(q.get("flag").map(String::as_str), Some(""));
        assert_eq!(q.get("v").map(String::as_str), Some("3"));
        // 空串
        assert!(MediaRequest::parse_query("").is_empty());
    }

    #[test]
    fn media_request_path_parsing() {
        let req = MediaRequest::publish("live/test", MediaProtocol::Rtmp);
        assert_eq!(req.path, "live/test");
        assert_eq!(req.app, "live");
        assert_eq!(req.stream, "test");
        assert_eq!(req.action, MediaAction::Publish);
        // 失败解析：app/path 同串、stream 空
        let req = MediaRequest::play("badpath", MediaProtocol::Hls);
        assert_eq!(req.path, "badpath");
        assert_eq!(req.app, "badpath");
        assert_eq!(req.stream, "");
        // 首尾 '/' 归一化
        let req = MediaRequest::publish("/live/s/", MediaProtocol::Rtmp);
        assert_eq!(req.path, "live/s");
    }

    #[test]
    fn protocol_display_snake_case() {
        assert_eq!(MediaProtocol::Rtmp.to_string(), "rtmp");
        assert_eq!(MediaProtocol::HttpFlv.to_string(), "http_flv");
        assert_eq!(MediaProtocol::WsFlv.to_string(), "ws_flv");
        assert_eq!(MediaProtocol::Moq.to_string(), "moq");
    }

    /// 从 "auth=..." 片段提取 params（测试辅助）
    fn parse_auth_param(fragment: &str) -> HashMap<String, String> {
        let pair = fragment.strip_prefix("auth=").expect("auth= prefix");
        let mut m = HashMap::new();
        m.insert("auth".to_string(), pair.to_string());
        m
    }
}
