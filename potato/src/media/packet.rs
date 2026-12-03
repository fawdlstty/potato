//! hub 内统一媒体消息与编解码参数集小工具。
//!
//! 本模块定义 [`MediaPacket`]（hub 内唯一媒体消息形态）与轨道元信息类型，
//! 并提供 Annex B / AVCC 等参数集字节形态的转换小工具，供后续 FLV/HLS/RTMP
//! 等协议端点复用。

use std::fmt;

/// 媒体轨道类别
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub enum TrackKind {
    /// 视频轨
    Video,
    /// 音频轨
    Audio,
}

impl TrackKind {
    /// 小写字符串形式："video" / "audio"
    pub fn as_str(self) -> &'static str {
        match self {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
        }
    }
}

impl fmt::Display for TrackKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 编解码器
///
/// 归类（[`Codec::kind`]）：H264/H265/Av1 为视频，Aac/Opus/Mp3 为音频。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub enum Codec {
    /// H.264 / AVC
    H264,
    /// H.265 / HEVC
    H265,
    /// AV1
    Av1,
    /// AAC
    Aac,
    /// Opus
    Opus,
    /// MP3
    Mp3,
}

impl Codec {
    /// 编解码器所属轨道类别
    pub fn kind(self) -> TrackKind {
        match self {
            Codec::H264 | Codec::H265 | Codec::Av1 => TrackKind::Video,
            Codec::Aac | Codec::Opus | Codec::Mp3 => TrackKind::Audio,
        }
    }
}

/// hub 内统一媒体消息
///
/// payload 形态约定：
/// - 视频 = Annex B（`00 00 00 01` 起始码分隔的 NAL 流）；
/// - AAC = 裸 AAC 帧（无 ADTS）；
/// - Opus = 裸 Opus 包。
///
/// 时间戳统一毫秒（相对或绝对由发布侧保证单调；出 RTP/HLS 等端点时
/// 由端点按 90kHz 换算 ×90）。
#[derive(Clone, Debug)]
pub struct MediaPacket {
    /// 所属轨道 id（[`crate::media::TrackTable::register`] 返回值）
    pub track_id: u32,
    /// 时间戳（毫秒，单调）
    pub timestamp_ms: u64,
    /// 是否关键帧（仅视频轨有意义；音频包恒 false）
    pub keyframe: bool,
    /// 媒体载荷（形态见模块注释；后续演进为 Bytes 时由主会话统一改）
    pub payload: Vec<u8>,
}

/// 轨道解码配置（随 CodecConfig 存取，供 FLV sequence header / fMP4 init /
/// RTMP config 复用）
///
/// config 字段约定：
/// - H264 = avcC box body（AVCDecoderConfigurationRecord，不含 box 头 8 字节）；
/// - H265 = hvcC box body；
/// - Aac = AudioSpecificConfig 裸字节；
/// - Opus = OpusHead 裸字节。
#[derive(Clone, Debug)]
pub struct CodecConfig {
    /// 轨道类别（与 codec 类别一致）
    pub kind: TrackKind,
    /// 编解码器
    pub codec: Codec,
    /// 解码配置字节（形态见模块注释）
    pub config: Vec<u8>,
}

/// 订阅者可见的轨道元信息
#[derive(Clone, Debug, serde::Serialize)]
pub struct TrackInfo {
    /// 轨道 id
    pub track_id: u32,
    /// 轨道类别
    pub kind: TrackKind,
    /// 编解码器
    pub codec: Codec,
    /// 解码配置字节（形态见 [`CodecConfig`] 注释）
    pub config: Vec<u8>,
}

/// Annex B 起始码长度：`00 00 01`
const START_CODE_3: usize = 3;
/// Annex B 起始码长度：`00 00 00 01`
const START_CODE_4: usize = 4;

