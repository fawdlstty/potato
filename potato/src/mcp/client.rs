//! MCP 客户端（Streamable HTTP 传输的消费面）。
//!
//! 与 [`McpServer`](crate::mcp::McpServer) 对等：initialize 版本协商与
//! `Mcp-Session-Id` 会话维持、tools/resources/prompts 方法族封装、通用
//! JSON-RPC 调用与通知。响应形态双兼容——application/json 与单帧 SSE
//! （Accept 只含 text/event-stream 时）都能解析；[`McpClient::open_event_stream`]
//! 打开 GET 推送/保活 SSE 长连（帧解析复用 client::sse 的事件流）。
//!
//! 错误约定：HTTP 失败（非 2xx）与 JSON-RPC `error` 对象一律以
//! `anyhow::Error` 上抛（文本含状态码/错误码）；`tools/call` 业务失败属
//! 协议内成功响应（result.isError=true），由调用方按值判断。

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use crate::client::sse::SseStream;
use crate::jsonrpc::{client_notification, client_request, parse_response};
use crate::{Headers, HttpResponse, HttpResponseBody};

/// initialize 默认请求的协议版本（与服务端最新支持版本一致）。
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// MCP Streamable HTTP 客户端：一个实例对应一个服务端会话（initialize
/// 取得的 Mcp-Session-Id 在实例内自动维持）。
pub struct McpClient {
    endpoint: String,
    session: crate::client::Session,
    /// initialize 响应回带的 Mcp-Session-Id（后续请求透传）。
    session_id: Option<String>,
    /// 服务端协商确认的协议版本。
    protocol_version: Option<String>,
    next_request_id: AtomicU64,
    /// 请求 Accept 只含 text/event-stream：响应按单帧 SSE 解析。
    sse_responses: bool,
}

