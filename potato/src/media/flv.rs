//! FLV 封装层：FLV tag 层 + [`MediaPacket`] 双向封装（Mux/Demux，含
//! Enhanced-RTMP）+ HTTP-FLV / WS-FLV 拉流端点。
//!
//! 字节形态口径：
//! - **经典形态**按 Adobe「Video File Format Specification Version 10」
//!   （FLV spec）：
//!   - video tag body 首字节 = FrameType(UB[4]) | CodecID(UB[4])，
//!     FrameType 1=关键帧 2=帧间，CodecID 7=AVC；随后
//!     `[AVCPacketType:1]`（0=序列头 avcC、1=NALU、2=序列结束）、
//!     `[CompositionTime:SI24]`（有符号毫秒偏移，PacketType 1 时存在）、
//!     `[载荷:4 字节大端长度前缀 NAL 流]`；
//!   - audio tag body 首字节 = SoundFormat(UB[4])|SoundRate(UB[2])|
//!     SoundSize(UB[1])|SoundType(UB[1])，SoundFormat 10=AAC；随后
//!     `[AACPacketType:1]`（0=序列头 ASC、1=裸 AAC 帧）+ 数据。AAC 下
//!     SoundRate/Size/Type 位无意义（封装取常见 0xAF 形态，解析忽略）。
//! - **Enhanced-RTMP** 按 veovera「enhanced-rtmp」v1 spec
//!   （docs/enhanced/enhanced-rtmp-v1，VideoTagBody / ExVideoTagHeader，
//!   与 FFmpeg master libavformat/flvenc.c 的实现互证）：
//!   video tag body 首字节 bit7=1 即 ExVideoTagHeader：bits 6..4 =
//!   FrameType（3 位）、bits 3..0 = PacketType（低半字节折叠，非独立
//!   字节）；随后 4 字节大端 FourCC（`hvc1`=HEVC、`av01`=AV1）；
//!   PacketTypeCodedFrames(1) 且 codec 属 H264 族（本层即 HEVC）时
//!   FourCC 后跟 `[CompositionTime:SI24]`，AV1（body 为单 temporal unit
//!   的 OBU 流，无 SI24 字段）与 PacketTypeCodedFramesX(3，cts 恒 0 的
//!   线宽优化) 均无 SI24；PacketType 0=SequenceStart（codec 配置记录）、
//!   2=SequenceEnd（空 body）、3=CodedFramesX。
//!   v1 spec 未定义 Opus 载体；本层按项目口径把 Opus 装进同款 enhanced
//!   video tag：FourCC `Opus`（音频无 FrameType 概念 → bits 6..4 恒 0、
//!   keyframe 恒 false、无 SI24），序列头 PacketType 0 载 OpusHead、
//!   帧数据 PacketType 1 载裸 Opus 包（v2 的 0x9X audio FourCC 形态
//!   不采用，保持单形态简单解析）。
//! - **hub 口径桥接**：视频 payload = Annex B ↔ FLV 内 4 字节大端长度
//!   前缀（[`super::packet`] 助手互转）；composition time 恒 0（hub 单
//!   一毫秒时间轴不拆 DTS/PTS，demux 解出 cts 仅消费字节不改时间戳）；
//!   tag 时间戳 u32 毫秒直接透传（扩展位在 tag 头合并）。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::auth::{AuthReject, MediaProtocol, MediaRequest};
use super::hub::Subscriber;
use super::packet::{
    Codec, MediaPacket, TrackInfo, TrackKind, annex_b_to_length_prefixed,
    length_prefixed_to_annex_b,
};
use super::track::TrackTable;
use crate::{HttpMethod, HttpRequest, HttpResponse, Websocket};

// ============================================================
// tag 层（与 RTMP message 同构，后续 RTMP 端点复用）
// ============================================================

/// FLV tag 类型：音频
pub const TAG_AUDIO: u8 = 8;
/// FLV tag 类型：视频
pub const TAG_VIDEO: u8 = 9;
/// FLV tag 类型：script（onMetaData 等 AMF 元数据）
const TAG_SCRIPT: u8 = 18;

/// 经典 video tag CodecID：7 = AVC（H.264）
const CODEC_ID_AVC: u8 = 7;
/// 经典 audio tag SoundFormat：10 = AAC
const SOUND_FORMAT_AAC: u8 = 10;
/// AAC 音频 tag 的 AudioTagHeader 字节（fmt=10、44kHz、16bit、stereo；
/// AAC 下低半字节无意义，封装取常见 0xAF 形态、解析按忽略处理）
const AAC_TAG_HEADER: u8 = 0xAF;

/// PacketType / AVCPacketType：0 = 序列头（codec 配置记录）
const PACKET_TYPE_SEQ_START: u8 = 0;
/// PacketType / AVCPacketType：1 = 帧数据（H264 族带 SI24 CompositionTime）
const PACKET_TYPE_CODED_FRAMES: u8 = 1;
/// PacketType / AVCPacketType：2 = 序列结束（Enhanced-RTMP / AVC EOS）
const PACKET_TYPE_SEQ_END: u8 = 2;
/// PacketType：3 = CodedFramesX（cts 恒 0 线宽优化，无 SI24 字段；
/// veovera v1 spec PacketType 枚举值 3）
const PACKET_TYPE_CODED_FRAMES_X: u8 = 3;

/// Enhanced-RTMP 首字节标志位（ExVideoTagHeader，bit7=1）
const EX_HEADER_FLAG: u8 = 0x80;
/// 经典 FrameType：1 = 关键帧
const FRAME_TYPE_KEY: u8 = 1;
/// 经典 FrameType：2 = 帧间帧
const FRAME_TYPE_INTER: u8 = 2;

/// Enhanced-RTMP FourCC：HEVC（veovera v1 spec FourCC 枚举）
const FOURCC_HEVC: [u8; 4] = *b"hvc1";
/// Enhanced-RTMP FourCC：AV1
const FOURCC_AV1: [u8; 4] = *b"av01";
/// Enhanced-RTMP FourCC：Opus（v1 spec 未定义，项目口径扩展）
const FOURCC_OPUS: [u8; 4] = *b"Opus";

/// FLV 文件头 13 字节：`"FLV" 0x01 flags 0x00000009 0x00000000`。flags
/// bit2(0x04)=含音频、bit0(0x01)=含视频（音视频俱全 = 0x05）。
pub fn flv_header(has_audio: bool, has_video: bool) -> [u8; 13] {
    let mut out = [0u8; 13];
    out[0..3].copy_from_slice(b"FLV");
    out[3] = 0x01;
    out[4] = (u8::from(has_audio) << 2) | u8::from(has_video);
    // out[5..9] = DataOffset = 9；out[9..13] = PreviousTagSize0 = 0
    out[8] = 9;
    out
}

/// 一个 FLV tag（type 8=audio 9=video 18=script；timestamp 3+1 字节扩展，
/// 合并为 32 位毫秒）。不含前后 PreviousTagSize 字段——序列化只产出
/// 11 字节 tag 头 + body，流形态的 4 字节 PreviousTagSize 尾由
/// [`write_tag_stream`] 追加。
#[derive(Clone, Debug)]
pub struct FlvTag {
    /// tag 类型
    pub tag_type: u8,
    /// 时间戳（毫秒；低 24 位 + 1 字节扩展位在 tag 头里）
    pub timestamp_ms: u32,
    /// tag body（不含 11 字节 tag 头）
    pub body: Vec<u8>,
}

impl FlvTag {
    /// 序列化进 out：`[type:1][size:3][ts 低 24:3][ts 扩展位:1][stream id:3
    /// 恒 0][body]`（不含 previous tag size 尾）
    pub fn serialize_into(&self, out: &mut Vec<u8>) {
        out.push(self.tag_type);
        out.extend_from_slice(&(self.body.len() as u32).to_be_bytes()[1..4]);
        let ts = self.timestamp_ms;
        out.push(((ts >> 16) & 0xFF) as u8);
        out.push(((ts >> 8) & 0xFF) as u8);
        out.push((ts & 0xFF) as u8);
        out.push(((ts >> 24) & 0xFF) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&self.body);
    }