/// 在 `payload[from..]` 内寻找下一个 Annex B 起始码，返回（起始码起点，
/// 起始码后首个 NAL 字节偏移，均为绝对下标）。找不到返回 None。
fn find_start_code(payload: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = payload.len();
    let mut i = from;
    while i + 2 < len {
        // 4 字节起始码优先匹配（00 00 00 01 不可能命中 3 字节分支：
        // 前三字节 00 00 00 与 00 00 01 不等）
        if payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 0 && payload[i + 3] == 1 {
            return Some((i, i + START_CODE_4));
        }
        if payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 1 {
            return Some((i, i + START_CODE_3));
        }
        i += 1;
    }
    None
}

/// 按 Annex B 起始码（`00 00 00 01` / `00 00 01`）切分 NAL，返回各 NAL
/// 本体（不含起始码）的切片序列。空 NAL（连续起始码）跳过；无起始码
/// 时返回空 Vec。用于后续协议封装。
pub fn split_annex_b(payload: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let Some((_, mut nal_start)) = find_start_code(payload, 0) else {
        return nals;
    };
    let mut cursor = nal_start;
    while let Some((code_start, next_start)) = find_start_code(payload, cursor) {
        if nal_start < code_start {
            nals.push(&payload[nal_start..code_start]);
        }
        nal_start = next_start;
        cursor = next_start;
    }
    if nal_start < payload.len() {
        nals.push(&payload[nal_start..]);
    }
    nals
}

