//! Google Gemini native protocol client (`generateContent` /
//! `streamGenerateContent` SSE): systemInstruction, function calling and
//! thinkingConfig.

use super::{
    check_model_against_list, check_stream_response, parse_json_body, read_checked_body,
    read_json_body, send_request, spawn_sse_stream, AssistantTurn, ChatMessage, ClientCore,
    Error, LlmModelInfo, MessageLog, MessageRole, ReasoningEffort, SseAction, SseParsed,
    StreamChunk, ToolCallData, ToolSpec, StreamUsage,
};

const PROVIDER_ID: &str = "gemini";

/// The API path prefix shared by every Gemini endpoint.
const API_PREFIX: &str = "/v1beta/models";

/// Builds the `x-goog-api-key` header set (Gemini does not use the
/// Authorization header; key-as-query-param is the deprecated alternative).
pub(crate) fn gemini_headers(api_key: Option<&str>) -> Vec<crate::Headers> {
    let mut headers = Vec::new();
    if let Some(key) = api_key {
        headers.push(crate::Headers::Custom((
            "x-goog-api-key".to_owned(),
            key.to_owned(),
        )));
    }
    headers
}

/// Maps the shared [`ReasoningEffort`] level onto Gemini's
/// `generationConfig.thinkingConfig.thinkingBudget` (token budget; 0 =
/// thinking disabled, which only the Flash models accept). Pro/Flash cap
/// budgets differently on the wire; the server rejects out-of-range values.
pub(crate) fn thinking_budget(effort: ReasoningEffort) -> i64 {
    match effort {
        ReasoningEffort::Minimal => 0,
        ReasoningEffort::Low => 1024,
        ReasoningEffort::Medium => 8192,
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => 24576,
    }
}

/// A multi-turn client for the Google Gemini native API
/// (`POST {base_url}/v1beta/models/{model}:generateContent`). System prompts
/// travel in `systemInstruction`, assistant messages use the `model` role,
/// and streaming responses are SSE chunks of `GenerateContentResponse`.
/// Gemini has no tool-call ids: [`ToolCallData::id`] carries the function
/// name so tool results link up through [`Self::push_tool_result`].
pub struct GeminiClient {
    pub core: ClientCore,
}

