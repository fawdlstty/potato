//! RTMP 消息分块层（Adobe RTMP spec §6「Chunking」）：消息 ↔ chunk 双向
//! sans-io 编解码。
//!
//! chunk 头形态（spec §6.1）：
//! - Basic Header（1-3 字节）：高 2 位 = Chunk Message Header Format
//!   （fmt0-3），低 6 位 = chunk stream id（csid）；csid 值 0/1 是扩展
//!   形态标记：首字节 0 → csid = 64 + 下一字节（64-319），首字节 1 →
//!   csid = 64 + 后续 2 字节大端（320-65599）；csid 2-63 直接编码。
//! - Chunk Message Header：
//!   - fmt0（11 字节）：timestamp(3B BE) + msg length(3B BE) + type id
//!     (1B) + **msg stream id (4B LE，spec §6.1.1 全文唯一小端字段)**；
//!   - fmt1（7 字节）：timestamp delta(3B) + length(3B) + type(1B)；
//!   - fmt2（3 字节）：timestamp delta(3B)，length/type/stream id 沿用
//!     该 csid 上一次头部；
//!   - fmt3（0 字节）：全部沿用；时间戳 = 上次时间戳 + 上次 delta（续包
//!     时间戳不变）。
//! - Extended Timestamp：timestamp/delta 字段值 = 0xFFFFFF 时头部后紧跟
//!   4 字节大端实际值；fmt3 在「该 csid 最近一次 fmt0-2 头部带扩展时间
//!   戳」时也必须带 4 字节扩展字段（值约定 = 本次 delta，librtmp/SRS 口
//!   径；续包场景该值仅被跳过不参与时间戳计算）。
//!
//! 时间戳口径（fmt3 + fmt0 后接 fmt3 的 delta 语义按 librtmp 实现口径，
//! 注释标注）：fmt0 显式设定绝对时间戳、**不重置**已存 delta；fmt1/2
//! 更新 delta；fmt3 复用 delta。解出的时间戳为消息粒度毫秒（u32，物理
//! 字段宽度）。
//!
//! 协议控制消息（spec §5.4）在本层的双向生效：收到 Set Chunk Size
//! （type 1）即切换解码 in chunk size（同时把消息照常产出给上层，由
//! session 做镜像回告）；`bytes_since_ack` / `take_ack_if_due` 供上层按
//! Window Acknowledgement Size 周期性发 Acknowledgement（type 3）。

use std::collections::HashMap;
use std::fmt;

/// 协议控制消息保留 csid（spec §5.4：控制消息必须用 csid 2 且 stream id 0）
pub const CSID_PROTOCOL: u32 = 2;
/// 命令/数据消息惯用 csid（本实现 outbound 口径）
pub const CSID_COMMAND: u32 = 3;
/// 音频数据惯用 csid
pub const CSID_AUDIO: u32 = 6;
/// 视频数据惯用 csid
pub const CSID_VIDEO: u32 = 7;

/// Set Chunk Size（spec §5.4.1）
pub const MSG_SET_CHUNK_SIZE: u8 = 1;
/// Acknowledgement（spec §5.4.3）
pub const MSG_ACK: u8 = 3;
/// User Control（spec §5.4.4）
pub const MSG_USER_CONTROL: u8 = 4;
/// Window Acknowledgement Size（spec §5.4.2）
pub const MSG_WINDOW_ACK_SIZE: u8 = 5;
/// Set Peer Bandwidth（spec §5.4.5）
pub const MSG_SET_PEER_BANDWIDTH: u8 = 6;
/// 音频数据消息（spec §6.1.1 type 表）
pub const MSG_AUDIO: u8 = 8;
/// 视频数据消息
pub const MSG_VIDEO: u8 = 9;
/// AMF3 数据消息（onMetaData 等的 AMF3 形态）
pub const MSG_DATA_AMF3: u8 = 15;
/// AMF3 命令消息
pub const MSG_COMMAND_AMF3: u8 = 17;
/// AMF0 数据消息
pub const MSG_DATA_AMF0: u8 = 18;
/// AMF0 命令消息
pub const MSG_COMMAND_AMF0: u8 = 20;

/// spec 默认 chunk size（§6：连接初始 128，双方可经 Set Chunk Size 协商）
pub const DEFAULT_CHUNK_SIZE: u32 = 128;
/// spec chunk size 上限（§5.4.1：值最高位为保留位，实际 ≤ 0x7FFFFFFF）
pub const MAX_CHUNK_SIZE_LIMIT: u32 = 0x7FFF_FFFF;
/// csid 编码上限（首字节 1 形态：64 + u16::MAX）
pub const MAX_CSID: u32 = 64 + u16::MAX as u32;

/// User Control 事件类型（spec §5.4.4）：Stream Begin
pub const USER_CONTROL_STREAM_BEGIN: u16 = 0;
/// User Control 事件类型：Stream Is EOF
pub const USER_CONTROL_STREAM_EOF: u16 = 1;
/// User Control 事件类型：Ping Request
pub const USER_CONTROL_PING_REQUEST: u16 = 6;
/// User Control 事件类型：Ping Response
pub const USER_CONTROL_PING_RESPONSE: u16 = 7;

/// 一条完整 RTMP 消息（跨 chunk 重组后；或待编码的原消息）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtmpMessage {
    /// 消息类型 id（1 set chunk size / 3 ack / 4 user control / 5 window
    /// ack size / 6 set peer bandwidth / 8 audio / 9 video / 15 amf3 data /
    /// 17 amf3 cmd / 18 amf0 data / 20 amf0 cmd）
    pub type_id: u8,
    /// 消息流 id（chunk 头 fmt0 的 4 字节小端字段）
    pub stream_id: u32,
    /// 时间戳（毫秒；0xFFFFFF 以上走扩展时间戳字段）
    pub timestamp_ms: u32,
    /// 消息载荷（音/视频消息 = FLV tag body）
    pub payload: Vec<u8>,
}

