//! AI 基础协议层（feature = "ai"）：OpenAI Chat Completions / OpenAI
//! Responses / Anthropic Messages / Ollama / Gemini 五种协议的客户端、
//! 服务端 SSE/NDJSON 流发射器与 Chat Completions 透传中继。HTTP 传输复用
//! [`crate::Session`]，流式响应经 [`crate::HttpResponse::sse`] 产出；
//! 会话状态（历史消息/模型/推理强度/工具表）由 [`ClientCore`] 统一承载，
//! 序列化格式与 provider 标识跨版本稳定。

mod chat_completions;
mod gemini;
mod messages;
mod ollama;
mod responses;

pub use chat_completions::{
    forward_chat_completions, AssistantTurn, ChatCompletionsClient, ForwardedCompletion,
    OpenAISender,
};
pub use gemini::GeminiClient;
pub use messages::{AnthropicSender, MessagesClient};
pub use ollama::{format_rfc3339, rfc3339_utc_now, OllamaClient, OllamaSender};
pub use responses::ResponsesClient;

use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// AI 协议层错误：传输失败归 [`Error::Transport`]，配置缺失归
/// [`Error::InvalidConfig`]，非 200 响应归 [`Error::ProviderRejected`]，
/// 载荷解析/序列化失败归 [`Error::ProtocolError`]，能力缺失归
/// [`Error::UnsupportedCapability`]，接收端关闭归 [`Error::Closed`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Transport(String),
    InvalidConfig(String),
    ProtocolError(String),
    ProviderRejected(String),
    UnsupportedCapability(String),
    Closed,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "transport error: {message}"),
            Self::InvalidConfig(message) => write!(f, "invalid configuration: {message}"),
            Self::ProtocolError(message) => write!(f, "protocol error: {message}"),
            Self::ProviderRejected(message) => write!(f, "provider rejected request: {message}"),
            Self::UnsupportedCapability(capability) => {
                write!(f, "unsupported capability: {capability}")
            }
            Self::Closed => f.write_str("the channel is closed"),
        }
    }
}

impl std::error::Error for Error {}

/// 统一的思考强度级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// The role of a chat message in a conversation. `Tool` carries one tool
/// result back to the server (OpenAI chat-completions `role:"tool"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

impl std::fmt::Display for MessageRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One tool invocation requested by the assistant (OpenAI `tool_calls`
/// entry): the server-assigned id, the function name and the JSON-string
/// arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallData {
    pub id: String,
    pub name: String,
    /// Raw JSON string as produced by the model (OpenAI `function.arguments`).
    pub arguments: String,
}

/// A tool definition offered to the model (OpenAI `tools` entry body).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the `parameters` object.
    pub parameters: serde_json::Value,
}

/// A single message in a conversation, stamped with a microsecond Unix
/// timestamp taken from [`SystemTime`]. `tool_calls` is set on assistant
/// messages that invoke tools; `tool_call_id` links a [`MessageRole::Tool`]
/// result to its invocation. Both fields are omitted on the wire when absent
/// so pre-tool payloads keep round-tripping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub ts_micros: i64,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn new(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            ts_micros: unix_micros(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(MessageRole::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(MessageRole::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(MessageRole::Assistant, content)
    }

    /// An assistant message carrying tool invocations (`content` may be
    /// empty when the model only calls tools).
    pub fn assistant_with_tool_calls(
        content: impl Into<String>,
        tool_calls: Vec<ToolCallData>,
    ) -> Self {
        let mut message = Self::new(MessageRole::Assistant, content);
        message.tool_calls = tool_calls;
        message
    }

    /// A tool result linked to its invocation id.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::new(MessageRole::Tool, content);
        message.tool_call_id = Some(tool_call_id.into());
        message
    }
}

/// Token usage reported by the provider for one request (OpenAI `usage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct StreamUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// One chunk of a streaming chat response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamChunk {
    /// An incremental piece of assistant text.
    Content(String),
    /// The assistant requested tool invocations; emitted once per response
    /// after all `delta.tool_calls` fragments have been aggregated, right
    /// before [`StreamChunk::Done`].
    ToolCalls(Vec<ToolCallData>),
    /// Provider-reported token usage for the request (final streaming chunk
    /// or the non-streaming body); optional.
    Usage(StreamUsage),
    /// The stream or the protocol reported a failure.
    Error(String),
    /// The stream finished; no further chunks are sent.
    Done,
}

/// A model entry returned by the protocol clients' `list_models`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmModelInfo {
    pub id: String,
    pub name: String,
    pub provider_id: String,
}

/// Shared message log handed to background streaming tasks.
pub type MessageLog = Arc<RwLock<Vec<ChatMessage>>>;