impl GeminiClient {
    /// Creates a client for `base_url` (for example
    /// `https://generativelanguage.googleapis.com`).
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        Self {
            core: ClientCore::new(base_url, api_key),
        }
    }

    /// Adds a system prompt; it is lifted into `systemInstruction` (multiple
    /// system entries fold into one, matching the potato semantics).
    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.core.set_system_prompt(prompt);
    }

    /// Sets the model after verifying that the endpoint lists it. Mirrors the
    /// potato semantics: a failing `list_models` skips the validation.
    pub async fn set_model(&mut self, model: impl Into<String>) -> Result<(), Error> {
        let model = model.into();
        check_model_against_list(&model, &self.list_models().await)?;
        self.core.model = Some(model);
        Ok(())
    }

    /// The currently selected model, if any.
    pub fn model(&self) -> Option<&str> {
        self.core.model()
    }

    /// Sets or clears the reasoning effort. Gemini has no effort enum: the
    /// level maps onto `thinkingConfig.thinkingBudget`
    /// (Minimal=0/Low=1024/Medium=8192/High=24576).
    pub fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.core.reasoning_effort = effort;
    }

    /// The currently configured reasoning effort.
    pub fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.core.reasoning_effort()
    }

    /// Returns a copy of the conversation history.
    pub fn messages(&self) -> Vec<ChatMessage> {
        self.core.messages()
    }

    /// Replaces the conversation history, keeping the already logged system
    /// messages.
    pub fn set_messages(&mut self, messages: Vec<ChatMessage>) {
        self.core.set_messages(messages);
    }

    /// Replaces the tool definitions sent with every request
    /// (`functionDeclarations`).
    pub fn set_tools(&mut self, tools: Vec<ToolSpec>) {
        self.core.set_tools(tools);
    }

    /// Appends a tool result message linked to its invocation. On the Gemini
    /// wire the invocation is identified by the function name, so pass the
    /// `ToolCallData::name` (or `id`, which carries it) as `function`.
    pub fn push_tool_result(&mut self, function: impl Into<String>, content: impl Into<String>) {
        let message = ChatMessage::tool_result(function, content);
        self.core
            .messages
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message);
    }

    /// The shared message log handle (agent loop reads history for
    /// persistence/compaction without cloning the client).
    pub fn message_log(&self) -> MessageLog {
        self.core.messages.clone()
    }

    /// The first logged system prompt, if any.
    pub fn system_prompt(&self) -> Option<String> {
        self.core.system_prompt()
    }

    /// Sends a message and returns the full assistant reply.
    pub async fn chat(&mut self, message: impl Into<String>) -> Result<String, Error> {
        self.core.push_user_message(message);
        let (url, body, headers) = self.build_request(false)?;
        let mut response = send_request(&mut self.core.session, &url, body, headers).await?;
        let text = read_checked_body(&mut response).await?;
        let parsed = parse_response(&text)?;
        // Tool-calling replies: log the invocation alongside (or instead of)
        // the text so the follow-up round-trip carries it.
        if !parsed.tool_calls.is_empty() {
            self.core.log_assistant_tool_calls(parsed.tool_calls);
        } else {
            self.core.push_assistant_message(parsed.content.clone());
        }
        Ok(parsed.content)
    }

    /// Sends a message and streams the assistant reply. The message log's
    /// trailing assistant entry is updated with every increment.
    pub async fn chat_stream(
        &mut self,
        message: impl Into<String>,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, Error> {
        self.core.push_user_message(message);
        let (url, body, headers) = self.build_request(true)?;
        let mut response = send_request(&mut self.core.session, &url, body, headers).await?;
        check_stream_response(&mut response).await?;
        Ok(spawn_sse_stream(response, self.core.messages.clone(), parse_sse_event))
    }

    /// Starts one completion over the current message log (no user message
    /// appended) and returns the live [`StreamChunk`] receiver: the agent
    /// loop consumes `Content` chunks incrementally for real-time deltas
    /// and inspects the aggregated tool calls after the terminator.
    pub async fn stream_completion(
        &mut self,
    ) -> Result<tokio::sync::mpsc::Receiver<StreamChunk>, Error> {
        let (url, body, headers) = self.build_request(true)?;
        let mut response = send_request(&mut self.core.session, &url, body, headers).await?;
        check_stream_response(&mut response).await?;
        Ok(spawn_sse_stream(response, self.core.messages.clone(), parse_sse_event))
    }

    /// Runs one completion over the current message log (without appending
    /// a user message) and returns the assistant turn: streamed text (also
    /// kept in the message log), tool invocations and the provider-reported
    /// usage when present.
    pub async fn complete(&mut self) -> Result<AssistantTurn, Error> {
        let mut rx = self.stream_completion().await?;
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut usage = None;
        while let Some(chunk) = rx.recv().await {
            match chunk {
                StreamChunk::Content(text) => content.push_str(&text),
                StreamChunk::ToolCalls(calls) => tool_calls = calls,
                StreamChunk::Usage(usage_chunk) => usage = Some(usage_chunk),
                StreamChunk::Error(message) => return Err(Error::ProviderRejected(message)),
                StreamChunk::Done => break,
            }
        }
        Ok(AssistantTurn {
            content,
            tool_calls,
            usage,
        })
    }

    /// Lists the models advertised by `GET {base_url}/v1beta/models`; the
    /// `models/` path prefix is stripped from the ids.
    pub async fn list_models(&mut self) -> Result<Vec<LlmModelInfo>, Error> {
        let url = format!("{}{}/models", self.core.base_url, API_PREFIX);
        let mut response = self
            .core
            .session
            .get(&url, gemini_headers(self.core.api_key.as_deref()))
            .await
            .map_err(|error| super::transport_error(&format!("request to {url} failed"), error))?;
        let json = read_json_body(&mut response).await?;
        let mut models = Vec::new();
        if let Some(data) = json["models"].as_array() {
            models.reserve(data.len());
            for item in data {
                let raw = item["name"].as_str().unwrap_or_default();
                let id = raw.strip_prefix("models/").unwrap_or(raw);
                if !id.is_empty() {
                    models.push(LlmModelInfo {
                        id: id.to_owned(),
                        name: item["displayName"]
                            .as_str()
                            .unwrap_or(id)
                            .to_owned(),
                        provider_id: PROVIDER_ID.to_owned(),
                    });
                }
            }
        }
        Ok(models)
    }

    /// Appends an assistant message to the history without contacting the
    /// endpoint.
    pub fn append_assistant_message(&mut self, content: impl Into<String>) {
        self.core.append_assistant_message(content);
    }

    /// Serializes the client state (protocol, endpoints, key, model,
    /// history and reasoning effort) to a JSON string.
    pub fn serialize(&self) -> Result<String, Error> {
        self.core.serialize_state(PROVIDER_ID)
    }

    /// Restores a client from [`GeminiClient::serialize`] output.
    pub fn deserialize(json: &str) -> Result<Self, Error> {
        Ok(Self {
            core: ClientCore::deserialize_state(PROVIDER_ID, json)?,
        })
    }

    /// Builds the endpoint URL, request body and headers. `stream` selects
    /// `streamGenerateContent?alt=sse` over `generateContent`. The logged
    /// system entries fold into `systemInstruction`; `Tool` messages become
    /// `functionResponse` parts keyed by function name (Gemini has no
    /// tool-call ids); the reasoning effort maps onto
    /// `thinkingConfig.thinkingBudget`.
    pub(crate) fn build_request(
        &self,
        stream: bool,
    ) -> Result<(String, serde_json::Value, Vec<crate::Headers>), Error> {
        let model = self.core.ensure_model()?;
        let action = if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let url = format!("{}{API_PREFIX}/{model}:{action}", self.core.base_url);

        let mut system: Vec<String> = Vec::new();
        let mut contents = Vec::new();
        for message in self.core.read_messages() {
            match message.role {
                MessageRole::System => {
                    if !system.contains(&message.content) {
                        system.push(message.content);
                    }
                }
                MessageRole::User => {
                    contents.push(serde_json::json!({
                        "role": "user",
                        "parts": [{"text": message.content}],
                    }));
                }
                MessageRole::Assistant => {
                    let mut parts = Vec::new();
                    if !message.content.is_empty() {
                        parts.push(serde_json::json!({"text": message.content}));
                    }
                    for call in message.tool_calls {
                        // functionCall.args is a JSON object; the logged
                        // arguments string parses back (empty/invalid -> {}).
                        let args: serde_json::Value =
                            serde_json::from_str(&call.arguments).unwrap_or_default();
                        parts.push(serde_json::json!({
                            "functionCall": {"name": call.name, "args": args},
                        }));
                    }
                    if parts.is_empty() {
                        parts.push(serde_json::json!({"text": ""}));
                    }
                    contents.push(serde_json::json!({"role": "model", "parts": parts}));
                }
                MessageRole::Tool => {
                    // The tool_call_id slot carries the function name on
                    // Gemini (functionResponse is keyed by name).
                    contents.push(serde_json::json!({
                        "role": "user",
                        "parts": [{"functionResponse": {
                            "name": message.tool_call_id.unwrap_or_default(),
                            "response": {"result": message.content},
                        }}],
                    }));
                }
            }
        }
        let mut body = serde_json::json!({"contents": contents});
        if let Some(prompt) = system.first() {
            body["systemInstruction"] =
                serde_json::json!({"parts": [{"text": prompt}]});
        }
        if !self.core.tools.is_empty() {
            let declarations: Vec<serde_json::Value> = self
                .core
                .tools
                .iter()
                .map(|spec| {
                    serde_json::json!({
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters,
                    })
                })
                .collect();
            body["tools"] = serde_json::json!([{"functionDeclarations": declarations}]);
        }
        if let Some(effort) = self.core.reasoning_effort {
            body["generationConfig"] =
                serde_json::json!({"thinkingConfig": {"thinkingBudget": thinking_budget(effort)}});
        }
        Ok((url, body, gemini_headers(self.core.api_key.as_deref())))
    }
}

