//! 跨 crate 契约类型（M0 冻结：仅类型/DTO，零业务实现）。
//!
//! 消费方：`kejian-sync`（同步信封与冲突）、`kejian-notes`（D13 指令）、
//! `kejian-ai`（工具注册表）、`kejian-server`/`kejian-ui`（展示层）。
//! 实现模块（`short_syntax`/`dag`/`aggregation`/`merge`…）**产出与消费**
//! 这里的类型，不得另立同名结构。
//! **Wave 1 子代理不得修改本文件。**

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use uuid::Uuid;

// ---------------------------------------------------------------- 基础别名

/// 业务主键（UUID v4）。
pub type Id = Uuid;

const NOTE_ENTITY_REF_NS: Uuid = Uuid::from_u128(0x7c8e_4a31_9d2f_4b5c_a103_e9b8_7d65_4321);

/// 根据 `(organization_id, anchor_id)` 生成跨设备一致的 `note_entity_refs` 确定性主键（UUIDv5）。
pub fn note_entity_ref_id(organization_id: Id, anchor_id: &str) -> Id {
    Uuid::new_v5(
        &NOTE_ENTITY_REF_NS,
        format!("{organization_id}:{anchor_id}").as_bytes(),
    )
}
/// UTC 时间戳。
pub type Ts = DateTime<Utc>;
/// 毫秒级 Unix 时间（与 fdl_core `Commit::time_ms` 同基）。
pub type Ms = i64;

// ---------------------------------------------------------------- 同步信封

/// 变更操作（`change_log.op`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncOp {
    Upsert,
    Delete,
}

/// 一条已确认的变更（`change_log` 行 / push 单条 / pull 返回项）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeRecord {
    /// 服务端单调序号（本地未推送为 0）。
    pub seq: i64,
    pub organization_id: Id,
    pub entity_type: String,
    pub entity_id: Id,
    pub op: SyncOp,
    /// 乐观并发版本（每次实质修改 +1）。**语义按方向**：
    /// - push 载荷：客户端修改前所见的服务端版本（即 base_version），
    ///   服务端以它与当前值比对，分叉则走 3-way 合并/冲突；
    /// - pull 载荷：服务端应用后的新版本（与 `PushOutcome::new_version` 一致）。
    pub version: i64,
    pub changed_at: Ts,
    pub device_id: String,
    pub actor_user_id: Option<Id>,
    /// 实体全量 JSON（墓碑删除时为 `null` 或最小载荷）。
    pub payload_json: serde_json::Value,
}

/// pull 分页应答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullResponse {
    pub changes: Vec<ChangeRecord>,
    pub next_seq: i64,
    pub has_more: bool,
}

/// push 请求体。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushRequest {
    pub device_id: String,
    pub organization_id: Id,
    pub changes: Vec<ChangeRecord>,
}

/// push 应答：逐条结果（有序对应请求 `changes`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushOutcome {
    /// 服务端分配的新 `sync_seq`（应用成功才有）。
    pub applied_seq: Option<i64>,
    pub new_version: Option<i64>,
    pub result: PushResult,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum PushResult {
    Applied,
    /// 版本分叉且字段级 3-way 合并已完成（部分字段自动采纳）。
    Merged,
    /// 冲突已持久化到 `sync_conflicts`（绝不静默丢数据）。
    Conflict(ConflictPayload),
    /// RBAC 越权 / 墓碑已存在 / 环依赖等被拒绝。
    Rejected(String),
}

/// 冲突载荷（`sync_conflicts` 行 / `KejianError::SyncConflict`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictPayload {
    pub id: Id,
    pub organization_id: Id,
    pub entity_type: String,
    pub entity_id: Id,
    pub base_json: Option<serde_json::Value>,
    pub local_json: serde_json::Value,
    pub remote_json: serde_json::Value,
    /// 同字段双边修改的字段名清单（笔记正文为 `"body"`）。
    pub conflict_fields: Vec<String>,
    pub status: String,
}

/// 类型别名：`kejian-sync::conflict` 直接持久化/返回此结构。
pub type ConflictRecord = ConflictPayload;

/// 冲突裁决指令（`POST /api/v1/sync/conflicts/{id}/resolve`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resolution {
    KeepLocal,
    KeepRemote,
    /// 字段级勾选合并：`fields` 覆盖合并结果；笔记正文可手工给全文。
    Merge {
        fields: serde_json::Map<String, serde_json::Value>,
        note_body: Option<String>,
    },
}

/// SSE 实时事件（`GET /events`；`SyncEventBus` 广播）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncEvent {
    pub organization_id: Id,
    pub seq: i64,
    pub entity_type: String,
    pub entity_id: Id,
    pub op: SyncOp,
}

/// 单端可同步实体统计（基于 12 张可同步业务表 `COUNT(*)` 聚合，零正文读取）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncInventory {
    pub total: u64,
    pub synced: u64,
    pub pending_push: u64,
    pub notes: u64,
    pub tasks: u64,
    pub projects: u64,
    pub time_entries: u64,
    pub other: u64,
}

