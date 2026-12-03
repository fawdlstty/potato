//! Mercure hub 模块（feature = "mercure"）。
//!
//! SSE 发布订阅中心（W3C Mercure hub 规范子集）：
//! - GET `{mount}?topic=X&topic=Y` 建立订阅：JWT `mercure.subscribe` 选择器
//!   授权（`*` / 尾段 `path/*` / 精确匹配）、`Last-Event-ID` 从历史环缓冲
//!   回放续传，响应为 SSE 流；
//! - POST `{mount}` 发布事件：表单 `topic[]` + `data`（可选 `private` /
//!   `type` / `retry`），JWT `mercure.publish` 授权，返回新事件 id；
//! - 服务端进程内可经 [`MercureHub::publish`] / [`MercureHub::publish_private`]
//!   直接推送（不走 HTTP 鉴权）。
//!
//! 事件 id 全 hub 单调递增；历史环缓冲容量经 [`MercureHub::set_history_size`]
//! 调整，超限丢弃最老。挂载经 `ctx.use_mercure(path, hub)` 接入管线
//! （`path` 覆盖构造时的默认挂载路径）：`handle_request` 路径不匹配返回
//! `None`，匹配则完整处理并返回 `Some(res)`。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::fmt::Write as _;

use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::utils::path::normalize_mount;
use crate::utils::string::StringExt;
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// jsonwebtoken 再导出：测试/示例造 Mercure JWT 用（HS256 + `mercure` claim）。
pub use jsonwebtoken;

/// 单条事件（历史缓冲与回放共用）。
struct Event {
    id: u64,
    topics: Vec<String>,
    data: String,
    private: bool,
    event_type: Option<String>,
    retry: Option<u64>,
}

/// 一个 SSE 订阅者：写半边句柄 + 订阅请求的 topic 集合 + 授权选择器。
struct Subscriber {
    tx: mpsc::Sender<Vec<u8>>,
    /// 本次订阅请求声明的 topic（只收这些 topic 的事件）
    requested: Vec<String>,
    /// JWT `mercure.subscribe` 选择器；`None` = anonymous 订阅
    /// （public 事件照常按请求 topic 投递，private 一律不可见）
    selectors: Option<Vec<String>>,
    /// 携带有效 JWT（private 事件硬性要求）
    authenticated: bool,
}

#[derive(Default)]
struct HubState {
    subscribers: Vec<Subscriber>,
    history: VecDeque<Event>,
}

/// JWT 顶层 claim：`{"mercure": {"subscribe": [...], "publish": [...]}}`，
/// `mercure` 与其内数组均可省略；其余 claim（exp 等）原样透传不解析。
#[derive(Debug, Default, Deserialize)]
struct MercureClaims {
    #[serde(default)]
    mercure: MercureClaim,
}

#[derive(Debug, Default, Deserialize)]
struct MercureClaim {
    #[serde(default)]
    subscribe: Option<Vec<String>>,
    #[serde(default)]
    publish: Option<Vec<String>>,
}

/// JWT 鉴权结果。
enum AuthCheck {
    /// 未携带 Authorization 头
    NoToken,
    /// 有效 JWT
    Valid(MercureClaims),
    /// 携带了 JWT 但解析/校验失败
    Invalid,
}

/// Mercure hub 实例：挂载到管线后处理订阅与发布，也可服务端直接推送。
pub struct MercureHub {
    /// 挂载路径（RwLock 内部可变：挂载处 `use_mercure(path, ..)` 可覆盖
    /// 构造默认值，路径匹配与发现 Link 头都读该值）
    mount_path: RwLock<String>,
    jwt_secret: String,
    anonymous_subscribe: bool,
    anonymous_publish: bool,
    history_size: usize,
    state: Mutex<HubState>,
    next_id: AtomicU64,
}

