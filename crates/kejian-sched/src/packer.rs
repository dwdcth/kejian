//! 自研 Slot Packer：15 分钟粒度时间块装箱（纯函数，可测）。
//!
//! 职责（utf8proj 只做日粒度 CPM，分钟级放置全部在此）：
//! - 输入：工作日历（`workdays_mask`/`workday_start/end`）+ 请假 +
//!   `fixed_events` + 已锁定块（`schedule_pinned` 的既有计划块，**绝不移动**）
//!   + 已记实际工时（remaining = 计划工期 − 已记工时）。
//! - 排布：拓扑序（Kahn）内按「优先级降序、deadline 升序、id 升序」分配
//!   每日槽位；同成员默认串行（并发车道 = 1），日容量超过日历工作窗时按
//!   `⌈容量/窗⌉` 放开并行车道，但每日总工时不超容量。
//! - 依赖：FS/SS/FF/SF + `lag_minutes` 在分钟级精确生效（前驱取装箱后的
//!   实际起止；锁定任务取其锁定块）。
//! - 跨日切割：当日工作窗尾部放不下整段时切到下一个工作日继续
//!   （如 18:00 截断 → 次日 09:00 续排）。
//! - 不可行分类：无法满足 deadline 的任务进 `unscheduled`，原因归类为
//!   容量不足 / 依赖过晚 / 日历排除。

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use chrono::{Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use kejian_core::contracts::Id;
use kejian_core::enums::{DepType, TaskStatus};

use crate::model::{ScheduleRequest, SchedTask, SLOTS_PER_DAY, SLOT_MINUTES};

/// 硬阻塞哨兵（请假/固定日程/锁定块占用的槽位）。
const BLOCKED: u16 = u16::MAX;

/// 默认成员日容量（任务指派到未登记成员时兜底）。
const DEFAULT_CAPACITY_MINUTES: i32 = 480;

/// 装箱产物中一个任务的落位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub task_id: Id,
    pub assignee: Option<Id>,
    /// 首块开始时刻。
    pub start: NaiveDateTime,
    /// 末块结束时刻。
    pub end: NaiveDateTime,
    /// 各连续块（跨日切割时多块；块边界 15 分钟对齐）。
    pub chunks: Vec<(NaiveDateTime, NaiveDateTime)>,
    /// 总占用槽数（×15 分钟 = 实排分钟，= ⌈剩余工期/15⌉×15）。
    pub slots: usize,
}

/// 装箱结果。
#[derive(Debug, Clone, Default)]
pub struct PackerOutcome {
    pub placements: Vec<Placement>,
    pub unscheduled: Vec<(Id, String)>,
    pub warnings: Vec<String>,
}

/// 单成员（或未指派虚拟池）的占用板。
struct MemberBoard {
    /// 并发车道数：任一 15 分钟槽内最多同时进行的任务数。
    lanes: u16,
    /// 每日总工时上限（分钟）。
    capacity: i32,
    /// 槽位占用计数（`BLOCKED` = 硬阻塞）。键缺省 = 全空闲。
    occ: HashMap<NaiveDate, [u16; SLOTS_PER_DAY]>,
    /// 每日已排分钟数。
    day_minutes: HashMap<NaiveDate, i32>,
}

impl MemberBoard {
    /// 把任意边界区间标记为硬阻塞（覆盖到的 15 分钟槽整槽置 `BLOCKED`）。
    fn block_interval(&mut self, start: NaiveDateTime, end: NaiveDateTime) {
        if start >= end {
            return;
        }
        let mut day = start.date();
        while day <= end.date() {
            let day_midnight = day.and_time(NaiveTime::MIN);
            let next_midnight = day
                .checked_add_days(Days::new(1))
                .map(|d| d.and_time(NaiveTime::MIN));
            // 当日覆盖槽范围：跨天区间在非末日整天阻塞（0..96）。
            let lo = if start > day_midnight {
                slot_index_floor(start)
            } else {
                0
            };
            let hi = match next_midnight {
                Some(nd) if end >= nd => SLOTS_PER_DAY,
                _ => slot_index_ceil(end),
            };
            if hi > lo {
                let row = self.occ.entry(day).or_insert([0; SLOTS_PER_DAY]);
                for k in lo..hi.min(SLOTS_PER_DAY) {
                    row[k] = BLOCKED;
                }
            }
            match next_midnight {
                Some(nd) => day = nd.date(),
                None => break,
            }
        }
    }