/// The result of a non-streaming `generateContent` reply: visible text
/// (possibly empty when the model only called tools) plus the tool
/// invocations.
pub(crate) struct ParsedReply {
    pub(crate) content: String,
    pub(crate) tool_calls: Vec<ToolCallData>,
}

/// Extracts `candidates[0].content.parts` from a non-streaming response:
/// text parts concatenate, `functionCall` parts become tool invocations
/// (`id` carries the function name). In-provider blocks and inline error
/// payloads surface as [`Error::ProviderRejected`].
pub(crate) fn parse_response(text: &str) -> Result<ParsedReply, Error> {
    let json = parse_json_body(text)?;
    if let Some(message) = json["error"]["message"].as_str() {
        return Err(Error::ProviderRejected(message.to_owned()));
    }
    let candidate = &json["candidates"][0];
    let empty = Vec::new();
    let parts = candidate["content"]["parts"].as_array().unwrap_or(&empty);
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for part in parts {
        if let Some(text) = part["text"].as_str() {
            content.push_str(text);
        } else if let Some(call) = part["functionCall"].as_object() {
            let name = call["name"].as_str().unwrap_or_default().to_owned();
            tool_calls.push(ToolCallData {
                // Gemini has no tool-call ids; the function name links the
                // follow-up functionResponse.
                id: name.clone(),
                name,
                arguments: call["args"].to_string(),
            });
        }
    }
    if json["candidates"].as_array().is_none_or(Vec::is_empty) {
        let reason = json["promptFeedback"]["blockReason"].as_str().unwrap_or("no candidates");
        return Err(Error::ProviderRejected(format!(
            "request blocked: {reason}"
        )));
    }
    Ok(ParsedReply {
        content,
        tool_calls,
    })
}