/// One `delta.tool_calls` fragment from a streaming chunk: the stream-level
/// index plus the partial id/name/arguments pieces carried by this fragment
/// (OpenAI fragments must be concatenated per index until the terminator).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolCallFragment {
    pub(crate) index: usize,
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) arguments: Option<String>,
}

/// The action extracted from one server-sent event block or one NDJSON
/// line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SseAction {
    Content(String),
    /// All `delta.tool_calls` fragments of one event (OpenAI allows several
    /// per chunk), in wire order.
    ToolCallDelta(Vec<ToolCallFragment>),
    /// The `finish_reason` of the current choice (e.g. "stop"/"tool_calls").
    FinishReason(String),
    /// Provider-reported usage (typically the final chunk with
    /// `stream_options.include_usage`).
    Usage(StreamUsage),
    /// Complete tool invocations from one event (only emitted by the
    /// gemini parser: Gemini streams `functionCall` parts whole instead of
    /// fragmenting them like OpenAI).
    ToolCalls(Vec<ToolCallData>),
    Done,
    /// Only emitted by the openai-responses, anthropic-messages, ollama and
    /// gemini parsers.
    Error(String),
    Ignore,
}

/// One parsed frame: the action plus optional usage metadata. Providers may
/// attach `usage` to the last content-bearing chunk, so it travels beside
/// the action instead of replacing it (the old single-value encoding
/// silently dropped metering data in exactly that case).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SseParsed {
    pub(crate) action: SseAction,
    pub(crate) usage: Option<StreamUsage>,
}

impl SseParsed {
    pub(crate) fn plain(action: SseAction) -> Self {
        Self {
            action,
            usage: None,
        }
    }
}

/// Current wall-clock time as microseconds since the Unix epoch.
pub(crate) fn unix_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros() as i64)
        .unwrap_or(0)
}

/// Current wall-clock time as seconds since the Unix epoch; used by
/// [`OpenAISender`].
pub(crate) fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Line terminator length at `pos` (`\r\n` = 2, `\n` / `\r` = 1); SSE allows
/// CRLF, LF, and CR alike.
fn sse_line_terminator_len(buffer: &[u8], pos: usize) -> usize {
    if buffer[pos] == b'\r' && buffer.get(pos + 1) == Some(&b'\n') {
        2
    } else {
        1
    }
}

/// Finds the end offsets of the next complete SSE event block in `buffer`:
/// returns `(content_end, consume_end)` — content is `buffer[..content_end]`,
/// the caller consumes `buffer[..consume_end]`. Per the SSE spec the
/// blank-line terminator is any doubled line ending (`\n\n`, `\r\n\r\n`,
/// `\r\r`, or mixed `\n\r\n` / `\r\n\n`).
pub(crate) fn sse_event_span(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut scan = 0;
    loop {
        let pos = buffer[scan..]
            .iter()
            .position(|byte| *byte == b'\n' || *byte == b'\r')?
            + scan;
        let after = pos + sse_line_terminator_len(buffer, pos);
        let blank = match buffer.get(after) {
            Some(b'\n' | b'\r') => sse_line_terminator_len(buffer, after),
            _ => {
                scan = after;
                continue;
            }
        };
        return Some((pos, after + blank));
    }
}

/// Strips a leading UTF-8 BOM (SSE spec requires dropping it; a BOM on the
/// first event would otherwise break the `data:` prefix match and silently
/// lose the event).
fn strip_leading_bom(buffer: &mut Vec<u8>) {
    if buffer.starts_with(&[0xEF, 0xBB, 0xBF]) {
        buffer.drain(..3);
    }
}

/// Pops the next complete SSE event block (delimited by a blank line) from
/// the byte buffer; incomplete trailing data stays buffered. The event bytes
/// are decoded as one unit so multibyte characters split across network
/// chunks survive (per-chunk lossy decoding corrupts them).
pub(crate) fn next_sse_event_bytes(buffer: &mut Vec<u8>) -> Option<String> {
    strip_leading_bom(buffer);
    let (content_end, consume_end) = sse_event_span(buffer)?;
    let event = String::from_utf8_lossy(&buffer[..content_end]).into_owned();
    buffer.drain(..consume_end);
    Some(event)
}

/// The `data:` payload of an SSE event block, if present. Per the spec
/// exactly one leading U+0020 is removed after the colon (significant
/// indentation stays intact) and multiple `data:` lines are joined with `\n`.
pub(crate) fn sse_data_payload(event: &str) -> Option<String> {
    let mut payload = String::new();
    for line in event.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.strip_prefix(' ').unwrap_or(data);
        if !payload.is_empty() {
            payload.push('\n');
        }
        payload.push_str(data);
    }
    if payload.is_empty() { None } else { Some(payload) }
}

