#![cfg(feature = "media")]
//! RTP ↔ [`MediaPacket`](crate::media::MediaPacket) 桥：WHIP/WHEP hub 形态
//! 的媒体面转换层。
//!
//! - **入向（WHIP → hub）**：[`RtpInbound`] 持每轨一个的解包状态机，把
//!   远端 RTP 载荷经 rtc-rtp 的 depacketizer 重组为 hub 统一形态——
//!   H264 输出 Annex B（RFC 6184：单 NAL 包 / STAP-A 聚合 / FU-A 分片
//!   重组），Opus 输出裸包（RFC 7587 单包单帧）；H264 参数集（SPS/PPS）
//!   从载荷中提取供 `avcC` 注册，AUD/SPS/PPS 不进 hub 载荷。
//! - **出向（hub → WHEP）**：[`RtpOutbound`] 把 hub 毫秒时间戳换算
//!   90kHz（×90，u32 环回），经 rtc-rtp 的 payloader 打包为完整 RTP 包
//!   （H264 大帧自动 FU-A 分片，marker 置末片）。
//!
//! payload_type / ssrc 由会话层（whip_whep.rs）按协商结果给定，本层不
//! 参与 SDP。

use anyhow::{anyhow, Result};
use bytes::Bytes;
use rtc::rtp::codec::h264::{H264Packet, H264Payloader};
use rtc::rtp::codec::opus::{OpusPacket, OpusPayloader};
use rtc::rtp::packetizer::{Depacketizer, Payloader};
use rtc::rtp::{Header as RtpHeader, Packet as RtpPacket};

use crate::media::packet::{build_avcc, split_annex_b, Codec, CodecConfig, MediaPacket, TrackKind};

/// NAL 头字节取 NAL type 的掩码（RFC 6184 §5.3）
const NALU_TYPE_BITMASK: u8 = 0x1F;
/// H264 IDR 帧的 NAL type（RFC 6184 表 1）：keyframe 判定依据
const NAL_IDR_TYPE: u8 = 5;
/// SPS NAL type（RFC 6184）
const NAL_SPS_TYPE: u8 = 7;
/// PPS NAL type（RFC 6184）
const NAL_PPS_TYPE: u8 = 8;
/// AUD NAL type（RFC 6184）：从 hub 载荷剥离
const NAL_AUD_TYPE: u8 = 9;
/// RTP 时间戳时钟：90kHz（视频 RFC 3551；Opus 经 SDP 亦协商为 48000 但
/// WebRTC 实现统一按 48000/1000=48 折算毫秒——这里入向按 SDP 传入的
/// clock 折算，出向 video 90、audio 48 由会话层换算后传入毫秒）
const RTP_CLOCK_MS_VIDEO: u64 = 90;

/// WHIP 入向解包事件
#[derive(Debug)]
pub enum InboundEvent {
    /// 参数集齐备，请求注册轨道（携带 [`CodecConfig`]）；同载荷附带的
    /// 数据帧经 [`RtpInbound::take_pending`] 领取，保证注册先于首包。
    RegisterTrack(CodecConfig),
    /// 一帧重组完成的 hub 包（H264 = Annex B；Opus = 裸包）
    Packet(MediaPacket),
    /// 无输出（FU-A 中间片、纯参数集/AUD 包、待注册期间暂存的数据帧）
    None_,
}

/// WHIP 入向解包状态机（每远端 track 一个）
pub struct RtpInbound {
    codec: Codec,
    /// H264 解包器（RFC 6184：单 NAL / STAP-A / FU-A 重组）
    h264: Option<H264Packet>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// avcC 已注册（避免重复注册；后续 SPS 变化只更新字段不重注册）
    config_registered: bool,
    /// hub 轨道 id（注册前 0；RegisterTrack 后由上层回填）
    pub track_id: u32,
    /// Opus 声道数（OpusHead 用；从 SDP 协商结果传入）
    opus_channels: u8,
    /// 注册事件先行时暂存的数据帧（待注册完成后经 take_pending 领取）
    pending: Option<PendingFrame>,
}

/// 待注册期间暂存的数据帧（track_id 确定后才物化 MediaPacket）
struct PendingFrame {
    payload: Vec<u8>,
    keyframe: bool,
    timestamp_ms: u64,
}

