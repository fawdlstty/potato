//! HLS 切片器：[`MediaPacket`] 流 → fMP4 媒体段（+ LL-HLS part）。
//!
//! 切片规则：
//! - 有视频轨：视频关键帧触发切段，且段时长 ≥ `fragment_secs`；
//!   无视频轨：任意包按时间切（段时长 ≥ `fragment_secs`）；
//! - TARGETDURATION = 全历史最大段时长向上取整，单调不减；超长段
//!   （时长 > 3×TD 前值且 > 10s）整段丢弃（首段无 TD 前值，规则不
//!   生效，防长 GOP 首段把列表切空）；
//! - codec/config 变化或时间戳回跳 > 500ms → 下一段（即变化后开启的
//!   段）挂 EXT-X-DISCONTINUITY；
//! - 窗口按 `window_secs` 淘汰（至少保留 1 段），MEDIA-SEQUENCE = 淘汰
//!   累计数；淘汰带 DISCONTINUITY 的段时把该边界折入
//!   DISCONTINUITY-SEQUENCE；
//! - `finish()` 冲刷开放段并置 ENDLIST。
//!
//! 段内样本 duration/size/flags 全部显式写 trun（见 [`super::super::fmp4`]）；
//! TS 容器（[`HlsContainer::Ts`]）段累计器为 MPEG-TS 打包器（见 [`ts`]），
//! 切段/窗口/TD/discontinuity 规则与 fMP4 完全一致（LL-HLS 仅 fMP4，
//! TS 下构造期强制关闭）。

use std::collections::{BTreeMap, VecDeque};

use super::llhls::{ClosedPart, PartPlanner, WindowSnapshot};
use super::playlist::{
    PlaylistType, RenderOpen, RenderPart, RenderSegment, PlaylistSnapshot,
};
use super::ts;
use super::{HlsConfig, HlsContainer};
use crate::media::fmp4::FragmentBuilder;
use crate::media::packet::{MediaPacket, TrackInfo, TrackKind};

/// 时间戳回跳判定阈值（毫秒）
const TS_REGRESSION_MS: u64 = 500;
/// 超长段判定：时长下限（秒）
const OVERLONG_MIN_SECS: f64 = 10.0;

/// 已闭合段（窗口内保留）
#[derive(Clone, Debug)]
struct ClosedSegment {
    number: u64,
    duration_secs: f64,
    /// 段前挂 DISCONTINUITY
    discontinuity: bool,
    /// 段本体（fMP4：moof + mdat；TS：PAT/PMT + PES/TS 包序列）
    bytes: Vec<u8>,
}

/// 开放（未闭合）段
struct OpenSegment {
    number: u64,
    discontinuity: bool,
    /// 段首包 ts（毫秒）
    start_ts: u64,
    /// 段尾估算（末包 ts + 末包轨内 duration）
    end_estimate: u64,
    /// 段级累计器（容器分派）
    builder: SegmentSink,
    /// LL-HLS：已闭合 part（仅 fMP4）
    parts: Vec<ClosedPart>,
    /// LL-HLS：part 边界规划（仅 fMP4）
    part_planner: PartPlanner,
    /// LL-HLS：当前 part 的 fMP4 累计器（仅 fMP4）
    part_builder: FragmentBuilder,
    /// LL-HPS：当前 part 首样本是否关键帧（None = 尚无样本；仅 fMP4）
    part_first_keyframe: Option<bool>,
}

/// 段级样本累计器（容器分派：fMP4 fragment / MPEG-TS 打包）
enum SegmentSink {
    Fmp4(FragmentBuilder),
    Ts(ts::TsBuilder),
}

impl SegmentSink {
    fn push(&mut self, packet: &MediaPacket) {
        match self {
            SegmentSink::Fmp4(b) => b.push_sample(
                packet.track_id,
                packet.timestamp_ms,
                packet.keyframe,
                packet.payload.clone(),
            ),
            SegmentSink::Ts(b) => b.push_sample(packet),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            SegmentSink::Fmp4(b) => b.finish(),
            SegmentSink::Ts(b) => b.finish(),
        }
    }
}