    fn free(&self, day: NaiveDate, k: usize) -> bool {
        self.occ
            .get(&day)
            .map(|row| row[k] < self.lanes)
            .unwrap_or(true)
    }
}

/// 时刻 → 当日槽序号（向下取整：所在槽）。
fn slot_index_floor(dt: NaiveDateTime) -> usize {
    let m = (dt.time().num_seconds_from_midnight() / 60) as usize;
    (m / SLOT_MINUTES as usize).min(SLOTS_PER_DAY)
}

/// 时刻 → 当日槽序号（向上取整：半开区间终点所在槽的下一格）。
///
/// 秒级精度（审查 #12 P2）：原实现先 `/60` 截断秒，`10:00:30` 会落成
/// `10:00` 槽——固定日程结束于 10:00:30 时 `10:00-10:15` 槽不被阻塞。
/// 直接以秒做向上取整：`(secs + 900 - 1) / 900`。
fn slot_index_ceil(dt: NaiveDateTime) -> usize {
    let secs = dt.time().num_seconds_from_midnight() as usize;
    let slot_secs = SLOT_MINUTES as usize * 60;
    let k = (secs + slot_secs - 1) / slot_secs;
    k.min(SLOTS_PER_DAY)
}

/// 时刻向上对齐到 15 分钟栅格。
fn ceil_to_slot(dt: NaiveDateTime) -> NaiveDateTime {
    let k = slot_index_ceil(dt);
    if k >= SLOTS_PER_DAY {
        dt.date()
            .checked_add_days(Days::new(1))
            .map(|d| d.and_time(NaiveTime::MIN))
            .unwrap_or(dt)
    } else {
        slot_time(dt.date(), k)
    }
}

/// 当日第 k 槽起点时刻。
fn slot_time(day: NaiveDate, k: usize) -> NaiveDateTime {
    day.and_time(
        NaiveTime::from_num_seconds_from_midnight_opt((k * SLOT_MINUTES as usize) as u32 * 60, 0)
            .unwrap_or(NaiveTime::MIN),
    )
}

/// 剩余分钟 → 槽数（向上取整）。
fn slots_for_minutes(minutes: i32) -> usize {
    (minutes.max(0) as usize + SLOT_MINUTES as usize - 1) / SLOT_MINUTES as usize
}

/// 并发车道：容量 ≤ 窗 → 1；超出按倍数放行（上限一天槽数）。
fn lanes_for(capacity: i32, span: i32) -> u16 {
    if span <= 0 {
        return 1;
    }
    let lanes = (capacity as f64 / span as f64).ceil() as i64;
    lanes.clamp(1, SLOTS_PER_DAY as i64) as u16
}

/// Kahn 就绪堆元素：优先级降序 → deadline 升序 → id 升序（最大堆语义）。
struct Ready {
    priority: i32,
    deadline_ord: i32, // None → i32::MAX
    task_id: Id,
}

impl PartialEq for Ready {
    fn eq(&self, other: &Self) -> bool {
        self.task_id == other.task_id
    }
}
impl Eq for Ready {}
impl PartialOrd for Ready {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ready {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.deadline_ord.cmp(&self.deadline_ord))
            .then_with(|| other.task_id.cmp(&self.task_id))
    }
}

fn push_ready(t: &SchedTask, heap: &mut BinaryHeap<Ready>) {
    heap.push(Ready {
        priority: t.priority,
        deadline_ord: t.deadline.map(|d| d.num_days_from_ce()).unwrap_or(i32::MAX),
        task_id: t.task_id,
    });
}

/// 依赖约束推出的最早可开始时刻（含 lag；负 lag 允许提前但不早于 now）。
/// 完成界（FF/SF）按「实际完成只会比 连续工作 更晚」的方向安全换算。
fn dep_earliest(
    task: &SchedTask,
    placed: &HashMap<Id, (NaiveDateTime, NaiveDateTime)>,
    remaining_minutes: i32,
) -> Option<NaiveDateTime> {
    let rem = chrono::TimeDelta::minutes(remaining_minutes as i64);
    let mut bound: Option<NaiveDateTime> = None;
    for dep in &task.deps {
        let Some(&(ps, pe)) = placed.get(&dep.predecessor_id) else {
            continue;
        };
        let lag = chrono::TimeDelta::minutes(dep.lag_minutes as i64);
        let candidate = match dep.dep_type {
            DepType::Fs => pe + lag,
            DepType::Ss => ps + lag,
            DepType::Ff => pe + lag - rem,
            DepType::Sf => ps + lag - rem,
        };
        bound = Some(match bound {
            Some(b) if b >= candidate => b,
            _ => candidate,
        });
    }
    bound
}