    /// 序列化总长（tag 头 11 字节 + body）
    pub fn serialized_len(&self) -> u32 {
        11 + self.body.len() as u32
    }
}

/// 追加「tag + 4 字节 PreviousTagSize」流片段。FLV 文件流中每个 tag 后
/// 跟其自身长度（11 + body），供解析器/播放器回溯定位。
fn write_tag_stream(out: &mut Vec<u8>, tag: &FlvTag) {
    tag.serialize_into(out);
    out.extend_from_slice(&tag.serialized_len().to_be_bytes());
}

/// FLV 文件流解析器：先消费 13 字节文件头（校验 "FLV" 签名与版本 1），
/// 再按「11 字节 tag 头 + body + 4 字节 previous tag size」循环切 tag。
/// 内部攒缓冲，允许任意分片喂入；供后续 RTMP 推流客户端读本地 FLV 文件用。
pub struct FlvParser {
    /// 未消费字节缓冲
    buf: Vec<u8>,
    /// 13 字节文件头是否已消费
    header_consumed: bool,
    /// 头部签名非法后置毒：后续 feed 恒返回空（非法流重同步无意义）
    poisoned: bool,
}

impl Default for FlvParser {
    fn default() -> Self {
        Self::new()
    }
}

impl FlvParser {
    /// 构造空解析器
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            header_consumed: false,
            poisoned: false,
        }
    }

    /// 文件头签名是否已判定非法（非法后 feed 恒返回空）
    pub fn poisoned(&self) -> bool {
        self.poisoned
    }

    /// 喂字节，吐完整 tag（数据不足时留在内部缓冲，返回 None 语义 = 空
    /// Vec）
    pub fn feed(&mut self, data: &[u8]) -> Vec<FlvTag> {
        let mut tags = Vec::new();
        if self.poisoned {
            return tags;
        }
        self.buf.extend_from_slice(data);
        if !self.header_consumed {
            if self.buf.len() < 13 {
                return tags;
            }
            if &self.buf[0..3] != b"FLV" || self.buf[3] != 0x01 {
                self.poisoned = true;
                self.buf.clear();
                return tags;
            }
            // DataOffset / PreviousTagSize0 不逐一校验（宽容：签名即认）
            self.buf.drain(..13);
            self.header_consumed = true;
        }
        loop {
            if self.buf.len() < 11 {
                break;
            }
            let tag_type = self.buf[0];
            let size =
                u32::from_be_bytes([0, self.buf[1], self.buf[2], self.buf[3]]) as usize;
            let ts = u32::from(self.buf[4]) << 16
                | u32::from(self.buf[5]) << 8
                | u32::from(self.buf[6])
                | u32::from(self.buf[7]) << 24;
            // 11 字节 tag 头 + body + 4 字节 previous tag size
            let need = 11 + size + 4;
            if self.buf.len() < need {
                break;
            }
            tags.push(FlvTag {
                tag_type,
                timestamp_ms: ts,
                body: self.buf[11..11 + size].to_vec(),
            });
            self.buf.drain(..need);
        }
        tags
    }
}

// ============================================================
// SI24 有符号 24 位编解码（FLV CompositionTime 字段）
// ============================================================

/// 3 字节 → i32（按 24 位符号扩展）。FLV spec：CompositionTime 为 SI24
/// 有符号数（负值提前显示场景）。
fn si24_decode(bytes: [u8; 3]) -> i32 {
    let raw =
        u32::from(bytes[0]) << 16 | u32::from(bytes[1]) << 8 | u32::from(bytes[2]);
    if raw & 0x80_0000 != 0 {
        (raw | 0xFF00_0000) as i32
    } else {
        raw as i32
    }
}

