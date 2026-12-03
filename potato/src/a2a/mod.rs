//! A2A（Agent-to-Agent）协议模块（feature = "a2a"）。
//!
//! A2A 是智能体间发现与协作的开放协议：客户端经 Agent Card 发现对方能力，
//! 以 JSON-RPC 2.0 over HTTP 提交消息任务并跟踪任务状态。本模块实现服务端
//! 传输的同步最小集：`{mount}/.well-known/agent-card.json`（含旧路径
//! `agent.json`）能力发现、`message/send`（即时终态 Task）、`message/stream`
//! （SSE 两帧：submitted → 终态）、`tasks/get`（内存任务表回放）、
//! `tasks/cancel`（终态不可取消）；业务消息经 [`A2aServer::on_message`]
//! 注册的异步 handler 处理。push notification、鉴权、extended card、
//! 多轮流式产出等子特性未实现。
//!
//! 挂载范式与 mcp 模块同款：[`A2aServer::handle_request`] 路径不匹配返回
//! None 回落普通管线，经 `ctx.use_a2a(path, server)` 挂入（`path` 覆盖
//! 构造时的默认挂载路径）。
//!
//! 客户端侧由 [`A2aClient`] 提供对等消费面：Agent Card 发现、message/send、
//! message/stream SSE 两帧消费、tasks/get 与 tasks/cancel。

mod client;

pub use client::A2aClient;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::jsonrpc::{
    error_response, parse_body, success_response, INVALID_PARAMS, METHOD_NOT_FOUND, RpcError,
    RpcRequest,
};
use crate::utils::path::normalize_mount;
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// A2A 扩展错误码：任务处于终态不可取消。
pub const TASK_NOT_CANCELABLE: i64 = -32000;
/// A2A 扩展错误码：任务不存在。
pub const TASK_NOT_FOUND: i64 = -32001;

/// 任务终态集合（终态任务不可取消）。
const TERMINAL_STATES: [&str; 3] = ["completed", "failed", "canceled"];

/// 消息处理器：入参为用户消息全部 text part 的拼接文本；出参 Ok 为回复
/// 文本（组装成 agent 消息进 history），Err 为业务失败描述（Task
/// status.state="failed"，区别于 JSON-RPC 协议层 error）。
pub type MessageHandler = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>> + Send + Sync,
>;

/// 同步函数便捷构造 [`MessageHandler`]：闭包返回值包进即时完成的 future。
pub fn message_handler_sync<F>(f: F) -> MessageHandler
where
    F: Fn(String) -> anyhow::Result<String> + Send + Sync + 'static,
{
    Arc::new(move |text| Box::pin(std::future::ready(f(text))))
}

/// 注册表条目：Agent Card 技能（id 唯一，注册序即卡片输出序）。
#[derive(Clone)]
struct SkillDef {
    id: String,
    name: String,
    description: String,
    tags: Vec<String>,
    examples: Vec<String>,
}

/// A2A 服务端：注册技能与消息 handler，经 [`A2aServer::handle_request`]
/// 挂入 potato 管线（如 `ctx.use_a2a(path, server)`，`path` 覆盖构造时的
/// 默认挂载路径）。
///
/// 请求路径不等于挂载路径（含 `.well-known` 发现子路径不匹配）时返回 None
/// 回落普通路由；匹配则完整处理并返回 Some(response)。
pub struct A2aServer {
    /// 挂载路径（RwLock 内部可变：挂载处 `use_a2a(path, ..)` 可覆盖构造
    /// 默认值，`.well-known` 发现路径前缀同源）
    mount_path: RwLock<String>,
    name: String,
    description: String,
    version: String,
    skills: Vec<SkillDef>,
    /// 业务消息处理器；未注册时 message/send 回 failed Task。
    handler: Option<MessageHandler>,
    /// taskId → 序列化 Task JSON（终态快照，tasks/get 回放）。
    tasks: Mutex<HashMap<String, Value>>,
    /// taskId / contextId / messageId 共用生成序号。
    next_id_seq: AtomicU64,
}

