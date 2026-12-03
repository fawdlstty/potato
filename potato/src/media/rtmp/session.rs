//! RTMP 服务端连接会话：同步协议核 + 显式事件队列（sans-io）。
//!
//! 设计：[`RtmpSession::handle_bytes`] 喂网络字节 → 产出响应字节（编码进
//! 内部 out 缓冲，[`RtmpSession::take_output`] 取出写出）与
//! [`SessionEvent`] 业务事件；async 业务效果（hub publish/subscribe 等）
//! 由调用方（[`super::server`]）执行后经 respond_* / publish_tag /
//! play_packet 回喂。协议核不依赖 tokio，可纯同步单测。
//!
//! 命令路由（RTMP spec §7 + Adobe/SRS 兼容口径）：
//! - `connect` → 自动回 WindowAckSize + SetPeerBandwidth(2500000, dynamic)
//!   + StreamBegin(0) + `_result`（fmsVer/capabilities，结论码
//!     `NetConnection.Connect.Success`）；拒绝经
//!     `respond_connect_result(tid, false)` 回 `_error` 消息；
//! - `createStream` → 流 id 自增分配（从 1 起），`respond_create_stream_result`
//!   回 `_result`；
//! - `publish` / `play` → 事件抛调用方裁决，获准后 respond_publish_status
//!   （NetStream.Publish.Start）/ respond_play_status（NetStream.Play.Reset
//!   与 .Start 两条 onStatus）+ `|RtmpSampleAccess`；拒绝回 Reject/BadName
//!   码 + close；
//! - `releaseStream` / `FCPublish` / `FCUnpublish` → 自动回 `_result`
//!   （FFmpeg/OBS 在 publish 前发送，等不等应答皆可，回应答更兼容）；
//! - `deleteStream` → 事件抛调用方下线发布者；其余命令静默忽略。
//!
//! 流路径解析：publish/play 流名含 '/' 直接用（剥 `?query` 入 url_params）；
//! 不含 '/' 视为 connect.app + "/" + 流名。url_params = tcUrl query 与流
//! 名 query 合并（流名优先），供 hub 鉴权钩子使用。
//!
//! chunk size 口径：握手完成后宣告本端出向 chunk size（4096）与窗口
//! （2500000）；收到对端 Set Chunk Size 时解码器即刻切换入向切片，同时
//! 镜像切换本端出向并回告同值——对端随后即可按小切片解析我方输出。

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;

use super::amf0::{self, AmfCommand, AmfError};
use super::chunk::{
    ChunkDecoder, ChunkEncoder, ChunkError, RtmpMessage, MSG_ACK, MSG_AUDIO, MSG_COMMAND_AMF0,
    MSG_COMMAND_AMF3, MSG_DATA_AMF0, MSG_DATA_AMF3, MSG_SET_CHUNK_SIZE, MSG_SET_PEER_BANDWIDTH,
    MSG_USER_CONTROL, MSG_VIDEO, MSG_WINDOW_ACK_SIZE, USER_CONTROL_PING_REQUEST,
};
use super::handshake::{HandshakeError, HandshakeEvent, ServerHandshake};
use crate::media::flv::{FlvTag, flv_tag_to_packet, packet_to_flv_tag, subscriber_tags};
use crate::media::{Codec, MediaHub, MediaPacket, MediaRequest, TrackInfo};

/// 我方出向 chunk size（握手完成后向对端宣告）
pub const SESSION_CHUNK_SIZE: u32 = 4096;
/// Ack 窗口 / Set Peer Bandwidth 值（字节；SRS 常用口径）
pub const OUT_WINDOW: u32 = 2_500_000;
/// 默认对端宣告 chunk size 上限（超限断连）
pub const DEFAULT_MAX_CHUNK_SIZE: u32 = 4096;
/// 默认单条消息长度上限（超限断连）
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// _result 响应里的 fmsVer 字段（SRS 兼容形态）
const FMS_VER: &str = "FMS/3,5,7,7009";

// FLV tag 字节口径常量——与 crate::media::flv 私有常量逐值对齐
// （flv.rs 不导出，此处按其 demux 逻辑同值镜像，勿单方面改动）
/// FLV tag 类型：音频
const TAG_AUDIO: u8 = 8;
/// FLV tag 类型：视频
const TAG_VIDEO: u8 = 9;
/// FLV tag 类型：script（onMetaData）
const TAG_SCRIPT: u8 = 18;
/// 经典 video tag CodecID：7 = AVC（H.264）
const CODEC_ID_AVC: u8 = 7;
/// 经典 audio tag SoundFormat：10 = AAC
const SOUND_FORMAT_AAC: u8 = 10;
/// PacketType 0 = 序列头（codec 配置记录）
const PACKET_TYPE_SEQ_START: u8 = 0;
/// PacketType 1 = 帧数据（H264 族带 SI24 CompositionTime）
const PACKET_TYPE_CODED_FRAMES: u8 = 1;
/// PacketType 2 = 序列结束
const PACKET_TYPE_SEQ_END: u8 = 2;
/// PacketType 3 = CodedFramesX（无 SI24）
const PACKET_TYPE_CODED_FRAMES_X: u8 = 3;
/// Enhanced-RTMP 首字节标志位（bit7 = ExVideoTagHeader）
const EX_HEADER_FLAG: u8 = 0x80;
/// Enhanced-RTMP FourCC：HEVC / AV1 / Opus（与 flv.rs 同值）
const FOURCC_HEVC: [u8; 4] = *b"hvc1";
const FOURCC_AV1: [u8; 4] = *b"av01";
const FOURCC_OPUS: [u8; 4] = *b"Opus";

/// 会话事件：协议核解析出、需要调用方 async 处理的业务效果
#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// 握手完成（响应字节已进 out；server 无需处理，测试/观测用）
    HandshakeDone,
    /// connect 命令（调用方裁决后 respond_connect_result）
    Connect {
        app: String,
        tc_url: Option<String>,
        transaction_id: f64,
    },
    /// createStream 命令（stream_id 已由协议核分配，调用方原样回给
    /// respond_create_stream_result）
    CreateStream {
        transaction_id: f64,
        stream_id: u32,
    },
    /// publish 命令（path/url_params 已解析：tcUrl query 与流名 query 合并；
    /// 调用方 hub.publish 裁决后 respond_publish_status + bind_stream）
    Publish {
        stream_name: String,
        path: String,
        url_params: HashMap<String, String>,
        transaction_id: f64,
        /// 命令所在 chunk 的消息流 id（bind_stream 用）
        stream_id: u32,
    },
    /// play 命令（解析规则同 Publish；调用方 hub.subscribe 裁决后
    /// bind_stream + respond_play_status + send_rtmp_sample_access）
    Play {
        stream_name: String,
        path: String,
        url_params: HashMap<String, String>,
        transaction_id: f64,
        stream_id: u32,
    },
    /// 音/视频数据消息（RTMP 消息体即 FLV tag body；调用方在 Publisher
    /// 就位后经 publish_tag 回喂入 hub）
    MediaData { tag: FlvTag },
    /// deleteStream 命令（调用方下线发布者 / 停订阅泵）
    DeleteStream { stream_id: u32 },
    /// 对端 Acknowledgement（累计已读字节数；本实现不做发送侧流控，
    /// 仅观测用）
    PeerBytesRead { total: u64 },
    /// 协议核要求断连（带原因；调用方应停止读泵并关闭连接）
    CloseConnection(String),
}

