//! Media over QUIC（MoQ，实验 feature `moq`）。
//!
//! 拍板⑥：排期实验，协议未定稿不进生产路径——自研最小子集，不引
//! moq-lite（防依赖冲突），走 webtransport 地基。**potato-to-potato 定位**：
//! 面向两个 potato 实例互推（一方 `MoqTestPublisher` 语义的发布端会话 +
//! 一方订阅端会话，均连到持有 [`MediaHub`] 的 potato 服务器），**不承诺
//! 与公开 MoQ 实现（moq-lite / moq-rs / 浏览器等）互通**。
//!
//! ## 与 MoQ draft 的兼容性局限（刻意为之）
//!
//! - wire 常量（消息类型编号、对象头布局、catalog 形态）全部自研，见
//!   下文 wire 格式表；协议版本号 [`PROTOCOL_VERSION`]（"POT1"）刻意
//!   避开 draft 体系的 `0xff0000xx` 区间，保证永不与公开实现误协商；
//! - draft 里 ANNOUNCE 由中继向发布者回 SUBSCRIBE 拉取；本子集直接以
//!   `ANNOUNCE_OK` 确认（hub 发布通道就地建立），订阅端独立走
//!   `SUBSCRIBE`/`SUBSCRIBE_OK`；
//! - draft 的 track namespace/name 两级寻址收敛为单级 path（
//!   `"app/stream"`，与 hub 流表键一致）；分组/子组（subgroup）、优先级、
//!   per-track 流复用等能力一律不做。
//!
//! ## Wire 格式（自研，非 MoQ draft 编码）
//!
//! - varint：QUIC 可变长整数（RFC 9000 §16，首字节高 2 位声明总长）；
//! - **控制面**：客户端建连后打开的首条双向流即控制流，每条控制消息
//!   一帧：`[varint 帧长][varint 消息类型][载荷]`（帧长含类型字节）。
//!   消息类型编号与载荷布局：
//!
//!   | 编号 | 消息 | 方向 | 载荷 |
//!   |------|------|------|------|
//!   | 0x01 | CLIENT_SETUP | C→S | `[varint 版本数][varint 版本]×N` |
//!   | 0x02 | SERVER_SETUP | S→C | `[varint 选定版本]` |
//!   | 0x03 | ANNOUNCE | C→S | `[string path][bytes catalog_json]` |
//!   | 0x04 | ANNOUNCE_OK | S→C | `[bytes catalog_json]`（track id 为 hub 重分配值） |
//!   | 0x05 | ANNOUNCE_ERROR | S→C | `[varint code][string reason]` |
//!   | 0x06 | UNANNOUNCE | C→S | `[string path]` |
//!   | 0x07 | SUBSCRIBE | C→S | `[varint subscribe_id][string path]` |
//!   | 0x08 | SUBSCRIBE_OK | S→C | `[varint subscribe_id][bytes catalog_json]` |
//!   | 0x09 | SUBSCRIBE_ERROR | S→C | `[varint subscribe_id][varint code][string reason]` |
//!   | 0x0A | ERROR | 双向 | `[varint code][string reason]`（致命，随后关会话） |
//!
//!   `string` = `[varint 字节长][UTF-8]`；`bytes` = `[varint 字节长][载荷]`。
//!   帧可解析但类型未知/方向不符：凭帧长前缀静默跳过（前向可扩展）；
//!   帧本身损坏（varint 截断、字段越界、catalog JSON 坏）：回 [`MSG_ERROR`]
//!   （code 400）并关会话。版本协商失败：回 ERROR（code 406）并关会话。
//! - **对象面**：每个媒体对象独占一条单向流（发布端 → 服务端、服务端 →
//!   订阅端各按此形态），流内容为
//!   `[varint track_id][varint 毫秒时间戳][u8 flags][varint 载荷长][载荷]`，
//!   流 EOF 即对象边界（见 [`MoqObject`]）。
//! - **错误码**：沿用 HTTP 语义的自定义枚举——400 帧损坏/字段非法、
//!   403/410 透传 hub `AuthReject`（publish_auth / play_auth 钩子）、
//!   406 版本协商失败、409 同会话重复 ANNOUNCE、500 内部错误；
//!   `ERROR`/`*_ERROR` 消息与 `session.close` 复用同一套编码。
//!
//! ## 对象下发选型：uni stream 优先（datagram 未实现）
//!
//! datagram 有 MTU 上限（QUIC 安全载荷约 1.2KB，H264 关键帧动辄数十
//! KB，需自行分片重组且丢包即帧损），uni stream 无长度上限、按对象
//! 独占流使帧边界天然无歧义、可靠性/流控交给 QUIC。代价是每对象一条
//! 流的开销与跨流无序，实验子集接受；datagram 路径留待协议定稿后按需
//! 补充（小对象低延迟场景）。
//!
//! ## catalog（简化 JSON）
//!
//! `{"path":"app/stream","tracks":[{"track_id":1,"kind":"video",
//! "codec":"h264","config":"<base64>"}]}`。发布端在 ANNOUNCE 里声明
//! 本地轨道（track id 仅为占位），服务端注册进 hub 后以 **hub 重分配的
//! track id** 回 ANNOUNCE_OK/SUBSCRIBE_OK——对象头一律使用 hub 侧 id。
//! `config` 为解码配置（avcC / hvcC / AudioSpecificConfig / OpusHead）
//! 的 base64 标准编码。见 [`Catalog`]。
//!
//! ## 鉴权
//!
//! hub 的 `publish_auth` / `play_auth` 钩子裁决发布与订阅；鉴权上下文
//! 的 `url_params` 来自 WT 会话 URL query（`WebTransportSession` 不透出
//! 请求头，由挂载层解析 query 后经
//! [`MoqSession::serve_with_params`] 传入——即"auth_params 走 WT 会话
//! query"）；拒绝时以 `ANNOUNCE_ERROR`/`SUBSCRIBE_ERROR` 透传
//! `AuthReject.status`（403/410）。其他协议端点的 AuthReject→403/410
//! HTTP 语义在此映射为 WT 会话内自定义错误码。

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use base64::Engine;
use quinn::RecvStream;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use super::auth::{AuthReject, MediaProtocol, MediaRequest};
use super::hub::{MediaHub, Publisher, Subscriber};
use super::packet::{Codec, CodecConfig, MediaPacket, TrackInfo};
use crate::server::{WebTransportSession, WebTransportStream};