impl A2aServer {
    /// 创建挂载在 `mount_path`（如 "/a2a"）的服务端，Agent Card 使用
    /// `name`/`description`/`version`。
    pub fn new(
        mount_path: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            mount_path: RwLock::new(normalize_mount(&mount_path.into())),
            name: name.into(),
            description: description.into(),
            version: version.into(),
            skills: Vec::new(),
            handler: None,
            tasks: Mutex::new(HashMap::new()),
            next_id_seq: AtomicU64::new(1),
        }
    }

    /// 覆盖挂载路径（挂载处 `ctx.use_a2a(path, server)` 注册时调用，后写
    /// 覆盖先写）：路径匹配与 `{mount}/.well-known/agent-card.json` 发现
    /// 路径一并生效。路径自动归一化（补前导 '/'、去多余尾随 '/'）。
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

    /// 注册技能（id 重复时后者覆盖前者，保持原位置）。
    pub fn skill(
        &mut self,
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
        tags: &[&str],
    ) -> &mut Self {
        let id = id.into();
        let def = SkillDef {
            description: description.into(),
            examples: Vec::new(),
            name: name.into(),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            id,
        };
        match self.skills.iter().position(|s| s.id == def.id) {
            Some(pos) => self.skills[pos] = def,
            None => self.skills.push(def),
        }
        self
    }

    /// 为已注册技能补充示例（id 未命中时忽略）。
    pub fn skill_examples(&mut self, id: &str, examples: &[&str]) -> &mut Self {
        if let Some(skill) = self.skills.iter_mut().find(|s| s.id == id) {
            skill.examples = examples.iter().map(|example| (*example).to_owned()).collect();
        }
        self
    }

    /// 注册业务消息处理器（后注册覆盖先注册）。
    pub fn on_message(&mut self, handler: MessageHandler) -> &mut Self {
        self.handler = Some(handler);
        self
    }

    /// 当前任务表条目数。
    pub fn task_count(&self) -> usize {
        self.tasks.lock().unwrap().len()
    }

    /// 管线入口：路径不匹配挂载路径与其 `.well-known` 发现路径返回 None
    /// （回落普通路由），匹配则完整处理并返回 Some(response)。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        let mount = self.mount();
        let well_known_prefix = format!("{mount}/.well-known/");
        if let Some(tail) = req.url_path.as_str().strip_prefix(&well_known_prefix) {
            // 发现路径：仅 agent-card.json（新）与 agent.json（旧）命中，
            // 其余 well-known 子路径回落普通管线
            return match (req.method, tail) {
                (HttpMethod::GET, "agent-card.json" | "agent.json") => {
                    Some(self.agent_card_response())
                }
                _ => None,
            };
        }
        if req.url_path != mount {
            return None;
        }
        match req.method {
            HttpMethod::POST => Some(self.handle_post(req).await),
            _ => Some(HttpResponse::text("method not allowed").with_status(405)),
        }
    }

    // ---------- HTTP 方法处理 ----------

    async fn handle_post(&self, req: &HttpRequest) -> HttpResponse {
        // 1) 信封解析：非法 UTF-8/JSON → -32700，batch/形态不符 → -32600
        //    （泛化信封 crate::jsonrpc::parse_body 统一处理）
        let rpc = match parse_body(&req.body) {
            Ok(rpc) => rpc,
            Err(err) => return json_response(&error_response(None, &err)),
        };
        // 2) 通知（无 id）→ 202 Accepted 空 body
        if rpc.id.is_none() {
            return HttpResponse::empty().with_status(202);
        }
        // 3) 方法分发；message/stream 固定 SSE 形态，其余回 JSON
        if rpc.method == "message/stream" {
            return self.handle_message_stream(&rpc).await;
        }
        match self.dispatch(&rpc).await {
            Ok(result) => json_response(&success_response(rpc.id.as_ref(), result)),
            Err(err) => json_response(&error_response(rpc.id.as_ref(), &err)),
        }
    }

    // ---------- 方法分发 ----------

    async fn dispatch(&self, rpc: &RpcRequest) -> Result<Value, RpcError> {
        match rpc.method.as_str() {
            "message/send" => self.handle_message_send(&rpc.params).await,
            "tasks/get" => self.handle_tasks_get(&rpc.params),
            "tasks/cancel" => self.handle_tasks_cancel(&rpc.params),
            _ => Err(RpcError::new(METHOD_NOT_FOUND, format!("Method not found: {}", rpc.method))),
        }
    }

    /// message/send：即刻调 handler 得到终态 Task（completed/failed）。
    async fn handle_message_send(&self, params: &Value) -> Result<Value, RpcError> {
        let Some((user_message, input)) = extract_message(params) else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "message/send requires params.message with parts",
            ));
        };
        let context_id = self.resolve_context_id(&user_message);
        let task_id = self.next_task_id();
        Ok(self.run_task(&task_id, &context_id, user_message, &input).await)
    }

    /// message/stream：同 message/send 语义，响应为 SSE 两帧——先
    /// submitted 快照（history 暂只有用户消息），后终态 Task，发完即收。
    async fn handle_message_stream(&self, rpc: &RpcRequest) -> HttpResponse {
        let Some((user_message, input)) = extract_message(&rpc.params) else {
            return json_response(&error_response(
                rpc.id.as_ref(),
                &RpcError::new(
                    INVALID_PARAMS,
                    "message/stream requires params.message with parts",
                ),
            ));
        };
        let context_id = self.resolve_context_id(&user_message);
        let task_id = self.next_task_id();
        let submitted = json!({
            "id": task_id,
            "contextId": context_id,
            "status": {"state": "submitted"},
            "history": [user_message.clone()],
        });
        let final_task = self.run_task(&task_id, &context_id, user_message, &input).await;
        // SSE 帧载荷为完整 JSON-RPC 响应（result = Task 快照）
        let submitted = success_response(rpc.id.as_ref(), submitted);
        let final_task = success_response(rpc.id.as_ref(), final_task);
        let (tx, rx) = mpsc::channel(2);
        // 容量 2 且缓冲为空，两次 send 必然立即完成
        let _ = tx.send(format!("data: {submitted}\n\n").into_bytes()).await;
        let _ = tx.send(format!("data: {final_task}\n\n").into_bytes()).await;
        drop(tx);
        HttpResponse::sse(rx)
    }

    /// 执行一次消息任务：调业务 handler，落库终态 Task 并返回。
    /// handler Err → status.state="failed"（业务失败不走 JSON-RPC error）。
    async fn run_task(&self, task_id: &str, context_id: &str, user_message: Value, input: &str) -> Value {
        let reply = match &self.handler {
            Some(handler) => handler(input.to_owned()).await,
            None => Err(anyhow::anyhow!("no message handler registered")),
        };
        let reply_text = match &reply {
            Ok(text) => text.clone(),
            Err(err) => err.to_string(),
        };
        let agent_message = json!({
            "role": "agent",
            "parts": [{"kind": "text", "text": reply_text}],
            "messageId": self.next_message_id(),
            "contextId": context_id,
        });
        let mut status = json!({"state": if reply.is_ok() { "completed" } else { "failed" }});
        if let Err(err) = &reply {
            status["message"] = json!({
                "role": "agent",
                "parts": [{"kind": "text", "text": err.to_string()}],
            });
        }
        let task = json!({
            "id": task_id,
            "contextId": context_id,
            "status": status,
            "history": [user_message, agent_message],
        });
        self.tasks.lock().unwrap().insert(task_id.to_owned(), task.clone());
        task
    }

    /// tasks/get：内存任务表回放；未命中 → -32001。
    fn handle_tasks_get(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
            return Err(RpcError::new(INVALID_PARAMS, "tasks/get requires params.taskId"));
        };
        match self.tasks.lock().unwrap().get(task_id) {
            Some(task) => Ok(task.clone()),
            None => Err(RpcError::new(TASK_NOT_FOUND, "Task not found")),
        }
    }

    /// tasks/cancel：终态任务 → -32000；未终态 → 置 canceled 返回
    /// （同步实现里任务即刻终态，此路径为语义正确的最小实现）。
    fn handle_tasks_cancel(&self, params: &Value) -> Result<Value, RpcError> {
        let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
            return Err(RpcError::new(INVALID_PARAMS, "tasks/cancel requires params.taskId"));
        };
        let mut tasks = self.tasks.lock().unwrap();
        let Some(task) = tasks.get_mut(task_id) else {
            return Err(RpcError::new(TASK_NOT_FOUND, "Task not found"));
        };
        let state = task["status"]["state"].as_str().unwrap_or_default();
        if TERMINAL_STATES.contains(&state) {
            return Err(RpcError::new(TASK_NOT_CANCELABLE, "Task not cancelable"));
        }
        task["status"]["state"] = json!("canceled");
        Ok(task.clone())
    }

    // ---------- Agent Card ----------

    /// Agent Card JSON：url 简化返回空串（协议地址应由部署方按外部可见
    /// 地址覆盖，此处交由反向代理/网关注入场景决定）。
    fn agent_card(&self) -> Value {
        let skills: Vec<Value> = self
            .skills
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "description": s.description,
                    "tags": s.tags,
                    "examples": s.examples,
                })
            })
            .collect();
        json!({
            "name": self.name,
            "description": self.description,
            "url": "",
            "version": self.version,
            "capabilities": {"streaming": true, "pushNotifications": false},
            "defaultInputModes": ["text"],
            "defaultOutputModes": ["text"],
            "skills": skills,
        })
    }

    fn agent_card_response(&self) -> HttpResponse {
        HttpResponse::json(self.agent_card().to_string())
    }

    // ---------- id 与上下文 ----------

    /// contextId：消息自带则沿用，缺省生成。
    fn resolve_context_id(&self, user_message: &Value) -> String {
        user_message
            .get("contextId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| self.next_context_id())
    }

    fn next_task_id(&self) -> String {
        format!("task-{:016x}", self.next_id_seq.fetch_add(1, Ordering::Relaxed))
    }

    fn next_context_id(&self) -> String {
        format!("ctx-{:016x}", self.next_id_seq.fetch_add(1, Ordering::Relaxed))
    }

    fn next_message_id(&self) -> String {
        format!("msg-{:016x}", self.next_id_seq.fetch_add(1, Ordering::Relaxed))
    }
}

/// 从 params 抽取用户消息与其输入文本：缺 message / parts（或 parts 非
/// 数组）→ None（调用方回 -32602）；输入文本为全部 kind="text" part 的
/// text 按行拼接。
fn extract_message(params: &Value) -> Option<(Value, String)> {
    let message = params.get("message")?;
    let parts = message.get("parts").and_then(Value::as_array)?;
    let input = parts
        .iter()
        .filter_map(|part| match part.get("kind").and_then(Value::as_str) {
            Some("text") => part.get("text").and_then(Value::as_str),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some((message.clone(), input))
}

/// JSON 响应快捷封装。
fn json_response(body: &Value) -> HttpResponse {
    HttpResponse::json(body.to_string())
}