/// Annex B 转 4 字节大端长度前缀形态（fMP4 / FLV 用）：每个 NAL 前置
/// `u32::BE(nal.len())`。
pub fn annex_b_to_length_prefixed(payload: &[u8]) -> Vec<u8> {
    let nals = split_annex_b(payload);
    let mut out = Vec::with_capacity(payload.len());
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// 4 字节大端长度前缀形态转 Annex B：每个 NAL 前置 `00 00 00 01` 起始码。
/// 长度越界或剩余不足 4 字节时提前截断（不 panic）。
pub fn length_prefixed_to_annex_b(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    let mut cursor = 0usize;
    while cursor + 4 <= payload.len() {
        let nal_len = u32::from_be_bytes([
            payload[cursor],
            payload[cursor + 1],
            payload[cursor + 2],
            payload[cursor + 3],
        ]) as usize;
        cursor += 4;
        if nal_len > payload.len() - cursor {
            // 长度字段损坏：丢弃残尾，保证输出仍是合法 Annex B
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&payload[cursor..cursor + nal_len]);
        cursor += nal_len;
    }
    out
}

/// 由裸 SPS/PPS NAL 构造 AVCDecoderConfigurationRecord（avcC box body，
/// 不含 box 头）。
///
/// 固定形态：configurationVersion=1、单 SPS 单 PPS 条目、
/// lengthSizeMinusOne=3（NAL 用 4 字节长度前缀）。SPS/PPS 若带 Annex B
/// 起始码会先被剥离（只取 NAL 本体）。
pub fn build_avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let sps = strip_start_code(sps);
    let pps = strip_start_code(pps);
    let mut out = Vec::with_capacity(8 + sps.len() + pps.len());
    // configurationVersion = 1
    out.push(1);
    // AVCProfileIndication / profile_compatibility / AVCLevelIndication 取 SPS 前 3 字节
    for i in 1..4 {
        out.push(sps.get(i).copied().unwrap_or(0));
    }
    // reserved(111111) + lengthSizeMinusOne = 3
    out.push(0xFF);
    // reserved(111) + numOfSequenceParameterSets = 1
    out.push(0xE1);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    // numOfPictureParameterSets = 1
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

/// 剥离 NAL 头部的 Annex B 起始码（若有），返回 NAL 本体
fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[..4] == [0, 0, 0, 1] {
        return &nal[4..];
    }
    if nal.len() >= 3 && nal[..3] == [0, 0, 1] {
        return &nal[3..];
    }
    nal
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常见 baseline 档 SPS（H264）
    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    /// 常见 PPS
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    #[test]
    fn codec_kind_classification() {
        assert_eq!(Codec::H264.kind(), TrackKind::Video);
        assert_eq!(Codec::H265.kind(), TrackKind::Video);
        assert_eq!(Codec::Av1.kind(), TrackKind::Video);
        assert_eq!(Codec::Aac.kind(), TrackKind::Audio);
        assert_eq!(Codec::Opus.kind(), TrackKind::Audio);
        assert_eq!(Codec::Mp3.kind(), TrackKind::Audio);
        assert_eq!(TrackKind::Video.to_string(), "video");
        assert_eq!(TrackKind::Audio.to_string(), "audio");
        assert_eq!(TrackKind::Video.as_str(), "video");
    }

    #[test]
    fn build_avcc_bytes() {
        let avcc = build_avcc(SPS, PPS);
        // configurationVersion=1 + SPS[1..4] + 0xFF + 0xE1 + sps_len + SPS + 1 + pps_len + PPS
        let mut expect = Vec::new();
        expect.push(0x01);
        expect.extend_from_slice(&SPS[1..4]);
        expect.push(0xFF);
        expect.push(0xE1);
        expect.extend_from_slice(&(SPS.len() as u16).to_be_bytes());
        expect.extend_from_slice(SPS);
        expect.push(0x01);
        expect.extend_from_slice(&(PPS.len() as u16).to_be_bytes());
        expect.extend_from_slice(PPS);
        assert_eq!(avcc, expect);
        // 带 Annex B 起始码的输入等价（起始码被剥离）
        let mut sps_annexb = vec![0, 0, 0, 1];
        sps_annexb.extend_from_slice(SPS);
        let mut pps_annexb = vec![0, 0, 1];
        pps_annexb.extend_from_slice(PPS);
        assert_eq!(build_avcc(&sps_annexb, &pps_annexb), expect);
    }

    #[test]
    fn split_annex_b_mixed_start_codes() {
        // 4 字节起始码 + 3 字节起始码混合；含前导垃圾与连续起始码（空 NAL 跳过）
        let mut payload = vec![0xAB, 0xCD];
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(&[0x65, 0x11, 0x22]);
        payload.extend_from_slice(&[0, 0, 1]);
        payload.extend_from_slice(&[0x41, 0x33]);
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(&[0x68, 0x44]);
        let nals = split_annex_b(&payload);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x65, 0x11, 0x22]);
        assert_eq!(nals[1], &[0x41, 0x33]);
        assert_eq!(nals[2], &[0x68, 0x44]);
        // 无起始码 → 空
        assert!(split_annex_b(&[1, 2, 3]).is_empty());
        // 尾部无数据：起始码结尾
        let nals = split_annex_b(&[0, 0, 0, 1, 0x65]);
        assert_eq!(nals, vec![&[0x65u8][..]]);
    }

    #[test]
    fn annex_b_length_prefixed_roundtrip() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x01, 0x02]);
        payload.extend_from_slice(&[0, 0, 1, 0x41, 0x03]);
        let prefixed = annex_b_to_length_prefixed(&payload);
        let mut expect = Vec::new();
        expect.extend_from_slice(&3u32.to_be_bytes());
        expect.extend_from_slice(&[0x65, 0x01, 0x02]);
        expect.extend_from_slice(&2u32.to_be_bytes());
        expect.extend_from_slice(&[0x41, 0x03]);
        assert_eq!(prefixed, expect);
        // 互转往返
        let back = length_prefixed_to_annex_b(&prefixed);
        assert_eq!(back, vec![0, 0, 0, 1, 0x65, 0x01, 0x02, 0, 0, 0, 1, 0x41, 0x03]);
        assert_eq!(annex_b_to_length_prefixed(&back), expect);
        // 长度损坏不 panic（截断）
        let bad = [0u8, 0, 0, 100, 1, 2];
        assert!(length_prefixed_to_annex_b(&bad).is_empty());
        // 残尾不足 4 字节
        let short = [0u8, 0, 1];
        assert!(length_prefixed_to_annex_b(&short).is_empty());
    }
}