impl RtmpMessage {
    /// 协议控制：Set Chunk Size（宣告我方出向 chunk size，spec §5.4.1）
    pub fn set_chunk_size(size: u32) -> Self {
        Self {
            type_id: MSG_SET_CHUNK_SIZE,
            stream_id: 0,
            timestamp_ms: 0,
            payload: (size & MAX_CHUNK_SIZE_LIMIT).to_be_bytes().to_vec(),
        }
    }

    /// 协议控制：Window Acknowledgement Size（我方期望的 Ack 窗口，字节）
    pub fn window_ack_size(size: u32) -> Self {
        Self {
            type_id: MSG_WINDOW_ACK_SIZE,
            stream_id: 0,
            timestamp_ms: 0,
            payload: size.to_be_bytes().to_vec(),
        }
    }

    /// 协议控制：Set Peer Bandwidth（限制对端发送带宽窗口；limit_type
    /// 0=hard 1=soft 2=dynamic，spec §5.4.5）
    pub fn set_peer_bandwidth(size: u32, limit_type: u8) -> Self {
        let mut payload = size.to_be_bytes().to_vec();
        payload.push(limit_type);
        Self {
            type_id: MSG_SET_PEER_BANDWIDTH,
            stream_id: 0,
            timestamp_ms: 0,
            payload,
        }
    }

    /// 协议控制：Acknowledgement（已收字节数，spec §5.4.3）
    pub fn acknowledgement(total_bytes: u32) -> Self {
        Self {
            type_id: MSG_ACK,
            stream_id: 0,
            timestamp_ms: 0,
            payload: total_bytes.to_be_bytes().to_vec(),
        }
    }

    /// User Control：Stream Begin（告知对端该流可用）
    pub fn user_control_stream_begin(stream_id: u32) -> Self {
        Self::user_control(USER_CONTROL_STREAM_BEGIN, stream_id)
    }

    /// User Control：Stream EOF（流数据结束）
    pub fn user_control_stream_eof(stream_id: u32) -> Self {
        Self::user_control(USER_CONTROL_STREAM_EOF, stream_id)
    }

    /// User Control：Ping Request（payload 为时间戳类数据，原样回 Ping
    /// Response）
    pub fn user_control_ping(ping_data: u32) -> Self {
        Self::user_control(USER_CONTROL_PING_REQUEST, ping_data)
    }

    /// User Control：Ping Response
    pub fn user_control_pong(ping_data: u32) -> Self {
        Self::user_control(USER_CONTROL_PING_RESPONSE, ping_data)
    }

    /// User Control 消息体构造：`[event type:2B BE][data:4B BE]`
    fn user_control(event_type: u16, data: u32) -> Self {
        let mut payload = event_type.to_be_bytes().to_vec();
        payload.extend_from_slice(&data.to_be_bytes());
        Self {
            type_id: MSG_USER_CONTROL,
            stream_id: 0,
            timestamp_ms: 0,
            payload,
        }
    }

    /// 编码用 csid（消息自身不携带 csid——csid 是 chunk 层路由概念；本
    /// 实现按消息类型派发固定 csid：协议控制 2、命令/数据 3、音频 6、
    /// 视频 7）
    fn outbound_csid(&self) -> u32 {
        match self.type_id {
            1..=6 => CSID_PROTOCOL,
            MSG_AUDIO => CSID_AUDIO,
            MSG_VIDEO => CSID_VIDEO,
            _ => CSID_COMMAND,
        }
    }
}

/// 分块层解析错误（解析错误一律 Err → 调用方断连，不做流内恢复）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChunkError {
    /// 头部/字段形态非法
    Malformed(String),
    /// 消息长度超过 max_message_size 上限
    MessageTooLarge(usize),
    /// 对端宣告的 chunk size 超过 max_chunk_size 上限
    ChunkSizeTooLarge(u32),
}

impl fmt::Display for ChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChunkError::Malformed(why) => write!(f, "rtmp chunk: malformed: {why}"),
            ChunkError::MessageTooLarge(n) => {
                write!(f, "rtmp chunk: message too large: {n}")
            }
            ChunkError::ChunkSizeTooLarge(n) => {
                write!(f, "rtmp chunk: announced chunk size too large: {n}")
            }
        }
    }
}

impl std::error::Error for ChunkError {}

/// 单 csid 的对端发送状态（用于 fmt1-3 头部字段沿用与 fmt3 delta 累加）
#[derive(Clone, Copy, Debug, Default)]
struct ChunkStreamState {
    /// 最近一条消息的绝对时间戳
    ts: u32,
    /// 最近一次 delta（fmt1/2/3-带扩展 设置；fmt0 不重置，librtmp 口径）
    delta: u32,
    /// 最近消息长度
    len: u32,
    /// 最近消息类型
    type_id: u8,
    /// 最近消息流 id
    sid: u32,
    /// 最近一次头部是否带扩展时间戳字段（决定 fmt3 是否消费 4 字节）
    ext_ts: bool,
}

/// 跨 chunk 组包中的半条消息（per csid；spec：同一消息的 chunk 必须连续
/// 发送，不同消息 chunk 可在 csid 边界交错）
#[derive(Clone, Debug)]
struct PartialMessage {
    ts: u32,
    type_id: u8,
    sid: u32,
    total_len: usize,
    buf: Vec<u8>,
    /// 当前 chunk 还差的载荷字节数（半 chunk 暂存口径：头部解析时定配额
    /// = min(in_chunk_size, 消息剩余)，跨 feed 续传，归零后下一字节才是
    /// 新 chunk 头）
    chunk_remaining: usize,
}