/// Slot Packer 主入口（纯函数）。
pub fn pack(req: &ScheduleRequest) -> PackerOutcome {
    let mut outcome = PackerOutcome::default();
    let cal = &req.calendar;

    // ---- 参与装箱的任务：活跃（非 done/dropped）且剩余工期 > 0 ----
    // 锁定任务不重排，但其锁定块进入依赖链与成员占用板。
    let mut pinned_placed: HashMap<Id, (NaiveDateTime, NaiveDateTime)> = HashMap::new();
    let mut packable: Vec<&SchedTask> = Vec::new();
    for t in &req.tasks {
        if matches!(t.status, TaskStatus::Done | TaskStatus::Dropped) {
            continue;
        }
        if t.remaining_minutes() <= 0 {
            outcome.warnings.push(format!(
                "任务 {}「{}」剩余工期为 0（计划 {} 分钟 − 已记 {} 分钟），跳过排班",
                t.task_id.simple(),
                t.title,
                t.planned_minutes(),
                t.minutes_spent
            ));
            continue;
        }
        if t.schedule_pinned {
            match (t.scheduled_start, t.scheduled_end) {
                (Some(s), Some(e)) if s < e => {
                    pinned_placed.insert(t.task_id, (s, e));
                }
                _ => outcome.warnings.push(format!(
                    "任务 {}「{}」已锁定但缺少有效计划块，锁定保护仍生效（不重排）",
                    t.task_id.simple(),
                    t.title
                )),
            }
            continue;
        }
        packable.push(t);
    }

    // ---- 成员占用板（一次性预建：全部登记成员 + 各任务指派 + 未指派池） ----
    let mut wanted: HashSet<Option<Id>> = HashSet::new();
    wanted.insert(None);
    for m in &req.members {
        wanted.insert(Some(m.member_id));
    }
    for t in &packable {
        wanted.insert(t.assignee);
    }
    let mut boards: HashMap<Option<Id>, MemberBoard> = HashMap::new();
    for member in wanted {
        let board = match member {
            Some(mid) => {
                let known = req.member(&mid);
                let cap = known
                    .map(|m| m.daily_capacity_minutes.max(0))
                    .unwrap_or(DEFAULT_CAPACITY_MINUTES);
                if known.is_none() {
                    outcome.warnings.push(format!(
                        "任务指派到未登记成员 {}，按默认容量 {DEFAULT_CAPACITY_MINUTES} 分钟/日排班",
                        mid.simple()
                    ));
                }
                let mut board = MemberBoard {
                    lanes: lanes_for(cap, cal.workday_span_minutes()),
                    capacity: cap,
                    occ: HashMap::new(),
                    day_minutes: HashMap::new(),
                };
                for lv in &req.leaves {
                    if lv.member_id == mid {
                        board.block_interval(lv.start, lv.end);
                    }
                }
                for ev in &req.fixed_events {
                    if ev.member_id == Some(mid) || ev.member_id.is_none() {
                        board.block_interval(ev.start, ev.end);
                    }
                }
                for (pid, &(s, e)) in &pinned_placed {
                    if req.task(pid).map(|t| t.assignee) == Some(Some(mid)) {
                        board.block_interval(s, e);
                    }
                }
                board
            }
            None => {
                // 未指派任务：无成员冲突，仅避让全员固定日程。
                let mut board = MemberBoard {
                    lanes: SLOTS_PER_DAY as u16,
                    capacity: i32::MAX,
                    occ: HashMap::new(),
                    day_minutes: HashMap::new(),
                };
                for ev in &req.fixed_events {
                    if ev.member_id.is_none() {
                        board.block_interval(ev.start, ev.end);
                    }
                }
                board
            }
        };
        boards.insert(member, board);
    }

    // ---- 已锁定块视作已落位（供依赖链取起止） ----
    let mut placed: HashMap<Id, (NaiveDateTime, NaiveDateTime)> = pinned_placed.clone();

    // ---- 图结构：边只保留两端都在（可装箱 ∪ 已锁定）集合内的 ----
    let active_ids: HashSet<Id> = packable.iter().map(|t| t.task_id).collect();
    let mut indegree: HashMap<Id, usize> = HashMap::new();
    let mut successors: HashMap<Id, Vec<Id>> = HashMap::new();
    for t in &packable {
        indegree.entry(t.task_id).or_insert(0);
    }
    let unlock = |succ: Id,
                  indegree: &mut HashMap<Id, usize>,
                  task_map: &HashMap<Id, &SchedTask>,
                  heap: &mut BinaryHeap<Ready>| {
        if let Some(d) = indegree.get_mut(&succ) {
            *d = d.saturating_sub(1);
            if *d == 0 {
                if let Some(t) = task_map.get(&succ) {
                    push_ready(t, heap);
                }
            }
        }
    };
    for t in &packable {
        for dep in &t.deps {
            if active_ids.contains(&dep.predecessor_id)
                || pinned_placed.contains_key(&dep.predecessor_id)
            {
                *indegree.entry(t.task_id).or_insert(0) += 1;
                successors
                    .entry(dep.predecessor_id)
                    .or_default()
                    .push(t.task_id);
            }
        }
    }

    let task_map: HashMap<Id, &SchedTask> = packable
        .iter()
        .map(|t| (t.task_id, *t))
        .collect();
    let mut heap: BinaryHeap<Ready> = BinaryHeap::new();
    for t in &packable {
        if indegree[&t.task_id] == 0 {
            push_ready(t, &mut heap);
        }
    }
    // 锁定任务视作已处理：立即解锁其 successors。
    for pid in pinned_placed.keys() {
        if let Some(succs) = successors.get(pid) {
            for s in succs {
                unlock(*s, &mut indegree, &task_map, &mut heap);
            }
        }
    }

    while let Some(rdy) = heap.pop() {
        let Some(task) = task_map.get(&rdy.task_id) else {
            continue;
        };
        // 前置在图内但未落位（前驱装箱失败/级联）→ 本任务级联不可排。
        let mut cascade: Option<(Id, String)> = None;
        for dep in &task.deps {
            let in_graph = active_ids.contains(&dep.predecessor_id)
                || pinned_placed.contains_key(&dep.predecessor_id);
            if in_graph && !placed.contains_key(&dep.predecessor_id) {
                let why = outcome
                    .unscheduled
                    .iter()
                    .find(|(id, _)| *id == dep.predecessor_id)
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| "前置未能排定".into());
                cascade = Some((dep.predecessor_id, why));
            }
        }
        if let Some((pid, why)) = cascade {
            outcome.unscheduled.push((
                task.task_id,
                format!("依赖前置 {} 未排定：{why}", pid.simple()),
            ));
            if let Some(succs) = successors.get(&task.task_id) {
                for s in succs {
                    unlock(*s, &mut indegree, &task_map, &mut heap);
                }
            }
            continue;
        }
        let Some(board) = boards.get_mut(&task.assignee) else {
            outcome.unscheduled.push((
                task.task_id,
                "内部错误：成员占用板缺失（不应发生）".into(),
            ));
            if let Some(succs) = successors.get(&task.task_id) {
                for s in succs {
                    unlock(*s, &mut indegree, &task_map, &mut heap);
                }
            }
            continue;
        };

        let remaining = task.remaining_minutes();
        let want_slots = slots_for_minutes(remaining);
        let dep_bound = dep_earliest(task, &placed, remaining);
        let from = ceil_to_slot(dep_bound.map_or(req.now, |b| b.max(req.now)));
        let dl_end = task.deadline.map(|d| cal.deadline_end(d));

        let chunks = try_place(board, cal, from, want_slots, dl_end, req.horizon_days);

        match chunks {
            Some(chunks) => {
                let start = chunks.first().map(|c| c.0).unwrap_or(from);
                let end = chunks.last().map(|c| c.1).unwrap_or(from);
                placed.insert(task.task_id, (start, end));
                outcome.placements.push(Placement {
                    task_id: task.task_id,
                    assignee: task.assignee,
                    start,
                    end,
                    chunks,
                    slots: want_slots,
                });
                if let Some(succs) = successors.get(&task.task_id) {
                    for s in succs {
                        unlock(*s, &mut indegree, &task_map, &mut heap);
                    }
                }
            }
            None => {
                let reason =
                    classify_failure(task, req, from, remaining, dep_bound, dl_end);
                outcome.unscheduled.push((task.task_id, reason));
                if let Some(succs) = successors.get(&task.task_id) {
                    for s in succs {
                        unlock(*s, &mut indegree, &task_map, &mut heap);
                    }
                }
            }
        }
    }

    // ---- 残余入度 = 环（正常应已被 solver 的 DependencyCycle 先拦下） ----
    let mut leftover: Vec<Id> = indegree
        .into_iter()
        .filter(|(_, d)| *d > 0)
        .map(|(id, _)| id)
        .collect();
    leftover.sort();
    for id in leftover {
        outcome
            .unscheduled
            .push((id, "依赖成环：该任务位于循环依赖链上，无法拓扑排序".into()));
    }

    outcome
        .placements
        .sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.task_id.cmp(&b.task_id)));
    outcome.unscheduled.sort();
    outcome
}

