//! MP4 文件解封装（H264/AAC 直通；RTMP 转推客户端 `send_mp4` 的源侧）。
//!
//! mp4 crate 0.14 读侧薄封装：轨道参数集 → [`CodecConfig`]（H264 =
//! avcC body、AAC = ASC），样本 → [`MediaPacket`]（视频 长度前缀 →
//! Annex B、AAC 裸帧原样）。时间戳按轨道 timescale 折毫秒；composition
//! time（B 帧 rendering_offset）不拆分——与 hub 毫秒单时间戳口径一致
//! （flv.rs cts 恒 0 同款），含 B 帧的 MP4 按 DTS 间隔输出。
//!
//! 取轨规则：首个 H264 视频轨 + 首个 AAC 音频轨（其余轨静默忽略）；
//! 两者皆无 → 报错（带可读原因）。输入需完整文件字节（mp4 读侧要求
//! Read + Seek），样本经 `read_sample` 按下标惰性读取、双游标按时间戳
//! 合流（同毫秒视频先行——关键帧先于其音频）。

use std::io::Cursor;

use super::packet::{
    build_avcc, length_prefixed_to_annex_b, Codec, MediaPacket, TrackInfo, TrackKind,
};

/// 解封装源：轨道元信息 + 合流样本游标（`next_packet` 逐包消费）
pub(crate) struct Mp4Source {
    reader: mp4::Mp4Reader<Cursor<Vec<u8>>>,
    /// 已识别轨（视频 1、音频 2 编号；仅出现者入列）
    tracks: Vec<TrackInfo>,
    /// 视频游标（None = 无视频轨）
    video: Option<TrackCursor>,
    /// 音频游标（None = 无音频轨）
    audio: Option<TrackCursor>,
}

/// 单轨样本游标（惰性 peek 缓存一包，供双轨合流比较时间戳）
struct TrackCursor {
    /// mp4 文件内 track id
    mp4_track_id: u32,
    /// 轨道媒体 timescale（时间戳折毫秒用）
    timescale: u32,
    /// 样本总数
    sample_count: u32,
    /// 下一个待读样本下标（mp4 crate read_sample 为 1 基编号）
    next_sample: u32,
    /// hub 侧轨道编号（MediaPacket.track_id）
    hub_track_id: u32,
    /// 视频轨（载荷转 Annex B、keyframe 取 is_sync；音频恒 false）
    video: bool,
    /// 已读未消费的下一包
    peeked: Option<MediaPacket>,
}

impl Mp4Source {
    /// 解析 MP4 字节：读头（ftyp + moov，fragmented mp4 的 moof 表一并
    /// 建立索引）→ 识别 H264/AAC 轨 → 抽取参数集。样本不预读（惰性）。
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> anyhow::Result<Self> {
        let size = bytes.len() as u64;
        let reader = mp4::Mp4Reader::read_header(Cursor::new(bytes), size)
            .map_err(|e| anyhow::anyhow!("mp4 demux: read header failed: {e}"))?;

        // 定轨：首个 H264 视频轨 + 首个 AAC 音频轨（其余忽略）
        let mut video: Option<(u32, u32, Vec<u8>)> = None; // (track id, timescale, avcC)
        let mut audio: Option<(u32, u32, Vec<u8>)> = None; // (track id, timescale, ASC)
        for (id, track) in reader.tracks() {
            match track.media_type() {
                Ok(mp4::MediaType::H264) if video.is_none() => {
                    let sps = track
                        .sequence_parameter_set()
                        .map_err(|e| anyhow::anyhow!("mp4 demux: h264 sps missing: {e}"))?;
                    let pps = track
                        .picture_parameter_set()
                        .map_err(|e| anyhow::anyhow!("mp4 demux: h264 pps missing: {e}"))?;
                    video = Some((*id, track.timescale(), build_avcc(sps, pps)));
                }
                Ok(mp4::MediaType::AAC) if audio.is_none() => {
                    let aot = track
                        .audio_profile()
                        .map_err(|e| anyhow::anyhow!("mp4 demux: aac profile missing: {e}"))?
                        as u8;
                    let freq_index = track
                        .sample_freq_index()
                        .map_err(|e| anyhow::anyhow!("mp4 demux: aac sample rate missing: {e}"))?
                        as u8;
                    let channels = track
                        .channel_config()
                        .map_err(|e| anyhow::anyhow!("mp4 demux: aac channel config missing: {e}"))?
                        as u8;
                    audio = Some((*id, track.timescale(), build_asc(aot, freq_index, channels)));
                }
                _ => {}
            }
        }
        anyhow::ensure!(
            video.is_some() || audio.is_some(),
            "mp4 demux: no supported track (h264 video / aac audio)"
        );

        let mut tracks = Vec::new();
        let mut video_cursor = None;
        let mut audio_cursor = None;
        if let Some((id, timescale, config)) = video {
            let sample_count = reader.sample_count(id)?;
            tracks.push(TrackInfo {
                track_id: 1,
                kind: TrackKind::Video,
                codec: Codec::H264,
                config,
            });
            video_cursor = Some(TrackCursor {
                mp4_track_id: id,
                timescale,
                sample_count,
                next_sample: 1,
                hub_track_id: 1,
                video: true,
                peeked: None,
            });
        }
        if let Some((id, timescale, config)) = audio {
            let sample_count = reader.sample_count(id)?;
            tracks.push(TrackInfo {
                track_id: 2,
                kind: TrackKind::Audio,
                codec: Codec::Aac,
                config,
            });
            audio_cursor = Some(TrackCursor {
                mp4_track_id: id,
                timescale,
                sample_count,
                next_sample: 1,
                hub_track_id: 2,
                video: false,
                peeked: None,
            });
        }
        Ok(Self {
            reader,
            tracks,
            video: video_cursor,
            audio: audio_cursor,
        })
    }

