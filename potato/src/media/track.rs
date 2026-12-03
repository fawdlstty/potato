//! 流的轨道表：发布侧注册、订阅侧只读。

use super::packet::{CodecConfig, TrackInfo, TrackKind};

/// 流的轨道表（发布侧注册，订阅侧只读）
///
/// 同 (kind, codec) 重复注册 = 替换 config 并返回原 track_id（发布者
/// 重连 / 轨道协商更新场景）。
#[derive(Clone, Debug, Default)]
pub struct TrackTable {
    tracks: Vec<TrackInfo>,
}

impl TrackTable {
    /// 注册轨道：新 (kind, codec) 分配新 track_id；已存在则替换 config
    /// 返回原 track_id
    pub fn register(&mut self, config: &CodecConfig) -> u32 {
        if let Some(existing) = self
            .tracks
            .iter_mut()
            .find(|t| t.kind == config.kind && t.codec == config.codec)
        {
            existing.config = config.config.clone();
            return existing.track_id;
        }
        // track_id 单调递增：取现有最大值 +1（表不会被清空，重连复用 entry）
        let next_id = self
            .tracks
            .iter()
            .map(|t| t.track_id)
            .max()
            .map_or(1, |max| max + 1);
        self.tracks.push(TrackInfo {
            track_id: next_id,
            kind: config.kind,
            codec: config.codec,
            config: config.config.clone(),
        });
        next_id
    }

    /// 按 track_id 查轨道
    pub fn get(&self, track_id: u32) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.track_id == track_id)
    }

    /// 全部轨道（订阅者可见快照的来源）
    pub fn all(&self) -> &[TrackInfo] {
        &self.tracks
    }

    /// 首个视频轨
    pub fn video(&self) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.kind == TrackKind::Video)
    }

    /// 首个音频轨
    pub fn audio(&self) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.kind == TrackKind::Audio)
    }

    /// 拆 "app/stream" 流路径：去首尾 '/'，必须恰含 ≥1 个 '/' 且段非空。
    ///
    /// 多段路径（"a/b/c"）按第一个 '/' 拆：app = "a"，stream = "b/c"。
    /// 失败返回原因（空串 / 无分隔符 / 段为空）。
    pub fn split_stream_path(path: &str) -> Result<(String, String), String> {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Err(format!("empty stream path: {path:?}"));
        }
        let segments: Vec<&str> = trimmed.split('/').collect();
        if segments.len() < 2 {
            return Err(format!(
                "stream path must be \"app/stream\": {path:?} has no '/'"
            ));
        }
        if segments.iter().any(|s| s.is_empty()) {
            return Err(format!("stream path has empty segment: {path:?}"));
        }
        let Some((app, rest)) = segments.split_first() else {
            return Err(format!("stream path must be \"app/stream\": {path:?}"));
        };
        Ok((app.to_string(), rest.join("/")))
    }
}

#[cfg(test)]
mod tests {
    use crate::media::packet::Codec;
    use super::*;

    #[test]
    fn register_replaces_same_kind_codec() {
        let mut table = TrackTable::default();
        let v1 = table.register(&CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: vec![1, 2, 3],
        });
        let a = table.register(&CodecConfig {
            kind: TrackKind::Audio,
            codec: Codec::Aac,
            config: vec![4],
        });
        // 同 (kind, codec) 重注册：替换 config，返回原 id
        let v2 = table.register(&CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: vec![9, 9],
        });
        assert_eq!(v1, v2);
        // 不同 codec 分配新 id
        let v3 = table.register(&CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::H265,
            config: vec![7],
        });
        assert_ne!(v1, v3);
        assert_eq!(table.all().len(), 3);
        // config 已被替换
        assert_eq!(table.get(v1).unwrap().config, vec![9, 9]);
        assert_eq!(table.get(a).unwrap().config, vec![4]);
        assert_eq!(table.video().unwrap().track_id, v1);
        assert_eq!(table.audio().unwrap().track_id, a);
        assert!(table.get(999).is_none());
    }

    #[test]
    fn split_stream_path_boundaries() {
        assert_eq!(
            TrackTable::split_stream_path("live/test").unwrap(),
            ("live".to_string(), "test".to_string())
        );
        // 首尾 '/' 被去除
        assert_eq!(
            TrackTable::split_stream_path("/live/test/").unwrap(),
            ("live".to_string(), "test".to_string())
        );
        // 多段：第一段为 app，其余为 stream
        assert_eq!(
            TrackTable::split_stream_path("a/b/c").unwrap(),
            ("a".to_string(), "b/c".to_string())
        );
        // 空串 / 无 '/' / 段空
        assert!(TrackTable::split_stream_path("").is_err());
        assert!(TrackTable::split_stream_path("///").is_err());
        assert!(TrackTable::split_stream_path("nostream").is_err());
        assert!(TrackTable::split_stream_path("live/").is_err());
        assert!(TrackTable::split_stream_path("/live").is_err());
        assert!(TrackTable::split_stream_path("a//b").is_err());
    }
}
