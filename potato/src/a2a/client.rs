//! A2A 客户端（服务端传输的消费面）。
//!
//! 与 [`A2aServer`](crate::a2a::A2aServer) 对等：Agent Card 发现
//! （`.well-known/agent-card.json`）、message/send 即时任务、message/stream
//! SSE 两帧流消费（帧解析复用 client::sse）、tasks/get 与 tasks/cancel、
//! 通用 JSON-RPC 调用。请求 id 与 messageId 在实例内自增管理。
//!
//! 错误约定：HTTP 失败（非 2xx）与 JSON-RPC `error` 对象（如 -32000 任务
//! 不可取消、-32001 任务不存在）一律以 `anyhow::Error` 上抛；handler 业务
//! 失败属协议内成功响应（Task status.state="failed"），由调用方按值判断。

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use crate::client::sse::SseStream;
use crate::jsonrpc::{client_request, parse_response};
use crate::{Headers, HttpResponse, HttpResponseBody};

/// A2A JSON-RPC 客户端：指向服务端挂载根（如 `http://host:port/a2a`），
/// 该根同时是 RPC 端点与 `.well-known` 发现路径的基准。
pub struct A2aClient {
    base_url: String,
    session: crate::client::Session,
    next_request_id: AtomicU64,
    next_message_seq: AtomicU64,
}

impl A2aClient {
    /// 创建指向服务端挂载根（如 `http://host:port/a2a`）的客户端。
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            session: crate::client::Session::new(),
            next_request_id: AtomicU64::new(1),
            next_message_seq: AtomicU64::new(1),
        }
    }

    /// Agent Card 能力发现：GET `{base}/.well-known/agent-card.json`。
    pub async fn fetch_agent_card(&mut self) -> anyhow::Result<Value> {
        let url = format!("{}/.well-known/agent-card.json", self.base_url);
        let res = self.session.get(&url, Vec::new()).await?;
        json_of(res).await
    }

    /// 通用 JSON-RPC 请求：返回 result 载荷；`error` 对象 → Err。
    pub async fn request(
        &mut self,
        method: impl Into<String>,
        params: Value,
    ) -> anyhow::Result<Value> {
        let envelope = client_request(self.next_request_id(), method, &params);
        let res = self.post_json(envelope).await?;
        Ok(parse_response(&json_of(res).await?)?)
    }

    /// message/send：提交用户消息文本，返回终态 Task（completed/failed；
    /// 失败属协议内成功响应，按 status.state 判断）。
    pub async fn message_send(
        &mut self,
        text: &str,
        context_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let message = self.user_message(text, context_id);
        self.request("message/send", json!({"message": message})).await
    }

    /// message/stream：提交用户消息文本并消费 SSE 帧——协议为 submitted
    /// 快照帧 + 终态 Task 帧（帧载荷为完整 JSON-RPC 响应信封）；返回
    /// （submitted, final_task），单帧形态 submitted 为 None。
    pub async fn message_stream(
        &mut self,
        text: &str,
        context_id: Option<&str>,
    ) -> anyhow::Result<(Option<Value>, Value)> {
        let message = self.user_message(text, context_id);
        let envelope = client_request(
            self.next_request_id(),
            "message/stream",
            &json!({"message": message}),
        );
        let headers = vec![Headers::Accept("text/event-stream".to_string())];
        let mut res = self.session.post_json(&self.base_url, envelope, headers).await?;
        let content_type = res.get_header("Content-Type").unwrap_or_default();
        let is_sse = content_type
            .split(';')
            .next()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
        if !is_sse {
            // 非流式形态（如协议层错误 JSON）：按单信封解析
            let result = parse_response(&json_of(res).await?)?;
            return Ok((None, result));
        }
        let mut stream = SseStream::from_response(&mut res)?;
        let mut frames: Vec<Value> = Vec::new();
        while let Some(event) = stream.next_event().await? {
            let frame: Value = serde_json::from_str(&event.data)
                .map_err(|e| anyhow::anyhow!("invalid a2a stream frame json: {e}"))?;
            let task = parse_response(&frame)?;
            frames.push(task);
        }
        let final_task = frames
            .pop()
            .ok_or_else(|| anyhow::anyhow!("a2a stream ended without task frames"))?;
        let submitted = frames.into_iter().next();
        Ok((submitted, final_task))
    }

    /// tasks/get：按 taskId 回放内存任务表快照。
    pub async fn tasks_get(&mut self, task_id: &str) -> anyhow::Result<Value> {
        self.request("tasks/get", json!({"taskId": task_id})).await
    }

    /// tasks/cancel：请求取消任务；终态任务回 -32000，未知任务回 -32001。
    pub async fn tasks_cancel(&mut self, task_id: &str) -> anyhow::Result<Value> {
        self.request("tasks/cancel", json!({"taskId": task_id})).await
    }

    /// 提取 Task 最终回复文本：history 中最后一条 agent 消息的全部 text
    /// part 拼接（无 agent 消息时为空串）。
    pub fn reply_text(task: &Value) -> String {
        task.get("history")
            .and_then(Value::as_array)
            .and_then(|history| {
                history
                    .iter()
                    .rev()
                    .find(|message| message.get("role").and_then(Value::as_str) == Some("agent"))
            })
            .and_then(|message| message.get("parts"))
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text"))
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }

    /// 构造用户消息：role=user、单个 text part、唯一 messageId；context_id
    /// 存在时携带 contextId。
    fn user_message(&self, text: &str, context_id: Option<&str>) -> Value {
        let message_id = format!(
            "msg-{:016x}",
            self.next_message_seq.fetch_add(1, Ordering::Relaxed)
        );
        let mut message = json!({
            "role": "user",
            "parts": [{"kind": "text", "text": text}],
            "messageId": message_id,
            "kind": "message",
        });
        if let Some(context_id) = context_id {
            message["contextId"] = json!(context_id);
        }
        message
    }

    /// POST 单个信封（Accept 同时声明 json 与 event-stream，流式方法由
    /// 服务端按 method 分流）。
    async fn post_json(&mut self, envelope: Value) -> anyhow::Result<HttpResponse> {
        let headers = vec![Headers::Accept("application/json, text/event-stream".to_string())];
        self.session.post_json(&self.base_url, envelope, headers).await
    }

    fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }
}

/// JSON 响应体解析：非 2xx 带正文报错。
async fn json_of(res: HttpResponse) -> anyhow::Result<Value> {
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
            "a2a request failed with status {}: {}",
            res.http_code,
            String::from_utf8_lossy(&body)
        );
    }
    serde_json::from_slice(&body).map_err(|e| anyhow::anyhow!("invalid a2a response json: {e}"))
}