/// 远端同步状态与统计（`GET /api/v1/sync/status`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSyncStatus {
    pub organization_id: Id,
    pub inventory: SyncInventory,
    pub latest_seq: i64,
    pub pending_pull_changes: u64,
    pub open_conflicts: u64,
}

// ---------------------------------------------------------------- D13 笔记指令

/// 行尾锚点：`^t_<8hex>`（任务）或 `^e_<8hex>`（工时），per-org 唯一。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AnchorId(pub String);

impl AnchorId {
    pub fn is_task(&self) -> bool {
        self.0.starts_with("^t_")
    }
    pub fn is_time_entry(&self) -> bool {
        self.0.starts_with("^e_")
    }
}

/// 时间范围（`@time` 工时行 / 时间块）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// Short Syntax 解析结果（`kejian-core::short_syntax` 产出；D13 任务行复用）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NoteDirectiveText {
    /// 去除语法标记后的自然语言标题/描述。
    pub title: String,
    /// `+项目`（支持中英文加号）。
    pub project: Option<String>,
    /// `#tag` 列表（去掉 # 本身）。
    pub tags: Vec<String>,
    /// `30m` / `1h30m` / `1:30` 估时（分钟）。
    pub estimate_minutes: Option<i32>,
    /// `@今天` / `@明天` / `@YYYY-MM-DD` / `@周X`。
    pub date: Option<NaiveDate>,
    /// `!YYYY-MM-DD` 或 `!今天` 截止。
    pub deadline: Option<NaiveDate>,
    /// `@time HH:MM-HH:MM` 或 `@time @45m`（仅工时行）。
    pub time: Option<TimeRange>,
}

/// 一条从笔记中提取的指令（D13）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteDirective {
    /// 0-based 行号。
    pub line_no: usize,
    /// 行原文（未剥锚点）。
    pub raw_line: String,
    /// 已有锚点（幂等关联键；None = 新行待创建实体）。
    pub anchor: Option<AnchorId>,
    pub kind: DirectiveKind,
    pub text: NoteDirectiveText,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DirectiveKind {
    /// `- [ ]` / `- [x]` 任务行。
    Task { done: bool },
    /// `- @time ...` 工时行。
    TimeEntry,
}

/// D13 同步引擎的实体回写指令（`update_note_line_from_entity` 的入参载荷）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntityLineUpdate {
    pub anchor: AnchorId,
    pub entity_type: String,
    pub entity_id: Id,
    pub change: EntityLineChange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntityLineChange {
    /// 任务完成态翻转（`- [ ]` ↔ `- [x]`）。
    TaskDone { done: bool },
    /// 工时停表回填（更新胶囊显示的时长/范围）。
    TimeEntryDuration { range: TimeRange, seconds: i64 },
}

// ---------------------------------------------------------------- AI 工具契约

/// 工具风险分层（D8：读直通 / 写低风险白名单可放 / 写高必须确认卡片）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Read,
    WriteLow,
    WriteHigh,
}

/// 工具调用上下文（RBAC + org 隔离的最小集）。
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub organization_id: Id,
    pub user_id: Id,
    pub db: sea_orm::DatabaseConnection,
}

/// `Tool::call` 的返回 future（`DatabaseConnection` 是异步的；同步签名会在
/// tokio 运行时内被迫 `block_on` 而 panic）。实现方直接 `async move { ... }`
/// 并 `Box::pin`。
pub type ToolFuture<'a> =
    Pin<Box<dyn Future<Output = crate::error::KejianResult<serde_json::Value>> + Send + 'a>>;

/// 统一工具接口（`kejian-ai::ToolRegistry` 注册项）。
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn risk(&self) -> RiskLevel;
    /// JSON Schema（MCP `tools/list` 暴露）。
    fn args_schema(&self) -> serde_json::Value;
    /// 执行（实现方负责 RBAC 校验与 `org_id` 过滤）。
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: serde_json::Value) -> ToolFuture<'a>;
}

/// 待人工确认的写操作卡片（`ai_pending_actions`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingAction {
    pub id: Id,
    pub organization_id: Id,
    pub session_id: Id,
    pub tool_name: String,
    pub args_json: serde_json::Value,
    /// 变更预览（人类可读 diff）。
    pub preview_json: serde_json::Value,
    pub status: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn push_result_serde_roundtrip_all_variants() {
        let conflict = ConflictPayload {
            id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
            entity_type: "task".into(),
            entity_id: Uuid::new_v4(),
            base_json: None,
            local_json: serde_json::json!({"name": "a"}),
            remote_json: serde_json::json!({"name": "b"}),
            conflict_fields: vec!["name".into()],
            status: "open".into(),
        };
        for variant in [
            PushResult::Applied,
            PushResult::Merged,
            PushResult::Conflict(conflict),
            PushResult::Rejected("forbidden".into()),
        ] {
            let encoded = serde_json::to_string(&variant).expect("serialize PushResult");
            let decoded: PushResult = serde_json::from_str(&encoded).expect("deserialize PushResult");
            assert_eq!(decoded, variant);
        }
    }
}