    /// 已识别轨的元信息（H264 avcC / AAC ASC；供序列头构造）
    pub(crate) fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    /// 收下一包（双轨按毫秒时间戳合流；同毫秒视频先行）。两侧样本
    /// 耗尽返回 None。
    pub(crate) fn next_packet(&mut self) -> Option<MediaPacket> {
        // 惰性填充两侧 peek 缓存（字段不相交，双可变借用合法）
        if let Some(cur) = self.video.as_mut() {
            if cur.peeked.is_none() {
                cur.peeked = read_next_sample(&mut self.reader, cur);
            }
        }
        if let Some(cur) = self.audio.as_mut() {
            if cur.peeked.is_none() {
                cur.peeked = read_next_sample(&mut self.reader, cur);
            }
        }
        let video_ts = self
            .video
            .as_ref()
            .and_then(|c| c.peeked.as_ref())
            .map(|p| p.timestamp_ms);
        let audio_ts = self
            .audio
            .as_ref()
            .and_then(|c| c.peeked.as_ref())
            .map(|p| p.timestamp_ms);
        let take_video = match (video_ts, audio_ts) {
            (Some(v), Some(a)) => v <= a,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return None,
        };
        let cursor = if take_video {
            self.video.as_mut().unwrap()
        } else {
            self.audio.as_mut().unwrap()
        };
        cursor.peeked.take()
    }
}

/// 读游标下一样本并转为 [`MediaPacket`]（耗尽返回 None；单样本读取
/// 失败按耗尽截断——转推对尾部残缺宽容，与 send_media 的「尾部不完整
/// tag 丢弃」同口径）
fn read_next_sample(
    reader: &mut mp4::Mp4Reader<Cursor<Vec<u8>>>,
    cursor: &mut TrackCursor,
) -> Option<MediaPacket> {
    loop {
        if cursor.next_sample > cursor.sample_count {
            return None;
        }
        let sample = reader.read_sample(cursor.mp4_track_id, cursor.next_sample).ok()??;
        cursor.next_sample += 1;
        let timestamp_ms = sample.start_time * 1000 / u64::from(cursor.timescale);
        let packet = if cursor.video {
            // 视频样本 = avcC 长度前缀 NAL → Annex B（起始码归一 4 字节）
            MediaPacket {
                track_id: cursor.hub_track_id,
                timestamp_ms,
                keyframe: sample.is_sync,
                payload: length_prefixed_to_annex_b(&sample.bytes),
            }
        } else {
            // 音频样本 = AAC 裸帧原样
            MediaPacket {
                track_id: cursor.hub_track_id,
                timestamp_ms,
                keyframe: false,
                payload: sample.bytes.to_vec(),
            }
        };
        // 空载荷样本（异常 mdat 条目）跳过继续读
        if packet.payload.is_empty() {
            continue;
        }
        return Some(packet);
    }
}