/// i32 → 3 字节（低 24 位截断；调用方保证值在 ±2^23 内，超界截断与
/// FLV 字段物理宽度一致）
fn si24_encode(value: i32) -> [u8; 3] {
    let raw = (value as u32) & 0x00FF_FFFF;
    [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
}

// ============================================================
// Mux：TrackInfo / MediaPacket → FLV tag
// ============================================================

/// 订阅出口：由轨道元信息构造序列头 tags（config 一次）。config 为空或
/// codec 不支持 FLV 封装时报错（带可读原因）。
pub fn subscriber_tags(track: &TrackInfo) -> anyhow::Result<Vec<FlvTag>> {
    Ok(vec![sequence_header_tag(track)?])
}

/// 纯发布侧便利：从 CodecConfig 形态的 [`TrackInfo`] 构造序列头 tag
/// （RTMP publish 首包 / FLV 文件头用）。不支持的 codec / 空 config 返回
/// 空 Vec（调用方静默跳过该轨配置；需要显式报错用 [`subscriber_tags`]）。
pub fn config_tags(track: &TrackInfo) -> Vec<FlvTag> {
    match sequence_header_tag(track) {
        Ok(tag) => vec![tag],
        Err(_) => Vec::new(),
    }
}

/// 序列头 tag 构造本体（timestamp 恒 0）
fn sequence_header_tag(track: &TrackInfo) -> anyhow::Result<FlvTag> {
    if track.config.is_empty() {
        anyhow::bail!(
            "flv mux: track {} ({:?}) has empty decoder config",
            track.track_id,
            track.codec
        );
    }
    let tag = match track.codec {
        // 经典 AVC 序列头：FrameType1|CodecID7 + AVCPacketType 0 +
        // SI24 cts=0 + avcC body 原文
        Codec::H264 => {
            let mut body = Vec::with_capacity(5 + track.config.len());
            body.push((FRAME_TYPE_KEY << 4) | CODEC_ID_AVC);
            body.push(PACKET_TYPE_SEQ_START);
            body.extend_from_slice(&si24_encode(0));
            body.extend_from_slice(&track.config);
            FlvTag {
                tag_type: TAG_VIDEO,
                timestamp_ms: 0,
                body,
            }
        }
        // 经典 AAC 序列头：AudioTagHeader(0xAF) + AACPacketType 0 + ASC 原文
        Codec::Aac => {
            let mut body = Vec::with_capacity(2 + track.config.len());
            body.push(AAC_TAG_HEADER);
            body.push(PACKET_TYPE_SEQ_START);
            body.extend_from_slice(&track.config);
            FlvTag {
                tag_type: TAG_AUDIO,
                timestamp_ms: 0,
                body,
            }
        }
        // Enhanced-RTMP 序列头（SequenceStart）：FrameType1 + PacketType 0 +
        // FourCC + 配置记录原文（hvcC / av1C）
        Codec::H265 => enhanced_sequence_tag(FOURCC_HEVC, &track.config),
        Codec::Av1 => enhanced_sequence_tag(FOURCC_AV1, &track.config),
        // Opus 按项目口径走 enhanced video tag 形态（音频无 FrameType → 0）
        Codec::Opus => enhanced_sequence_tag(FOURCC_OPUS, &track.config),
        Codec::Mp3 => anyhow::bail!("flv mux: MP3 track {} not supported", track.track_id),
    };
    Ok(tag)
}

/// Enhanced-RTMP 序列头 tag：`0x80|FrameType<<4|PacketType0 + FourCC +
/// 配置记录`。视频轨 FrameType=关键帧(1)，Opus 音频恒 0。
fn enhanced_sequence_tag(fourcc: [u8; 4], config: &[u8]) -> FlvTag {
    let frame = if fourcc == FOURCC_OPUS {
        0
    } else {
        FRAME_TYPE_KEY
    };
    let mut body = Vec::with_capacity(5 + config.len());
    body.push(EX_HEADER_FLAG | (frame << 4) | PACKET_TYPE_SEQ_START);
    body.extend_from_slice(&fourcc);
    body.extend_from_slice(config);
    FlvTag {
        tag_type: TAG_VIDEO,
        timestamp_ms: 0,
        body,
    }
}

/// 订阅出口：一个 [`MediaPacket`] → 一个 FLV 数据 tag。视频 payload
/// Annex B → 4 字节大端长度前缀（packet.rs 助手）；composition time 恒 0
/// （hub 毫秒口径不拆 cts）；AAC = AACPacketType 1 + 裸帧；Opus = enhanced
/// video tag PacketType 1 + 裸包。MP3 不支持 → Err。
pub fn packet_to_flv_tag(track: &TrackInfo, packet: &MediaPacket) -> anyhow::Result<FlvTag> {
    if packet.track_id != track.track_id {
        anyhow::bail!(
            "flv mux: packet track {} does not match track info {}",
            packet.track_id,
            track.track_id
        );
    }
    // tag 时间戳物理宽度 u32 毫秒（≈49.7 天），超上限饱和截断
    let ts = u32::try_from(packet.timestamp_ms).unwrap_or(u32::MAX);
    let frame = if packet.keyframe {
        FRAME_TYPE_KEY
    } else {
        FRAME_TYPE_INTER
    };
    let tag = match track.codec {
        // 经典 AVC 帧数据：FrameType|CodecID7 + AVCPacketType 1 + SI24 0 +
        // 长度前缀 NAL 流
        Codec::H264 => {
            let mut body = Vec::with_capacity(5 + packet.payload.len());
            body.push((frame << 4) | CODEC_ID_AVC);
            body.push(PACKET_TYPE_CODED_FRAMES);
            body.extend_from_slice(&si24_encode(0));
            body.extend_from_slice(&annex_b_to_length_prefixed(&packet.payload));
            FlvTag {
                tag_type: TAG_VIDEO,
                timestamp_ms: ts,
                body,
            }
        }
        // 经典 AAC 帧数据：AudioTagHeader(0xAF) + AACPacketType 1 + 裸帧
        Codec::Aac => {
            let mut body = Vec::with_capacity(2 + packet.payload.len());
            body.push(AAC_TAG_HEADER);
            body.push(PACKET_TYPE_CODED_FRAMES);
            body.extend_from_slice(&packet.payload);
            FlvTag {
                tag_type: TAG_AUDIO,
                timestamp_ms: ts,
                body,
            }
        }
        // Enhanced-RTMP 帧数据：HEVC PacketType 1（带 SI24 cts=0）；
        // AV1 PacketType 1（OBU 流无 SI24）；Opus PacketType 1 裸包
        Codec::H265 => enhanced_frame_tag(FOURCC_HEVC, frame, ts, packet, true),
        Codec::Av1 => enhanced_frame_tag(FOURCC_AV1, frame, ts, packet, false),
        Codec::Opus => enhanced_frame_tag(FOURCC_OPUS, 0, ts, packet, false),
        Codec::Mp3 => anyhow::bail!(
            "flv mux: MP3 packet for track {} not supported",
            track.track_id
        ),
    };
    Ok(tag)
}

/// Enhanced-RTMP 帧数据 tag。`with_cts = true`（HEVC）时 PacketType 1 后
/// 带 SI24 CompositionTime（恒 0）；false 时 body 直接接载荷（AV1 按 spec
/// 无 SI24；Opus 音频同理）。载荷：视频 = Annex B → 长度前缀；Opus = 裸包。
fn enhanced_frame_tag(
    fourcc: [u8; 4],
    frame_type: u8,
    ts: u32,
    packet: &MediaPacket,
    with_cts: bool,
) -> FlvTag {
    let mut body = Vec::with_capacity(5 + usize::from(with_cts) * 3 + packet.payload.len());
    body.push(EX_HEADER_FLAG | (frame_type << 4) | PACKET_TYPE_CODED_FRAMES);
    body.extend_from_slice(&fourcc);
    if with_cts {
        body.extend_from_slice(&si24_encode(0));
    }
    if fourcc == FOURCC_OPUS {
        body.extend_from_slice(&packet.payload);
    } else {
        body.extend_from_slice(&annex_b_to_length_prefixed(&packet.payload));
    }
    FlvTag {
        tag_type: TAG_VIDEO,
        timestamp_ms: ts,
        body,
    }
}

// ============================================================
// Demux：FLV tag → MediaPacket
// ============================================================

/// 发布入口：tag body → [`MediaPacket`]（Demux）。序列头 / 序列结束 /
/// script tag → `Ok(None)`（config 已在 TrackInfo，元数据不入媒体流）；
/// 帧数据 tag → `Some(packet)`，timestamp 直接透传 tag 毫秒值；未知
/// codec → Err（带可读原因）。
pub fn flv_tag_to_packet(track_id: u32, tag: &FlvTag) -> anyhow::Result<Option<MediaPacket>> {
    match tag.tag_type {
        TAG_SCRIPT => Ok(None),
        TAG_VIDEO => demux_video(track_id, tag),
        TAG_AUDIO => demux_audio(track_id, tag),
        other => Err(anyhow::anyhow!("flv demux: unknown tag type {other}")),
    }
}

/// video tag demux：首字节 bit7=1 走 Enhanced-RTMP，否则经典形态。
fn demux_video(track_id: u32, tag: &FlvTag) -> anyhow::Result<Option<MediaPacket>> {
    let Some(&b0) = tag.body.first() else {
        anyhow::bail!("flv demux: empty video tag body");
    };
    let ts = u64::from(tag.timestamp_ms);
    if b0 & EX_HEADER_FLAG != 0 {
        // Enhanced-RTMP v1：[flag|FrameType:3|PacketType:4][FourCC:4]...
        if tag.body.len() < 5 {
            anyhow::bail!(
                "flv demux: enhanced video tag truncated ({} bytes)",
                tag.body.len()
            );
        }
        let packet_type = b0 & 0x0F;
        let frame_type = (b0 >> 4) & 0x07;
        let rest = &tag.body[5..];
        match &tag.body[1..5] {
            f if f == FOURCC_HEVC => {
                demux_enhanced_video(track_id, ts, packet_type, frame_type, rest, true)
            }
            f if f == FOURCC_AV1 => {
                demux_enhanced_video(track_id, ts, packet_type, frame_type, rest, false)
            }
            f if f == FOURCC_OPUS => demux_enhanced_opus(track_id, ts, packet_type, rest),
            other => Err(anyhow::anyhow!(
                "flv demux: unknown enhanced video FourCC {}",
                String::from_utf8_lossy(other)
            )),
        }
    } else {
        // 经典 video tag：FrameType:4|CodecID:4
        let frame_type = b0 >> 4;
        match b0 & 0x0F {
            CODEC_ID_AVC => {
                // [AVCPacketType][SI24 cts if type 1][载荷]
                let Some(&avc_type) = tag.body.get(1) else {
                    anyhow::bail!("flv demux: AVC tag missing AVCPacketType");
                };
                match avc_type {
                    // avcC 序列头 / EOS：config 已在 TrackInfo
                    PACKET_TYPE_SEQ_START | PACKET_TYPE_SEQ_END => Ok(None),
                    PACKET_TYPE_CODED_FRAMES => {
                        if tag.body.len() < 5 {
                            anyhow::bail!("flv demux: AVC CodedFrames truncated");
                        }
                        // cts 仅消费字节不入时间戳：hub 单一毫秒时间轴
                        let _cts = si24_decode([tag.body[2], tag.body[3], tag.body[4]]);
                        let payload = length_prefixed_to_annex_b(&tag.body[5..]);
                        Ok(Some(MediaPacket {
                            track_id,
                            timestamp_ms: ts,
                            keyframe: frame_type == FRAME_TYPE_KEY,
                            payload,
                        }))
                    }
                    other => Err(anyhow::anyhow!(
                        "flv demux: unknown AVCPacketType {other}"
                    )),
                }
            }
            other => Err(anyhow::anyhow!(
                "flv demux: unsupported classic video codec id {other} (only AVC=7)"
            )),
        }
    }
}

/// Enhanced-RTMP 视频帧 demux（HEVC/AV1）：PacketType 0=SequenceStart /
/// 2=SequenceEnd → `Ok(None)`；1=CodedFrames（HEVC 带 SI24 cts，AV1 直接
/// 载荷）与 3=CodedFramesX（无 SI24）→ 帧数据；其余 → Err。
fn demux_enhanced_video(
    track_id: u32,
    ts: u64,
    packet_type: u8,
    frame_type: u8,
    rest: &[u8],
    cts_on_coded_frames: bool,
) -> anyhow::Result<Option<MediaPacket>> {
    match packet_type {
        PACKET_TYPE_SEQ_START | PACKET_TYPE_SEQ_END => Ok(None),
        PACKET_TYPE_CODED_FRAMES | PACKET_TYPE_CODED_FRAMES_X => {
            let data = if packet_type == PACKET_TYPE_CODED_FRAMES && cts_on_coded_frames {
                if rest.len() < 3 {
                    anyhow::bail!("flv demux: HEVC CodedFrames truncated (missing CompositionTime)");
                }
                let _cts = si24_decode([rest[0], rest[1], rest[2]]);
                &rest[3..]
            } else {
                rest
            };
            let payload = length_prefixed_to_annex_b(data);
            Ok(Some(MediaPacket {
                track_id,
                timestamp_ms: ts,
                keyframe: frame_type == FRAME_TYPE_KEY,
                payload,
            }))
        }
        other => Err(anyhow::anyhow!(
            "flv demux: unsupported enhanced video packet type {other}"
        )),
    }
}

/// Enhanced-RTMP Opus demux（项目口径）：PacketType 0=SequenceStart
/// （OpusHead）→ `Ok(None)`；1=裸 Opus 包原样；音频无 keyframe 概念
/// （恒 false）。
fn demux_enhanced_opus(
    track_id: u32,
    ts: u64,
    packet_type: u8,
    rest: &[u8],
) -> anyhow::Result<Option<MediaPacket>> {
    match packet_type {
        PACKET_TYPE_SEQ_START => Ok(None),
        PACKET_TYPE_CODED_FRAMES => Ok(Some(MediaPacket {
            track_id,
            timestamp_ms: ts,
            keyframe: false,
            payload: rest.to_vec(),
        })),
        other => Err(anyhow::anyhow!(
            "flv demux: unsupported enhanced Opus packet type {other}"
        )),
    }
}

/// 经典 audio tag demux：SoundFormat 10=AAC → `[AACPacketType][data]`，
/// 0=序列头（ASC）→ `Ok(None)`、1=裸 AAC 帧；其余 SoundFormat → Err。
fn demux_audio(track_id: u32, tag: &FlvTag) -> anyhow::Result<Option<MediaPacket>> {
    let Some(&b0) = tag.body.first() else {
        anyhow::bail!("flv demux: empty audio tag body");
    };
    let sound_format = b0 >> 4;
    if sound_format != SOUND_FORMAT_AAC {
        anyhow::bail!(
            "flv demux: unsupported audio SoundFormat {sound_format} (only AAC=10)"
        );
    }
    let Some(&aac_type) = tag.body.get(1) else {
        anyhow::bail!("flv demux: AAC tag missing AACPacketType");
    };
    match aac_type {
        PACKET_TYPE_SEQ_START => Ok(None),
        PACKET_TYPE_CODED_FRAMES => Ok(Some(MediaPacket {
            track_id,
            timestamp_ms: u64::from(tag.timestamp_ms),
            keyframe: false,
            payload: tag.body[2..].to_vec(),
        })),
        other => Err(anyhow::anyhow!("flv demux: unknown AACPacketType {other}")),
    }
}

/// tag 形态解析（demux 的逆视角，供 RTMP message / FLV 字节流两端共用的
/// 判形入口）：返回 `(codec, Some(序列头 body))` 或 `(codec, None)` =
/// 帧数据；不支持形态（script tag / 序列结束 / 未知 codec / 截断 /
/// 未知 packet type）返回 `None`（调用方跳过）。经典 AVC 序列头/帧跳过
/// 5 字节头（codec + packet type + SI24），Enhanced 跳过 flag + FourCC，
/// AAC 跳过 2 字节头。
pub fn flv_tag_shape(tag_type: u8, body: &[u8]) -> Option<(Codec, Option<&[u8]>)> {
    if tag_type == TAG_VIDEO {
        let b0 = *body.first()?;
        if b0 & EX_HEADER_FLAG != 0 {
            // Enhanced-RTMP v1：[flag|FrameType:3|PacketType:4][FourCC:4]...
            if body.len() < 5 {
                return None;
            }
            let codec = match &body[1..5] {
                f if f == FOURCC_HEVC => Codec::H265,
                f if f == FOURCC_AV1 => Codec::Av1,
                f if f == FOURCC_OPUS => Codec::Opus,
                _ => return None,
            };
            match b0 & 0x0F {
                PACKET_TYPE_SEQ_START => Some((codec, Some(&body[5..]))),
                PACKET_TYPE_CODED_FRAMES | PACKET_TYPE_CODED_FRAMES_X => Some((codec, None)),
                _ => None,
            }
        } else {
            // 经典形态：只认 AVC（与 demux 同口径，其余 codec 跳过）
            if b0 & 0x0F != CODEC_ID_AVC {
                return None;
            }
            match body.get(1).copied()? {
                PACKET_TYPE_SEQ_START => Some((Codec::H264, Some(&body[5..]))),
                PACKET_TYPE_CODED_FRAMES => Some((Codec::H264, None)),
                _ => None,
            }
        }
    } else if tag_type == TAG_AUDIO {
        let b0 = *body.first()?;
        if b0 >> 4 != SOUND_FORMAT_AAC {
            return None;
        }
        match body.get(1).copied()? {
            PACKET_TYPE_SEQ_START => Some((Codec::Aac, Some(&body[2..]))),
            PACKET_TYPE_CODED_FRAMES => Some((Codec::Aac, None)),
            _ => None,
        }
    } else {
        None
    }
}

// ============================================================
// 端点共用件
// ============================================================

/// 订阅者出流通道容量（HTTP chunked 块缓冲；慢客户端灌满即背压暂停泵）
const FLV_CHANNEL_CAPACITY: usize = 256;
/// WS-FLV 单 binary 帧上限（超限拆块）
const WS_FLV_FRAME_LIMIT: usize = 1024 * 1024;
/// 轨道表就绪等待（FLV 起流前必须先拿到序列头）
const TRACKS_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// 挂载 path 归一化：补前导 '/'、去尾 '/'、空归 "/"（media 内聚实现，
/// 不 import utils/path）
fn normalize_mount(mount: &str) -> String {
    let trimmed = mount.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

/// 挂载前缀剥离：返回挂载内相对路径（不含前导 '/'）。mount "/" 特例
/// （吃掉路径首个 '/'）；其余挂载要求后随 '/' 起——"/livex" 这类前缀
/// 相似路径不误吞。
fn strip_mount<'a>(mount: &str, path: &'a str) -> Option<&'a str> {
    if mount == "/" {
        return path.strip_prefix('/');
    }
    let rest = path.strip_prefix(mount)?;
    rest.strip_prefix('/')
}

