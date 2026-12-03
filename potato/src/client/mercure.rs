//! Mercure 客户端（feature = "mercure"）：服务端 [`crate::mercure::MercureHub`]
//! 的对等生产/消费面。
//!
//! - [`MercurePublisher`]：向 hub POST `application/x-www-form-urlencoded`
//!   表单发布更新（topic / data / private / id / type / retry / target），
//!   返回 hub 分配的事件 id；JWT 授权支持本地 HS256 签发（`mercure.publish`
//!   claim）或外部令牌注入。
//! - [`MercureSubscriber`]：SSE 订阅（GET `{hub}?topic=...`），
//!   `Authorization: Bearer` JWT 授权、Last-Event-ID 断点恢复（首连按应用
//!   持久化的 id 续传 + 断线自动重连回传），复用
//!   [`crate::client::sse::SseSubscriber`]。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::client::sse::{SseEvent, SseSubscriber};
use crate::utils::string::StringExt;
use crate::{Headers, HttpResponse, HttpResponseBody};

/// jsonwebtoken 再导出：与 [`crate::mercure`] 服务端同源，外部造/验 JWT 用
pub use crate::mercure::jsonwebtoken;

/// 本地签发 JWT 的默认有效期
const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(3600);

/// JWT claim 形态：`{"mercure": {"subscribe": [...], "publish": [...]}, "exp": ...}`
/// （与服务端 [`crate::mercure`] 的反序列化结构对齐，数组可省略）
#[derive(Serialize)]
struct HubTokenClaims<'a> {
    mercure: HubTokenPayload<'a>,
    exp: usize,
}

#[derive(Serialize)]
struct HubTokenPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    subscribe: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publish: Option<Vec<&'a str>>,
}

/// 签发 hub 交互 JWT（HS256）：`subscribe`/`publish` 选择器数组按需写入
/// 对应 claim，`exp = now + ttl`。
fn sign_hub_jwt(
    secret: &str,
    subscribe: Option<&[String]>,
    publish: Option<&[String]>,
    ttl: Duration,
) -> anyhow::Result<String> {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs() as usize
        + ttl.as_secs() as usize;
    let claims = HubTokenClaims {
        mercure: HubTokenPayload {
            subscribe: subscribe.map(|s| s.iter().map(String::as_str).collect()),
            publish: publish.map(|p| p.iter().map(String::as_str).collect()),
        },
        exp,
    };
    Ok(jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )?)
}

/// hub 鉴权形态（发布与订阅共用）：无鉴权 / 外部令牌 / 本地签发 JWT
/// （本地签发时选择器按端写入对应 claim：发布端 `mercure.publish`、
/// 订阅端 `mercure.subscribe`）
#[derive(Clone, Default)]
enum HubAuth {
    #[default]
    None,
    /// 外部令牌（调用方自行获取/刷新）
    Token(String),
    /// 本地 HS256 签发（每次请求即时签发，exp = now + ttl）
    Jwt {
        secret: String,
        /// 本端操作对应的选择器数组
        selectors: Option<Vec<String>>,
    },
}

/// 本地签发 JWT 的 claim 落点：发布端只写 `publish`，订阅端只写
/// `subscribe`（互不混写，避免令牌越权面扩大）
#[derive(Clone, Copy)]
enum HubClaimKind {
    Subscribe,
    Publish,
}

impl HubAuth {
    /// 取 `Authorization: Bearer` 头值；无鉴权返回 `None`
    fn bearer_token(&self, kind: HubClaimKind, ttl: Duration) -> anyhow::Result<Option<String>> {
        match self {
            HubAuth::None => Ok(None),
            HubAuth::Token(token) => Ok(Some(token.clone())),
            HubAuth::Jwt { secret, selectors } => {
                let (subscribe, publish) = match kind {
                    HubClaimKind::Subscribe => (selectors.as_deref(), None),
                    HubClaimKind::Publish => (None, selectors.as_deref()),
                };
                Ok(Some(sign_hub_jwt(secret, subscribe, publish, ttl)?))
            }
        }
    }
}

/// 响应体转字符串（非流式路径；流式响应按空串处理）
fn response_body_string(res: &HttpResponse) -> String {
    match &res.body {
        HttpResponseBody::Data(data) => String::from_utf8_lossy(data).into_owned(),
        HttpResponseBody::Stream(_) => String::new(),
    }
}

/// `Authorization: Bearer <token>` 请求头
fn bearer_header(token: &str) -> Headers {
    Headers::Custom(("Authorization".to_string(), format!("Bearer {token}")))
}