/// 选择器匹配：`*` 全通配；尾段 `path/*` 通配（`/books/*` 匹配 `/books/42`
/// 但不匹配 `/books/42/reviews`）；其余精确匹配。
fn selector_matches(selector: &str, topic: &str) -> bool {
    if selector == "*" {
        return true;
    }
    if let Some(prefix) = selector.strip_suffix("/*") {
        // 前缀带 '/' 补齐后按段匹配：/books/* → "/books/"
        let prefix = format!("{prefix}/");
        if !topic.starts_with(&prefix) {
            return false;
        }
        let rest = &topic[prefix.len()..];
        // 必须恰好多出一段：非空且不含 '/'
        return !rest.is_empty() && !rest.contains('/');
    }
    selector == topic
}

/// urlencoded 解析（查询串与 form 体同构）：按 `&`/`=` 切分后 %XX/+ 解码。
fn parse_urlencoded_pairs(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (k.url_decode(), v.url_decode())
        })
        .collect()
}

/// 按 Mercure SSE 事件格式序列化：`id:` / 可选 `event:` / 可选 `retry:` /
/// `data:`（按行拆多行）/ 空行结束。
fn format_event(id: u64, event_type: Option<&str>, retry: Option<u64>, data: &str) -> Vec<u8> {
    let mut out = String::with_capacity(data.len() + 64);
    let _ = writeln!(out, "id: {id}");
    if let Some(event_type) = event_type {
        let _ = writeln!(out, "event: {event_type}");
    }
    if let Some(retry) = retry {
        let _ = writeln!(out, "retry: {retry}");
    }
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
        out.push('\n');
    }
    out.push('\n');
    out.into_bytes()
}

impl MercureHub {
    /// 创建 hub：`mount_path` 为挂载路径（如 `/hub`），`jwt_secret` 为 HS256
    /// 密钥。默认不允许 anonymous 订阅/发布，历史缓冲 1024 条。
    pub fn new(mount_path: impl Into<String>, jwt_secret: impl Into<String>) -> Self {
        Self {
            mount_path: RwLock::new(normalize_mount(&mount_path.into())),
            jwt_secret: jwt_secret.into(),
            anonymous_subscribe: false,
            anonymous_publish: false,
            history_size: 1024,
            state: Mutex::new(HubState::default()),
            next_id: AtomicU64::new(1),
        }
    }

    /// 覆盖挂载路径（挂载处 `ctx.use_mercure(path, hub)` 注册时调用，后写
    /// 覆盖先写）：路径匹配与订阅响应的 `mercure-hub` 发现 Link 头一并
    /// 生效。路径自动归一化（补前导 '/'、去多余尾随 '/'）。
    pub fn set_mount_path(&self, path: impl Into<String>) {
        *self.mount_path.write().unwrap_or_else(|p| p.into_inner()) =
            normalize_mount(&path.into());
    }