/// chunk 解码器：feed 网络字节 → 完整 [`RtmpMessage`]（跨 chunk 重组）。
/// 内部攒缓冲允许任意分片喂入；缓冲上限 = max_message_size（对端只发半
/// 个头永不收尾时防 OOM）。
pub struct ChunkDecoder {
    /// 当前对端 chunk 载荷切片尺寸（Set Chunk Size 到达即切换）
    in_chunk_size: u32,
    /// 允许对端宣告的 chunk size 上限（超限 Err 断连）
    max_chunk_size: u32,
    /// 允许单条消息长度上限（超限 Err 断连）
    max_message_size: usize,
    /// per-csid 发送状态
    streams: HashMap<u32, ChunkStreamState>,
    /// per-csid 组包中的半条消息
    partials: HashMap<u32, PartialMessage>,
    /// 当前吃载荷吃到一半的 csid（字节流上 chunk 串行不重叠，同一时刻
    /// 至多一个半开的 chunk）
    open_chunk: Option<u32>,
    /// 未消费字节缓冲
    buf: Vec<u8>,
    /// 累计收到字节数（含 chunk 头；Acknowledgement 口径）
    bytes_read: u64,
    /// 上次 Ack 已覆盖的累计字节数
    ack_mark: u64,
}

impl ChunkDecoder {
    /// 构造解码器。建议 max_chunk_size 4096、max_message_size 16MB（对端
    /// 超限宣告/超限消息 → Err，调用方断连）。
    pub fn new(max_chunk_size: u32, max_message_size: usize) -> Self {
        Self {
            in_chunk_size: DEFAULT_CHUNK_SIZE,
            max_chunk_size,
            max_message_size,
            streams: HashMap::new(),
            partials: HashMap::new(),
            open_chunk: None,
            buf: Vec::new(),
            bytes_read: 0,
            ack_mark: 0,
        }
    }

    /// 当前 in chunk size（对端经 Set Chunk Size 协商后的值；测试/诊断用）
    pub fn in_chunk_size(&self) -> u32 {
        self.in_chunk_size
    }

    /// 累计收到字节数（spec Acknowledgement 口径，含 chunk 头字节）
    pub fn bytes_since_ack(&self) -> u32 {
        self.bytes_read as u32
    }

    /// 自上次 Ack 到现在累计字节数达到 window 时，返回累计总数并把标记
    /// 推进到当前值（供 session/server 轮询发 Acknowledgement）。
    pub fn take_ack_if_due(&mut self, window: u32) -> Option<u32> {
        if self.bytes_read.saturating_sub(self.ack_mark) >= u64::from(window) {
            self.ack_mark = self.bytes_read;
            Some((self.bytes_read & u64::from(u32::MAX)) as u32)
        } else {
            None
        }
    }

