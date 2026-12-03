//! fMP4（fragmented MP4）封装器：HLS init 段（ftyp + moov）与媒体段
//! （moof + mdat）的手写 ISO-BMFF 构造。
//!
//! 口径：
//! - timescale 统一 1000（毫秒直写；hub 时间戳即毫秒，无需 ×90——那是
//!   RTP 口径）；
//! - 视频 payload = Annex B（hub 口径）→ 4 字节大端长度前缀 NAL 流写入
//!   mdat（[`super::packet::annex_b_to_length_prefixed`]）；AAC = 裸帧、
//!   Opus = 裸包原样直写；
//! - config 形态（[`CodecConfig::config`]）：H264 = avcC box body、
//!   H265 = hvcC box body、Aac = AudioSpecificConfig 裸字节、Opus =
//!   OpusHead 裸字节——全部原文直装对应 sample entry 的配置 box；
//! - init 段 moov 带 mvex/trex（每轨一个，default 全零）：每样本的
//!   duration/size/flags 全部显式写进 trun，不依赖 trex 默认值；
//! - 段内样本 duration = 同轨下一样本 ts 差（末样本取前一个差值；同轨
//!   仅一样本时取 0——EXTINF 语义由 playlist 层给出）；
//! - sample flags：关键帧 0x02000000（depends_on = 2），非关键帧
//!   0x01010000（depends_on = 1 + non_sync）；
//! - moof 每轨一个 traf，tfhd 带 base_data_offset（该轨样本在 mdat 内
//!   的绝对偏移，随 finish 定位回填）、tfdt v1 带段内首样本毫秒
//!   decode time。
//!
//! 验收铁证见文件底部 `#[cfg(test)]`：用 `mp4` crate（alfg/mp4 0.14）的
//! [`mp4::Mp4Reader`] 读回 init + fragment，断言 codec / 样本数 / 时长 /
//! 字节往返。已知限制：该 crate 对 fragmented 读样本只支持各 traf 首样
//! 本（sample_offset 不累计 traf 内样本偏移），深样本字节用 crate 解析
//! 出的 base_data_offset + trun sample_sizes 手工比对 mdat。

use std::collections::BTreeMap;

use super::packet::{annex_b_to_length_prefixed, Codec, TrackInfo, TrackKind};

/// 关键帧 sample flags（depends_on = 2，独立样本）
const SAMPLE_FLAG_SYNC: u32 = 0x0200_0000;
/// 非关键帧 sample flags（depends_on = 1 + sample_is_non_sync_sample）
const SAMPLE_FLAG_NON_SYNC: u32 = 0x0101_0000;

// ============================================================
// box 序列化小工具
// ============================================================

/// 写一个 box：`[u32 size BE][fourcc][body]`（本模块所有 box 均 < 4GB，
/// 不使用 64 位 size 形态）
fn push_box(out: &mut Vec<u8>, fourcc: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&((body.len() as u32 + 8).to_be_bytes()));
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
}

/// 写一个 FullBox：`[u32 size][fourcc][version:1][flags:3][payload]`
fn push_full_box(out: &mut Vec<u8>, fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags.to_be_bytes()[1..4]);
    body.extend_from_slice(payload);
    push_box(out, fourcc, &body);
}

/// unity 变换矩阵（ISO/IEC 14496-12 标准值，9 个 i32）
fn push_unity_matrix(out: &mut Vec<u8>) {
    for v in [
        0x0001_0000i32, 0, 0, //
        0, 0x0001_0000, 0, //
        0, 0, 0x4000_0000,
    ] {
        out.extend_from_slice(&v.to_be_bytes());
    }
}

// ============================================================
// 比特流读取器（SPS exp-golomb / ASC 解析用）
// ============================================================

/// MSB 在前的比特流读取器：读越界时置 exhausted 并返回 0（调用方以
/// exhausted 判失败）
struct BitReader<'a> {
    data: &'a [u8],
    /// 下一个待读比特下标
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn exhausted(&self) -> bool {
        self.pos >= self.data.len() * 8
    }

    /// 读 1 比特；越界返回 false 并置 exhausted
    fn read_bit(&mut self) -> Option<bool> {
        if self.exhausted() {
            return None;
        }
        let byte = self.data[self.pos / 8];
        let bit = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(bit != 0)
    }

    /// 读 n 比特为 u32；越界返回 None
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Some(value)
    }

    /// 无符号 Exp-Golomb：前导零计数 k，读 k 个零 + 1 + k 比特数值
    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while !self.read_bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        self.read_bits(zeros)
            .map(|suffix| (1u32 << zeros) - 1 + suffix)
    }

    /// 有符号 Exp-Golomb（se(v)）
    fn read_se(&mut self) -> Option<i32> {
        let ue = self.read_ue()?;
        let k = ue.div_ceil(2) as i32;
        Some(if ue % 2 == 1 { k } else { -k })
    }
}

// ============================================================
// SPS 宽高解析
// ============================================================