/// HLS 切片器（非 Send 边界内的纯状态机；并发由 [`super::HlsStream`]
/// 的锁承担）
pub struct Segmenter {
    /// 段容器（fMP4 / TS）
    container: HlsContainer,
    /// 切段目标时长（毫秒）
    fragment_ms: u64,
    /// 滑动窗口时长（秒；0 = 不淘汰）
    window_secs: f64,
    /// LL-HLS 开关
    llhls: bool,
    /// EXT-X-PLAYLIST-TYPE
    playlist_type: Option<PlaylistType>,
    /// AES-128 key URI
    key_uri: Option<String>,
    /// PART-TARGET（秒）
    part_target_secs: f64,

    /// 轨道基线（codec/config 变化检测）
    tracks_baseline: Vec<TrackInfo>,
    /// 视频轨 id（无视频轨为 None）
    video_track_id: Option<u32>,
    /// 各轨最近样本 ts（毫秒；回跳检测与段间 duration 衔接）
    last_ts: BTreeMap<u32, u64>,
    /// 待挂 discontinuity（下一段生效）
    pending_disc: bool,

    /// TARGETDURATION（全历史最大，单调不减）
    td: u64,
    /// 窗口淘汰累计数（MEDIA-SEQUENCE）
    evicted: u64,
    /// 淘汰折入的 discontinuity 边界数（DISCONTINUITY-SEQUENCE）
    disc_seq: u64,
    /// 窗口内已闭合段（旧→新）
    segments: VecDeque<ClosedSegment>,
    /// 开放段
    open: Option<OpenSegment>,
    /// 下一段号（开放段在开启时即占用号）
    next_number: u64,
    /// 已终结（ENDLIST）
    ended: bool,
}

impl Segmenter {
    /// 构造：`tracks` 为订阅侧轨道表快照（attach 时固化；此后新增轨被
    /// 跳过，config 变化按不连续处理）
    pub fn new(config: &HlsConfig, tracks: &[TrackInfo]) -> Self {
        let fragment_ms = (config.fragment_secs.max(0.05) * 1000.0).round() as u64;
        let video_track_id = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .map(|t| t.track_id);
        // LL-HLS 仅 fMP4：Ts 组合在 #[http_live] 宏展开期已 compile_error!
        // 拦截；运行期对手工构造的配置此处 clamp（TS 段无 part 语义）
        let container = config.container;
        let llhls = config.llhls && container == HlsContainer::Fmp4;
        Self {
            container,
            fragment_ms,
            window_secs: config.window_secs,
            llhls,
            playlist_type: config.playlist_type,
            key_uri: config.key_uri.clone(),
            part_target_secs: config.part_target_secs,
            tracks_baseline: tracks.to_vec(),
            video_track_id,
            last_ts: BTreeMap::new(),
            pending_disc: false,
            td: 0,
            evicted: 0,
            disc_seq: 0,
            segments: VecDeque::new(),
            open: None,
            next_number: 0,
            ended: false,
        }
    }