    /// 喂网络字节，吐本次新完成的完整消息（顺序保证）。解析错误一律
    /// Err（调用方断连）。
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<RtmpMessage>, ChunkError> {
        let mut messages = Vec::new();
        // 无组包中消息时缓冲异常增长 = 对端只发半头不收尾，防 OOM
        if self.open_chunk.is_none() && self.buf.len() + data.len() > self.max_message_size {
            return Err(ChunkError::Malformed(format!(
                "chunk buffer overflow: {} bytes without a complete header",
                self.buf.len() + data.len()
            )));
        }
        self.bytes_read += data.len() as u64;
        self.buf.extend_from_slice(data);
        loop {
            // —— 半开 chunk：字节直接进载荷续传（chunk 在字节流上串行，
            //    半开的 chunk 其后字节必属同一 chunk 载荷）——
            if let Some(csid) = self.open_chunk {
                let Some(partial) = self.partials.get_mut(&csid) else {
                    return Err(ChunkError::Malformed(
                        "open chunk without partial message".to_string(),
                    ));
                };
                let take = partial.chunk_remaining.min(self.buf.len());
                partial.buf.extend_from_slice(&self.buf[..take]);
                partial.chunk_remaining -= take;
                self.buf.drain(..take);
                if partial.buf.len() == partial.total_len {
                    let partial = self.partials.remove(&csid).expect("checked above");
                    self.open_chunk = None;
                    messages.push(self.finish_message(partial)?);
                } else if partial.chunk_remaining == 0 {
                    self.open_chunk = None;
                }
                if self.buf.is_empty() {
                    break;
                }
                continue;
            }
            // —— 新 chunk 头解析 ——
            let Some(&b0) = self.buf.first() else {
                break;
            };
            // Basic Header：fmt + csid（spec §6.1.1）
            let fmt = b0 >> 6;
            let (csid, basic_len) = match b0 & 0x3F {
                v @ 2..=63 => (u32::from(v), 1usize),
                0 => {
                    if self.buf.len() < 2 {
                        break;
                    }
                    (64 + u32::from(self.buf[1]), 2usize)
                }
                _ => {
                    if self.buf.len() < 3 {
                        break;
                    }
                    (64 + u16::from_be_bytes([self.buf[1], self.buf[2]]) as u32, 3usize)
                }
            };
            let st = self.streams.entry(csid).or_default();
            let (st_ts, st_delta, st_ext, st_len, st_type, st_sid) =
                (st.ts, st.delta, st.ext_ts, st.len, st.type_id, st.sid);

            let mut new_delta: Option<u32> = None;
            let mut msg_len = st_len;
            let mut msg_type = st_type;
            let mut msg_sid = st_sid;
            let msg_ts;
            let ext_present;
            match fmt {
                0 => {
                    if self.buf.len() < basic_len + 11 {
                        break;
                    }
                    let p = basic_len; // 消息头起点（basic header 之后）
                    let ts_field = be24(&self.buf[p..p + 3]);
                    msg_len = be24(&self.buf[p + 3..p + 6]);
                    msg_type = self.buf[p + 6];
                    // fmt0 的 stream id 是 spec 全文唯一小端字段（§6.1.1）
                    msg_sid = u32::from_le_bytes([
                        self.buf[p + 7],
                        self.buf[p + 8],
                        self.buf[p + 9],
                        self.buf[p + 10],
                    ]);
                    ext_present = ts_field == 0xFF_FF_FF;
                    msg_ts = if ext_present {
                        if self.buf.len() < basic_len + 15 {
                            break;
                        }
                        u32::from_be_bytes([
                            self.buf[p + 11],
                            self.buf[p + 12],
                            self.buf[p + 13],
                            self.buf[p + 14],
                        ])
                    } else {
                        ts_field
                    };
                    self.buf.drain(..basic_len + 11 + usize::from(ext_present) * 4);
                    // fmt0 显式绝对时间戳；delta 沿用旧值不重置（librtmp 口径）
                }
                1 | 2 => {
                    let fixed = if fmt == 1 { 7 } else { 3 };
                    if self.buf.len() < basic_len + fixed {
                        break;
                    }
                    let p = basic_len;
                    let delta_field = be24(&self.buf[p..p + 3]);
                    if fmt == 1 {
                        msg_len = be24(&self.buf[p + 3..p + 6]);
                        msg_type = self.buf[p + 6];
                    }
                    ext_present = delta_field == 0xFF_FF_FF;
                    let delta = if ext_present {
                        if self.buf.len() < basic_len + fixed + 4 {
                            break;
                        }
                        u32::from_be_bytes([
                            self.buf[p + fixed],
                            self.buf[p + fixed + 1],
                            self.buf[p + fixed + 2],
                            self.buf[p + fixed + 3],
                        ])
                    } else {
                        delta_field
                    };
                    self.buf.drain(..basic_len + fixed + usize::from(ext_present) * 4);
                    new_delta = Some(delta);
                    msg_ts = st_ts.wrapping_add(delta);
                }
                _ => {
                    // fmt3：全部沿用；最近头部带扩展时间戳时本头也必须带
                    // 4 字节字段（值 = 本次 delta，librtmp 口径）
                    ext_present = st_ext;
                    if ext_present {
                        if self.buf.len() < basic_len + 4 {
                            break;
                        }
                        let v = u32::from_be_bytes([
                            self.buf[basic_len],
                            self.buf[basic_len + 1],
                            self.buf[basic_len + 2],
                            self.buf[basic_len + 3],
                        ]);
                        self.buf.drain(..basic_len + 4);
                        msg_ts = st_ts.wrapping_add(v);
                        new_delta = Some(v);
                    } else {
                        self.buf.drain(..basic_len);
                        msg_ts = st_ts.wrapping_add(st_delta);
                    }
                }
            }

            // 组包登记 / 续包校验（同一消息 chunk 必须连续，fmt 变更即违例）
            let chunk_remaining;
            let is_continuation = self.partials.contains_key(&csid);
            if is_continuation {
                if fmt != 3 {
                    return Err(ChunkError::Malformed(
                        "chunk format change mid-message".to_string(),
                    ));
                }
                // 续包时间戳以半条消息记录为准（fmt3 携带的扩展字段仅消费）
                let partial = self.partials.get(&csid).expect("checked above");
                chunk_remaining =
                    (partial.total_len - partial.buf.len()).min(self.in_chunk_size as usize);
            } else {
                if msg_len as usize > self.max_message_size {
                    return Err(ChunkError::MessageTooLarge(msg_len as usize));
                }
                // 消息起始即更新 per-csid 状态（fmt3 续包依赖 ext_ts 标志）
                let st = self.streams.get_mut(&csid).expect("entry created above");
                st.ts = msg_ts;
                st.delta = new_delta.unwrap_or(st.delta);
                st.len = msg_len;
                st.type_id = msg_type;
                st.sid = msg_sid;
                st.ext_ts = ext_present;
                chunk_remaining = (msg_len as usize).min(self.in_chunk_size as usize);
                self.partials.insert(
                    csid,
                    PartialMessage {
                        ts: msg_ts,
                        type_id: msg_type,
                        sid: msg_sid,
                        total_len: msg_len as usize,
                        buf: Vec::with_capacity(msg_len as usize),
                        chunk_remaining,
                    },
                );
            }

            // 本 chunk 载荷：能吃多少吃多少，吃不满记 open_chunk 续传
            let partial = self.partials.get_mut(&csid).expect("registered above");
            let take = chunk_remaining.min(self.buf.len());
            partial.buf.extend_from_slice(&self.buf[..take]);
            // 直接赋值（续包分支重算了配额，存储字段需整体刷新）
            partial.chunk_remaining = chunk_remaining - take;
            self.buf.drain(..take);
            if partial.buf.len() == partial.total_len {
                let partial = self.partials.remove(&csid).expect("checked above");
                messages.push(self.finish_message(partial)?);
            } else if partial.chunk_remaining > 0 {
                self.open_chunk = Some(csid);
            }
            if self.buf.is_empty() {
                break;
            }
        }
        Ok(messages)
    }

    /// 半条消息收尾成完整消息；Set Chunk Size 双向生效（收到即换 in
    /// chunk size，消息照常产出给上层做镜像回告）
    fn finish_message(&mut self, partial: PartialMessage) -> Result<RtmpMessage, ChunkError> {
        let message = RtmpMessage {
            type_id: partial.type_id,
            stream_id: partial.sid,
            timestamp_ms: partial.ts,
            payload: partial.buf,
        };
        if message.type_id == MSG_SET_CHUNK_SIZE {
            if message.payload.len() < 4 {
                return Err(ChunkError::Malformed(
                    "SetChunkSize payload shorter than 4 bytes".to_string(),
                ));
            }
            let raw = u32::from_be_bytes([
                message.payload[0],
                message.payload[1],
                message.payload[2],
                message.payload[3],
            ]);
            // spec §5.4.1：最高位为保留位，忽略
            let size = raw & MAX_CHUNK_SIZE_LIMIT;
            if size > self.max_chunk_size {
                return Err(ChunkError::ChunkSizeTooLarge(size));
            }
            self.in_chunk_size = size;
        }
        if message.type_id == MSG_WINDOW_ACK_SIZE && message.payload.len() < 4 {
            return Err(ChunkError::Malformed(
                "WindowAckSize payload shorter than 4 bytes".to_string(),
            ));
        }
        Ok(message)
    }
}

/// 3 字节大端 → u32
fn be24(bytes: &[u8]) -> u32 {
    u32::from(bytes[0]) << 16 | u32::from(bytes[1]) << 8 | u32::from(bytes[2])
}

// ============================================================
// 编码器
// ============================================================

/// 单 csid 的我方发送状态（消息起始 chunk 的 fmt 优选依据）
#[derive(Clone, Copy, Debug)]
struct EncoderStreamState {
    ts: u32,
    delta: u32,
    len: u32,
    type_id: u8,
    sid: u32,
    /// 最近一次起始头部是否带扩展时间戳（fmt3 需回带同款字段）
    ext_ts: bool,
}