/// 由裸 H264 SPS NAL（可带 Annex B 起始码）解析宽高。
///
/// 常规 profile（含 baseline/main/high）完整解析：exp-golomb 语法元素 +
/// high profile 的 chroma_format/bit_depth/scaling list 分支 + 帧裁剪
/// （按 4:2:0 裁剪单位）。任何语法异常返回 None（调用方置宽高 0）。
pub fn parse_h264_sps_dimensions(sps: &[u8]) -> Option<(u16, u16)> {
    // 剥起始码，跳过 NAL 头 1 字节（forbidden_zero|nal_ref_idc|type=7）
    let mut r = BitReader::new(&strip_annex_b(sps)[1..]);
    let profile_idc = r.read_bits(8)?;
    let _constraints = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let _sps_id = r.read_ue()?;

    // high profile 族才有的额外语法元素（H.264 Table 6-4）
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.read_ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane = r.read_bit()?;
        }
        let _bit_depth_luma = r.read_ue()?;
        let _bit_depth_chroma = r.read_ue()?;
        let _qpprime_y_zero = r.read_bit()?;
        let scaling_matrix_present = r.read_bit()?;
        if scaling_matrix_present {
            // 8 个 luma list + chroma_format_idc == 3 时再 4 个
            let list_count = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..list_count {
                let present = r.read_bit()?;
                if present {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let _log2_max_frame_num = r.read_ue()?;
    match r.read_ue()? {
        // pic_order_cnt_type
        0 => {
            let _log2_max_poc_lsb = r.read_ue()?;
        }
        1 => {
            let _delta_poc_always_zero = r.read_bit()?;
            let _offset_non_ref = r.read_se()?;
            let _offset_top_bottom = r.read_se()?;
            let cycles = r.read_ue()?;
            for _ in 0..cycles {
                let _offset = r.read_se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    let _max_num_ref_frames = r.read_ue()?;
    let _gaps_allowed = r.read_bit()?;
    let width_mbs = r.read_ue()?;
    let height_map_units = r.read_ue()?;
    let frame_mbs_only = r.read_bit()?;
    if !frame_mbs_only {
        let _mb_adaptive = r.read_bit()?;
    }
    // 帧场混合（frame_mbs_only=0）时高度按宏块行 ×2
    let mut width = (width_mbs as u64 + 1) * 16;
    let mut height = (height_map_units as u64 + 1) * 16 * (u64::from(!frame_mbs_only) + 1);
    let _direct_8x8 = r.read_bit()?;
    let frame_cropping = r.read_bit()?;
    if frame_cropping {
        let crop_l = r.read_ue()?;
        let crop_r = r.read_ue()?;
        let crop_t = r.read_ue()?;
        let crop_b = r.read_ue()?;
        // 4:2:0 渐进裁剪单位（ChromaArrayType==1）：横 2 纵 2
        width = width.saturating_sub((crop_l as u64 + crop_r as u64) * 2);
        height = height.saturating_sub((crop_t as u64 + crop_b as u64) * 2);
    }
    if width == 0 || height == 0 || width > u16::MAX as u64 || height > u16::MAX as u64 {
        return None;
    }
    Some((width as u16, height as u16))
}

/// 跳过 H.264 scaling list（sizeOfScalingList 个元素的 delta_scale 循环）
fn skip_scaling_list(r: &mut BitReader<'_>, size: u32) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.read_se()?;
            next_scale = (last_scale + delta + 256).rem_euclid(256);
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

/// 由裸 H265 SPS NAL 尽力解析宽高：只覆盖常规形态（NAL 头 2 字节、
/// sps_max_sub_layers_minus1 == 0 的 profile_tier_level、无 scaling）。
/// 解析不动返回 None（调用方置宽高 0）。
///
/// TODO: 完整 profile_tier_level 子层分支与 sps_scaling_list 支持后可
/// 去掉"尽力"口径。
pub fn parse_h265_sps_dimensions(sps: &[u8]) -> Option<(u16, u16)> {
    let body = strip_annex_b(sps);
    // NAL 头 2 字节（forbidden_zero_bit(1)|nal_unit_type(6)|layer_id(6)|tid+1(3)）
    if body.len() < 2 {
        return None;
    }
    let mut r = BitReader::new(&body[2..]);
    let _video_param_set_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)?;
    let _temporal_id_nesting = r.read_bit()?;
    // profile_tier_level(1, max_sub_layers_minus1)：general 部分固定 12+32+48+8 比特
    let _general_profile_space = r.read_bits(2)?;
    let _general_tier = r.read_bit()?;
    let _general_profile_idc = r.read_bits(5)?;
    let _compat_flags = r.read_bits(32)?;
    let _constraint_flags = r.read_bits(48)?;
    let _general_level_idc = r.read_bits(8)?;
    if max_sub_layers_minus1 != 0 {
        // 子层分支未实现（尽力口径）
        return None;
    }
    let _sps_seq_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc == 3 {
        let _separate_colour_plane = r.read_bit()?;
    }
    let width_luma = r.read_ue()?;
    let height_luma = r.read_ue()?;
    // conformance window 后面才有的字段与裁剪不再消费：宽高本体已到手
    let width = width_luma as u64;
    let height = height_luma as u64;
    if width == 0 || height == 0 || width > u16::MAX as u64 || height > u16::MAX as u64 {
        return None;
    }
    Some((width as u16, height as u16))
}

/// 剥离 NAL 头部的 Annex B 起始码（若有），返回 NAL 本体
fn strip_annex_b(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[..4] == [0, 0, 0, 1] {
        return &nal[4..];
    }
    if nal.len() >= 3 && nal[..3] == [0, 0, 1] {
        return &nal[3..];
    }
    nal
}

// ============================================================
// AudioSpecificConfig（ASC）解析
// ============================================================

/// ASC 解析结果
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacConfig {
    /// Audio Object Type（2 = AAC-LC）
    pub audio_object_type: u8,
    /// 采样率表下标（0..=12；15 = 显式 24bit 采样率）
    pub sampling_frequency_index: u8,
    /// 显式采样率（sampling_frequency_index == 15 时有效）
    pub sample_rate: u32,
    /// 通道数
    pub channels: u8,
}

/// 解析 AudioSpecificConfig（AOT / 采样率 index / 显式 24bit 采样率 /
/// 通道数）。AOT 5 位为 31 时按扩展形态再读 6 位。
pub fn parse_asc(config: &[u8]) -> Option<AacConfig> {
    let mut r = BitReader::new(config);
    let mut aot = r.read_bits(5)?;
    if aot == 31 {
        aot = 32 + r.read_bits(6)?;
    }
    let freq_index = r.read_bits(4)?;
    let sample_rate = if freq_index == 15 {
        r.read_bits(24)?
    } else {
        aac_sample_rate(freq_index as u8)
    };
    let channels = r.read_bits(4)?;
    if channels == 0 {
        return None;
    }
    Some(AacConfig {
        audio_object_type: aot as u8,
        sampling_frequency_index: freq_index as u8,
        sample_rate,
        channels: channels as u8,
    })
}

/// AAC 采样率表（ISO/IEC 14496-3 Table 1.15，下标 0..=12）
fn aac_sample_rate(index: u8) -> u32 {
    const TABLE: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    TABLE.get(index as usize).copied().unwrap_or(0)
}

/// 由 ASC 构造 esds box 的描述符链（FullBox version/flags 之后的载荷）：
/// ES_Descriptor（tag 0x03）→ DecoderConfigDescriptor（tag 0x04，
/// objectTypeIndication 0x40 = AAC）→ DecoderSpecificInfo（tag 0x05，ASC
/// 原文）→ SLConfigDescriptor（tag 0x06，1 字节 predefined 0x02）。
///
/// descriptor 长度按 ISO 14496-1 变长编码（每字节 7 位有效，最高位续行）。
/// `asc` 仅作字段核对用途保留形参（DecoderSpecificInfo 直接原文装载）。
fn build_esds_body(asc: &AacConfig, asc_bytes: &[u8]) -> Vec<u8> {
    let _ = asc;
    // DecoderSpecificInfo（tag 0x05）：ASC 原文
    let mut dec_specific = Vec::new();
    dec_specific.push(0x05);
    push_desc_len(&mut dec_specific, asc_bytes.len() as u32);
    dec_specific.extend_from_slice(asc_bytes);

    // DecoderConfigDescriptor（tag 0x04）：13 字节固定字段 + dec_specific
    let mut dec_config = Vec::new();
    dec_config.push(0x04);
    let dec_config_size = 13 + dec_specific.len() as u32;
    push_desc_len(&mut dec_config, dec_config_size);
    dec_config.push(0x40); // objectTypeIndication: AAC
    dec_config.push(0x15); // streamType audio(5)<<3 | reserved 1
    dec_config.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    dec_config.extend_from_slice(&0u32.to_be_bytes()); // maxBitrate
    dec_config.extend_from_slice(&0u32.to_be_bytes()); // avgBitrate
    dec_config.extend_from_slice(&dec_specific);

    // SLConfigDescriptor（tag 0x06）
    let mut sl_config = Vec::new();
    sl_config.push(0x06);
    push_desc_len(&mut sl_config, 1);
    sl_config.push(0x02); // predefined

    // ES_Descriptor（tag 0x03）
    let mut es = Vec::new();
    es.push(0x03);
    let es_size = 3 + dec_config.len() as u32 + sl_config.len() as u32;
    push_desc_len(&mut es, es_size);
    es.extend_from_slice(&1u16.to_be_bytes()); // ES_ID
    es.push(0); // flags
    es.extend_from_slice(&dec_config);
    es.extend_from_slice(&sl_config);
    es
}

/// 写 descriptor 变长长度字段
fn push_desc_len(out: &mut Vec<u8>, mut size: u32) {
    // 先拆出各 7 位组再带续行位输出（ISO 14496-1 宽松形态：允许非最短编码，
    // 这里输出最短形态）
    let mut groups = [0u8; 4];
    let mut n = 0usize;
    loop {
        groups[n] = (size & 0x7F) as u8;
        size >>= 7;
        n += 1;
        if size == 0 {
            break;
        }
    }
    for i in (0..n).rev() {
        let mut b = groups[i];
        if i != 0 {
            b |= 0x80;
        }
        out.push(b);
    }
}

// ============================================================
// OpusHead 解析与 dOps 构造
// ============================================================

/// OpusHead 解析结果（缺省口径：2 通道 / pre-skip 312 / 48000 Hz）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusHead {
    /// 通道数
    pub channels: u8,
    /// pre-skip（解码器输出前丢弃的样本数）
    pub pre_skip: u16,
    /// 输入采样率（恒 48000；字段仅声明用）
    pub input_sample_rate: u32,
    /// 输出增益
    pub output_gain: i16,
    /// channel mapping family
    pub mapping_family: u8,
    /// mapping family > 0 时的流数
    pub nb_streams: u8,
    /// mapping family > 0 时的耦合流数
    pub nb_coupled: u8,
    /// mapping family > 0 时的逐通道映射表
    pub mapping: Vec<u8>,
}

impl Default for OpusHead {
    fn default() -> Self {
        Self {
            channels: 2,
            pre_skip: 312,
            input_sample_rate: 48000,
            output_gain: 0,
            mapping_family: 0,
            nb_streams: 0,
            nb_coupled: 0,
            mapping: Vec::new(),
        }
    }
}

/// 解析 OpusHead（带缺省兜底：字段缺失按 [`OpusHead::default`] 取值）。
/// 签名 "OpusHead" 不匹配返回 None。
pub fn parse_opus_head(data: &[u8]) -> Option<OpusHead> {
    if data.len() < 8 || &data[..8] != b"OpusHead" {
        return None;
    }
    // 头部固定 19 字节（mapping family 0 形态）；缺省值兜底截断的字段
    let mut head = OpusHead::default();
    if data.len() > 9 {
        head.channels = data[9].max(1);
    }
    if data.len() >= 12 {
        head.pre_skip = u16::from_le_bytes([data[10], data[11]]);
    }
    if data.len() >= 16 {
        head.input_sample_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    }
    if data.len() >= 18 {
        head.output_gain = i16::from_le_bytes([data[16], data[17]]);
    }
    if data.len() >= 19 {
        head.mapping_family = data[18];
    }
    if head.mapping_family > 0 && data.len() >= 22 {
        head.nb_streams = data[19];
        head.nb_coupled = data[20];
        let count = data.len().saturating_sub(21).min(head.channels as usize);
        head.mapping = data[21..21 + count].to_vec();
    }
    Some(head)
}

/// 构造 dOps box body（OggOpusHead → OpusSampleEntry 扩展，draft-ietf-
/// codecs-oggsch）：Version=0 + 通道数 + PreSkip + InputSampleRate +
/// OutputGain + ChannelMappingFamily（多字节字段大端）。
fn build_dops_body(head: &OpusHead) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.push(0); // Version
    out.push(head.channels);
    out.extend_from_slice(&head.pre_skip.to_be_bytes());
    out.extend_from_slice(&head.input_sample_rate.to_be_bytes());
    out.extend_from_slice(&head.output_gain.to_be_bytes());
    out.push(head.mapping_family);
    if head.mapping_family != 0 {
        out.push(head.nb_streams);
        out.push(head.nb_coupled);
        out.extend_from_slice(&head.mapping);
    }
    out
}

// ============================================================
// sample entry 构造
// ============================================================

/// 视频轨宽高：H264 从 avcC 内首个 SPS 解析（失败置 0）；H265 尽力解析
/// 否则 0；其余视频 codec 恒 0。
fn video_dimensions(track: &TrackInfo) -> (u16, u16) {
    match track.codec {
        Codec::H264 => extract_sps_from_avcc(&track.config)
            .as_deref()
            .and_then(parse_h264_sps_dimensions)
            .unwrap_or((0, 0)),
        Codec::H265 => extract_sps_from_hvcc(&track.config)
            .as_deref()
            .and_then(parse_h265_sps_dimensions)
            .unwrap_or((0, 0)),
        _ => (0, 0),
    }
}

/// 从 avcC body（AVCDecoderConfigurationRecord）提取首个 SPS NAL 本体
fn extract_sps_from_avcc(avcc: &[u8]) -> Option<Vec<u8>> {
    // configurationVersion(1) + profile/compat/level(3) + 0xFF(lengthSize) +
    // 0xE1(numSPS) + sps_len(2) + SPS 本体
    if avcc.len() < 8 {
        return None;
    }
    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    if avcc.len() < 8 + sps_len {
        return None;
    }
    Some(avcc[8..8 + sps_len].to_vec())
}

/// 从 hvcC body（HEVCDecoderConfigurationRecord）提取首个 SPS NAL 本体
/// （nal_unit_type == 33）
fn extract_sps_from_hvcc(hvcc: &[u8]) -> Option<Vec<u8>> {
    // 固定头 22 字节 + numOfArrays 在 22
    if hvcc.len() < 23 {
        return None;
    }
    let num_arrays = hvcc[22] as usize;
    let mut cursor = 23usize;
    for _ in 0..num_arrays {
        if hvcc.len() < cursor + 3 {
            return None;
        }
        let nal_type = hvcc[cursor] & 0x3F;
        let count = u16::from_be_bytes([hvcc[cursor + 1], hvcc[cursor + 2]]) as usize;
        cursor += 3;
        for _ in 0..count {
            if hvcc.len() < cursor + 2 {
                return None;
            }
            let len = u16::from_be_bytes([hvcc[cursor], hvcc[cursor + 1]]) as usize;
            cursor += 2;
            if hvcc.len() < cursor + len {
                return None;
            }
            if nal_type == 33 {
                return Some(hvcc[cursor..cursor + len].to_vec());
            }
            cursor += len;
        }
    }
    None
}

/// VisualSampleEntry（avc1 / hvc1）+ 配置 box
fn push_video_sample_entry(out: &mut Vec<u8>, fourcc: &[u8; 4], track: &TrackInfo) {
    let (width, height) = video_dimensions(track);
    let mut entry = Vec::with_capacity(78 + track.config.len() + 16);
    // SampleEntry：reserved 6 字节 + data_reference_index = 1
    entry.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    // VisualSampleEntry：pre_defined(2) + reserved(2) + pre_defined(12)
    entry.extend_from_slice(&[0u8; 16]);
    entry.extend_from_slice(&width.to_be_bytes());
    entry.extend_from_slice(&height.to_be_bytes());
    // horizresolution / vertresolution = 72 dpi（16.16）
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&[0, 0, 0, 0]); // reserved
    entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    // compressorname：长度字节 0 + 31 字节填充
    entry.push(0);
    entry.extend_from_slice(&[0u8; 31]);
    entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    entry.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
    // 配置 box：avcC / hvcC（body 原文直装）
    match track.codec {
        Codec::H264 => push_box(&mut entry, b"avcC", &track.config),
        Codec::H265 => push_box(&mut entry, b"hvcC", &track.config),
        _ => {}
    }
    push_box(out, fourcc, &entry);
}

/// AudioSampleEntry（mp4a / opus）+ 配置 box
fn push_audio_sample_entry(out: &mut Vec<u8>, fourcc: &[u8; 4], track: &TrackInfo) {
    let mut entry = Vec::with_capacity(28 + track.config.len() + 16);
    // SampleEntry：reserved 6 字节 + data_reference_index = 1
    entry.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    // AudioSampleEntry：reserved u64
    entry.extend_from_slice(&[0u8; 8]);
    match track.codec {
        Codec::Aac => {
            let asc = parse_asc(&track.config).unwrap_or(AacConfig {
                audio_object_type: 2,
                sampling_frequency_index: 4,
                sample_rate: 44100,
                channels: 2,
            });
            entry.extend_from_slice(&u16::from(asc.channels).to_be_bytes()); // channelcount
            entry.extend_from_slice(&16u16.to_be_bytes()); // samplesize
            entry.extend_from_slice(&[0, 0, 0, 0]); // pre_defined + reserved
            // samplerate 16.16（timescale=1000 口径下同样写实际采样率）
            entry.extend_from_slice(&(asc.sample_rate << 16).to_be_bytes());
            let esds = build_esds_body(&asc, &track.config);
            push_full_box(&mut entry, b"esds", 0, 0, &esds);
        }
        Codec::Opus => {
            let head = parse_opus_head(&track.config).unwrap_or_default();
            entry.extend_from_slice(&u16::from(head.channels).to_be_bytes());
            entry.extend_from_slice(&16u16.to_be_bytes());
            entry.extend_from_slice(&[0, 0, 0, 0]);
            entry.extend_from_slice(&head.input_sample_rate.to_be_bytes()); // 16.16 整数位即 Hz
            let dops = build_dops_body(&head);
            push_box(&mut entry, b"dOps", &dops);
        }
        _ => {
            entry.extend_from_slice(&[0u8; 12]);
        }
    }
    push_box(out, fourcc, &entry);
}

/// 单轨的 trak（tkhd + mdia(mdhd + hdlr + minf(vmhd|smhd + dinf + stbl))）
fn push_trak(out: &mut Vec<u8>, track: &TrackInfo) {
    let is_video = track.kind == TrackKind::Video;
    let (width, height) = if is_video { video_dimensions(track) } else { (0, 0) };

    // tkhd v1：flags 0x000007（enabled | in_movie | in_preview）
    let mut tkhd = Vec::with_capacity(84);
    tkhd.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    tkhd.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    tkhd.extend_from_slice(&track.track_id.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd.extend_from_slice(&0u64.to_be_bytes()); // duration
    tkhd.extend_from_slice(&[0u8; 8]); // reserved
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    // volume：音频 1.0（0x0100），视频 0
    tkhd.extend_from_slice(&if is_video { 0u16 } else { 0x0100 }.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
    push_unity_matrix(&mut tkhd);
    tkhd.extend_from_slice(&((width as u32) << 16).to_be_bytes());
    tkhd.extend_from_slice(&((height as u32) << 16).to_be_bytes());
    let mut trak = Vec::with_capacity(256);
    push_full_box(&mut trak, b"tkhd", 1, 0x0000_0007, &tkhd);

    // mdia
    let mut mdia = Vec::with_capacity(200);
    // mdhd v1：timescale 1000（毫秒直写）
    let mut mdhd = Vec::with_capacity(32);
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&1000u32.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes()); // duration
    // language "und"：0x55C4（'u'<<10 | 'n'<<5 | 'd'）
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes());
    // pre_defined：规范要求的保留 16 位（缺省 0）
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    push_full_box(&mut mdia, b"mdhd", 1, 0, &mdhd);
    // hdlr：pre_defined 0 + handler + reserved 12 + 名称（空 + 终止 0）
    let mut hdlr = Vec::with_capacity(25);
    hdlr.extend_from_slice(&0u32.to_be_bytes());
    hdlr.extend_from_slice(if is_video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.push(0);
    push_full_box(&mut mdia, b"hdlr", 0, 0, &hdlr);

    // minf
    let mut minf = Vec::with_capacity(120);
    if is_video {
        // vmhd：graphicsmode 0 + opcolor 0,0,0
        let vmhd = [0u8, 0, 0, 0, 0, 0, 0, 0];
        push_full_box(&mut minf, b"vmhd", 0, 1, &vmhd);
    } else {
        // smhd：balance 0 + reserved 0
        let smhd = [0u8, 0, 0, 0];
        push_full_box(&mut minf, b"smhd", 0, 0, &smhd);
    }
    // dinf > dref > url（flags 1 = 本地自引用）
    let mut url = Vec::new();
    push_full_box(&mut url, b"url ", 0, 1, &[]);
    let mut dref = Vec::with_capacity(20);
    dref.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    dref.extend_from_slice(&url);
    let mut dinf = Vec::with_capacity(28);
    push_full_box(&mut dinf, b"dref", 0, 0, &dref);
    push_box(&mut minf, b"dinf", &dinf);

    // stbl > stsd + 空 stts/stsc/stsz/stco
    let mut stbl = Vec::with_capacity(120);
    let mut stsd = Vec::with_capacity(80);
    stsd.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    match track.codec {
        Codec::H264 => push_video_sample_entry(&mut stsd, b"avc1", track),
        Codec::H265 => push_video_sample_entry(&mut stsd, b"hvc1", track),
        Codec::Aac => push_audio_sample_entry(&mut stsd, b"mp4a", track),
        Codec::Opus => push_audio_sample_entry(&mut stsd, b"opus", track),
        other => {
            // 不支持的 codec：占位 mp4a 空 entry（构造方上层应先过滤）
            let track = TrackInfo {
                track_id: track.track_id,
                kind: TrackKind::Audio,
                codec: other,
                config: Vec::new(),
            };
            push_audio_sample_entry(&mut stsd, b"mp4a", &track);
        }
    }
    push_full_box(&mut stbl, b"stsd", 0, 0, &stsd);
    // 空 stts：entry_count 0
    push_full_box(&mut stbl, b"stts", 0, 0, &0u32.to_be_bytes());
    // 空 stsc：entry_count 0
    push_full_box(&mut stbl, b"stsc", 0, 0, &0u32.to_be_bytes());
    // 空 stsz：sample_size 0 + sample_count 0
    let stsz = 0u32.to_be_bytes();
    let mut stsz_body = Vec::with_capacity(8);
    stsz_body.extend_from_slice(&stsz);
    stsz_body.extend_from_slice(&stsz);
    push_full_box(&mut stbl, b"stsz", 0, 0, &stsz_body);
    // 空 stco：entry_count 0
    push_full_box(&mut stbl, b"stco", 0, 0, &0u32.to_be_bytes());
    push_box(&mut minf, b"stbl", &stbl);
    push_box(&mut mdia, b"minf", &minf);
    push_box(&mut trak, b"mdia", &mdia);
    push_box(out, b"trak", &trak);
}

/// 构造 init 段：ftyp（major brand "iso6"）+ moov（mvhd v1 / 每轨 trak /
/// mvex(每轨 trex，default 全零)）。
///
/// 支持 H264（avc1+avcC）/ H265（hvc1+hvcC）/ Aac（mp4a+esds，ASC 原文
/// 进 DecoderSpecificInfo）/ Opus（opus+dOps，OpusHead 换算）。至少一条
/// 支持的轨才返回 Ok；轨数为 0 或 config 为空 → Err。
pub fn build_init(tracks: &[TrackInfo]) -> anyhow::Result<Vec<u8>> {
    let usable: Vec<&TrackInfo> = tracks
        .iter()
        .filter(|t| match t.codec {
            Codec::H264 | Codec::H265 => t.kind == TrackKind::Video && !t.config.is_empty(),
            Codec::Aac | Codec::Opus => t.kind == TrackKind::Audio && !t.config.is_empty(),
            _ => false,
        })
        .collect();
    if usable.is_empty() {
        anyhow::bail!("fmp4 init: no usable track (h264/h265/aac/opus with config)");
    }

    let mut out = Vec::with_capacity(1024);
    // ftyp：major "iso6" + compatible ["iso6", "isom", "msdh"]
    let mut ftyp = Vec::with_capacity(16);
    ftyp.extend_from_slice(b"iso6");
    ftyp.extend_from_slice(&0u32.to_be_bytes()); // minor version
    ftyp.extend_from_slice(b"iso6");
    ftyp.extend_from_slice(b"isom");
    ftyp.extend_from_slice(b"msdh");
    push_box(&mut out, b"ftyp", &ftyp);

    // moov
    let mut moov = Vec::with_capacity(768);
    // mvhd v1：timescale 1000，duration 0，next_track_id = max + 1
    let next_track_id = usable
        .iter()
        .map(|t| t.track_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut mvhd = Vec::with_capacity(120);
    mvhd.extend_from_slice(&0u64.to_be_bytes()); // creation
    mvhd.extend_from_slice(&0u64.to_be_bytes()); // modification
    mvhd.extend_from_slice(&1000u32.to_be_bytes());
    mvhd.extend_from_slice(&0u64.to_be_bytes()); // duration
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0u8; 10]); // reserved
    push_unity_matrix(&mut mvhd);
    mvhd.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd.extend_from_slice(&next_track_id.to_be_bytes());
    push_full_box(&mut moov, b"mvhd", 1, 0, &mvhd);

        for track in &usable {
            push_trak(&mut moov, track);
        }

    // mvex > 每轨 trex（default 全零：duration/size/flags 全部显式进 trun）
    let mut mvex = Vec::with_capacity(usable.len() * 32);
    for track in &usable {
        let mut trex = Vec::with_capacity(24);
        trex.extend_from_slice(&track.track_id.to_be_bytes());
        trex.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
        trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
        trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
        trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
        push_full_box(&mut mvex, b"trex", 0, 0, &trex);
    }
    push_box(&mut moov, b"mvex", &mvex);
    push_box(&mut out, b"moov", &moov);
    Ok(out)
}

// ============================================================
// FragmentBuilder：moof + mdat
// ============================================================

/// 段内样本记录
struct PendingSample {
    ts_ms: u64,
    keyframe: bool,
    payload: Vec<u8>,
}

/// 单轨累计（track_id 有序存放，mdat 内轨顺序稳定）
struct PendingTrack {
    track_id: u32,
    samples: Vec<PendingSample>,
}

/// fMP4 媒体段构造器：逐样本 push，finish 时按轨归并输出 moof + mdat。
///
/// duration 口径：同轨下一样本 ts 差；轨内末样本取前一差值；轨内仅一样
/// 本时取 0（EXTINF 由 playlist 层给出）。trun 显式携带
/// duration/size/flags（flags 0x700），trex default 恒 0。
pub struct FragmentBuilder {
    sequence_number: u32,
    tracks: BTreeMap<u32, PendingTrack>,
}

impl Default for FragmentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl FragmentBuilder {
    /// 构造（mfhd sequence_number = 1）
    pub fn new() -> Self {
        Self::new_with_sequence(1)
    }

    /// 构造并指定 mfhd sequence_number（HLS 切片器传段号）
    pub fn new_with_sequence(sequence_number: u32) -> Self {
        Self {
            sequence_number,
            tracks: BTreeMap::new(),
        }
    }

    /// 是否为空（未 push 过任何样本）
    pub fn is_empty(&self) -> bool {
        self.tracks.values().all(|t| t.samples.is_empty())
    }

    /// 累计一个样本（视频 Annex B / AAC 裸帧 / Opus 裸包，按 hub 口径）
    pub fn push_sample(
        &mut self,
        track_id: u32,
        ts_ms: u64,
        keyframe: bool,
        payload: impl Into<Vec<u8>>,
    ) {
        let entry = self.tracks.entry(track_id).or_insert(PendingTrack {
            track_id,
            samples: Vec::new(),
        });
        entry.samples.push(PendingSample {
            ts_ms,
            keyframe,
            payload: payload.into(),
        });
    }

    /// 计算单轨每个样本的 duration（同轨下一样本差；末样本取前一差值；
    /// 单样本取 0）
    fn sample_durations(samples: &[PendingSample]) -> Vec<u32> {
        let n = samples.len();
        let mut durations = Vec::with_capacity(n);
        for i in 0..n {
            let dur = if i + 1 < n {
                samples[i + 1].ts_ms.saturating_sub(samples[i].ts_ms)
            } else if n >= 2 {
                samples[n - 1].ts_ms.saturating_sub(samples[n - 2].ts_ms)
            } else {
                0
            };
            durations.push(u32::try_from(dur).unwrap_or(u32::MAX));
        }
        durations
    }

    /// 输出 moof + mdat（消费自身）。空 builder 返回空 Vec。
    pub fn finish(self) -> Vec<u8> {
        // 预估 moof 总长（每轨 tfdt/tfhd/trun 布局固定 + 载荷表；
        // mfhd = 头 8 + 版本标志 4 + sequence 4 = 16）
        let mut moof_len: u64 = 8 + 16; // moof 头 + mfhd
        let mut has_any = false;
        for track in self.tracks.values() {
            if track.samples.is_empty() {
                continue;
            }
            has_any = true;
            moof_len += 8 + 24 + 20 + 16; // traf 头 + tfhd(24) + tfdt v1(20) + trun 头(16)
            moof_len += 4 * 3 * track.samples.len() as u64; // trun duration/size/flags 表
        }
        if !has_any {
            return Vec::new();
        }

        // 第一遍：确定 mdat 总长与各轨在 mdat 内的偏移
        let mut track_order: Vec<u32> = Vec::with_capacity(self.tracks.len());
        let mut track_offsets: BTreeMap<u32, u64> = BTreeMap::new();
        let mut mdat_len = 0u64;
        for (id, track) in &self.tracks {
            if track.samples.is_empty() {
                continue;
            }
            track_order.push(*id);
            track_offsets.insert(*id, mdat_len);
            for sample in &track.samples {
                let len = if is_video_track_kind_hint(sample) {
                    // 视频 payload 为 Annex B → 转 4 字节长度前缀形态；
                    // 这里只算长度，转换在写 mdat 时做
                    video_sample_len(&sample.payload)
                } else {
                    sample.payload.len()
                };
                mdat_len += len as u64;
            }
        }
        // 各轨 base_data_offset = moof 长度 + mdat 头 8 字节 + 轨内偏移
        let moof_size = moof_len;
        let mut base_offsets: BTreeMap<u32, u64> = BTreeMap::new();
        for id in &track_order {
            base_offsets.insert(
                *id,
                moof_size + 8 + track_offsets.get(id).copied().unwrap_or(0),
            );
        }

        // 第二遍：写 moof
        let mut out = Vec::with_capacity(moof_size as usize + mdat_len as usize);
        let mut moof = Vec::with_capacity(moof_len as usize);
        // mfhd：sequence_number
        let mut mfhd = Vec::with_capacity(4);
        mfhd.extend_from_slice(&self.sequence_number.to_be_bytes());
        push_full_box(&mut moof, b"mfhd", 0, 0, &mfhd);

        for id in &track_order {
            let track = &self.tracks[id];
            let durations = Self::sample_durations(&track.samples);
            let base = base_offsets[id];
            let mut traf = Vec::with_capacity(48 + track.samples.len() * 12);
            // tfhd：flags 0x01（base_data_offset）
            let mut tfhd = Vec::with_capacity(12);
            tfhd.extend_from_slice(&track.track_id.to_be_bytes());
            tfhd.extend_from_slice(&base.to_be_bytes());
            push_full_box(&mut traf, b"tfhd", 0, 0x0000_0001, &tfhd);
            // tfdt v1：base_media_decode_time = 首样本 ts
            let mut tfdt = Vec::with_capacity(8);
            tfdt.extend_from_slice(&track.samples[0].ts_ms.to_be_bytes());
            push_full_box(&mut traf, b"tfdt", 1, 0, &tfdt);
            // trun v0：flags duration|size|flags（0x700）
            let mut trun = Vec::with_capacity(4 + track.samples.len() * 12);
            trun.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
            for (sample, dur) in track.samples.iter().zip(durations.iter()) {
                trun.extend_from_slice(&dur.to_be_bytes());
                let size = if is_video_track_kind_hint(sample) {
                    video_sample_len(&sample.payload)
                } else {
                    sample.payload.len()
                };
                trun.extend_from_slice(&(size as u32).to_be_bytes());
                let flags = if sample.keyframe {
                    SAMPLE_FLAG_SYNC
                } else {
                    SAMPLE_FLAG_NON_SYNC
                };
                trun.extend_from_slice(&flags.to_be_bytes());
            }
            push_full_box(&mut traf, b"trun", 0, 0x0000_0700, &trun);
            push_box(&mut moof, b"traf", &traf);
        }
        push_box(&mut out, b"moof", &moof);

        // 第三遍：写 mdat（视频 Annex B → 长度前缀）
        let mut mdat = Vec::with_capacity(mdat_len as usize);
        for id in &track_order {
            let track = &self.tracks[id];
            for sample in &track.samples {
                if is_video_track_kind_hint(sample) {
                    mdat.extend_from_slice(&annex_b_to_length_prefixed(&sample.payload));
                } else {
                    mdat.extend_from_slice(&sample.payload);
                }
            }
        }
        push_box(&mut out, b"mdat", &mdat);
        out
    }
}

/// 视频样本封装进 mdat 的实际字节数（Annex B → 4 字节长度前缀形态）。
/// 必须与 mdat 写入（annex_b_to_length_prefixed）同源同值：起始码有 3/4
/// 字节两种形态，按 payload.len()+4×N 估算会与实际重排结果漂移。
fn video_sample_len(payload: &[u8]) -> usize {
    super::packet::annex_b_to_length_prefixed(payload).len()
}

/// 样本是否为视频轨载荷（Annex B 形态）——FragmentBuilder 不持有轨道元
/// 信息，按 hub 口径以「不含起始码的裸音频帧 vs Annex B」区分：AAC/Opus
/// 裸帧几乎不可能以 4 字节起始码开头且出现多次；这里用「存在 ≥1 个合法
/// Annex B 起始码」判视频。
///
/// 判定只在编码侧使用（size/写入形态），误判时（音频首字节恰为
/// 00 00 00 01）样本仍被原样封装，只是额外按长度前缀重排——口径与
/// flv.rs 的视频封装一致，音频轨由调用方按 track_id 归轨，实际不会混淆。
fn is_video_track_kind_hint(sample: &PendingSample) -> bool {
    // 音频裸帧按约定不会有 Annex B 起始码；先做廉价检查
    if sample.payload.len() < 5 {
        return false;
    }
    let starts_annexb = sample.payload[..4] == [0, 0, 0, 1] || sample.payload[..3] == [0, 0, 1];
    if !starts_annexb {
        // 关键帧必为视频（音频 keyframe 恒 false）……但裸 AAC 帧也可能
        // keyframe=false。这里以起始码为唯一信号。
        return false;
    }
    true
}

// ============================================================
// 单元测试（含 mp4 crate 读回铁证）
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// 常见 baseline 档 SPS（同 packet.rs 样例，1080p 宽高可在语法里解出）
    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    /// 常见 PPS
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    fn h264_track() -> TrackInfo {
        TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: super::super::packet::build_avcc(SPS, PPS),
        }
    }

    fn aac_track(track_id: u32) -> TrackInfo {
        // ASC：AOT 2（AAC-LC）、44.1kHz（index 4）、双声道 → 0x1210
        TrackInfo {
            track_id,
            kind: TrackKind::Audio,
            codec: Codec::Aac,
            config: vec![0x12, 0x10],
        }
    }

    fn opus_track(track_id: u32) -> TrackInfo {
        // 最小 OpusHead："OpusHead" + version 1 + 2ch + pre-skip 312 +
        // 48000 + gain 0 + mapping 0
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.push(1);
        head.push(2);
        head.extend_from_slice(&312u16.to_le_bytes());
        head.extend_from_slice(&48000u32.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes());
        head.push(0);
        TrackInfo {
            track_id,
            kind: TrackKind::Audio,
            codec: Codec::Opus,
            config: head,
        }
    }

    /// 伪视频帧：两个 NAL 的 Annex B（各带区分字节便于断言）
    fn video_sample(tag: u8) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01, 0x02];
        v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x03]);
        v
    }

    fn aac_sample(tag: u8) -> Vec<u8> {
        vec![0x21, tag, 0x33, 0x44]
    }

    fn opus_sample(tag: u8) -> Vec<u8> {
        vec![0xF8, tag, 0x55]
    }

    /// mp4 crate 读回：逐段（各自独立 reader）。
    ///
    /// 段是可重定位的独立文件：tfhd.base_data_offset 是段内偏移。把段放
    /// blob 顶部（init 跟在后面），read_header 按 box 顺序扫描不要求 moov
    /// 居前，read_sample 的绝对寻址落点即与段文件形态一致。
    fn read_back(init: &[u8], segments: &[Vec<u8>]) -> Vec<mp4::Mp4Reader<Cursor<Vec<u8>>>> {
        let mut readers = Vec::new();
        for seg in segments {
            let mut blob = seg.clone();
            blob.extend_from_slice(init);
            // read_header 的 size 参数是"文件总长"：循环以 current < size 收口
            let size = blob.len() as u64;
            let cursor = Cursor::new(blob);
            readers.push(
                mp4::Mp4Reader::read_header(cursor, size).expect("mp4 crate must parse init+segment"),
            );
        }
        readers
    }

    // ---------- 解析器单测 ----------

    #[test]
    fn asc_parse_variants() {
        // AOT 2 / index 4（44100）/ 2ch
        let asc = parse_asc(&[0x12, 0x10]).expect("asc");
        assert_eq!(asc.audio_object_type, 2);
        assert_eq!(asc.sampling_frequency_index, 4);
        assert_eq!(asc.sample_rate, 44100);
        assert_eq!(asc.channels, 2);
        // AOT 2 / index 3（48000）/ 2ch → 0x1190
        let asc = parse_asc(&[0x11, 0x90]).expect("asc 48k");
        assert_eq!(asc.sample_rate, 48000);
        // 显式 24bit：AOT 2、freq 15、rate 44101(0xAC45)、1ch
        let mut bw = BitWriter::new();
        bw.write_bits(2, 5);
        bw.write_bits(15, 4);
        bw.write_bits(44101, 24);
        bw.write_bits(1, 4);
        let bits = bw.into_bytes();
        let asc = parse_asc(&bits).expect("explicit rate asc");
        assert_eq!(asc.sampling_frequency_index, 15);
        assert_eq!(asc.sample_rate, 44101);
        assert_eq!(asc.channels, 1);
        // AOT 扩展形态（31）：5 位全 1 + 6 位偏移
        let mut bw = BitWriter::new();
        bw.write_bits(31, 5);
        bw.write_bits(0, 6); // AOT 32 + 0
        bw.write_bits(3, 4);
        bw.write_bits(2, 4);
        let asc = parse_asc(&bw.into_bytes()).expect("aot escape");
        assert_eq!(asc.audio_object_type, 32);
    }

    /// 测试专用 LSB 在前写比特器（ASC/SPS 构造用，MSB 序与语法一致）
    struct BitWriter {
        bytes: Vec<u8>,
        bit_pos: usize,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                bit_pos: 0,
            }
        }

        fn write_bits(&mut self, value: u32, count: u32) {
            for i in (0..count).rev() {
                let bit = (value >> i) & 1;
                while self.bytes.len() * 8 <= self.bit_pos {
                    self.bytes.push(0);
                }
                if bit != 0 {
                    let byte_idx = self.bit_pos / 8;
                    self.bytes[byte_idx] |= 1 << (7 - (self.bit_pos % 8));
                }
                self.bit_pos += 1;
            }
        }

        fn into_bytes(self) -> Vec<u8> {
            self.bytes
        }
    }

    #[test]
    fn opus_head_parse_and_defaults() {
        let head = parse_opus_head(opus_track(1).config.as_slice()).expect("opus head");
        assert_eq!(head.channels, 2);
        assert_eq!(head.pre_skip, 312);
        assert_eq!(head.input_sample_rate, 48000);
        assert_eq!(head.output_gain, 0);
        assert_eq!(head.mapping_family, 0);
        // 截断兜底：只有 magic + version
        let mut short = b"OpusHead".to_vec();
        short.push(1);
        let head = parse_opus_head(&short).expect("short head uses defaults");
        assert_eq!(head, OpusHead::default());
        // 坏签名
        assert!(parse_opus_head(b"NotOpusHead........").is_none());
        // mapping family 1 形态：2ch 1 流 1 耦合 + 映射表
        let mut data = b"OpusHead".to_vec();
        data.push(1);
        data.push(2);
        data.extend_from_slice(&312u16.to_le_bytes());
        data.extend_from_slice(&48000u32.to_le_bytes());
        data.extend_from_slice(&0i16.to_le_bytes());
        data.push(1);
        data.push(1);
        data.push(1);
        data.push(0);
        data.push(1);
        let head = parse_opus_head(&data).expect("mapping head");
        assert_eq!(head.mapping_family, 1);
        assert_eq!(head.nb_streams, 1);
        assert_eq!(head.nb_coupled, 1);
        assert_eq!(head.mapping, vec![0, 1]);
        // dOps body 形态（Version/Channels/PreSkip/Rate/Gain/Family/
        // NBStreams/NBCoupled/Mapping）
        let dops = build_dops_body(&head);
        assert_eq!(dops[0], 0); // version
        assert_eq!(dops[1], 2); // channels
        assert_eq!(&dops[2..4], &312u16.to_be_bytes());
        assert_eq!(&dops[4..8], &48000u32.to_be_bytes());
        assert_eq!(dops[8], 0); // output gain
        assert_eq!(dops[9], 0);
        assert_eq!(dops[10], 1); // mapping family
        assert_eq!(dops[11], 1); // nb_streams
        assert_eq!(dops[12], 1); // nb_coupled
        assert_eq!(&dops[13..], &[0, 1]);
    }

    #[test]
    fn h264_sps_dimension_parse() {
        // 已知样例 SPS：1280x720（高 profile level 3.1，带 scaling list 分支）
        let (w, h) = parse_h264_sps_dimensions(SPS).expect("sps dims");
        assert_eq!((w, h), (1280, 720));
        // 带起始码等价
        let mut annexb = vec![0, 0, 0, 1];
        annexb.extend_from_slice(SPS);
        assert_eq!(parse_h264_sps_dimensions(&annexb), Some((1280, 720)));
        // 垃圾输入 → None（宽高置 0 口径）
        assert!(parse_h264_sps_dimensions(&[0x67, 0x00]).is_none());
    }

    #[test]
    fn build_init_layout() {
        let init = build_init(&[h264_track(), aac_track(2)]).expect("init");
        // ftyp 品牌 iso6
        assert_eq!(&init[4..8], b"ftyp");
        assert!(init[8..12].starts_with(b"iso6"), "major brand");
        // moov box 存在
        let moov_at = find_bytes(&init, b"moov").expect("moov fourcc");
        assert!(moov_at > 0);
        // avcC 原文直装
        let avcc = super::super::packet::build_avcc(SPS, PPS);
        let idx = find_bytes(&init, &avcc).expect("avcC body verbatim");
        assert!(idx > moov_at);
        // esds 存在且含 ASC 原文
        let asc_idx = find_bytes(&init, &[0x12, 0x10]).expect("ASC verbatim in esds");
        assert!(asc_idx > idx);
    }

    #[test]
    fn build_init_rejects_unusable() {
        // 空轨
        assert!(build_init(&[]).is_err());
        // config 为空
        let empty = TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: Vec::new(),
        };
        assert!(build_init(&[empty]).is_err());
        // MP3 不支持
        let mp3 = TrackInfo {
            track_id: 1,
            kind: TrackKind::Audio,
            codec: Codec::Mp3,
            config: vec![1, 2],
        };
        assert!(build_init(&[mp3]).is_err());
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|w| w == needle)
    }

    // ---------- mp4 crate 读回铁证 ----------

    /// H264+AAC：init + 两段读回，断言 codec / 样本数 / 时长 / 字节往返
    #[test]
    fn mp4_reader_roundtrip_h264_aac() {
        let tracks = [h264_track(), aac_track(2)];
        let init = build_init(&tracks).expect("init");

        // 段 1：视频 3 样本（K P P，ts 0/33/66）+ 音频 4 样本（0/23/46/69）
        let mut b1 = FragmentBuilder::new_with_sequence(1);
        b1.push_sample(1, 0, true, video_sample(1));
        b1.push_sample(1, 33, false, video_sample(2));
        b1.push_sample(1, 66, false, video_sample(3));
        for (i, ts) in [0u64, 23, 46, 69].iter().enumerate() {
            b1.push_sample(2, *ts, false, aac_sample(i as u8 + 1));
        }
        let seg1 = b1.finish();
        assert!(!seg1.is_empty());
        // 段头是 moof（无 ftyp 形态）
        assert_eq!(&seg1[4..8], b"moof");
        // 段 2：视频 2 样本（K P，ts 100/133）+ 音频 2 样本（92/115）
        let mut b2 = FragmentBuilder::new_with_sequence(2);
        b2.push_sample(1, 100, true, video_sample(4));
        b2.push_sample(1, 133, false, video_sample(5));
        b2.push_sample(2, 92, false, aac_sample(9));
        b2.push_sample(2, 115, false, aac_sample(10));
        let seg2 = b2.finish();

        let segments = vec![seg1.clone(), seg2.clone()];
        let readers = read_back(&init, &segments);
        assert_eq!(readers.len(), 2);

        for reader in &readers {
            assert_eq!(reader.major_brand().to_string(), "iso6");
            // 轨道存在性：id 1（avc1）与 id 2（mp4a）
            let t1 = reader.tracks().get(&1).expect("track 1");
            let t2 = reader.tracks().get(&2).expect("track 2");
            assert_eq!(t1.media_type().expect("media 1"), mp4::MediaType::H264);
            assert_eq!(t2.media_type().expect("media 2"), mp4::MediaType::AAC);
            assert_eq!(t1.timescale(), 1000, "mdhd timescale 1000");
            assert_eq!(t2.timescale(), 1000);
            // avcC 往返：SPS/PPS 还原
            assert_eq!(t1.sequence_parameter_set().expect("sps"), SPS);
            assert_eq!(t1.picture_parameter_set().expect("pps"), PPS);
            // esds 往返：AAC-LC / 44100 / 2ch
            assert_eq!(
                t2.audio_profile().expect("aot"),
                mp4::AudioObjectType::AacLowComplexity
            );
            assert_eq!(
                t2.sample_freq_index().expect("freq"),
                mp4::SampleFreqIndex::Freq44100
            );
            assert_eq!(t2.channel_config().expect("chan"), mp4::ChannelConfig::Stereo);
            // 宽高（SPS 解析 → tkhd/avc1）
            assert_eq!(t1.width(), 1280);
            assert_eq!(t1.height(), 720);
        }

        // 样本数（全历史：段 1 + 段 2 各自的 reader 只见自己的 moof）
        assert_eq!(readers[0].sample_count(1).expect("vc1"), 3);
        assert_eq!(readers[0].sample_count(2).expect("ac1"), 4);
        assert_eq!(readers[1].sample_count(1).expect("vc2"), 2);
        assert_eq!(readers[1].sample_count(2).expect("ac2"), 2);

        // 时长：moof 内 trun per-sample durations（crate 解析出的结构）
        // 段 1 视频：0/33/66 → durations [33, 33, 33]
        let trafs = &readers[0].moofs[0].trafs;
        let v_traf = trafs.iter().find(|t| t.tfhd.track_id == 1).expect("v traf");
        let trun = v_traf.trun.as_ref().expect("v trun");
        assert_eq!(trun.sample_durations, vec![33, 33, 33]);
        assert_eq!(trun.sample_flags[0], SAMPLE_FLAG_SYNC);
        assert_eq!(trun.sample_flags[1], SAMPLE_FLAG_NON_SYNC);
        // 段 1 音频：0/23/46/69 → [23, 23, 23, 23]
        let a_traf = trafs.iter().find(|t| t.tfhd.track_id == 2).expect("a traf");
        let a_trun = a_traf.trun.as_ref().expect("a trun");
        assert_eq!(a_trun.sample_durations, vec![23, 23, 23, 23]);
        // tfdt v1：段 1 视频首样本 ts 0、段 2 视频 ts 100
        assert_eq!(v_traf.tfdt.as_ref().expect("tfdt").base_media_decode_time, 0);
        assert_eq!(
            readers[1].moofs[0].trafs.iter().find(|t| t.tfhd.track_id == 1).unwrap()
                .tfdt.as_ref().unwrap().base_media_decode_time,
            100
        );

        // 字节往返：各段首样本经 crate read_sample 读出（crate fragmented
        // 读样本只支持各 traf 首样本：base_data_offset 直读）。视频在 mdat
        // 内是长度前缀形态，比对对象同样转换；音频裸帧原样。
        let mut blob = seg1.clone();
        blob.extend_from_slice(&init);
        let size = blob.len() as u64;
        let mut reader = mp4::Mp4Reader::read_header(Cursor::new(blob), size).expect("parse");
        let s = reader.read_sample(1, 1).expect("read v1").expect("v1");
        assert_eq!(
            s.bytes.as_ref(),
            &crate::media::packet::annex_b_to_length_prefixed(&video_sample(1))
        );
        let s = reader.read_sample(2, 1).expect("read a1").expect("a1");
        assert_eq!(s.bytes.as_ref(), &aac_sample(1));

        // 深样本字节：crate 解析出的 base_data_offset + sample_sizes 手工比对
        // mdat（段置顶保持段内绝对偏移成立）
        let mut blob = seg2.clone();
        blob.extend_from_slice(&init);
        let reader = mp4::Mp4Reader::read_header(Cursor::new(blob.clone()), blob.len() as u64)
            .expect("parse 2");
        let base = reader.moofs[0]
            .trafs
            .iter()
            .find(|t| t.tfhd.track_id == 1)
            .expect("v traf")
            .tfhd
            .base_data_offset
            .expect("base offset") as usize;
        let sizes = reader.moofs[0]
            .trafs
            .iter()
            .find(|t| t.tfhd.track_id == 1)
            .unwrap()
            .trun
            .as_ref()
            .unwrap()
            .sample_sizes
            .clone();
        assert_eq!(sizes.len(), 2);
        // mdat 载荷 = 两视频样本的长度前缀形态拼接
        let expect = crate::media::packet::annex_b_to_length_prefixed(&video_sample(4))
            .into_iter()
            .chain(crate::media::packet::annex_b_to_length_prefixed(&video_sample(5)))
            .collect::<Vec<u8>>();
        assert_eq!(&blob[base..base + expect.len()], &expect[..]);
    }

    /// H264+Opus：读回断言（mp4 crate 不识别 opus stsd entry——fourcc
    /// "opus" 被跳过、media_type 报 Err；轨与样本结构照常解析）
    #[test]
    fn mp4_reader_roundtrip_h264_opus() {
        let tracks = [h264_track(), opus_track(2)];
        let init = build_init(&tracks).expect("init");
        let mut b = FragmentBuilder::new_with_sequence(1);
        b.push_sample(1, 0, true, video_sample(1));
        b.push_sample(1, 40, false, video_sample(2));
        for (i, ts) in [0u64, 20, 40, 60].iter().enumerate() {
            b.push_sample(2, *ts, false, opus_sample(i as u8 + 1));
        }
        let seg = b.finish();

        // 段置顶：read_sample 依赖 tfhd.base_data_offset 的段内绝对偏移
        let mut blob = seg.clone();
        blob.extend_from_slice(&init);
        let size = blob.len() as u64;
        let mut reader = mp4::Mp4Reader::read_header(Cursor::new(blob), size).expect("parse");
        // 视频轨 codec 正常识别
        let t1 = reader.tracks().get(&1).expect("v");
        assert_eq!(t1.media_type().expect("mt"), mp4::MediaType::H264);
        assert_eq!(t1.sequence_parameter_set().expect("sps"), SPS);
        // opus 轨：mp4 crate 不识别 "opus"/"dOps" entry（0.14 无 opus 支持），
        // 结构层面轨存在、样本数正确、moof/tfdt/trun 可解析
        assert!(reader.tracks().contains_key(&2));
        assert_eq!(reader.sample_count(2).expect("opus samples"), 4);
        let traf = reader.moofs[0]
            .trafs
            .iter()
            .find(|t| t.tfhd.track_id == 2)
            .expect("opus traf");
        assert_eq!(
            traf.tfdt.as_ref().unwrap().base_media_decode_time,
            0
        );
        assert_eq!(
            traf.trun.as_ref().unwrap().sample_durations,
            vec![20, 20, 20, 20]
        );
        // dOps body 字节核对（通道/采样率/前跳）
        assert!(find_bytes(&init, &[0, 2, 1, 56, 0, 0, 187, 128, 0, 0, 0]).is_some(),
            "dOps body (version 0, 2ch, pre-skip 312, 48000)");
        // 首样本字节
        let s = reader.read_sample(2, 1).expect("read opus 1").expect("s");
        assert_eq!(s.bytes.as_ref(), &opus_sample(1));
    }

    /// 仅音频（AAC）：读回断言
    #[test]
    fn mp4_reader_roundtrip_aac_only() {
        let tracks = [aac_track(7)];
        let init = build_init(&tracks).expect("init");
        let mut b = FragmentBuilder::new_with_sequence(5);
        for (i, ts) in [0u64, 23, 46, 69, 92].iter().enumerate() {
            b.push_sample(7, *ts, false, aac_sample(i as u8 + 1));
        }
        let seg = b.finish();

        // 段置顶：read_sample / mdat 区间核对依赖 base_data_offset 段内绝对偏移
        let mut blob = seg.clone();
        blob.extend_from_slice(&init);
        let raw = blob.clone();
        let size = raw.len() as u64;
        let mut reader = mp4::Mp4Reader::read_header(Cursor::new(blob), size).expect("parse");
        assert_eq!(reader.tracks().len(), 1);
        let t = reader.tracks().get(&7).expect("audio track");
        assert_eq!(t.media_type().expect("mt"), mp4::MediaType::AAC);
        assert_eq!(t.timescale(), 1000);
        assert_eq!(
            t.sample_freq_index().expect("freq"),
            mp4::SampleFreqIndex::Freq44100
        );
        assert_eq!(reader.sample_count(7).expect("count"), 5);
        // 时长：5 样本 ts 0/23/46/69/92 → durations [23,23,23,23,23]；
        // base_data_offset / flags 先取值再借 reader 可变（crate 读样本）
        let (durations, base, first_flags) = {
            let traf = reader
                .moofs[0]
                .trafs
                .iter()
                .find(|t| t.tfhd.track_id == 7)
                .expect("traf");
            (
                traf.trun.as_ref().unwrap().sample_durations.clone(),
                traf.tfhd.base_data_offset.expect("base") as usize,
                traf.trun.as_ref().unwrap().sample_flags[0],
            )
        };
        assert_eq!(durations, vec![23, 23, 23, 23, 23]);
        assert_eq!(first_flags, SAMPLE_FLAG_NON_SYNC);
        // 首样本字节经 crate read_sample 读出
        let s = reader.read_sample(7, 1).expect("read").expect("s1");
        assert_eq!(s.bytes.as_ref(), &aac_sample(1));
        // 深样本：mdat 区间 == 5 个裸帧拼接
        let expect: Vec<u8> = [1u8, 2, 3, 4, 5]
            .iter()
            .flat_map(|t| aac_sample(*t))
            .collect();
        assert_eq!(&raw[base..base + expect.len()], &expect[..]);
    }

    /// H265 init：hvc1+hvcC 原文直装；mp4 crate 对 hvc1 entry（0.14 只
    /// 认 hev1）按未知 entry 跳过——moov 可解析、宽高口径留 0 的路径
    #[test]
    fn build_init_h265_layout() {
        // 伪 hvcC：22 字节固定头 + numOfArrays=1 + (type 33 SPS, 1 条, 2 字节伪 NAL)
        let mut hvcc = vec![1u8; 22];
        hvcc.push(1); // numOfArrays @ [22]
        hvcc.extend_from_slice(&[33, 0, 1]); // array_completeness|reserved|NAL_type 33 + count
        hvcc.extend_from_slice(&2u16.to_be_bytes());
        hvcc.extend_from_slice(&[0x02, 0x80]); // 伪 SPS（解析不动 → 宽高 0）
        let track = TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H265,
            config: hvcc.clone(),
        };
        let init = build_init(&[track]).expect("init");
        assert!(find_bytes(&init, b"hvc1").is_some(), "hvc1 fourcc");
        assert!(find_bytes(&init, &hvcc).is_some(), "hvcC body verbatim");
        // mp4 crate：moov 可解析（hvc1 被跳过），轨存在
        let mut blob = init.clone();
        blob.extend_from_slice(&{
            let mut b = FragmentBuilder::new_with_sequence(1);
            b.push_sample(1, 0, true, video_sample(1));
            b.finish()
        });
        let size = blob.len() as u64;
        let reader = mp4::Mp4Reader::read_header(Cursor::new(blob), size).expect("parse");
        assert!(reader.tracks().contains_key(&1));
        assert_eq!(reader.sample_count(1).expect("count"), 1);
        // hvc1 entry 被 crate 跳过 → media_type Err（宽高/codec 无法识别口径）
        assert!(reader.tracks()[&1].media_type().is_err());
    }

    /// 空 builder finish → 空 Vec
    #[test]
    fn empty_fragment_builder() {
        assert!(FragmentBuilder::new().finish().is_empty());
        let mut b = FragmentBuilder::new();
        b.push_sample(1, 0, true, video_sample(1));
        assert!(!b.is_empty());
        assert!(!b.finish().is_empty());
    }
}
