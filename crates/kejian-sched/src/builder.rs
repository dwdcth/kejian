//! `ScheduleRequest → utf8proj_core::Project` 映射。
//!
//! 映射规则（utf8proj 0.9.1 实际 API，见 `/tmp/utf8proj-core-0.9.1/src/lib.rs`）：
//! - 任务 → `Task`（leaf，扁平；`effort` = 剩余分钟，`priority`、
//!   `explicit_remaining`、deadline→`FinishNoLaterThan` 约束）。
//! - 依赖 → `Dependency`（FS/SS/FF/SF + `lag` 分钟；注意 CPM 前向传播把
//!   lag 折算为整天 `as_days()`，子日 lag 在 CPM 层截断为 0——分钟级精度
//!   由 Slot Packer 兜底，见 crate 文档）。
//! - 成员 → `Resource`（`capacity = max(1, 日容量/日历工作窗)`：1.0 =
//!   同成员串行单任务；>1 = 并行车道；「日容量 < 窗」的精确分钟上限由
//!   Slot Packer 的 `day_minutes` 压制——utf8proj 层不表达，因 0.9.1 的
//!   `find_available_slot` 对 `units(1.0) > capacity` 会无限后移日期）。
//! - 日历 → `Calendar`（workday 单窗 → `working_hours`，掩码 →
//!   `working_days`（utf8proj 以周日=0 … 周六=6 编码））。
//! - 成员级请假无法表达为资源级日历（0.9.1 的 CPM 只消费 project 级
//!   calendar，`Resource.calendar` 被忽略）→ 请假完全由 Slot Packer 处理。
//! - 已完成任务（`done`/`dropped`）与其依赖边不进入 Project（历史不约束未来）。

use std::collections::HashMap;

use chrono::{Datelike, NaiveDate};
use kejian_core::contracts::Id;
use utf8proj_core::{
    Calendar, Dependency, DependencyType, Duration, Project, Task, TaskConstraint, TimeRange,
};

use crate::model::ScheduleRequest;

/// builder 产物：utf8proj `Project` + 任务键 ↔ UUID 双向映射 + org 日历。
pub struct BuiltProject {
    pub project: Project,
    /// utf8proj TaskId（`t_<uuid-simple>`）→ 任务 UUID。
    pub key_to_id: HashMap<String, Id>,
    /// 任务 UUID → utf8proj TaskId。
    pub id_to_key: HashMap<Id, String>,
    /// org 日历（`level_resources` 调用需要）。
    pub calendar: Calendar,
    /// 已完成/放弃而被排除出 Project 的任务 id。
    pub skipped_done: Vec<Id>,
    /// 剩余工期为 0（无可排工作量）仍非完成态的任务 id。
    pub skipped_zero_remaining: Vec<Id>,
}

/// 生成 utf8proj 任务/资源键：`t_`/`m_` + UUID simple 形式（32 hex，无连字符，
/// 恒为 DSL 合法 identifier——纯数字开头的裸 UUID 不合法）。
pub fn task_key(id: &Id) -> String {
    format!("t_{}", id.simple())
}

/// 成员资源键（见 [`task_key`]）。
pub fn member_resource_id(member_id: &Id) -> String {
    format!("m_{}", member_id.simple())
}

/// org 工作日历 → utf8proj `Calendar`（id 固定 `"org"`，即 `Project.calendar`）。
pub fn build_calendar(req: &ScheduleRequest) -> Calendar {
    let mut working_days: Vec<u8> = Vec::new();
    // utf8proj 约定：0 = Sunday … 6 = Saturday（chrono num_days_from_sunday）。
    for bit in 0..7u8 {
        if req.calendar.workdays_mask & (1 << bit) != 0 {
            // bit0=周一（掩码约定）→ 周一在 utf8proj 中为 1。
            working_days.push((bit + 1) % 7);
        }
    }
    if working_days.is_empty() {
        // 掩码全零的退化输入：退回 Mon–Fri，防 CPM 零工作日报错。
        working_days = vec![1, 2, 3, 4, 5];
    }
    Calendar {
        id: "org".into(),
        name: "org".into(),
        working_hours: vec![TimeRange {
            start: req.calendar.workday_start,
            end: req.calendar.workday_end,
        }],
        working_days,
        holidays: Vec::new(),
        exceptions: Vec::new(),
    }
}

/// 成员容量 → utf8proj `Resource`。
///
/// capacity 语义：1.0 = 单任务占满一天（同成员两任务同日 = 2.0 > 1.0 →
/// 过载 → leveling 延迟其一）。**下限钳到 1.0**：0.9.1 的
/// `ResourceTimeline::find_available_slot` 对 `单任务 units(1.0) > capacity`
/// 的资源会无限后移搜索日期（挂死），因此「日容量 < 日历窗」的成员在
/// 日粒度层按满负荷表示，其精确分钟上限由 Slot Packer 的 `day_minutes`
/// 压制；capacity > 1（如 1080/540 = 2.0）原样保留 = 允许并行车道。
fn build_resources(
    req: &ScheduleRequest,
    calendar_minutes_per_day: f64,
) -> Vec<utf8proj_core::Resource> {
    req.members
        .iter()
        .map(|m| {
            let raw = if calendar_minutes_per_day > 0.0 {
                m.daily_capacity_minutes.max(0) as f64 / calendar_minutes_per_day
            } else {
                1.0
            };
            utf8proj_core::Resource::new(member_resource_id(&m.member_id))
                .name(m.name.clone())
                .capacity(raw.max(1.0) as f32)
        })
        .collect()
}