/// chunk 编码器：message → chunk 字节（按 out_chunk_size 切片）。消息起
/// 始 chunk 按 fmt3 > fmt2 > fmt1 > fmt0 优选（字段省尽可能多），续包
/// chunk 恒 fmt3；per-csid 状态驱动沿用字段。
pub struct ChunkEncoder {
    /// 出向 chunk 载荷切片尺寸（set_chunk_size 切换）
    out_chunk_size: u32,
    /// per-csid 发送状态
    states: HashMap<u32, EncoderStreamState>,
}

impl ChunkEncoder {
    /// 构造编码器（初始出向 chunk size；建议连接期经 Set Chunk Size 向
    /// 对端宣告同值）
    pub fn new(chunk_size: u32) -> Self {
        Self {
            out_chunk_size: chunk_size.max(1),
            states: HashMap::new(),
        }
    }

    /// 切换出向 chunk size（本实现发 Set Chunk Size 后由 session/server
    /// 调用；下一消息起生效）
    pub fn set_chunk_size(&mut self, size: u32) {
        self.out_chunk_size = size.max(1);
    }

    /// 当前出向 chunk size
    pub fn chunk_size(&self) -> u32 {
        self.out_chunk_size
    }

    /// 编码一条消息追加进 out。csid 超过 [`MAX_CSID`]（spec 编码上限
    /// 65599）时按上限钳制——本实现服务端只发固定 csid（2/3/6/7），该
    /// 分支仅为防御。
    pub fn encode(&mut self, msg: &RtmpMessage, out: &mut Vec<u8>) {
        let csid = msg.outbound_csid().min(MAX_CSID);
        let chunk_size = self.out_chunk_size as usize;
        let st = self.states.get(&csid).copied();
        let prev_ts = st.map_or(0, |s| s.ts);
        let delta = msg.timestamp_ms.wrapping_sub(prev_ts);

        // 起始 chunk 的 fmt 优选（spec §6.1.2/6.1.3：省得最多的合法形态）
        let (fmt, mut ext_ts) = match st {
            None => (0u8, false),
            Some(s) => {
                if msg.type_id == s.type_id
                    && msg.payload.len() as u32 == s.len
                    && msg.stream_id == s.sid
                    && delta == s.delta
                {
                    (3, s.ext_ts)
                } else if msg.type_id == s.type_id
                    && msg.payload.len() as u32 == s.len
                    && msg.stream_id == s.sid
                {
                    (2, false)
                } else if msg.stream_id == s.sid {
                    (1, false)
                } else {
                    (0, false)
                }
            }
        };

        // Basic Header（spec §6.1.1 csid 三形态）
        write_basic_header(out, fmt, csid);

        // Chunk Message Header + 扩展时间戳
        match fmt {
            0 => {
                let ts = msg.timestamp_ms;
                ext_ts = ts >= 0xFF_FF_FF;
                let field = if ext_ts { 0xFF_FF_FF } else { ts };
                out.extend_from_slice(&field.to_be_bytes()[1..4]);
                out.extend_from_slice(&(msg.payload.len() as u32).to_be_bytes()[1..4]);
                out.push(msg.type_id);
                out.extend_from_slice(&msg.stream_id.to_le_bytes());
                if ext_ts {
                    out.extend_from_slice(&ts.to_be_bytes());
                }
            }
            1 => {
                ext_ts = delta >= 0xFF_FF_FF;
                let field = if ext_ts { 0xFF_FF_FF } else { delta };
                out.extend_from_slice(&field.to_be_bytes()[1..4]);
                out.extend_from_slice(&(msg.payload.len() as u32).to_be_bytes()[1..4]);
                out.push(msg.type_id);
                if ext_ts {
                    out.extend_from_slice(&delta.to_be_bytes());
                }
            }
            2 => {
                ext_ts = delta >= 0xFF_FF_FF;
                let field = if ext_ts { 0xFF_FF_FF } else { delta };
                out.extend_from_slice(&field.to_be_bytes()[1..4]);
                if ext_ts {
                    out.extend_from_slice(&delta.to_be_bytes());
                }
            }
            _ => {
                // fmt3：无头部字段；最近起始头部带扩展时间戳时按 spec 回带
                // 同款字段（值 = 本次 delta，librtmp 口径）
                if ext_ts {
                    let s = st.expect("fmt3 requires prior state");
                    out.extend_from_slice(&s.delta.to_be_bytes());
                }
            }
        }

        // 载荷按 out_chunk_size 切片；续包 chunk 恒 fmt3（最近起始头部带
        // 扩展时间戳时回带 4 字节字段，值 = 消息绝对时间戳，续包消费方
        // 仅跳过该字段）
        let mut offset = 0usize;
        let total = msg.payload.len();
        loop {
            let take = (total - offset).min(chunk_size);
            out.extend_from_slice(&msg.payload[offset..offset + take]);
            offset += take;
            if offset >= total {
                break;
            }
            write_basic_header(out, 3, csid);
            if ext_ts {
                out.extend_from_slice(&msg.timestamp_ms.to_be_bytes());
            }
        }

        // 更新 per-csid 状态
        self.states.insert(
            csid,
            EncoderStreamState {
                ts: msg.timestamp_ms,
                delta,
                len: msg.payload.len() as u32,
                type_id: msg.type_id,
                sid: msg.stream_id,
                ext_ts,
            },
        );
    }
}

/// Basic Header 写入（fmt + csid 三形态，spec §6.1.1）
fn write_basic_header(out: &mut Vec<u8>, fmt: u8, csid: u32) {
    if csid < 64 {
        out.push((fmt << 6) | csid as u8);
    } else if csid < 320 {
        // 两字节形态：basic header 低 6 位填 0（csid 高 8 位在下一字节）
        out.push(fmt << 6);
        out.push((csid - 64) as u8);
    } else {
        out.push((fmt << 6) | 1);
        out.extend_from_slice(&((csid - 64) as u16).to_be_bytes());
    }
}