    /// 喂一包（包轨未知 / 已终结时静默跳过；`tracks` 为订阅侧最新轨道
    /// 表快照，用于 codec/config 变化检测）
    pub fn feed(&mut self, tracks: &[TrackInfo], packet: &MediaPacket) {
        if self.ended {
            return;
        }
        // 轨道核对：未知轨（attach 后新增）跳过；config 变化 → 不连续
        let Some(track) = tracks.iter().find(|t| t.track_id == packet.track_id) else {
            return;
        };
        match self
            .tracks_baseline
            .iter_mut()
            .find(|b| b.track_id == packet.track_id)
        {
            Some(baseline) => {
                if baseline.codec != track.codec || baseline.config != track.config {
                    *baseline = track.clone();
                    self.pending_disc = true;
                }
            }
            None => return,
        }

        // 时间戳回跳（> 500ms）：关当前段 + 清时间轴 + 下一段不连续
        let regression = self
            .last_ts
            .get(&packet.track_id)
            .map(|last| last.saturating_sub(packet.timestamp_ms) > TS_REGRESSION_MS)
            .unwrap_or(false);
        if regression {
            if self.open.is_some() {
                // 时间轴已断：段时长按既有 end_estimate 收口（不外推）
                self.close_segment(None);
            }
            self.last_ts.clear();
            self.pending_disc = true;
        }

        // 开段 / 关段判定
        if self.open.is_none() {
            self.open_segment(packet.timestamp_ms);
        } else {
            let offset = packet
                .timestamp_ms
                .saturating_sub(self.open.as_ref().unwrap().start_ts);
            let cut = match self.video_track_id {
                // 视频轨在：关键帧切且段时长达标（触发关键帧归下一段）
                Some(video_id) => {
                    packet.track_id == video_id
                        && packet.keyframe
                        && offset >= self.fragment_ms
                }
                // 无视频轨：按时间切
                None => offset >= self.fragment_ms,
            };
            if cut {
                self.close_segment(Some(packet.timestamp_ms));
                self.open_segment(packet.timestamp_ms);
            }
        }

        let open = self.open.as_mut().expect("segment open after feed");
        // 轨内 delta（首样本 0）
        let delta = self
            .last_ts
            .get(&packet.track_id)
            .map(|last| packet.timestamp_ms.saturating_sub(*last))
            .unwrap_or(0);
        open.end_estimate = open.end_estimate.max(packet.timestamp_ms + delta);

        // LL-HLS：part 边界（时间边界切，不要求关键帧对齐）
        if self.llhls {
            let offset = packet.timestamp_ms.saturating_sub(open.start_ts);
            if open.part_first_keyframe.is_none() {
                open.part_first_keyframe = Some(packet.keyframe);
            }
            if open.part_planner.boundary_reached(offset) && !open.part_builder.is_empty() {
                let index = open.part_planner.close_part();
                // part 时长 = 边界点 - 该 part 起点（index×PART-TARGET）
                let duration_secs =
                    (offset.saturating_sub(index * open.part_planner.target_ms())) as f64 / 1000.0;
                let bytes = std::mem::replace(
                    &mut open.part_builder,
                    FragmentBuilder::new_with_sequence(open.number as u32),
                )
                .finish();
                open.parts.push(ClosedPart {
                    index,
                    duration_secs,
                    independent: open.part_first_keyframe.unwrap_or(false),
                    bytes,
                });
                open.part_first_keyframe = Some(packet.keyframe);
            }
            open.part_builder.push_sample(
                packet.track_id,
                packet.timestamp_ms,
                packet.keyframe,
                packet.payload.clone(),
            );
        }

        open.builder.push(packet);
        self.last_ts
            .insert(packet.track_id, packet.timestamp_ms);
    }

    /// 终结流：冲刷开放段（终段不做超长丢弃）+ ENDLIST
    pub fn finish(&mut self) {
        if self.open.is_some() {
            self.close_segment(None);
        }
        self.ended = true;
    }

    /// 开新段（占用段号；pending_disc 快照进段）
    fn open_segment(&mut self, start_ts: u64) {
        let number = self.next_number;
        self.next_number += 1;
        let disc = std::mem::take(&mut self.pending_disc);
        let builder = match self.container {
            // TS 打包器从轨道基线取参数集（avcC/ASC 解出缓存进 builder）
            HlsContainer::Ts => SegmentSink::Ts(ts::TsBuilder::new(&self.tracks_baseline)),
            HlsContainer::Fmp4 => {
                SegmentSink::Fmp4(FragmentBuilder::new_with_sequence(number as u32))
            }
        };
        self.open = Some(OpenSegment {
            number,
            discontinuity: disc,
            start_ts,
            end_estimate: start_ts,
            builder,
            parts: Vec::new(),
            part_planner: PartPlanner::new(self.part_target_secs),
            part_builder: FragmentBuilder::new_with_sequence(number as u32),
            part_first_keyframe: None,
        });
    }