impl RtpInbound {
    /// 按 codec 构造（Opus 声道数默认 2）；其他 codec 由上层直接忽略该
    /// track（透传不转码约束，见 whip_whep.rs 的 codec 判定）。
    pub fn new(codec: Codec) -> Self {
        Self::with_opus_channels(codec, 2)
    }

    /// 指定 Opus 声道数构造（H264 忽略该参数）
    pub fn with_opus_channels(codec: Codec, opus_channels: u8) -> Self {
        Self {
            h264: match codec {
                Codec::H264 => Some(H264Packet::default()),
                _ => None,
            },
            codec,
            sps: None,
            pps: None,
            config_registered: false,
            track_id: 0,
            opus_channels,
            pending: None,
        }
    }

    /// 预置 H264 带外参数集（SDP sprop-parameter-sets，RFC 6184 §8.1）：
    /// 优先于带内 NAL 7/8 提取——预置后首个数据 NAL 即可触发注册，不必等
    /// 参数集随 RTP 到达；带内参数集仍可覆盖预置值（编码器中途换参场景）。
    /// 仅 H264 生效。
    pub fn set_parameter_sets(&mut self, sps: Vec<u8>, pps: Vec<u8>) {
        if self.codec == Codec::H264 {
            self.sps = Some(sps);
            self.pps = Some(pps);
        }
    }

    /// 喂一个 RTP 载荷 → 出 0..1 个事件（H264 分片重组由 depacketizer
    /// 内部完成；FU-A 中间片返回 `None_`）。
    ///
    /// H264：depacketize 出 Annex B 后扫描 NAL——SPS(7)/PPS(8) 提取更新
    /// 字段，两者齐且未注册则产生 `RegisterTrack`（带 build_avcc 结果），
    /// AUD(9)/SPS/PPS 从载荷剥离不进 hub payload；Opus：depacketize 直出
    /// 裸包，首个包触发 `RegisterTrack`（OpusHead）。
    ///
    /// `timestamp_ms` 为会话层按 RTP 时钟折算的毫秒（首包 base 归零）。
    pub fn feed(&mut self, rtp_payload: &[u8], timestamp_ms: u64) -> Result<InboundEvent> {
        match self.codec {
            Codec::H264 => self.feed_h264(rtp_payload, timestamp_ms),
            Codec::Opus => self.feed_opus(rtp_payload, timestamp_ms),
            // 其他 codec 不应构造本状态机；防御性返回空事件
            _ => Ok(InboundEvent::None_),
        }
    }

    /// 领取注册事件先行时暂存的数据帧（在回填 `track_id` 之后调用，
    /// 保证 MediaPacket.track_id 正确；至多暂存一帧——H264 一个 RTP 载荷
    /// 至多重组出一帧）。
    pub fn take_pending(&mut self) -> Option<MediaPacket> {
        let frame = self.pending.take()?;
        Some(MediaPacket {
            track_id: self.track_id,
            timestamp_ms: frame.timestamp_ms,
            keyframe: frame.keyframe,
            payload: frame.payload,
        })
    }

    fn feed_h264(&mut self, rtp_payload: &[u8], timestamp_ms: u64) -> Result<InboundEvent> {
        let depacketizer = self
            .h264
            .as_mut()
            .ok_or_else(|| anyhow!("RtpInbound is not configured for H264"))?;
        let annexb = depacketizer
            .depacketize(&Bytes::copy_from_slice(rtp_payload))
            .map_err(|e| anyhow!("h264 depacketize: {e}"))?;
        // FU-A 中间片：depacketize 返回空（等末片）
        if annexb.is_empty() {
            return Ok(InboundEvent::None_);
        }

        // 扫描 NAL：提取参数集、剥 AUD，剩余 NAL 重排为干净 Annex B
        let mut data_nals: Vec<&[u8]> = Vec::new();
        for nal in split_annex_b(&annexb) {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & NALU_TYPE_BITMASK {
                NAL_SPS_TYPE => self.sps = Some(nal.to_vec()),
                NAL_PPS_TYPE => self.pps = Some(nal.to_vec()),
                NAL_AUD_TYPE => {} // AUD 剥离不进 hub 载荷
                _ => data_nals.push(nal),
            }
        }

        // 参数集齐备且未注册 → RegisterTrack 事件先行；同载荷附带的数据
        // 帧暂存（take_pending 领取），保证注册先于首包进 hub
        if !self.config_registered {
            if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                self.config_registered = true;
                if !data_nals.is_empty() {
                    self.pending = Some(PendingFrame {
                        payload: join_annex_b(&data_nals),
                        keyframe: has_idr(&data_nals),
                        timestamp_ms,
                    });
                }
                return Ok(InboundEvent::RegisterTrack(CodecConfig {
                    kind: TrackKind::Video,
                    codec: Codec::H264,
                    config: build_avcc(sps, pps),
                }));
            }
        }