/// publish_tag 产出：序列头事件携带提取出的 codec 配置字节（调用方
/// add_track 注册轨道），帧数据事件携带 hub 包
#[derive(Clone, Debug)]
pub enum PublishOutcome {
    /// 一帧媒体数据（已入 hub 口径：视频 Annex B / AAC 裸帧 / Opus 裸包）
    Packet(MediaPacket),
    /// 视频序列头（avcC / hvcC / av1C body，与对应 [`Codec`]）
    VideoSequenceHeader(Vec<u8>, Codec),
    /// 音频序列头（ASC / OpusHead，与对应 [`Codec`]）
    AudioSequenceHeader(Vec<u8>, Codec),
    /// 无需处理（script tag / 序列结束 EOS）
    Ignored,
}

/// 会话层错误（任何 Err 语义 = 断连，不做流内恢复）
#[derive(Clone, Debug, PartialEq)]
pub enum SessionError {
    /// 握手失败（版本非法等）
    Handshake(String),
    /// chunk 层解析失败
    Chunk(ChunkError),
    /// AMF 层解析失败
    Amf(AmfError),
    /// 状态违例（帧先于序列头、closed 后喂入等）
    State(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Handshake(why) => write!(f, "rtmp session handshake: {why}"),
            SessionError::Chunk(e) => write!(f, "rtmp session chunk: {e}"),
            SessionError::Amf(e) => write!(f, "rtmp session amf: {e}"),
            SessionError::State(why) => write!(f, "rtmp session state: {why}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<HandshakeError> for SessionError {
    fn from(e: HandshakeError) -> Self {
        SessionError::Handshake(e.to_string())
    }
}

impl From<ChunkError> for SessionError {
    fn from(e: ChunkError) -> Self {
        SessionError::Chunk(e)
    }
}

impl From<AmfError> for SessionError {
    fn from(e: AmfError) -> Self {
        SessionError::Amf(e)
    }
}

/// 一条 RTMP 连接的服务端会话。协议核状态（握手状态机、chunk 编解码器、
/// 连接级事务、流绑定）在结构体内；async I/O 由调用方泵驱动。
pub struct RtmpSession {
    handshake: ServerHandshake,
    decoder: ChunkDecoder,
    encoder: ChunkEncoder,
    /// 已编码待写出的响应字节
    out: Vec<u8>,
    closed: bool,
    close_reason: Option<String>,
    /// connect 命令解析出的 app / tcUrl（publish/play 路径解析用）
    app: Option<String>,
    tc_url: Option<String>,
    /// createStream 流 id 分配器（从 1 起）
    next_stream_id: u32,
    /// bind_stream 绑定的会话流 id（publish/play 共用，后绑覆盖）
    media_stream_id: Option<u32>,
    /// play 侧已发过序列头的 track_id 集（每轨只发一次）
    sent_seq_headers: HashSet<u32>,
    /// 对端宣告的窗口大小（仅记录；发送侧流控 TODO）
    peer_ack_window: Option<u32>,
    remote_addr: Option<SocketAddr>,
    hub: MediaHub,
}

impl RtmpSession {
    /// 构造会话（默认限制：chunk 4096 / 消息 16MB）
    pub fn new(remote_addr: Option<SocketAddr>, hub: MediaHub) -> Self {
        Self::with_limits(
            remote_addr,
            hub,
            DEFAULT_MAX_CHUNK_SIZE,
            DEFAULT_MAX_MESSAGE_SIZE,
        )
    }

    /// 构造会话（显式限制；max_chunk_size = 允许对端宣告的 chunk size
    /// 上限，max_message_size = 单条消息长度上限）
    pub fn with_limits(
        remote_addr: Option<SocketAddr>,
        hub: MediaHub,
        max_chunk_size: u32,
        max_message_size: usize,
    ) -> Self {
        Self {
            handshake: ServerHandshake::new(),
            decoder: ChunkDecoder::new(max_chunk_size, max_message_size),
            encoder: ChunkEncoder::new(SESSION_CHUNK_SIZE),
            out: Vec::new(),
            closed: false,
            close_reason: None,
            app: None,
            tc_url: None,
            next_stream_id: 1,
            media_stream_id: None,
            sent_seq_headers: HashSet::new(),
            peer_ack_window: None,
            remote_addr,
            hub,
        }
    }

    /// 对端地址（透传给 hub 鉴权上下文）
    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote_addr
    }

    /// 会话持有的 hub 引用（调用方 async 裁决用）
    pub fn hub(&self) -> &MediaHub {
        &self.hub
    }

    /// 会话是否已关闭（close 后 handle_bytes 恒 Err）
    pub fn closed(&self) -> bool {
        self.closed
    }

    /// 关闭原因（close 时记录）
    pub fn close_reason(&self) -> Option<&str> {
        self.close_reason.as_deref()
    }

    /// 喂入网络字节 → 协议动作（编码进 out）+ 业务事件（含 CloseConnection
    /// 时调用方应断连）。解析错误一律 Err（调用方断连）。
    pub fn handle_bytes(&mut self, data: &[u8]) -> Result<Vec<SessionEvent>, SessionError> {
        if self.closed {
            return Err(SessionError::State("session closed".to_string()));
        }
        let mut events = Vec::new();
        if !self.handshake.done() {
            for ev in self.handshake.feed(data)? {
                match ev {
                    HandshakeEvent::Response(bytes) => self.out.extend_from_slice(&bytes),
                    HandshakeEvent::Completed => {
                        // 握手完成即宣告本端参数（先于一切业务响应到达对端）
                        self.send_message(RtmpMessage::set_chunk_size(SESSION_CHUNK_SIZE));
                        self.send_message(RtmpMessage::window_ack_size(OUT_WINDOW));
                        events.push(SessionEvent::HandshakeDone);
                        let rest = self.handshake.take_remainder();
                        if !rest.is_empty() {
                            self.handle_chunk_data(&rest, &mut events)?;
                        }
                    }
                }
            }
        } else {
            self.handle_chunk_data(data, &mut events)?;
        }
        Ok(events)
    }

    /// 取出已编码的响应字节（内部缓冲清空）
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// chunk 数据段处理：解码 → Ack 轮询 → 逐消息路由
    fn handle_chunk_data(
        &mut self,
        data: &[u8],
        events: &mut Vec<SessionEvent>,
    ) -> Result<(), SessionError> {
        let messages = self.decoder.feed(data)?;
        if let Some(total) = self.decoder.take_ack_if_due(OUT_WINDOW) {
            self.send_message(RtmpMessage::acknowledgement(total));
        }
        for msg in messages {
            self.handle_message(msg, events)?;
        }
        Ok(())
    }

    /// 单消息路由（协议控制就地处理；命令/媒体转事件）
    fn handle_message(
        &mut self,
        msg: RtmpMessage,
        events: &mut Vec<SessionEvent>,
    ) -> Result<(), SessionError> {
        match msg.type_id {
            MSG_SET_CHUNK_SIZE => {
                // 镜像口径：对端宣告切片 → 本端出向同尺寸切换 + 回告
                let size = u32::from_be_bytes(
                    msg.payload[..4].try_into().expect("decoder validated 4B"),
                );
                self.encoder.set_chunk_size(size);
                self.send_message(RtmpMessage::set_chunk_size(size));
            }
            MSG_ACK => {
                let total = u32::from_be_bytes(
                    msg.payload[..4].try_into().expect("decoder validated 4B"),
                );
                events.push(SessionEvent::PeerBytesRead {
                    total: u64::from(total),
                });
            }
            MSG_USER_CONTROL => {
                if msg.payload.len() < 6 {
                    return Err(SessionError::State("user control payload < 6 bytes".to_string()));
                }
                let event_type = u16::from_be_bytes([msg.payload[0], msg.payload[1]]);
                let data = u32::from_be_bytes([
                    msg.payload[2],
                    msg.payload[3],
                    msg.payload[4],
                    msg.payload[5],
                ]);
                if event_type == USER_CONTROL_PING_REQUEST {
                    // PingRequest 自动回 PingResponse（spec §5.4.4 兼容口径）
                    self.send_message(RtmpMessage::user_control_pong(data));
                }
                // 其余 user control 事件（StreamIsRecorded 等）无需处理
            }
            MSG_WINDOW_ACK_SIZE => {
                if msg.payload.len() >= 4 {
                    self.peer_ack_window = Some(u32::from_be_bytes(
                        msg.payload[..4].try_into().expect("checked len"),
                    ));
                }
            }
            MSG_SET_PEER_BANDWIDTH => {
                // 对端设置带宽窗口 → 按 spec 礼节回 WindowAckSize（部分
                // 客户端等待该消息才开始推流）
                self.send_message(RtmpMessage::window_ack_size(OUT_WINDOW));
            }
            MSG_AUDIO | MSG_VIDEO => {
                // RTMP 音/视频消息体 = FLV tag body（flv.rs 口径）
                events.push(SessionEvent::MediaData {
                    tag: FlvTag {
                        tag_type: if msg.type_id == MSG_AUDIO { TAG_AUDIO } else { TAG_VIDEO },
                        timestamp_ms: msg.timestamp_ms,
                        body: msg.payload,
                    },
                });
            }
            MSG_DATA_AMF0 | MSG_DATA_AMF3 => {
                // onMetaData 等数据消息：hub 无元数据通道，不入媒体流
                //（FLV 播放侧序列头随 subscriber_tags 下发，元数据丢弃）
            }
            MSG_COMMAND_AMF0 | MSG_COMMAND_AMF3 => {
                let cmd = amf0::decode_command_message(msg.type_id, &msg.payload)?;
                self.route_command(cmd, msg.stream_id, events)?;
            }
            _ => {
                // 其余消息类型（共享对象 19 等）忽略
            }
        }
        Ok(())
    }

    /// 命令路由（spec §7 命令集；未知命令静默忽略）
    fn route_command(
        &mut self,
        cmd: AmfCommand,
        stream_id: u32,
        events: &mut Vec<SessionEvent>,
    ) -> Result<(), SessionError> {
        match cmd.name.as_str() {
            "connect" => {
                let props = cmd.values.first().and_then(|v| v.clone().get_object_properties());
                let Some(props) = props else {
                    return Err(SessionError::State(
                        "connect command object missing".to_string(),
                    ));
                };
                // app 为必选参数（缺失即协议违例，断连）
                let Some(app) = props.get("app").and_then(|v| v.clone().get_string()) else {
                    return Err(SessionError::State("connect missing app".to_string()));
                };
                let tc_url = props
                    .get("tcUrl")
                    .and_then(|v| v.clone().get_string());
                self.app = Some(app.clone());
                self.tc_url = tc_url.clone();
                events.push(SessionEvent::Connect {
                    app,
                    tc_url,
                    transaction_id: cmd.transaction_id,
                });
            }
            "createStream" => {
                let stream_id = self.next_stream_id;
                self.next_stream_id += 1;
                events.push(SessionEvent::CreateStream {
                    transaction_id: cmd.transaction_id,
                    stream_id,
                });
            }
            "publish" | "play" => {
                // 参数形态：[命令对象(常为 null), 流名, 类型(可选)]
                let Some(name) = cmd.values.get(1).and_then(|v| v.clone().get_string()) else {
                    return Err(SessionError::State(format!(
                        "{} missing stream name",
                        cmd.name
                    )));
                };
                let path = self.resolve_stream_path(&name);
                let url_params = self.collect_url_params(&name);
                events.push(if cmd.name == "publish" {
                    SessionEvent::Publish {
                        stream_name: name,
                        path,
                        url_params,
                        transaction_id: cmd.transaction_id,
                        stream_id,
                    }
                } else {
                    SessionEvent::Play {
                        stream_name: name,
                        path,
                        url_params,
                        transaction_id: cmd.transaction_id,
                        stream_id,
                    }
                });
            }
            "deleteStream" => {
                let deleted = cmd
                    .values
                    .get(1)
                    .and_then(|v| v.clone().get_number())
                    .map(|n| n as u32)
                    .unwrap_or(stream_id);
                events.push(SessionEvent::DeleteStream { stream_id: deleted });
            }
            "releaseStream" | "FCPublish" | "FCUnpublish" => {
                // FFmpeg/OBS 在 publish 前发送；回 `_result`（null）兼容
                let payload = amf0::encode_command(
                    "_result",
                    cmd.transaction_id,
                    &[rml_amf0::Amf0Value::Null],
                );
                self.send_raw(MSG_COMMAND_AMF0, 0, 0, payload);
            }
            _ => {}
        }
        Ok(())
    }

    /// publish/play 流名 → hub path：含 '/' 直接用；否则 app + "/" + 流名
    fn resolve_stream_path(&self, name: &str) -> String {
        let bare = strip_query(name);
        if bare.contains('/') {
            bare.to_string()
        } else {
            format!("{}/{}", self.app.as_deref().unwrap_or(""), bare)
        }
    }

    /// url_params 收集：tcUrl query 与流名 query 合并（流名优先）
    fn collect_url_params(&self, name: &str) -> HashMap<String, String> {
        let mut params = HashMap::new();
        if let Some(tc_url) = &self.tc_url {
            if let Some((_, query)) = tc_url.split_once('?') {
                for (k, v) in MediaRequest::parse_query(query) {
                    params.insert(k, v);
                }
            }
        }
        if let Some((_, query)) = name.split_once('?') {
            for (k, v) in MediaRequest::parse_query(query) {
                params.insert(k, v);
            }
        }
        params
    }

    // ============================================================
    // 回喂接口（调用方 async 裁决后调用；编码进 out）
    // ============================================================

    /// connect 裁决回喂：ok = true 回 SRS 兼容形态 `_result`（前置
    /// WindowAckSize + SetPeerBandwidth + StreamBegin(0)）；false 回 `_error`。
    pub fn respond_connect_result(&mut self, transaction_id: f64, ok: bool) {
        self.send_message(RtmpMessage::window_ack_size(OUT_WINDOW));
        self.send_message(RtmpMessage::set_peer_bandwidth(OUT_WINDOW, 2));
        self.send_message(RtmpMessage::user_control_stream_begin(0));
        let mut props = HashMap::new();
        if ok {
            props.insert(
                "level".to_string(),
                rml_amf0::Amf0Value::Utf8String("status".to_string()),
            );
            props.insert(
                "code".to_string(),
                rml_amf0::Amf0Value::Utf8String("NetConnection.Connect.Success".to_string()),
            );
            props.insert(
                "description".to_string(),
                rml_amf0::Amf0Value::Utf8String("Connection succeeded.".to_string()),
            );
            props.insert(
                "objectEncoding".to_string(),
                rml_amf0::Amf0Value::Number(0.0),
            );
            let mut caps = HashMap::new();
            caps.insert(
                "fmsVer".to_string(),
                rml_amf0::Amf0Value::Utf8String(FMS_VER.to_string()),
            );
            caps.insert("capabilities".to_string(), rml_amf0::Amf0Value::Number(31.0));
            let payload = amf0::encode_command(
                "_result",
                transaction_id,
                &[
                    rml_amf0::Amf0Value::Object(caps),
                    rml_amf0::Amf0Value::Object(props),
                ],
            );
            self.send_raw(MSG_COMMAND_AMF0, 0, 0, payload);
        } else {
            props.insert(
                "level".to_string(),
                rml_amf0::Amf0Value::Utf8String("error".to_string()),
            );
            props.insert(
                "code".to_string(),
                rml_amf0::Amf0Value::Utf8String("NetConnection.Connect.Rejected".to_string()),
            );
            props.insert(
                "description".to_string(),
                rml_amf0::Amf0Value::Utf8String("Connection rejected.".to_string()),
            );
            let payload = amf0::encode_command(
                "_error",
                transaction_id,
                &[rml_amf0::Amf0Value::Object(props)],
            );
            self.send_raw(MSG_COMMAND_AMF0, 0, 0, payload);
        }
    }

    /// createStream 回喂：`_result` [tid, null, stream_id]
    pub fn respond_create_stream_result(&mut self, transaction_id: f64, stream_id: u32) {
        let payload = amf0::encode_command(
            "_result",
            transaction_id,
            &[
                rml_amf0::Amf0Value::Null,
                rml_amf0::Amf0Value::Number(f64::from(stream_id)),
            ],
        );
        self.send_raw(MSG_COMMAND_AMF0, 0, 0, payload);
    }

    /// publish 裁决回喂：onStatus（code 如 NetStream.Publish.Start /
    /// NetStream.Publish.Rejected）
    pub fn respond_publish_status(&mut self, transaction_id: f64, code: &str, description: &str) {
        self.send_on_status(transaction_id, code, description);
    }

    /// play 裁决回喂：onStatus（code 如 NetStream.Play.Reset / .Start /
    /// NetStream.Play.Rejected）
    pub fn respond_play_status(&mut self, transaction_id: f64, code: &str, description: &str) {
        self.send_on_status(transaction_id, code, description);
    }

    /// 建会话流（publish/play 获准后调用）：StreamBegin user control +
    /// 流 id 绑定（play 侧序列头集合复位，重播场景重发）
    pub fn bind_stream(&mut self, stream_id: u32) {
        self.send_message(RtmpMessage::user_control_stream_begin(stream_id));
        self.media_stream_id = Some(stream_id);
        self.sent_seq_headers.clear();
    }

    /// |RtmpSampleAccess 数据消息（play 获准后随 onStatus 下发）
    pub fn send_rtmp_sample_access(&mut self) {
        let payload = amf0::encode_data(&[
            rml_amf0::Amf0Value::Utf8String("|RtmpSampleAccess".to_string()),
            rml_amf0::Amf0Value::Boolean(true),
            rml_amf0::Amf0Value::Boolean(true),
        ])
        .expect("sample access values are serializable by construction");
        let sid = self.media_stream_id.unwrap_or(0);
        self.send_raw(MSG_DATA_AMF0, 0, sid, payload);
    }

    /// 发布侧回喂：FLV tag（MediaData 事件的 tag）→ 序列头提取 codec 配置
    /// / 帧数据经 flv_tag_to_packet 入 hub。`tracks` 为调用方维护的已注册
    /// 轨道表（add_track 后追加）；帧 tag 先于序列头（轨道未注册）→ Err。
    ///
    /// 序列头偏移与 flv.rs demux 口径对齐：AVC 序列头 = `0x17 0x00` +
    /// SI24 cts + avcC（body[5..]）；AAC 序列头 = `0xAF 0x00` + ASC
    /// （body[2..]）；Enhanced 序列头 = flag+PacketType0 + FourCC + 配置
    /// （body[5..]）。
    pub fn publish_tag(
        &mut self,
        tag: &FlvTag,
        tracks: &[TrackInfo],
    ) -> Result<PublishOutcome, SessionError> {
        match tag.tag_type {
            TAG_SCRIPT => Ok(PublishOutcome::Ignored),
            TAG_VIDEO => self.publish_video_tag(tag, tracks),
            TAG_AUDIO => self.publish_audio_tag(tag, tracks),
            other => Err(SessionError::State(format!("unknown media tag type {other}"))),
        }
    }

    /// video tag 发布侧处理（首字节 bit7 = Enhanced-RTMP，否则经典形态）
    fn publish_video_tag(
        &mut self,
        tag: &FlvTag,
        tracks: &[TrackInfo],
    ) -> Result<PublishOutcome, SessionError> {
        let Some(&b0) = tag.body.first() else {
            return Err(SessionError::State("empty video tag body".to_string()));
        };
        if b0 & EX_HEADER_FLAG != 0 {
            // Enhanced-RTMP v1：[flag|FrameType:3|PacketType:4][FourCC:4][..]
            if tag.body.len() < 5 {
                return Err(SessionError::State("enhanced video tag truncated".to_string()));
            }
            let packet_type = b0 & 0x0F;
            let codec = match &tag.body[1..5] {
                f if f == FOURCC_HEVC => Codec::H265,
                f if f == FOURCC_AV1 => Codec::Av1,
                f if f == FOURCC_OPUS => Codec::Opus,
                other => {
                    return Err(SessionError::State(format!(
                        "unknown enhanced video FourCC {}",
                        String::from_utf8_lossy(other)
                    )));
                }
            };
            match packet_type {
                PACKET_TYPE_SEQ_START => {
                    Ok(PublishOutcome::VideoSequenceHeader(tag.body[5..].to_vec(), codec))
                }
                PACKET_TYPE_SEQ_END => Ok(PublishOutcome::Ignored),
                PACKET_TYPE_CODED_FRAMES | PACKET_TYPE_CODED_FRAMES_X => {
                    Ok(PublishOutcome::Packet(self.demux_frame(tag, tracks, codec)?))
                }
                other => Err(SessionError::State(format!(
                    "unsupported enhanced video packet type {other}"
                ))),
            }
        } else {
            // 经典 video tag：仅支持 AVC（CodecID 7，flv.rs 同口径）
            if b0 & 0x0F != CODEC_ID_AVC {
                return Err(SessionError::State(format!(
                    "unsupported classic video codec id {} (only AVC=7)",
                    b0 & 0x0F
                )));
            }
            let Some(&packet_type) = tag.body.get(1) else {
                return Err(SessionError::State("AVC tag missing AVCPacketType".to_string()));
            };
            match packet_type {
                PACKET_TYPE_SEQ_START => {
                    if tag.body.len() < 5 {
                        return Err(SessionError::State("AVC sequence header truncated".to_string()));
                    }
                    Ok(PublishOutcome::VideoSequenceHeader(
                        tag.body[5..].to_vec(),
                        Codec::H264,
                    ))
                }
                PACKET_TYPE_SEQ_END => Ok(PublishOutcome::Ignored),
                PACKET_TYPE_CODED_FRAMES => {
                    if tag.body.len() < 5 {
                        return Err(SessionError::State("AVC CodedFrames truncated".to_string()));
                    }
                    Ok(PublishOutcome::Packet(
                        self.demux_frame(tag, tracks, Codec::H264)?,
                    ))
                }
                other => Err(SessionError::State(format!(
                    "unknown AVCPacketType {other}"
                ))),
            }
        }
    }

    /// audio tag 发布侧处理（SoundFormat 10 = AAC，flv.rs 同口径）
    fn publish_audio_tag(
        &mut self,
        tag: &FlvTag,
        tracks: &[TrackInfo],
    ) -> Result<PublishOutcome, SessionError> {
        let Some(&b0) = tag.body.first() else {
            return Err(SessionError::State("empty audio tag body".to_string()));
        };
        if b0 >> 4 != SOUND_FORMAT_AAC {
            return Err(SessionError::State(format!(
                "unsupported audio SoundFormat {} (only AAC=10)",
                b0 >> 4
            )));
        }
        let Some(&packet_type) = tag.body.get(1) else {
            return Err(SessionError::State("AAC tag missing AACPacketType".to_string()));
        };
        match packet_type {
            PACKET_TYPE_SEQ_START => Ok(PublishOutcome::AudioSequenceHeader(
                tag.body[2..].to_vec(),
                Codec::Aac,
            )),
            PACKET_TYPE_SEQ_END => Ok(PublishOutcome::Ignored),
            PACKET_TYPE_CODED_FRAMES => Ok(PublishOutcome::Packet(
                self.demux_frame(tag, tracks, Codec::Aac)?,
            )),
            other => Err(SessionError::State(format!("unknown AACPacketType {other}"))),
        }
    }

    /// 帧 tag → hub 包（经 flv_tag_to_packet；轨道未注册即违例断连）
    fn demux_frame(
        &mut self,
        tag: &FlvTag,
        tracks: &[TrackInfo],
        codec: Codec,
    ) -> Result<MediaPacket, SessionError> {
        let kind = codec.kind();
        let Some(track) = tracks.iter().find(|t| t.codec == codec && t.kind == kind) else {
            return Err(SessionError::State(format!(
                "media frame for codec {codec:?} before sequence header (track not registered)"
            )));
        };
        match flv_tag_to_packet(track.track_id, tag) {
            Ok(Some(packet)) => Ok(packet),
            Ok(None) => Err(SessionError::State(
                "frame tag demuxed to none (inconsistent tag shape)".to_string(),
            )),
            Err(e) => Err(SessionError::State(format!("flv demux failed: {e}"))),
        }
    }

    /// 播放侧回喂：一包 → FLV tag → chunk 编码进 out。轨道首次发包前先
    /// 发 subscriber_tags 序列头（每轨一次）。`tracks` 为订阅快照；快照
    /// 外新轨的包静默跳过（不打断流）；序列头构造失败（不支持 codec /
    /// 空 config）同口径跳过该轨。
    pub fn play_packet(
        &mut self,
        packet: &MediaPacket,
        tracks: &[TrackInfo],
    ) -> Result<(), SessionError> {
        let Some(track) = tracks.iter().find(|t| t.track_id == packet.track_id) else {
            return Ok(());
        };
        if !self.sent_seq_headers.contains(&packet.track_id) {
            // 先标记再构造：失败（MP3 等）只跳过该轨，不逐包重试
            self.sent_seq_headers.insert(packet.track_id);
            match subscriber_tags(track) {
                Ok(tags) => {
                    for tag in tags {
                        self.send_tag_message(&tag);
                    }
                }
                Err(_) => return Ok(()),
            }
        }
        let tag = packet_to_flv_tag(track, packet)
            .map_err(|e| SessionError::State(format!("flv mux failed: {e}")))?;
        self.send_tag_message(&tag);
        Ok(())
    }

    /// 流结束通知（发布者下线时调用）：StreamEof user control
    pub fn send_stream_eof(&mut self) {
        let sid = self.media_stream_id.unwrap_or(0);
        self.send_message(RtmpMessage::user_control_stream_eof(sid));
    }

    /// 关闭会话（记录原因；已编码待写出的响应保留在 out——调用方取出发送
    /// 后再断 TCP）
    pub fn close(&mut self, reason: &str) {
        self.closed = true;
        self.close_reason = Some(reason.to_string());
    }

    // ============================================================
    // 内部：编码 helpers
    // ============================================================

    /// onStatus 命令消息（流 id = 绑定流；level 由 code 推断）
    fn send_on_status(&mut self, transaction_id: f64, code: &str, description: &str) {
        let level = if code.contains("Reject")
            || code.contains("BadName")
            || code.contains("Failed")
            || code.contains("Error")
        {
            "error"
        } else {
            "status"
        };
        let mut props = HashMap::new();
        props.insert(
            "level".to_string(),
            rml_amf0::Amf0Value::Utf8String(level.to_string()),
        );
        props.insert(
            "code".to_string(),
            rml_amf0::Amf0Value::Utf8String(code.to_string()),
        );
        props.insert(
            "description".to_string(),
            rml_amf0::Amf0Value::Utf8String(description.to_string()),
        );
        let payload = amf0::encode_command(
            "onStatus",
            transaction_id,
            &[
                rml_amf0::Amf0Value::Null,
                rml_amf0::Amf0Value::Object(props),
            ],
        );
        let sid = self.media_stream_id.unwrap_or(0);
        self.send_raw(MSG_COMMAND_AMF0, 0, sid, payload);
    }

    /// FLV tag → RTMP 消息（type 8/9、绑定流 id、tag 毫秒透传；csid 由
    /// 编码器按类型自动派发 6/7）
    fn send_tag_message(&mut self, tag: &FlvTag) {
        let type_id = if tag.tag_type == TAG_AUDIO { MSG_AUDIO } else { MSG_VIDEO };
        let sid = self.media_stream_id.unwrap_or(0);
        self.send_raw(type_id, tag.timestamp_ms, sid, tag.body.clone());
    }

    /// 编码一条消息进 out
    fn send_message(&mut self, msg: RtmpMessage) {
        self.encoder.encode(&msg, &mut self.out);
    }

    /// 显式参数构造消息并编码进 out（csid 由编码器按 type 派发）
    fn send_raw(&mut self, type_id: u8, ts: u32, sid: u32, payload: Vec<u8>) {
        self.send_message(RtmpMessage {
            type_id,
            stream_id: sid,
            timestamp_ms: ts,
            payload,
        });
    }
}

/// 剥 URL query（`?` 后段）
fn strip_query(s: &str) -> &str {
    s.split_once('?').map_or(s, |(bare, _)| bare)
}

// ============================================================
// 单测：协议核纯同步验证（handshake → connect → createStream →
// publish/play → 媒体回喂 → chunk size 镜像）
// ============================================================
// ============================================================
// 单测：协议核纯同步验证（handshake → connect → createStream →
// publish/play → 媒体回喂 → chunk size 镜像）
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::TrackKind;
    use crate::media::packet::build_avcc;
    use rml_amf0::Amf0Value;

    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    /// 测试裝置：会话 + 模拟客户端侧持久 chunk 解码器。解码器必须持久——
    /// 服务端输出的 fmt1/2/3 增量头依赖 per-csid 历史，真实客户端从连接
    /// 首字节起持续解码，测试同口径。
    struct Harness {
        session: RtmpSession,
        dec: ChunkDecoder,
    }

