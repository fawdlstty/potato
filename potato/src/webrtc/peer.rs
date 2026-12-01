//! Peer连接管理模块
//!
//! 管理单个Peer的WebRTC连接状态

use std::sync::Arc;
use webrtc::peer_connection::PeerConnection;

/// Peer连接
pub struct Peer {
    pub peer_id: String,
    pub room_id: String,
    pub peer_connection: Arc<dyn PeerConnection>,
    pub publishing: bool,
    pub subscribing: Vec<String>, // 订阅的peer_id列表
}

impl Peer {
    /// 创建新Peer
    pub fn new(peer_id: &str, room_id: &str, pc: Arc<dyn PeerConnection>) -> Self {
        Self {
            peer_id: peer_id.to_string(),
            room_id: room_id.to_string(),
            peer_connection: pc,
            publishing: false,
            subscribing: Vec::new(),
        }
    }

    /// 设置为推流状态
    pub fn set_publishing(&mut self, publishing: bool) {
        self.publishing = publishing;
    }

    /// 添加订阅
    pub fn add_subscription(&mut self, publisher_id: String) {
        if !self.subscribing.contains(&publisher_id) {
            self.subscribing.push(publisher_id);
        }
    }
}
