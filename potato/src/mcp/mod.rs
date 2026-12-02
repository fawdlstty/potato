//! MCP（Model Context Protocol）Streamable HTTP 传输模块（feature = "mcp"）。
//!
//! 实现 2025-06-18 规范的 Streamable HTTP 服务端传输：单端点 POST（JSON 响应
//! 或 SSE 流）、GET SSE 服务端推送流、DELETE 会话终止、`Mcp-Session-Id`
//! 会话管理；工具/资源/提示词注册与 JSON-RPC 2.0 封装。

mod jsonrpc;
mod types;

pub use types::{tool_handler_sync, ToolHandler};

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use dashmap::DashMap;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::{HttpMethod, HttpRequest, HttpResponse};

use jsonrpc::{error_response, parse_request, success_response, RpcRequest};
use types::{McpSession, PromptDef, ResourceDef, ToolDef};

/// 服务端支持的协议版本；initialize 响应 echo 客户端请求版本（在集合内），
/// 否则回落最新版本。
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 2] = ["2025-06-18", "2025-03-26"];
const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// GET SSE 推送流的保活注释帧周期。
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// MCP Streamable HTTP 服务端：注册工具/资源/提示词，经
/// [`McpServer::handle_request`] 挂入 potato 管线（如 `ctx.use_mcp(path, server)`）。
///
/// 请求路径不等于挂载路径时返回 None，回落普通路由；匹配则完整处理并
/// 返回 Some(response)。
pub struct McpServer {
    mount_path: String,
    server_name: String,
    server_version: String,
    instructions: Option<String>,
    tools: Vec<ToolDef>,
    resources: Vec<ResourceDef>,
    prompts: Vec<PromptDef>,
    /// Mcp-Session-Id → 会话状态。
    sessions: DashMap<String, McpSession>,
    /// 会话 id 生成序号（配合时间戳与随机段保证唯一）。
    next_session_seq: AtomicU64,
}

impl McpServer {
    /// 创建挂载在 `mount_path`（如 "/mcp"）的服务端，serverInfo 使用
    /// `name`/`version`。
    pub fn new(mount_path: impl Into<String>, name: impl Into<String>, version: impl Into<String>) -> Self {
        let mut mount_path = mount_path.into();
        if !mount_path.starts_with('/') {
            mount_path.insert(0, '/');
        }
        while mount_path.len() > 1 && mount_path.ends_with('/') {
            mount_path.pop();
        }
        Self {
            mount_path,
            server_name: name.into(),
            server_version: version.into(),
            instructions: None,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            sessions: DashMap::new(),
            next_session_seq: AtomicU64::new(1),
        }
    }

    /// 设置 initialize 响应中可选的 instructions 字段。
    pub fn instructions(&mut self, text: impl Into<String>) -> &mut Self {
        self.instructions = Some(text.into());
        self
    }

    /// 注册工具（name 重复时后者覆盖前者，保持原位置）。
    pub fn tool(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: ToolHandler,
    ) -> &mut Self {
        let name = name.into();
        let def = ToolDef {
            description: description.into(),
            input_schema,
            handler,
            name,
        };
        match self.tools.iter().position(|t| t.name == def.name) {
            Some(pos) => self.tools[pos] = def,
            None => self.tools.push(def),
        }
        self
    }

    /// 注册静态文本资源（uri 重复时后者覆盖前者，保持原位置）。
    pub fn resource(
        &mut self,
        uri: impl Into<String>,
        name: impl Into<String>,
        mime_type: impl Into<String>,
        text: impl Into<String>,
    ) -> &mut Self {
        let uri = uri.into();
        let def = ResourceDef {
            mime_type: mime_type.into(),
            name: name.into(),
            text: text.into(),
            uri,
        };
        match self.resources.iter().position(|r| r.uri == def.uri) {
            Some(pos) => self.resources[pos] = def,
            None => self.resources.push(def),
        }
        self
    }

    /// 注册静态提示词模板（name 重复时后者覆盖前者，保持原位置）。
    pub fn prompt(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        messages: Vec<Value>,
    ) -> &mut Self {
        let name = name.into();
        let def = PromptDef {
            description: description.into(),
            messages,
            name,
        };
        match self.prompts.iter().position(|p| p.name == def.name) {
            Some(pos) => self.prompts[pos] = def,
            None => self.prompts.push(def),
        }
        self
    }