    impl Harness {
        /// 构造已完成握手（S0S1S2 已断言、参数宣告已验证）的裝置
        fn new() -> Self {
            let mut session = RtmpSession::new(None, MediaHub::new());
            let c1 = [0u8; 1536];
            let mut hs_bytes = vec![3u8];
            hs_bytes.extend_from_slice(&c1);
            let events = session.handle_bytes(&hs_bytes).expect("handshake c0c1");
            assert!(events.is_empty(), "S0S1S2 响应字节直接进 out");
            let out = session.take_output();
            assert_eq!(out.len(), 3073, "S0S1S2 响应字节");
            let _ = session.handle_bytes(&c1).expect("handshake c2");
            let mut dec = ChunkDecoder::new(4096, 1 << 24);
            let out = session.take_output();
            assert!(out.len() >= 24, "握手完成后宣告 SetChunkSize + WindowAckSize");
            let msgs = dec.feed(&out).expect("decode announce");
            assert!(msgs.iter().any(|m| m.type_id == MSG_SET_CHUNK_SIZE
                && m.payload == 4096u32.to_be_bytes()));
            assert!(msgs.iter().any(|m| m.type_id == MSG_WINDOW_ACK_SIZE
                && m.payload == 2_500_000u32.to_be_bytes()));
            Self { session, dec }
        }

