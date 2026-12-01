//! WebRTC信令模块
//!
//! 客户端信令使用 WebSocket 传输。

pub mod websocket;

use serde::{Deserialize, Serialize};

/// 信令方法枚举
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignalingMethod {
    // 房间管理
    JoinRoom,
    LeaveRoom,

    // WebRTC信令（Answer 仅作为服务端响应的方法名）
    Answer,
    IceCandidate,

    // 媒体控制
    Publish,
    Subscribe,
}

/// 信令消息结构(JSON-RPC 2.0格式)
///
/// 反序列化时按 `method` 显式分发解析 `params`：此前 params 用
/// `#[serde(untagged)]` 按声明序试解，首个变体只要求 room_id 字段
/// （未知字段被忽略），导致 join_room/ice_candidate 等消息全部被解析
/// 成首个变体、信令各分支永不可达。
#[derive(Serialize, Debug, Clone)]
pub struct SignalingMessage {
    pub jsonrpc: String,
    pub method: SignalingMethod,
    pub params: SignalingParams,
    pub id: Option<u64>,
}

/// 信令参数
///
/// 变体选择由 `SignalingMessage` 的反序列化按 `method` 完成；
/// 构造请求或解析响应时直接使用对应变体。
///
/// `untagged` 仅为序列化形态服务：线上 `params` 必须是裸参数对象
/// （而非 `{"JoinRoom":{...}}` 外部标签形态）。**禁止直接对本枚举做
/// 反序列化**——untagged 按声明序试解会复活变体遮蔽问题，解析必须
/// 经 `SignalingMessage` 的手动 `Deserialize` 按 `method` 分发。
#[derive(Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum SignalingParams {
    JoinRoom(JoinRoomParams),
    LeaveRoom(LeaveRoomParams),
    Answer(SdpParams),
    IceCandidate(IceCandidateParams),
    Publish(PublishParams),
    Subscribe(SubscribeParams),
}

/// 加入房间参数
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct JoinRoomParams {
    pub room_id: String,
    pub peer_id: String,
    // 服务器响应时添加的字段
    #[serde(default)]
    pub peers: Option<Vec<PeerInfoResponse>>,
}

/// Peer信息响应(用于JoinRoom响应)
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PeerInfoResponse {
    pub id: String,
    pub is_publishing: bool,
}

/// 离开房间参数
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LeaveRoomParams {
    pub room_id: String,
    pub peer_id: String,
}

/// SDP参数(Answer响应)
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SdpParams {
    pub room_id: String,
    pub peer_id: String,
    pub sdp: String,
}

/// ICE候选参数
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct IceCandidateParams {
    pub room_id: String,
    pub peer_id: String,
    pub candidate: String,
    pub sdp_mid: String,
    pub sdp_mline_index: u16,
}

/// 推流参数
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PublishParams {
    pub room_id: String,
    pub peer_id: String,
    pub sdp: String,
}

/// 订阅参数
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubscribeParams {
    pub room_id: String,
    pub publisher_id: String,
    pub subscriber_id: String,
    pub sdp: Option<String>, // 添加SDP字段，用于携带Offer
    #[serde(rename = "type")]
    pub sdp_type: Option<String>, // "offer" 或 "answer"
}

impl<'de> Deserialize<'de> for SignalingMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawMessage {
            jsonrpc: String,
            method: SignalingMethod,
            #[serde(default)]
            params: serde_json::Value,
            id: Option<u64>,
        }

        let raw = RawMessage::deserialize(deserializer)?;
        macro_rules! parse_params {
            ($variant:ident) => {{
                SignalingParams::$variant(
                    serde_json::from_value(raw.params).map_err(serde::de::Error::custom)?,
                )
            }};
        }
        let params = match raw.method {
            SignalingMethod::JoinRoom => parse_params!(JoinRoom),
            SignalingMethod::LeaveRoom => parse_params!(LeaveRoom),
            SignalingMethod::Answer => parse_params!(Answer),
            SignalingMethod::IceCandidate => parse_params!(IceCandidate),
            SignalingMethod::Publish => parse_params!(Publish),
            SignalingMethod::Subscribe => parse_params!(Subscribe),
        };
        Ok(Self {
            jsonrpc: raw.jsonrpc,
            method: raw.method,
            params,
            id: raw.id,
        })
    }
}

impl SignalingMessage {
    /// 创建请求消息
    pub fn request(method: SignalingMethod, params: SignalingParams, id: u64) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            method,
            params,
            id: Some(id),
        }
    }

    /// 创建通知消息(无需响应)
    pub fn notification(method: SignalingMethod, params: SignalingParams) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            method,
            params,
            id: None,
        }
    }
}