/// 起流首块：FLV 文件头 + 全轨序列头 tag（含各自 PreviousTagSize 尾）
fn initial_flv_bytes(tracks: &[TrackInfo]) -> Vec<u8> {
    let has_audio = tracks.iter().any(|t| t.kind == TrackKind::Audio);
    let has_video = tracks.iter().any(|t| t.kind == TrackKind::Video);
    let mut out = Vec::new();
    out.extend_from_slice(&flv_header(has_audio, has_video));
    for track in tracks {
        for tag in config_tags(track) {
            write_tag_stream(&mut out, &tag);
        }
    }
    out
}

/// 一包 → 「tag + PreviousTagSize」流片段；包轨不在轨道表或封装失败
/// 返回 None（调用方跳过该包，不打断流）
fn packet_stream_blob(tracks: &[TrackInfo], packet: &MediaPacket) -> Option<Vec<u8>> {
    let track = tracks.iter().find(|t| t.track_id == packet.track_id)?;
    let tag = packet_to_flv_tag(track, packet).ok()?;
    let mut out = Vec::with_capacity(tag.serialized_len() as usize + 4);
    write_tag_stream(&mut out, &tag);
    Some(out)
}

/// 起流失败原因（小错误枚举：避免 Result 携带大体积 HttpResponse）
enum FlvPlayError {
    /// 鉴权拒绝（403/410 语义透传）
    Reject(AuthReject),
    /// 轨道表就绪超时
    NoTracks,
}