        /// 喂入一条 AMF0 命令消息，返回协议核产出的事件
        fn feed_command(
            &mut self,
            name: &str,
            tid: f64,
            args: &[Amf0Value],
            sid: u32,
        ) -> Vec<SessionEvent> {
            let payload = amf0::encode_command(name, tid, args);
            let msg = RtmpMessage {
                type_id: MSG_COMMAND_AMF0,
                stream_id: sid,
                timestamp_ms: 0,
                payload,
            };
            let mut enc = ChunkEncoder::new(128);
            let mut bytes = Vec::new();
            enc.encode(&msg, &mut bytes);
            self.session.handle_bytes(&bytes).expect("feed command")
        }

        /// 喂入任意消息（客户端编码 → 会话协议核）
        fn feed_message(&mut self, msg: &RtmpMessage) -> Vec<SessionEvent> {
            let mut enc = ChunkEncoder::new(128);
            let mut bytes = Vec::new();
            enc.encode(msg, &mut bytes);
            self.session.handle_bytes(&bytes).expect("feed message")
        }

        /// 取出会话输出并用持久解码器还原为消息序列
        fn decode_out(&mut self) -> Vec<RtmpMessage> {
            let out = self.session.take_output();
            self.dec.feed(&out).expect("decode session output")
        }

