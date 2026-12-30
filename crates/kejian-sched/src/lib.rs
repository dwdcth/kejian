//! `kejian-sched`：自动排班 crate（SPEC §5.3，D5）。
//!
//! 架构（utf8proj 0.9.1 日粒度 CPM + 自研 15 分钟 Slot Packer 薄层）：
//! - [`model`]：与 DB 解耦的纯数据模型（`ScheduleRequest` / `SchedulePreview`）
//!   与 [`model::ScheduleStore`] 注入 trait（M5/M6 由上层接 SeaORM 实现）。
//! - [`builder`]：`ScheduleRequest → utf8proj_core::Project` 映射
//!   （任务→activity，FS/SS/FF/SF+lag→dependency，容量/日历→resource/calendar）。
//! - [`solver`]：`utf8proj_solver` CPM + `level_resources` 资源平衡，
//!   关键路径/时差结果与 L001–L004 等诊断码透传为 [`model::SchedDiagnostic`]。
//! - [`packer`]：自研 `SlotPacker`——15 分钟粒度时间块装箱（工作日历/请假/
//!   固定日程/锁定块/已记工时/容量并行/截止不可行分类），纯函数可测。
//! - [`service`]：`Scheduler::preview`（纯函数）与 `Scheduler::apply`
//!   （锁定块保护断言 + store 事务写回 + change_log）。
//! - [`export`]：`.proj` DSL 文本导出（utf8proj 原生语法，供外部工具回读）。
//!
//! 时间语义：本 crate 全部使用组织本地墙钟 `NaiveDateTime`（无时区换算）；
//! UTC ↔ 本地的换算由上层（`kejian-core`/`kejian-server`）在装载 `ScheduleRequest`
//! 时按 `org.timezone` 完成。

pub mod builder;
pub mod export;
pub mod model;
pub mod packer;
pub mod service;
pub mod solver;

pub use builder::{build_project, BuiltProject};
pub use export::export_proj;
pub use model::{
    parse_dep_type, DiagnosticSeverity, FixedEvent, LeaveInterval, MemberCapacity, SchedDiagnostic,
    SchedTask, SchedulePreview, ScheduleRequest, ScheduleStore, TaskDep, TaskScheduleChange,
    WorkCalendar, SLOTS_PER_DAY, SLOT_MINUTES,
};
pub use packer::{pack, PackerOutcome, Placement};
pub use service::Scheduler;
pub use solver::{solve, SolveOutcome};