/// Pops the next complete NDJSON line (delimited by a single newline) from
/// the byte buffer; incomplete trailing data stays buffered. The line bytes
/// are decoded as one unit so multibyte characters split across network
/// chunks survive (per-chunk lossy decoding corrupts them).
pub(crate) fn next_ndjson_line_bytes(buffer: &mut Vec<u8>) -> Option<String> {
    strip_leading_bom(buffer);
    let position = buffer.iter().position(|byte| *byte == b'\n')?;
    let line = String::from_utf8_lossy(&buffer[..position]).into_owned();
    buffer.drain(..position + 1);
    Some(line)
}

/// Errors returned by the potato transport, mapped immediately so the
/// protocol layer never leaks foreign error types.
pub(crate) fn transport_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::Transport(format!("{context}: {error}"))
}

/// The bearer-auth header set shared by the OpenAI-compatible protocols.
pub(crate) fn bearer_headers(api_key: Option<&str>) -> Vec<crate::Headers> {
    let mut headers = Vec::new();
    if let Some(key) = api_key {
        headers.push(crate::Headers::Custom((
            "Authorization".to_owned(),
            format!("Bearer {key}"),
        )));
    }
    headers
}

/// Validates a streaming response without consuming its body: non-2xx
/// codes are drained and reported, 2xx codes keep the stream untouched.
pub(crate) async fn check_stream_response(response: &mut crate::HttpResponse) -> Result<(), Error> {
    if !(200..300).contains(&response.http_code) {
        let data = response.body.data().await;
        return Err(Error::ProviderRejected(format!(
            "HTTP {}: {}",
            response.http_code,
            String::from_utf8_lossy(data)
        )));
    }
    Ok(())
}

/// Reads the whole response body and turns non-2xx codes into
/// [`Error::ProviderRejected`].
pub(crate) async fn read_checked_body(response: &mut crate::HttpResponse) -> Result<String, Error> {
    let data = response.body.data().await;
    let text = String::from_utf8_lossy(data).into_owned();
    if !(200..300).contains(&response.http_code) {
        return Err(Error::ProviderRejected(format!(
            "HTTP {}: {}",
            response.http_code, text
        )));
    }
    Ok(text)
}

/// Parses a JSON response body, mapping failures to [`Error::ProtocolError`].
pub(crate) fn parse_json_body(text: &str) -> Result<serde_json::Value, Error> {
    serde_json::from_str(text).map_err(|error| Error::ProtocolError(format!("invalid JSON response: {error}")))
}

/// Reads the whole response body and parses it as JSON; used by the model
/// listing of the OpenAI-compatible protocols and of ollama.
pub(crate) async fn read_json_body(
    response: &mut crate::HttpResponse,
) -> Result<serde_json::Value, Error> {
    let text = read_checked_body(response).await?;
    parse_json_body(&text)
}

/// Sends a request with the potato session and returns the raw response.
pub(crate) async fn send_request(
    session: &mut crate::Session,
    url: &str,
    body: serde_json::Value,
    headers: Vec<crate::Headers>,
) -> Result<crate::HttpResponse, Error> {
    session
        .post_json(url, body, headers)
        .await
        .map_err(|error| transport_error(&format!("request to {url} failed"), error))
}

