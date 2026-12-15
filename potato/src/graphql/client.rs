//! GraphQL 客户端（薄封装，零新增依赖）：POST 信封 + graphql-transport-ws
//! 订阅。查询文本由 `#[potato::graphql]` 顺带生成的宏产出（结构体选择集
//! 按 `GQL_DESC` 树自动渲染，参数值经 `__inline` 内联），本模块只负责信封
//! 收发、订阅协议循环与错误反解析。设计要点（正本 design.md GraphQL 节
//! 客户端段）：
//!
//! - `XxxQuery!()` → query（选择集 = 根对象全字段，跳过 subscription
//!   字段；参数走 variables 信封）；`XxxQuery!(id: 1, ...)` 带参；
//! - `XxxRename!(id: 1, new_name: "bob")` → mutation（方法名进宏名，
//!   `#[potato::graphql(mutation)]` impl 每方法顺带生成；值内联渲染；
//!   返回类型在展开期已知，非标量时按其追选择集）；
//! - `XxxQuery!(tick)` / `(..., tick, limit: 5)` → subscription（Stream
//!   字段选择集按其 item 类型渲染）；
//! - 端点路径是客户端方法首参——`query/mutate/subscribe/query_raw` 统一
//!   `(path, 载荷)` 形态，宏产物不携带路径；
//! - 错误形态 `Result<T, Vec<GraphqlError>>`（信封原样；传输层错误归一
//!   为单元素 Vec）。

use std::marker::PhantomData;

use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};

use super::schema::{GqlKind, GqlTypeDesc, GqlTypeRef};
use super::GraphqlError;
use crate::{Headers, HttpResponseBody, WsFrame, Websocket};

/// 订阅消息 id（客户端单订阅单连接，固定 id 足够）。
const SUB_ID: &str = "1";

// ---------- 调用载体（宏产物） ----------

/// 一次 GraphQL 调用的完整描述（`XxxQuery!` / 每方法 mutation 宏产物；
/// 字段不公开，只能由宏与 [`GraphqlClient::query_raw`] 构造；端点路径由
/// 客户端方法首参携带，不在此处）。
pub struct GqlCall {
    pub(crate) text: String,
    pub(crate) vars: Map<String, Value>,
    pub(crate) ws: bool,
    /// mutation/subscription 根字段名（响应 data 需先剥该层再反序列化；
    /// query 的 data 本身即 T 的形状，为 None）。
    pub(crate) root_field: Option<&'static str>,
}

/// 参数值内联（宏体专用）：任意可序列化值 → JSON 值，渲染阶段转 GraphQL
/// 字面量 / variables 元素。
pub fn __inline<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

// ---------- 选择集渲染（GQL_DESC 树 → 文本） ----------

/// 类型引用剥壳取选择集（标量返回空——调用侧据此省略花括号）。
fn sel_of_ty(ty: &GqlTypeRef) -> String {
    match ty {
        GqlTypeRef::NonNull(inner) | GqlTypeRef::Nullable(inner) | GqlTypeRef::List(inner) => {
            sel_of_ty(inner)
        }
        GqlTypeRef::Named(desc) => sel_of_desc(desc),
    }
}

/// 对象/union 选择集文本：字段全量展开（subscription 字段跳过——仅
/// subscription operation 可执行）；union 展开为内联片段并带 `__typename`
/// （配合 `#[serde(tag = "__typename")]` 反序列化判别）。
fn sel_of_desc(desc: &GqlTypeDesc) -> String {
    match desc.kind {
        GqlKind::Scalar => String::new(),
        GqlKind::Object => format!("{{ {} }}", fields_of_desc(desc)),
        GqlKind::Union => {
            let mut s = String::from("{ __typename");
            for (name, member) in desc.members {
                s.push_str(" ... on ");
                s.push_str(name);
                s.push(' ');
                s.push_str(&sel_of_desc(member));
            }
            s.push_str(" }");
            s
        }
    }
}

/// 裸字段列表（不带外层花括号——根层 `{ ... }` 包裹用）。
fn fields_of_desc(desc: &GqlTypeDesc) -> String {
    let mut s = String::new();
    for f in desc.fields {
        if f.subscription_only {
            continue;
        }
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(f.name);
        let sub = sel_of_ty(f.ty);
        if !sub.is_empty() {
            s.push(' ');
            s.push_str(&sub);
        }
    }
    s
}