/// Parses one SSE event block of a `streamGenerateContent?alt=sse` stream.
/// Text parts are content deltas; `functionCall` parts arrive complete
/// (Gemini does not fragment calls), so they ride the whole-call action.
/// `usageMetadata` travels beside the action like in the other parsers;
/// the stream has no `[DONE]` marker — termination is end-of-stream.
pub(crate) fn parse_sse_event(event: &str) -> SseParsed {
    let Some(data) = super::sse_data_payload(event) else {
        return SseParsed::plain(SseAction::Ignore);
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&data) else {
        return SseParsed::plain(SseAction::Ignore);
    };
    if let Some(message) = json["error"]["message"].as_str() {
        return SseParsed::plain(SseAction::Error(message.to_owned()));
    }
    let usage = json.get("usageMetadata").filter(|usage| usage.is_object()).map(|usage| StreamUsage {
        prompt_tokens: usage["promptTokenCount"].as_u64().unwrap_or(0),
        completion_tokens: usage["candidatesTokenCount"].as_u64().unwrap_or(0),
    });
    let candidate = &json["candidates"][0];
    let empty = Vec::new();
    let parts = candidate["content"]["parts"].as_array().unwrap_or(&empty);
    let mut content = String::new();
    let mut calls = Vec::new();
    for part in parts {
        // Thought summaries (`thought: true`) only appear when the request
        // opted in; skip them — the shared StreamChunk has no channel.
        if part["thought"].as_bool().unwrap_or(false) {
            continue;
        }
        if let Some(text) = part["text"].as_str() {
            content.push_str(text);
        } else if let Some(call) = part["functionCall"].as_object() {
            let name = call["name"].as_str().unwrap_or_default().to_owned();
            calls.push(ToolCallData {
                id: name.clone(),
                name,
                arguments: call["args"].to_string(),
            });
        }
    }
    // In practice Gemini never mixes text and functionCall parts in one
    // chunk; when a chunk carries calls the calls win (dropping a call
    // would break the agent loop, dropping text loses only prose).
    let action = if !calls.is_empty() {
        SseAction::ToolCalls(calls)
    } else if !content.is_empty() {
        SseAction::Content(content)
    } else {
        SseAction::Ignore
    };
    SseParsed { action, usage }
}

#[cfg(test)]
mod tests {
    use super::super::{header_pairs, MessageLog};
    use super::*;
    use std::sync::{Arc, RwLock};

    fn client() -> GeminiClient {
        let mut client =
            GeminiClient::new("https://generativelanguage.googleapis.com", Some("key".to_owned()));
        client.core.model = Some("gemini-2.5-flash".to_owned());
        client
    }

