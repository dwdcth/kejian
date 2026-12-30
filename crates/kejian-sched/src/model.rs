//! 排班输入/输出模型（与 DB 解耦的纯数据）+ `ScheduleStore` 注入 trait。
//!
//! `ScheduleRequest` 由上层（M5/M6 的 SeaORM 适配层）从
//! `organizations`/`tasks`/`task_dependencies`/`resource_calendars`/
//! `member_leaves`/`fixed_events` 装配；本 crate 只做纯计算。

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};
use kejian_core::contracts::Id;
use kejian_core::enums::{DepType, TaskStatus};
use kejian_core::error::KejianResult;

/// 时间块粒度（分钟）。所有计划块起止与剩余工期都对齐到 15 分钟栅格。
pub const SLOT_MINUTES: i32 = 15;

/// 一天内的 15 分钟槽位数（96）。
pub const SLOTS_PER_DAY: usize = 96;

// ---------------------------------------------------------------- 输入模型

/// 组织工作日历（`organizations.workdays_mask/workday_start/workday_end`）。
///
/// `workdays_mask` 位约定：**bit0 = 周一 … bit6 = 周日**（默认 `0b0011_1111`
/// = Mon–Fri）；`workday_start/end` 为当日 00:00 起的分钟数（如 540/1080
/// 对应 09:00–18:00）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCalendar {
    pub workdays_mask: u8,
    pub workday_start: u16,
    pub workday_end: u16,
}

impl Default for WorkCalendar {
    fn default() -> Self {
        Self {
            workdays_mask: 0b0011_1111, // Mon–Fri
            workday_start: 9 * 60,
            workday_end: 18 * 60,
        }
    }
}

impl WorkCalendar {
    /// 该日期是否工作日（仅按掩码，不含成员请假——请假属于成员维度）。
    pub fn is_workday(&self, date: NaiveDate) -> bool {
        let idx = date.weekday().num_days_from_monday() as u8; // Mon=0 … Sun=6
        self.workdays_mask & (1 << idx) != 0
    }

    /// 工作日窗口时长（分钟）；起止倒挂时为 0。
    pub fn workday_span_minutes(&self) -> i32 {
        (self.workday_end as i32 - self.workday_start as i32).max(0)
    }

    /// 截止日的最后可行完成时刻（截止日工作日窗末；窗口无效则当日最后一刻）。
    pub fn deadline_end(&self, deadline: NaiveDate) -> NaiveDateTime {
        let end = self
            .workday_end
            .max(self.workday_start)
            .min(24 * 60) as u32;
        let t = NaiveTime::from_num_seconds_from_midnight_opt(end * 60, 0)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(23, 59, 59).expect("valid time"));
        deadline.and_time(t)
    }
}

/// 成员容量（`resource_calendars` 聚合出的每人每日可用工作分钟数）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberCapacity {
    pub member_id: Id,
    pub name: String,
    /// 每日可投入工作分钟（默认 480 = 8h）。
    pub daily_capacity_minutes: i32,
}

/// 请假区间（`member_leaves`，org 本地墙钟）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaveInterval {
    pub member_id: Id,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    #[serde(default)]
    pub reason: Option<String>,
}

/// 固定日程/会议块（`fixed_events`）。`member_id = None` 表示全员阻塞。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedEvent {
    pub member_id: Option<Id>,
    pub title: String,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
}

/// `TaskDep` 的 JSON 影子（`dep_type` 为字符串列值形态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TaskDepShadow {
    predecessor_id: Id,
    dep_type: String,
    lag_minutes: i32,
}