        if data_nals.is_empty() {
            // 纯参数集 / AUD / filler 包：无数据输出
            return Ok(InboundEvent::None_);
        }
        Ok(InboundEvent::Packet(MediaPacket {
            track_id: self.track_id,
            timestamp_ms,
            keyframe: has_idr(&data_nals),
            payload: join_annex_b(&data_nals),
        }))
    }

    fn feed_opus(&mut self, rtp_payload: &[u8], timestamp_ms: u64) -> Result<InboundEvent> {
        if !self.config_registered {
            self.config_registered = true;
            return Ok(InboundEvent::RegisterTrack(CodecConfig {
                kind: TrackKind::Audio,
                codec: Codec::Opus,
                config: build_opus_head(self.opus_channels),
            }));
        }
        // RFC 7587：单 RTP 包单 Opus 帧，depacketize 原样透传（裸包）
        let mut depacketizer = OpusPacket;
        let frame = depacketizer
            .depacketize(&Bytes::copy_from_slice(rtp_payload))
            .map_err(|e| anyhow!("opus depacketize: {e}"))?;
        Ok(InboundEvent::Packet(MediaPacket {
            track_id: self.track_id,
            timestamp_ms,
            keyframe: false, // 音频恒 false
            payload: frame.to_vec(),
        }))
    }
}

/// WHEP 出向打包器（每订阅会话每轨一个）
pub struct RtpOutbound {
    codec: Codec,
    /// H264 payloader（携带 SPS/PPS 以 STAP-A 聚合首包，RFC 6184 §5.7.1）
    h264: Option<H264Payloader>,
    ssrc: u32,
    payload_type: u8,
    /// 下一个序号（先自增再使用，首包 seq = 1；u16 环回）
    seq: u16,
    /// 打包 MTU（单包上限；H264 FU-A 分片阈值）
    mtu: usize,
}

impl RtpOutbound {
    /// 按 codec 构造（默认 MTU 1200——WebRTC 常见安全值）
    pub fn new(codec: Codec, payload_type: u8, ssrc: u32) -> Self {
        Self {
            h264: match codec {
                Codec::H264 => Some(H264Payloader::default()),
                _ => None,
            },
            codec,
            ssrc,
            payload_type,
            seq: 0,
            mtu: 1200,
        }
    }

    /// 自定义 MTU（测试用）
    pub fn with_mtu(mut self, mtu: usize) -> Self {
        self.mtu = mtu.max(8);
        self
    }