    /// 关当前开放段：超长丢弃口径 + TD 单调推进 + 窗口淘汰。`final_flush`
    /// 的终段不丢弃（保证 ENDLIST 前有可播放尾段）。
    /// 关段（`boundary_hint_ms` = 触发切段的下一段起点 ts；关段时长以此
    /// 兜底——单样本段（如回跳后仅一个关键帧）end_estimate 停在段首，
    /// 用下一段起点才能算出真实覆盖时长。终段冲刷无后继 → None）
    fn close_segment(&mut self, boundary_hint_ms: Option<u64>) {
        let mut open = match self.open.take() {
            Some(open) => open,
            None => return,
        };
        let end_ms = match boundary_hint_ms {
            Some(b) => open.end_estimate.max(b),
            None => open.end_estimate,
        };
        // 冲刷进行中的 part
        if self.llhls && !open.part_builder.is_empty() {
            let index = open.part_planner.close_part();
            let part_offset = end_ms
                .saturating_sub(open.start_ts)
                .saturating_sub(index * open.part_planner.target_ms());
            let bytes = open.part_builder.finish();
            open.parts.push(ClosedPart {
                index,
                duration_secs: part_offset as f64 / 1000.0,
                independent: open.part_first_keyframe.unwrap_or(false),
                bytes,
            });
            open.part_first_keyframe = None;
        }

        let bytes = open.builder.finish();
        let duration_secs = end_ms.saturating_sub(open.start_ts) as f64 / 1000.0;
        let number = open.number;
        let disc = open.discontinuity;

        // 超长段丢弃：> 3×TD 前值 且 > 10s（终段豁免）
        if boundary_hint_ms.is_some()
            && self.td > 0
            && duration_secs > 3.0 * self.td as f64
            && duration_secs > OVERLONG_MIN_SECS
        {
            return;
        }
        // TD 单调不减（向上取整）
        let ceil_secs = duration_secs.ceil() as u64;
        self.td = self.td.max(ceil_secs);
        self.segments.push_back(ClosedSegment {
            number,
            duration_secs,
            discontinuity: disc,
            bytes,
        });
        self.evict_window();
    }

    /// 窗口淘汰：从最旧起丢，直至剩余总时长 ≤ window_secs（至少保留 1
    /// 段）。带 DISCONTINUITY 的段被淘汰时把边界折入 DISCONTINUITY-SEQUENCE。
    fn evict_window(&mut self) {
        if self.window_secs <= 0.0 {
            return;
        }
        loop {
            if self.segments.len() <= 1 {
                return;
            }
            let total: f64 = self.segments.iter().map(|s| s.duration_secs).sum();
            if total <= self.window_secs {
                return;
            }
            let first = self.segments.pop_front().expect("len checked");
            self.evicted += 1;
            if first.discontinuity {
                self.disc_seq += 1;
            }
        }
    }

    // ---------- 读侧 ----------

    /// TARGETDURATION
    pub fn target_duration(&self) -> u64 {
        self.td
    }

    /// 阻塞 reload 判定快照
    pub fn window_snapshot(&self) -> WindowSnapshot {
        let latest = self
            .open
            .as_ref()
            .map(|o| o.number)
            .or_else(|| self.segments.back().map(|s| s.number));
        WindowSnapshot {
            latest_segment: latest,
            open_number: self.open.as_ref().map(|o| o.number),
            open_parts_count: self
                .open
                .as_ref()
                .map(|o| o.parts.len() as u64)
                .unwrap_or(0),
            ended: self.ended,
        }
    }

