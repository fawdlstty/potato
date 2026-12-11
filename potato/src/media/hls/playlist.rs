//! HLS playlist 生成：手拼媒体播放列表文本（拍板④——m3u8-rs 只管解析，
//! 服务端生成不经过它）。
//!
//! 形态口径：
//! - `#EXT-X-VERSION:7`（fMP4 要求）+ `EXT-X-MAP:URI="init.mp4"`；TS
//!   容器分支：`#EXT-X-VERSION:3`、段名 `seg{N}.ts`、无 EXT-X-MAP（无
//!   init 段；LL-HLS 在 TS 容器下不存在，构造期已拦）；
//! - TARGETDURATION 全历史最大向上取整、单调不减；MEDIA-SEQUENCE = 窗口
//!   淘汰累计数；淘汰带 DISCONTINUITY 的段时把该边界折进
//!   DISCONTINUITY-SEQUENCE；
//! - LL-HLS 开启时额外输出 PART-INF / SERVER-CONTROL
//!   （CAN-BLOCK-RELOAD / HOLD-BACK=3×TD / PART-HOLD-BACK=2×partTD），
//!   开放段的已闭合 part 以 EXT-X-PART 列出，并挂
//!   EXT-X-PRELOAD-HINT 指向进行中的下一 part；
//! - key_uri 配置时逐段输出 `EXT-X-KEY:METHOD=AES-128`（HLS spec 里 KEY
//!   对后续段持续生效，但 m3u8-rs 解析按每个 URI 重置 key 状态，逐段
//!   重复是两端兼容的安全形态）。

use super::HlsContainer;

/// playlist 类型（`EXT-X-PLAYLIST-TYPE`）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistType {
    /// VOD（点播，列表冻结）
    Vod,
    /// EVENT（事件流，只追加不淘汰）
    Event,
}

impl PlaylistType {
    /// 标签值
    pub fn as_str(self) -> &'static str {
        match self {
            PlaylistType::Vod => "VOD",
            PlaylistType::Event => "EVENT",
        }
    }
}

/// 已闭合段的渲染信息
#[derive(Clone, Debug)]
pub struct RenderSegment {
    /// 段号（全局单调，MEDIA-SEQUENCE 语义）
    pub number: u64,
    /// 时长（秒）
    pub duration_secs: f64,
    /// 段前是否挂 DISCONTINUITY
    pub discontinuity: bool,
}

/// 已闭合 part 的渲染信息
#[derive(Clone, Debug)]
pub struct RenderPart {
    /// 所属段号
    pub number: u64,
    /// 段内 part 下标
    pub index: u64,
    /// 时长（秒）
    pub duration_secs: f64,
    /// 首样本为关键帧（INDEPENDENT=YES）
    pub independent: bool,
}

/// 开放（未闭合）段的渲染信息
#[derive(Clone, Debug)]
pub struct RenderOpen {
    /// 段号
    pub number: u64,
    /// 已闭合 part（段内下标序）
    pub parts: Vec<RenderPart>,
}

/// playlist 渲染快照（无锁读出的完整状态切片）
#[derive(Clone, Debug)]
pub struct PlaylistSnapshot {
    /// 段容器（playlist 版本号 / 段名 / EXT-X-MAP 有无随它分派）
    pub container: HlsContainer,
    /// TARGETDURATION（全历史最大向上取整）
    pub target_duration: u64,
    /// MEDIA-SEQUENCE（窗口淘汰累计数）
    pub media_sequence: u64,
    /// DISCONTINUITY-SEQUENCE（淘汰折入的边界数）
    pub discontinuity_sequence: u64,
    /// 是否已终结（ENDLIST）
    pub endlist: bool,
    /// EXT-X-PLAYLIST-TYPE
    pub playlist_type: Option<PlaylistType>,
    /// AES-128 key URI（EXT-X-KEY 挂钩位）
    pub key_uri: Option<String>,
    /// LL-HLS 开关
    pub llhls: bool,
    /// PART-TARGET（秒）
    pub part_target_secs: f64,
    /// HOLD-BACK（秒，3×TD）
    pub hold_back_secs: f64,
    /// PART-HOLD-BACK（秒，2×partTD）
    pub part_hold_back_secs: f64,
    /// 已闭合段（窗口内，旧→新）
    pub segments: Vec<RenderSegment>,
    /// 开放段（LL-HLS 才渲染）
    pub open: Option<RenderOpen>,
}