/// 解析 `DepType` 列值（`FS`/`SS`/`FF`/`SF`）。
pub fn parse_dep_type(s: &str) -> Option<DepType> {
    match s {
        "FS" => Some(DepType::Fs),
        "SS" => Some(DepType::Ss),
        "FF" => Some(DepType::Ff),
        "SF" => Some(DepType::Sf),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDep {
    pub predecessor_id: Id,
    pub dep_type: DepType,
    pub lag_minutes: i32,
}

impl Serialize for TaskDep {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        TaskDepShadow {
            predecessor_id: self.predecessor_id,
            dep_type: self.dep_type.as_str().to_string(),
            lag_minutes: self.lag_minutes,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TaskDep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let shadow = TaskDepShadow::deserialize(deserializer)?;
        let dep_type = parse_dep_type(&shadow.dep_type).ok_or_else(|| {
            serde::de::Error::unknown_variant(&shadow.dep_type, &["FS", "SS", "FF", "SF"])
        })?;
        Ok(TaskDep {
            predecessor_id: shadow.predecessor_id,
            dep_type,
            lag_minutes: shadow.lag_minutes,
        })
    }
}

/// 参与排班的任务（`tasks` 表排班相关列的投影）。
///
/// `status` 复用冻结枚举 [`TaskStatus`]（无 serde 实现），serde 手工实现
/// 为字符串列值形态（`"todo"`/`"doing"`/`"done"`/`"dropped"`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedTask {
    pub task_id: Id,
    pub title: String,
    pub status: TaskStatus,
    /// 预估工时（分钟，可空）。
    pub estimate_minutes: Option<i32>,
    /// 计划总工期（分钟，可空；缺省回落 `estimate_minutes`）。
    pub duration_minutes: Option<i32>,
    /// 已完成实际工时（关联 `time_entries` 聚合，分钟）。
    pub minutes_spent: i32,
    /// 求解器竞争消解优先级（越大越先排）。
    pub priority: i32,
    /// 硬截止（日粒度）。
    pub deadline: Option<NaiveDate>,
    pub assignee: Option<Id>,
    pub deps: Vec<TaskDep>,
    /// 手动拖拽锁定（重算保护：预览不产生其变更、apply 拒绝）。
    pub schedule_pinned: bool,
    /// 既有计划块（旧值，进入预览 diff 的 `old_*`）。
    pub scheduled_start: Option<NaiveDateTime>,
    pub scheduled_end: Option<NaiveDateTime>,
}

/// `SchedTask` 的 JSON 影子（`status` 为字符串列值形态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SchedTaskShadow {
    task_id: Id,
    title: String,
    status: String,
    estimate_minutes: Option<i32>,
    duration_minutes: Option<i32>,
    minutes_spent: i32,
    priority: i32,
    deadline: Option<NaiveDate>,
    assignee: Option<Id>,
    deps: Vec<TaskDep>,
    schedule_pinned: bool,
    scheduled_start: Option<NaiveDateTime>,
    scheduled_end: Option<NaiveDateTime>,
}

impl Serialize for SchedTask {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SchedTaskShadow {
            task_id: self.task_id,
            title: self.title.clone(),
            status: self.status.as_str().to_string(),
            estimate_minutes: self.estimate_minutes,
            duration_minutes: self.duration_minutes,
            minutes_spent: self.minutes_spent,
            priority: self.priority,
            deadline: self.deadline,
            assignee: self.assignee,
            deps: self.deps.clone(),
            schedule_pinned: self.schedule_pinned,
            scheduled_start: self.scheduled_start,
            scheduled_end: self.scheduled_end,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SchedTask {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = SchedTaskShadow::deserialize(deserializer)?;
        let status = TaskStatus::parse(&s.status).ok_or_else(|| {
            serde::de::Error::unknown_variant(
                &s.status,
                &["todo", "doing", "done", "dropped"],
            )
        })?;
        Ok(SchedTask {
            task_id: s.task_id,
            title: s.title,
            status,
            estimate_minutes: s.estimate_minutes,
            duration_minutes: s.duration_minutes,
            minutes_spent: s.minutes_spent,
            priority: s.priority,
            deadline: s.deadline,
            assignee: s.assignee,
            deps: s.deps,
            schedule_pinned: s.schedule_pinned,
            scheduled_start: s.scheduled_start,
            scheduled_end: s.scheduled_end,
        })
    }
}

impl SchedTask {
    pub fn new(task_id: Id, title: impl Into<String>) -> Self {
        Self {
            task_id,
            title: title.into(),
            status: TaskStatus::Todo,
            estimate_minutes: None,
            duration_minutes: None,
            minutes_spent: 0,
            priority: 500,
            deadline: None,
            assignee: None,
            deps: Vec::new(),
            schedule_pinned: false,
            scheduled_start: None,
            scheduled_end: None,
        }
    }

    /// 计划总工期（`duration_minutes` 优先，回落 `estimate_minutes`，皆无为 0）。
    pub fn planned_minutes(&self) -> i32 {
        self.duration_minutes
            .or(self.estimate_minutes)
            .unwrap_or(0)
            .max(0)
    }

    /// 剩余工期 = 计划总工期 − 已记实际工时（下限 0）。
    pub fn remaining_minutes(&self) -> i32 {
        (self.planned_minutes() - self.minutes_spent.max(0)).max(0)
    }

