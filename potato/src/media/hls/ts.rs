//! MPEG-TS 打包器（HLS TS 容器段）：PAT/PMT + PES 封装，H264（Annex B
//! 直通）/ AAC（裸帧补 ADTS 头）双轨直通不转码。
//!
//! 形态口径（与 fMP4 切片器对齐的 builder 接口）：
//! - 一段一实例（[`TsBuilder::new`] 起、[`TsBuilder::finish`] 收）——段
//!   独立可解码：首包前自动写 PAT/PMT（0x0000 / 0x1000），视频 PID
//!   0x0101、音频 PID 0x0102；
//! - 视频：Annex B 直通进 PES（stream_id 0xE0）；关键帧 PES payload 前
//!   重插 SPS/PPS（从 avcC 解出，中途加入的观众在下一个 IDR 即可解）；
//!   首个视频 TS 包写 PCR（90kHz，兼容老机顶盒）；
//! - 音频：裸 AAC 帧补 ADTS 头（7 字节，参数从 AudioSpecificConfig 解
//!   出）后进 PES（stream_id 0xC0）；
//! - PES 只写 PTS（PTS = DTS 简化，毫秒 ×90）；`data_alignment_indicator`
//!   置位；TS 包 188 字节，尾部 stuffing 走 adaptation field；
//! - continuity_counter 按 PID 独立计数（段内连续，跨段从 0 起——段间
//!   独立解码互不衔接）。
//!
//! 不兼容轨道（H265/Opus 等）不进 PMT、喂包时静默跳过——TS 挂载的轨道
//! 兼容性由端点 attach 期拦截（playlist 404），此处双保险。

use crate::media::packet::{Codec, MediaPacket, TrackInfo, TrackKind};

/// TS 包长（MPEG-TS 固定 188 字节）
const TS_PACKET_SIZE: usize = 188;
/// TS 包净载荷（188 - 4 字节头）
const TS_PAYLOAD_SIZE: usize = TS_PACKET_SIZE - 4;
/// PAT PID
const PID_PAT: u16 = 0x0000;
/// PMT PID
const PID_PMT: u16 = 0x1000;
/// 视频 ES PID
const PID_VIDEO: u16 = 0x0101;
/// 音频 ES PID
const PID_AUDIO: u16 = 0x0102;
/// PTS / PCR base 时基掩码（33 位 90kHz 计数）
const PTS_MASK: u64 = 0x1_FFFF_FFFF;
/// CRC32/MPEG-2 多项式（MSB-first 非反射）
const CRC32_POLY: u32 = 0x04C1_1DB7;
/// PMT stream_type：H264（ITU-T H.264 / ISO/IEC 14496-10）
const STREAM_TYPE_H264: u8 = 0x1B;
/// PMT stream_type：AAC（ADTS 流）
const STREAM_TYPE_AAC: u8 = 0x0F;

/// HLS TS 容器段打包器（一段一实例，接口与 fMP4 [`super::super::fmp4::FragmentBuilder`]
/// 对齐：new 累计 finish）。
pub struct TsBuilder {
    inner: Inner,
}

/// ADTS 头参数（AudioSpecificConfig 解出）
#[derive(Clone, Copy)]
struct AdtsParams {
    /// sampling_frequency_index（4 位）
    sampling_frequency_index: u8,
    /// channel_configuration（ASC 4 位；写 ADTS 时截 3 位）
    channel_configuration: u8,
}

/// 实现体（路由 + 参数集缓存 + 字节累计）
struct Inner {
    /// 登记的视频轨（首个 H264 轨；None = 无视频）
    video_track_id: Option<u32>,
    /// 登记的音频轨（首个 AAC 轨；None = 无音频）
    audio_track_id: Option<u32>,
    /// PMT 流循环（track_id, stream_type, ES PID），按登记顺序
    streams: Vec<(u32, u8, u16)>,
    /// avcC 解出的 SPS NAL 本体（关键帧重插用；解析失败为空 → 不重插）
    sps: Vec<u8>,
    /// avcC 解出的 PPS NAL 本体
    pps: Vec<u8>,
    /// ASC 解出的 ADTS 参数（解析失败 None → 音频样本跳过）
    adts: Option<AdtsParams>,
    /// 累计 TS 字节（全部为完整 188 字节包）
    buf: Vec<u8>,
    /// 各 PID continuity_counter（槽位：PAT=0 / PMT=1 / 视频=2 / 音频=3）
    cc: [u8; 4],
    /// PAT/PMT 已写
    ps_written: bool,
    /// PCR 已写（段内仅首个视频 TS 包携带一次）
    pcr_written: bool,
    /// 已累计样本数（未登记轨不计）
    samples: usize,
}