/// 段 URI（相对形态；容器决定扩展名：fMP4 `seg{N}.m4s` / TS `seg{N}.ts`）
pub fn segment_uri(number: u64, container: HlsContainer) -> String {
    match container {
        HlsContainer::Fmp4 => format!("seg{number}.m4s"),
        HlsContainer::Ts => format!("seg{number}.ts"),
    }
}

/// part URI（相对形态）
pub fn part_uri(number: u64, index: u64) -> String {
    format!("part{number}.{index}.m4s")
}

/// 秒值三进制定点格式（1.000 / 0.500）
fn fmt_secs(value: f64) -> String {
    format!("{:.3}", value)
}

/// 渲染 playlist 文本（纯函数，快照进文本出）
pub fn render(snap: &PlaylistSnapshot) -> String {
    let mut out = String::with_capacity(512 + snap.segments.len() * 48);
    out.push_str("#EXTM3U\n");
    // 版本：fMP4 = 7（EXT-X-MAP 要求）；TS = 3（MPEG-TS 段无 init/MAP）
    out.push_str(&format!(
        "#EXT-X-VERSION:{}\n",
        match snap.container {
            HlsContainer::Fmp4 => 7,
            HlsContainer::Ts => 3,
        }
    ));
    out.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", snap.target_duration));
    // LL-HLS 仅 fMP4（TS 容器构造期已拦，此处防御性分派）
    let llhls = snap.llhls && snap.container == HlsContainer::Fmp4;
    if llhls {
        out.push_str(&format!(
            "#EXT-X-PART-INF:PART-TARGET={}\n",
            fmt_secs(snap.part_target_secs)
        ));
        out.push_str(&format!(
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,HOLD-BACK={},PART-HOLD-BACK={}\n",
            fmt_secs(snap.hold_back_secs),
            fmt_secs(snap.part_hold_back_secs)
        ));
    }
    out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", snap.media_sequence));
    if snap.discontinuity_sequence > 0 {
        out.push_str(&format!(
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            snap.discontinuity_sequence
        ));
    }
    if let Some(pt) = snap.playlist_type {
        out.push_str(&format!("#EXT-X-PLAYLIST-TYPE:{}\n", pt.as_str()));
    }
    if snap.container == HlsContainer::Fmp4 {
        out.push_str("#EXT-X-MAP:URI=\"init.mp4\"\n");
    }

    let key_line = snap
        .key_uri
        .as_ref()
        .map(|uri| format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{uri}\"\n"));

    for seg in &snap.segments {
        if let Some(key) = &key_line {
            out.push_str(key);
        }
        if seg.discontinuity {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        out.push_str(&format!("#EXTINF:{},\n", fmt_secs(seg.duration_secs)));
        out.push_str(&segment_uri(seg.number, snap.container));
        out.push('\n');
    }

    // 开放段：LL-HLS 才渲染（已闭合 part + PRELOAD-HINT 指向进行中 part）
    if let (Some(open), true) = (&snap.open, llhls) {
        if let Some(key) = &key_line {
            out.push_str(key);
        }
        for part in &open.parts {
            let independent = if part.independent { "YES" } else { "NO" };
            out.push_str(&format!(
                "#EXT-X-PART:DURATION={},URI=\"{}\",INDEPENDENT={}\n",
                fmt_secs(part.duration_secs),
                part_uri(part.number, part.index),
                independent
            ));
        }
        let next_index = open.parts.last().map(|p| p.index + 1).unwrap_or(0);
        out.push_str(&format!(
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"{}\"\n",
            part_uri(open.number, next_index)
        ));
    }

    if snap.endlist {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    out
}

// ============================================================
// 单测：m3u8-rs 解析合规 + 行形态
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;

    /// 基础快照（两闭合段，无 LL-HLS）
    fn basic_snapshot() -> PlaylistSnapshot {
        PlaylistSnapshot {
            container: HlsContainer::Fmp4,
            target_duration: 6,
            media_sequence: 0,
            discontinuity_sequence: 0,
            endlist: false,
            playlist_type: None,
            key_uri: None,
            llhls: false,
            part_target_secs: 0.0,
            hold_back_secs: 0.0,
            part_hold_back_secs: 0.0,
            segments: vec![
                RenderSegment {
                    number: 0,
                    duration_secs: 6.0,
                    discontinuity: false,
                },
                RenderSegment {
                    number: 1,
                    duration_secs: 5.5,
                    discontinuity: false,
                },
            ],
            open: None,
        }
    }

    /// m3u8-rs 解析并要求为 media playlist（测试辅助）
    fn parse_media(text: &str) -> m3u8_rs::MediaPlaylist {
        match m3u8_rs::parse_playlist_res(text.as_bytes()).expect("m3u8-rs must parse") {
            m3u8_rs::Playlist::MediaPlaylist(m) => m,
            m3u8_rs::Playlist::MasterPlaylist(_) => panic!("media playlist expected"),
        }
    }

    #[test]
    fn basic_playlist_parses() {
        let text = render(&basic_snapshot());
        assert!(text.starts_with("#EXTM3U\n"));
        assert!(text.contains("#EXT-X-VERSION:7\n"));
        assert!(text.contains("#EXT-X-TARGETDURATION:6\n"));
        assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
        assert!(text.contains("#EXT-X-MAP:URI=\"init.mp4\"\n"));
        assert!(text.contains("#EXTINF:6.000,\nseg0.m4s\n"));
        assert!(text.contains("#EXTINF:5.500,\nseg1.m4s\n"));
        assert!(text.contains("#EXT-X-VERSION:7"));
        assert!(!text.contains("ENDLIST"));

        // m3u8-rs 解析合规断言
        let media = parse_media(&text);
        assert_eq!(media.version, Some(7));
        assert_eq!(media.target_duration, 6);
        assert_eq!(media.media_sequence, 0);
        assert!(!media.end_list);
        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].uri, "seg0.m4s");
        assert!((media.segments[0].duration - 6.0).abs() < 1e-4);
        assert_eq!(media.segments[1].uri, "seg1.m4s");
        assert!((media.segments[1].duration - 5.5).abs() < 1e-4);
        // EXT-X-MAP 落在首段 map 字段（m3u8-rs 每段 URI 后重置 map 状态，
        // 后续段按 spec 语义继承 EXT-X-MAP）
        assert!(media.segments[0].map.is_some());
        assert!(!media.segments[0].discontinuity);
    }

    #[test]
    fn endlist_and_sequence_headers() {
        let mut snap = basic_snapshot();
        snap.endlist = true;
        snap.media_sequence = 12;
        snap.discontinuity_sequence = 2;
        let text = render(&snap);
        assert!(text.contains("#EXT-X-ENDLIST\n"));
        assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:12\n"));
        assert!(text.contains("#EXT-X-DISCONTINUITY-SEQUENCE:2\n"));
        let media = parse_media(&text);
        assert!(media.end_list);
        assert_eq!(media.media_sequence, 12);
        assert_eq!(media.discontinuity_sequence, 2);
    }

    #[test]
    fn discontinuity_position() {
        let mut snap = basic_snapshot();
        snap.segments[1].discontinuity = true;
        let text = render(&snap);
        // DISCONTINUITY 紧贴第二段 EXTINF 之前
        let needle = "#EXT-X-DISCONTINUITY\n#EXTINF:5.500,\nseg1.m4s\n";
        assert!(text.contains(needle), "discontinuity before seg1");
        let media = parse_media(&text);
        assert!(!media.segments[0].discontinuity);
        assert!(media.segments[1].discontinuity);
    }

    #[test]
    fn playlist_type_and_key_uri() {
        let mut snap = basic_snapshot();
        snap.playlist_type = Some(PlaylistType::Event);
        snap.key_uri = Some("keys/stream.key".to_string());
        let text = render(&snap);
        assert!(text.contains("#EXT-X-PLAYLIST-TYPE:EVENT\n"));
        // KEY 行逐段重复（m3u8-rs 按 URI 重置 key 状态）
        let count = text.matches("#EXT-X-KEY:METHOD=AES-128,URI=\"keys/stream.key\"\n").count();
        assert_eq!(count, 2, "key line repeats per segment");
        let media = parse_media(&text);
        assert_eq!(media.playlist_type, Some(m3u8_rs::MediaPlaylistType::Event));
        for seg in &media.segments {
            let key = seg.key.as_ref().expect("segment key");
            assert_eq!(key.method, m3u8_rs::KeyMethod::AES128);
            assert_eq!(key.uri, Some("keys/stream.key".to_string()));
        }
    }

    #[test]
    fn llhls_playlist_shape() {
        let mut snap = basic_snapshot();
        snap.llhls = true;
        snap.part_target_secs = 1.0;
        snap.hold_back_secs = 18.0;
        snap.part_hold_back_secs = 2.0;
        snap.open = Some(RenderOpen {
            number: 2,
            parts: vec![
                RenderPart {
                    number: 2,
                    index: 0,
                    duration_secs: 1.0,
                    independent: true,
                },
                RenderPart {
                    number: 2,
                    index: 1,
                    duration_secs: 0.6,
                    independent: false,
                },
            ],
        });
        let text = render(&snap);
        assert!(text.contains("#EXT-X-PART-INF:PART-TARGET=1.000\n"));
        assert!(text.contains(
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,HOLD-BACK=18.000,PART-HOLD-BACK=2.000\n"
        ));
        assert!(text.contains("#EXT-X-PART:DURATION=1.000,URI=\"part2.0.m4s\",INDEPENDENT=YES\n"));
        assert!(text.contains("#EXT-X-PART:DURATION=0.600,URI=\"part2.1.m4s\",INDEPENDENT=NO\n"));
        // PRELOAD-HINT 指向进行中的下一个 part
        assert!(text.contains("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part2.2.m4s\"\n"));
        // 开放段无 EXTINF（闭合才有时长语义）
        assert!(!text.contains("seg2.m4s"));
        // 无 ENDLIST
        assert!(!text.contains("ENDLIST"));

        // m3u8-rs：LL-HLS 扩展标签落 unknown_tags 但整体解析不失败
        let media = parse_media(&text);
        assert_eq!(media.segments.len(), 2);
        // 开放段 part / PRELOAD-HINT 落最后一个闭合段的 unknown_tags？——
        // m3u8-rs 把段间未知标签挂到"下一个段"上，段后的挂
        // playlist 末段 unknown_tags 或丢失；这里只断言解析整体成立且
        // PART 标签被感知（unknown_tags 或 playlist 级）。
        let all_unknown: Vec<String> = media
            .segments
            .iter()
            .flat_map(|s| s.unknown_tags.iter().map(|t| t.to_string()))
            .collect();
        let joined = all_unknown.join("\n");
        assert!(joined.contains("EXT-X-PART"), "part tag visible to parser");
    }

    #[test]
    fn uri_helpers() {
        assert_eq!(segment_uri(12, HlsContainer::Fmp4), "seg12.m4s");
        assert_eq!(segment_uri(12, HlsContainer::Ts), "seg12.ts");
        assert_eq!(part_uri(3, 2), "part3.2.m4s");
    }

    /// TS 容器快照（两闭合段）
    fn ts_snapshot() -> PlaylistSnapshot {
        PlaylistSnapshot {
            container: HlsContainer::Ts,
            ..basic_snapshot()
        }
    }

    #[test]
    fn ts_container_playlist_shape() {
        let text = render(&ts_snapshot());
        assert!(text.contains("#EXT-X-VERSION:3\n"));
        assert!(!text.contains("EXT-X-MAP"), "ts has no init segment");
        assert!(text.contains("#EXTINF:6.000,\nseg0.ts\n"));
        assert!(text.contains("#EXTINF:5.500,\nseg1.ts\n"));
        // m3u8-rs 解析合规
        let media = parse_media(&text);
        assert_eq!(media.version, Some(3));
        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].uri, "seg0.ts");
        assert!(media.segments[0].map.is_none());
    }
}