/// mutation 根字段内联参数渲染：JSON 值 → GraphQL 字面量（对象键不带
/// 引号，其余与 JSON 同形；JSON 字符串转义集是 GraphQL 的子集）。
fn render_inline_args(text: &mut String, args: &[(impl AsRef<str>, Value)]) {
    if args.is_empty() {
        return;
    }
    text.push('(');
    for (i, (name, v)) in args.iter().enumerate() {
        if i > 0 {
            text.push_str(", ");
        }
        text.push_str(name.as_ref());
        text.push_str(": ");
        text.push_str(&inline_literal(v));
    }
    text.push(')');
}

fn inline_literal(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", k, inline_literal(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(inline_literal).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::String(_) => v.to_string(),
        _ => v.to_string(),
    }
}

// ---------- compose（宏体专用入口） ----------

/// query：`{ 根对象全字段选择集 }`，参数走 variables 信封。
pub fn compose_query(root: &'static GqlTypeDesc, vars: Vec<(&'static str, Value)>) -> GqlCall {
    let text = format!("{{ {} }}", fields_of_desc(root));
    GqlCall {
        text,
        vars: vars_map(vars),
        ws: false,
        root_field: None,
    }
}

/// mutation：`mutation { 方法(内联参数) [选择集] }`。每方法宏产物——
/// 返回类型在展开期已知（`strip_result` 后的 `&'static GqlTypeRef`），
/// 选择集直接按其渲染；标量返回选择集为空（调用侧据此省略花括号）。
pub fn compose_mutation_typed(
    ty: &'static GqlTypeRef,
    field: &'static str,
    args: Vec<(&'static str, Value)>,
) -> GqlCall {
    let mut text = String::from("mutation { ");
    text.push_str(field);
    render_inline_args(&mut text, &args);
    let sel = sel_of_ty(ty);
    if !sel.is_empty() {
        text.push(' ');
        text.push_str(&sel);
    }
    text.push_str(" }");
    GqlCall {
        text,
        vars: vars_map(Vec::new()),
        ws: false,
        root_field: Some(field),
    }
}

/// subscription：`subscription { Stream字段 [选择集] }`。选择集按字段
/// item 类型渲染；字段不在描述里时省略选择集（服务端校验自然报错）。
pub fn compose_sub(
    root: &'static GqlTypeDesc,
    field: &'static str,
    vars: Vec<(&'static str, Value)>,
) -> GqlCall {
    let sel = root
        .fields
        .iter()
        .find(|f| f.name == field)
        .map(|f| sel_of_ty(f.ty))
        .unwrap_or_default();
    let mut text = String::from("subscription { ");
    text.push_str(field);
    if !sel.is_empty() {
        text.push(' ');
        text.push_str(&sel);
    }
    text.push_str(" }");
    GqlCall {
        text,
        vars: vars_map(vars),
        ws: true,
        root_field: Some(field),
    }
}

fn vars_map(vars: Vec<(&'static str, Value)>) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in vars {
        m.insert(k.to_string(), v);
    }
    m
}

// ---------- 客户端 ----------

/// GraphQL 客户端：`base` 为服务根（含 scheme，如 `http://127.0.0.1:8080`），
/// 端点路径为各方法首参。零连接池（每调用独立请求，对齐 potato
/// 单发自由函数形态）。
pub struct GraphqlClient {
    base: String,
}

impl GraphqlClient {
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
        }
    }

    /// query 调用（宏产物携带选择集；路径为方法首参）。
    pub async fn query<T: DeserializeOwned>(
        &self,
        path: &str,
        call: GqlCall,
    ) -> Result<T, Vec<GraphqlError>> {
        self.send::<T>(path, &call).await
    }

    /// mutation 调用（与 query 同走 HTTP POST 信封）。
    pub async fn mutate<T: DeserializeOwned>(
        &self,
        path: &str,
        call: GqlCall,
    ) -> Result<T, Vec<GraphqlError>> {
        self.send::<T>(path, &call).await
    }

    /// 手写完整 query 逃生门（别名/指令/变量等高级特性；零校验直发）。
    pub async fn query_raw<T: DeserializeOwned>(
        &self,
        path: &str,
        query: impl Into<String>,
    ) -> Result<T, Vec<GraphqlError>> {
        let call = GqlCall {
            text: query.into(),
            vars: Map::new(),
            ws: false,
            root_field: None,
        };
        self.send::<T>(path, &call).await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        path: &str,
        call: &GqlCall,
    ) -> Result<T, Vec<GraphqlError>> {
        if call.ws {
            return Err(vec![GraphqlError::new(
                "subscription call must go through subscribe()",
            )]);
        }
        let url = format!("{}{}", self.base, path);
        let body = json!({"query": call.text, "variables": call.vars});
        let res = crate::client::post(
            &url,
            body.to_string().into_bytes(),
            vec![Headers::Content_Type("application/json".into())],
        )
        .await
        .map_err(|e| vec![GraphqlError::new(format!("graphql transport: {e}"))])?;
        if res.http_code != 200 {
            let detail = match &res.body {
                HttpResponseBody::Data(b) => String::from_utf8_lossy(b).to_string(),
                _ => String::new(),
            };
            return Err(vec![GraphqlError::new(format!(
                "graphql endpoint returned HTTP {}: {detail}",
                res.http_code
            ))]);
        }
        let bytes = match res.body {
            HttpResponseBody::Data(b) => b,
            _ => return Err(vec![GraphqlError::new("streaming response unsupported")]),
        };
        let env: Value = serde_json::from_slice(&bytes)
            .map_err(|e| vec![GraphqlError::new(format!("invalid envelope: {e}"))])?;
        parse_envelope_at::<T>(env, call.root_field)
    }

    /// 订阅：同路径 GET 变体端点 WS 升级，graphql-transport-ws 协议闭环
    /// （connection_init/ack → subscribe → 逐帧收）。单订阅单连接。
    pub async fn subscribe<T: DeserializeOwned>(
        &self,
        path: &str,
        call: GqlCall,
    ) -> Result<Subscription<T>, Vec<GraphqlError>> {
        if !call.ws {
            return Err(vec![GraphqlError::new(
                "query/mutation call must go through query()/mutate()",
            )]);
        }
        let url = to_ws_url(&format!("{}{}", self.base, path));
        let mut ws = Websocket::connect(&url, Vec::new())
            .await
            .map_err(|e| vec![GraphqlError::new(format!("ws transport: {e}"))])?;
        ws.send_text(r#"{"type":"connection_init"}"#)
            .await
            .map_err(|e| vec![GraphqlError::new(format!("ws send: {e}"))])?;
        loop {
            match ws.recv().await {
                Ok(WsFrame::Text(t)) => {
                    let msg: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    match msg.get("type").and_then(Value::as_str) {
                        Some("connection_ack") => break,
                        Some("ping") => {
                            let _ = ws.send_text(r#"{"type":"pong"}"#).await;
                        }
                        _ => {}
                    }
                }
                Ok(WsFrame::Close(_)) => {
                    return Err(vec![GraphqlError::new(
                        "connection closed before connection_ack",
                    )]);
                }
                _ => return Err(vec![GraphqlError::new("non-text frame before ack")]),
            }
        }
        let msg = json!({
            "type": "subscribe",
            "id": SUB_ID,
            "payload": {"query": call.text, "variables": call.vars},
        });
        ws.send_text(&msg.to_string())
            .await
            .map_err(|e| vec![GraphqlError::new(format!("ws send: {e}"))])?;
        Ok(Subscription {
            ws,
            done: false,
            _pd: PhantomData,
        })
    }
}

fn to_ws_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        url.to_string()
    }
}

