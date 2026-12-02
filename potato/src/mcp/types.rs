//! MCP 注册表条目、工具处理器类型与会话状态。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

/// 工具处理器：入参为 `tools/call` 的 `params.arguments`；出参 Ok 为结果
/// 内容（序列化为 result.content 文本帧），Err 为业务错误描述（走
/// `result.isError: true`，区别于 JSON-RPC 协议层 error）。
pub type ToolHandler = Arc<
    dyn Fn(Value) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> + Send + Sync,
>;

/// 同步函数便捷构造 [`ToolHandler`]：闭包返回值包进即时完成的 future。
pub fn tool_handler_sync<F>(f: F) -> ToolHandler
where
    F: Fn(Value) -> Result<Value, String> + Send + Sync + 'static,
{
    Arc::new(move |args| Box::pin(std::future::ready(f(args))))
}

/// 注册表条目：工具（name 唯一，注册序即 tools/list 输出序）。
pub(crate) struct ToolDef {
    pub(crate) name: String,
    pub(crate) description: String,
    /// JSON Schema 对象，tools/list 原样回放为 inputSchema。
    pub(crate) input_schema: Value,
    pub(crate) handler: ToolHandler,
}

/// 注册表条目：静态文本资源（uri 唯一）。
pub(crate) struct ResourceDef {
    pub(crate) uri: String,
    pub(crate) name: String,
    pub(crate) mime_type: String,
    pub(crate) text: String,
}

/// 注册表条目：静态提示词模板（name 唯一，messages 原样回放）。
pub(crate) struct PromptDef {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) messages: Vec<Value>,
}

/// 会话状态：目前仅记录协商后的协议版本（Streamable HTTP 会话在服务端
/// 侧除 Mcp-Session-Id 归属外无更多必须持久的状态）。
pub(crate) struct McpSession {
    pub(crate) protocol_version: String,
}