/// 协议版本号（"POT1" ASCII）。potato 自研子集专用，刻意避开 MoQ draft
/// 的 `0xff0000xx` 版本区间，保证永不与公开 MoQ 实现误协商。
pub const PROTOCOL_VERSION: u64 = 0x50_4F_54_31;

/// CLIENT_SETUP：客户端携带支持版本列表发起协商
pub const MSG_CLIENT_SETUP: u64 = 0x01;
/// SERVER_SETUP：服务端回选定版本
pub const MSG_SERVER_SETUP: u64 = 0x02;
/// ANNOUNCE：客户端声明发布 path（载荷含本地 catalog）
pub const MSG_ANNOUNCE: u64 = 0x03;
/// ANNOUNCE_OK：发布通道建立（catalog 的 track id 为 hub 重分配值）
pub const MSG_ANNOUNCE_OK: u64 = 0x04;
/// ANNOUNCE_ERROR：发布被拒（鉴权 403/410、重复声明 409 等）
pub const MSG_ANNOUNCE_ERROR: u64 = 0x05;
/// UNANNOUNCE：客户端撤销发布（服务端 drop 发布句柄 = 流下线）
pub const MSG_UNANNOUNCE: u64 = 0x06;
/// SUBSCRIBE：客户端按 path 订阅
pub const MSG_SUBSCRIBE: u64 = 0x07;
/// SUBSCRIBE_OK：订阅建立（载荷含 hub 侧 catalog）
pub const MSG_SUBSCRIBE_OK: u64 = 0x08;
/// SUBSCRIBE_ERROR：订阅被拒（鉴权 403/410、流不存在等）
pub const MSG_SUBSCRIBE_ERROR: u64 = 0x09;
/// ERROR：致命错误（版本不匹配 406 / 帧损坏 400），随后关会话
pub const MSG_ERROR: u64 = 0x0A;

/// 帧损坏 / 字段非法 / catalog 解析失败
pub const ERR_BAD_REQUEST: u64 = 400;
/// 版本协商失败（无共同版本）
pub const ERR_VERSION_MISMATCH: u64 = 406;
/// 同一会话重复 ANNOUNCE
pub const ERR_ALREADY_ANNOUNCED: u64 = 409;
/// 内部错误
pub const ERR_INTERNAL: u64 = 500;

/// 单对象字节上限（对象流超限即整条丢弃，防长读占内存）
pub const MAX_OBJECT_BYTES: usize = 4 * 1024 * 1024;
/// 控制帧字节上限（catalog JSON 体积小，1MB 上限足够宽裕）
const MAX_CONTROL_FRAME_BYTES: usize = 1024 * 1024;
/// CLIENT_SETUP 版本列表条数上限
const MAX_SETUP_VERSIONS: u64 = 16;
/// 对象流整读超时：建连期 h3 层的 control/qpack 单向流会残留在 WT 会话
/// 的接受队列且保持打开（双方 h3 驱动在 WT 分发后即退役/冻结），读完整
/// 流必须带超时，超时即判为残留流丢弃
const OBJECT_STREAM_TIMEOUT: Duration = Duration::from_secs(5);

/// wire 解码错误（[`ControlMessage::decode_frame`] / [`MoqObject::decode`]）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoqError {
    /// 字节流在字段中途截断
    Truncated,
    /// 未知消息类型编号
    UnknownMessageType(u64),
    /// 帧尾存在多余字节（严格模式：帧长与字段总长不一致）
    TrailingBytes(usize),
    /// 字段非法（非 UTF-8 / 长度越界 / catalog JSON 损坏 / codec 未知）
    Invalid(&'static str),
}

impl fmt::Display for MoqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MoqError::Truncated => f.write_str("wire data truncated"),
            MoqError::UnknownMessageType(ty) => write!(f, "unknown message type {ty:#x}"),
            MoqError::TrailingBytes(n) => write!(f, "{n} trailing bytes after message"),
            MoqError::Invalid(what) => write!(f, "invalid field: {what}"),
        }
    }
}

impl std::error::Error for MoqError {}

// ---------------------------------------------------------------------------
// varint（RFC 9000 §16）
// ---------------------------------------------------------------------------

/// 追加 QUIC 可变长整数（首字节高 2 位声明总长：1/2/4/8 字节）
fn push_varint(value: u64, out: &mut Vec<u8>) {
    let (tag, len) = if value < 1 << 6 {
        (0u8, 1usize)
    } else if value < 1 << 14 {
        (0x40, 2)
    } else if value < 1 << 30 {
        (0x80, 4)
    } else {
        (0xC0, 8)
    };
    let bytes = value.to_be_bytes();
    let start = 8 - len;
    out.push(bytes[start] | tag);
    out.extend_from_slice(&bytes[start + 1..]);
}

/// 从切片解码 varint：返回（值，消耗字节数）；字节不足返回 None
fn decode_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let first = *buf.first()?;
    let len = match first >> 6 {
        0 => 1,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    if buf.len() < len {
        return None;
    }
    let mut value = (first & 0x3F) as u64;
    for b in &buf[1..len] {
        value = (value << 8) | u64::from(*b);
    }
    Some((value, len))
}