    /// MediaPacket → 完整 RTP 包序列（header version 2 / 协商 PT / ssrc /
    /// seq 逐包递增 / timestamp = ms×90 u32 环回；video marker 置末片，
    /// audio marker 恒 false——RFC 3551：marker 仅表示 talkspurt 起点）。
    ///
    /// 返回 [`RtpPacket`] 而非裸字节：TrackLocalStaticRTP::write_rtp 直接
    /// 吃 Packet 结构，免一次 marshal/unmarshal 往返；字段即字节形态的
    /// 权威来源（marshal 由 rtc-rtp 完成）。
    pub fn packetize(&mut self, packet: &MediaPacket) -> Result<Vec<RtpPacket>> {
        let payload = Bytes::from(packet.payload.clone());
        let chunks = match self.codec {
            Codec::H264 => self
                .h264
                .as_mut()
                .ok_or_else(|| anyhow!("RtpOutbound is not configured for H264"))?
                .payload(self.mtu, &payload)
                .map_err(|e| anyhow!("h264 payloader: {e}"))?,
            Codec::Opus => OpusPayloader
                .payload(self.mtu, &payload)
                .map_err(|e| anyhow!("opus payloader: {e}"))?,
            // 其他 codec 不应构造本打包器（调用方 plan 过滤保证）
            _ => return Err(anyhow!("RtpOutbound does not support {codec:?}", codec = self.codec)),
        };
        if chunks.is_empty() {
            return Ok(Vec::new());
        }

        // 毫秒 ×90 → u32 环回（90kHz；换算先截 u32 再乘，环回语义一致）
        let timestamp = (packet.timestamp_ms as u32).wrapping_mul(RTP_CLOCK_MS_VIDEO as u32);
        let is_video = self.codec == Codec::H264;
        let last = chunks.len() - 1;
        let mut out = Vec::with_capacity(chunks.len());
        for (i, chunk) in chunks.iter().enumerate() {
            self.seq = self.seq.wrapping_add(1);
            out.push(RtpPacket {
                header: RtpHeader {
                    version: 2,
                    padding: false,
                    extension: false,
                    // video：帧末片置 marker（含单包帧）；audio 恒 false
                    marker: is_video && i == last,
                    payload_type: self.payload_type,
                    sequence_number: self.seq,
                    timestamp,
                    ssrc: self.ssrc,
                    ..Default::default()
                },
                payload: chunk.clone(),
            });
        }
        Ok(out)
    }
}

/// 判断 NAL 序列里是否含 IDR（RFC 6184：NAL type 5）——hub keyframe 依据
fn has_idr(nals: &[&[u8]]) -> bool {
    nals.iter()
        .any(|nal| !nal.is_empty() && nal[0] & NALU_TYPE_BITMASK == NAL_IDR_TYPE)
}