impl TsBuilder {
    /// 构造：tracks 决定 PMT 流清单（仅 H264/AAC 登记进流循环；其余轨道
    /// 忽略）并缓存 SPS/PPS（avcC 解出，关键帧前重插）与 ADTS 参数
    /// （AudioSpecificConfig 解出）。
    pub fn new(tracks: &[TrackInfo]) -> Self {
        let mut inner = Inner {
            video_track_id: None,
            audio_track_id: None,
            streams: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            adts: None,
            buf: Vec::new(),
            cc: [0; 4],
            ps_written: false,
            pcr_written: false,
            samples: 0,
        };
        for t in tracks {
            match (t.kind, t.codec) {
                (TrackKind::Video, Codec::H264) if inner.video_track_id.is_none() => {
                    inner.video_track_id = Some(t.track_id);
                    if let Some((sps, pps)) = parse_avcc(&t.config) {
                        inner.sps = sps;
                        inner.pps = pps;
                    }
                    inner.streams.push((t.track_id, STREAM_TYPE_H264, PID_VIDEO));
                }
                (TrackKind::Audio, Codec::Aac) if inner.audio_track_id.is_none() => {
                    inner.audio_track_id = Some(t.track_id);
                    inner.adts = parse_asc(&t.config);
                    inner.streams.push((t.track_id, STREAM_TYPE_AAC, PID_AUDIO));
                }
                _ => {}
            }
        }
        Self { inner }
    }

    /// 尚未累计任何样本（切片器据此跳过空段冲刷）
    pub fn is_empty(&self) -> bool {
        self.inner.samples == 0
    }

    /// 喂一包：首包前自动写 PAT/PMT；视频 Annex B 进 PES（关键帧前置
    /// SPS/PPS），AAC 裸帧补 ADTS 头后进 PES。未登记轨道静默跳过。
    pub fn push_sample(&mut self, packet: &MediaPacket) {
        let is_video = self.inner.video_track_id == Some(packet.track_id);
        let is_audio = !is_video && self.inner.audio_track_id == Some(packet.track_id);
        if !is_video && !is_audio {
            return;
        }
        // ASC 异常（config 损坏）的音频无法补 ADTS 头，跳过
        if is_audio && self.inner.adts.is_none() {
            return;
        }
        let pts90 = packet.timestamp_ms.saturating_mul(90) & PTS_MASK;
        self.ensure_ps();
        self.inner.samples += 1;
        if is_video {
            let mut payload = Vec::with_capacity(packet.payload.len() + 48);
            if packet.keyframe && !self.inner.sps.is_empty() && !self.inner.pps.is_empty() {
                payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                payload.extend_from_slice(&self.inner.sps);
                payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                payload.extend_from_slice(&self.inner.pps);
            }
            payload.extend_from_slice(&packet.payload);
            // 段内首个视频 TS 包携 PCR（base = 首个视频样本的 PTS）
            let pcr = if self.inner.pcr_written {
                None
            } else {
                self.inner.pcr_written = true;
                Some(pts90)
            };
            self.emit_pes(PID_VIDEO, 0xE0, &payload, pts90, pcr);
        } else {
            let adts = self.inner.adts.expect("audio adts checked above");
            let mut frame = Vec::with_capacity(packet.payload.len() + 7);
            frame.extend_from_slice(&adts_header(packet.payload.len() + 7, &adts));
            frame.extend_from_slice(&packet.payload);
            self.emit_pes(PID_AUDIO, 0xC0, &frame, pts90, None);
        }
    }

    /// 收段：取全部累计 TS 字节（188 整数倍）。
    pub fn finish(self) -> Vec<u8> {
        if self.inner.samples == 0 {
            Vec::new()
        } else {
            self.inner.buf
        }
    }
}

impl TsBuilder {
    /// 首个登记样本前写 PAT + PMT（各占一个 TS 包，此后不再重写）
    fn ensure_ps(&mut self) {
        if self.inner.ps_written {
            return;
        }
        let pat = pat_section();
        self.emit_section(PID_PAT, &pat);
        let pmt = self.pmt_section();
        self.emit_section(PID_PMT, &pmt);
        self.inner.ps_written = true;
    }