// ============================================================
// 单测：fmt0-3 全形态、csid 三形态、扩展时间戳、大消息重组、
// SetChunkSize 双向、流式解析、Ack 计数
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;

    /// 手写 fmt0 chunk（csid 直编码形态）——测试垫片，独立于编码器实现
    fn manual_fmt0(csid: u8, ts: u32, len: usize, type_id: u8, sid: u32, body: &[u8]) -> Vec<u8> {
        let mut v = vec![csid]; // fmt0 | csid（csid < 64）
        v.extend_from_slice(&ts.to_be_bytes()[1..4]);
        v.extend_from_slice(&(len as u32).to_be_bytes()[1..4]);
        v.push(type_id);
        v.extend_from_slice(&sid.to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn fmt0_encode_decode_roundtrip() {
        let mut enc = ChunkEncoder::new(128);
        let msg = RtmpMessage {
            type_id: MSG_COMMAND_AMF0,
            stream_id: 0,
            timestamp_ms: 0,
            payload: b"hello world".to_vec(),
        };
        let mut out = Vec::new();
        enc.encode(&msg, &mut out);
        // 单 chunk：1B basic + 11B fmt0 头 + 载荷
        assert_eq!(out.len(), 1 + 11 + 11);
        assert_eq!(out[0], CSID_COMMAND as u8, "首条消息恒 fmt0，csid 3");
        assert_eq!(out[1..4], [0, 0, 0]);
        assert_eq!(&out[4..7], &11u32.to_be_bytes()[1..4]);
        assert_eq!(out[7], MSG_COMMAND_AMF0);
        assert_eq!(out[8..12], 0u32.to_le_bytes(), "fmt0 stream id 小端");

        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        let msgs = dec.feed(&out).expect("decode");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0], msg);
    }

    #[test]
    fn fmt1_fmt2_fmt3_handcrafted_decode() {
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        // fmt0：csid 3，ts=100，len=3，type=8，sid=1
        let mut bytes = manual_fmt0(3, 100, 3, MSG_AUDIO, 1, &[1, 2, 3]);
        // fmt1：delta=33，len=3，type=8（sid 沿用 1）→ ts = 133
        bytes.extend_from_slice(&[(1 << 6) | 3, 0, 0, 33, 0, 0, 3, MSG_AUDIO]);
        bytes.extend_from_slice(&[4, 5, 6]);
        // fmt2：delta=33（len/type 沿用）→ ts = 166
        bytes.extend_from_slice(&[(2 << 6) | 3, 0, 0, 33]);
        bytes.extend_from_slice(&[7, 8, 9]);
        // fmt3：delta 沿用 33 → ts = 199
        bytes.extend_from_slice(&[(3 << 6) | 3]);
        bytes.extend_from_slice(&[10, 11, 12]);
        let msgs = dec.feed(&bytes).expect("decode");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].timestamp_ms, 100);
        assert_eq!(msgs[0].stream_id, 1);
        assert_eq!(msgs[1].timestamp_ms, 133, "fmt1 delta 累加");
        assert_eq!(msgs[2].timestamp_ms, 166, "fmt2 delta 累加且沿用 len/type");
        assert_eq!(msgs[2].payload, vec![7, 8, 9]);
        assert_eq!(msgs[3].timestamp_ms, 199, "fmt3 复用上次 delta");
        assert_eq!(msgs[3].type_id, MSG_AUDIO);
    }

    #[test]
    fn csid_three_encoding_forms() {
        // csid 三形态（spec §6.1.1）：2-63 单字节直编码；64-319 两字节
        // （首字节 0 + csid-64）；320+ 三字节（首字节 1 + csid-64 大端
        // 2 字节）。服务端出向 csid 恒 < 64（2/3/6/7），多字节形态从解码
        // 侧手写字节钉死。
        // 两字节形态：csid 100（0 + 36）
        let mut bytes = vec![0u8]; // fmt0 | 标记 0
        bytes.push(36);
        bytes.extend_from_slice(&0u32.to_be_bytes()[1..4]); // ts 0
        bytes.extend_from_slice(&3u32.to_be_bytes()[1..4]); // len 3
        bytes.push(MSG_VIDEO);
        bytes.extend_from_slice(&7u32.to_le_bytes()); // sid
        bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        let msgs = dec.feed(&bytes).expect("decode 2-byte csid");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].type_id, MSG_VIDEO);
        assert_eq!(msgs[0].payload, vec![0xAA, 0xBB, 0xCC]);
        // 三字节形态：csid 400（1 + 0x0190）
        let mut bytes = vec![1u8]; // fmt0 | 标记 1
        bytes.extend_from_slice(&((400 - 64) as u16).to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes()[1..4]);
        bytes.extend_from_slice(&3u32.to_be_bytes()[1..4]);
        bytes.push(MSG_AUDIO);
        bytes.extend_from_slice(&6u32.to_le_bytes());
        bytes.extend_from_slice(&[0x11, 0x22, 0x33]);
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        let msgs = dec.feed(&bytes).expect("decode 3-byte csid");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].type_id, MSG_AUDIO);
        assert_eq!(msgs[0].payload, vec![0x11, 0x22, 0x33]);
        // 单字节形态边界：csid 63 直编码（编解往返，借 fmt0 头手写）
        let bytes = manual_fmt0(63, 5, 1, MSG_COMMAND_AMF0, 0, &[0xFF]);
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        let msgs = dec.feed(&bytes).expect("decode 63");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp_ms, 5);
        assert_eq!(msgs[0].payload, vec![0xFF]);
    }

    #[test]
    fn extended_timestamp_roundtrip() {
        let mut enc = ChunkEncoder::new(128);
        let msg = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 1,
            timestamp_ms: 0x12_34_56_78,
            payload: vec![0x11; 300],
        };
        let mut out = Vec::new();
        enc.encode(&msg, &mut out);
        // fmt0 头部 ts 字段 = 0xFFFFFF + 4B 扩展
        assert_eq!(&out[1..4], &[0xFF, 0xFF, 0xFF]);
        assert_eq!(&out[12..16], &0x12_34_56_78u32.to_be_bytes());
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        let msgs = dec.feed(&out).expect("decode");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp_ms, 0x12_34_56_78);
        assert_eq!(msgs[0].payload, vec![0x11; 300]);

        // 同 len/type/sid 消息、delta=40 ≠ 上次 delta → fmt2 优选（delta
        // 40 < 0xFFFFFF 无扩展字段）
        let msg2 = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 1,
            timestamp_ms: 0x12_34_56_78 + 40,
            payload: vec![0x22; 300],
        };
        let mut out2 = Vec::new();
        enc.encode(&msg2, &mut out2);
        assert_eq!(out2[0] >> 6, 2, "fmt2 优选");
        let msgs = dec.feed(&out2).expect("decode fmt2");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp_ms, 0x12_34_56_78 + 40);
        assert_eq!(msgs[0].payload, vec![0x22; 300]);

        // fmt3 + 扩展时间戳：同参消息时间戳推进 0xFFFFFF 以上 delta 时，
        // fmt3 头须携带 4 字节字段（值 = delta）且解码不串位
        let big_delta = 0x1000_0000u32;
        let msg3 = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 1,
            timestamp_ms: msg2.timestamp_ms.wrapping_add(big_delta),
            payload: vec![0x33; 300],
        };
        let mut out3 = Vec::new();
        enc.encode(&msg3, &mut out3);
        assert_eq!(out3[0] >> 6, 2, "delta 变化仍 fmt2；delta ≥ 0xFFFFFF 带扩展字段");
        assert_eq!(&out3[1..4], &[0xFF, 0xFF, 0xFF]);
        assert_eq!(&out3[4..8], &big_delta.to_be_bytes());
        let msgs = dec.feed(&out3).expect("decode fmt2 ext");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp_ms, msg2.timestamp_ms.wrapping_add(big_delta));
        // fmt3 头依赖上一头的 ext 标志：同参 delta 帧带 fmt3 + 4B 字段
        let msg4 = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 1,
            timestamp_ms: msg3.timestamp_ms.wrapping_add(big_delta),
            payload: vec![0x44; 300],
        };
        let mut out4 = Vec::new();
        enc.encode(&msg4, &mut out4);
        assert_eq!(out4[0], (3 << 6) | CSID_VIDEO as u8, "fmt3 | csid 7");
        assert_eq!(&out4[1..5], &big_delta.to_be_bytes(), "fmt3 扩展字段 = delta");
        let msgs = dec.feed(&out4).expect("decode fmt3 ext");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp_ms, msg3.timestamp_ms.wrapping_add(big_delta));
        assert_eq!(msgs[0].payload, vec![0x44; 300]);
    }

    #[test]
    fn big_message_reassembly_across_chunks() {
        // 协议口径：解码器初始 in chunk size 128，大消息须先经 Set Chunk
        // Size 协商——测试先喂 SetChunkSize(4096) 再喂大消息
        let mut enc = ChunkEncoder::new(4096);
        let body: Vec<u8> = (0..1_000_000u32).map(|i| (i % 253) as u8).collect();
        let msg = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 7,
            timestamp_ms: 5000,
            payload: body.clone(),
        };
        let mut out = Vec::new();
        enc.encode(&RtmpMessage::set_chunk_size(4096), &mut out);
        enc.encode(&msg, &mut out);
        // SetChunkSize（1+11+4）+ 大消息（245 chunk：1+11 首头 + 245 个
        // basic header + 1MB 载荷）
        assert_eq!(out.len(), 16 + (1_000_000 + 245 + 11));
        // 一次性整喂
        let mut dec = ChunkDecoder::new(4096, 2_000_000);
        let msgs = dec.feed(&out).expect("decode");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].payload, body);
        assert_eq!(msgs[1].timestamp_ms, 5000);
        // 1 字节流式喂入等价（半头喂入多次最终重组）
        let mut dec = ChunkDecoder::new(4096, 2_000_000);
        let mut got = Vec::new();
        for b in &out {
            got.extend(dec.feed(&[*b]).expect("streaming decode"));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].payload, body);
    }

    #[test]
    fn message_size_limit_enforced() {
        let mut dec = ChunkDecoder::new(4096, 1000);
        // fmt0 宣告 2000 字节消息 → 超限 Err
        let bytes = manual_fmt0(3, 0, 2000, MSG_VIDEO, 1, &[0u8; 128]);
        let err = dec.feed(&bytes).expect_err("must reject oversized message");
        assert_eq!(err, ChunkError::MessageTooLarge(2000));
    }

    #[test]
    fn set_chunk_size_applies_inbound() {
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        // SetChunkSize(512) 消息（csid 2 fmt0）
        let bytes = manual_fmt0(2, 0, 4, MSG_SET_CHUNK_SIZE, 0, &512u32.to_be_bytes());
        let msgs = dec.feed(&bytes).expect("decode set chunk size");
        assert_eq!(msgs.len(), 1, "SetChunkSize 消息照常产出给上层");
        assert_eq!(msgs[0].type_id, MSG_SET_CHUNK_SIZE);
        assert_eq!(dec.in_chunk_size(), 512, "in chunk size 即刻切换");
        // 600 字节消息按 512 切片
        let mut bytes = manual_fmt0(3, 0, 600, MSG_VIDEO, 7, &[0xAA; 512]);
        bytes.extend_from_slice(&[(3 << 6) | 3]);
        bytes.extend_from_slice(&[0xBB; 88]);
        let msgs = dec.feed(&bytes).expect("decode sliced");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].payload.len(), 600);
        // 宣告超限 chunk size → Err
        let bytes = manual_fmt0(2, 0, 4, MSG_SET_CHUNK_SIZE, 0, &8192u32.to_be_bytes());
        let err = dec
            .feed(&bytes)
            .expect_err("announce over cap must be rejected");
        assert_eq!(err, ChunkError::ChunkSizeTooLarge(8192));
    }

    #[test]
    fn encoder_respects_chunk_size_and_continuation_chunks() {
        let mut enc = ChunkEncoder::new(512);
        let msg = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 7,
            timestamp_ms: 10,
            payload: vec![0x5A; 1200],
        };
        let mut out = Vec::new();
        enc.encode(&msg, &mut out);
        // 3 个 chunk（512/512/176），续包 basic header = fmt3|csid7
        assert_eq!(out[0], CSID_VIDEO as u8, "fmt0 基本头 = fmt 位 0 | csid");
        assert_eq!(out[12 + 512], (3 << 6) | CSID_VIDEO as u8);
        assert_eq!(out.len(), (1 + 11) + 512 + 1 + 512 + 1 + 176);
        // 切片切换后下一消息按新尺寸切
        enc.set_chunk_size(1024);
        assert_eq!(enc.chunk_size(), 1024);
        let mut out2 = Vec::new();
        // 同参消息重发：delta 0 ≠ 上次 delta 10 → fmt2 优选（len/type/sid
        // 相同，仅 delta 变化）
        enc.encode(&msg, &mut out2);
        assert_eq!(out2[0], (2 << 6) | CSID_VIDEO as u8, "fmt2 优选");
        assert_eq!(out2.len(), 1 + 3 + 1024 + 1 + 176);
        // 解码侧按协议口径先协商 chunk size（512 → 1024），再解双方输出：
        // fmt0 首条建立 per-csid 状态后，fmt2 增量头才可解析
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        let mut enc128 = ChunkEncoder::new(128);
        let mut probe = Vec::new();
        enc128.encode(&RtmpMessage::set_chunk_size(512), &mut probe);
        dec.feed(&probe).expect("negotiate 512");
        assert_eq!(dec.in_chunk_size(), 512);
        let msgs = dec.feed(&out).expect("decode 512-chunked");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].payload, vec![0x5A; 1200]);
        let mut probe = Vec::new();
        enc128.encode(&RtmpMessage::set_chunk_size(1024), &mut probe);
        dec.feed(&probe).expect("negotiate 1024");
        let msgs = dec.feed(&out2).expect("decode 1024-chunked fmt2");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].payload, vec![0x5A; 1200]);
        assert_eq!(msgs[0].timestamp_ms, 10);
    }

    #[test]
    fn ack_window_polling() {
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        assert_eq!(dec.take_ack_if_due(2500), None);
        // fmt0 + 3000 字节载荷（128 切片）= 3000 + 头部开销字节
        let body = vec![0u8; 3000];
        let bytes = manual_fmt0(3, 0, 3000, MSG_VIDEO, 7, &body[..128]);
        dec.feed(&bytes).expect("feed part");
        // 续包 23 个 fmt3 chunk（每个 1B 头 + 128B 载荷）
        let mut rest = Vec::new();
        let mut left = 3000 - 128;
        while left > 0 {
            let take = left.min(128);
            rest.push((3 << 6) | 3);
            rest.extend_from_slice(&body[3000 - left..3000 - left + take]);
            left -= take;
        }
        dec.feed(&rest).expect("feed rest");
        // 累计字节数 = 12 + 128 + 23 * (1 + 128) = 3107 ≥ 2500 → 到期
        let ack = dec.take_ack_if_due(2500).expect("ack due");
        assert!(ack >= 2500);
        assert_eq!(dec.take_ack_if_due(2500), None, "已标记，不重复发");
        assert_eq!(dec.bytes_since_ack(), ack, "bytes_since_ack 与 ack 值一致");
    }

    #[test]
    fn user_control_and_protocol_message_bytes() {
        // StreamBegin(1)：event type 0 + data 1
        let msg = RtmpMessage::user_control_stream_begin(1);
        assert_eq!(msg.type_id, MSG_USER_CONTROL);
        assert_eq!(msg.payload, [0, 0, 0, 0, 0, 1]);
        // PingRequest/PingResponse
        assert_eq!(RtmpMessage::user_control_ping(7).payload, [0, 6, 0, 0, 0, 7]);
        assert_eq!(RtmpMessage::user_control_pong(7).payload, [0, 7, 0, 0, 0, 7]);
        // SetPeerBandwidth：4B size + 1B limit type
        let msg = RtmpMessage::set_peer_bandwidth(2_500_000, 2);
        assert_eq!(msg.type_id, MSG_SET_PEER_BANDWIDTH);
        assert_eq!(msg.payload.len(), 5);
        assert_eq!(&msg.payload[..4], &2_500_000u32.to_be_bytes());
        assert_eq!(msg.payload[4], 2);
    }

    #[test]
    fn interleaved_csid_streams_reassemble() {
        // 跨 csid 交错（spec 允许）：视频半条 + 音频整批 + 视频余下，
        // per-csid 组包互不串扰；同一消息的 chunk 保持连续
        let mut enc = ChunkEncoder::new(128);
        let video = RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: 1,
            timestamp_ms: 0,
            payload: vec![0x11; 500],
        };
        let audio = RtmpMessage {
            type_id: MSG_AUDIO,
            stream_id: 1,
            timestamp_ms: 0,
            payload: vec![0x22; 500],
        };
        let mut vb = Vec::new();
        let mut ab = Vec::new();
        enc.encode(&video, &mut vb);
        enc.encode(&audio, &mut ab);
        // 首 chunk = 1B basic + 11B fmt0 头 + 128B 载荷
        let first = 12 + 128;
        let mut dec = ChunkDecoder::new(4096, 1 << 24);
        // 视频半条 → 音频整条 → 视频余下（音频入队时视频组包未完）
        let got_v1 = dec.feed(&vb[..first]).expect("v half");
        assert!(got_v1.is_empty(), "半条不产出");
        let got_a = dec.feed(&ab).expect("audio whole");
        assert_eq!(got_a.len(), 1);
        assert_eq!(got_a[0].payload, vec![0x22; 500]);
        let got_v2 = dec.feed(&vb[first..]).expect("v rest");
        assert_eq!(got_v2.len(), 1);
        assert_eq!(got_v2[0].payload, vec![0x11; 500]);
    }
}
