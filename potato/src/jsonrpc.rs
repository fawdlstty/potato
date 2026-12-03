//! JSON-RPC 2.0 泛化模块（feature = "jsonrpc"）。
//!
//! 通用 RPC 信封（id/method/params/result）的解析与响应封装，供自建
//! JSON-RPC over HTTP 服务复用（Ethereum、LSP-over-HTTP、大量 AI/链上
//! API 的事实标准信封）；mcp/a2a 模块的传输层信封同源于此。
//!
//! [`JsonRpcServer`] 提供方法注册表形态的通用服务端：挂载路径精确命中时
//! 处理 POST——非法 UTF-8/JSON 回 -32700、batch 数组与请求形态不符回
//! -32600、无 id 通知回 202、未知方法回 -32601；路径不匹配返回 None 回落
//! 普通管线（挂载范式与 mcp/a2a 同款，经 `ctx.use_jsonrpc(path, server)`
//! 接入，`path` 覆盖构造时的默认挂载路径）。单条请求简化不支持 batch
//! 数组的逐条应答语义。
//!
//! 客户端侧由 [`client_request`]/[`client_notification`]/[`parse_response`]
//! 提供对等的信封封装与响应解析（mcp/a2a 客户端共用）。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use rustc_hash::FxHashMap;
use serde_json::{json, Value};

use crate::utils::path::normalize_mount;
use crate::{HttpMethod, HttpRequest, HttpResponse};

// ---------- 标准 JSON-RPC 2.0 错误码 ----------

/// Parse error：非法 UTF-8 或非法 JSON。
pub const PARSE_ERROR: i64 = -32700;
/// Invalid Request：batch 数组、jsonrpc 版本不符或请求形态非法。
pub const INVALID_REQUEST: i64 = -32600;
/// Method not found。
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Invalid params。
pub const INVALID_PARAMS: i64 = -32602;
/// Internal error。
pub const INTERNAL_ERROR: i64 = -32603;
/// 服务端自定义错误码保留区间起点（-32000 ~ -32099）。
pub const SERVER_ERROR_START: i64 = -32000;
/// 服务端自定义错误码保留区间终点。
pub const SERVER_ERROR_END: i64 = -32099;

// ---------- 信封解析与封装 ----------

/// 解析后的 JSON-RPC 2.0 请求（batch 数组由 [`parse_body`] 先行拦截为
/// -32600）。
#[derive(Debug)]
pub struct RpcRequest {
    pub method: String,
    /// 缺省时为 Null。
    pub params: Value,
    /// None = 通知（无 id 字段，不回响应）；Some(Null) = 显式 null id 的请求。
    pub id: Option<Value>,
}

/// JSON-RPC 协议层错误（code + message）；dispatch 返回 Err 时序列化为
/// 响应的 error 对象。业务错误不应使用本类型（参考 mcp 工具的
/// `result.isError` 通道）。
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 标准 Internal error 快捷构造。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }
}

/// 校验并抽取请求对象：`jsonrpc` 必须为 "2.0"、`method` 必须为字符串，
/// 否则返回 None（调用方回 -32600 Invalid Request）。batch 数组的拦截在
/// 字节层入口 [`parse_body`] 完成，本函数不再区分数组载荷。
pub fn parse_request(payload: &Value) -> Option<RpcRequest> {
    let obj = payload.as_object()?;
    if obj.get("jsonrpc")?.as_str()? != "2.0" {
        return None;
    }
    let method = obj.get("method")?.as_str()?.to_owned();
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    let id = obj.get("id").cloned();
    Some(RpcRequest { method, params, id })
}

/// 从请求体字节解析单个 JSON-RPC 2.0 请求：非法 UTF-8/JSON →
/// PARSE_ERROR；batch 数组或请求形态不符 → INVALID_REQUEST。
pub fn parse_body(body: &[u8]) -> Result<RpcRequest, RpcError> {
    let payload = std::str::from_utf8(body)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .ok_or_else(|| RpcError::new(PARSE_ERROR, "Parse error"))?;
    // batch 数组按规范应逐条应答，potato 全系简化为单条 -32600
    if payload.is_array() {
        return Err(RpcError::new(
            INVALID_REQUEST,
            "batch requests are not supported",
        ));
    }
    parse_request(&payload).ok_or_else(|| RpcError::new(INVALID_REQUEST, "Invalid Request"))
}

/// 成功响应。id 来自请求（通知在上游已被 202 短路，不会到达这里）。
pub fn success_response(id: Option<&Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// 错误响应；id 未知（解析失败/非对象载荷）时传 None，序列化为 null。
pub fn error_response(id: Option<&Value>, error: &RpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": error.code,
            "message": error.message,
        },
    })
}

// ---------- 客户端信封封装 ----------

/// 客户端请求信封：`id` 为调用方生成的请求标识（服务端原样回带）；`params`
/// 为 Null 时不携带 params 字段。
pub fn client_request(id: u64, method: impl Into<String>, params: &Value) -> Value {
    let mut envelope = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method.into(),
    });
    if !params.is_null() {
        envelope["params"] = params.clone();
    }
    envelope
}