impl McpClient {
    /// 创建指向 MCP 端点（如 `http://host:port/mcp`）的客户端；调用
    /// [`McpClient::initialize`] 完成握手前不可发起其他请求（服务端要求
    /// initialize 是唯一免会话入口）。
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            session: crate::client::Session::new(),
            session_id: None,
            protocol_version: None,
            next_request_id: AtomicU64::new(1),
            sse_responses: false,
        }
    }

    /// 响应形态偏好 SSE：请求 Accept 只含 text/event-stream，服务端把
    /// JSON-RPC 响应作为单 message 帧经 SSE 发出（Streamable HTTP 可选形态）。
    pub fn with_sse_responses(mut self) -> Self {
        self.sse_responses = true;
        self
    }

    /// 当前会话 id（initialize 成功后存在，close 后清空）。
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// 服务端协商确认的协议版本（initialize 成功后存在）。
    pub fn protocol_version(&self) -> Option<&str> {
        self.protocol_version.as_deref()
    }

    /// initialize 握手：发送版本协商请求并保存回带的会话 id，随后发送
    /// notifications/initialized 通知；返回 initialize result 载荷
    /// （protocolVersion/capabilities/serverInfo 等）。重复调用开启新会话。
    pub async fn initialize(
        &mut self,
        protocol_version: &str,
        client_name: &str,
        client_version: &str,
    ) -> anyhow::Result<Value> {
        self.session_id = None;
        let envelope = client_request(
            self.next_request_id(),
            "initialize",
            &json!({
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": client_name, "version": client_version},
            }),
        );
        let res = self.post_raw(envelope).await?;
        if let Some(sid) = res.get_header("Mcp-Session-Id") {
            self.session_id = Some(sid.to_owned());
        }
        let result = parse_response(&envelope_of(res).await?)?;
        self.protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.notify("notifications/initialized", Value::Null).await?;
        Ok(result)
    }

    /// ping 心跳。
    pub async fn ping(&mut self) -> anyhow::Result<()> {
        self.request("ping", json!({})).await.map(|_| ())
    }

    /// 通用 JSON-RPC 请求：返回 result 载荷；`error` 对象 → Err。
    pub async fn request(
        &mut self,
        method: impl Into<String>,
        params: Value,
    ) -> anyhow::Result<Value> {
        let envelope = client_request(self.next_request_id(), method, &params);
        let res = self.post_raw(envelope).await?;
        Ok(parse_response(&envelope_of(res).await?)?)
    }

    /// 通用 JSON-RPC 通知（无 id）：服务端 2xx 即成功。
    pub async fn notify(&mut self, method: impl Into<String>, params: Value) -> anyhow::Result<()> {
        let method = method.into();
        let res = self.post_raw(client_notification(&method, &params)).await?;
        anyhow::ensure!(
            (200..300).contains(&res.http_code),
            "notification {method} rejected with status {}",
            res.http_code
        );
        Ok(())
    }

    /// tools/list：返回 result 载荷（tools 数组）。
    pub async fn list_tools(&mut self) -> anyhow::Result<Value> {
        self.request("tools/list", json!({})).await
    }

    /// tools/call：返回完整 result 载荷（content 数组 + isError）；业务
    /// 失败（isError=true）不是 Err，由调用方按值判断。
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    /// tools/call 便捷形态：拼接 result.content 全部 text 帧文本。
    pub async fn call_tool_text(&mut self, name: &str, arguments: Value) -> anyhow::Result<String> {
        let result = self.call_tool(name, arguments).await?;
        Ok(result_text(&result))
    }

    /// resources/list。
    pub async fn list_resources(&mut self) -> anyhow::Result<Value> {
        self.request("resources/list", json!({})).await
    }

    /// resources/read：按 uri 读取，返回 contents 载荷。
    pub async fn read_resource(&mut self, uri: &str) -> anyhow::Result<Value> {
        self.request("resources/read", json!({"uri": uri})).await
    }

    /// prompts/list。
    pub async fn list_prompts(&mut self) -> anyhow::Result<Value> {
        self.request("prompts/list", json!({})).await
    }

    /// prompts/get：按 name 取模板，返回 messages 载荷。
    pub async fn get_prompt(&mut self, name: &str) -> anyhow::Result<Value> {
        self.request("prompts/get", json!({"name": name})).await
    }

    /// 打开 GET 推送/保活 SSE 长连（需已 initialize）：返回 SSE 事件流，
    /// `: keepalive` 注释帧不产生事件。流打开期间服务端连接被流接管，
    /// 客户端后续请求自动重建连接，会话不受影响。
    pub async fn open_event_stream(&mut self) -> anyhow::Result<SseStream> {
        let sid = self
            .session_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("open_event_stream requires initialize first"))?;
        let headers = vec![
            Headers::Accept("text/event-stream".to_string()),
            Headers::Custom(("Mcp-Session-Id".to_string(), sid)),
        ];
        let mut res = self.session.get(&self.endpoint, headers).await?;
        anyhow::ensure!(
            (200..300).contains(&res.http_code),
            "event stream request failed with status {}",
            res.http_code
        );
        SseStream::from_response(&mut res)
    }

    /// 终止会话（DELETE + Mcp-Session-Id）并清空本地会话状态；未
    /// initialize 时为空操作。
    pub async fn close(&mut self) -> anyhow::Result<()> {
        let Some(sid) = self.session_id.clone() else {
            return Ok(());
        };
        let headers = vec![Headers::Custom(("Mcp-Session-Id".to_string(), sid))];
        let res = self.session.delete(&self.endpoint, headers).await?;
        self.session_id = None;
        self.protocol_version = None;
        anyhow::ensure!(
            (200..300).contains(&res.http_code),
            "session termination failed with status {}",
            res.http_code
        );
        Ok(())
    }

    /// POST 单个信封：附加 Accept 与会话头。
    async fn post_raw(&mut self, envelope: Value) -> anyhow::Result<HttpResponse> {
        let accept = if self.sse_responses {
            "text/event-stream"
        } else {
            "application/json, text/event-stream"
        };
        let mut headers = vec![Headers::Accept(accept.to_string())];
        if let Some(sid) = self.session_id.clone() {
            headers.push(Headers::Custom(("Mcp-Session-Id".to_string(), sid)));
        }
        self.session.post_json(&self.endpoint, envelope, headers).await
    }

    fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }
}

/// 拼接 result.content 全部 text 帧文本（无 content 时为空串）。
pub fn result_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|frames| {
            frames
                .iter()
                .filter_map(|frame| frame.get("text"))
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// 响应 → JSON-RPC 信封：SSE 形态取首个 message 帧的 data，JSON 形态按
/// body 解析；非 2xx 带正文报错。
async fn envelope_of(mut res: HttpResponse) -> anyhow::Result<Value> {
    let content_type = res.get_header("Content-Type").unwrap_or_default();
    let is_sse = content_type
        .split(';')
        .next()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
    if is_sse {
        let mut stream = SseStream::from_response(&mut res)?;
        let event = stream
            .next_event()
            .await?
            .ok_or_else(|| anyhow::anyhow!("mcp sse response ended before message frame"))?;
        return serde_json::from_str(&event.data)
            .map_err(|e| anyhow::anyhow!("invalid mcp sse frame json: {e}"));
    }
    let body = match res.body {
        HttpResponseBody::Data(bytes) => bytes,
        HttpResponseBody::Static { data, .. } => data.to_vec(),
        HttpResponseBody::Stream(mut rx) => {
            let mut buf = Vec::new();
            while let Some(chunk) = rx.recv().await {
                buf.extend_from_slice(&chunk);
            }
            buf
        }
    };
    if !(200..300).contains(&res.http_code) {
        anyhow::bail!(
            "mcp request failed with status {}: {}",
            res.http_code,
            String::from_utf8_lossy(&body)
        );
    }
    serde_json::from_slice(&body).map_err(|e| anyhow::anyhow!("invalid mcp response json: {e}"))
}
