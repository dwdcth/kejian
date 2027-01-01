//! `kejian-core`：领域模型、SeaORM 实体与迁移、RBAC、solidtime 业务服务、
//! 组织级并行计时策略与双口径聚合、QuickCapture Short Syntax 解析、
//! `KejianBackend` 统一门面。
//!
//! ## 冻结公共契约（M0 定稿，Wave 1 全体子代理共享，不得修改）
//! - [`error`]：`KejianError` / `KejianResult`——全部 crate 的统一错误面。
//! - [`enums`]：`TaskStatus` / `NoteVisibility` / `EntityType` / `DepType` /
//!   `ConflictStatus` / `NoteFormat`——与实体列的字符串形态一一对应。
//! - [`contracts`]：同步信封（`ChangeRecord`/`PushRequest`/`PullResponse`/
//!   `SyncEvent`/`Resolution`）、D13 指令（`NoteDirective`/`AnchorId`）、
//!   AI 工具（`Tool`/`ToolContext`/`RiskLevel`/`PendingAction`）。
//! - [`entities`]：SeaORM 实体（M1 已填充：solidtime 全量 + SPEC §4 扩展）。
//!
//! ## M1 实现模块
//! - 数据层：[`entities`] / [`migration`]（M0001/M0002 语义保留 +
//!   M0003 同步列/扩展列 + M0004 新表）；
//! - 业务服务：[`repository`] / [`permissions`] / [`auth`] / [`audit`] /
//!   [`oauth`] / [`twofactor`] / [`mail`] / [`storage`] / [`scheduler`] /
//!   [`session`] / [`config`] / [`requests`] / [`resources`] /
//!   [`db_enums`]；
//! - 领域扩展：[`aggregation`]（双口径聚合）、[`timer`]（并行计时策略 +
//!   lane 归并）、[`short_syntax`]、[`dag`]（依赖环检测）；
//! - 门面：[`backend::KejianBackend`]。

pub mod aggregation;
pub mod audit;
pub mod auth;
pub mod backend;
pub mod config;
pub mod contracts;
pub mod dag;
pub mod db_enums;
pub mod entities;
pub mod enums;
pub mod error;
pub mod gamification;
pub mod mail;
pub mod migration;
pub mod nl_time;
pub mod oauth;
pub mod permissions;
pub mod recurrence;
pub mod repository;
pub mod requests;
pub mod resources;
pub mod scheduler;
pub mod session;
pub mod short_syntax;
pub mod storage;
pub mod timeline_colors;
pub mod timer;
pub mod twofactor;

pub use contracts::{
    note_entity_ref_id, AnchorId, ChangeRecord, ConflictPayload, ConflictRecord, DirectiveKind,
    EntityLineChange, EntityLineUpdate, Id, Ms, NoteDirective, NoteDirectiveText, PendingAction,
    PullResponse, PushOutcome, PushRequest, PushResult, RemoteSyncStatus, Resolution, RiskLevel,
    SyncEvent, SyncInventory, SyncOp, TimeRange, Tool, ToolContext, Ts,
};
pub use enums::{ConflictStatus, DepType, EntityType, NoteFormat, NoteVisibility, TaskStatus};
pub use error::{KejianError, KejianResult};