/// 字段级解码游标（严格模式：任何越界 / 帧尾剩余都报错）
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn varint(&mut self) -> Result<u64, MoqError> {
        let (value, n) = decode_varint(&self.buf[self.pos..]).ok_or(MoqError::Truncated)?;
        self.pos += n;
        Ok(value)
    }

    fn u8(&mut self) -> Result<u8, MoqError> {
        let b = *self.buf.get(self.pos).ok_or(MoqError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], MoqError> {
        if n > self.buf.len() - self.pos {
            return Err(MoqError::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// `[varint 字节长][载荷]`；长度上限 [`MAX_OBJECT_BYTES`] 防病态分配
    fn blob(&mut self) -> Result<Vec<u8>, MoqError> {
        let n = self.varint()?;
        let n = usize::try_from(n).map_err(|_| MoqError::Invalid("length overflow"))?;
        if n > MAX_OBJECT_BYTES {
            return Err(MoqError::Invalid("blob too large"));
        }
        Ok(self.take(n)?.to_vec())
    }

    /// `[varint 字节长][UTF-8]`
    fn string(&mut self) -> Result<String, MoqError> {
        let raw = self.blob()?;
        String::from_utf8(raw).map_err(|_| MoqError::Invalid("utf8 string"))
    }
}

// ---------------------------------------------------------------------------
// catalog（简化 JSON）
// ---------------------------------------------------------------------------

/// catalog 中的单轨道描述
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogTrack {
    /// 轨道 id：ANNOUNCE 载荷里为发布端本地占位 id，ANNOUNCE_OK /
    /// SUBSCRIBE_OK 载荷里为 hub 重分配后的权威 id（对象头使用该值）
    pub track_id: u32,
    /// 轨道类别："video" / "audio"
    pub kind: String,
    /// 编解码器："h264" / "h265" / "av1" / "aac" / "opus" / "mp3"
    pub codec: String,
    /// 解码配置（avcC / hvcC / AudioSpecificConfig / OpusHead），
    /// base64 标准编码
    #[serde(default)]
    pub config: String,
}

/// catalog：path ↔ 轨道（track id / 编码信息）映射的简化 JSON 形态
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    /// 流路径 "app/stream"
    pub path: String,
    /// 轨道列表
    pub tracks: Vec<CatalogTrack>,
}

/// 编解码器 → 小写字符串（与 [`super::packet::Codec`] 一一对应）
fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::H265 => "h265",
        Codec::Av1 => "av1",
        Codec::Aac => "aac",
        Codec::Opus => "opus",
        Codec::Mp3 => "mp3",
    }
}

/// 小写字符串 → 编解码器；未知返回 None
fn parse_codec(name: &str) -> Option<Codec> {
    match name {
        "h264" => Some(Codec::H264),
        "h265" => Some(Codec::H265),
        "av1" => Some(Codec::Av1),
        "aac" => Some(Codec::Aac),
        "opus" => Some(Codec::Opus),
        "mp3" => Some(Codec::Mp3),
        _ => None,
    }
}

