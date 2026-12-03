//! LL-HLS（低延迟 HLS）辅助：part 边界规划与阻塞 reload（blocking
//! reload）判定。
//!
//! 口径：
//! - part 按 `part_target_secs` 时间边界切（不要求关键帧对齐——part 内
//!   样本跟随到达顺序，INDEPENDENT 仅对首样本为关键帧的 part 置 YES）；
//! - part URI（`part{段号}.{下标}.m4s`）仅在其段未闭合期间可取，段闭合
//!   即随 parts 缓存一起释放（段本体 `seg{N}.m4s` 承接内容）；
//! - 阻塞 reload：`_HLS_msn` / `_HLS_part` 请求在目标 part 可见（或其
//!   后继段已存在）前挂起，最多等 3×TARGETDURATION，超时回 503；
//!   `_HLS_msn` 超过最新段号 +2 回 400（RFC 8216bis OutOfRange 语义）；
//!   已 ENDLIST 的流不再阻塞，直接回当前列表。

/// 已闭合 part
#[derive(Clone, Debug)]
pub struct ClosedPart {
    /// 段内下标（0 起）
    pub index: u64,
    /// 时长（秒）
    pub duration_secs: f64,
    /// 首样本为关键帧（INDEPENDENT=YES）
    pub independent: bool,
    /// part 本体（moof + mdat）
    pub bytes: Vec<u8>,
}

/// 阻塞 reload 判定所需的窗口快照（锁内低成本切出）
#[derive(Clone, Copy, Debug)]
pub struct WindowSnapshot {
    /// 最新已存在的段号（闭合或开放中；从未有过段时为 None）
    pub latest_segment: Option<u64>,
    /// 开放段号（None = 无开放段）
    pub open_number: Option<u64>,
    /// 开放段已闭合 part 数
    pub open_parts_count: u64,
    /// 是否已 ENDLIST
    pub ended: bool,
}

/// 阻塞 reload 判定结果
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadStatus {
    /// 条件已满足（或无需等待），可直接回当前列表
    Satisfied,
    /// 继续等待状态更新
    Waiting,
    /// `_HLS_msn` 超过最新段号 +2 → 400 OutOfRange
    OutOfRange,
}

/// 判定 `_HLS_msn` / `_HLS_part` 请求是否可满足。
///
/// 语义（RFC 8216bis §6.2.2 简化口径）：
/// - msn 指向已闭合段：part 未指定 → 立即满足；part 指定 → 该段后续段
///   已存在即满足，否则等该段攒出第 part 个 part；
/// - msn 指向开放/未来段：等待；
/// - msn 已被窗口淘汰（小于最老保留段号）等价已闭合：立即满足（回当前
///   列表，客户端自行追赶）。
pub fn evaluate_reload(snap: &WindowSnapshot, msn: u64, part: Option<u64>) -> ReloadStatus {
    let Some(latest) = snap.latest_segment else {
        // 尚无任何段：只有明显越界才拒，其余等首个段闭合
        return if msn > 2 {
            ReloadStatus::OutOfRange
        } else {
            ReloadStatus::Waiting
        };
    };
    if msn > latest.saturating_add(2) {
        return ReloadStatus::OutOfRange;
    }
    // msn 即开放段本体：按 part 可见性判定（段闭合 / 后继段存在前只能等）
    if snap.open_number == Some(msn) {
        return match part {
            None => ReloadStatus::Waiting,
            Some(p) => {
                if snap.open_parts_count > p {
                    ReloadStatus::Satisfied
                } else {
                    ReloadStatus::Waiting
                }
            }
        };
    }
    // 是否已闭合：存在开放段 N 时，编号 < N 的段都已闭合；无开放段时
    // 最新段即闭合（含已被窗口淘汰的编号）
    let closed = match snap.open_number {
        Some(open) => msn < open,
        None => msn <= latest,
    };
    if !closed {
        return ReloadStatus::Waiting;
    }
    match part {
        None => ReloadStatus::Satisfied,
        Some(_) => match snap.open_number {
            // 更后的段已存在（开放段编号 ≥ msn+1 即 msn+1 已闭合或攒着）→
            // 不可能再有目标 part 攒出，立即满足
            Some(open) if open > msn => ReloadStatus::Satisfied,
            // 无开放段：msn 后还有更新的闭合段（msn+1 已存在）→ 满足；
            // msn 即最新闭合段且无新段在攒 → 等下一段出现
            None if msn < latest => ReloadStatus::Satisfied,
            _ => ReloadStatus::Waiting,
        },
    }
}