/// 由 AOT / 采样率表下标 / 通道数构造 ASC（AudioSpecificConfig 2 字节
/// 形态；与 fmp4::parse_asc 的解析互逆）
fn build_asc(aot: u8, freq_index: u8, channels: u8) -> Vec<u8> {
    vec![
        (aot << 3) | (freq_index >> 1),
        ((freq_index & 1) << 7) | (channels << 3),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常见 baseline 档 SPS/PPS（与 flv/rtmp 测试样例同源）
    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    /// 构造 MP4 字节（mp4 crate Mp4Writer）：视频轨 + 音频轨，timescale
    /// 恒 1000（时间戳毫秒直通）。返回（字节, 视频帧数, 视频帧间隔毫秒,
    /// 音频帧数, 音频帧间隔毫秒）。
    pub(super) fn fixture_bytes(
        video_frames: usize,
        video_step_ms: u64,
        audio_frames: usize,
        audio_step_ms: u64,
    ) -> Vec<u8> {
        use crate::media::packet::annex_b_to_length_prefixed;
        let brand: mp4::FourCC = "isom".parse().expect("fourcc");
        let config = mp4::Mp4Config {
            major_brand: brand,
            minor_version: 512,
            compatible_brands: vec![brand],
            timescale: 1000,
        };
        let mut writer = mp4::Mp4Writer::write_start(Cursor::new(Vec::new()), &config)
            .expect("writer start");
        if video_frames > 0 {
            writer
                .add_track(&mp4::TrackConfig {
                    track_type: mp4::TrackType::Video,
                    timescale: 1000,
                    language: "und".to_string(),
                    media_conf: mp4::MediaConfig::AvcConfig(mp4::AvcConfig {
                        width: 0,
                        height: 0,
                        seq_param_set: SPS.to_vec(),
                        pic_param_set: PPS.to_vec(),
                    }),
                })
                .expect("add video track");
        }
        if audio_frames > 0 {
            writer
                .add_track(&mp4::TrackConfig {
                    track_type: mp4::TrackType::Audio,
                    timescale: 1000,
                    language: "und".to_string(),
                    media_conf: mp4::MediaConfig::AacConfig(mp4::AacConfig {
                        bitrate: 0,
                        profile: mp4::AudioObjectType::AacLowComplexity,
                        freq_index: mp4::SampleFreqIndex::Freq44100,
                        chan_conf: mp4::ChannelConfig::Stereo,
                    }),
                })
                .expect("add audio track");
        }
        // 伪样本：Annex B 两 NAL（tag 字节区分帧序）→ 长度前缀形态入 mdat
        let vframe = |tag: u8| {
            let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01];
            v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
            annex_b_to_length_prefixed(&v)
        };
        for i in 0..video_frames as u64 {
            writer
                .write_sample(
                    1,
                    &mp4::Mp4Sample {
                        start_time: i * video_step_ms,
                        duration: video_step_ms as u32,
                        rendering_offset: 0,
                        is_sync: i % 5 == 0,
                        bytes: vframe(i as u8 + 1).into(),
                    },
                )
                .expect("write video sample");
        }
        for i in 0..audio_frames as u64 {
            writer
                .write_sample(
                    if video_frames > 0 { 2 } else { 1 },
                    &mp4::Mp4Sample {
                        start_time: i * audio_step_ms,
                        duration: audio_step_ms as u32,
                        rendering_offset: 0,
                        is_sync: false,
                        bytes: vec![0x21, i as u8 + 1, 0x33, 0x44].into(),
                    },
                )
                .expect("write audio sample");
        }
        writer.write_end().expect("write end");
        writer.into_writer().into_inner()
    }

    #[test]
    fn demux_tracks_and_interleave() {
        let bytes = fixture_bytes(10, 40, 20, 20);
        let mut source = Mp4Source::from_bytes(bytes).expect("demux");

        // 轨道：H264（avcC 与 build_avcc(SPS, PPS) 同构）+ AAC（ASC 0x1210）
        let tracks = source.tracks();
        assert_eq!(tracks.len(), 2);
        let video = &tracks[0];
        assert_eq!(video.codec, Codec::H264);
        assert_eq!(video.track_id, 1);
        assert_eq!(video.config, build_avcc(SPS, PPS));
        let audio = &tracks[1];
        assert_eq!(audio.codec, Codec::Aac);
        assert_eq!(audio.track_id, 2);
        assert_eq!(audio.config, vec![0x12, 0x10]);

        // 合流：同毫秒视频先行 → v0, a0, a20, v40, a40, a60, ...
        let mut video_ts = Vec::new();
        let mut audio_ts = Vec::new();
        let mut order = Vec::new();
        let mut last_video_ts = 0u64;
        while let Some(packet) = source.next_packet() {
            let is_video = packet.track_id == 1;
            if is_video {
                assert!(packet.keyframe == (video_ts.len() % 5 == 0), "keyframe 位");
                assert!(packet.timestamp_ms >= last_video_ts, "视频时间戳单调");
                last_video_ts = packet.timestamp_ms;
                video_ts.push(packet.timestamp_ms);
                // Annex B 形态：4 字节起始码起头
                assert_eq!(&packet.payload[..4], &[0, 0, 0, 1]);
            } else {
                assert!(!packet.keyframe);
                audio_ts.push(packet.timestamp_ms);
            }
            order.push(packet.track_id);
        }
        assert_eq!(video_ts.len(), 10);
        assert_eq!(audio_ts.len(), 20);
        assert_eq!(video_ts[0], 0);
        assert_eq!(*video_ts.last().unwrap(), 360);
        assert_eq!(audio_ts[0], 0);
        assert_eq!(*audio_ts.last().unwrap(), 380);
        // 逐毫秒检查交错序：同毫秒视频在前
        let mut vi = 0;
        let mut ai = 0;
        for ts in (0..=380u64).step_by(20) {
            if ts % 40 == 0 && vi < 10 {
                assert_eq!(order[vi + ai], 1, "ts {ts} 视频先行");
                vi += 1;
            }
            if ai < 20 {
                assert_eq!(order[vi + ai], 2, "ts {ts} 音频随行");
                ai += 1;
            }
        }
    }

    #[test]
    fn demux_video_only_and_audio_only() {
        // 仅视频
        let bytes = fixture_bytes(3, 100, 0, 0);
        let mut source = Mp4Source::from_bytes(bytes).expect("video only");
        assert_eq!(source.tracks().len(), 1);
        let mut count = 0;
        while source.next_packet().is_some() {
            count += 1;
        }
        assert_eq!(count, 3);

        // 仅音频
        let bytes = fixture_bytes(0, 0, 4, 20);
        let mut source = Mp4Source::from_bytes(bytes).expect("audio only");
        assert_eq!(source.tracks().len(), 1);
        assert_eq!(source.tracks()[0].codec, Codec::Aac);
        let mut count = 0;
        while source.next_packet().is_some() {
            count += 1;
        }
        assert_eq!(count, 4);
    }

    #[test]
    fn demux_rejects_unsupported_input() {
        // Mp4Source 无 Debug 实现（expect_err 需 T: Debug），用 match 取 Err
        let err = match Mp4Source::from_bytes(b"not an mp4 file at all".to_vec()) {
            Ok(_) => panic!("garbage must fail"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("mp4"), "错误须带 mp4 前缀，got {err}");
    }

    /// peek 缓存与合流次序的时间戳单调性（含视频/音频单独耗尽分支）
    #[test]
    fn demux_merge_timestamps_monotonic() {
        // 视频 40ms 步进 ×5，音频 13ms 步进 ×12：交错无同毫秒对齐
        let bytes = fixture_bytes(5, 40, 12, 13);
        let mut source = Mp4Source::from_bytes(bytes).expect("demux");
        let mut last = 0u64;
        let mut total = 0;
        while let Some(packet) = source.next_packet() {
            assert!(packet.timestamp_ms >= last, "合流时间戳须单调，got {packet:?}");
            last = packet.timestamp_ms;
            total += 1;
        }
        assert_eq!(total, 17);
    }
}