        /// 找到首条 AMF0 命令消息并解码
        fn first_command(&mut self) -> AmfCommand {
            let msgs = self.decode_out();
            let cmd_msg = msgs
                .iter()
                .find(|m| m.type_id == MSG_COMMAND_AMF0)
                .expect("command message in output");
            amf0::decode_command(&cmd_msg.payload).expect("decode command")
        }

        /// 经 connect 命令建立会话（Connect 事件断言 + _result 已回）
        fn connect(&mut self, app: &str, tc_url: &str) {
            let mut props = HashMap::new();
            props.insert("app".to_string(), Amf0Value::Utf8String(app.to_string()));
            props.insert("tcUrl".to_string(), Amf0Value::Utf8String(tc_url.to_string()));
            let events = self.feed_command("connect", 1.0, &[Amf0Value::Object(props)], 0);
            assert_eq!(events.len(), 1);
            let SessionEvent::Connect { app: got_app, tc_url: got_url, transaction_id } = &events[0]
            else {
                panic!("expected Connect event");
            };
            assert_eq!(got_app, app);
            assert_eq!(got_url.as_deref(), Some(tc_url));
            assert_eq!(*transaction_id, 1.0);
            self.session.respond_connect_result(1.0, true);
            // _result 形态断言（协议前置消息 + Success code 同批输出）
            let msgs = self.decode_out();
            assert!(msgs.iter().any(|m| m.type_id == MSG_WINDOW_ACK_SIZE
                && m.payload == 2_500_000u32.to_be_bytes()));
            assert!(msgs.iter().any(|m| m.type_id == MSG_SET_PEER_BANDWIDTH
                && m.payload[4] == 2
                && m.payload[..4] == 2_500_000u32.to_be_bytes()));
            assert!(msgs.iter().any(|m| m.type_id == MSG_USER_CONTROL && m.payload == [0, 0, 0, 0, 0, 0]));
            let cmd = msgs
                .iter()
                .find(|m| m.type_id == MSG_COMMAND_AMF0)
                .map(|m| amf0::decode_command(&m.payload).expect("decode _result"))
                .expect("connect _result in output batch");
            assert_eq!(cmd.name, "_result");
            assert_eq!(cmd.transaction_id, 1.0);
            let caps = cmd.values[0].clone().get_object_properties().expect("caps");
            assert_eq!(
                caps.get("fmsVer").and_then(|v| v.clone().get_string()),
                Some(FMS_VER.to_string())
            );
            let status = cmd.values[1].clone().get_object_properties().expect("status");
            assert_eq!(
                status.get("code").and_then(|v| v.clone().get_string()),
                Some("NetConnection.Connect.Success".to_string())
            );
            assert_eq!(
                status.get("objectEncoding").and_then(|v| v.clone().get_number()),
                Some(0.0)
            );
        }
    }

