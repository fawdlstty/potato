//! 媒体流处理模块
//!
//! 自动处理RTP包的接收、解析和分发

use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};

/// 媒体类型
#[derive(Debug, Clone, PartialEq)]
pub enum MediaType {
    Video,
    Audio,
    Data,
}

/// 媒体流配置
#[derive(Debug, Clone)]
pub struct MediaStreamConfig {
    pub media_type: MediaType,
    pub buffer_size: usize,
    pub enable_retransmission: bool,
}

impl Default for MediaStreamConfig {
    fn default() -> Self {
        Self {
            media_type: MediaType::Video,
            buffer_size: 1000,
            enable_retransmission: true,
        }
    }
}

/// 媒体数据包
#[derive(Debug, Clone)]
pub struct MediaPacket {
    pub data: Vec<u8>,
    pub timestamp: u64,
    pub sequence: u32,
    pub is_keyframe: bool,
}

/// 媒体流管理器
pub struct MediaStreamManager {
    streams: Arc<RwLock<HashMap<String, mpsc::Sender<MediaPacket>>>>,
    receivers: Arc<RwLock<HashMap<String, mpsc::Receiver<MediaPacket>>>>,
}

impl MediaStreamManager {
    pub fn new() -> Self {
        Self {
            streams: Arc::new(RwLock::new(HashMap::new())),
            receivers: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 注册媒体流
    pub async fn register_stream(&self, stream_id: &str, config: MediaStreamConfig) -> Result<()> {
        let (tx, rx) = mpsc::channel(config.buffer_size);

        let mut streams = self.streams.write().await;
        streams.insert(stream_id.to_string(), tx);

        let mut receivers = self.receivers.write().await;
        receivers.insert(stream_id.to_string(), rx);

        Ok(())
    }

    /// 获取媒体流接收器
    pub async fn get_stream_receiver(
        &self,
        stream_id: &str,
    ) -> Option<mpsc::Receiver<MediaPacket>> {
        let mut receivers = self.receivers.write().await;
        receivers.remove(stream_id)
    }

    /// 移除媒体流
    pub async fn remove_stream(&self, stream_id: &str) -> Result<()> {
        let mut streams = self.streams.write().await;
        streams.remove(stream_id);

        let mut receivers = self.receivers.write().await;
        receivers.remove(stream_id);

        Ok(())
    }

    /// 分发媒体包
    pub(crate) async fn dispatch_rtp_packet(
        &self,
        stream_id: &str,
        packet: MediaPacket,
    ) -> Result<()> {
        let streams = self.streams.read().await;
        if let Some(tx) = streams.get(stream_id) {
            // 接收端已关闭时忽略发送错误
            let _ = tx.send(packet).await;
        }
        Ok(())
    }
}

impl Default for MediaStreamManager {
    fn default() -> Self {
        Self::new()
    }
}