impl FlvPlayError {
    /// 映射为 HTTP 文本错误响应
    fn into_response(self) -> HttpResponse {
        match self {
            // status 透传 AuthReject 的 403/410 语义
            Self::Reject(rej) => {
                HttpResponse::text(format!("{} {}", rej.status, rej.reason))
                    .with_status(rej.status)
            }
            Self::NoTracks => HttpResponse::text("no tracks").with_status(404),
        }
    }
}

/// 订阅 + 等轨道就绪；失败返回 [`FlvPlayError`]（由调用方转 HTTP 响应）
async fn subscribe_for_play(
    req: &HttpRequest,
    stream_key: &str,
    protocol: MediaProtocol,
) -> Result<Subscriber, FlvPlayError> {
    let mut mreq = MediaRequest::play(stream_key, protocol);
    for (key, value) in &req.url_query {
        mreq.url_params
            .insert(key.as_str().to_string(), value.as_str().to_string());
    }
    mreq.remote_addr = req.client_addr;
    let mut sub = super::hub::bus()
        .subscribe(&mreq)
        .await
        .map_err(FlvPlayError::Reject)?;
    if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
        return Err(FlvPlayError::NoTracks);
    }
    Ok(sub)
}

// ============================================================
// HTTP-FLV 端点
// ============================================================

/// HTTP-FLV 拉流端点：`GET {mount}/{app}/{stream}.flv` → 无限 chunked
/// FLV 流（flv.js `<video>` 直播形态）。
pub struct HttpFlvHandler {
    mount: String,
}

impl HttpFlvHandler {
    /// 构造（mount 归一化同 [`normalize_mount`]；流取进程媒体总线）
    pub fn new(mount: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            mount: normalize_mount(&mount.into()),
        })
    }

    /// 管线挂载入口：非 GET / 路径不匹配挂载前缀 / 无 `.flv` 后缀 /
    /// 非 `{app}/{stream}` 形态 → `None` 回落管线；其余完整处理。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.method != HttpMethod::GET {
            return None;
        }
        let rel = strip_mount(self.mount.as_str(), req.url_path.as_str())?;
        let stream_key = rel.strip_suffix(".flv")?;
        if TrackTable::split_stream_path(stream_key).is_err() {
            return None;
        }
        let sub = match subscribe_for_play(req, stream_key, MediaProtocol::HttpFlv).await {
            Ok(sub) => sub,
            Err(e) => return Some(e.into_response()),
        };
        let tracks = sub.tracks();
        let (tx, rx) = mpsc::channel::<Vec<u8>>(FLV_CHANNEL_CAPACITY);
        tokio::spawn(pump_http_flv(sub, tracks, tx));
        let mut res = HttpResponse::chunked(rx);
        // chunked() 预置的 application/octet-stream 覆写为 FLV MIME；
        // CORS 通配头为 flv.js 硬要求；Cache-Control: no-cache 已由
        // chunked() 预置；Connection/Transfer-Encoding 由 chunked 机制处理
        res.add_header("Content-Type".into(), "video/x-flv".into());
        res.add_header("Access-Control-Allow-Origin".into(), "*".into());
        Some(res)
    }
}

/// HTTP-FLV 出流任务：先送「文件头 + 全轨序列头」首块，再循环
/// recv → packet_to_flv_tag → 推 channel。订阅通道关闭（发布者结束 /
/// 被踢 / 断连续推窗口过期）即结束任务（drop sender → chunked 终结）。
async fn pump_http_flv(mut sub: Subscriber, tracks: Vec<TrackInfo>, tx: mpsc::Sender<Vec<u8>>) {
    if tx.send(initial_flv_bytes(&tracks)).await.is_err() {
        return;
    }
    loop {
        let Some(packet) = sub.recv().await else {
            break;
        };
        let Some(blob) = packet_stream_blob(&tracks, &packet) else {
            continue;
        };
        if tx.send(blob).await.is_err() {
            break;
        }
    }
}

// ============================================================
// WS-FLV 端点
// ============================================================

/// WS-FLV 拉流端点：`WS {mount}/{app}/{stream}` 升级后以 binary 帧推 FLV
/// 字节流（文件头 + tag 流切片；flv.js 原生支持按字节流拼接消费）。
pub struct WsFlvHandler {
    mount: String,
}

impl WsFlvHandler {
    /// 构造（mount 归一化同 [`normalize_mount`]；流取进程媒体总线）
    pub fn new(mount: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            mount: normalize_mount(&mount.into()),
        })
    }

    /// 管线挂载入口：路径不匹配挂载前缀 / 非 `{app}/{stream}` 形态 →
    /// `None` 回落管线；挂载内非 WS 请求 → 400；鉴权拒绝 / 轨道超时 →
    /// 文本错误响应（均发生在 101 升级前，可直接回 HTTP）。升级成功后
    /// 连接被接管，循环推 binary 帧直至订阅通道关闭或对端断开，最后
    /// 返回 `Some(HttpResponse::empty())`（流已被 upgrade_websocket 取走，
    /// 服务端连接循环据此终止、不再写 HTTP 响应）。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        let rel = strip_mount(self.mount.as_str(), req.url_path.as_str())?;
        if TrackTable::split_stream_path(rel).is_err() {
            return None;
        }
        if !req.is_websocket() {
            return Some(HttpResponse::text("websocket upgrade required").with_status(400));
        }
        let sub = match subscribe_for_play(req, rel, MediaProtocol::WsFlv).await {
            Ok(sub) => sub,
            Err(e) => return Some(e.into_response()),
        };
        let tracks = sub.tracks();
        let mut ws = match req.upgrade_websocket().await {
            Ok(ws) => ws,
            Err(_) => {
                return Some(HttpResponse::text("websocket upgrade failed").with_status(500));
            }
        };
        let _ = serve_ws_flv(&mut ws, sub, tracks).await;
        Some(HttpResponse::empty())
    }
}

/// WS-FLV 出流循环：首块「文件头 + 全轨序列头」+ 循环数据 tag 块，全部
/// 按 [`WS_FLV_FRAME_LIMIT`] 切 binary 帧推送。返回 Err = 对端断开 /
/// 发送失败（调用方结束连接）。
async fn serve_ws_flv(
    ws: &mut Websocket,
    mut sub: Subscriber,
    tracks: Vec<TrackInfo>,
) -> anyhow::Result<()> {
    ws_send_all(ws, &initial_flv_bytes(&tracks)).await?;
    loop {
        let Some(packet) = sub.recv().await else {
            break;
        };
        let Some(blob) = packet_stream_blob(&tracks, &packet) else {
            continue;
        };
        ws_send_all(ws, &blob).await?;
    }
    Ok(())
}