/// 由 hub 轨道表快照构造 catalog（track id 即 hub 权威 id）。
/// 发布端声明本地轨道、订阅端解析下行对象时均可复用。
pub fn catalog_from_tracks(path: &str, tracks: &[TrackInfo]) -> Catalog {
    Catalog {
        path: path.to_string(),
        tracks: tracks
            .iter()
            .map(|t| CatalogTrack {
                track_id: t.track_id,
                kind: t.kind.as_str().to_string(),
                codec: codec_name(t.codec).to_string(),
                config: base64::engine::general_purpose::STANDARD.encode(&t.config),
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// 控制消息
// ---------------------------------------------------------------------------

/// MoQ 控制消息（帧层编解码见模块文档 wire 格式表）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlMessage {
    /// 客户端支持的版本列表（首条消息必须为此）
    ClientSetup {
        /// 支持的协议版本
        versions: Vec<u64>,
    },
    /// 服务端选定版本
    ServerSetup {
        /// 选定的协议版本
        version: u64,
    },
    /// 声明发布 path；catalog 为发布端本地轨道描述
    Announce {
        /// 流路径 "app/stream"
        path: String,
        /// 发布端本地轨道描述（track id 仅为占位）
        catalog: Catalog,
    },
    /// 发布通道建立；catalog 为 hub 重分配后的权威轨道表
    AnnounceOk {
        /// hub 侧轨道表
        catalog: Catalog,
    },
    /// 发布被拒
    AnnounceError {
        /// 错误码（HTTP 语义：403/410 鉴权、409 重复声明、400 catalog 坏）
        code: u64,
        /// 拒绝原因
        reason: String,
    },
    /// 撤销发布
    Unannounce {
        /// 流路径
        path: String,
    },
    /// 订阅请求
    Subscribe {
        /// 客户端自选的订阅标识（应答原样回带）
        subscribe_id: u64,
        /// 流路径
        path: String,
    },
    /// 订阅建立
    SubscribeOk {
        /// 对应请求的订阅标识
        subscribe_id: u64,
        /// hub 侧权威轨道表
        catalog: Catalog,
    },
    /// 订阅被拒
    SubscribeError {
        /// 对应请求的订阅标识
        subscribe_id: u64,
        /// 错误码（HTTP 语义：403/410 透传 hub 鉴权语义）
        code: u64,
        /// 拒绝原因
        reason: String,
    },
    /// 致命错误：版本不匹配 / 帧损坏；发送方随即关会话
    Error {
        /// 错误码
        code: u64,
        /// 错误说明
        reason: String,
    },
}

impl ControlMessage {
    /// 消息类型编号（wire 帧的类型字段）
    fn msg_type(&self) -> u64 {
        match self {
            ControlMessage::ClientSetup { .. } => MSG_CLIENT_SETUP,
            ControlMessage::ServerSetup { .. } => MSG_SERVER_SETUP,
            ControlMessage::Announce { .. } => MSG_ANNOUNCE,
            ControlMessage::AnnounceOk { .. } => MSG_ANNOUNCE_OK,
            ControlMessage::AnnounceError { .. } => MSG_ANNOUNCE_ERROR,
            ControlMessage::Unannounce { .. } => MSG_UNANNOUNCE,
            ControlMessage::Subscribe { .. } => MSG_SUBSCRIBE,
            ControlMessage::SubscribeOk { .. } => MSG_SUBSCRIBE_OK,
            ControlMessage::SubscribeError { .. } => MSG_SUBSCRIBE_ERROR,
            ControlMessage::Error { .. } => MSG_ERROR,
        }
    }

    /// 编码载荷体（不含帧长前缀与类型字节）
    fn encode_body(&self, out: &mut Vec<u8>) {
        match self {
            ControlMessage::ClientSetup { versions } => {
                push_varint(versions.len() as u64, out);
                for v in versions {
                    push_varint(*v, out);
                }
            }
            ControlMessage::ServerSetup { version } => {
                push_varint(*version, out);
            }
            ControlMessage::Announce { path, catalog } => {
                push_string(path, out);
                push_blob(&catalog_json(catalog), out);
            }
            ControlMessage::AnnounceOk { catalog } => {
                push_blob(&catalog_json(catalog), out);
            }
            ControlMessage::AnnounceError { code, reason }
            | ControlMessage::Error { code, reason } => {
                push_varint(*code, out);
                push_string(reason, out);
            }
            ControlMessage::Unannounce { path } => {
                push_string(path, out);
            }
            ControlMessage::Subscribe {
                subscribe_id,
                path,
            } => {
                push_varint(*subscribe_id, out);
                push_string(path, out);
            }
            ControlMessage::SubscribeOk {
                subscribe_id,
                catalog,
            } => {
                push_varint(*subscribe_id, out);
                push_blob(&catalog_json(catalog), out);
            }
            ControlMessage::SubscribeError {
                subscribe_id,
                code,
                reason,
            } => {
                push_varint(*subscribe_id, out);
                push_varint(*code, out);
                push_string(reason, out);
            }
        }
    }

    /// 编码为完整 wire 帧：`[varint 帧长][varint 类型][载荷]`
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(16);
        push_varint(self.msg_type(), &mut body);
        self.encode_body(&mut body);
        let mut frame = Vec::with_capacity(body.len() + 5);
        push_varint(body.len() as u64, &mut frame);
        frame.extend_from_slice(&body);
        frame
    }

    /// 严格解码单个 wire 帧体（`[varint 类型][载荷]`，不含帧长前缀）：
    /// 类型未知返回 [`MoqError::UnknownMessageType`]，帧尾多余字节返回
    /// [`MoqError::TrailingBytes`]
    pub fn decode_frame(frame: &[u8]) -> Result<Self, MoqError> {
        let mut c = Cursor::new(frame);
        let ty = c.varint()?;
        let msg = match ty {
            MSG_CLIENT_SETUP => {
                let n = c.varint()?;
                if n > MAX_SETUP_VERSIONS {
                    return Err(MoqError::Invalid("too many versions"));
                }
                let mut versions = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    versions.push(c.varint()?);
                }
                ControlMessage::ClientSetup { versions }
            }
            MSG_SERVER_SETUP => ControlMessage::ServerSetup {
                version: c.varint()?,
            },
            MSG_ANNOUNCE => {
                let path = c.string()?;
                let catalog = parse_catalog(&c.blob()?)?;
                ControlMessage::Announce { path, catalog }
            }
            MSG_ANNOUNCE_OK => {
                let catalog = parse_catalog(&c.blob()?)?;
                ControlMessage::AnnounceOk { catalog }
            }
            MSG_ANNOUNCE_ERROR => {
                let code = c.varint()?;
                let reason = c.string()?;
                ControlMessage::AnnounceError { code, reason }
            }
            MSG_UNANNOUNCE => {
                let path = c.string()?;
                ControlMessage::Unannounce { path }
            }
            MSG_SUBSCRIBE => {
                let subscribe_id = c.varint()?;
                let path = c.string()?;
                ControlMessage::Subscribe {
                    subscribe_id,
                    path,
                }
            }
            MSG_SUBSCRIBE_OK => {
                let subscribe_id = c.varint()?;
                let catalog = parse_catalog(&c.blob()?)?;
                ControlMessage::SubscribeOk {
                    subscribe_id,
                    catalog,
                }
            }
            MSG_SUBSCRIBE_ERROR => {
                let subscribe_id = c.varint()?;
                let code = c.varint()?;
                let reason = c.string()?;
                ControlMessage::SubscribeError {
                    subscribe_id,
                    code,
                    reason,
                }
            }
            MSG_ERROR => {
                let code = c.varint()?;
                let reason = c.string()?;
                ControlMessage::Error { code, reason }
            }
            _ => return Err(MoqError::UnknownMessageType(ty)),
        };
        let trailing = frame.len() - c.pos;
        if trailing != 0 {
            return Err(MoqError::TrailingBytes(trailing));
        }
        Ok(msg)
    }
}

/// 追加 `[varint 字节长][UTF-8]`
fn push_string(s: &str, out: &mut Vec<u8>) {
    push_blob(s.as_bytes(), out);
}

/// 追加 `[varint 字节长][载荷]`
fn push_blob(data: &[u8], out: &mut Vec<u8>) {
    push_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

/// catalog → 紧凑 JSON 字节
fn catalog_json(catalog: &Catalog) -> Vec<u8> {
    serde_json::to_vec(catalog).unwrap_or_else(|_| Vec::new())
}

/// catalog JSON 字节 → [`Catalog`]；损坏返回 [`MoqError::Invalid`]
fn parse_catalog(bytes: &[u8]) -> Result<Catalog, MoqError> {
    serde_json::from_slice(bytes).map_err(|_| MoqError::Invalid("catalog json"))
}

// ---------------------------------------------------------------------------
// 对象面
// ---------------------------------------------------------------------------

/// 单个媒体对象（发布端上行与服务端下发的统一形态）
///
/// wire 形态（独占一条单向流，流 EOF 即对象边界）：
/// `[varint track_id][varint 毫秒时间戳][u8 flags][varint 载荷长][载荷]`；
/// flags 仅 bit0 有意义（1 = 关键帧），其余位保留、编码时恒置 0。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoqObject {
    /// 轨道 id（hub 权威 id，来自 ANNOUNCE_OK / SUBSCRIBE_OK catalog）
    pub track_id: u32,
    /// 时间戳（毫秒，发布侧保证单调）
    pub timestamp_ms: u64,
    /// 是否关键帧（仅视频轨有意义）
    pub keyframe: bool,
    /// 媒体载荷（形态同 [`MediaPacket`]：视频 Annex B、AAC/Opus 裸帧）
    pub payload: Vec<u8>,
}

impl MoqObject {
    /// 由 hub 媒体消息构造下发对象
    pub fn from_media_packet(packet: &MediaPacket) -> Self {
        Self {
            track_id: packet.track_id,
            timestamp_ms: packet.timestamp_ms,
            keyframe: packet.keyframe,
            payload: packet.payload.clone(),
        }
    }

    /// 还原为 hub 媒体消息（订阅端入库/播放前使用）
    pub fn to_media_packet(&self) -> MediaPacket {
        MediaPacket {
            track_id: self.track_id,
            timestamp_ms: self.timestamp_ms,
            keyframe: self.keyframe,
            payload: self.payload.clone(),
        }
    }

    /// 编码对象体（独占流形态，写入后须 finish 关流）
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.payload.len() + 16);
        push_varint(u64::from(self.track_id), &mut out);
        push_varint(self.timestamp_ms, &mut out);
        out.push(u8::from(self.keyframe));
        push_varint(self.payload.len() as u64, &mut out);
        out.extend_from_slice(&self.payload);
        out
    }

    /// 严格解码对象体：flags 保留位非零、载荷长度不符、帧尾多余字节均报错
    pub fn decode(buf: &[u8]) -> Result<Self, MoqError> {
        let mut c = Cursor::new(buf);
        let track_id = c.varint()?;
        let timestamp_ms = c.varint()?;
        let flags = c.u8()?;
        if flags & 0xFE != 0 {
            return Err(MoqError::Invalid("reserved flag bits set"));
        }
        let payload = c.blob()?;
        let track_id = u32::try_from(track_id).map_err(|_| MoqError::Invalid("track id range"))?;
        let trailing = buf.len() - c.pos;
        if trailing != 0 {
            return Err(MoqError::TrailingBytes(trailing));
        }
        Ok(Self {
            track_id,
            timestamp_ms,
            keyframe: flags & 0x01 != 0,
            payload,
        })
    }
}