/// NAL 序列拼为 Annex B（统一 4 字节起始码 `00 00 00 01`）
fn join_annex_b(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// 构造 OpusHead（RFC 7845 §5.1 / Ogg Opus 封装）：
/// magic "OpusHead" + version 1 + channels + preskip 312 (u16 LE) +
/// 输入采样率 48000 (u32 LE) + output gain 0 (i16 LE) + mapping family 0。
pub(crate) fn build_opus_head(channels: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(19);
    out.extend_from_slice(b"OpusHead");
    out.push(1); // version
    out.push(channels);
    out.extend_from_slice(&312u16.to_le_bytes()); // pre-skip
    out.extend_from_slice(&48000u32.to_le_bytes()); // input sample rate
    out.extend_from_slice(&0i16.to_le_bytes()); // output gain
    out.push(0); // channel mapping family
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常见 SPS（media/packet.rs 测试样例本体 + 正确的 SPS NAL 头 0x67：
    /// NRI=3、type=7——NAL type 提取依赖头字节，样例须为合法 Annex B 形态）
    const SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20,
        0x60, 0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03,
        0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    /// 常见 PPS（头字节 0x68：NRI=3、type=8）
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        join_annex_b(nals)
    }

    /// 断言 Annex B 出包形态：起始码切分后与期望 NAL 序列一致
    fn assert_annex_b(payload: &[u8], expect_nals: &[&[u8]]) {
        let nals = split_annex_b(payload);
        assert_eq!(nals.len(), expect_nals.len(), "nal count mismatch");
        for (got, want) in nals.iter().zip(expect_nals) {
            assert_eq!(got, want);
        }
    }

    // ---------- RtpInbound：H264 ----------

    /// 单 NAL 包（non-IDR）：出 Annex B，keyframe=false，track_id 回填生效
    #[test]
    fn inbound_h264_single_nal() {
        let mut inbound = RtpInbound::new(Codec::H264);
        // 预注册（参数集已齐）后走数据路径
        inbound.config_registered = true;
        inbound.track_id = 7;

        let nal = [0x41, 0x11, 0x22, 0x33]; // non-IDR slice (type 1)
        let event = inbound.feed(&nal, 33).expect("feed ok");
        match event {
            InboundEvent::Packet(mp) => {
                assert_eq!(mp.track_id, 7);
                assert_eq!(mp.timestamp_ms, 33);
                assert!(!mp.keyframe);
                assert_annex_b(&mp.payload, &[&nal]);
            }
            other => panic!("expect Packet, got {other:?}"),
        }
    }

    /// FU-A 分片重组：首/中/末三片 → None_/None_/Packet（重组出原 NAL，
    /// IDR 判 keyframe=true）
    #[test]
    fn inbound_h264_fua_reassembly() {
        let mut inbound = RtpInbound::new(Codec::H264);
        inbound.config_registered = true;
        inbound.track_id = 1;

        // 原 NAL：IDR（type 5，NRI=0x60），载荷 50 字节
        let mut nal = vec![0x65u8];
        nal.extend(0x10u8..=0x10 + 49);

        // 手工切 FU-A：两片
        let (head, tail) = nal.split_at(30);
        let indicator = nal[0] & 0xE0; // F+NRI 透传
        let frag1 = [
            &[indicator | 28u8][..],
            &[0x80 | 5][..], // S=1, E=0, type=5
            &head[1..],
        ]
        .concat();
        let frag2 = [
            &[indicator | 28u8][..],
            &[0x40 | 5][..], // S=0, E=1, type=5
            tail,
        ]
        .concat();

        let event = inbound.feed(&frag1, 0).expect("feed frag1");
        assert!(matches!(event, InboundEvent::None_), "mid-fragment is None_");
        let event = inbound.feed(&frag2, 0).expect("feed frag2");
        match event {
            InboundEvent::Packet(mp) => {
                assert!(mp.keyframe, "IDR must set keyframe");
                assert_annex_b(&mp.payload, &[&nal]);
            }
            other => panic!("expect Packet, got {other:?}"),
        }
    }

    /// STAP-A：SPS+PPS 首包 → RegisterTrack（avcC 字节正确），无数据包
    #[test]
    fn inbound_h264_stapa_parameter_sets_register() {
        let mut inbound = RtpInbound::new(Codec::H264);
        // STAP-A: header 0x78 + (len + nal)...
        let mut payload = vec![0x78u8];
        payload.extend_from_slice(&(SPS.len() as u16).to_be_bytes());
        payload.extend_from_slice(SPS);
        payload.extend_from_slice(&(PPS.len() as u16).to_be_bytes());
        payload.extend_from_slice(PPS);

        let event = inbound.feed(&payload, 0).expect("feed stap-a");
        match event {
            InboundEvent::RegisterTrack(cfg) => {
                assert_eq!(cfg.kind, TrackKind::Video);
                assert_eq!(cfg.codec, Codec::H264);
                assert_eq!(cfg.config, build_avcc(SPS, PPS), "avcC must match");
            }
            other => panic!("expect RegisterTrack, got {other:?}"),
        }
        assert!(inbound.take_pending().is_none(), "纯参数集包无数据帧");
        // 重复注册被抑制
        let event = inbound.feed(&payload, 0).expect("feed again");
        assert!(matches!(event, InboundEvent::None_));
    }

    /// STAP-A：SPS+PPS+IDR 同载荷 → RegisterTrack 先行 + pending 帧领取
    /// （剥离参数集/AUD，载荷只含 IDR，keyframe=true）
    #[test]
    fn inbound_h264_stapa_mixed_register_then_pending_frame() {
        let mut inbound = RtpInbound::new(Codec::H264);
        let idr: &[u8] = &[0x65, 0xAA, 0xBB, 0xCC];
        let aud: &[u8] = &[0x09, 0x10];
        let mut payload = vec![0x78u8];
        for nal in [SPS, PPS, aud, idr] {
            payload.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            payload.extend_from_slice(nal);
        }

        let event = inbound.feed(&payload, 10).expect("feed stap-a mixed");
        assert!(
            matches!(event, InboundEvent::RegisterTrack(_)),
            "expect RegisterTrack first, got {event:?}"
        );
        inbound.track_id = 3;
        let frame = inbound.take_pending().expect("pending frame");
        assert_eq!(frame.track_id, 3, "take_pending must backfill track_id");
        assert_eq!(frame.timestamp_ms, 10);
        assert!(frame.keyframe);
        // SPS/PPS/AUD 剥离：载荷只含 IDR
        assert_annex_b(&frame.payload, &[idr]);
        assert!(
            !frame.payload.windows(2).any(|w| w == [0x64, 0x00]),
            "payload must not carry SPS bytes"
        );
        assert!(inbound.take_pending().is_none(), "pending 取一次即空");
    }

    /// AUD 单包：剥离后无输出（None_）
    #[test]
    fn inbound_h264_aud_only_is_dropped() {
        let mut inbound = RtpInbound::new(Codec::H264);
        inbound.config_registered = true;
        let event = inbound.feed(&[0x09, 0x10], 0).expect("feed aud");
        assert!(matches!(event, InboundEvent::None_));
    }

    /// 不支持的 codec（防御路径，上层不会构造）：feed 恒返回空事件
    #[test]
    fn inbound_unsupported_codec_is_noop() {
        let mut inbound = RtpInbound::new(Codec::Opus);
        inbound.codec = Codec::Aac; // 防御路径：不存在的组合
        let event = inbound.feed(&[1, 2], 0).expect("feed ok");
        assert!(matches!(event, InboundEvent::None_));
    }

    // ---------- RtpInbound：Opus ----------

    /// 首包触发 RegisterTrack；OpusHead 字节形态逐字段断言
    #[test]
    fn inbound_opus_head_and_passthrough() {
        let mut inbound = RtpInbound::with_opus_channels(Codec::Opus, 2);
        let event = inbound.feed(&[0xFC, 0xFF, 0xFE], 0).expect("feed opus");
        match event {
            InboundEvent::RegisterTrack(cfg) => {
                assert_eq!(cfg.kind, TrackKind::Audio);
                assert_eq!(cfg.codec, Codec::Opus);
                let head = &cfg.config;
                assert_eq!(&head[..8], b"OpusHead", "magic");
                assert_eq!(head[8], 1, "version");
                assert_eq!(head[9], 2, "channels");
                assert_eq!(u16::from_le_bytes([head[10], head[11]]), 312, "pre-skip");
                assert_eq!(
                    u32::from_le_bytes([head[12], head[13], head[14], head[15]]),
                    48000,
                    "input sample rate"
                );
                assert_eq!(i16::from_le_bytes([head[16], head[17]]), 0, "output gain");
                assert_eq!(head[18], 0, "mapping family");
                assert_eq!(head.len(), 19);
            }
            other => panic!("expect RegisterTrack, got {other:?}"),
        }
        // 第二包直出裸包
        let event = inbound.feed(&[0x01, 0x02], 20).expect("feed opus 2");
        match event {
            InboundEvent::Packet(mp) => {
                assert!(!mp.keyframe, "audio keyframe must be false");
                assert_eq!(mp.payload, vec![0x01, 0x02]);
                assert_eq!(mp.timestamp_ms, 20);
            }
            other => panic!("expect Packet, got {other:?}"),
        }
    }

    // ---------- RtpOutbound ----------

    /// header 字段：version/PT/ssrc/seq 连续/timestamp=ms×90/marker 音频恒 false
    #[test]
    fn outbound_opus_header_fields() {
        let mut out = RtpOutbound::new(Codec::Opus, 111, 0xDEADBEEF);
        let mp = MediaPacket {
            track_id: 1,
            timestamp_ms: 1000,
            keyframe: false,
            payload: vec![0xFC, 0xFF],
        };
        let packets = out.packetize(&mp).expect("packetize");
        assert_eq!(packets.len(), 1, "opus 单包单帧");
        let p = &packets[0];
        assert_eq!(p.header.version, 2);
        assert_eq!(p.header.payload_type, 111);
        assert_eq!(p.header.ssrc, 0xDEADBEEF);
        assert_eq!(p.header.sequence_number, 1, "首包 seq=1");
        assert_eq!(p.header.timestamp, 90_000, "1000ms × 90");
        assert!(!p.header.marker, "audio marker 恒 false");
        assert_eq!(p.payload, vec![0xFC, 0xFF]);

        // seq 连续 + timestamp 环回：ms 极大值先截 u32（4294967295+1000 → 999）
        // 再 ×90 = 89910
        let mp2 = MediaPacket {
            track_id: 1,
            timestamp_ms: u64::from(u32::MAX) + 1000,
            keyframe: false,
            payload: vec![0x01],
        };
        let packets = out.packetize(&mp2).expect("packetize 2");
        assert_eq!(packets[0].header.sequence_number, 2);
        assert_eq!(packets[0].header.timestamp, 89_910, "u32 环回");
    }

    /// H264 大帧 FU-A 分片：seq 连续、marker 仅末片、payload 重组回原帧
    ///（经 rtc-rtp H264Packet depacketizer 解回比对）
    #[test]
    fn outbound_h264_fua_roundtrip_via_decoder() {
        let mut out = RtpOutbound::new(Codec::H264, 102, 42).with_mtu(1200);
        // 3000 字节 IDR 帧
        let mut nal = vec![0x65u8];
        nal.extend((0u32..2999).map(|i| (i % 251) as u8));
        let mp = MediaPacket {
            track_id: 1,
            timestamp_ms: 33,
            keyframe: true,
            payload: annex_b(&[&nal]),
        };
        let packets = out.packetize(&mp).expect("packetize");
        assert!(packets.len() >= 3, "3000B 帧 @1200 MTU 应分 ≥3 片");
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.header.version, 2);
            assert_eq!(p.header.payload_type, 102);
            assert_eq!(p.header.ssrc, 42);
            assert_eq!(p.header.sequence_number, i as u16 + 1, "seq 连续");
            assert_eq!(p.header.timestamp, 33 * 90, "timestamp = ms × 90");
            assert_eq!(p.header.marker, i == packets.len() - 1, "marker 仅末片");
            assert!(p.payload.len() <= 1200, "分片不超 MTU");
        }

        // 用 rtc-rtp 解码器重组回原帧
        let mut depacketizer = H264Packet::default();
        let mut reassembled = Vec::new();
        for p in &packets {
            let chunk = depacketizer
                .depacketize(&p.payload)
                .expect("depacketize fragment");
            reassembled.extend_from_slice(&chunk);
        }
        assert_eq!(reassembled, annex_b(&[&nal]), "FU-A 重组还原原 NAL");
    }

    /// H264 小帧：单包直传（无分片），marker=true（单包即末片）；
    /// SPS/PPS 由 payloader STAP-A 聚合进首包（RFC 6184 §5.7.1）
    #[test]
    fn outbound_h264_small_frame_single_packet() {
        let mut out = RtpOutbound::new(Codec::H264, 102, 7);
        let nal: &[u8] = &[0x41, 0x01, 0x02];
        let mp = MediaPacket {
            track_id: 1,
            timestamp_ms: 0,
            keyframe: false,
            payload: annex_b(&[nal]),
        };
        let packets = out.packetize(&mp).expect("packetize");
        assert_eq!(packets.len(), 1);
        assert!(packets[0].header.marker, "单包帧 marker=true");
        assert_eq!(packets[0].payload, nal, "小帧载荷原样（无起始码）");
    }

    /// 空载荷包不出 RTP 包
    #[test]
    fn outbound_empty_payload_yields_no_packets() {
        let mut out = RtpOutbound::new(Codec::H264, 102, 7);
        let mp = MediaPacket {
            track_id: 1,
            timestamp_ms: 0,
            keyframe: false,
            payload: Vec::new(),
        };
        assert!(out.packetize(&mp).expect("packetize").is_empty());
    }

    /// H264 大帧 timestamp 环回与 marker 组合回归（ms 极大 → u32 wrap）
    #[test]
    fn outbound_h264_timestamp_wrap() {
        let mut out = RtpOutbound::new(Codec::H264, 102, 7);
        let nal: &[u8] = &[0x65, 0x01];
        let mp = MediaPacket {
            track_id: 1,
            timestamp_ms: (u32::MAX as u64) / 90 + 5, // ×90 后溢出 u32
            keyframe: true,
            payload: annex_b(&[nal]),
        };
        let packets = out.packetize(&mp).expect("packetize");
        assert_eq!(packets.len(), 1);
        // (u32::MAX/90 + 5) 截 u32 = 47721863，×90 = 4294967670 mod 2^32 = 374
        assert_eq!(packets[0].header.timestamp, 374);
    }
}