    /// PMT section：PCR PID = 视频 PID（无视频轨回退音频 PID / PMT PID），
    /// 流循环按登记顺序，program_info_length / ES_info_length 均为 0。
    fn pmt_section(&self) -> Vec<u8> {
        let pcr_pid = if self.inner.video_track_id.is_some() {
            PID_VIDEO
        } else if self.inner.audio_track_id.is_some() {
            PID_AUDIO
        } else {
            PID_PMT
        };
        let mut body = Vec::with_capacity(12 + self.inner.streams.len() * 5);
        body.extend_from_slice(&[0x00, 0x01]); // program_number = 1
        body.push(0xC1); // reserved '11' + version 0 + current_next 1
        body.push(0x00); // section_number
        body.push(0x00); // last_section_number
        body.push(0xE0 | (pcr_pid >> 8) as u8); // 0xE000 前缀
        body.push(pcr_pid as u8);
        body.extend_from_slice(&[0xF0, 0x00]); // program_info_length = 0
        for &(_, stream_type, pid) in &self.inner.streams {
            body.push(stream_type);
            body.push(0xE0 | (pid >> 8) as u8); // 0xE000 前缀
            body.push(pid as u8);
            body.extend_from_slice(&[0xF0, 0x00]); // ES_info_length = 0
        }
        let section_length = body.len() + 4; // 含 CRC32
        let mut s = Vec::with_capacity(3 + section_length);
        s.push(0x02); // table_id
        s.push(0xB0 | ((section_length >> 8) as u8 & 0x0F)); // section_syntax=1 + 长度高 4 位
        s.push(section_length as u8);
        s.extend_from_slice(&body);
        let crc = crc32_mpeg2(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        s
    }

    /// PSI 包：pointer_field(0x00) + section + 0xFF 填充（单包单 section）
    fn emit_section(&mut self, pid: u16, section: &[u8]) {
        let mut payload = Vec::with_capacity(TS_PAYLOAD_SIZE);
        payload.push(0x00); // pointer_field
        payload.extend_from_slice(section);
        payload.resize(TS_PAYLOAD_SIZE, 0xFF);
        self.emit_packet(pid, true, &[], &payload);
    }

    /// PES 封装并按 TS 包切分：首包 PUSI=1（视频首包可携 PCR AF），末包
    /// 不足 184 字节时以 adaptation field stuffing 补齐，中间包 afc=01。
    fn emit_pes(&mut self, pid: u16, stream_id: u8, payload: &[u8], pts90: u64, pcr: Option<u64>) {
        // PES 头（14 字节固定形态：仅 PTS，PTS = DTS）
        let mut pes = Vec::with_capacity(14 + payload.len());
        pes.extend_from_slice(&[0x00, 0x00, 0x01, stream_id]);
        // PES_packet_length = 长度字段之后的字节数（3 标志 + 5 PTS + payload）；
        // 视频 payload 超 65535 时置 0（unbounded），音频单帧不可能超
        let body_len = 8 + payload.len();
        let len_field = u16::try_from(body_len).unwrap_or(0);
        pes.extend_from_slice(&len_field.to_be_bytes());
        pes.push(0x84); // '10' + data_alignment_indicator
        pes.push(0x80); // PTS_DTS_flags = '10'（仅 PTS）
        pes.push(0x05); // header_data_length
        write_pts(&mut pes, pts90);
        pes.extend_from_slice(payload);

        // 按 TS_PAYLOAD_SIZE 切包
        let mut offset = 0usize;
        let mut pcr = pcr;
        while offset < pes.len() {
            let mut af: Vec<u8> = Vec::new();
            let mut cap = TS_PAYLOAD_SIZE;
            if offset == 0 {
                if let Some(base) = pcr.take() {
                    af.push(0x07); // AF length = flags(1) + PCR(6)
                    af.push(0x10); // PCR_flag = 1
                    write_pcr(&mut af, base);
                    cap -= 8;
                }
            }
            let take = (pes.len() - offset).min(cap);
            let deficit = cap - take;
            if deficit > 0 {
                if !af.is_empty() {
                    // PCR AF 已存在：长度字段加大后接 0xFF stuffing
                    af[0] += deficit as u8;
                    af.resize(af.len() + deficit, 0xFF);
                } else if deficit == 1 {
                    af.push(0x00); // AF length = 0（仅 1 字节，无 flags）
                } else {
                    af.push((deficit - 1) as u8); // AF length
                    af.push(0x00); // AF flags（无任何标志位）
                    af.resize(af.len() + deficit - 2, 0xFF);
                }
            }
            self.emit_packet(pid, offset == 0, &af, &pes[offset..offset + take]);
            offset += take;
        }
    }

    /// 写一个完整 188 字节 TS 包（af + payload 恒为 184 字节）
    fn emit_packet(&mut self, pid: u16, pusi: bool, af: &[u8], payload: &[u8]) {
        debug_assert_eq!(af.len() + payload.len(), TS_PAYLOAD_SIZE);
        let slot = match pid {
            PID_PAT => 0,
            PID_PMT => 1,
            PID_VIDEO => 2,
            _ => 3,
        };
        let cc = self.inner.cc[slot];
        self.inner.cc[slot] = cc.wrapping_add(1);
        let mut pkt = [0xFF_u8; TS_PACKET_SIZE];
        pkt[0] = 0x47;
        pkt[1] = (if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = pid as u8;
        let afc = if af.is_empty() { 0b01 } else { 0b11 };
        pkt[3] = (afc << 4) | cc;
        pkt[4..4 + af.len()].copy_from_slice(af);
        pkt[4 + af.len()..].copy_from_slice(payload);
        self.inner.buf.extend_from_slice(&pkt);
    }
}

/// 写 5 字节 PTS（'0010' 前导 + 33 位值 + 标记位）
fn write_pts(out: &mut Vec<u8>, pts: u64) {
    let pts = pts & PTS_MASK;
    out.push(0x20 | (((pts >> 30) as u8 & 0x07) << 1) | 0x01);
    out.push((pts >> 22) as u8);
    out.push((((pts >> 15) as u8 & 0x7F) << 1) | 0x01);
    out.push((pts >> 7) as u8);
    out.push(((pts as u8 & 0x7F) << 1) | 0x01);
}

/// 写 6 字节 PCR（base 33 位 + 保留位 '111111' + extension 0）
fn write_pcr(out: &mut Vec<u8>, base: u64) {
    let base = base & PTS_MASK;
    out.push((base >> 25) as u8);
    out.push((base >> 17) as u8);
    out.push((base >> 9) as u8);
    out.push((base >> 1) as u8);
    out.push(((base as u8 & 0x01) << 7) | 0x7E); // base LSB + reserved + ext 高位
    out.push(0x00); // extension 低 8 位 = 0
}

/// CRC32/MPEG-2：多项式 0x04C11DB7、初值/终值全 1、MSB-first 非反射，
/// 覆盖 table_id 起至 CRC 前的全部 section 字节。
fn crc32_mpeg2(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ CRC32_POLY
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// PAT section（program 1 → PMT 0x1000）
fn pat_section() -> Vec<u8> {
    let mut s = Vec::with_capacity(16);
    s.push(0x00); // table_id
    s.push(0xB0); // section_syntax=1 + 长度高 4 位
    s.push(0x0D); // section_length = 13
    s.extend_from_slice(&[0x00, 0x01]); // transport_stream_id = 1
    s.push(0xC1); // reserved '11' + version 0 + current_next 1
    s.push(0x00); // section_number
    s.push(0x00); // last_section_number
    s.extend_from_slice(&[0x00, 0x01]); // program_number = 1
    s.push(0xE0 | (PID_PMT >> 8) as u8); // 0xE000 | PMT PID
    s.push(PID_PMT as u8);
    let crc = crc32_mpeg2(&s);
    s.extend_from_slice(&crc.to_be_bytes());
    s
}

/// 由 avcC box body（AVCDecoderConfigurationRecord）解出首个 SPS / PPS
/// NAL 本体（结构：8 字节头 + 0xE1 + u16 长度 + SPS + 数量 + u16 长度 + PPS）。
/// 形态不符（截断 / 无参数集）返回 None。
fn parse_avcc(config: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if config.len() < 8 {
        return None;
    }
    let mut cursor = 6usize; // 跳过 version/profile/compat/level/0xFF；[5] 含 SPS 数
    let num_sps = (config[5] & 0x1F) as usize;
    let mut sps = None;
    for _ in 0..num_sps {
        if cursor + 2 > config.len() {
            break;
        }
        let len = u16::from_be_bytes([config[cursor], config[cursor + 1]]) as usize;
        cursor += 2;
        if cursor + len > config.len() {
            break;
        }
        if sps.is_none() && len > 0 {
            sps = Some(config[cursor..cursor + len].to_vec());
        }
        cursor += len;
    }
    if cursor >= config.len() {
        return None;
    }
    let num_pps = config[cursor] as usize;
    cursor += 1;
    let mut pps = None;
    for _ in 0..num_pps {
        if cursor + 2 > config.len() {
            break;
        }
        let len = u16::from_be_bytes([config[cursor], config[cursor + 1]]) as usize;
        cursor += 2;
        if cursor + len > config.len() {
            break;
        }
        if pps.is_none() && len > 0 {
            pps = Some(config[cursor..cursor + len].to_vec());
        }
        cursor += len;
    }
    match (sps, pps) {
        (Some(s), Some(p)) => Some((s, p)),
        _ => None,
    }
}

/// 由 AudioSpecificConfig 解出 ADTS 头参数（前 5 位 AOT、随后 4 位
/// sampling_frequency_index、随后 4 位 channel_configuration）
fn parse_asc(config: &[u8]) -> Option<AdtsParams> {
    if config.len() < 2 {
        return None;
    }
    Some(AdtsParams {
        sampling_frequency_index: ((config[0] & 0x07) << 1) | (config[1] >> 7),
        channel_configuration: (config[1] >> 3) & 0x0F,
    })
}

/// 7 字节 ADTS 头（无 CRC）：syncword / MPEG-4 / layer 0 /
/// protection_absent=1 / profile=AOT-1（LC）/ fullness 0x7FF / 单帧块
fn adts_header(frame_len: usize, p: &AdtsParams) -> [u8; 7] {
    const FULLNESS: u16 = 0x7FF;
    const PROFILE_LC: u8 = 1; // AAC-LC：AOT 2 → profile 1
    [
        0xFF,
        0xF1, // syncword 低 4 位 + ID=0（MPEG-4）+ layer=00 + protection_absent=1
        (PROFILE_LC << 6)
            | ((p.sampling_frequency_index & 0x0F) << 2)
            | ((p.channel_configuration >> 2) & 0x01),
        ((p.channel_configuration & 0x03) << 6) | ((frame_len >> 11) as u8 & 0x03),
        (frame_len >> 3) as u8,
        ((frame_len as u8 & 0x07) << 5) | ((FULLNESS >> 6) as u8),
        ((FULLNESS as u8 & 0x3F) << 2), // fullness 低 6 位 + blocks_in_frame = 0
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::packet::build_avcc;

    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
    /// AudioSpecificConfig：AOT=2（LC）、44.1kHz、双声道
    const ASC: &[u8] = &[0x12, 0x10];

    fn video_track() -> TrackInfo {
        TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: build_avcc(SPS, PPS),
        }
    }

    fn audio_track() -> TrackInfo {
        TrackInfo {
            track_id: 2,
            kind: TrackKind::Audio,
            codec: Codec::Aac,
            config: ASC.to_vec(),
        }
    }

    /// 小视频帧（Annex B 双起始码形态：4 字节 + 3 字节）
    fn vpkt(ts: u64, key: bool) -> MediaPacket {
        let mut payload = vec![0, 0, 0, 1, 0x65, 0x11, 0x22];
        payload.extend_from_slice(&[0, 0, 1, 0x41, 0x33]);
        MediaPacket {
            track_id: 1,
            timestamp_ms: ts,
            keyframe: key,
            payload,
        }
    }

    /// 大视频帧（payload > 184 字节，混起始码）
    fn vpkt_large(ts: u64, key: bool) -> MediaPacket {
        let mut payload = vec![0, 0, 0, 1, 0x65];
        payload.extend((0..500u32).map(|i| (i % 251) as u8));
        payload.extend_from_slice(&[0, 0, 1, 0x41, 0x99]);
        MediaPacket {
            track_id: 1,
            timestamp_ms: ts,
            keyframe: key,
            payload,
        }
    }

    /// 200 字节 AAC 裸帧（补 ADTS 后跨 TS 包）
    fn apkt(ts: u64) -> MediaPacket {
        let mut payload = vec![0x21, 0x01];
        payload.extend((0..198u32).map(|i| (i % 253) as u8));
        MediaPacket {
            track_id: 2,
            timestamp_ms: ts,
            keyframe: false,
            payload,
        }
    }

    // ---------- 测试侧小工具 ----------

    fn packets(buf: &[u8]) -> Vec<&[u8]> {
        assert_eq!(buf.len() % 188, 0, "TS 段必须 188 整数倍");
        assert!(!buf.is_empty(), "段为空");
        buf.as_chunks::<188>().0.iter().map(|c| c.as_slice()).collect()
    }

    fn pid_of(p: &[u8]) -> u16 {
        ((p[1] as u16 & 0x1F) << 8) | p[2] as u16
    }

    fn cc_of(p: &[u8]) -> u8 {
        p[3] & 0x0F
    }

    fn afc_of(p: &[u8]) -> u8 {
        (p[3] >> 4) & 0x03
    }

    fn pusi_of(p: &[u8]) -> bool {
        p[1] & 0x40 != 0
    }

    /// 提取 PSI 包内的完整 section（含 table_id 与 CRC）
    fn psi_section(p: &[u8]) -> Vec<u8> {
        assert!(pusi_of(p), "PSI 包 PUSI=1");
        let start = 5 + p[4] as usize; // pointer_field
        let len = (((p[start + 1] as usize) & 0x0F) << 8) | p[start + 2] as usize;
        p[start..start + 3 + len].to_vec()
    }

    /// 独立实现的 CRC32/MPEG-2（表驱动，交叉验证实现侧逐位算法）
    fn crc32_mpeg2_ref(data: &[u8]) -> u32 {
        let mut table = [0_u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = (i as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 {
                    (c << 1) ^ 0x04C1_1DB7
                } else {
                    c << 1
                };
            }
            *slot = c;
        }
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in data {
            crc = (crc << 8) ^ table[(((crc >> 24) as u8) ^ b) as usize];
        }
        crc
    }

    /// 手写小解析器：按 PID 收集全部 TS 包载荷拼回 PES 字节（处理 AF 与 stuffing）
    fn collect_pes(buf: &[u8], pid: u16) -> Vec<u8> {
        let mut out = Vec::new();
        for p in buf.as_chunks::<188>().0 {
            assert_eq!(p[0], 0x47, "sync byte");
            if pid_of(p) != pid {
                continue;
            }
            let afc = afc_of(p);
            let mut idx = 4usize;
            if afc & 0b10 != 0 {
                idx += 1 + p[idx] as usize; // AF length 字段 + AF 本体（含 stuffing）
            }
            if afc & 0b01 != 0 {
                out.extend_from_slice(&p[idx..]);
            }
        }
        out
    }

    /// 解析 PES：返回 (stream_id, pts, payload)，并校验头部各标志
    fn parse_pes(pes: &[u8]) -> (u8, u64, &[u8]) {
        assert_eq!(&pes[0..3], &[0x00, 0x00, 0x01], "PES 起始码前缀");
        let sid = pes[3];
        let pes_len = u16::from_be_bytes([pes[4], pes[5]]) as usize;
        assert_eq!(pes[6], 0x84, "'10' + data_alignment_indicator");
        assert_eq!(pes[7], 0x80, "PTS_DTS_flags = '10'");
        assert_eq!(pes[8], 0x05, "header_data_length");
        // PTS 标记位恒 1
        assert_eq!(pes[9] & 0x01, 1);
        assert_eq!(pes[11] & 0x01, 1);
        assert_eq!(pes[13] & 0x01, 1);
        let pts = ((pes[9] as u64 & 0x0E) << 29)
            | ((pes[10] as u64) << 22)
            | ((pes[11] as u64 & 0xFE) << 14)
            | ((pes[12] as u64) << 7)
            | ((pes[13] as u64 & 0xFE) >> 1);
        if pes_len != 0 {
            assert_eq!(pes_len, pes.len() - 6, "PES_packet_length 自洽");
        }
        (sid, pts, &pes[14..])
    }

    /// 关键帧 PES 的预期前置（00 00 00 01 + SPS + 00 00 00 01 + PPS）
    fn sps_pps_annexb() -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1];
        v.extend_from_slice(SPS);
        v.extend_from_slice(&[0, 0, 0, 1]);
        v.extend_from_slice(PPS);
        v
    }

    // ---------- 必测清单 ----------

    /// 结构断言：首字节 0x47、188 整数倍，前两包依次 PAT（PID 0x0000）、
    /// PMT（PID 0x1000），随后是视频 ES。
    #[test]
    fn pat_pmt_structure_first() {
        let mut b = TsBuilder::new(&[video_track()]);
        assert!(b.is_empty());
        b.push_sample(&vpkt(0, true));
        assert!(!b.is_empty());
        let out = b.finish();
        assert_eq!(out[0], 0x47);
        assert_eq!(out.len() % 188, 0);
        let ps = packets(&out);
        assert_eq!(ps.len(), 3, "PAT + PMT + 1 视频包");
        assert_eq!(pid_of(ps[0]), 0x0000, "首包 PAT");
        assert!(pusi_of(ps[0]));
        assert_eq!(cc_of(ps[0]), 0);
        assert_eq!(pid_of(ps[1]), 0x1000, "次包 PMT");
        assert!(pusi_of(ps[1]));
        assert_eq!(cc_of(ps[1]), 0);
        assert_eq!(pid_of(ps[2]), PID_VIDEO);
    }

    /// PAT/PMT 字段逐字节断言 + 独立 CRC32 重算自洽。
    #[test]
    fn pat_pmt_fields_and_crc() {
        let mut b = TsBuilder::new(&[video_track(), audio_track()]);
        b.push_sample(&vpkt(0, true));
        b.push_sample(&apkt(0));
        let out = b.finish();
        let ps = packets(&out);

        let pat = psi_section(ps[0]);
        assert_eq!(pat[0], 0x00, "PAT table_id");
        assert_eq!((((pat[1] as usize) & 0x0F) << 8) | pat[2] as usize, 13);
        assert_eq!(&pat[3..5], &[0x00, 0x01], "transport_stream_id = 1");
        assert_eq!(pat[5], 0xC1, "version 0 + current_next 1");
        assert_eq!(pat[6], 0x00, "section_number");
        assert_eq!(pat[7], 0x00, "last_section_number");
        assert_eq!(&pat[8..10], &[0x00, 0x01], "program_number = 1");
        assert_eq!(&pat[10..12], &[0xF0, 0x00], "0xE000 | PMT PID");
        let stored = u32::from_be_bytes([
            pat[pat.len() - 4],
            pat[pat.len() - 3],
            pat[pat.len() - 2],
            pat[pat.len() - 1],
        ]);
        assert_eq!(crc32_mpeg2_ref(&pat[..pat.len() - 4]), stored, "PAT CRC32");

        let pmt = psi_section(ps[1]);
        assert_eq!(pmt[0], 0x02, "PMT table_id");
        assert_eq!((((pmt[1] as usize) & 0x0F) << 8) | pmt[2] as usize, 23);
        assert_eq!(&pmt[3..5], &[0x00, 0x01], "program_number = 1");
        assert_eq!(&pmt[8..10], &[0xE1, 0x01], "PCR PID = 视频");
        assert_eq!(&pmt[10..12], &[0xF0, 0x00], "program_info_length = 0");
        assert_eq!(pmt[12], 0x1B, "H264 stream_type");
        assert_eq!(&pmt[13..15], &[0xE1, 0x01], "视频 elementary_PID");
        assert_eq!(&pmt[15..17], &[0xF0, 0x00], "ES_info_length = 0");
        assert_eq!(pmt[17], 0x0F, "AAC stream_type");
        assert_eq!(&pmt[18..20], &[0xE1, 0x02], "音频 elementary_PID");
        assert_eq!(&pmt[20..22], &[0xF0, 0x00], "ES_info_length = 0");
        let stored = u32::from_be_bytes([
            pmt[pmt.len() - 4],
            pmt[pmt.len() - 3],
            pmt[pmt.len() - 2],
            pmt[pmt.len() - 1],
        ]);
        assert_eq!(crc32_mpeg2_ref(&pmt[..pmt.len() - 4]), stored, "PMT CRC32");
    }

    /// 小包场景：PES payload（Annex B 双起始码）在段字节里原样连续可见。
    #[test]
    fn pes_roundtrip_small_contiguous() {
        let pkt = vpkt(40, false);
        let mut b = TsBuilder::new(&[video_track()]);
        b.push_sample(&pkt);
        let out = b.finish();
        assert!(
            out.windows(pkt.payload.len()).any(|w| w == pkt.payload),
            "非关键帧 payload 原样出现在段字节中"
        );
    }

    /// 大包跨 TS 包：拼回的 PES 头与 payload 逐字节一致（关键帧含 SPS/PPS 前置）。
    #[test]
    fn pes_roundtrip_large_split_across_packets() {
        let pkt = vpkt_large(0, true);
        let mut b = TsBuilder::new(&[video_track()]);
        b.push_sample(&pkt);
        let out = b.finish();
        let pes = collect_pes(&out, PID_VIDEO);
        let (sid, pts, payload) = parse_pes(&pes);
        assert_eq!(sid, 0xE0);
        assert_eq!(pts, 0);
        let mut expect = sps_pps_annexb();
        expect.extend_from_slice(&pkt.payload);
        assert_eq!(payload, &expect[..], "跨包后 PES payload 完整可重组");
    }

    /// PTS = timestamp_ms × 90（33 位）。
    #[test]
    fn pts_encoding_ms_times_90() {
        let ts = 12_345_u64;
        let pkt = vpkt(ts, false);
        let mut b = TsBuilder::new(&[video_track()]);
        b.push_sample(&pkt);
        let pes = collect_pes(&b.finish(), PID_VIDEO);
        let (_, pts, _) = parse_pes(&pes);
        assert_eq!(pts, ts * 90);
    }

    /// 音频 ADTS 头：syncword/MPEG-4/protection_absent、profile=1、
    /// sfi=4（44.1kHz）、声道=2、aac_frame_length=payload+7；音频先行时
    /// PAT/PMT 照写且 PMT PCR PID 回退音频。
    #[test]
    fn adts_header_fields() {
        let mut b = TsBuilder::new(&[audio_track()]);
        b.push_sample(&apkt(500));
        let out = b.finish();
        let ps = packets(&out);
        assert_eq!(pid_of(ps[0]), 0x0000);
        assert_eq!(pid_of(ps[1]), PID_PMT);
        assert_eq!(pid_of(ps[2]), PID_AUDIO);
        let pmt = psi_section(ps[1]);
        assert_eq!(&pmt[8..10], &[0xE1, 0x02], "无视频轨 PCR PID 回退音频");
        assert_eq!(&pmt[12..15], &[0x0F, 0xE1, 0x02], "仅一条 AAC 流");

        let pes = collect_pes(&out, PID_AUDIO);
        let (sid, pts, payload) = parse_pes(&pes);
        assert_eq!(sid, 0xC0);
        assert_eq!(pts, 500 * 90);
        let raw = apkt(500).payload;
        assert_eq!(payload[0], 0xFF, "syncword 高 8 位");
        assert_eq!(payload[1], 0xF1, "MPEG-4 + layer 0 + protection_absent");
        let profile = payload[2] >> 6;
        let sfi = (payload[2] >> 2) & 0x0F;
        let channels = ((payload[2] as usize & 0x01) << 2) | (payload[3] >> 6) as usize;
        let frame_len = (((payload[3] & 0x03) as usize) << 11)
            | ((payload[4] as usize) << 3)
            | ((payload[5] >> 5) as usize);
        assert_eq!(profile, 1, "profile = AOT-1（LC）");
        assert_eq!(sfi, 4, "sampling_frequency_index = 4（44.1kHz）");
        assert_eq!(channels, 2, "channel_configuration = 2");
        assert_eq!(frame_len, raw.len() + 7, "aac_frame_length");
        assert_eq!(payload[5] & 0x1F, 0x1F, "buffer_fullness 高 5 位");
        assert_eq!(payload[6], 0xFC, "fullness 低 6 位 + blocks = 0");
        assert_eq!(&payload[7..], &raw[..], "ADTS 后为原 AAC 帧");
    }

    /// 关键帧 PES 前置 SPS/PPS；非关键帧 PES payload 原样（无重插）。
    #[test]
    fn keyframe_sps_pps_reinserted() {
        let mut b = TsBuilder::new(&[video_track()]);
        b.push_sample(&vpkt(0, true));
        b.push_sample(&vpkt(33, false));
        let pes_all = collect_pes(&b.finish(), PID_VIDEO);
        // 按 PES_packet_length 切出第一个 PES
        let pes_len1 = u16::from_be_bytes([pes_all[4], pes_all[5]]) as usize;
        let (first, second) = pes_all.split_at(6 + pes_len1);
        let (_, _, p1) = parse_pes(first);
        let mut expect = sps_pps_annexb();
        expect.extend_from_slice(&vpkt(0, true).payload);
        assert_eq!(p1, &expect[..], "关键帧 PES 以 00 00 00 01 + SPS 开头");
        let (_, _, p2) = parse_pes(second);
        assert_eq!(p2, &vpkt(33, false).payload, "非关键帧无 SPS/PPS 前置");
    }

    /// PCR：段内仅首个视频 TS 包携 PCR_flag=1，base = 首包 PTS（毫秒×90）。
    #[test]
    fn pcr_on_first_video_packet_only() {
        let ts0 = 100_u64;
        // 首包取大帧恰满 176 字节：PCR AF 恰为 length=7 纯 PCR 形态
        let mut b = TsBuilder::new(&[video_track()]);
        b.push_sample(&vpkt_large(ts0, true));
        b.push_sample(&vpkt(ts0 + 33, true));
        let out = b.finish();
        let ps = packets(&out);
        let mut pcr_packets = Vec::new();
        for p in &ps {
            if pid_of(p) != PID_VIDEO || afc_of(p) & 0b10 == 0 {
                continue;
            }
            if p[5] & 0x10 != 0 {
                pcr_packets.push(*p);
            }
        }
        assert_eq!(pcr_packets.len(), 1, "段内恰一个 PCR 包");
        let p = pcr_packets[0];
        assert!(pusi_of(p), "PCR 在 PES 首包");
        assert_eq!(p[4], 7, "AF length = flags(1) + PCR(6)");
        assert_eq!(p[5], 0x10, "AF flags 仅 PCR_flag");
        let base = ((p[6] as u64) << 25)
            | ((p[7] as u64) << 17)
            | ((p[8] as u64) << 9)
            | ((p[9] as u64) << 1)
            | ((p[10] as u64) >> 7);
        assert_eq!(base, ts0 * 90);
    }

    /// continuity_counter 按 PID 独立递增且回绕正确（视频/音频各 > 16 包）。
    #[test]
    fn continuity_counter_wraps() {
        let mut b = TsBuilder::new(&[video_track(), audio_track()]);
        for i in 0..15_u64 {
            b.push_sample(&vpkt_large(i * 33, true));
            b.push_sample(&apkt(i * 33 + 10));
        }
        let out = b.finish();
        let mut video_seq = Vec::new();
        let mut audio_seq = Vec::new();
        let mut psi_count = 0;
        for p in packets(&out) {
            match pid_of(p) {
                PID_VIDEO => video_seq.push(cc_of(p)),
                PID_AUDIO => audio_seq.push(cc_of(p)),
                _ => psi_count += 1,
            }
        }
        assert_eq!(psi_count, 2, "PAT/PMT 各一包");
        assert!(video_seq.len() > 16, "视频 CC 覆盖回绕");
        assert!(audio_seq.len() > 16, "音频 CC 覆盖回绕");
        for (name, seq) in [("video", &video_seq), ("audio", &audio_seq)] {
            assert_eq!(seq[0], 0, "{} CC 从 0 起", name);
            for w in seq.windows(2) {
                assert_eq!(w[1], (w[0] + 1) % 16, "{} CC 连续回绕", name);
            }
        }
    }

    /// 未登记轨（Opus）与未知 track_id 静默跳过；空段 finish 返回空 Vec。
    #[test]
    fn unregistered_and_unknown_tracks_skipped() {
        let opus = TrackInfo {
            track_id: 7,
            kind: TrackKind::Audio,
            codec: Codec::Opus,
            config: vec![0x80, 0x4F, 0x67],
        };
        let mut b = TsBuilder::new(&[opus]);
        b.push_sample(&MediaPacket {
            track_id: 7,
            timestamp_ms: 0,
            keyframe: false,
            payload: vec![0xF8, 0x00],
        });
        assert!(b.is_empty(), "Opus 轨未登记 → 跳过");
        assert!(b.finish().is_empty());

        // 已登记视频轨 + 未知 track_id
        let mut b = TsBuilder::new(&[video_track()]);
        b.push_sample(&MediaPacket {
            track_id: 99,
            timestamp_ms: 0,
            keyframe: false,
            payload: vec![1, 2, 3],
        });
        assert!(b.is_empty(), "未知 track_id 跳过");
        assert!(b.finish().is_empty());

        // 空构造
        let b = TsBuilder::new(&[]);
        assert!(b.is_empty());
        assert!(b.finish().is_empty());
    }
}
