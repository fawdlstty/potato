//! JSON-RPC 2.0 消息封装（A2A 传输层内部使用）。
//!
//! 与 `mcp::jsonrpc` 同构：mcp 的实现是其模块私有项，a2a 无法复用，
//! 故在模块内自建等价小实现（不改 mcp 模块）。

use serde_json::{json, Value};

/// 标准 JSON-RPC 2.0 错误码。
pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;

/// 解析后的 JSON-RPC 2.0 请求（batch 数组由调用方先行拦截为 -32600）。
pub(crate) struct RpcRequest {
    pub(crate) method: String,
    /// 缺省时为 Null。
    pub(crate) params: Value,
    /// None = 通知（无 id 字段，不回响应）；Some(Null) = 显式 null id 的请求。
    pub(crate) id: Option<Value>,
}

/// 校验并抽取请求对象：`jsonrpc` 必须为 "2.0"、`method` 必须为字符串，
/// 否则返回 None（调用方回 -32600 Invalid Request）。
pub(crate) fn parse_request(payload: &Value) -> Option<RpcRequest> {
    let obj = payload.as_object()?;
    if obj.get("jsonrpc")?.as_str()? != "2.0" {
        return None;
    }
    let method = obj.get("method")?.as_str()?.to_owned();
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    let id = obj.get("id").cloned();
    Some(RpcRequest { method, params, id })
}

/// 成功响应。id 来自请求（通知在本模块上游已被 202 短路，不会到达这里）。
pub(crate) fn success_response(id: Option<&Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// 错误响应；id 未知（解析失败/非对象载荷）时传 None，序列化为 null。
pub(crate) fn error_response(id: Option<&Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}