/// Shared conversation state used by every protocol client.
pub struct ClientCore {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub session: crate::Session,
    pub messages: MessageLog,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Tool definitions offered to the model on every request (agent-loop
    /// executor sets these once per session).
    pub tools: Vec<ToolSpec>,
}

impl ClientCore {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key,
            model: None,
            session: crate::Session::new(),
            messages: Arc::new(RwLock::new(Vec::new())),
            reasoning_effort: None,
            tools: Vec::new(),
        }
    }

    /// Replaces the tool definitions sent with every request.
    pub fn set_tools(&mut self, tools: Vec<ToolSpec>) {
        self.tools = tools;
    }

    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.write_messages(|messages| {
            messages.push(ChatMessage::new(MessageRole::System, prompt));
        });
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub fn ensure_model(&self) -> Result<&str, Error> {
        self.model.as_deref().ok_or_else(|| {
            Error::InvalidConfig("model is not set. Call set_model() first.".to_owned())
        })
    }

    pub fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    pub fn messages(&self) -> Vec<ChatMessage> {
        self.read_messages()
    }

    /// Replaces the conversation history, keeping the system messages that
    /// are already logged (matching the potato semantics).
    pub fn set_messages(&mut self, messages: Vec<ChatMessage>) {
        self.write_messages(|history| {
            history.retain(|message| message.role == MessageRole::System);
            history.extend(messages);
        });
    }

    pub fn append_assistant_message(&mut self, content: impl Into<String>) {
        self.write_messages(|messages| {
            messages.push(ChatMessage::new(MessageRole::Assistant, content));
        });
    }

    pub fn push_user_message(&mut self, message: impl Into<String>) {
        self.write_messages(|messages| {
            messages.push(ChatMessage::new(MessageRole::User, message));
        });
    }

    pub fn push_assistant_message(&mut self, content: String) {
        self.write_messages(|messages| {
            messages.push(ChatMessage::new(MessageRole::Assistant, content));
        });
    }

    /// Logs a non-streaming assistant turn that carries tool invocations
    /// (wraps the shared trailing-entry update for protocol clients).
    pub(crate) fn log_assistant_tool_calls(&self, tool_calls: Vec<ToolCallData>) {
        log_assistant_tool_calls(&self.messages, tool_calls);
    }

    /// The first logged system prompt; lifted into protocol-specific fields
    /// by openai-responses and anthropic-messages.
    pub fn system_prompt(&self) -> Option<String> {
        // 锁内直查并只克隆命中的那一条（read_messages 会整段历史深拷贝，
        // 长会话下每请求一次全量复制）
        self.messages
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|message| message.role == MessageRole::System)
            .map(|message| message.content.clone())
    }

    pub fn read_messages(&self) -> Vec<ChatMessage> {
        self.messages
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn write_messages(&self, write: impl FnOnce(&mut Vec<ChatMessage>)) {
        let mut messages = self
            .messages
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write(&mut messages);
    }

    /// Serializes the protocol-independent part of the client state. The
    /// protocol client prepends its `provider` identifier.
    pub fn serialize_state(&self, provider: &str) -> Result<String, Error> {
        let state = serde_json::json!({
            "provider": provider,
            "base_url": self.base_url,
            "api_key": self.api_key,
            "model": self.model,
            "messages": self.read_messages(),
            "reasoning_effort": self.reasoning_effort.map(|effort| effort.as_str()),
            "tools": self.tools,
        });
        serde_json::to_string(&state)
            .map_err(|error| Error::ProtocolError(format!("failed to serialize client: {error}")))
    }

    /// Restores the protocol-independent part of the client state; the
    /// `provider` field must match `expected`.
    pub fn deserialize_state(expected: &str, json: &str) -> Result<Self, Error> {
        let state: serde_json::Value = serde_json::from_str(json)
            .map_err(|error| Error::ProtocolError(format!("invalid serialized client: {error}")))?;
        let provider = state
            .get("provider")
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                Error::InvalidConfig("serialized client is missing the provider field".to_owned())
            })?;
        if provider != expected {
            return Err(Error::InvalidConfig(format!(
                "serialized client uses provider '{provider}' but this client implements '{expected}'"
            )));
        }
        let base_url = state
            .get("base_url")
            .and_then(|value| value.as_str())
            .ok_or_else(|| Error::InvalidConfig("serialized client is missing base_url".to_owned()))?
            .to_owned();
        let api_key = state
            .get("api_key")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let model = state
            .get("model")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let messages: Vec<ChatMessage> = state
            .get("messages")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|error| Error::ProtocolError(format!("invalid serialized messages: {error}")))?
            .unwrap_or_default();
        let reasoning_effort = state
            .get("reasoning_effort")
            .and_then(|value| value.as_str())
            .map(parse_reasoning_effort)
            .transpose()?;
        let tools: Vec<ToolSpec> = state
            .get("tools")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();

        Ok(Self {
            base_url,
            api_key,
            model,
            session: crate::Session::new(),
            messages: Arc::new(RwLock::new(messages)),
            reasoning_effort,
            tools,
        })
    }
}

/// Parses a serialized reasoning effort identifier.
pub(crate) fn parse_reasoning_effort(value: &str) -> Result<ReasoningEffort, Error> {
    match value {
        "minimal" => Ok(ReasoningEffort::Minimal),
        "low" => Ok(ReasoningEffort::Low),
        "medium" => Ok(ReasoningEffort::Medium),
        "high" => Ok(ReasoningEffort::High),
        "xhigh" => Ok(ReasoningEffort::XHigh),
        "max" => Ok(ReasoningEffort::Max),
        other => Err(Error::ProtocolError(format!(
            "unknown reasoning effort '{other}'"
        ))),
    }
}