    /// playlist 渲染快照（无 LL-HLS 时不渲染开放段）
    pub fn playlist_snapshot(&self) -> PlaylistSnapshot {
        PlaylistSnapshot {
            container: self.container,
            target_duration: self.td,
            media_sequence: self.evicted,
            discontinuity_sequence: self.disc_seq,
            endlist: self.ended,
            playlist_type: self.playlist_type,
            key_uri: self.key_uri.clone(),
            llhls: self.llhls,
            part_target_secs: self.part_target_secs,
            hold_back_secs: 3.0 * self.td as f64,
            part_hold_back_secs: 2.0 * self.part_target_secs,
            segments: self
                .segments
                .iter()
                .map(|s| RenderSegment {
                    number: s.number,
                    duration_secs: s.duration_secs,
                    discontinuity: s.discontinuity,
                })
                .collect(),
            open: if self.llhls {
                self.open.as_ref().map(|o| RenderOpen {
                    number: o.number,
                    parts: o
                        .parts
                        .iter()
                        .map(|p| RenderPart {
                            number: o.number,
                            index: p.index,
                            duration_secs: p.duration_secs,
                            independent: p.independent,
                        })
                        .collect(),
                })
            } else {
                None
            },
        }
    }

    /// 段本体（moof + mdat）
    pub fn segment_bytes(&self, number: u64) -> Option<Vec<u8>> {
        self.segments
            .iter()
            .find(|s| s.number == number)
            .map(|s| s.bytes.clone())
    }

    /// part 本体（仅开放段；段闭合即释放）
    pub fn part_bytes(&self, number: u64, index: u64) -> Option<Vec<u8>> {
        let open = self.open.as_ref()?;
        if open.number != number {
            return None;
        }
        open.parts
            .iter()
            .find(|p| p.index == index)
            .map(|p| p.bytes.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::packet::{build_avcc, Codec};

    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    fn video_track() -> TrackInfo {
        TrackInfo {
            track_id: 1,
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: build_avcc(SPS, PPS),
        }
    }

    fn vpkt(ts: u64, key: bool) -> MediaPacket {
        let mut payload = vec![0, 0, 0, 1, 0x65, 1, 2];
        payload.extend_from_slice(&[0, 0, 1, 0x41, 3, 4]);
        MediaPacket {
            track_id: 1,
            timestamp_ms: ts,
            keyframe: key,
            payload,
        }
    }

    fn tracks() -> Vec<TrackInfo> {
        vec![video_track()]
    }

    /// 推一个 GOP（关键帧 + 4 间帧，100ms 步进）
    fn push_gop(seg: &mut Segmenter, tracks: &[TrackInfo], start_ts: u64) {
        seg.feed(tracks, &vpkt(start_ts, true));
        for i in 1..5u64 {
            seg.feed(tracks, &vpkt(start_ts + i * 100, false));
        }
    }

    #[test]
    fn keyframe_cut_two_segments() {
        let t = tracks();
        // fragment_secs 缩到 0.5s：关键帧间隔 0.5s 即切
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 0.5,
                ..HlsConfig::default()
            },
            &t,
        );
        push_gop(&mut seg, &t, 0);
        assert!(seg.segment_bytes(0).is_none(), "first gop still open");
        push_gop(&mut seg, &t, 500);
        // 关键帧 500 触发切：seg0 ≈ 0.5s
        let s0 = seg.segment_bytes(0).expect("seg0 closed");
        assert_eq!(&s0[4..8], b"moof");
        // 开放段 1 未闭合
        assert!(seg.segment_bytes(1).is_none());
        // TD = ceil(0.5) = 1
        assert_eq!(seg.target_duration(), 1);
        seg.finish();
        // 终段冲刷
        let s1 = seg.segment_bytes(1).expect("seg1 flushed");
        assert_eq!(&s1[4..8], b"moof");
        let snap = seg.playlist_snapshot();
        assert!(snap.endlist);
        assert_eq!(snap.segments.len(), 2);
        assert_eq!(snap.segments[0].number, 0);
        assert_eq!(snap.segments[1].number, 1);
        assert_eq!(snap.media_sequence, 0);
    }