/// 按单帧上限切块推 binary 帧
async fn ws_send_all(ws: &mut Websocket, data: &[u8]) -> anyhow::Result<()> {
    for chunk in data.chunks(WS_FLV_FRAME_LIMIT) {
        ws.send_binary(chunk.to_vec()).await?;
    }
    Ok(())
}

// ============================================================
// 单测：字节级钉死各形态
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;

    /// 伪 avcC（内容任意，只验封装保真）
    fn fake_avcc() -> Vec<u8> {
        vec![0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x02, 0x67, 0x64, 0x00]
    }

    fn video_track(codec: Codec, config: &[u8]) -> TrackInfo {
        TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec,
            config: config.to_vec(),
        }
    }

    fn audio_track(codec: Codec, config: &[u8]) -> TrackInfo {
        TrackInfo {
            track_id: 2,
            kind: TrackKind::Audio,
            codec,
            config: config.to_vec(),
        }
    }

    /// 两个 NAL 的 Annex B 载荷（4 字节 + 3 字节起始码混合）
    fn annexb_two_nals() -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB];
        v.extend_from_slice(&[0, 0, 1, 0x41, 0xCC]);
        v
    }

    /// 上面载荷的期望长度前缀形态
    fn prefixed_two_nals() -> Vec<u8> {
        let mut v = 3u32.to_be_bytes().to_vec();
        v.extend_from_slice(&[0x65, 0xAA, 0xBB]);
        v.extend_from_slice(&2u32.to_be_bytes());
        v.extend_from_slice(&[0x41, 0xCC]);
        v
    }

    /// demux 还原形态：长度前缀 → Annex B 时起始码统一为 4 字节
    ///（3 字节起始码 `00 00 01` 不保留）
    fn annexb_two_nals_roundtrip() -> Vec<u8> {
        length_prefixed_to_annex_b(&prefixed_two_nals())
    }

    #[test]
    fn flv_header_bytes() {
        // 音视频俱全：46 4C 56 01 05 00 00 00 09 00 00 00 00
        assert_eq!(
            flv_header(true, true),
            [0x46, 0x4C, 0x56, 0x01, 0x05, 0, 0, 0, 9, 0, 0, 0, 0]
        );
        // 仅视频：flags bit0；仅音频：flags bit2
        assert_eq!(flv_header(false, true)[4], 0x01);
        assert_eq!(flv_header(true, false)[4], 0x04);
        assert_eq!(flv_header(false, false)[4], 0x00);
    }

    #[test]
    fn tag_serialize_header_layout() {
        // 11 字节 tag 头布局：type / size3 / ts 低 24 位 3 字节 / ts 扩展 1 字节 / stream id 3 字节
        let tag = FlvTag {
            tag_type: TAG_AUDIO,
            timestamp_ms: 0x01020304,
            body: vec![1, 2, 3],
        };
        let mut out = Vec::new();
        tag.serialize_into(&mut out);
        assert_eq!(out.len(), 11 + 3);
        assert_eq!(out[0], 8);
        assert_eq!(&out[1..4], &[0, 0, 3]); // size = 3
        assert_eq!(&out[4..7], &[0x02, 0x03, 0x04]); // 低 24 位
        assert_eq!(out[7], 0x01); // 扩展位（时间戳最高 8 位）
        assert_eq!(&out[8..11], &[0, 0, 0]); // stream id
        assert_eq!(tag.serialized_len(), 14);
        // 解析回读：扩展位合并还原 32 位时间戳
        let mut stream = Vec::new();
        write_tag_stream(&mut stream, &tag);
        let mut parser = FlvParser::new();
        let mut head = vec![0x46, 0x4C, 0x56, 1, 5];
        head.extend_from_slice(&[0, 0, 0, 9, 0, 0, 0, 0]);
        parser.feed(&head);
        let parsed = parser.feed(&stream);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].timestamp_ms, 0x01020304);
        assert_eq!(parsed[0].body, vec![1, 2, 3]);
    }

    #[test]
    fn aac_sequence_and_data_tags() {
        let asc = [0x12, 0x10];
        let track = audio_track(Codec::Aac, &asc);
        // 序列头：type 8，body = 0xAF + AACPacketType 0 + ASC 原文
        let seq = config_tags(&track);
        assert_eq!(seq.len(), 1);
        assert_eq!(seq[0].tag_type, TAG_AUDIO);
        assert_eq!(seq[0].timestamp_ms, 0);
        assert_eq!(seq[0].body, vec![0xAF, 0x00, 0x12, 0x10]);
        // 帧数据：0xAF + AACPacketType 1 + 裸帧原样
        let packet = MediaPacket {
            track_id: 2,
            timestamp_ms: 1000,
            keyframe: false,
            payload: vec![0x11, 0x22, 0x33],
        };
        let tag = packet_to_flv_tag(&track, &packet).expect("aac mux");
        assert_eq!(tag.tag_type, TAG_AUDIO);
        assert_eq!(tag.timestamp_ms, 1000);
        assert_eq!(tag.body, vec![0xAF, 0x01, 0x11, 0x22, 0x33]);
        // demux 往返：序列头 Ok(None)，帧数据还原裸帧
        assert!(flv_tag_to_packet(2, &seq[0]).expect("demux seq").is_none());
        let back = flv_tag_to_packet(2, &tag)
            .expect("demux data")
            .expect("frame packet");
        assert_eq!(back.track_id, 2);
        assert_eq!(back.timestamp_ms, 1000);
        assert!(!back.keyframe);
        assert_eq!(back.payload, packet.payload);
    }

    #[test]
    fn si24_signed_roundtrip() {
        // 负偏移（提前显示）：-100 → FF FF 9C
        assert_eq!(si24_encode(-100), [0xFF, 0xFF, 0x9C]);
        assert_eq!(si24_decode([0xFF, 0xFF, 0x9C]), -100);
        // 边界：24 位有符号极值
        assert_eq!(si24_decode(si24_encode(-8_388_608)), -8_388_608);
        assert_eq!(si24_decode(si24_encode(8_388_607)), 8_388_607);
        // 正值原样
        assert_eq!(si24_encode(0x12_3456), [0x12, 0x34, 0x56]);
        assert_eq!(si24_decode([0x12, 0x34, 0x56]), 0x12_3456);
    }

    #[test]
    fn avc_sequence_and_data_tags() {
        let avcc = fake_avcc();
        let track = video_track(Codec::H264, &avcc);
        // 序列头：0x17 + AVCPacketType 0 + SI24 0 + avcC 原文
        let seq = config_tags(&track);
        assert_eq!(seq.len(), 1);
        assert_eq!(seq[0].tag_type, TAG_VIDEO);
        let mut expect_body = vec![0x17, 0x00, 0, 0, 0];
        expect_body.extend_from_slice(&avcc);
        assert_eq!(seq[0].body, expect_body);
        // 关键帧：0x17 + PacketType 1 + SI24 0 + 长度前缀 NAL 流
        let key = MediaPacket {
            track_id: 1,
            timestamp_ms: 33,
            keyframe: true,
            payload: annexb_two_nals(),
        };
        let tag = packet_to_flv_tag(&track, &key).expect("avc mux key");
        let mut expect = vec![0x17, 0x01, 0, 0, 0];
        expect.extend_from_slice(&prefixed_two_nals());
        assert_eq!(tag.body, expect);
        assert_eq!(tag.timestamp_ms, 33);
        // 帧间：0x27 前缀
        let inter = MediaPacket {
            track_id: 1,
            timestamp_ms: 66,
            keyframe: false,
            payload: annexb_two_nals(),
        };
        let tag = packet_to_flv_tag(&track, &inter).expect("avc mux inter");
        assert_eq!(tag.body[0], 0x27);
        assert_eq!(&tag.body[1..5], &[0x01, 0, 0, 0]);
        // demux 往返：关键帧还原 Annex B；cts 负偏移 tag 不炸且时间戳透传
        assert!(flv_tag_to_packet(1, &seq[0]).expect("demux seq").is_none());
        let key_tag = packet_to_flv_tag(&track, &key).expect("avc mux key");
        let back = flv_tag_to_packet(1, &key_tag)
            .expect("demux")
            .expect("frame packet");
        assert!(back.keyframe);
        assert_eq!(back.payload, annexb_two_nals_roundtrip());
        let mut cts_tag = key_tag.clone();
        cts_tag.body[2..5].copy_from_slice(&si24_encode(-100));
        let back = flv_tag_to_packet(1, &cts_tag)
            .expect("demux negative cts")
            .expect("frame packet");
        assert_eq!(back.timestamp_ms, 33, "cts 不并入时间戳（DTS 透传）");
        // 帧间 demux：keyframe 恒 false
        let back = flv_tag_to_packet(1, &tag).expect("demux inter").expect("packet");
        assert!(!back.keyframe);
    }

    #[test]
    fn hevc_enhanced_sequence_and_data() {
        let hvcc = vec![0x01, 0x02, 0x03, 0x04];
        let track = video_track(Codec::H265, &hvcc);
        // 序列头：0x90 = 0x80|FrameType1<<4|PacketType0 + FourCC hvc1 + hvcC
        let seq = subscriber_tags(&track).expect("hevc seq");
        assert_eq!(seq.len(), 1);
        let mut expect_body = vec![0x90, b'h', b'v', b'c', b'1'];
        expect_body.extend_from_slice(&hvcc);
        assert_eq!(seq[0].body, expect_body);
        assert!(flv_tag_to_packet(1, &seq[0]).expect("demux seq").is_none());
        // 关键帧：0x91 = 0x80|1<<4|PacketType1 + FourCC + SI24(0) + 长度前缀
        let key = MediaPacket {
            track_id: 1,
            timestamp_ms: 40,
            keyframe: true,
            payload: annexb_two_nals(),
        };
        let tag = packet_to_flv_tag(&track, &key).expect("hevc mux");
        let mut expect = vec![0x91, b'h', b'v', b'c', b'1', 0, 0, 0];
        expect.extend_from_slice(&prefixed_two_nals());
        assert_eq!(tag.body, expect);
        // demux 往返：keyframe 还原、Annex B 还原
        let back = flv_tag_to_packet(1, &tag)
            .expect("demux")
            .expect("frame packet");
        assert!(back.keyframe);
        assert_eq!(back.timestamp_ms, 40);
        assert_eq!(back.payload, annexb_two_nals_roundtrip());
        // 帧间：0xA1 = 0x80|FrameType2<<4|PacketType1
        let inter = MediaPacket {
            track_id: 1,
            timestamp_ms: 80,
            keyframe: false,
            payload: annexb_two_nals(),
        };
        let tag = packet_to_flv_tag(&track, &inter).expect("hevc mux inter");
        assert_eq!(tag.body[0], 0xA1);
        let back = flv_tag_to_packet(1, &tag).expect("demux inter").expect("packet");
        assert!(!back.keyframe);
        // CodedFramesX（PacketType 3，无 SI24 字段，关键帧形态）也可解
        let mut xtag = tag;
        xtag.body[0] = 0x80 | (FRAME_TYPE_KEY << 4) | PACKET_TYPE_CODED_FRAMES_X;
        // CodedFramesX 形态不带 SI24：移除 3 字节 cts 字段
        xtag.body.drain(5..8);
        let back = flv_tag_to_packet(1, &xtag).expect("demux X").expect("packet");
        assert_eq!(back.payload, annexb_two_nals_roundtrip());
    }

    #[test]
    fn av1_enhanced_sequence_and_data() {
        let av1c = vec![0x0A, 0x0B, 0x0C];
        let track = video_track(Codec::Av1, &av1c);
        let seq = config_tags(&track);
        let mut expect_body = vec![0x90, b'a', b'v', b'0', b'1'];
        expect_body.extend_from_slice(&av1c);
        assert_eq!(seq[0].body, expect_body);
        assert!(flv_tag_to_packet(1, &seq[0]).expect("demux seq").is_none());
        // 帧数据：0x91 + av01 +（无 SI24）+ 长度前缀
        let key = MediaPacket {
            track_id: 1,
            timestamp_ms: 50,
            keyframe: true,
            payload: annexb_two_nals(),
        };
        let tag = packet_to_flv_tag(&track, &key).expect("av1 mux");
        let mut expect = vec![0x91, b'a', b'v', b'0', b'1'];
        expect.extend_from_slice(&prefixed_two_nals());
        assert_eq!(tag.body, expect);
        let back = flv_tag_to_packet(1, &tag).expect("demux").expect("packet");
        assert!(back.keyframe);
        assert_eq!(back.payload, annexb_two_nals_roundtrip());
    }

    #[test]
    fn opus_enhanced_sequence_and_data() {
        let head = vec![0x4F, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x02];
        let track = audio_track(Codec::Opus, &head);
        // 序列头：0x80 = 0x80|FrameType0|PacketType0 + FourCC Opus + OpusHead
        let seq = config_tags(&track);
        assert_eq!(seq.len(), 1);
        assert_eq!(seq[0].tag_type, TAG_VIDEO, "Opus 走 enhanced video tag 形态");
        let mut expect_body = vec![0x80, b'O', b'p', b'u', b's'];
        expect_body.extend_from_slice(&head);
        assert_eq!(seq[0].body, expect_body);
        assert!(flv_tag_to_packet(2, &seq[0]).expect("demux seq").is_none());
        // 帧数据：0x81 + Opus +（无 SI24）+ 裸包原样
        let packet = MediaPacket {
            track_id: 2,
            timestamp_ms: 20,
            keyframe: false,
            payload: vec![0xF8, 0xFF, 0xFE],
        };
        let tag = packet_to_flv_tag(&track, &packet).expect("opus mux");
        assert_eq!(tag.body, vec![0x81, b'O', b'p', b'u', b's', 0xF8, 0xFF, 0xFE]);
        let back = flv_tag_to_packet(2, &tag).expect("demux").expect("packet");
        assert!(!back.keyframe, "音频包 keyframe 恒 false");
        assert_eq!(back.payload, packet.payload);
    }

    #[test]
    fn demux_rejects_and_skips() {
        // script tag → Ok(None)
        let script = FlvTag {
            tag_type: TAG_SCRIPT,
            timestamp_ms: 0,
            body: b"onMetaData".to_vec(),
        };
        assert!(flv_tag_to_packet(1, &script).expect("script").is_none());
        // 未知 tag 类型 → Err
        let bogus = FlvTag {
            tag_type: 77,
            timestamp_ms: 0,
            body: vec![0],
        };
        assert!(flv_tag_to_packet(1, &bogus).is_err());
        // 经典未知 video codec id → Err
        let tag = FlvTag {
            tag_type: TAG_VIDEO,
            timestamp_ms: 0,
            body: vec![(2 << 4) | 4, 1, 0, 0, 0],
        };
        let err = flv_tag_to_packet(1, &tag).expect_err("vp6 must be rejected");
        assert!(err.to_string().contains("codec id"));
        // 未知 enhanced FourCC → Err
        let tag = FlvTag {
            tag_type: TAG_VIDEO,
            timestamp_ms: 0,
            body: vec![0x91, b'v', b'p', b'0', b'9', 0, 0, 0],
        };
        let err = flv_tag_to_packet(1, &tag).expect_err("vp09 must be rejected");
        assert!(err.to_string().contains("FourCC"));
        // 经典未知 SoundFormat → Err
        let tag = FlvTag {
            tag_type: TAG_AUDIO,
            timestamp_ms: 0,
            body: vec![(2 << 4) | 0x0F, 1],
        };
        let err = flv_tag_to_packet(1, &tag).expect_err("mp3 must be rejected");
        assert!(err.to_string().contains("SoundFormat"));
        // AVC 序列结束（PacketType 2）→ Ok(None)
        let tag = FlvTag {
            tag_type: TAG_VIDEO,
            timestamp_ms: 0,
            body: vec![0x17, 0x02],
        };
        assert!(flv_tag_to_packet(1, &tag).expect("eos").is_none());
        // MP3 轨 mux → Err
        let track = audio_track(Codec::Mp3, &[0xFF, 0xFB]);
        let packet = MediaPacket {
            track_id: 2,
            timestamp_ms: 0,
            keyframe: false,
            payload: vec![0xFF],
        };
        assert!(packet_to_flv_tag(&track, &packet).is_err());
        // track_id 不匹配 → Err
        let track = video_track(Codec::H264, fake_avcc().as_slice());
        let packet = MediaPacket {
            track_id: 9,
            timestamp_ms: 0,
            keyframe: true,
            payload: annexb_two_nals(),
        };
        assert!(packet_to_flv_tag(&track, &packet).is_err());
        // 空 config → subscriber_tags Err、config_tags 空
        let track = video_track(Codec::H264, &[]);
        assert!(subscriber_tags(&track).is_err());
        assert!(config_tags(&track).is_empty());
    }

    #[test]
    fn flv_parser_split_feeds() {
        // 组装完整文件流：头 + AAC 序列头 tag + AAC 数据 tag
        let asc = [0x12, 0x10];
        let track = audio_track(Codec::Aac, &asc);
        let mut stream = Vec::new();
        stream.extend_from_slice(&flv_header(true, true));
        for tag in config_tags(&track) {
            write_tag_stream(&mut stream, &tag);
        }
        let packet = MediaPacket {
            track_id: 2,
            timestamp_ms: 0x123456,
            keyframe: false,
            payload: vec![0xAA, 0xBB],
        };
        write_tag_stream(&mut stream, &packet_to_flv_tag(&track, &packet).expect("mux"));

        // 半个 tag 字节流两次喂入：逐 3 字节切片喂，最终全部解出
        let mut parser = FlvParser::new();
        let mut tags = Vec::new();
        for chunk in stream.chunks(3) {
            tags.extend(parser.feed(chunk));
        }
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].tag_type, TAG_AUDIO);
        assert_eq!(tags[0].body, vec![0xAF, 0x00, 0x12, 0x10]);
        assert_eq!(tags[1].tag_type, TAG_AUDIO);
        assert_eq!(tags[1].timestamp_ms, 0x123456);
        assert_eq!(tags[1].body, vec![0xAF, 0x01, 0xAA, 0xBB]);
        // 一次性整喂等价：一次喂入即解出文件头后全部 tag
        let mut parser = FlvParser::new();
        let tags = parser.feed(&stream);
        assert_eq!(tags.len(), 2);
        assert!(parser.feed(&[]).is_empty(), "缓冲耗尽后无更多输出");
        // 非法签名置毒（≥13 字节才进签名判定）：后续喂入恒空
        let mut parser = FlvParser::new();
        assert!(parser.feed(b"NOTFLV header bytes!").is_empty());
        assert!(parser.poisoned());
        assert!(parser.feed(&stream).is_empty());
    }

    #[test]
    fn mount_normalization_and_strip() {
        assert_eq!(normalize_mount("/live"), "/live");
        assert_eq!(normalize_mount("/live/"), "/live");
        assert_eq!(normalize_mount("live"), "/live");
        assert_eq!(normalize_mount(""), "/");
        assert_eq!(normalize_mount("/"), "/");
        assert_eq!(normalize_mount("///"), "/");
        // 挂载剥离：正常 / 根挂载 / 前缀相似不误吞
        assert_eq!(strip_mount("/live", "/live/app1/s1.flv"), Some("app1/s1.flv"));
        assert_eq!(strip_mount("/", "/app1/s1.flv"), Some("app1/s1.flv"));
        assert_eq!(strip_mount("/live", "/livex/app1.flv"), None);
        // 挂载根（无后续 '/'）不算命中：FLV 端点无从取得流路径，回落管线
        assert_eq!(strip_mount("/live", "/live"), None);
        assert_eq!(strip_mount("/live", "/live/"), Some(""));
        assert_eq!(strip_mount("/live", "/other/x.flv"), None);
    }

    #[test]
    fn tag_shape_variants() {
        // 经典 AVC：序列头（0x17 = keyframe + codec 7）/ 帧（0x27 = inter）
        let body = [0x17, 0x00, 0, 0, 0, 0xAA, 0xBB];
        let (codec, seq) = flv_tag_shape(TAG_VIDEO, &body).unwrap();
        assert_eq!(codec, Codec::H264);
        assert_eq!(seq.unwrap(), &[0xAA, 0xBB]);
        let body = [0x27, 0x01, 0x00, 0x00, 0x01, 0xCC];
        let (codec, seq) = flv_tag_shape(TAG_VIDEO, &body).unwrap();
        assert_eq!(codec, Codec::H264);
        assert!(seq.is_none());
        // Enhanced HEVC：CodedFramesX（packet type 3）与序列头
        let body = [0x80 | (1 << 4) | 0x03, b'h', b'v', b'c', b'1', 0xDD];
        let (codec, seq) = flv_tag_shape(TAG_VIDEO, &body).unwrap();
        assert_eq!(codec, Codec::H265);
        assert!(seq.is_none());
        let body = [0x80 | (1 << 4), b'h', b'v', b'c', b'1', 0xEE, 0xFF];
        let (codec, seq) = flv_tag_shape(TAG_VIDEO, &body).unwrap();
        assert_eq!(codec, Codec::H265);
        assert_eq!(seq.unwrap(), &[0xEE, 0xFF]);
        // Enhanced Opus / AV1 帧
        let body = [0x80 | 0x01, b'O', b'p', b'u', b's', 0x11];
        assert_eq!(flv_tag_shape(TAG_VIDEO, &body).unwrap().0, Codec::Opus);
        let body = [0x80 | 0x01, b'a', b'v', b'0', b'1', 0x22];
        assert_eq!(flv_tag_shape(TAG_VIDEO, &body).unwrap().0, Codec::Av1);
        // AAC：序列头 / 帧
        let body = [0xAF, 0x00, 0x12, 0x10];
        let (codec, seq) = flv_tag_shape(TAG_AUDIO, &body).unwrap();
        assert_eq!(codec, Codec::Aac);
        assert_eq!(seq.unwrap(), &[0x12, 0x10]);
        let body = [0xAF, 0x01, 0xFF];
        assert!(flv_tag_shape(TAG_AUDIO, &body).unwrap().1.is_none());

        // 不支持形态：MP3 音频（SoundFormat 2）/ 未知 FourCC / 非 AVC 经典视频
        assert!(flv_tag_shape(TAG_AUDIO, &[0x2B, 0x01, 0x02]).is_none());
        assert!(flv_tag_shape(TAG_VIDEO, &[0x9F, b'x', b'y', b'z', b'w', 0x01]).is_none());
        assert!(flv_tag_shape(TAG_VIDEO, &[0x27, 0x07, 0, 0, 1, 1]).is_none());
        // 未知 packet type
        assert!(flv_tag_shape(TAG_VIDEO, &[0x17, 0x02, 0, 0, 0, 1]).is_none());
        // 截断 enhanced
        assert!(flv_tag_shape(TAG_VIDEO, &[0x80, b'h', b'v']).is_none());
        // 空 body / 序列结束 / script tag → None
        assert!(flv_tag_shape(TAG_VIDEO, &[]).is_none());
        assert!(flv_tag_shape(TAG_AUDIO, &[0xAF, 0x02, 1]).is_none());
        assert!(flv_tag_shape(18, &[0x01]).is_none());
    }
}