    /// 当前存活会话数。
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 管线入口：路径不匹配挂载路径返回 None（回落普通路由），匹配则
    /// 完整处理并返回 Some(response)。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.url_path.as_str() != self.mount_path {
            return None;
        }
        match req.method {
            HttpMethod::POST => Some(self.handle_post(req).await),
            HttpMethod::GET => Some(self.handle_get(req)),
            HttpMethod::DELETE => Some(self.handle_delete(req)),
            _ => Some(HttpResponse::text("method not allowed").with_status(405)),
        }
    }

    // ---------- HTTP 方法处理 ----------

    async fn handle_post(&self, req: &HttpRequest) -> HttpResponse {
        // 1) 载荷解析：非法 UTF-8 或非法 JSON → -32700
        let payload = std::str::from_utf8(&req.body)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        let Some(payload) = payload else {
            return self.respond(req, &error_response(None, jsonrpc::PARSE_ERROR, "Parse error"), None).await;
        };
        // 2) batch 数组不支持 → -32600
        if payload.is_array() {
            return self.respond(
                req,
                &error_response(None, jsonrpc::INVALID_REQUEST, "batch requests are not supported"),
                None,
            )
            .await;
        }
        // 3) 请求对象形态校验 → -32600
        let Some(rpc) = parse_request(&payload) else {
            return self.respond(
                req,
                &error_response(None, jsonrpc::INVALID_REQUEST, "Invalid Request"),
                None,
            )
            .await;
        };
        // 4) 会话校验：initialize 且无 Mcp-Session-Id 头是唯一免会话入口，
        //    其余情况缺失或未知会话一律 404
        let header_sid = req.get_header("Mcp-Session-Id").map(str::to_owned);
        let new_session = header_sid.is_none() && rpc.method == "initialize";
        let session_version = match &header_sid {
            Some(sid) => match self.sessions.get(sid) {
                Some(entry) => Some(entry.protocol_version.clone()),
                None => return session_not_found(),
            },
            None if new_session => None,
            None => return session_not_found(),
        };
        // 5) 通知（无 id）→ 202 Accepted 空 body
        if rpc.id.is_none() {
            return HttpResponse::empty().with_status(202);
        }
        // 6) 方法分发；initialize 成功时落库会话并在响应头携带 id
        match self.dispatch(&rpc, session_version.as_deref()).await {
            Ok(result) => {
                let sid = if new_session {
                    Some(self.create_session(self.negotiate_version(
                        &rpc.params,
                        session_version.as_deref(),
                    )))
                } else {
                    header_sid
                };
                self.respond(req, &success_response(rpc.id.as_ref(), result), sid.as_deref()).await
            }
            Err((code, message)) => {
                self.respond(req, &error_response(rpc.id.as_ref(), code, &message), header_sid.as_deref()).await
            }
        }
    }

    /// GET：带有效会话 → 保活 SSE 长连（周期 `: keepalive` 注释帧）；
    /// 否则 404。
    fn handle_get(&self, req: &HttpRequest) -> HttpResponse {
        match req.get_header("Mcp-Session-Id") {
            Some(sid) if self.sessions.contains_key(sid) => Self::keepalive_sse(),
            _ => session_not_found(),
        }
    }

    /// DELETE：有效会话 → 终止并回 200；否则 404。
    fn handle_delete(&self, req: &HttpRequest) -> HttpResponse {
        let removed = req
            .get_header("Mcp-Session-Id")
            .and_then(|sid| self.sessions.remove(sid));
        match removed {
            Some(_) => HttpResponse::empty(),
            None => session_not_found(),
        }
    }

    // ---------- 方法分发 ----------

    async fn dispatch(&self, rpc: &RpcRequest, session_version: Option<&str>) -> Result<Value, (i64, String)> {
        match rpc.method.as_str() {
            "initialize" => Ok(self.handle_initialize(rpc, session_version)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(self.handle_tools_list()),
            "tools/call" => self.handle_tools_call(&rpc.params).await,
            "resources/list" => Ok(self.handle_resources_list()),
            "resources/read" => self.handle_resources_read(&rpc.params),
            "prompts/list" => Ok(self.handle_prompts_list()),
            "prompts/get" => self.handle_prompts_get(&rpc.params),
            _ => Err((jsonrpc::METHOD_NOT_FOUND, format!("Method not found: {}", rpc.method))),
        }
    }

    fn handle_initialize(&self, rpc: &RpcRequest, session_version: Option<&str>) -> Value {
        let mut result = json!({
            "protocolVersion": self.negotiate_version(&rpc.params, session_version),
            "capabilities": {
                "tools": {"listChanged": false},
                "resources": {},
                "prompts": {},
            },
            "serverInfo": {
                "name": self.server_name,
                "version": self.server_version,
            },
        });
        if let Some(text) = &self.instructions {
            result["instructions"] = json!(text);
        }
        result
    }

    /// 协议版本协商：客户端请求版本在支持集合内则 echo，否则回落——
    /// 已有会话时回落会话协商版本，无会话（initialize 握手）回落最新版本。
    fn negotiate_version(&self, params: &Value, session_version: Option<&str>) -> String {
        match params.get("protocolVersion").and_then(Value::as_str) {
            Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v.to_owned(),
            _ => session_version
                .map(str::to_owned)
                .unwrap_or_else(|| LATEST_PROTOCOL_VERSION.to_owned()),
        }
    }

    fn handle_tools_list(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                })
            })
            .collect();
        json!({"tools": tools})
    }

    async fn handle_tools_call(&self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err((jsonrpc::INVALID_PARAMS, "tools/call requires params.name".to_owned()));
        };
        let Some(handler) = self
            .tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.handler.clone())
        else {
            return Err((jsonrpc::INVALID_PARAMS, format!("tool not found: {name}")));
        };
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        // 业务错误走 result.isError，协议错误走 JSON-RPC error
        match handler(arguments).await {
            Ok(value) => {
                let text = match &value {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
            }
            Err(message) => Ok(json!({"content": [{"type": "text", "text": message}], "isError": true})),
        }
    }

    fn handle_resources_list(&self) -> Value {
        let resources: Vec<Value> = self
            .resources
            .iter()
            .map(|r| {
                json!({
                    "uri": r.uri,
                    "name": r.name,
                    "mimeType": r.mime_type,
                    "text": r.text,
                })
            })
            .collect();
        json!({"resources": resources})
    }

    fn handle_resources_read(&self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return Err((jsonrpc::INVALID_PARAMS, "resources/read requires params.uri".to_owned()));
        };
        match self.resources.iter().find(|r| r.uri == uri) {
            Some(r) => Ok(json!({
                "contents": [{
                    "uri": r.uri,
                    "mimeType": r.mime_type,
                    "text": r.text,
                }],
            })),
            None => Err((jsonrpc::INVALID_PARAMS, format!("resource not found: {uri}"))),
        }
    }

    fn handle_prompts_list(&self) -> Value {
        let prompts: Vec<Value> = self
            .prompts
            .iter()
            .map(|p| json!({"name": p.name, "description": p.description}))
            .collect();
        json!({"prompts": prompts})
    }

    fn handle_prompts_get(&self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err((jsonrpc::INVALID_PARAMS, "prompts/get requires params.name".to_owned()));
        };
        match self.prompts.iter().find(|p| p.name == name) {
            Some(p) => Ok(json!({"description": p.description, "messages": p.messages})),
            None => Err((jsonrpc::INVALID_PARAMS, format!("prompt not found: {name}"))),
        }
    }

    // ---------- 会话 ----------

    fn create_session(&self, protocol_version: String) -> String {
        let seq = self.next_session_seq.fetch_add(1, Ordering::Relaxed);
        let random: [u8; 12] = rand::random();
        let id = format!(
            "mcp-{seq:016x}-{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random)
        );
        self.sessions.insert(id.clone(), McpSession { protocol_version });
        id
    }

    // ---------- 响应封装 ----------

    /// 按请求 Accept 决定 JSON / SSE 形态：Accept 只含 text/event-stream
    /// （无 application/json）时把 JSON-RPC 响应作为单个 message 帧经 SSE
    /// 发出后正常结束，否则回 application/json。
    async fn respond(&self, req: &HttpRequest, body: &Value, session_id: Option<&str>) -> HttpResponse {
        if accept_only_sse(req) {
            single_frame_sse(body, session_id).await
        } else {
            let mut res = HttpResponse::json(body.to_string());
            if let Some(sid) = session_id {
                res.add_header("Mcp-Session-Id".into(), sid.to_owned().into());
            }
            res
        }
    }

    /// GET SSE 推送流：独立 channel + 定时任务周期发 `: keepalive` 注释帧，
    /// 响应侧关闭（客户端断开）后 send 失败、任务自然退出。
    fn keepalive_sse() -> HttpResponse {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(4);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(KEEPALIVE_INTERVAL);
            loop {
                ticker.tick().await;
                if tx.send(b": keepalive\n\n".to_vec()).await.is_err() {
                    break;
                }
            }
        });
        HttpResponse::sse(rx)
    }
}