/// Records a streaming increment on the message log: the delta is appended
/// to the trailing assistant message in place, or a fresh entry is created
/// from it.（增量追加而非整段替换：整段替换每 delta 一次 O(n) 拷贝，
/// 长回复累计 O(n²) memcpy。）
pub fn record_assistant_delta(messages: &MessageLog, delta: &str) {
    let mut history = messages
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if history
        .last()
        .is_some_and(|message| message.role == MessageRole::Assistant)
    {
        if let Some(last) = history.last_mut() {
            last.content.push_str(delta);
        }
    } else {
        history.push(ChatMessage::new(MessageRole::Assistant, delta));
    }
}

/// Ensures a trailing assistant message exists once the stream is complete.
pub fn finalize_assistant_message(messages: &MessageLog, content: String) {
    let mut history = messages
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if history
        .last()
        .is_none_or(|message| message.role != MessageRole::Assistant)
    {
        history.push(ChatMessage::new(MessageRole::Assistant, content));
    }
}

/// Appends an assistant message that carries tool invocations: the trailing
/// assistant entry (streamed text) keeps its content and gains `tool_calls`,
/// or a fresh entry is appended when nothing was streamed.
pub(crate) fn log_assistant_tool_calls(messages: &MessageLog, tool_calls: Vec<ToolCallData>) {
    let mut history = messages
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 尾条 assistant 原地挂 tool_calls（此前整段 content 克隆后弹条重建，
    // 还顺带丢了原时间戳）
    match history.last_mut() {
        Some(last) if last.role == MessageRole::Assistant => {
            last.tool_calls = tool_calls;
        }
        _ => {
            history.push(ChatMessage::assistant_with_tool_calls(
                String::new(),
                tool_calls,
            ));
        }
    }
}

/// Processes one parsed stream action: forwards chunks, aggregates tool-call
/// fragments and keeps the message log current. Returns false when the task
/// must terminate (terminator delivered, error sent, or receiver gone).
async fn handle_stream_action(
    tx: &tokio::sync::mpsc::Sender<StreamChunk>,
    messages: &MessageLog,
    assistant_content: &mut String,
    tool_fragments: &mut std::collections::BTreeMap<usize, (String, String, String)>,
    parsed: SseParsed,
) -> bool {
    // Providers may attach usage to the final content-bearing chunk; it is
    // forwarded beside the action instead of replacing it.
    if let Some(usage) = parsed.usage {
        if tx.send(StreamChunk::Usage(usage)).await.is_err() {
            return false;
        }
    }
    match parsed.action {
        SseAction::Content(content) => {
            assistant_content.push_str(&content);
            record_assistant_delta(messages, &content);
            tx.send(StreamChunk::Content(content)).await.is_ok()
        }
        SseAction::ToolCallDelta(fragments) => {
            // OpenAI streams tool calls as fragments keyed by stream index;
            // the arguments are split across several events and must be
            // concatenated per index.
            for fragment in fragments {
                let entry = tool_fragments.entry(fragment.index).or_default();
                if let Some(id) = fragment.id {
                    entry.0.push_str(&id);
                }
                if let Some(name) = fragment.name {
                    entry.1.push_str(&name);
                }
                if let Some(arguments) = fragment.arguments {
                    entry.2.push_str(&arguments);
                }
            }
            true
        }
        SseAction::FinishReason(_) => true,
        SseAction::Usage(usage) => tx.send(StreamChunk::Usage(usage)).await.is_ok(),
        SseAction::ToolCalls(calls) => {
            // Whole-call parsers (gemini) deliver complete invocations per
            // event: log and forward immediately instead of aggregating
            // fragments toward the terminator.
            log_assistant_tool_calls(messages, calls.clone());
            tx.send(StreamChunk::ToolCalls(calls)).await.is_ok()
        }
        SseAction::Done => {
            if !tool_fragments.is_empty() {
                let calls: Vec<ToolCallData> = std::mem::take(tool_fragments)
                    .into_values()
                    .map(|(id, name, arguments)| ToolCallData {
                        id,
                        name,
                        arguments,
                    })
                    .collect();
                log_assistant_tool_calls(messages, calls.clone());
                if tx.send(StreamChunk::ToolCalls(calls)).await.is_err() {
                    return false;
                }
            }
            finalize_assistant_message(messages, std::mem::take(assistant_content));
            tx.send(StreamChunk::Done).await.is_ok()
        }
        SseAction::Error(message) => {
            let _ = tx.send(StreamChunk::Error(message)).await;
            let _ = tx.send(StreamChunk::Done).await;
            false
        }
        SseAction::Ignore => true,
    }
}