    #[test]
    fn connect_flow_events_and_result_shape() {
        let mut h = Harness::new();
        h.connect("live", "rtmp://h/live?token=t");
        // 拒绝形态：_error + NetConnection.Connect.Rejected
        h.session.respond_connect_result(2.0, false);
        let cmd = h.first_command();
        assert_eq!(cmd.name, "_error");
        assert_eq!(cmd.transaction_id, 2.0);
        let status = cmd.values[0].clone().get_object_properties().expect("status");
        assert_eq!(
            status.get("code").and_then(|v| v.clone().get_string()),
            Some("NetConnection.Connect.Rejected".to_string())
        );
    }

    #[test]
    fn create_stream_and_publish_path_resolution() {
        let mut h = Harness::new();
        h.connect("live", "rtmp://127.0.0.1/live");
        // createStream：协议核分配流 id 从 1 起；_result [tid, null, sid]
        let events = h.feed_command("createStream", 2.0, &[Amf0Value::Null], 0);
        let SessionEvent::CreateStream { transaction_id, stream_id } = &events[0] else {
            panic!("expected CreateStream");
        };
        assert_eq!(*transaction_id, 2.0);
        assert_eq!(*stream_id, 1);
        h.session.respond_create_stream_result(2.0, 1);
        let msgs = h.decode_out();
        let cmd = amf0::decode_command(
            &msgs.iter().find(|m| m.type_id == MSG_COMMAND_AMF0).expect("result").payload,
        )
        .expect("decode");
        assert_eq!(cmd.values, vec![Amf0Value::Null, Amf0Value::Number(1.0)]);
        // publish：流名无 '/' → app 前缀；query 并入 url_params
        let events = h.feed_command(
            "publish",
            3.0,
            &[Amf0Value::Null, Amf0Value::Utf8String("s1?token=abc".to_string())],
            1,
        );
        let SessionEvent::Publish { stream_name, path, url_params, transaction_id, stream_id } =
            &events[0]
        else {
            panic!("expected Publish");
        };
        assert_eq!(stream_name, "s1?token=abc");
        assert_eq!(path, "live/s1");
        assert_eq!(url_params.get("token").map(String::as_str), Some("abc"));
        assert_eq!(*transaction_id, 3.0);
        assert_eq!(*stream_id, 1, "publish 命令所在 chunk 消息流 id");
        // 流名含 '/'：直接用（query 剥离）
        let events = h.feed_command(
            "publish",
            4.0,
            &[Amf0Value::Null, Amf0Value::Utf8String("other/stream".to_string())],
            1,
        );
        let SessionEvent::Publish { path, .. } = &events[0] else {
            panic!("expected Publish");
        };
        assert_eq!(path, "other/stream");
        // tcUrl query 与流名 query 合并（流名优先）
        let mut h2 = Harness::new();
        let mut props = HashMap::new();
        props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
        props.insert(
            "tcUrl".to_string(),
            Amf0Value::Utf8String("rtmp://h/live?token=from_tc&src=tc".to_string()),
        );
        let events = h2.feed_command("connect", 1.0, &[Amf0Value::Object(props)], 0);
        let SessionEvent::Connect { .. } = &events[0] else {
            panic!("expected Connect");
        };
        let events = h2.feed_command(
            "publish",
            2.0,
            &[Amf0Value::Null, Amf0Value::Utf8String("s1?token=from_stream".to_string())],
            1,
        );
        let SessionEvent::Publish { url_params, path, .. } = &events[0] else {
            panic!("expected Publish");
        };
        assert_eq!(path, "live/s1");
        assert_eq!(url_params.get("token").map(String::as_str), Some("from_stream"), "流名优先");
        assert_eq!(url_params.get("src").map(String::as_str), Some("tc"), "tcUrl query 并入");
        // onStatus 形态（含 level/code；先 bind_stream 再回喂）
        h.session.bind_stream(1);
        h.session.respond_publish_status(0.0, "NetStream.Publish.Start", "");
        let msgs = h.decode_out();
        assert!(
            msgs.iter()
                .any(|m| m.type_id == MSG_USER_CONTROL && m.payload == [0, 0, 0, 0, 0, 1]),
            "StreamBegin(1)"
        );
        let status = msgs
            .iter()
            .find(|m| m.type_id == MSG_COMMAND_AMF0)
            .expect("onStatus");
        let cmd = amf0::decode_command(&status.payload).expect("decode onStatus");
        assert_eq!(cmd.name, "onStatus");
        let props = cmd.values[1].clone().get_object_properties().expect("props");
        assert_eq!(
            props.get("code").and_then(|v| v.clone().get_string()),
            Some("NetStream.Publish.Start".to_string())
        );
        assert_eq!(
            props.get("level").and_then(|v| v.clone().get_string()),
            Some("status".to_string())
        );
    }