fn ws_err(e: impl std::fmt::Display) -> Vec<GraphqlError> {
    vec![GraphqlError::new(format!("ws transport: {e}"))]
}

// ---------- 订阅 ----------

/// 活跃订阅（graphql-transport-ws）。[`Subscription::recv`] 逐项收
/// `next` 帧载荷；`Ok(None)` = 流结束（服务端 complete 或连接关闭）。
pub struct Subscription<T> {
    ws: Websocket,
    done: bool,
    _pd: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> Subscription<T> {
    /// 收下一项：`Ok(Some(item))` / `Ok(None)`（流结束）/ `Err(errors)`
    /// （error 帧或本项 errors 非空）。
    pub async fn recv(&mut self) -> Result<Option<T>, Vec<GraphqlError>> {
        if self.done {
            return Ok(None);
        }
        loop {
            let frame = self
                .ws
                .recv()
                .await
                .map_err(ws_err)?;
            match frame {
                WsFrame::Text(t) => {
                    let msg: Value = serde_json::from_str(&t)
                        .map_err(|e| vec![GraphqlError::new(format!("invalid ws frame: {e}"))])?;
                    match msg.get("type").and_then(Value::as_str).unwrap_or("") {
                        "next" => {
                            let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
                            let errs = payload
                                .get("errors")
                                .map(errors_from_value)
                                .unwrap_or_default();
                            if !errs.is_empty() {
                                return Err(errs);
                            }
                            let item = payload
                                .get("data")
                                .and_then(|d| d.as_object())
                                .and_then(|o| o.values().next())
                                .cloned()
                                .ok_or_else(|| vec![GraphqlError::new("next frame missing data")])?;
                            let val = serde_json::from_value::<T>(item).map_err(|e| {
                                vec![GraphqlError::new(format!("deserialize item: {e}"))]
                            })?;
                            return Ok(Some(val));
                        }
                        "error" => {
                            let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
                            return Err(errors_from_value(&payload));
                        }
                        "complete" => {
                            self.done = true;
                            return Ok(None);
                        }
                        "ping" => {
                            let _ = self.ws.send_text(r#"{"type":"pong"}"#).await;
                        }
                        "pong" => {}
                        "connection_close" => {
                            self.done = true;
                            return Ok(None);
                        }
                        _ => {
                            return Err(vec![GraphqlError::new("unknown ws message type")]);
                        }
                    }
                }
                WsFrame::Close(_) => {
                    self.done = true;
                    return Ok(None);
                }
                WsFrame::Binary(_) => {
                    return Err(vec![GraphqlError::new("binary ws frames unsupported")]);
                }
            }
        }
    }

    /// 主动取消订阅（发 complete 并收尾连接；此后 recv 恒 Ok(None)）。
    pub async fn complete(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let _ = self
            .ws
            .send_text(&json!({"type": "complete", "id": SUB_ID}).to_string())
            .await;
        let _ = self.ws.send_close().await;
    }
}

// ---------- 信封解析 ----------

fn parse_envelope_at<T: DeserializeOwned>(
    env: Value,
    root_field: Option<&str>,
) -> Result<T, Vec<GraphqlError>> {
    let errs = env
        .get("errors")
        .map(errors_from_value)
        .unwrap_or_default();
    if !errs.is_empty() {
        return Err(errs);
    }
    let data = env
        .get("data")
        .ok_or_else(|| vec![GraphqlError::new("envelope missing data")])?;
    if data.is_null() {
        return Err(vec![GraphqlError::new("data is null")]);
    }
    // mutation/subscription：data = {根字段: T}，剥一层；query：data 即 T
    let data = match root_field {
        Some(name) => data.get(name).ok_or_else(|| {
            vec![GraphqlError::new(format!("envelope missing root field `{name}`"))]
        })?,
        None => data,
    };
    serde_json::from_value::<T>(data.clone())
        .map_err(|e| vec![GraphqlError::new(format!("deserialize data: {e}"))])
}

/// errors 数组（或 error 帧载荷）→ `Vec<GraphqlError>`（宽松：非对象
/// 元素整段入 message）。
fn errors_from_value(v: &Value) -> Vec<GraphqlError> {
    let items: Vec<&Value> = match v {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    };
    items
        .iter()
        .map(|item| {
            let mut err = match item.get("message").and_then(Value::as_str) {
                Some(m) => GraphqlError::new(m),
                None => GraphqlError::new(item.to_string()),
            };
            if let Some(locs) = item.get("locations").and_then(Value::as_array) {
                for loc in locs {
                    if let (Some(l), Some(c)) = (
                        loc.get("line").and_then(Value::as_u64),
                        loc.get("column").and_then(Value::as_u64),
                    ) {
                        err = err.with_location(l as usize, c as usize);
                    }
                }
            }
            if let Some(path) = item.get("path").and_then(Value::as_array) {
                let segs = path
                    .iter()
                    .filter_map(|seg| match seg {
                        Value::String(s) => Some(super::PathSeg::Field(s.clone())),
                        Value::Number(n) => n.as_u64().map(|i| super::PathSeg::Index(i as usize)),
                        _ => None,
                    })
                    .collect();
                err = err.with_path(segs);
            }
            err
        })
        .collect()
}
