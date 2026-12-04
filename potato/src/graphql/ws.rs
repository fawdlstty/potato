//! graphql-transport-ws 订阅协议（RFC 草案 latest 语义对齐）：
//! `connection_init`→`connection_ack`、`ping`/`pong`、
//! `subscribe`→`next`（逐帧推 `Result<(data, errors)>`）/`error`/`complete`、
//! 客户端 `complete` 取消订阅、`connection_close`/Close 帧收尾。
//!
//! Stream 字段即订阅源；非 Stream 字段的 subscribe 走单结果执行（一次
//! `next` + `complete`）。协议细节与 graphql-transport-ws 草案 latest 对齐。

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use super::executor;
use super::{GraphqlError, GraphqlObject, WsHandler};
use crate::{HttpRequest, Websocket, WsFrame};

/// WS 升级接管后的协议循环。返回即连接结束（升级后连接讲 WS 协议，
/// 不再回 HTTP 响应）。
pub(crate) async fn serve<T: GraphqlObject>(
    req: &mut HttpRequest,
    handler: WsHandler<T>,
) -> anyhow::Result<()> {
    let mut ws = req.upgrade_websocket().await?;
    let mut subs: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut inited = false;
    let mut closed = false;
    while !closed {
        let frame = match ws.recv().await {
            Ok(f) => f,
            Err(_) => break,
        };
        let text = match frame {
            WsFrame::Text(text) => text,
            WsFrame::Binary(_) => {
                let _ = ws.send_close_with_code(4400, "binary messages are not supported").await;
                break;
            }
            WsFrame::Close(_) => break,
        };
        let msg: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                let _ = ws
                    .send_close_with_code(4400, "invalid JSON message")
                    .await;
                break;
            }
        };
        let mtype = msg.get("type").and_then(Value::as_str).unwrap_or("");
        match mtype {
            "connection_init" => {
                // 规范：重复 connection_init 必须 4429 关闭
                if inited {
                    let _ = ws
                        .send_close_with_code(4429, "Too many initialisation requests")
                        .await;
                    break;
                }
                inited = true;
                if ws
                    .send_text(&json!({"type": "connection_ack"}).to_string())
                    .await
                    .is_err()
                {
                    break;
                }
            }
            "ping" => {
                let _ = ws.send_text(&json!({"type": "pong"}).to_string()).await;
            }
            "pong" => {}
            "complete" => {
                if let Some(id) = msg.get("id").and_then(Value::as_str) {
                    if let Some(h) = subs.remove(id) {
                        h.abort();
                    }
                }
            }
            "connection_close" => {
                closed = true;
            }
            "subscribe" => {
                // 规范：connection_ack 前执行操作必须 4401 关闭
                if !inited {
                    let _ = ws.send_close_with_code(4401, "Unauthorized").await;
                    break;
                }
                let id = msg
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if id.is_empty() {
                    let _ = ws.send_close_with_code(4400, "subscribe requires an id").await;
                    break;
                }
                // 规范：重复的活动订阅 id 必须 4409 关闭（旧行为静默覆盖，
                // 旧泵任务泄漏失管）
                if subs.contains_key(&id) {
                    let _ = ws
                        .send_close_with_code(4409, "Subscriber already exists")
                        .await;
                    break;
                }
                let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
                let query = payload
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let vars = payload.get("variables").cloned().unwrap_or(Value::Null);
                let opname = payload
                    .get("operationName")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let Some(query) = query else {
                    let _ = ws
                        .send_close_with_code(4400, "subscribe payload requires query")
                        .await;
                    break;
                };
                let vars = match vars {
                    Value::Null => Map::new(),
                    Value::Object(m) => m,
                    _ => {
                        send_error(&mut ws, &id, vec![GraphqlError::new(
                            "variables must be a JSON object",
                        )])
                        .await;
                        continue;
                    }
                };
                let parsed = match executor::prepare(&query, vars, opname.as_deref()) {
                    Ok(p) => p,
                    Err(errs) => {
                        send_error(&mut ws, &id, errs).await;
                        continue;
                    }
                };
                // mutation 不走 WS 通道（主通道 HTTP POST）；在 handler 调用前
                // 拒绝，handler 副作用零触发
                if parsed.op_kind == super::GraphqlOperation::Mutation {
                    send_error(
                        &mut ws,
                        &id,
                        vec![super::GraphqlError::new(
                            "mutations are served over the HTTP channel",
                        )],
                    )
                    .await;
                    continue;
                }
                // 发送侧 fork：pump 任务只写不读，与主循环读侧互不干扰
                let ws2 = ws.fork();
                let root = match (handler)(parsed.clone()).await {
                    Ok(r) => r,
                    Err(errs) => {
                        send_error(&mut ws, &id, errs).await;
                        continue;
                    }
                };
                let ctx = root.ctx_opt().cloned().unwrap_or_else(|| parsed.context());
                let mut picked: Option<(String, super::ExecStream)> = None;
                for entry in parsed.root_sel.iter() {
                    if entry.name.starts_with("__") {
                        continue;
                    }
                    if let Some(stream) =
                        root.value
                            .subscription_stream(&entry.name, entry, &ctx)
                    {
                        picked = Some((entry.output_key().to_owned(), stream));
                        break;
                    }
                }
                let Some((key, stream)) = picked else {
                    // 非 Stream 字段的 subscribe：单结果执行一次 next + complete
                    let (data, errs) = super::execute_gql(&parsed, &root).await;
                    let mut envelope = Map::new();
                    envelope.insert("data".into(), data);
                    if !errs.is_empty() {
                        envelope.insert(
                            "errors".into(),
                            Value::Array(errs.iter().map(GraphqlError::to_json).collect()),
                        );
                    }
                    if ws
                        .send_text(
                            &json!({"type": "next", "id": id, "payload": Value::Object(envelope)})
                                .to_string(),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if ws
                        .send_text(&json!({"type": "complete", "id": id}).to_string())
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                };
                let handle = tokio::spawn(pump(ws2, id.clone(), key, stream));
                subs.insert(id, handle);
            }
            _ => {
                let _ = ws.send_close_with_code(4400, "unknown message type").await;
                break;
            }
        }
    }
    for (_, h) in subs.drain() {
        h.abort();
    }
    let _ = ws.send_close().await;
    Ok(())
}