    #[test]
    fn publish_tag_extracts_sequence_headers_and_frames() {
        let mut h = Harness::new();
        let avcc = build_avcc(SPS, PPS);
        // AVC 视频序列头：0x17 0x00 + SI24 0 + avcC → VideoSequenceHeader
        let mut body = vec![0x17, 0x00, 0, 0, 0];
        body.extend_from_slice(&avcc);
        let tag = FlvTag { tag_type: TAG_VIDEO, timestamp_ms: 0, body };
        let tracks: Vec<TrackInfo> = Vec::new();
        let outcome = h.session.publish_tag(&tag, &tracks).expect("video seq");
        let PublishOutcome::VideoSequenceHeader(config, codec) = outcome else {
            panic!("expected VideoSequenceHeader");
        };
        assert_eq!(config, avcc);
        assert_eq!(codec, Codec::H264);
        // 注册轨道后帧 tag → Packet（Annex B，长度前缀已还原起始码）
        let tracks = vec![TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: avcc.clone(),
        }];
        let mut prefixed = 7u32.to_be_bytes().to_vec();
        prefixed.extend_from_slice(&[0x65, 1, 2, 3, 4, 5, 6]);
        let tag = FlvTag {
            tag_type: TAG_VIDEO,
            timestamp_ms: 33,
            body: [[0x27u8, 0x01, 0, 0, 0].as_slice(), prefixed.as_slice()].concat(),
        };
        let outcome = h.session.publish_tag(&tag, &tracks).expect("video frame");
        let PublishOutcome::Packet(packet) = outcome else {
            panic!("expected Packet");
        };
        assert_eq!(packet.track_id, 1);
        assert_eq!(packet.timestamp_ms, 33);
        assert!(!packet.keyframe);
        let mut expect_payload = vec![0, 0, 0, 1];
        expect_payload.extend_from_slice(&[0x65, 1, 2, 3, 4, 5, 6]);
        assert_eq!(packet.payload, expect_payload);
        // AAC 序列头：0xAF 0x00 + ASC → AudioSequenceHeader
        let asc = [0x12u8, 0x10];
        let tag = FlvTag {
            tag_type: TAG_AUDIO,
            timestamp_ms: 0,
            body: vec![0xAF, 0x00, asc[0], asc[1]],
        };
        let outcome = h.session.publish_tag(&tag, &tracks).expect("audio seq");
        let PublishOutcome::AudioSequenceHeader(config, codec) = outcome else {
            panic!("expected AudioSequenceHeader");
        };
        assert_eq!(config, asc.to_vec());
        assert_eq!(codec, Codec::Aac);
        // Enhanced-RTMP H265 序列头：0x90 + hvc1 + hvcC → VideoSequenceHeader
        let hvcc = vec![1u8, 2, 3, 4];
        let mut body = vec![0x90, b'h', b'v', b'c', b'1'];
        body.extend_from_slice(&hvcc);
        let tag = FlvTag { tag_type: TAG_VIDEO, timestamp_ms: 0, body };
        let outcome = h.session.publish_tag(&tag, &tracks).expect("hevc seq");
        let PublishOutcome::VideoSequenceHeader(config, codec) = outcome else {
            panic!("expected hevc VideoSequenceHeader");
        };
        assert_eq!(config, hvcc);
        assert_eq!(codec, Codec::H265);
        // script tag / EOS → Ignored；帧先于轨道 → Err
        let script = FlvTag { tag_type: TAG_SCRIPT, timestamp_ms: 0, body: b"onMetaData".to_vec() };
        assert!(matches!(
            h.session.publish_tag(&script, &tracks).expect("script"),
            PublishOutcome::Ignored
        ));
        let eos = FlvTag { tag_type: TAG_VIDEO, timestamp_ms: 0, body: vec![0x17, 0x02] };
        assert!(matches!(
            h.session.publish_tag(&eos, &tracks).expect("eos"),
            PublishOutcome::Ignored
        ));
        let bogus = FlvTag {
            tag_type: TAG_VIDEO,
            timestamp_ms: 0,
            body: vec![0x17, 0x01, 0, 0, 0, 0, 0, 0, 4, 0xAA, 0xBB, 0xCC, 0xDD],
        };
        assert!(h.session.publish_tag(&bogus, &Vec::new()).is_err(), "轨道未注册");
        // 未知 SoundFormat → Err（flv.rs 同口径）
        let mp3 = FlvTag { tag_type: TAG_AUDIO, timestamp_ms: 0, body: vec![0x2F, 0x01] };
        assert!(h.session.publish_tag(&mp3, &tracks).is_err());
    }

    #[test]
    fn play_packet_sends_seq_header_then_frame() {
        let mut h = Harness::new();
        h.session.bind_stream(1);
        let avcc = build_avcc(SPS, PPS);
        let tracks = vec![TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: avcc.clone(),
        }];
        let packet = MediaPacket {
            track_id: 1,
            timestamp_ms: 100,
            keyframe: true,
            payload: vec![0, 0, 0, 1, 0x65, 0xAA],
        };
        h.session.play_packet(&packet, &tracks).expect("play packet");
        let msgs = h.decode_out();
        // StreamBegin + 序列头 + 帧
        let media: Vec<_> = msgs.iter().filter(|m| m.type_id == MSG_VIDEO).collect();
        assert_eq!(media.len(), 2, "序列头 + 帧两条视频消息");
        assert_eq!(media[0].timestamp_ms, 0, "序列头时间戳恒 0");
        assert_eq!(media[0].stream_id, 1);
        assert_eq!(media[0].payload[..2], [0x17, 0x00], "AVC 序列头形态");
        assert_eq!(&media[0].payload[5..], &avcc[..]);
        assert_eq!(media[1].timestamp_ms, 100);
        assert_eq!(media[1].payload[0], 0x17, "关键帧 0x17");
        assert_eq!(media[1].payload[1], 0x01, "CodedFrames");
        // 第二包：序列头不再重复
        let packet2 = MediaPacket {
            track_id: 1,
            timestamp_ms: 133,
            keyframe: false,
            payload: vec![0, 0, 0, 1, 0x41, 0xCC],
        };
        h.session.play_packet(&packet2, &tracks).expect("play packet 2");
        let msgs = h.decode_out();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp_ms, 133);
        // 快照外轨道：静默跳过
        let orphan = MediaPacket { track_id: 99, timestamp_ms: 0, keyframe: false, payload: vec![1] };
        h.session.play_packet(&orphan, &tracks).expect("orphan skipped");
        assert!(h.decode_out().is_empty());
    }

    #[test]
    fn set_chunk_size_mirror_and_slicing() {
        let mut h = Harness::new();
        // 对端宣告 512：镜像回告 + 出向切换
        let events = h.feed_message(&RtmpMessage::set_chunk_size(512));
        assert!(events.is_empty());
        let msgs = h.decode_out();
        assert!(
            msgs.iter()
                .any(|m| m.type_id == MSG_SET_CHUNK_SIZE && m.payload == 512u32.to_be_bytes()),
            "镜像回告 SetChunkSize(512)"
        );
        // 之后的大消息按 512 切片：持久解码器（in=512 已协商）可完整还原
        let big = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 1,
            timestamp_ms: 0,
            payload: vec![0x77; 5000],
        };
        h.session.send_message(big.clone());
        let out = h.session.take_output();
        let msgs = h.dec.feed(&out).expect("decode mirrored output");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].payload, vec![0x77; 5000]);
    }

    #[test]
    fn play_flow_responses_and_sample_access() {
        let mut h = Harness::new();
        h.session.bind_stream(1);
        h.session.respond_play_status(0.0, "NetStream.Play.Reset", "");
        h.session.respond_play_status(0.0, "NetStream.Play.Start", "");
        h.session.send_rtmp_sample_access();
        let msgs = h.decode_out();
        // StreamBegin + 两条 onStatus + |RtmpSampleAccess
        let statuses: Vec<_> = msgs
            .iter()
            .filter(|m| m.type_id == MSG_COMMAND_AMF0)
            .collect();
        assert_eq!(statuses.len(), 2);
        let first = amf0::decode_command(&statuses[0].payload).expect("reset");
        assert_eq!(first.name, "onStatus");
        let props = first.values[1].clone().get_object_properties().expect("props");
        assert_eq!(
            props.get("code").and_then(|v| v.clone().get_string()),
            Some("NetStream.Play.Reset".to_string())
        );
        let access = msgs
            .iter()
            .find(|m| m.type_id == MSG_DATA_AMF0)
            .expect("sample access");
        let values = amf0::decode_data(&access.payload).expect("decode data");
        assert_eq!(
            values[0].clone().get_string(),
            Some("|RtmpSampleAccess".to_string())
        );
        assert_eq!(values[1].clone().get_boolean(), Some(true));
        // 拒绝码 level 推断为 error
        h.session.respond_play_status(0.0, "NetStream.Play.Rejected", "bad auth");
        let msgs = h.decode_out();
        let cmd = amf0::decode_command(
            &msgs.iter().find(|m| m.type_id == MSG_COMMAND_AMF0).expect("rej").payload,
        )
        .expect("decode");
        let props = cmd.values[1].clone().get_object_properties().expect("props");
        assert_eq!(
            props.get("level").and_then(|v| v.clone().get_string()),
            Some("error".to_string())
        );
    }

    #[test]
    fn ping_request_auto_pong_and_peer_bytes_read() {
        let mut h = Harness::new();
        let events = h.feed_message(&RtmpMessage::user_control_ping(42));
        assert!(events.is_empty(), "Ping 就地处理");
        let msgs = h.decode_out();
        assert!(
            msgs.iter()
                .any(|m| m.type_id == MSG_USER_CONTROL && m.payload == [0, 7, 0, 0, 0, 42]),
            "自动回 PingResponse(42)"
        );
        // 对端 Ack → PeerBytesRead 事件
        let events = h.feed_message(&RtmpMessage::acknowledgement(999));
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], SessionEvent::PeerBytesRead { total } if *total == 999),
            "对端 Ack → PeerBytesRead 事件"
        );
    }

    #[test]
    fn release_stream_and_fc_publish_auto_result() {
        let mut h = Harness::new();
        let events = h.feed_command("releaseStream", 2.0, &[Amf0Value::Null], 0);
        assert!(events.is_empty(), "兼容命令不抛事件");
        let events = h.feed_command(
            "FCPublish",
            3.0,
            &[Amf0Value::Null, Amf0Value::Utf8String("s".to_string())],
            0,
        );
        assert!(events.is_empty());
        let msgs = h.decode_out();
        let results: Vec<_> = msgs.iter().filter(|m| m.type_id == MSG_COMMAND_AMF0).collect();
        assert_eq!(results.len(), 2, "两个 _result");
        let cmd = amf0::decode_command(&results[0].payload).expect("decode");
        assert_eq!((cmd.name.as_str(), cmd.transaction_id), ("_result", 2.0));
        assert_eq!(cmd.values, vec![Amf0Value::Null]);
        let cmd = amf0::decode_command(&results[1].payload).expect("decode");
        assert_eq!((cmd.name.as_str(), cmd.transaction_id), ("_result", 3.0));
    }

    #[test]
    fn close_marks_session_and_rejects_input() {
        let mut h = Harness::new();
        assert!(!h.session.closed());
        h.session.close("publish rejected");
        assert!(h.session.closed());
        assert_eq!(h.session.close_reason(), Some("publish rejected"));
        let err = h.session.handle_bytes(&[0]).expect_err("closed session");
        assert!(matches!(err, SessionError::State(_)));
    }

    #[test]
    fn handshake_version_error_propagates() {
        let mut session = RtmpSession::new(None, MediaHub::new());
        let err = session.handle_bytes(&[9]).expect_err("bad version");
        assert!(matches!(err, SessionError::Handshake(_)));
    }

    #[test]
    fn delete_stream_event() {
        let mut h = Harness::new();
        let events = h.feed_command(
            "deleteStream",
            5.0,
            &[Amf0Value::Null, Amf0Value::Number(1.0)],
            1,
        );
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], SessionEvent::DeleteStream { stream_id } if *stream_id == 1)
        );
    }
}