// ---------------------------------------------------------------------------
// 客户端侧帧收发助手（测试与 potato-to-potato 客户端复用）
// ---------------------------------------------------------------------------

/// 向双向流的发送半部写一条控制帧（裸 quinn 形态，potato 服务端 WT 为
/// 裸直通，无会话头封装）
pub async fn write_control_frame(
    send: &mut quinn::SendStream,
    msg: &ControlMessage,
) -> anyhow::Result<()> {
    let frame = msg.encode_frame();
    send.write_all(&frame)
        .await
        .map_err(|e| anyhow!("moq control frame write failed: {e}"))
}

/// 从双向流的接收半部读一条控制帧。`Ok(None)` = 帧边界的干净 EOF（会话
/// 结束）；帧长越界 / 帧中途截断均报错。
pub async fn read_control_frame(recv: &mut RecvStream) -> anyhow::Result<Option<ControlMessage>> {
    let len = match read_stream_varint(recv).await? {
        Some(len) => len,
        None => return Ok(None),
    };
    let len = usize::try_from(len).map_err(|_| anyhow!("moq frame length overflow"))?;
    if len > MAX_CONTROL_FRAME_BYTES {
        return Err(anyhow!("moq control frame too large: {len}"));
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body)
        .await
        .map_err(|e| anyhow!("moq frame body read failed: {e}"))?;
    Ok(Some(ControlMessage::decode_frame(&body)?))
}

/// 从裸 quinn 接收流读一个 varint。`Ok(None)` = varint 边界干净 EOF。
async fn read_stream_varint(recv: &mut RecvStream) -> anyhow::Result<Option<u64>> {
    let mut first = [0u8; 1];
    match recv.read_exact(&mut first).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(_)) => return Ok(None),
        Err(e) => return Err(anyhow!("moq varint read failed: {e}")),
    }
    let len = match first[0] >> 6 {
        0 => 1usize,
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut rest = [0u8; 7];
    if len > 1 {
        recv.read_exact(&mut rest[..len - 1])
            .await
            .map_err(|e| anyhow!("moq varint read failed: {e}"))?;
    }
    let mut value = u64::from(first[0] & 0x3F);
    for i in 1..len {
        value = (value << 8) | u64::from(rest[i - 1]);
    }
    Ok(Some(value))
}

// ---------------------------------------------------------------------------
// 服务端会话
// ---------------------------------------------------------------------------

/// MoQ 服务端会话入口（自由函数形态的结构体命名空间）。
///
/// 用法：WT 挂载层把会话转交本入口——
/// `ctx.use_webtransport("/moq", |s| async { let _ = MoqSession::serve_with_params(s, &hub, params).await; })`。
/// 会话内完成 SETUP 协商、ANNOUNCE（hub publish）/SUBSCRIBE（hub
/// subscribe）信令与对象泵推；会话结束（控制流 EOF / 客户端关闭）即
/// 发布下线、订阅泵自灭。
pub struct MoqSession;

/// 会话内可变状态
struct MoqSessionCore {
    /// WT 会话（Arc 分享给订阅泵任务）
    session: Arc<WebTransportSession>,
    /// 流媒体总线
    hub: MediaHub,
    /// WT 会话 query 解析出的鉴权参数（挂载层传入）
    url_params: HashMap<String, String>,
    /// 已建立的发布句柄（ANNOUNCE 建立、UNANNOUNCE/会话结束撤销）
    publisher: Option<Arc<Publisher>>,
    /// 发布中的流路径
    publisher_path: String,
}