    /// 完成度百分比（0–100，按已记工时/计划工期线性）。
    pub fn percent_complete(&self) -> u8 {
        let planned = self.planned_minutes();
        if planned <= 0 {
            0
        } else {
            ((self.minutes_spent.max(0) as f64 / planned as f64) * 100.0).clamp(0.0, 100.0) as u8
        }
    }
}

/// 排班请求（`ScheduleStore::load_request` 的产物）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRequest {
    pub org_id: Id,
    pub org_name: String,
    /// IANA 时区名（信息性；本 crate 内部一律 org 本地墙钟）。
    pub timezone: String,
    pub calendar: WorkCalendar,
    pub members: Vec<MemberCapacity>,
    pub leaves: Vec<LeaveInterval>,
    pub fixed_events: Vec<FixedEvent>,
    /// 仅活跃任务（`done`/`dropped` 由装载层过滤）。
    pub tasks: Vec<SchedTask>,
    /// 排班起点日期（utf8proj `Project.start`，通常今天）。
    pub schedule_from: NaiveDate,
    /// 当前时刻（org 本地墙钟；计划块不早于它）。
    pub now: NaiveDateTime,
    /// Slot Packer 搜索视野（日历日数，防死循环）。
    pub horizon_days: u16,
}

impl ScheduleRequest {
    /// 基础构造（默认日历/视野 60 天/UTC 时间零点，测试与上层按需覆盖）。
    pub fn new(org_id: Id, org_name: impl Into<String>) -> Self {
        Self {
            org_id,
            org_name: org_name.into(),
            timezone: "UTC".into(),
            calendar: WorkCalendar::default(),
            members: Vec::new(),
            leaves: Vec::new(),
            fixed_events: Vec::new(),
            tasks: Vec::new(),
            schedule_from: NaiveDate::from_ymd_opt(2026, 1, 5).expect("valid date"),
            now: NaiveDate::from_ymd_opt(2026, 1, 5)
                .expect("valid date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight is valid"),
            horizon_days: 60,
        }
    }

    /// 按 id 查任务。
    pub fn task(&self, id: &Id) -> Option<&SchedTask> {
        self.tasks.iter().find(|t| &t.task_id == id)
    }

    /// 按 id 查成员容量。
    pub fn member(&self, id: &Id) -> Option<&MemberCapacity> {
        self.members.iter().find(|m| &m.member_id == id)
    }
}

// ---------------------------------------------------------------- 输出模型

/// 诊断严重级别（对齐 utf8proj `Severity` 的四档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Hint,
    Info,
}

impl DiagnosticSeverity {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Hint => "hint",
            Self::Info => "info",
        }
    }
}

/// 透传/合成的排班诊断（utf8proj 原码保留：L001–L004、W004、E003 等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedDiagnostic {
    /// 原码（如 `"L001"`/`"W004"`/`"E003"`）。
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
    /// 关联任务（UUID；无法结构化定位时为空）。
    pub task_ids: Vec<Id>,
}

/// 单任务计划块变更（预览 diff 的最小单元）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskScheduleChange {
    pub task_id: Id,
    pub old_start: Option<NaiveDateTime>,
    pub old_end: Option<NaiveDateTime>,
    pub new_start: Option<NaiveDateTime>,
    pub new_end: Option<NaiveDateTime>,
    pub assignee: Option<Id>,
}

/// `Scheduler::preview` 的结果（纯函数产物，无副作用）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SchedulePreview {
    /// 未锁定任务的新旧计划块对比（锁定任务绝不出现在此）。
    pub changes: Vec<TaskScheduleChange>,
    pub warnings: Vec<String>,
    pub diagnostics: Vec<SchedDiagnostic>,
    /// CPM 关键路径（任务 id 有序链）。
    pub critical_path: Vec<Id>,
    /// 无法排入的任务及原因（容量不足/依赖过晚/日历排除…）。
    pub unscheduled: Vec<(Id, String)>,
}

// ---------------------------------------------------------------- 存储注入

/// 排班存储抽象（M5/M6 由 SeaORM 适配层实现；测试用内存 mock）。
///
/// 事务契约：`apply_changes` 与 `append_change_log` 由实现方在同一事务内
/// 执行（本 crate 在 [`crate::service::Scheduler::apply`] 里做调用方保护：
/// 锁定块断言通过后才依次调用两者）。
pub trait ScheduleStore: Send + Sync {
    /// 装配某组织的排班请求（活跃任务/依赖/日历/请假/固定日程/锁定块）。
    fn load_request(&self, org_id: Id) -> impl std::future::Future<Output = KejianResult<ScheduleRequest>> + Send;
    /// 只更新未锁定任务的 `scheduled_start/end`（锁定任务由调用方断言排除）。
    fn apply_changes(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
    ) -> impl std::future::Future<Output = KejianResult<()>> + Send;
    /// 写入 `change_log`（含审计摘要）。
    fn append_change_log(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
        summary: &str,
    ) -> impl std::future::Future<Output = KejianResult<()>> + Send;
}