/// 客户端通知信封（无 id；`params` 为 Null 时不携带 params 字段）。
pub fn client_notification(method: impl Into<String>, params: &Value) -> Value {
    let mut envelope = json!({
        "jsonrpc": "2.0",
        "method": method.into(),
    });
    if !params.is_null() {
        envelope["params"] = params.clone();
    }
    envelope
}

/// 解析服务端响应信封：`error` 对象 → [`RpcError`]，成功 → `result` 载荷
/// （缺省 Null）。jsonrpc 版本字段按宽容客户端语义不强校验，只认
/// error/result 二选一。
pub fn parse_response(envelope: &Value) -> Result<Value, RpcError> {
    if let Some(error) = envelope.get("error") {
        return Err(RpcError::new(
            error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(INTERNAL_ERROR),
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error"),
        ));
    }
    Ok(envelope.get("result").cloned().unwrap_or(Value::Null))
}

impl From<RpcError> for anyhow::Error {
    fn from(err: RpcError) -> Self {
        anyhow::anyhow!("json-rpc error {}: {}", err.code, err.message)
    }
}

// ---------- 通用服务端 ----------

/// 方法处理器：入参为请求 `params`（缺省 Null）；Ok 为 result 载荷，
/// Err 为协议层错误（序列化为 error 对象，id 原样回带）。
pub type RpcMethodHandler = Arc<
    dyn Fn(Value) -> Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>> + Send + Sync,
>;

/// 同步函数便捷构造 [`RpcMethodHandler`]：闭包返回值包进即时完成的 future。
pub fn rpc_handler_sync<F>(f: F) -> RpcMethodHandler
where
    F: Fn(Value) -> Result<Value, RpcError> + Send + Sync + 'static,
{
    Arc::new(move |params| Box::pin(std::future::ready(f(params))))
}

/// JSON-RPC 2.0 over HTTP 通用服务端：注册方法处理器，经
/// [`JsonRpcServer::handle_request`] 挂入 potato 管线（如
/// `ctx.use_jsonrpc(path, server)`，`path` 覆盖构造时的默认挂载路径）。
///
/// 请求路径不等于挂载路径时返回 None，回落普通路由；匹配则完整处理并
/// 返回 Some(response)。会话、SSE 流等增强语义不在此层（参考 mcp/a2a
/// 各自的传输扩展）。
pub struct JsonRpcServer {
    /// 挂载路径（RwLock 内部可变：挂载处 `use_jsonrpc(path, ..)` 可覆盖
    /// 构造默认值）
    mount_path: RwLock<String>,
    methods: RwLock<FxHashMap<String, RpcMethodHandler>>,
}

impl JsonRpcServer {
    /// 创建挂载在 `mount_path`（如 "/rpc"）的服务端。
    pub fn new(mount_path: impl Into<String>) -> Self {
        Self {
            mount_path: RwLock::new(normalize_mount(&mount_path.into())),
            methods: RwLock::new(Default::default()),
        }
    }

    /// 覆盖挂载路径（挂载处 `ctx.use_jsonrpc(path, server)` 注册时调用，
    /// 后写覆盖先写）。路径自动归一化（补前导 '/'、去多余尾随 '/'）。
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

    /// 注册方法（name 重复时后者覆盖前者）。
    pub fn method(&mut self, name: impl Into<String>, handler: RpcMethodHandler) -> &mut Self {
        self.methods
            .write()
            .expect("jsonrpc method table poisoned")
            .insert(name.into(), handler);
        self
    }

    /// 已注册方法数。
    pub fn method_count(&self) -> usize {
        self.methods.read().expect("jsonrpc method table poisoned").len()
    }

    /// 管线入口：路径不匹配挂载路径返回 None（回落普通路由），匹配则
    /// 完整处理并返回 Some(response)。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.url_path != self.mount() {
            return None;
        }
        if req.method != HttpMethod::POST {
            return Some(HttpResponse::text("method not allowed").with_status(405));
        }
        Some(self.handle_post(req).await)
    }

    async fn handle_post(&self, req: &HttpRequest) -> HttpResponse {
        // 1) 信封解析：非法 UTF-8/JSON → -32700，batch/形态不符 → -32600
        let rpc = match parse_body(&req.body) {
            Ok(rpc) => rpc,
            Err(err) => return json_response(&error_response(None, &err)),
        };
        // 2) 通知（无 id）→ 202 Accepted 空 body
        if rpc.id.is_none() {
            return HttpResponse::empty().with_status(202);
        }
        // 3) 方法分发；未注册 → -32601
        let handler = self
            .methods
            .read()
            .expect("jsonrpc method table poisoned")
            .get(&rpc.method)
            .cloned();
        let result = match handler {
            Some(handler) => handler(rpc.params).await,
            None => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("Method not found: {}", rpc.method),
            )),
        };
        match result {
            Ok(value) => json_response(&success_response(rpc.id.as_ref(), value)),
            Err(err) => json_response(&error_response(rpc.id.as_ref(), &err)),
        }
    }
}

/// JSON 响应快捷封装。
fn json_response(body: &Value) -> HttpResponse {
    HttpResponse::json(body.to_string())
}
