//! WebSocket信令实现
//!
//! 复用potato现有的WebSocket实现,提供实时双向通信

use crate::webrtc::signaling::{SignalingMessage, SignalingMethod, SignalingParams};
use crate::Websocket;
use crate::WsFrame;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};

/// WebSocket信令传输
pub struct WebSocketSignaling {
    ws: Arc<Mutex<Websocket>>,
    request_id: Arc<Mutex<u64>>,
    pending_requests: Arc<Mutex<HashMap<u64, oneshot::Sender<SignalingMessage>>>>,
}

impl WebSocketSignaling {
    /// 连接到WebSocket信令服务器
    pub async fn connect(url: &str) -> Result<Self> {
        let ws = Websocket::connect(url, vec![]).await?;
        let pending_requests = Arc::new(Mutex::new(HashMap::new()));
        let ws = Arc::new(Mutex::new(ws));
        tokio::spawn(dispatch(ws.clone(), pending_requests.clone()));
        Ok(Self {
            ws,
            request_id: Arc::new(Mutex::new(0)),
            pending_requests,
        })
    }

    /// 发送信令消息
    pub async fn send(&self, msg: SignalingMessage) -> Result<()> {
        let json = serde_json::to_string(&msg)?;
        let mut ws = self.ws.lock().await;
        ws.send_text(&json).await?;
        Ok(())
    }

    /// 发送请求并等待响应
    pub async fn request(
        &self,
        method: SignalingMethod,
        params: SignalingParams,
    ) -> Result<SignalingMessage> {
        const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

        let id = {
            let mut id_guard = self.request_id.lock().await;
            *id_guard += 1;
            *id_guard
        };

        let (response_tx, response_rx) = oneshot::channel();
        self.pending_requests.lock().await.insert(id, response_tx);

        let request = SignalingMessage::request(method, params, id);
        let send_result = self.send(request).await;
        if let Err(e) = send_result {
            self.pending_requests.lock().await.remove(&id);
            return Err(e);
        }
        // 带超时等待，响应永不到达时清理 pending 条目，避免泄漏
        let response = match tokio::time::timeout(REQUEST_TIMEOUT, response_rx).await {
            Ok(result) => result?,
            Err(_) => {
                self.pending_requests.lock().await.remove(&id);
                anyhow::bail!("signaling request {id} timed out");
            }
        };
        Ok(response)
    }
}

async fn dispatch(
    ws: Arc<Mutex<Websocket>>,
    pending_requests: Arc<Mutex<HashMap<u64, oneshot::Sender<SignalingMessage>>>>,
) -> Result<()> {
    loop {
        let frame = {
            let mut ws = ws.lock().await;
            ws.recv().await
        };
        match frame? {
            WsFrame::Binary(_) => continue,
            // Close 帧：服务端关闭信令连接，结束消费循环
            WsFrame::Close(_) => return Ok(()),
            WsFrame::Text(text) => {
                let msg: SignalingMessage = serde_json::from_str(&text)?;
                let Some(id) = msg.id else {
                    // 服务端主动推送的通知消息当前无消费方，忽略
                    continue;
                };
                if let Some(tx) = pending_requests.lock().await.remove(&id) {
                    let _ = tx.send(msg);
                }
            }
        }
    }
}