/// 一条待发布的 Mercure 更新（hub 表单字段全集）。
///
/// 字段语义与 [`crate::mercure::MercureHub`] 对齐：`topic`（多值）与 `data`
/// 必填，`private`/`type`/`retry` 服务端消费；`id` 与 `target` 按规范随表单
/// 上送（potato hub 忽略 `id`（统一分配）与 `target`，标准外部 hub 适用）。
#[derive(Debug, Clone, Default)]
pub struct MercureUpdate {
    /// topic 集合（必填，至少一个）
    pub topics: Vec<String>,
    /// 更新内容（SSE `data:` 字段，多行以 \n 分隔）
    pub data: String,
    /// private：仅持有效订阅授权的订阅者可见
    pub private: bool,
    /// 发布方提议的事件 id（表单键 `id`）
    pub id: Option<String>,
    /// SSE `event:` 字段（表单键 `type`）
    pub event_type: Option<String>,
    /// SSE `retry:` 字段毫秒数（表单键 `retry`）
    pub retry: Option<u64>,
    /// target 集合（表单键 `target`）
    pub targets: Vec<String>,
}

impl MercureUpdate {
    /// 新建更新：`topics` 至少一个，`data` 为更新内容
    pub fn new(topics: Vec<String>, data: impl Into<String>) -> Self {
        Self {
            topics,
            data: data.into(),
            ..Default::default()
        }
    }

    /// 标记为 private 事件
    pub fn private(mut self) -> Self {
        self.private = true;
        self
    }

    /// 设置 SSE `event:` 字段
    pub fn with_event_type(mut self, event_type: impl Into<String>) -> Self {
        self.event_type = Some(event_type.into());
        self
    }

    /// 设置 SSE `retry:` 字段（毫秒）
    pub fn with_retry_ms(mut self, retry: u64) -> Self {
        self.retry = Some(retry);
        self
    }

    /// 设置发布方提议的事件 id
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 追加 target
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.targets.push(target.into());
        self
    }

    /// 编码为 `application/x-www-form-urlencoded` 表单体（键 `topic` 重复
    /// 携带全部 topic）
    pub fn encode_form(&self) -> String {
        let mut pairs: Vec<(&str, String)> = Vec::new();
        for topic in &self.topics {
            pairs.push(("topic", topic.clone()));
        }
        pairs.push(("data", self.data.clone()));
        if self.private {
            pairs.push(("private", "true".to_string()));
        }
        if let Some(id) = &self.id {
            pairs.push(("id", id.clone()));
        }
        if let Some(event_type) = &self.event_type {
            pairs.push(("type", event_type.clone()));
        }
        if let Some(retry) = self.retry {
            pairs.push(("retry", retry.to_string()));
        }
        for target in &self.targets {
            pairs.push(("target", target.clone()));
        }
        pairs
            .iter()
            .map(|(k, v)| format!("{}={}", k.url_encode(), v.url_encode()))
            .collect::<Vec<_>>()
            .join("&")
    }
}

/// 收到的 Mercure 更新（SSE 事件字段的服务端产出形态）
#[derive(Debug, Clone, Default)]
pub struct MercureEvent {
    /// 事件 id（hub 分配，单调递增）
    pub id: Option<String>,
    /// `event:` 字段
    pub event_type: Option<String>,
    /// 更新内容（多行 data 已按 \n 拼接）
    pub data: String,
    /// `retry:` 字段（服务端建议的重连等待毫秒数）
    pub retry: Option<Duration>,
}

impl From<SseEvent> for MercureEvent {
    fn from(ev: SseEvent) -> Self {
        Self {
            id: ev.id,
            event_type: ev.event,
            data: ev.data,
            retry: ev.retry,
        }
    }
}

/// Mercure 发布客户端：向 hub 表单发布更新，返回 hub 分配的事件 id。
///
/// 每次发布独立建连（[`crate::client::Session`] 一次性会话），`&self` 可
/// 跨任务共享。
pub struct MercurePublisher {
    hub_url: String,
    auth: HubAuth,
    ttl: Duration,
}

impl MercurePublisher {
    /// 新建发布客户端：`hub_url` 为 hub 发布端点（如 `http://host:port/hub`）
    pub fn new(hub_url: impl Into<String>) -> Self {
        Self {
            hub_url: hub_url.into(),
            auth: HubAuth::None,
            ttl: DEFAULT_TOKEN_TTL,
        }
    }

    /// 本地签发 JWT（HS256，`mercure.publish` claim = `publish` 选择器），
    /// 每次发布即时签发（exp = now + ttl）
    pub fn with_jwt(mut self, secret: impl Into<String>, publish: &[&str]) -> Self {
        self.auth = HubAuth::Jwt {
            secret: secret.into(),
            selectors: Some(publish.iter().map(|s| s.to_string()).collect()),
        };
        self
    }