/// 订阅泵：逐项渲染为 `next` 帧直至流结束（`complete`）或出错（`error`）。
async fn pump(mut ws: Websocket, id: String, key: String, mut stream: super::ExecStream) {
    loop {
        let item = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await;
        match item {
            Some(Ok((value, errs))) => {
                let mut data = Map::new();
                data.insert(key.clone(), value);
                let mut envelope = Map::new();
                envelope.insert("data".into(), Value::Object(data));
                if !errs.is_empty() {
                    envelope.insert(
                        "errors".into(),
                        Value::Array(errs.iter().map(GraphqlError::to_json).collect()),
                    );
                }
                if ws
                    .send_text(
                        &json!({"type": "next", "id": id, "payload": Value::Object(envelope)})
                            .to_string(),
                    )
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Some(Err(e)) => {
                // 规范：error 事件后操作即终结，不再发 complete
                send_error(&mut ws, &id, vec![e]).await;
                return;
            }
            None => {
                let _ = ws.send_text(&json!({"type": "complete", "id": id}).to_string()).await;
                return;
            }
        }
    }
}

async fn send_error(ws: &mut Websocket, id: &str, errs: Vec<GraphqlError>) {
    let payload: Vec<Value> = errs.iter().map(GraphqlError::to_json).collect();
    let _ = ws
        .send_text(
            &json!({"type": "error", "id": id, "payload": payload}).to_string(),
        )
        .await;
}