/// 控制流分块读取缓冲：[`WebTransportStream`] 按 chunk 送达，帧解析需
/// 按字节精确取用；`eof` 置位后缓冲不足即区分"边界干净 EOF"与"帧中途
/// 截断"
#[derive(Default)]
struct ControlBuf {
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl ControlBuf {
    /// 精确取 n 字节。`Ok(None)` = n 为 0 起点处的帧边界干净 EOF；
    /// 帧中途 EOF 报错。
    async fn take(&mut self, stream: &mut WebTransportStream, n: usize) -> anyhow::Result<Option<Vec<u8>>> {
        while self.buf.len() - self.pos < n {
            if self.eof {
                if self.pos == self.buf.len() {
                    return Ok(None);
                }
                return Err(anyhow!("moq control frame truncated"));
            }
            match stream.recv().await {
                Ok(Some(chunk)) => self.buf.extend_from_slice(&chunk),
                Ok(None) => self.eof = true,
                Err(e) => return Err(anyhow!("moq control stream read failed: {e}")),
            }
        }
        let out = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        // 读点追平即整体收缩，长会话不积内存
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        Ok(Some(out))
    }

    /// 读一个 varint。`Ok(None)` = 帧边界干净 EOF
    async fn read_varint(&mut self, stream: &mut WebTransportStream) -> anyhow::Result<Option<u64>> {
        let Some(first) = self.take(stream, 1).await? else {
            return Ok(None);
        };
        let len = match first[0] >> 6 {
            0 => 1usize,
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let rest = if len > 1 {
            self.take(stream, len - 1)
                .await?
                .ok_or_else(|| anyhow!("moq control frame truncated"))?
        } else {
            Vec::new()
        };
        let mut value = u64::from(first[0] & 0x3F);
        for b in &rest {
            value = (value << 8) | u64::from(*b);
        }
        Ok(Some(value))
    }

    /// 读一条完整控制帧并严格解码。`Ok(None)` = 帧边界干净 EOF
    async fn read_frame(
        &mut self,
        stream: &mut WebTransportStream,
    ) -> anyhow::Result<Option<ControlMessage>> {
        let Some(len) = self.read_varint(stream).await? else {
            return Ok(None);
        };
        let len = usize::try_from(len).map_err(|_| anyhow!("moq frame length overflow"))?;
        if len > MAX_CONTROL_FRAME_BYTES {
            return Err(anyhow!("moq control frame too large: {len}"));
        }
        let Some(body) = self.take(stream, len).await? else {
            return Err(anyhow!("moq control frame truncated"));
        };
        Ok(Some(ControlMessage::decode_frame(&body)?))
    }
}

impl MoqSession {
    /// 处理一个 MoQ WT 会话（无鉴权参数：hub 钩子收到的 url_params 为空）
    pub async fn serve(session: WebTransportSession, hub: &MediaHub) -> anyhow::Result<()> {
        Self::serve_with_params(session, hub, HashMap::new()).await
    }

    /// 处理一个 MoQ WT 会话（携带鉴权参数）。
    ///
    /// `url_params` 语义为 WT 会话 URL 的 query 解析结果（如
    /// `MediaRequest::parse_query`）——"auth_params 走 WT 会话 query"；
    /// `WebTransportSession` 当前不透出 CONNECT 请求头，故由挂载层代解
    /// 后传入。
    pub async fn serve_with_params(
        session: WebTransportSession,
        hub: &MediaHub,
        url_params: HashMap<String, String>,
    ) -> anyhow::Result<()> {
        let session = Arc::new(session);
        // 控制流 = 客户端建连后打开的首条双向流（h3 层的 CONNECT 流已被
        // 服务端 h3 层消费，不会出现在裸 quinn 的接受队列）
        let Some(mut control) = session.accept_bi().await? else {
            return Err(anyhow!("moq session closed before control stream"));
        };

        // —— SETUP 握手：首帧必须 CLIENT_SETUP，版本不匹配回 ERROR 并关会话
        let mut cbuf = ControlBuf::default();
        let first = match cbuf.read_frame(&mut control).await? {
            Some(msg) => msg,
            None => return Err(anyhow!("moq client closed before CLIENT_SETUP")),
        };
        let versions = match first {
            ControlMessage::ClientSetup { versions } => versions,
            _ => {
                session.close(u32::try_from(ERR_BAD_REQUEST).unwrap_or(400), "first message must be CLIENT_SETUP");
                return Err(anyhow!("moq: expected CLIENT_SETUP, got {}", first.msg_type()));
            }
        };
        if !versions.contains(&PROTOCOL_VERSION) {
            let err = ControlMessage::Error {
                code: ERR_VERSION_MISMATCH,
                reason: format!("no common version (server supports {PROTOCOL_VERSION:#x})"),
            };
            let _ = control.send(&err.encode_frame()).await;
            // 给 ERROR 帧留一个刷出窗口：quinn close() 立即进入 draining，
            // 未确认的在途包不再重传，紧贴 close 的写包可能整包丢弃
            tokio::time::sleep(Duration::from_millis(100)).await;
            session.close(
                u32::try_from(ERR_VERSION_MISMATCH).unwrap_or(406),
                "moq version mismatch",
            );
            return Err(anyhow!(
                "moq: no common version, client offered {versions:?}"
            ));
        }
        send_control(&mut control, &ControlMessage::ServerSetup {
            version: PROTOCOL_VERSION,
        })
        .await;

        // —— 主循环：控制信令与对象流接受并发
        let mut core = MoqSessionCore {
            session: session.clone(),
            hub: hub.clone(),
            url_params,
            publisher: None,
            publisher_path: String::new(),
        };
        loop {
            tokio::select! {
                frame = cbuf.read_frame(&mut control) => match frame {
                    Ok(Some(msg)) => {
                        if !core.handle_control(msg, &mut control).await {
                            break;
                        }
                    }
                    // 控制流 EOF：会话正常结束
                    Ok(None) => break,
                    Err(e) => return Err(e),
                },
                uni = session.accept_uni() => match uni {
                    // 每条对象流独立任务消化；建连期 h3 残留流由任务内
                    // 超时整读自然淘汰，不阻塞主循环
                    Ok(Some(recv)) => {
                        let publisher = core.publisher.clone();
                        tokio::spawn(ingest_object_stream(recv, publisher));
                    }
                    Ok(None) => break,
                    Err(_) => break,
                },
            }
        }
        // 确定性下线：撤销发布句柄（订阅泵随 hub 通道关闭自灭）
        core.publisher = None;
        Ok(())
    }
}

impl MoqSessionCore {
    /// 处理一条控制信令。返回 false = 终止会话。
    ///
    /// 帧可解析但类型未知 / 方向不符（如服务端收到 ANNOUNCE_OK）：凭帧长
    /// 前缀静默跳过，保持前向可扩展。
    async fn handle_control(&mut self, msg: ControlMessage, control: &mut WebTransportStream) -> bool {
        match msg {
            ControlMessage::Announce { path, catalog } => {
                self.handle_announce(path, catalog, control).await
            }
            ControlMessage::Unannounce { path } => {
                if self.publisher_path == path {
                    // drop 发布句柄 = hub 侧流下线
                    self.publisher = None;
                    self.publisher_path.clear();
                }
                true
            }
            ControlMessage::Subscribe { subscribe_id, path } => {
                self.handle_subscribe(subscribe_id, path, control).await
            }
            // 对端主动报错：会话终止
            ControlMessage::Error { code, reason } => {
                let _ = (code, reason);
                false
            }
            // 其余（未知类型 / 下行方向误入）：静默跳过
            _ => true,
        }
    }

    /// ANNOUNCE：hub publish → 注册轨道 → 回 ANNOUNCE_OK（hub 权威
    /// catalog）；鉴权/重复声明/catalog 非法回 ANNOUNCE_ERROR（会话保留）
    async fn handle_announce(
        &mut self,
        path: String,
        catalog: Catalog,
        control: &mut WebTransportStream,
    ) -> bool {
        if self.publisher.is_some() {
            send_control(control, &ControlMessage::AnnounceError {
                code: ERR_ALREADY_ANNOUNCED,
                reason: "session already publishing".to_string(),
            })
            .await;
            return true;
        }
        let mut req = MediaRequest::publish(&path, MediaProtocol::Moq);
        req.url_params = self.url_params.clone();
        req.remote_addr = Some(self.session.remote_addr());
        match self.hub.publish(&req).await {
            Ok(publisher) => {
                let mut tracks = Vec::with_capacity(catalog.tracks.len());
                for t in &catalog.tracks {
                    let Some(codec) = parse_codec(&t.codec) else {
                        send_control(control, &ControlMessage::AnnounceError {
                            code: ERR_BAD_REQUEST,
                            reason: format!("unknown codec {:?}", t.codec),
                        })
                        .await;
                        // 发布句柄就地丢弃 = hub 侧下线，会话保留
                        return true;
                    };
                    let config = match base64::engine::general_purpose::STANDARD.decode(&t.config) {
                        Ok(config) => config,
                        Err(_) => {
                            send_control(control, &ControlMessage::AnnounceError {
                                code: ERR_BAD_REQUEST,
                                reason: format!("invalid base64 config for track {}", t.track_id),
                            })
                            .await;
                            return true;
                        }
                    };
                    let track_id = publisher
                        .add_track(CodecConfig {
                            kind: codec.kind(),
                            codec,
                            config,
                        })
                        .await;
                    tracks.push(CatalogTrack {
                        track_id,
                        kind: codec.kind().as_str().to_string(),
                        codec: codec_name(codec).to_string(),
                        config: t.config.clone(),
                    });
                }
                self.publisher = Some(Arc::new(publisher));
                self.publisher_path = path.clone();
                send_control(control, &ControlMessage::AnnounceOk {
                    catalog: Catalog { path, tracks },
                })
                .await;
                true
            }
            Err(reject) => {
                send_announce_reject(control, reject).await;
                true
            }
        }
    }

    /// SUBSCRIBE：hub subscribe → 回 SUBSCRIBE_OK（权威 catalog）并启动
    /// 对象泵；鉴权/流不存在回 SUBSCRIBE_ERROR
    async fn handle_subscribe(
        &mut self,
        subscribe_id: u64,
        path: String,
        control: &mut WebTransportStream,
    ) -> bool {
        let mut req = MediaRequest::play(&path, MediaProtocol::Moq);
        req.url_params = self.url_params.clone();
        req.remote_addr = Some(self.session.remote_addr());
        match self.hub.subscribe(&req).await {
            Ok(subscriber) => {
                let catalog = catalog_from_tracks(&path, &subscriber.tracks());
                send_control(control, &ControlMessage::SubscribeOk {
                    subscribe_id,
                    catalog: catalog.clone(),
                })
                .await;
                // 对象泵：hub 包 → WT 单向流逐对象下发（任务随通道关闭 /
                // 连接断开自灭）
                let session = self.session.clone();
                tokio::spawn(pump_subscriber(session, subscriber));
                true
            }
            Err(reject) => {
                send_control(control, &ControlMessage::SubscribeError {
                    subscribe_id,
                    code: u64::from(reject.status),
                    reason: reject.reason.clone(),
                })
                .await;
                true
            }
        }
    }
}

/// 发送一条控制帧（写失败 = 连接已断，读侧随后自然收尾，静默处理）
async fn send_control(control: &mut WebTransportStream, msg: &ControlMessage) {
    let frame = msg.encode_frame();
    let _ = control.send(&frame).await;
}

/// 发布被拒：透传 hub `AuthReject` 语义（403 无效 / 410 过期）
async fn send_announce_reject(control: &mut WebTransportStream, reject: AuthReject) {
    send_control(control, &ControlMessage::AnnounceError {
        code: u64::from(reject.status),
        reason: reject.reason,
    })
    .await;
}

/// 消化一条上行对象流：整读（带超时淘汰 h3 残留流）→ 严格解码 → 注入
/// hub 发布通道。解析失败 / 未 ANNOUNCE 即推对象 / 流超限一律静默丢弃。
async fn ingest_object_stream(mut recv: RecvStream, publisher: Option<Arc<Publisher>>) {
    let data = match timeout(OBJECT_STREAM_TIMEOUT, recv.read_to_end(MAX_OBJECT_BYTES)).await {
        Ok(Ok(data)) => data,
        // 超时（残留 h3 控制流保持打开）/ 读错误 / 超限：整条丢弃
        _ => return,
    };
    if data.is_empty() {
        return;
    }
    let Ok(obj) = MoqObject::decode(&data) else {
        return;
    };
    let Some(publisher) = publisher else {
        return;
    };
    publisher.send(obj.to_media_packet()).await;
}

/// 订阅对象泵：hub 包 → WT 单向流逐对象下发（每对象一条流，写完即
/// finish）。通道关闭（发布下线/被断开）或连接断开即退出。
async fn pump_subscriber(session: Arc<WebTransportSession>, mut subscriber: Subscriber) {
    loop {
        let Some(packet) = subscriber.recv().await else {
            break;
        };
        let data = MoqObject::from_media_packet(&packet).encode();
        let Ok(mut send) = session.open_uni().await else {
            break;
        };
        if send.write_all(&data).await.is_err() {
            break;
        }
        let _ = send.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// varint：各长度档往返 + 消耗字节数正确
    #[test]
    fn varint_roundtrip() {
        for v in [
            0u64,
            63,
            64,
            16_383,
            16_384,
            (1u64 << 30) - 1,
            1u64 << 30,
            u64::from(u32::MAX),
            1u64 << 56,
            // QUIC varint 上限为 62 位整数（RFC 9000 §16）
            (1u64 << 62) - 1,
        ] {
            let mut out = Vec::new();
            push_varint(v, &mut out);
            let (decoded, n) = decode_varint(&out).unwrap_or_else(|| panic!("decode {v}"));
            assert_eq!(decoded, v);
            assert_eq!(n, out.len(), "varint of {v} must be tightly encoded");
        }
        // 截断不 panic
        assert!(decode_varint(&[0x80]).is_none());
        assert!(decode_varint(&[]).is_none());
    }

    /// 全部控制消息类型帧编码/严格解码往返
    #[test]
    fn control_frame_roundtrip() {
        let msgs = vec![
            ControlMessage::ClientSetup {
                versions: vec![PROTOCOL_VERSION, 0xFF0000B7],
            },
            ControlMessage::ServerSetup {
                version: PROTOCOL_VERSION,
            },
            ControlMessage::Announce {
                path: "live/test".to_string(),
                catalog: Catalog {
                    path: "live/test".to_string(),
                    tracks: vec![CatalogTrack {
                        track_id: 9,
                        kind: "video".to_string(),
                        codec: "h264".to_string(),
                        config: "AQID".to_string(),
                    }],
                },
            },
            ControlMessage::AnnounceOk {
                catalog: Catalog {
                    path: "live/test".to_string(),
                    tracks: Vec::new(),
                },
            },
            ControlMessage::AnnounceError {
                code: 403,
                reason: "bad token".to_string(),
            },
            ControlMessage::Unannounce {
                path: "live/test".to_string(),
            },
            ControlMessage::Subscribe {
                subscribe_id: 7,
                path: "live/test".to_string(),
            },
            ControlMessage::SubscribeOk {
                subscribe_id: 7,
                catalog: Catalog {
                    path: "live/test".to_string(),
                    tracks: Vec::new(),
                },
            },
            ControlMessage::SubscribeError {
                subscribe_id: 7,
                code: 410,
                reason: "expired".to_string(),
            },
            ControlMessage::Error {
                code: ERR_VERSION_MISMATCH,
                reason: "no common version".to_string(),
            },
        ];
        for msg in msgs {
            let frame = msg.encode_frame();
            // 帧长前缀与实际体长一致（跳帧可行性）
            let (declared, n) = decode_varint(&frame).unwrap();
            assert_eq!(declared as usize, frame.len() - n);
            assert_eq!(ControlMessage::decode_frame(&frame[n..]), Ok(msg));
        }
    }

    /// 帧解码严格性：截断 / 未知类型 / 帧尾多余字节
    #[test]
    fn decode_frame_rejects_bad_input() {
        let frame = ControlMessage::ServerSetup {
            version: PROTOCOL_VERSION,
        }
        .encode_frame();
        // 截断
        assert_eq!(
            ControlMessage::decode_frame(&frame[..frame.len() - 1]),
            Err(MoqError::Truncated)
        );
        // 未知类型（单字节 varint 类型号 63，帧内无载荷）
        assert_eq!(
            ControlMessage::decode_frame(&[0x3F]),
            Err(MoqError::UnknownMessageType(63))
        );
        // 帧尾多余字节
        let mut padded = frame.clone();
        padded.push(0xFF);
        let (_, n) = decode_varint(&padded).unwrap();
        assert_eq!(
            ControlMessage::decode_frame(&padded[n..]),
            Err(MoqError::TrailingBytes(1))
        );
        // SETUP 版本数超上限
        let mut body = Vec::new();
        push_varint(MSG_CLIENT_SETUP, &mut body);
        push_varint(MAX_SETUP_VERSIONS + 1, &mut body);
        assert_eq!(
            ControlMessage::decode_frame(&body),
            Err(MoqError::Invalid("too many versions"))
        );
    }

    /// 对象编解码往返 + 严格性 + MediaPacket 互转
    #[test]
    fn object_roundtrip() {
        let obj = MoqObject {
            track_id: 1,
            timestamp_ms: 123_456,
            keyframe: true,
            payload: vec![0, 0, 0, 1, 0x65, 1, 2, 3],
        };
        assert_eq!(MoqObject::decode(&obj.encode()), Ok(obj.clone()));
        // 非 8 字节 track id 段也走通（varint 多字节形态）
        let big = MoqObject {
            track_id: 4_000_000,
            timestamp_ms: u64::from(u32::MAX) + 1,
            keyframe: false,
            payload: b"x".to_vec(),
        };
        assert_eq!(MoqObject::decode(&big.encode()), Ok(big.clone()));

        // MediaPacket 互转
        let packet = MediaPacket {
            track_id: 2,
            timestamp_ms: 66,
            keyframe: false,
            payload: b"abc".to_vec(),
        };
        assert_eq!(
            MoqObject::from_media_packet(&packet).to_media_packet().payload,
            packet.payload
        );

        // flags 保留位非零拒绝
        let mut raw = Vec::new();
        push_varint(1, &mut raw);
        push_varint(0, &mut raw);
        raw.push(0x02);
        push_varint(0, &mut raw);
        assert_eq!(
            MoqObject::decode(&raw),
            Err(MoqError::Invalid("reserved flag bits set"))
        );
        // 载荷长度不符（声明 3 实有 1）
        let mut raw = Vec::new();
        push_varint(1, &mut raw);
        push_varint(0, &mut raw);
        raw.push(0);
        push_varint(3, &mut raw);
        raw.push(b'x');
        assert_eq!(MoqObject::decode(&raw), Err(MoqError::Truncated));
        // 帧尾多余字节
        let mut padded = obj.encode();
        padded.push(0xAA);
        assert_eq!(MoqObject::decode(&padded), Err(MoqError::TrailingBytes(1)));
    }

    /// catalog：hub 轨道表 → JSON → 解析往返（config base64 往返一致）
    #[test]
    fn catalog_json_roundtrip() {
        let tracks = vec![
            TrackInfo {
                track_id: 1,
                kind: super::super::packet::TrackKind::Video,
                codec: Codec::H264,
                config: vec![1, 2, 3, 250, 251],
            },
            TrackInfo {
                track_id: 2,
                kind: super::super::packet::TrackKind::Audio,
                codec: Codec::Aac,
                config: vec![0x12, 0x10],
            },
        ];
        let catalog = catalog_from_tracks("live/test", &tracks);
        assert_eq!(catalog.path, "live/test");
        let json = catalog_json(&catalog);
        assert_eq!(parse_catalog(&json), Ok(catalog.clone()));
        assert_eq!(catalog.tracks[0].kind, "video");
        assert_eq!(catalog.tracks[0].codec, "h264");
        // config base64 解回原字节
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&catalog.tracks[0].config)
            .unwrap_or_default();
        assert_eq!(decoded, vec![1, 2, 3, 250, 251]);
        // 损坏 JSON 拒绝
        assert_eq!(parse_catalog(b"{oops"), Err(MoqError::Invalid("catalog json")));
    }
}