    #[test]
    fn build_request_shapes_contents_and_system() {
        let mut client = client();
        client.set_system_prompt("be brief");
        client.core.push_user_message("hello");
        client.core.push_assistant_message("hi".to_owned());
        client.core.push_user_message("again");

        let (url, body, headers) = client.build_request(false).unwrap();
        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        // API key travels in the x-goog-api-key header, not Authorization.
        assert_eq!(
            header_pairs(&headers),
            vec![("x-goog-api-key".to_owned(), "key".to_owned())]
        );
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][0]["text"], "hello");
        // Assistant messages use the "model" role.
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["text"], "hi");
        assert_eq!(contents[2]["role"], "user");
        // The system prompt is lifted out of contents into systemInstruction.
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert!(body.get("tools").is_none());
        assert!(body.get("generationConfig").is_none());
    }

    #[test]
    fn build_request_maps_tools_and_thinking_budget() {
        let mut client = client();
        client.set_tools(vec![ToolSpec {
            name: "get_weather".to_owned(),
            description: "Look up weather".to_owned(),
            parameters: serde_json::json!({"type": "object"}),
        }]);
        client.set_reasoning_effort(Some(ReasoningEffort::Low));

        let (_, body, _) = client.build_request(true).unwrap();
        let declarations =
            &body["tools"][0]["functionDeclarations"].as_array().unwrap()[0];
        assert_eq!(declarations["name"], "get_weather");
        assert_eq!(declarations["parameters"]["type"], "object");
        let (url, _, _) = client.build_request(true).unwrap();
        assert!(url.ends_with(":streamGenerateContent?alt=sse"));
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            1024
        );
        client.set_reasoning_effort(Some(ReasoningEffort::Minimal));
        let (_, body, _) = client.build_request(false).unwrap();
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            0
        );
    }

    #[test]
    fn build_request_replays_function_call_and_response() {
        let mut client = client();
        client.core.push_assistant_message("checking".to_owned());
        // Replace the trailing message with a tool-calling assistant turn.
        let history = vec![
            ChatMessage::user("weather?"),
            ChatMessage::assistant_with_tool_calls(
                String::new(),
                vec![ToolCallData {
                    id: "get_weather".to_owned(),
                    name: "get_weather".to_owned(),
                    arguments: r#"{"city":"SF"}"#.to_owned(),
                }],
            ),
            ChatMessage::tool_result("get_weather", "sunny"),
        ];
        client.set_messages(history);

        let (_, body, _) = client.build_request(false).unwrap();
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        // The assistant turn replays the call (args back as an object).
        let call = &contents[1]["parts"][0]["functionCall"];
        assert_eq!(call["name"], "get_weather");
        assert_eq!(call["args"]["city"], "SF");
        // The tool result rides a "user" turn keyed by function name.
        let response = &contents[2]["parts"][0]["functionResponse"];
        assert_eq!(response["name"], "get_weather");
        assert_eq!(response["response"]["result"], "sunny");
    }

    #[test]
    fn build_request_requires_a_model() {
        let client = GeminiClient::new("https://generativelanguage.googleapis.com", None);
        assert!(matches!(
            client.build_request(false),
            Err(Error::InvalidConfig(_))
        ));
    }

    #[test]
    fn parse_response_extracts_text_and_function_calls() {
        let text = r#"{
            "candidates": [{
                "content": {"role": "model", "parts": [
                    {"text": "partial "},
                    {"text": "answer"},
                    {"functionCall": {"name": "get_weather", "args": {"city": "SF"}}}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
        }"#;
        let parsed = parse_response(text).unwrap();
        assert_eq!(parsed.content, "partial answer");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].name, "get_weather");
        // The id carries the function name (no ids on the Gemini wire).
        assert_eq!(parsed.tool_calls[0].id, "get_weather");
        assert_eq!(parsed.tool_calls[0].arguments, r#"{"city":"SF"}"#);
    }

    #[test]
    fn parse_response_reports_block_and_error() {
        let blocked = r#"{"promptFeedback": {"blockReason": "SAFETY"}}"#;
        assert!(matches!(
            parse_response(blocked),
            Err(Error::ProviderRejected(message)) if message.contains("SAFETY")
        ));
        let error = r#"{"error": {"code": 400, "message": "bad request", "status": "INVALID_ARGUMENT"}}"#;
        assert!(matches!(
            parse_response(error),
            Err(Error::ProviderRejected(message)) if message == "bad request"
        ));
    }

    #[test]
    fn sse_parser_accumulates_deltas_and_emits_whole_calls() {
        let stream = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hel\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"lo\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"f\",\"args\":{\"x\":1}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":7}}\n\n",
        );
        let mut buffer = stream.to_owned().into_bytes();
        let mut collected = String::new();
        let mut calls = None;
        let mut usage: Option<StreamUsage> = None;
        while let Some(event) = super::super::next_sse_event_bytes(&mut buffer) {
            match parse_sse_event(&event) {
                SseParsed {
                    action: SseAction::Content(text),
                    usage: None,
                } => collected.push_str(&text),
                SseParsed {
                    action: SseAction::ToolCalls(parsed_calls),
                    usage: parsed_usage,
                } => {
                    calls = Some(parsed_calls);
                    usage = parsed_usage;
                }
                SseParsed {
                    action: SseAction::Ignore,
                    usage: None,
                } => {}
                other => panic!("unexpected parse: {other:?}"),
            }
        }
        assert_eq!(collected, "Hello");
        let calls = calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "f");
        assert_eq!(calls[0].arguments, r#"{"x":1}"#);
        // Usage rides the chunk that carries the call.
        assert_eq!(usage.map(|u| u.prompt_tokens), Some(3));
        // The stream has no terminator event: EOF closes it.
        assert!(buffer.is_empty());
    }

    #[test]
    fn sse_parser_skips_thought_parts_and_error_chunks() {
        let thought = parse_sse_event(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"thinking\",\"thought\":true}]}}]}",
        );
        assert!(matches!(thought.action, SseAction::Ignore));

        let error = parse_sse_event(
            "data: {\"error\":{\"code\":429,\"message\":\"quota exceeded\",\"status\":\"RESOURCE_EXHAUSTED\"}}",
        );
        assert!(matches!(
            error.action,
            SseAction::Error(message) if message == "quota exceeded"
        ));
        assert_eq!(
            parse_sse_event("event: keep-alive").action,
            SseAction::Ignore
        );
    }

    #[tokio::test]
    async fn sse_stream_reassembles_events_and_logs_history() {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let mut response = crate::HttpResponse::new();
        response.http_code = 200;
        response.body = crate::HttpResponseBody::Stream(rx);
        let messages: MessageLog = Arc::new(RwLock::new(Vec::new()));
        let mut receiver = spawn_sse_stream(response, messages.clone(), parse_sse_event);

        // One event torn apart by network chunk boundaries.
        tx.send(br#"data: {"candidates":[{"content":{"parts":[{"te"#.to_vec())
            .await
            .unwrap();
        tx.send(b"xt\":\"Hel\"}]}}]}\n\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"lo\"}".to_vec())
            .await
            .unwrap();
        tx.send(b"]}}]}\n\n".to_vec()).await.unwrap();
        drop(tx);

        let mut collected = String::new();
        let mut chunks = Vec::new();
        while let Some(chunk) = receiver.recv().await {
            match chunk {
                StreamChunk::Content(content) => {
                    collected.push_str(&content);
                    chunks.push(StreamChunk::Content(content));
                }
                StreamChunk::Error(message) => panic!("unexpected error: {message}"),
                StreamChunk::ToolCalls(_) | StreamChunk::Usage(_) => {}
                StreamChunk::Done => {
                    chunks.push(StreamChunk::Done);
                    break;
                }
            }
        }
        assert_eq!(collected, "Hello");
        assert_eq!(chunks.last(), Some(&StreamChunk::Done));

        let history = messages.read().unwrap().clone();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, super::super::MessageRole::Assistant);
        assert_eq!(history[0].content, "Hello");
    }

    #[test]
    fn thinking_budget_maps_every_level() {
        assert_eq!(thinking_budget(ReasoningEffort::Minimal), 0);
        assert_eq!(thinking_budget(ReasoningEffort::Low), 1024);
        assert_eq!(thinking_budget(ReasoningEffort::Medium), 8192);
        assert_eq!(thinking_budget(ReasoningEffort::High), 24576);
        assert_eq!(thinking_budget(ReasoningEffort::XHigh), 24576);
        assert_eq!(thinking_budget(ReasoningEffort::Max), 24576);
    }

    #[test]
    fn serialize_deserialize_round_trip() {
        let mut client = client();
        client.set_system_prompt("be brief");
        client.core.push_user_message("hello");
        client.set_reasoning_effort(Some(ReasoningEffort::Medium));
        let json = client.serialize().unwrap();

        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["provider"], "gemini");
        assert_eq!(value["base_url"], "https://generativelanguage.googleapis.com");

        let restored = GeminiClient::deserialize(&json).unwrap();
        assert_eq!(restored.model(), Some("gemini-2.5-flash"));
        assert_eq!(restored.reasoning_effort(), Some(ReasoningEffort::Medium));
        assert_eq!(restored.messages(), client.messages());
        assert_eq!(restored.core.api_key.as_deref(), Some("key"));

        assert!(matches!(
            GeminiClient::deserialize(&json.replace("\"provider\":\"gemini\"", "\"provider\":\"ollama\"")),
            Err(Error::InvalidConfig(_))
        ));
    }
}
