//! WebRTC模块
//!
//! 提供 WebSocket 信令、SFU、PeerConnection 与媒体/DataChannel 转发支持。

pub mod client;
pub mod datachannel;
pub mod hub_bridge;
pub mod media;
pub mod peer;
pub mod room;
pub mod server;
pub mod signaling;
pub mod signaling_handler;
pub mod whip_whep;
pub mod whip_whep_client;

pub use client::*;
pub use datachannel::*;
pub use media::*;
pub use peer::*;
pub use room::*;
pub use server::*;
pub use signaling::*;
pub use signaling_handler::*;
pub use whip_whep::*;
pub use whip_whep_client::*;

use crate::PipeContext;
use std::sync::Arc;

/// WebRTC运行时配置
#[derive(Clone)]
pub struct WebRTCConfig {
    pub max_peers: u32,
    pub ice_servers: Vec<String>,
    pub ws_path: String,
}

impl Default for WebRTCConfig {
    fn default() -> Self {
        Self {
            max_peers: 100,
            ice_servers: vec!["stun:stun.l.google.com:19302".to_string()],
            ws_path: "/ws".to_string(),
        }
    }
}

/// WebRTC Builder(链式配置)
pub struct WebRTCBuilder<'a> {
    ctx: &'a mut PipeContext,
    config: WebRTCConfig,
}

impl<'a> WebRTCBuilder<'a> {
    /// 创建WebRTC Builder
    pub fn new(ctx: &'a mut PipeContext) -> Self {
        Self {
            ctx,
            config: WebRTCConfig::default(),
        }
    }

    /// 设置每房间最大人数
    pub fn max_peers(mut self, n: u32) -> Self {
        self.config.max_peers = n;
        self
    }

    /// 设置ICE服务器
    pub fn ice_servers(mut self, servers: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.config.ice_servers = servers.into_iter().map(|s| s.into()).collect();
        self
    }

    /// 设置WebSocket信令路径（默认 "/ws"，注册时归一化并写入管线项，
    /// 分发按管线项存储的路径精确匹配）
    pub fn ws_path(mut self, path: &str) -> Self {
        self.config.ws_path = path.to_string();
        self
    }

    /// 完成配置并注册到PipeContext：信令路径（[`WebRTCConfig::ws_path`]，
    /// 默认 "/ws"，可经 [`Self::ws_path`] 覆盖）与处理器一起塞进管线项，
    /// 挂载点即路径真源
    pub fn finish(self) {
        let ws_path = crate::utils::path::normalize_mount(&self.config.ws_path);
        let sfu = Arc::new(crate::webrtc::WebRTCSFU::new(self.config));
        let handler = Arc::new(crate::webrtc::WebRtcSignalingHandler::new(sfu));
        self.ctx.add_webrtc(ws_path, handler);
    }
}