/// 构建完整 `Project`（纯函数，无副作用）。
pub fn build_project(req: &ScheduleRequest) -> BuiltProject {
    let calendar = build_calendar(req);
    let mut project = Project::new(req.org_name.clone());
    project.start = req.schedule_from;
    project.status_date = Some(req.now.date());
    project.calendar = calendar.id.clone();
    project.attributes.insert(
        "timezone".into(),
        req.timezone.clone(),
    );
    project.calendars = vec![calendar.clone()];
    project.resources = build_resources(req, calendar.hours_per_day() * 60.0);
    // 未登记成员的兜底资源（capacity 1.0）：保证 leveling 时间线存在且
    // `find_available_slot` 可满足（未知资源静默跳过会丢失过载检测）。
    let known: std::collections::HashSet<String> = project
        .resources
        .iter()
        .map(|r| r.id.clone())
        .collect();
    for t in &req.tasks {
        if let Some(a) = t.assignee {
            let key = member_resource_id(&a);
            if !known.contains(&key) {
                project.resources.push(
                    utf8proj_core::Resource::new(key.clone())
                        .name(format!("未登记成员 {a}"))
                        .capacity(1.0),
                );
            }
        }
    }

    // 参与求解的活跃任务：非完成态且剩余工期 > 0。
    let active: Vec<&crate::model::SchedTask> = req
        .tasks
        .iter()
        .filter(|t| {
            use kejian_core::enums::TaskStatus as S;
            !matches!(t.status, S::Done | S::Dropped)
        })
        .collect();

    let mut key_to_id = HashMap::new();
    let mut id_to_key = HashMap::new();
    let mut skipped_done = Vec::new();
    let mut skipped_zero_remaining = Vec::new();

    for t in &active {
        let key = task_key(&t.task_id);
        key_to_id.insert(key.clone(), t.task_id);
        id_to_key.insert(t.task_id, key);
    }

    for t in active {
        if t.remaining_minutes() <= 0 {
            skipped_zero_remaining.push(t.task_id);
            continue;
        }
        let mut task = Task::new(task_key(&t.task_id)).name(t.title.clone());
        task.effort = Some(Duration::minutes(t.remaining_minutes() as i64));
        // 已记工时扣减：显式剩余优先于 complete% 线性推导（RFC-0004 语义）。
        task.explicit_remaining = Some(Duration::minutes(t.remaining_minutes() as i64));
        task.priority = t.priority.clamp(0, 1000) as u32;
        let pct = t.percent_complete();
        if pct > 0 {
            task.complete = Some(pct as f32);
        }
        if let Some(deadline) = t.deadline {
            task.constraints.push(TaskConstraint::FinishNoLaterThan(deadline));
        }
        if let Some(assignee) = t.assignee {
            task.assigned.push(utf8proj_core::ResourceRef {
                resource_id: member_resource_id(&assignee),
                units: 1.0,
            });
        }
        for dep in &t.deps {
            // 指向已完成/被排除任务的边不进入 DAG（历史不约束未来）。
            if let Some(pred_key) = id_to_key.get(&dep.predecessor_id) {
                task.depends.push(Dependency {
                    predecessor: pred_key.clone(),
                    dep_type: match dep.dep_type {
                        kejian_core::enums::DepType::Fs => DependencyType::FinishToStart,
                        kejian_core::enums::DepType::Ss => DependencyType::StartToStart,
                        kejian_core::enums::DepType::Ff => DependencyType::FinishToFinish,
                        kejian_core::enums::DepType::Sf => DependencyType::StartToFinish,
                    },
                    lag: if dep.lag_minutes != 0 {
                        Some(Duration::minutes(dep.lag_minutes as i64))
                    } else {
                        None
                    },
                });
            }
        }
        project.tasks.push(task);
    }

    for t in &req.tasks {
        use kejian_core::enums::TaskStatus as S;
        if matches!(t.status, S::Done | S::Dropped) {
            skipped_done.push(t.task_id);
        }
    }

    BuiltProject {
        project,
        key_to_id,
        id_to_key,
        calendar,
        skipped_done,
        skipped_zero_remaining,
    }
}

/// 将 utf8proj 消息文本中出现的任务键反解为 UUID（诊断透传定位用；
/// 键由本模块生成，`t_<hex32>` 不会与资源键 `m_*` 混淆）。
pub fn resolve_task_ids_in_message(
    message: &str,
    key_to_id: &HashMap<String, Id>,
) -> Vec<Id> {
    let mut ids: Vec<Id> = key_to_id
        .iter()
        .filter(|(k, _)| message.contains(k.as_str()))
        .map(|(_, v)| *v)
        .collect();
    ids.sort();
    ids
}

/// chrono 日期工具：一周第几天（周一=0），供日历映射测试复用。
pub fn weekday_index_monday_zero(date: NaiveDate) -> u32 {
    date.weekday().num_days_from_monday()
}