/// 在成员板上搜索并占位；失败时完整回滚。返回各连续块 [start, end) 时刻对。
fn try_place(
    board: &mut MemberBoard,
    cal: &crate::model::WorkCalendar,
    from: NaiveDateTime,
    want_slots: usize,
    deadline_end: Option<NaiveDateTime>,
    horizon_days: u16,
) -> Option<Vec<(NaiveDateTime, NaiveDateTime)>> {
    if want_slots == 0 {
        return Some(Vec::new());
    }
    if deadline_end.is_some_and(|dl| from > dl) {
        return None;
    }

    // 块必须整体落在工作窗内：首槽 ≥ ⌈窗开/15⌉，末槽边界 ≤ ⌊窗关/15⌋。
    let ws = (cal.workday_start as usize + SLOT_MINUTES as usize - 1) / SLOT_MINUTES as usize;
    let we = (cal.workday_end as usize) / SLOT_MINUTES as usize;

    let horizon_last = from
        .date()
        .checked_add_days(Days::new(horizon_days as u64))
        .unwrap_or(from.date());
    let last_day = deadline_end.map(|d| d.date());

    let mut chunks: Vec<(NaiveDateTime, NaiveDateTime)> = Vec::new();
    let mut allocated: Vec<(NaiveDate, usize, usize)> = Vec::new();
    let mut left = want_slots;
    let mut day = from.date();

    loop {
        if day > horizon_last {
            break;
        }
        if last_day.is_some_and(|ld| day > ld) {
            break;
        }
        if cal.is_workday(day) {
            // 截止日的窗末收紧到截止时刻。
            let day_we = match deadline_end {
                Some(dl) if dl.date() == day => we.min(slot_index_floor(dl)),
                _ => we,
            };
            let mut k = if day == from.date() {
                ws.max(slot_index_ceil(from))
            } else {
                ws
            };
            while k < day_we && left > 0 {
                if !board.free(day, k) {
                    k += 1;
                    continue;
                }
                let mut run = 0;
                while k + run < day_we && board.free(day, k + run) {
                    run += 1;
                }
                let used = board.day_minutes.get(&day).copied().unwrap_or(0);
                let cap_left = ((board.capacity - used) / SLOT_MINUTES).max(0) as usize;
                let take = run.min(left).min(cap_left);
                if take > 0 {
                    let row = board.occ.entry(day).or_insert([0; SLOTS_PER_DAY]);
                    for i in 0..take {
                        row[k + i] += 1;
                    }
                    *board.day_minutes.entry(day).or_insert(0) += (take * SLOT_MINUTES as usize) as i32;
                    chunks.push((slot_time(day, k), slot_time(day, k + take)));
                    allocated.push((day, k, take));
                    k += take;
                    left -= take;
                } else {
                    k += run; // 当日容量耗尽，跳过空闲段（次日再试）
                }
            }
        }
        if left == 0 {
            break;
        }
        match day.checked_add_days(Days::new(1)) {
            Some(next) => day = next,
            None => break,
        }
    }

    if left == 0 {
        Some(chunks)
    } else {
        for (d, k0, take) in allocated {
            if let Some(row) = board.occ.get_mut(&d) {
                for i in 0..take {
                    if row[k0 + i] != BLOCKED {
                        row[k0 + i] -= 1;
                    }
                }
            }
            if let Some(m) = board.day_minutes.get_mut(&d) {
                *m -= (take * SLOT_MINUTES as usize) as i32;
            }
        }
        None
    }
}