    #[test]
    fn ts_regression_inserts_discontinuity() {
        let cfg = HlsConfig {
            fragment_secs: 0.5,
            ..HlsConfig::default()
        };
        let mut seg = Segmenter::new(&cfg, &tracks());
        let t = tracks();
        push_gop(&mut seg, &t, 0);
        push_gop(&mut seg, &t, 500); // 闭合段 0（关键帧 500 正常切），末帧 ts 900
        // 回跳：下一 GOP 关键帧 ts 100（900 - 100 > 500ms）→ 回跳检测先行
        // 关段 1、清时间轴、段 2 挂 DISCONTINUITY
        seg.feed(&t, &vpkt(100, true));
        seg.feed(&t, &vpkt(200, false));
        seg.finish();
        let snap = seg.playlist_snapshot();
        assert_eq!(snap.segments.len(), 3);
        // 段 0/1 正常，段 2（回跳后开的段）挂 DISCONTINUITY
        assert!(!snap.segments[0].discontinuity);
        assert!(!snap.segments[1].discontinuity);
        assert!(snap.segments[2].discontinuity);
    }

    #[test]
    fn overlong_segment_discarded() {
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 0.3,
                window_secs: 60.0,
                ..HlsConfig::default()
            },
            &tracks(),
        );
        let t = tracks();
        push_gop(&mut seg, &t, 0); // 段 0 ≈ 0.5s → TD 1（开放中）
        assert!(seg.segment_bytes(0).is_none());
        push_gop(&mut seg, &t, 500); // 闭合段 0，开段 1
        assert!(seg.segment_bytes(0).is_some());
        // 超长段（段号 2）：单 GOP ≈25s（> 3×TD=3s 且 > 10s）→ 丢弃
        seg.feed(&t, &vpkt(1000, true)); // 闭合段 1，开段 2
        for i in 1..250u64 {
            seg.feed(&t, &vpkt(1000 + i * 100, false));
        }
        push_gop(&mut seg, &t, 26000); // 关键帧 26000 闭合段 2（超长丢弃），开段 3
        let snap = seg.playlist_snapshot();
        assert!(seg.segment_bytes(2).is_none(), "overlong discarded");
        assert!(seg.segment_bytes(3).is_none(), "seg3 open");
        assert_eq!(snap.segments.len(), 2, "seg0/seg1 retained, seg2 dropped");
        seg.finish();
        assert!(seg.segment_bytes(3).is_some(), "final segment flushed");
    }

    #[test]
    fn window_eviction_and_sequence() {
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 0.5,
                window_secs: 1.4,
                ..HlsConfig::default()
            },
            &tracks(),
        );
        let t = tracks();
        // 4 个 GOP（段各 ≈0.5s）：闭合 0/1/2，段 3 开放。窗口 1.4s →
        // 闭合累计 1.5s 超窗：淘汰段 0（剩 1.0 ≤ 1.4），MEDIA-SEQUENCE=1
        for g in 0..4u64 {
            push_gop(&mut seg, &t, g * 500);
        }
        let snap = seg.playlist_snapshot();
        assert_eq!(snap.segments.len(), 2, "window keeps a suffix");
        assert_eq!(snap.media_sequence, 1, "oldest evicted");
        // 段号连续：淘汰数 + 保留数 = 已闭合段数
        assert_eq!(snap.media_sequence + snap.segments.len() as u64, 3);
        // TD 单调：全历史最大
        assert_eq!(snap.target_duration, 1);
        // ENDLIST
        seg.finish();
        let snap = seg.playlist_snapshot();
        assert!(snap.endlist);
    }

    #[test]
    fn evicted_discontinuity_folds_into_sequence() {
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 0.5,
                window_secs: 0.6,
                ..HlsConfig::default()
            },
            &tracks(),
        );
        let t = tracks();
        push_gop(&mut seg, &t, 0);
        push_gop(&mut seg, &t, 500); // 闭合段 0（末帧 ts 900）
        // 回跳（900 - 200 > 500ms）→ 段 2 带 DISCONTINUITY
        seg.feed(&t, &vpkt(200, true));
        push_gop(&mut seg, &t, 700); // 闭合段 2，开段 3
        push_gop(&mut seg, &t, 1200); // 闭合段 3，开段 4
        // 窗口 0.6s：段 0/1/2 被挤掉，段 2 的 DISCONTINUITY 折入
        // DISCONTINUITY-SEQUENCE
        let snap = seg.playlist_snapshot();
        assert!(snap.discontinuity_sequence >= 1, "evicted disc folded");
        seg.finish();
    }

    #[test]
    fn config_change_inserts_discontinuity() {
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 0.5,
                ..HlsConfig::default()
            },
            &tracks(),
        );
        let mut t = tracks();
        push_gop(&mut seg, &t, 0);
        // config 变化（换 SPS）→ 下一段 DISCONTINUITY
        t[0].config = build_avcc(PPS, SPS);
        push_gop(&mut seg, &t, 500);
        seg.finish();
        let snap = seg.playlist_snapshot();
        assert!(snap.segments[1].discontinuity, "config change is a discontinuity");
        assert!(!snap.segments[0].discontinuity);
    }

    #[test]
    fn llhls_parts_cut_on_time_boundary() {
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 1.0,
                window_secs: 60.0,
                llhls: true,
                part_target_secs: 0.3,
                ..HlsConfig::default()
            },
            &tracks(),
        );
        let t = tracks();
        // 一段内推 1.0s（K P P P P P P P P P，100ms 步进）→ part 边界 0.3/0.6/0.9
        seg.feed(&t, &vpkt(0, true));
        for i in 1..10u64 {
            seg.feed(&t, &vpkt(i * 100, false));
        }
        // part 0（0-0.3s）、part 1（0.3-0.6）、part 2（0.6-0.9）已闭合
        let p0 = seg.part_bytes(0, 0).expect("part0");
        let p1 = seg.part_bytes(0, 1).expect("part1");
        let p2 = seg.part_bytes(0, 2).expect("part2");
        assert_eq!(&p0[4..8], b"moof");
        assert_eq!(&p1[4..8], b"moof");
        assert_eq!(&p2[4..8], b"moof");
        // 段未闭合：seg0 不可取，part 存在
        assert!(seg.segment_bytes(0).is_none());
        // 越界 part 不可取
        assert!(seg.part_bytes(0, 3).is_none());
        // 关键帧起头的 part INDEPENDENT=YES
        let snap = seg.playlist_snapshot();
        let open = snap.open.expect("open rendered in llhls");
        assert_eq!(open.number, 0);
        assert!(open.parts[0].independent);
        assert!(!open.parts[1].independent);
        // 段闭合后 part 释放
        seg.feed(&t, &vpkt(1000, true)); // 触发切
        assert!(seg.part_bytes(0, 0).is_none(), "parts released on close");
        assert!(seg.segment_bytes(0).is_some());
    }

    #[test]
    fn audio_only_time_cut() {
        let asc = vec![0x12, 0x10];
        let at = vec![TrackInfo {
            track_id: 2,
            kind: TrackKind::Audio,
            codec: Codec::Aac,
            config: asc,
        }];
        let mut seg = Segmenter::new(
            &HlsConfig {
                fragment_secs: 0.5,
                ..HlsConfig::default()
            },
            &at,
        );
        for i in 0..12u64 {
            seg.feed(
                &at,
                &MediaPacket {
                    track_id: 2,
                    timestamp_ms: i * 100,
                    keyframe: false,
                    payload: vec![0x21, 0x01],
                },
            );
        }
        // 无视频：时间切 → 段 0（0-0.5s）、段 1（0.5-1.0s）已闭合，段 2 开放
        assert!(seg.segment_bytes(0).is_some());
        assert!(seg.segment_bytes(1).is_some());
        assert!(seg.segment_bytes(2).is_none());
        seg.finish();
        assert!(seg.segment_bytes(2).is_some());
    }
}