/// Spawns the background task that turns an SSE response into a
/// [`StreamChunk`] channel while keeping the message log up to date.
/// `delta.tool_calls` fragments are aggregated per stream index and emitted
/// as one [`StreamChunk::ToolCalls`] right before the terminator.
pub(crate) fn spawn_sse_stream(
    response: crate::HttpResponse,
    messages: MessageLog,
    parse_event: fn(&str) -> SseParsed,
) -> tokio::sync::mpsc::Receiver<StreamChunk> {
    let (tx, rx) = tokio::sync::mpsc::channel::<StreamChunk>(64);
    tokio::spawn(async move {
        let mut response = response;
        let mut stream = response.body.stream_data();
        let mut buffer = Vec::with_capacity(8 * 1024);
        let mut assistant_content = String::new();
        let mut tool_fragments: std::collections::BTreeMap<usize, (String, String, String)> =
            std::collections::BTreeMap::new();
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk);
            while let Some(event) = next_sse_event_bytes(&mut buffer) {
                let parsed = parse_event(&event);
                if !handle_stream_action(
                    &tx,
                    &messages,
                    &mut assistant_content,
                    &mut tool_fragments,
                    parsed,
                )
                .await
                {
                    return;
                }
            }
        }
        // Upstream closed without the final blank line: per the SSE spec a
        // trailing complete-in-itself event is still dispatched (previously
        // a final content event without the blank line was silently dropped).
        if !buffer.is_empty() {
            let event = String::from_utf8_lossy(&buffer).into_owned();
            buffer.clear();
            let parsed = parse_event(&event);
            if !handle_stream_action(
                &tx,
                &messages,
                &mut assistant_content,
                &mut tool_fragments,
                parsed,
            )
            .await
            {
                return;
            }
        }
        // The server closed the stream without an explicit terminator.
        finalize_assistant_message(&messages, assistant_content);
        let _ = tx.send(StreamChunk::Done).await;
    });
    rx
}

/// Spawns the background task that turns an NDJSON response (one JSON
/// object per newline-delimited line, as spoken by the Ollama protocol)
/// into a [`StreamChunk`] channel while keeping the message log up to
/// date. Lines split across network chunks are reassembled first.
pub(crate) fn spawn_ndjson_stream(
    response: crate::HttpResponse,
    messages: MessageLog,
    parse_line: fn(&str) -> SseParsed,
) -> tokio::sync::mpsc::Receiver<StreamChunk> {
    let (tx, rx) = tokio::sync::mpsc::channel::<StreamChunk>(64);
    tokio::spawn(async move {
        let mut response = response;
        let mut stream = response.body.stream_data();
        let mut buffer = Vec::with_capacity(8 * 1024);
        let mut assistant_content = String::new();
        let mut tool_fragments: std::collections::BTreeMap<usize, (String, String, String)> =
            std::collections::BTreeMap::new();
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk);
            while let Some(line) = next_ndjson_line_bytes(&mut buffer) {
                let parsed = parse_line(&line);
                if !handle_stream_action(
                    &tx,
                    &messages,
                    &mut assistant_content,
                    &mut tool_fragments,
                    parsed,
                )
                .await
                {
                    return;
                }
            }
        }
        // Trailing partial line: dispatch it (same EOF semantics as SSE).
        if !buffer.is_empty() {
            let line = String::from_utf8_lossy(&buffer).into_owned();
            buffer.clear();
            let parsed = parse_line(&line);
            if !handle_stream_action(
                &tx,
                &messages,
                &mut assistant_content,
                &mut tool_fragments,
                parsed,
            )
            .await
            {
                return;
            }
        }
        // The server closed the stream without an explicit terminator.
        finalize_assistant_message(&messages, assistant_content);
        let _ = tx.send(StreamChunk::Done).await;
    });
    rx
}

/// Validates that `model` appears in the listed models, keeping potato's
/// lenient semantics: a failing `list_models` skips validation.
pub(crate) fn check_model_against_list(
    model: &str,
    listed: &Result<Vec<LlmModelInfo>, Error>,
) -> Result<(), Error> {
    if let Ok(available) = listed {
        if !available.iter().any(|info| info.id == model) {
            return Err(Error::InvalidConfig(format!(
                "Model '{model}' is invalid. Use list_models() to get valid models"
            )));
        }
    }
    Ok(())
}

