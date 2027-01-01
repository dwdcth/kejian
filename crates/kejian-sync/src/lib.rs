//! `kejian-sync`：双向增量同步内核（SPEC §5.1）。
//!
//! 模块总览：
//! - [`entities`]：本 crate 自有的四张同步表 SeaORM 实体（`change_log` /
//!   `sync_state` / `sync_conflicts` / `sync_base_snapshots`）与 SQLite DDL。
//!   业务实体表（notes/tasks/…）由 `kejian-core::entities` 提供，本 crate
//!   通过 [`engine::EntityApplier`] 回调注入，不直接依赖。
//! - [`change_log`]：变更日志追加（单调 `sync_seq` 分配 + `SyncEvent` 广播）
//!   与游标拉取（笔记可见性过滤 + 分页）。
//! - [`merge`]：字段级 3-way 合并纯函数与文本行级 diff（自实现 LCS）。
//! - [`conflict`]：`sync_conflicts` 三方快照持久化、裁决落库、UI diff 结构。
//! - [`engine`]：push 协议内核——RBAC 校验、版本比对、自动合并 / 冲突 /
//!   拒绝三态裁决、墓碑软删。
//! - [`events`]：`tokio::sync::broadcast` 包装的 `SyncEventBus`。
//! - [`client`]：`SyncClient` trait + 本地回环客户端 + 可注入传输的 HTTP
//!   客户端（不直接依赖任何 HTTP 库）。

pub mod applier;
pub mod change_log;
pub mod client;
pub mod conflict;
pub mod engine;
pub mod entities;
pub mod events;
pub mod merge;

pub use applier::{
    ai_provider_payload, is_valid_sync_entity, note_entity_ref_payload, note_payload,
    project_payload, publish_dirty_server_entities, setting_payload, sync_write_permission,
    task_dependency_payload, task_payload, time_entry_payload, CoreEntityApplier,
};
pub use change_log::{
    compute_remote_sync_status, compute_sync_inventory, upsert_sync_state_full, NewChange,
    MAX_PULL_LIMIT,
};
pub use client::{
    apply_pulled, apply_pulled_with_applier, build_push_request, stage_local_edit, HttpRequest,
    HttpResponse, HttpSyncClient, HttpTransport, LoopbackClient, RemoteMe, RemoteMembership,
    RemoteOrgSummary, RemoteUser, SyncClient,
};
pub use conflict::{
    diff_for_ui, mark_local_conflict_resolved, reconcile_local_open_conflicts, record_conflict,
    resolve_conflict, upsert_remote_conflict, ConflictDiffUi, UiFieldDiff, UiTextHunk,
};
pub use engine::{load_server_state, push_changes, ApplyContext, EntityApplier, ServerState};
pub use events::SyncEventBus;
pub use merge::{
    merge_fields, merge_payloads, text_merge, ConflictHunk, ConflictMark,
};