/// 装箱失败原因归类（容量不足 / 依赖过晚 / 日历排除）。
fn classify_failure(
    task: &SchedTask,
    req: &ScheduleRequest,
    from: NaiveDateTime,
    remaining: i32,
    dep_bound: Option<NaiveDateTime>,
    deadline_end: Option<NaiveDateTime>,
) -> String {
    let title = &task.title;
    let Some(dl) = deadline_end else {
        return format!(
            "容量不足：视野（{} 天）内未能为「{title}」安排 {remaining} 分钟（请假/固定日程/锁定块/成员日容量限制）",
            req.horizon_days
        );
    };
    if let Some(bound) = dep_bound {
        if bound > dl {
            return format!(
                "依赖过晚：前置链最早可开始于 {bound}，晚于截止 {dl}（任务「{title}」剩余 {remaining} 分钟）"
            );
        }
    }
    // 截止前日历理论可用量（成员容量与工作窗取小）。
    let cap = task
        .assignee
        .and_then(|m| req.member(&m))
        .map(|m| m.daily_capacity_minutes.max(0))
        .unwrap_or(DEFAULT_CAPACITY_MINUTES)
        .min(req.calendar.workday_span_minutes().max(0));
    let mut days = 0i64;
    let mut d = from.date();
    while d <= dl.date() {
        if req.calendar.is_workday(d) {
            days += 1;
        }
        match d.checked_add_days(Days::new(1)) {
            Some(n) => d = n,
            None => break,
        }
    }
    let theoretical = cap as i64 * days;
    if theoretical < remaining as i64 {
        return format!(
            "日历排除：截止 {dl} 前仅 {days} 个工作日、每日至多 {cap} 分钟（合计 {theoretical} 分钟），不足「{title}」剩余 {remaining} 分钟"
        );
    }
    let who = task
        .assignee
        .and_then(|m| req.member(&m))
        .map(|m| m.name.clone())
        .unwrap_or_else(|| "未指派池".into());
    format!(
        "容量不足：截止 {dl} 前成员「{who}」的 15 分钟槽位已被请假/固定日程/锁定块/其它任务占满，无法放入「{title}」（剩余 {remaining} 分钟）"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(h: u32, m: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 26)
            .expect("date")
            .and_hms_opt(h, m, s)
            .expect("time")
    }

    /// 审查 #12 P2：`slot_index_ceil` 必须做到秒级向上取整——先 `/60` 截断
    /// 秒会让 `10:00:30` 落回 `10:00` 槽，固定日程结束于 10:00:30 时
    /// `10:00-10:15` 槽不被阻塞。
    #[test]
    fn slot_index_ceil_is_second_precise() {
        // 整槽时刻：不就位。
        assert_eq!(slot_index_ceil(t(9, 0, 0)), 36);
        assert_eq!(slot_index_ceil(t(10, 0, 0)), 40);
        // 槽内非零秒（含 1 秒）→ 向上进到下一槽。
        assert_eq!(slot_index_ceil(t(10, 0, 30)), 41);
        assert_eq!(slot_index_ceil(t(10, 0, 1)), 41);
        assert_eq!(slot_index_ceil(t(9, 59, 59)), 40);
        assert_eq!(slot_index_ceil(t(10, 14, 59)), 41);
        // 日末封顶到 SLOTS_PER_DAY。
        assert_eq!(slot_index_ceil(t(23, 59, 59)), SLOTS_PER_DAY);
    }

    /// floor 与 ceil 在整槽点一致、槽内 ceil = floor + 1。
    #[test]
    fn slot_floor_and_ceil_agree_on_boundaries() {
        for (h, m, s) in [(0, 0, 0), (9, 0, 0), (12, 30, 0), (23, 45, 0)] {
            assert_eq!(slot_index_floor(t(h, m, s)), slot_index_ceil(t(h, m, s)));
        }
        assert_eq!(slot_index_floor(t(10, 0, 30)) + 1, slot_index_ceil(t(10, 0, 30)));
    }
}