/// part 边界规划器：按 `part_target_secs` 从段起点划分边界。
#[derive(Clone, Debug)]
pub struct PartPlanner {
    /// PART-TARGET（毫秒）
    part_target_ms: u64,
    /// 当前 part 起点（相对段首 ts 的偏移，毫秒）
    part_start_offset_ms: u64,
    /// 已闭合 part 数
    closed_count: u64,
}

impl PartPlanner {
    /// 构造（part_target_secs ≤ 0 视为关闭 LL-HLS 切 part）
    pub fn new(part_target_secs: f64) -> Self {
        let ms = (part_target_secs * 1000.0).round().max(1.0) as u64;
        Self {
            part_target_ms: ms,
            part_start_offset_ms: 0,
            closed_count: 0,
        }
    }

    /// 是否达到下一个 part 边界（样本相对段首偏移达标）
    pub fn boundary_reached(&self, offset_ms: u64) -> bool {
        offset_ms.saturating_sub(self.part_start_offset_ms) >= self.part_target_ms
    }

    /// PART-TARGET 毫秒值（part 时长结算用）
    pub fn target_ms(&self) -> u64 {
        self.part_target_ms
    }

    /// 关闭一个 part：返回其下标并推进边界
    pub fn close_part(&mut self) -> u64 {
        let index = self.closed_count;
        self.closed_count += 1;
        self.part_start_offset_ms += self.part_target_ms;
        index
    }

    /// 进行中 part 的下标（PRELOAD-HINT 用）
    pub fn next_index(&self) -> u64 {
        self.closed_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(latest: Option<u64>, open: Option<u64>, parts: u64) -> WindowSnapshot {
        WindowSnapshot {
            latest_segment: latest,
            open_number: open,
            open_parts_count: parts,
            ended: false,
        }
    }

    #[test]
    fn reload_out_of_range() {
        // 最新 6（开放段 6）：msn 8 可等（6+2 边界内），9 越界
        assert_eq!(evaluate_reload(&snap(Some(6), Some(6), 0), 8, None), ReloadStatus::Waiting);
        assert_eq!(
            evaluate_reload(&snap(Some(6), Some(6), 0), 9, None),
            ReloadStatus::OutOfRange
        );
        // 无任何段：msn 3 越界、2 等待
        assert_eq!(evaluate_reload(&snap(None, None, 0), 3, None), ReloadStatus::OutOfRange);
        assert_eq!(evaluate_reload(&snap(None, None, 0), 2, None), ReloadStatus::Waiting);
    }

    #[test]
    fn reload_satisfied_paths() {
        // 无开放段：msn ≤ latest 即闭合，无 part 立即满足
        assert_eq!(evaluate_reload(&snap(Some(4), None, 0), 3, None), ReloadStatus::Satisfied);
        // 有开放段 5：msn 4 已闭合 → 立即满足
        assert_eq!(
            evaluate_reload(&snap(Some(5), Some(5), 0), 4, None),
            ReloadStatus::Satisfied
        );
        // part 指定 + 后继段已存在 → 立即满足
        assert_eq!(
            evaluate_reload(&snap(Some(5), Some(5), 0), 4, Some(2)),
            ReloadStatus::Satisfied
        );
        // part 指定 + msn 是开放段：part 1 已闭合（count=2 > 1）→ 满足
        assert_eq!(
            evaluate_reload(&snap(Some(5), Some(5), 2), 5, Some(1)),
            ReloadStatus::Satisfied
        );
        // part 2 未闭合（count=2）→ 等待
        assert_eq!(
            evaluate_reload(&snap(Some(5), Some(5), 2), 5, Some(2)),
            ReloadStatus::Waiting
        );
        // msn 指向开放段、part 0 且一个 part 都没有 → 等待
        assert_eq!(
            evaluate_reload(&snap(Some(5), Some(5), 0), 5, Some(0)),
            ReloadStatus::Waiting
        );
    }

    #[test]
    fn reload_evicted_msn_satisfied() {
        // 开放段 10，media_sequence=7：msn 6 已淘汰也按闭合处理立即满足
        assert_eq!(
            evaluate_reload(&snap(Some(10), Some(10), 1), 6, Some(3)),
            ReloadStatus::Satisfied
        );
    }

    #[test]
    fn part_planner_boundaries() {
        let mut planner = PartPlanner::new(1.0);
        assert!(!planner.boundary_reached(999));
        assert!(planner.boundary_reached(1000));
        assert_eq!(planner.close_part(), 0);
        // 边界推进：第二个边界在 2000
        assert!(!planner.boundary_reached(1500));
        assert!(planner.boundary_reached(2000));
        assert_eq!(planner.close_part(), 1);
        assert_eq!(planner.next_index(), 2);
        // 小数 part target（0.25s → 250ms）
        let planner = PartPlanner::new(0.25);
        assert!(planner.boundary_reached(250));
        assert!(!planner.boundary_reached(249));
    }
}