/// 会话缺失/未知 → 404。
fn session_not_found() -> HttpResponse {
    HttpResponse::text("session not found").with_status(404)
}

/// POST 单帧 SSE 响应：发完一个 message 帧即关闭写端，响应正常结束。
async fn single_frame_sse(body: &Value, session_id: Option<&str>) -> HttpResponse {
    let (tx, rx) = mpsc::channel(1);
    let frame = format!("event: message\ndata: {body}\n\n");
    // 容量 1 且缓冲为空，首个 send 必然立即完成
    let _ = tx.send(frame.into_bytes()).await;
    drop(tx);
    let mut res = HttpResponse::sse(rx);
    if let Some(sid) = session_id {
        res.add_header("Mcp-Session-Id".into(), sid.to_owned().into());
    }
    res
}

/// Accept 头是否列出某 MIME 类型（忽略参数与大小写，如 `;q=0.9`）。
fn accept_contains(req: &HttpRequest, mime: &str) -> bool {
    req.get_header("Accept").is_some_and(|value| {
        value.split(',').any(|part| {
            part.split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case(mime))
        })
    })
}

/// Accept 只含 text/event-stream（无 application/json）→ SSE 形态。
fn accept_only_sse(req: &HttpRequest) -> bool {
    accept_contains(req, "text/event-stream") && !accept_contains(req, "application/json")
}