    /// 读当前挂载路径（锁毒化时取回内部数据继续工作）。
    fn mount(&self) -> String {
        self.mount_path
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 开关 anonymous 订阅/发布（默认双 false：无 JWT 一律 401）。
    pub fn allow_anonymous(&mut self, subscribe: bool, publish: bool) -> &mut Self {
        self.anonymous_subscribe = subscribe;
        self.anonymous_publish = publish;
        self
    }

    /// 设置历史环缓冲容量（Last-Event-ID 回放窗口），默认 1024。
    pub fn set_history_size(&mut self, n: usize) -> &mut Self {
        self.history_size = n;
        self
    }

    /// 服务端进程内直接发布（不走 HTTP、不鉴权），返回事件 id 字符串。
    pub fn publish(&self, topics: &[&str], data: impl Into<String>) -> String {
        self.dispatch(topics, data.into(), false, None, None)
    }

    /// 服务端进程内直接发布 private 事件：仅对 exact topic 有 subscribe
    /// 授权（且持有效 JWT）的订阅者可见，anonymous 订阅者收不到。
    pub fn publish_private(&self, topics: &[&str], data: impl Into<String>) -> String {
        self.dispatch(topics, data.into(), true, None, None)
    }

    /// 当前活跃订阅者数量（惰性清理：写通道已断开的条目顺带剔除）。
    pub fn subscriber_count(&self) -> usize {
        let mut state = self.state.lock().expect("mercure hub state poisoned");
        state.subscribers.retain(|sub| !sub.tx.is_closed());
        state.subscribers.len()
    }

    /// 管线挂载入口：路径不匹配本挂载 → `None`；匹配 → 完整处理返回响应。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.url_path != self.mount() {
            return None;
        }
        match req.method {
            HttpMethod::GET => Some(self.handle_subscribe(req)),
            HttpMethod::POST => Some(self.handle_publish(req)),
            _ => Some(HttpResponse::text("method not allowed").with_status(405)),
        }
    }

    /// 分发一条事件：分配 id、入历史缓冲（超限逐出最老）、投递全部匹配
    /// 订阅者；写通道已满/已断开的订阅者剔除。返回新事件 id。
    fn dispatch(
        &self,
        topics: &[&str],
        data: String,
        private: bool,
        event_type: Option<String>,
        retry: Option<u64>,
    ) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let event_topics: Vec<String> = topics.iter().map(|t| (*t).to_string()).collect();
        let bytes = format_event(id, event_type.as_deref(), retry, &data);
        let mut state = self.state.lock().expect("mercure hub state poisoned");
        state.history.push_back(Event {
            id,
            topics: event_topics.clone(),
            data,
            private,
            event_type,
            retry,
        });
        while state.history.len() > self.history_size {
            state.history.pop_front();
        }
        let mut dead = Vec::new();
        for (idx, sub) in state.subscribers.iter().enumerate() {
            if subscriber_wants(sub, &event_topics, private)
                && sub.tx.try_send(bytes.clone()).is_err()
            {
                dead.push(idx);
            }
        }
        for idx in dead.into_iter().rev() {
            state.subscribers.remove(idx);
        }
        id.to_string()
    }

    /// 解析 Authorization: Bearer <JWT>（scheme 大小写不敏感）。
    fn check_jwt(&self, req: &HttpRequest) -> AuthCheck {
        let Some(raw) = req.get_header("Authorization") else {
            return AuthCheck::NoToken;
        };
        let mut parts = raw.split_whitespace();
        let scheme = parts.next().unwrap_or("");
        let token = parts.next().unwrap_or("");
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() || parts.next().is_some() {
            return AuthCheck::Invalid;
        }
        // Mercure claim 集合不带 exp 也合法：清掉默认必填 claim，
        // exp 存在时仍校验；不校验 aud（hub 未配置 audience）。
        let mut validation = Validation::new(Algorithm::HS256);
        validation.required_spec_claims.clear();
        validation.validate_aud = false;
        match decode::<MercureClaims>(
            token,
            &DecodingKey::from_secret(self.jwt_secret.as_bytes()),
            &validation,
        ) {
            Ok(data) => AuthCheck::Valid(data.claims),
            Err(_) => AuthCheck::Invalid,
        }
    }

    /// GET 订阅：topic 必填（400）→ JWT 鉴权（401）→ 历史回放 + 注册实时
    /// 订阅者 → SSE 响应（附 mercure-hub 发现 Link 头）。
    fn handle_subscribe(&self, req: &HttpRequest) -> HttpResponse {
        let query = req.raw_query().unwrap_or("");
        let pairs = parse_urlencoded_pairs(query);
        let requested: Vec<String> = pairs
            .iter()
            .filter(|(k, _)| k == "topic" || k == "topic[]")
            .map(|(_, v)| v.clone())
            .collect();
        if requested.is_empty() {
            return HttpResponse::text("missing topic parameter").with_status(400);
        }

        let (selectors, authenticated) = match self.check_jwt(req) {
            AuthCheck::Valid(claims) => (Some(claims.mercure.subscribe.unwrap_or_default()), true),
            AuthCheck::NoToken if self.anonymous_subscribe => (None, false),
            _ => return HttpResponse::text("subscription unauthorized").with_status(401),
        };

        // Last-Event-ID：头优先，缺失回落查询参数同名
        let last_event_id = req
            .get_header("Last-Event-ID")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .or_else(|| {
                pairs
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("last-event-id"))
                    .and_then(|(_, v)| v.trim().parse::<u64>().ok())
            });
        let replay_from = last_event_id.unwrap_or(0);

        // 通道容量至少能装下一整段历史回放
        let (tx, rx) = mpsc::channel::<Vec<u8>>(self.history_size.max(64));
        {
            let mut state = self.state.lock().expect("mercure hub state poisoned");
            let subscriber = Subscriber {
                tx,
                requested,
                selectors,
                authenticated,
            };
            // 先从历史缓冲回放 id 之后该订阅者可收的全部事件，再进实时流
            for event in state
                .history
                .iter()
                .skip_while(|event| event.id <= replay_from)
            {
                if subscriber_wants(&subscriber, &event.topics, event.private) {
                    let _ = subscriber.tx.try_send(format_event(
                        event.id,
                        event.event_type.as_deref(),
                        event.retry,
                        &event.data,
                    ));
                }
            }
            state.subscribers.push(subscriber);
        }

        let mut res = HttpResponse::sse(rx);
        res.add_header(
            "Link".into(),
            format!("<{}>; rel=\"mercure-hub\"", self.mount()).into(),
        );
        res
    }

    /// POST 发布：表单 topic[]（多值，手解析原始体保底防同键折叠）+ data +
    /// 可选 private/type/retry → publish claim 鉴权（不匹配 → 401）→
    /// 分发 → 200 响应体为新事件 id。表单 id 字段按规范忽略（hub 统一分配）。
    fn handle_publish(&self, req: &HttpRequest) -> HttpResponse {
        let mut pairs = parse_urlencoded_pairs(&String::from_utf8_lossy(&req.body[..]));
        if pairs.is_empty() {
            // 原始体解析不到时以框架已解析的 body_pairs 兜底
            pairs.extend(
                req.body_pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string())),
            );
        }
        let topics: Vec<String> = pairs
            .iter()
            .filter(|(k, _)| k == "topic" || k == "topic[]")
            .map(|(_, v)| v.clone())
            .collect();
        if topics.is_empty() {
            return HttpResponse::text("missing topic parameter").with_status(400);
        }
        let data = pairs
            .iter()
            .find(|(k, _)| k == "data")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let private = pairs
            .iter()
            .any(|(k, v)| k == "private" && v.eq_ignore_ascii_case("true"));
        let event_type = pairs
            .iter()
            .find(|(k, _)| k == "type")
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty());
        let retry = pairs
            .iter()
            .find(|(k, _)| k == "retry")
            .and_then(|(_, v)| v.trim().parse::<u64>().ok());

        let topic_refs: Vec<&str> = topics.iter().map(|t| t.as_str()).collect();
        let authorized = match self.check_jwt(req) {
            AuthCheck::NoToken => self.anonymous_publish,
            AuthCheck::Valid(claims) => claims
                .mercure
                .publish
                .map(|selectors| {
                    topic_refs
                        .iter()
                        .any(|t| selectors.iter().any(|s| selector_matches(s, t)))
                })
                .unwrap_or(false),
            AuthCheck::Invalid => false,
        };
        if !authorized {
            return HttpResponse::text("publish unauthorized").with_status(401);
        }

        let id = self.dispatch(&topic_refs, data, private, event_type, retry);
        HttpResponse::text(id)
    }
}

/// 订阅者是否接收该事件：事件 topic 命中订阅请求集合；JWT 订阅者按
/// `mercure.subscribe` 选择器过滤（无匹配选择器静默丢弃）；anonymous
/// 订阅者 public 事件照常投递；private 事件要求持有效 JWT 且选择器授权。
fn subscriber_wants(sub: &Subscriber, event_topics: &[String], private: bool) -> bool {
    if private && !sub.authenticated {
        return false;
    }
    event_topics.iter().any(|t| {
        sub.requested.iter().any(|r| r == t)
            && match &sub.selectors {
                // anonymous：private 已被上方拦截，public 放行
                None => true,
                Some(selectors) => selectors.iter().any(|s| selector_matches(s, t)),
            }
    })
}