    /// 注入外部令牌（调用方自行签发/获取，本客户端原样携带）
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.auth = HubAuth::Token(token.into());
        self
    }

    /// 本地签发 JWT 的有效期（默认 1 小时）
    pub fn with_token_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// 发布一条单 topic 更新，返回 hub 分配的事件 id
    pub async fn publish(
        &self,
        topic: impl AsRef<str>,
        data: impl Into<String>,
    ) -> anyhow::Result<String> {
        self.publish_with(MercureUpdate::new(
            vec![topic.as_ref().to_string()],
            data.into(),
        ))
        .await
    }

    /// 发布一条完整更新，返回 hub 分配的事件 id（hub 响应体；
    /// 非 2xx 即报错，错误信息含状态码与响应体）
    pub async fn publish_with(&self, update: MercureUpdate) -> anyhow::Result<String> {
        if update.topics.is_empty() {
            anyhow::bail!("mercure publish requires at least one topic");
        }
        let mut headers = vec![Headers::Content_Type(
            "application/x-www-form-urlencoded".to_string(),
        )];
        if let Some(token) = self.auth.bearer_token(HubClaimKind::Publish, self.ttl)? {
            headers.push(bearer_header(&token));
        }
        let mut sess = crate::client::Session::new();
        let res = sess
            .post(&self.hub_url, update.encode_form().into_bytes(), headers)
            .await?;
        let body = response_body_string(&res);
        if !(200..300).contains(&res.http_code) {
            anyhow::bail!(
                "mercure publish failed with status {}: {}",
                res.http_code,
                body.trim()
            );
        }
        Ok(body.trim().to_string())
    }
}

/// Mercure 订阅客户端：SSE 订阅 hub（GET `{hub}?topic=...`），Bearer JWT
/// 授权，Last-Event-ID 断点恢复 + 断线自动重连（复用
/// [`SseSubscriber`]）。
pub struct MercureSubscriber {
    /// 订阅 URL（已拼 topic 查询参数）
    url: String,
    auth: HubAuth,
    ttl: Duration,
    /// 应用侧初始断点（首连回传 Last-Event-ID）
    initial_last_event_id: Option<String>,
    retry_delay: Duration,
    max_retries: u32,
    /// 首次 next_event 时构建的 SSE 订阅器（JWT 延迟到连接时签发保 exp 新鲜）
    inner: Option<SseSubscriber>,
}

impl MercureSubscriber {
    /// 新建订阅客户端：`hub_url` 为 hub 订阅端点，`topics` 为订阅 topic
    /// 集合（逐个 url 编码后作 `topic=` 查询参数重复携带）
    pub fn new(hub_url: impl Into<String>, topics: &[&str]) -> Self {
        let mut url = hub_url.into();
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(
            &topics
                .iter()
                .map(|t| format!("topic={}", t.url_encode()))
                .collect::<Vec<_>>()
                .join("&"),
        );
        Self {
            url,
            auth: HubAuth::None,
            ttl: DEFAULT_TOKEN_TTL,
            initial_last_event_id: None,
            retry_delay: Duration::from_secs(1),
            max_retries: 0,
            inner: None,
        }
    }

    /// 注入外部令牌（`Authorization: Bearer`）
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.auth = HubAuth::Token(token.into());
        self
    }

    /// 本地签发订阅 JWT（HS256，`mercure.subscribe` claim = `subscribe`
    /// 选择器），连接时即时签发
    pub fn with_jwt(mut self, secret: impl Into<String>, subscribe: &[&str]) -> Self {
        self.auth = HubAuth::Jwt {
            secret: secret.into(),
            selectors: Some(subscribe.iter().map(|s| s.to_string()).collect()),
        };
        self
    }

    /// 设置初始 Last-Event-ID（应用侧持久化的断点：首连即从该 id 之后续传）
    pub fn with_last_event_id(mut self, id: impl Into<String>) -> Self {
        self.initial_last_event_id = Some(id.into());
        self
    }

    /// 设置断线重连等待间隔（`retry:` 字段可覆盖）
    pub fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// 设置断线重连上限（默认无限重试）
    pub fn with_max_retries(mut self, max: u32) -> Self {
        self.max_retries = max;
        self
    }

    /// 最近一次收到的事件 id（应用侧持久化断点用；未收到事件时回落初始
    /// 断点值）
    pub fn last_event_id(&self) -> Option<&str> {
        self.inner
            .as_ref()
            .and_then(|sub| sub.last_event_id())
            .or(self.initial_last_event_id.as_deref())
    }

    /// 取下一条更新；首连按需建立（Bearer JWT + Last-Event-ID），断线自动
    /// 重连带最近事件 id 续传
    pub async fn next_event(&mut self) -> anyhow::Result<MercureEvent> {
        if self.inner.is_none() {
            self.inner = Some(self.build_subscriber()?);
        }
        let ev = self
            .inner
            .as_mut()
            .expect("subscriber just built")
            .next_event()
            .await?;
        Ok(MercureEvent::from(ev))
    }

    /// 构建 SSE 订阅器（鉴权头 + 断点参数装配）
    fn build_subscriber(&self) -> anyhow::Result<SseSubscriber> {
        let mut headers = Vec::new();
        if let Some(token) = self.auth.bearer_token(HubClaimKind::Subscribe, self.ttl)? {
            headers.push(bearer_header(&token));
        }
        let mut sub = SseSubscriber::new(&self.url).with_headers(headers);
        if let Some(id) = &self.initial_last_event_id {
            sub = sub.with_last_event_id(id.clone());
        }
        sub = sub.with_retry_delay(self.retry_delay);
        if self.max_retries > 0 {
            sub = sub.with_max_retries(self.max_retries);
        }
        Ok(sub)
    }
}
