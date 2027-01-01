//! 并行计时策略与时间轴 lane 归并（D9 / SPEC §4.1）。
//!
//! 组织级策略开关（`TimerPolicy`）：
//! - `allow_multiple_running_timers = false` → solidtime 严格互斥
//!   `still-running` 守卫（一成员同时只允许一个运行中条目）；
//! - `allow_overlapping_entries = false` → solidtime 重叠守卫
//!   （`overlapping_time_entry`）。
//! 遗留列 `prevent_overlapping_time_entries`（solidtime 语义 = true 表示
//! 禁重叠）与它合取，保证导入的 solidtime 组织保持严格模式。
//!
//! 默认并行模式放行，时间轴交叉块由 [`assign_lanes`] 贪心分 lane 展示。

use chrono::NaiveDateTime;
use std::collections::BTreeMap;

use crate::entities::organizations;
use crate::error::{KejianError, KejianResult};

/// 组织级计时策略快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerPolicy {
    pub allow_multiple_running_timers: bool,
    pub allow_overlapping_entries: bool,
}

impl TimerPolicy {
    /// 从组织行推导。solidtime 遗留列 `prevent_overlapping_time_entries`
    /// 保持严格语义（导入组织不因新列默认值而放宽）。
    pub fn from_org(org: &organizations::Model) -> Self {
        TimerPolicy {
            allow_multiple_running_timers: org.allow_multiple_running_timers,
            allow_overlapping_entries: org.allow_overlapping_entries
                && !org.prevent_overlapping_time_entries,
        }
    }

    /// 全并行（默认）。
    pub fn permissive() -> Self {
        TimerPolicy {
            allow_multiple_running_timers: true,
            allow_overlapping_entries: true,
        }
    }

    /// solidtime 严格互斥。
    pub fn strict() -> Self {
        TimerPolicy {
            allow_multiple_running_timers: false,
            allow_overlapping_entries: false,
        }
    }

    pub fn is_strict(&self) -> bool {
        !self.allow_multiple_running_timers || !self.allow_overlapping_entries
    }

    /// 启动/新建条目前的守卫。`has_running`：该成员已有运行中条目；
    /// `overlap`：拟写入区间与现存条目重叠。
    pub fn check_start(&self, has_running: bool, overlap: bool) -> KejianResult<()> {
        if !self.allow_multiple_running_timers && has_running {
            return Err(KejianError::PolicyDenied(
                "time_entry_still_running".into(),
            ));
        }
        if !self.allow_overlapping_entries && overlap {
            return Err(KejianError::PolicyDenied(
                "overlapping_time_entry".into(),
            ));
        }
        Ok(())
    }

    /// 更新条目（改区间）前的守卫：严格模式下目标区间不得与其它条目重叠。
    pub fn check_move(&self, overlap_excluding_self: bool) -> KejianResult<()> {
        if !self.allow_overlapping_entries && overlap_excluding_self {
            return Err(KejianError::PolicyDenied(
                "overlapping_time_entry".into(),
            ));
        }
        Ok(())
    }
}

/// 时间轴 lane 归并：交叉/重叠的条目分到不同泳道（D9「时间轴自动分 lane」）。
///
/// 输入按 `(start, end)` 给出的条目区间（无 id 概念时用下标）；输出每条
/// 的 lane 编号（0 起，同 lane 内区间互不重叠）。贪心：按 start 排序，
/// 放入第一个 `lane_end <= start` 的泳道，否则新开泳道。
pub fn assign_lanes<K: Ord + Clone>(intervals: &[(K, NaiveDateTime, NaiveDateTime)]) -> BTreeMap<K, usize> {
    let mut sorted: Vec<&(K, NaiveDateTime, NaiveDateTime)> = intervals.iter().collect();
    sorted.sort_by(|a, b| (a.1, a.2, &a.0).cmp(&(b.1, b.2, &b.0)));

    let mut lane_ends: Vec<NaiveDateTime> = Vec::new();
    let mut out: BTreeMap<K, usize> = BTreeMap::new();
    for (key, start, end) in sorted {
        let mut placed = None;
        for (lane, lane_end) in lane_ends.iter().enumerate() {
            if *lane_end <= *start {
                placed = Some(lane);
                break;
            }
        }
        let lane = placed.unwrap_or_else(|| {
            lane_ends.push(*end);
            lane_ends.len() - 1
        });
        if lane_ends[lane] < *end {
            lane_ends[lane] = *end;
        }
        out.insert(key.clone(), lane);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(h: i64) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 26)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            + chrono::Duration::hours(h)
    }

    #[test]
    fn permissive_allows_parallel_and_overlap() {
        let p = TimerPolicy::permissive();
        assert!(p.check_start(true, true).is_ok());
        assert!(!p.is_strict());
    }

    #[test]
    fn strict_rejects_running_and_overlap() {
        let p = TimerPolicy::strict();
        let err = p.check_start(true, false).unwrap_err();
        assert!(matches!(err, KejianError::PolicyDenied(ref m) if m.contains("time_entry_still_running")));
        let err2 = p.check_start(false, true).unwrap_err();
        assert!(matches!(err2, KejianError::PolicyDenied(ref m) if m.contains("overlapping_time_entry")));
        assert!(p.check_move(true).is_err());
        assert!(p.check_move(false).is_ok());
        assert_eq!(err.http_status(), 422);
    }

    #[test]
    fn lanes_split_overlaps_and_merge_disjoint() {
        // a: 09-11, b: 09:30-10:30（与 a 交叉）, c: 11-12（接 a 尾）, d: 10-11（与 a/b 均交叉）
        let intervals = vec![
            ("a", dt(9), dt(11)),
            ("b", dt(9) + chrono::Duration::minutes(30), dt(10) + chrono::Duration::minutes(30)),
            ("c", dt(11), dt(12)),
            ("d", dt(10), dt(11)),
        ];
        let lanes = assign_lanes(&intervals);
        assert_eq!(lanes["a"], 0);
        assert_eq!(lanes["b"], 1, "与 a 交叉 → 新泳道");
        assert_eq!(lanes["c"], 0, "紧接 a 结束 → 复用 lane 0");
        assert_eq!(lanes["d"], 2, "与 a、b 均交叉 → 第 3 泳道");
    }

    #[test]
    fn lanes_all_disjoint_single_lane() {
        let intervals = vec![
            (1, dt(8), dt(9)),
            (2, dt(9), dt(10)),
            (3, dt(10), dt(11)),
        ];
        let lanes = assign_lanes(&intervals);
        assert!(lanes.values().all(|l| *l == 0));
    }

    #[test]
    fn lanes_tie_break_deterministically_by_key() {
        let a_first = vec![("a", dt(9), dt(11)), ("b", dt(9), dt(11))];
        let b_first = vec![("b", dt(9), dt(11)), ("a", dt(9), dt(11))];
        let lanes1 = assign_lanes(&a_first);
        let lanes2 = assign_lanes(&b_first);
        assert_eq!(lanes1, lanes2);
        assert_eq!(lanes1["a"], 0);
        assert_eq!(lanes1["b"], 1);
    }
}