/// Flattens the headers used by the protocol clients into comparable
/// pairs. [`crate::Headers`] does not implement `Debug` or `PartialEq`, so
/// tests (and only tests) go through this helper.
#[cfg(test)]
pub(crate) fn header_pairs(headers: &[crate::Headers]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|header| match header {
            crate::Headers::Custom((name, value)) => (name.clone(), value.clone()),
            _ => (String::new(), String::new()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_event_splitter_handles_partial_and_multiple_events() {
        let mut buffer = Vec::new();
        assert_eq!(next_sse_event_bytes(&mut buffer), None);

        buffer.extend_from_slice(b"data: {\"a\":1}\n\ndata: {\"b\"");
        assert_eq!(
            next_sse_event_bytes(&mut buffer).as_deref(),
            Some("data: {\"a\":1}")
        );
        assert_eq!(next_sse_event_bytes(&mut buffer), None);

        buffer.extend_from_slice(b":2}\n\n");
        assert_eq!(
            next_sse_event_bytes(&mut buffer).as_deref(),
            Some("data: {\"b\":2}")
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn sse_data_payload_reads_first_data_line() {
        assert_eq!(
            sse_data_payload("event: delta\ndata: hello\nid: 1").as_deref(),
            Some("hello")
        );
        assert_eq!(sse_data_payload("event: delta"), None);
        assert_eq!(sse_data_payload("data:[DONE]").as_deref(), Some("[DONE]"));
    }

    #[test]
    fn sse_event_splitter_handles_crlf_and_cr_terminators() {
        // SSE 规范三种行尾全支持（CRLF 服务端此前永不产出事件，流卡死）
        for (input, expected) in [
            (&b"data: {\"a\":1}\r\n\r\ndata: next"[..], Some("data: {\"a\":1}")),
            (&b"data: {\"a\":1}\r\rdatabogus"[..], Some("data: {\"a\":1}")),
            (&b"data: {\"a\":1}\n\r\nrest"[..], Some("data: {\"a\":1}")),
            (&b"data: {\"a\":1}\r\n\nrest"[..], Some("data: {\"a\":1}")),
        ] {
            let mut buffer = input.to_vec();
            assert_eq!(
                next_sse_event_bytes(&mut buffer).as_deref(),
                expected,
                "input {input:?}"
            );
            assert!(!buffer.starts_with(b"data: {\"a\":1}"));
        }
        // 残量不定型：单独一个行尾不构成空行
        let mut buffer = b"data: x\r\n".to_vec();
        assert_eq!(next_sse_event_bytes(&mut buffer), None);
        assert_eq!(buffer, b"data: x\r\n");
    }

    #[test]
    fn sse_data_payload_joins_multiple_data_lines() {
        // SSE 规范：多 data 行按 \n 拼接还原载荷
        assert_eq!(
            sse_data_payload("data: {\"a\":\ndata: 1}").as_deref(),
            Some("{\"a\":\n1}")
        );
    }

    #[test]
    fn ndjson_line_splitter_handles_partial_and_multiple_lines() {
        let mut buffer = Vec::new();
        assert_eq!(next_ndjson_line_bytes(&mut buffer), None);

        buffer.extend_from_slice(b"{\"a\":1}\n{\"b\"");
        assert_eq!(
            next_ndjson_line_bytes(&mut buffer).as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(next_ndjson_line_bytes(&mut buffer), None);

        buffer.extend_from_slice(b":2}\n");
        assert_eq!(
            next_ndjson_line_bytes(&mut buffer).as_deref(),
            Some("{\"b\":2}")
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn byte_frame_splitters_survive_multibyte_split_across_chunks() {
        // 多字节字符跨 TCP chunk 切开：按字节攒齐后整帧解码，不得产出
        // U+FFFD（按 chunk 逐段 lossy 的旧行为会读坏中文）。
        let mut buffer = Vec::new();
        let event = "data: {\"text\":\"中文输出\"}\n\n".as_bytes();
        buffer.extend_from_slice(&event[..event.len() - 6]);
        assert_eq!(next_sse_event_bytes(&mut buffer), None);
        buffer.extend_from_slice(&event[event.len() - 6..]);
        assert_eq!(
            next_sse_event_bytes(&mut buffer).as_deref(),
            Some("data: {\"text\":\"中文输出\"}")
        );

        let mut buffer = Vec::new();
        let line = "{\"reply\":\"中文字符串\"}\n".as_bytes();
        buffer.extend_from_slice(&line[..8]);
        buffer.extend_from_slice(&line[8..14]);
        buffer.extend_from_slice(&line[14..]);
        assert_eq!(
            next_ndjson_line_bytes(&mut buffer).as_deref(),
            Some("{\"reply\":\"中文字符串\"}")
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn chat_message_constructors_stamp_monotonic_timestamps() {
        let first = ChatMessage::user("hello");
        let second = ChatMessage::assistant("hi");
        assert_eq!(first.role, MessageRole::User);
        assert_eq!(second.role, MessageRole::Assistant);
        assert!(second.ts_micros >= first.ts_micros);
        let restored: ChatMessage =
            serde_json::from_str(&serde_json::to_string(&first).unwrap()).unwrap();
        assert_eq!(restored, first);
        // The wire format keeps the variant name as the role identifier.
        let encoded = serde_json::to_value(ChatMessage::system("prompt")).unwrap();
        assert_eq!(encoded["role"], "System");
        assert_eq!(encoded["content"], "prompt");
        let decoded: ChatMessage =
            serde_json::from_str(r#"{"role":"System","ts_micros":42,"content":"prompt"}"#).unwrap();
        assert_eq!(decoded.role, MessageRole::System);
        assert_eq!(decoded.ts_micros, 42);
    }

    #[test]
    fn reasoning_effort_round_trips_all_levels() {
        for effort in [
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            assert_eq!(parse_reasoning_effort(effort.as_str()).unwrap(), effort);
        }
        assert!(parse_reasoning_effort("disabled").is_err());
    }

    fn core_with_history() -> ClientCore {
        let mut core = ClientCore::new("https://example.invalid", None);
        core.set_system_prompt("be brief");
        core.push_user_message("hello");
        core.push_assistant_message("hi".to_owned());
        core
    }

    #[test]
    fn set_messages_keeps_existing_system_entries() {
        let mut core = core_with_history();
        core.set_messages(vec![ChatMessage::user("next")]);
        let messages = core.messages();
        // potato semantics: only the logged system entries survive, the
        // provided history replaces everything else.
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, MessageRole::System);
        assert_eq!(messages[0].content, "be brief");
        assert_eq!(messages[1].role, MessageRole::User);
        assert_eq!(messages[1].content, "next");
    }

    #[test]
    fn append_assistant_message_appends_to_log() {
        let mut core = core_with_history();
        core.append_assistant_message("done");
        let messages = core.messages();
        assert_eq!(messages.last().unwrap().role, MessageRole::Assistant);
        assert_eq!(messages.last().unwrap().content, "done");
    }

    #[test]
    fn model_accessors_and_validation() {
        let core = ClientCore::new("https://example.invalid", None);
        assert!(matches!(
            core.ensure_model(),
            Err(Error::InvalidConfig(message)) if message.contains("set_model")
        ));
        assert!(check_model_against_list(
            "m1",
            &Ok(vec![LlmModelInfo {
                id: "m1".to_owned(),
                name: "m1".to_owned(),
                provider_id: "openai".to_owned(),
            }])
        )
        .is_ok());
        assert!(matches!(
            check_model_against_list("m2", &Ok(vec![])),
            Err(Error::InvalidConfig(message)) if message.contains("m2")
        ));
        // A failing list_models skips validation entirely.
        assert!(check_model_against_list(
            "m2",
            &Err(Error::UnsupportedCapability("no list".to_owned()))
        )
        .is_ok());
    }

    #[test]
    fn serialize_state_round_trips_via_chat_completions_format() {
        let mut core = core_with_history();
        core.model = Some("gpt-test".to_owned());
        core.reasoning_effort = Some(ReasoningEffort::High);
        let json = core.serialize_state("openai-chat-completions").unwrap();

        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["provider"], "openai-chat-completions");
        assert_eq!(value["base_url"], "https://example.invalid");
        assert_eq!(value["model"], "gpt-test");
        assert_eq!(value["reasoning_effort"], "high");
        assert_eq!(value["messages"].as_array().unwrap().len(), 3);

        let restored = ClientCore::deserialize_state("openai-chat-completions", &json).unwrap();
        assert_eq!(restored.base_url, core.base_url);
        assert_eq!(restored.model.as_deref(), Some("gpt-test"));
        assert_eq!(restored.reasoning_effort(), Some(ReasoningEffort::High));
        assert_eq!(restored.messages(), core.messages());

        assert!(matches!(
            ClientCore::deserialize_state("anthropic-messages", &json),
            Err(Error::InvalidConfig(_))
        ));
        assert!(matches!(
            ClientCore::deserialize_state("openai-chat-completions", "{\"provider\":1}"),
            Err(Error::InvalidConfig(_))
        ));
        let legacy = json.replace(
            "\"reasoning_effort\":\"high\"",
            "\"reasoning_effort\":\"bogus\"",
        );
        assert!(matches!(
            ClientCore::deserialize_state("openai-chat-completions", &legacy),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn record_and_finalize_assistant_history() {
        let log: MessageLog = Arc::new(RwLock::new(Vec::new()));
        record_assistant_delta(&log, "Hel");
        record_assistant_delta(&log, "lo");
        assert_eq!(log.read().unwrap().len(), 1);
        assert_eq!(log.read().unwrap()[0].content, "Hello");
        finalize_assistant_message(&log, "unused".to_owned());
        assert_eq!(log.read().unwrap().len(), 1);

        let empty: MessageLog = Arc::new(RwLock::new(Vec::new()));
        finalize_assistant_message(&empty, String::new());
        assert_eq!(empty.read().unwrap().len(), 1);
    }
}
