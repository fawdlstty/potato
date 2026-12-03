//! GOP 缓存：新订阅者从可解码起点（关键帧）出流的兜底缓冲。

use super::packet::MediaPacket;

/// GOP 缓存：缓存最近一个完整 GOP（自关键帧起、下一关键帧前止）。
///
/// 行为要点：
/// - 队列内可暂存多个 GOP（上限帧数触发时按整 GOP 淘汰最旧段，即找到
///   次旧关键帧位置整段丢弃），保证回放侧至少能拿到最近一个完整 GOP；
/// - 关键帧包 push 时先判是否淘汰再入队；
/// - 非关键帧在无任何关键帧时不得入队（缓存必须以关键帧开头）；
/// - `max_frames` 到上限但当前 GOP 还没收满（无次旧关键帧，典型为无
///   IDR 长流）时允许当前 GOP 继续增长，防丢可解码起点；整体超限即
///   淘汰最旧整 GOP 防 OOM。
pub struct GopCache {
    enabled: bool,
    max_frames: usize,
    frames: Vec<MediaPacket>,
}

impl GopCache {
    /// 构造：`enabled = false` 时 push 只回传关键帧判定、不缓存任何帧。
    /// `max_frames` 下限钳到 1，避免 0 上限退化成永远超限。
    pub fn new(enabled: bool, max_frames: usize) -> Self {
        Self {
            enabled,
            max_frames: max_frames.max(1),
            frames: Vec::new(),
        }
    }

    /// 入队一包。返回 true 表示该包开启了新 GOP（关键帧，与是否启用缓存
    /// 无关）。
    pub fn push(&mut self, packet: &MediaPacket) -> bool {
        if !self.enabled {
            return packet.keyframe;
        }
        if packet.keyframe {
            // 新关键帧开启新 GOP：先按上限整 GOP 淘汰最旧段，再入队
            self.evict_oldest_gops();
            self.frames.push(packet.clone());
            return true;
        }
        if self.frames.is_empty() {
            // 无任何关键帧：不缓存（缓存必须以关键帧开头）
            return false;
        }
        self.frames.push(packet.clone());
        if self.frames.len() > self.max_frames {
            // 非关键帧入队后超限：同样按整 GOP 淘汰最旧段（当前 GOP 不动）
            self.evict_oldest_gops();
        }
        false
    }

    /// 按 `max_frames` 整 GOP 淘汰最旧段：从队头找次旧关键帧位置，丢弃其
    /// 之前的全部（含最旧关键帧自身）。只剩一个 GOP（无次旧关键帧）时
    /// 不淘汰，允许当前 GOP 继续增长。
    fn evict_oldest_gops(&mut self) {
        while self.frames.len() > self.max_frames {
            // 相对 skip(1) 的偏移 + 1 = 次旧关键帧绝对下标；丢弃 [0, 次旧
            // 关键帧) 即最旧整 GOP，缓存仍以关键帧开头
            let Some(second_kf) = self
                .frames
                .iter()
                .skip(1)
                .position(|p| p.keyframe)
                .map(|rel| rel + 1)
            else {
                break;
            };
            self.frames.drain(..second_kf);
        }
    }

    /// 当前缓存内容（回放段，以关键帧开头）
    pub fn replay(&self) -> &[MediaPacket] {
        &self.frames
    }

    /// 清空缓存
    pub fn clear(&mut self) {
        self.frames.clear();
    }

    /// 缓存帧数
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// 缓存是否为空
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造测试包：`id` 编进 payload 便于断言；关键帧用 key=true
    fn pkt(id: u8, key: bool) -> MediaPacket {
        MediaPacket {
            track_id: 1,
            timestamp_ms: u64::from(id),
            keyframe: key,
            payload: vec![id],
        }
    }

    /// 取缓存内各包的 payload 首字节（测试指纹）
    fn ids(cache: &GopCache) -> Vec<u8> {
        cache.replay().iter().map(|p| p.payload[0]).collect()
    }

    #[test]
    fn normal_gop_roundtrip() {
        let mut cache = GopCache::new(true, 2500);
        // GOP1：K1 P2 P3 P4
        assert!(cache.push(&pkt(1, true)));
        assert!(!cache.push(&pkt(2, false)));
        assert!(!cache.push(&pkt(3, false)));
        assert!(!cache.push(&pkt(4, false)));
        assert_eq!(cache.len(), 4);
        assert_eq!(ids(&cache), vec![1, 2, 3, 4]);
        // 回放首包为关键帧
        assert!(cache.replay()[0].keyframe);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn no_keyframe_not_cached() {
        let mut cache = GopCache::new(true, 2500);
        // 无关键帧前的非关键帧不入队
        assert!(!cache.push(&pkt(1, false)));
        assert!(!cache.push(&pkt(2, false)));
        assert!(cache.is_empty());
        // 关键帧后恢复正常
        assert!(cache.push(&pkt(3, true)));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn oversize_evicts_whole_oldest_gop() {
        // 上限 6 帧：GOP1 = K1+P2..4（4 帧），GOP2 = K5+P6..8（4 帧）
        let mut cache = GopCache::new(true, 6);
        assert!(cache.push(&pkt(1, true)));
        assert!(!cache.push(&pkt(2, false)));
        assert!(!cache.push(&pkt(3, false)));
        assert!(!cache.push(&pkt(4, false)));
        // K5 关键帧入队（此时 4 帧未超限，不淘汰，多 GOP 暂存 → 5 帧）
        assert!(cache.push(&pkt(5, true)));
        assert!(!cache.push(&pkt(6, false)));
        assert!(!cache.push(&pkt(7, false)));
        // P8 入队后 8 帧 > 6：整 GOP 淘汰最旧段（GOP1 全部 4 帧）
        assert!(!cache.push(&pkt(8, false)));
        assert_eq!(ids(&cache), vec![5, 6, 7, 8]);
        // 缓存仍以关键帧开头
        assert!(cache.replay()[0].keyframe);
    }

    #[test]
    fn keyframe_only_stream_keeps_sequence() {
        // 连续关键帧（空 GOP）：关键帧路径 push 直接入队（单 GOP 段无
        // 次旧关键帧可淘汰），序列完整保留
        let mut cache = GopCache::new(true, 4);
        assert!(cache.push(&pkt(1, true)));
        assert!(cache.push(&pkt(2, true)));
        assert!(cache.push(&pkt(3, true)));
        assert_eq!(ids(&cache), vec![1, 2, 3]);
    }

    #[test]
    fn long_gop_grows_beyond_limit() {
        // 无 IDR 长流：单 GOP 超限允许继续增长（不丢关键帧起点）
        let mut cache = GopCache::new(true, 4);
        assert!(cache.push(&pkt(1, true)));
        for id in 2..=10 {
            assert!(!cache.push(&pkt(id, false)));
        }
        assert_eq!(cache.len(), 10);
        assert_eq!(cache.replay()[0].payload[0], 1);
    }

    #[test]
    fn disabled_cache_tracks_keyframes_only() {
        let mut cache = GopCache::new(false, 10);
        assert!(!cache.push(&pkt(1, false)));
        assert!(cache.push(&pkt(2, true)));
        assert!(!cache.push(&pkt(3, false)));
        assert!(cache.is_empty());
    }
}
