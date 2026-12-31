//! 统一 AI / MCP `ToolRegistry`（30 工具：Read 13 + WriteLow 9 + WriteHigh 8）。
//!
//! 安全不变量（每个工具强制执行）：
//! 1. 必须校验 `ctx.user_id` 是 `ctx.organization_id` 的活跃成员，并通过
//!    `kejian_core::auth::require` / `require_permission` 校验 `permissions.rs` 的精确权限串；
//! 2. 一切读写强制过滤 `organization_id == ctx.organization_id` 且 `deleted_at IS NULL`；
//! 3. 严禁采信 `args` 中伪造的 `organization_id` / `user_id` / `_confirmed` 字段；
//! 4. `notes` 读写及冲突查询/裁决在 `visibility == "private"` 时强制 `author_id == ctx.user_id`；
//! 5. `resolve_conflict` 统一走 `kejian_sync::conflict::resolve_conflict_scoped`；
//! 6. `add_dependency` 经 `KejianBackend::add_dependency` 调用 `kejian_core::dag::ensure_acyclic`；
//! 7. `apply_schedule` 经 `Scheduler::apply` 严格保护 `schedule_pinned` 任务。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait, Unchanged,
};
use serde_json::{Value, json};
use kejian_core::audit::{self, AuditEntry};
use kejian_core::auth;
use kejian_core::backend::KejianBackend;
use kejian_core::contracts::{Id, Resolution, RiskLevel, SyncOp, Tool, ToolContext, ToolFuture};
use kejian_core::dag::NodeRef;
use kejian_core::db_enums::WeekdayEnum;
use kejian_core::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use kejian_core::entities::{
    clients, fixed_events, member_leaves, members, organizations, projects, resource_calendars,
    task_dependencies, tasks, time_entries, users,
};
use kejian_core::enums::{DepType, NoteFormat, NoteVisibility, TaskStatus};
use kejian_core::error::{KejianError, KejianResult};
use kejian_core::permissions::{has_permission, require_permission};
use kejian_core::requests::TimeEntryFilter;
use kejian_notes::entities::{note_revisions, notes};
use kejian_notes::{NewNote, NotesService, engine as note_engine};
use kejian_sched::model::{
    FixedEvent, LeaveInterval, MemberCapacity, SchedTask, ScheduleRequest, ScheduleStore, TaskDep,
    TaskScheduleChange, WorkCalendar,
};
use kejian_sched::service::Scheduler;
use kejian_sync::SyncEventBus;
use kejian_sync::change_log::{NewChange, append_change, insert_change_row};
use kejian_sync::conflict;
use kejian_sync::entities::sync_conflicts;
use uuid::Uuid;

use crate::contracts::ToolSpec;

/// 剥离调用参数中不可信的租户/身份/内部确认字段。
pub(crate) fn sanitize_tool_args(mut args: Value) -> Value {
    if let Some(obj) = args.as_object_mut() {
        obj.remove("organization_id");
        obj.remove("user_id");
        obj.remove("_confirmed");
    }
    if args.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        args
    }
}

/// 统一工具注册表（按名称有序存储，确保 `specs()` 输出确定）。
pub struct ToolRegistry {
    tools: BTreeMap<&'static str, Arc<dyn Tool>>,
    device_id: String,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::with_default_tools()
    }
}

impl ToolRegistry {
    /// 空注册表。
    pub fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
            device_id: "ai".to_string(),
        }
    }

    /// 预注册全部 30 个内置工具的默认注册表。
    pub fn with_default_tools() -> Self {
        let mut reg = Self::new();
        reg.register_defaults("ai");
        reg
    }

    /// 绑定写入 `change_log` 时使用的 `device_id`（重建内置工具引用同一设备号）。
    pub fn with_device_id(mut self, device_id: impl Into<String>) -> Self {
        let id = device_id.into();
        self.device_id = id.clone();
        self.tools.clear();
        self.register_defaults(&id);
        self
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    fn register_defaults(&mut self, device_id: &str) {
        let dev = device_id.to_string();
        // Read (10)
        self.register(Arc::new(ListOrgsTool));
        self.register(Arc::new(ListProjectsTool));
        self.register(Arc::new(ListTasksTool));
        self.register(Arc::new(GetTodaySummaryTool));
        self.register(Arc::new(ListTimeEntriesTool));
        self.register(Arc::new(AggregateTimeTool));
        self.register(Arc::new(SearchNotesTool));
        self.register(Arc::new(GetNoteTool));
        self.register(Arc::new(PreviewScheduleTool));
        self.register(Arc::new(ListSyncConflictsTool));
        self.register(Arc::new(ListHabitsTool));
        self.register(Arc::new(ListRewardsTool));
        self.register(Arc::new(GetGamificationStatusTool));
        // WriteLow (9)
        self.register(Arc::new(StartTimerTool(dev.clone())));
        self.register(Arc::new(StopTimerTool(dev.clone())));
        self.register(Arc::new(CreateTaskTool(dev.clone())));
        self.register(Arc::new(CreateNoteTool(dev.clone())));
        self.register(Arc::new(AppendNoteTool(dev.clone())));
        self.register(Arc::new(LogTimeEntryTool(dev.clone())));
        self.register(Arc::new(CreateHabitTool(dev.clone())));
        self.register(Arc::new(CheckinHabitTool(dev.clone())));
        self.register(Arc::new(CreateRewardTool(dev.clone())));
        // WriteHigh (8)
        self.register(Arc::new(UpdateTaskTool(dev.clone())));
        self.register(Arc::new(DeleteTaskTool(dev.clone())));
        self.register(Arc::new(UpdateNoteTool(dev.clone())));
        self.register(Arc::new(ApplyScheduleTool(dev.clone())));
        self.register(Arc::new(CreateProjectTool(dev.clone())));
        self.register(Arc::new(AddDependencyTool(dev.clone())));
        self.register(Arc::new(ResolveConflictTool(dev.clone())));
        self.register(Arc::new(PlanGamifiedGoalsTool(dev)));
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .map(|t| ToolSpec {
                name: t.name(),
                description: t.description(),
                risk: t.risk(),
                args_schema: t.args_schema(),
            })
            .collect()
    }

    /// 导出 OpenAI `tools` 参数格式。
    pub fn openai_tools(&self) -> Value {
        Value::Array(
            self.tools
                .values()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name(),
                            "description": t.description(),
                            "parameters": t.args_schema(),
                        }
                    })
                })
                .collect(),
        )
    }

    /// 执行指定工具（统一剥离伪造租户/身份/确认字段）。
    pub async fn execute(&self, ctx: &ToolContext, name: &str, args: Value) -> KejianResult<Value> {
        let tool = self
            .get(name)
            .ok_or_else(|| KejianError::NotFound(format!("unknown tool: {name}")))?;
        let clean = sanitize_tool_args(args);
        tool.call(ctx, clean).await
    }

    /// 生成供 `PendingAction` 确认卡片展示的人类可读变更预览 diff。
    /// 预览前同样强制执行组织成员、权限与私密笔记归属校验，杜绝越权探测。
    pub async fn preview_diff(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: &Value,
    ) -> KejianResult<Value> {
        let tool = self
            .get(name)
            .ok_or_else(|| KejianError::NotFound(format!("unknown tool: {name}")))?;
        let clean = sanitize_tool_args(args.clone());
        let (member, perms) = require_member(ctx).await?;
        let backend = KejianBackend::new(ctx.db.clone(), &self.device_id);
        let repos = backend.repos();

        let (summary, before, after) = match name {
            "start_timer" => {
                let target_member = resolve_target_member(&ctx.db, ctx.organization_id, &member, &perms, &clean, "time-entries:create:own", "time-entries:create:all").await?;
                let desc = opt_str(&clean, "description").unwrap_or_default();
                let pid = opt_uuid(&clean, "project_id")?;
                let tid = opt_uuid(&clean, "task_id")?;
                if let Some(p) = pid
                    && !repos.project_exists(p, ctx.organization_id, None).await?
                {
                    return Err(KejianError::NotFound("project".into()));
                }
                if let Some(t) = tid
                    && repos.task_find_in_org(t, ctx.organization_id).await?.is_none()
                {
                    return Err(KejianError::NotFound("task".into()));
                }
                (
                    format!("Start timer: {desc}"),
                    Value::Null,
                    json!({ "member_id": target_member, "project_id": pid, "task_id": tid, "description": desc }),
                )
            }
            "stop_timer" => {
                let entry_id = req_uuid(&clean, "entry_id")?;
                let entry = repos
                    .time_entry_find_in_org(entry_id, ctx.organization_id)
                    .await?
                    .ok_or_else(|| KejianError::NotFound("time_entry".into()))?;
                require_entry_perm(&perms, member.id, entry.member_id, "time-entries:update:own", "time-entries:update:all")?;
                let end = opt_str(&clean, "end").unwrap_or_else(|| Utc::now().to_rfc3339());
                (
                    format!("Stop timer {}", entry.id),
                    entry_json(&entry),
                    json!({ "id": entry.id, "end": end }),
                )
            }
            "create_task" => {
                require_permission(&perms, "tasks:create")?;
                let task_name = req_str(&clean, "name")?;
                let pid = opt_uuid(&clean, "project_id")?;
                if let Some(p) = pid {
                    ensure_project_visible(&backend, ctx, &perms, p, "tasks:view:all").await?;
                }
                (
                    format!("Create task: {task_name}"),
                    Value::Null,
                    clean.clone(),
                )
            }
            "create_note" => {
                require_permission(&perms, "organizations:view")?;
                let title = req_str(&clean, "title")?;
                (
                    format!("Create note: {title}"),
                    Value::Null,
                    json!({
                        "title": title,
                        "visibility": opt_str(&clean, "visibility").unwrap_or_else(|| "org".to_string()),
                        "body_preview": opt_str(&clean, "body").unwrap_or_default().chars().take(200).collect::<String>(),
                    }),
                )
            }
            "append_note" => {
                require_permission(&perms, "organizations:view")?;
                let note_id = req_uuid(&clean, "note_id")?;
                let note = load_note_checked(&ctx.db, ctx.organization_id, ctx.user_id, note_id).await?;
                let append_text = req_str(&clean, "text")?;
                (
                    format!("Append to note: {}", note.title),
                    json!({ "id": note.id, "title": note.title, "body_len": note.body.len() }),
                    json!({ "id": note.id, "append_text": append_text }),
                )
            }
            "log_time_entry" => {
                let target_member = resolve_target_member(&ctx.db, ctx.organization_id, &member, &perms, &clean, "time-entries:create:own", "time-entries:create:all").await?;
                let desc = opt_str(&clean, "description").unwrap_or_default();
                let start = req_str(&clean, "start")?;
                let end = req_str(&clean, "end")?;
                (
                    format!("Log time entry ({start} ~ {end}): {desc}"),
                    Value::Null,
                    json!({ "member_id": target_member, "description": desc, "start": start, "end": end }),
                )
            }
            "update_task" => {
                require_permission(&perms, "tasks:update")?;
                let task_id = req_uuid(&clean, "task_id")?;
                let task = repos
                    .task_find_in_org(task_id, ctx.organization_id)
                    .await?
                    .ok_or_else(|| KejianError::NotFound("task".into()))?;
                if let Some(pid) = task.project_id {
                    ensure_project_visible(&backend, ctx, &perms, pid, "tasks:update:all").await?;
                }
                (
                    format!("Update task: {}", task.name),
                    task_json(&task),
                    clean.clone(),
                )
            }
            "delete_task" => {
                require_permission(&perms, "tasks:delete")?;
                let task_id = req_uuid(&clean, "task_id")?;
                let task = repos
                    .task_find_in_org(task_id, ctx.organization_id)
                    .await?
                    .ok_or_else(|| KejianError::NotFound("task".into()))?;
                if let Some(pid) = task.project_id {
                    ensure_project_visible(&backend, ctx, &perms, pid, "tasks:delete:all").await?;
                }
                (
                    format!("Soft-delete task: {}", task.name),
                    task_json(&task),
                    json!({ "id": task.id, "deleted": true }),
                )
            }
            "update_note" => {
                require_permission(&perms, "organizations:view")?;
                let note_id = req_uuid(&clean, "note_id")?;
                let note = load_note_checked(&ctx.db, ctx.organization_id, ctx.user_id, note_id).await?;
                (
                    format!("Update note: {}", note.title),
                    note_json(&note, true),
                    clean.clone(),
                )
            }
            "apply_schedule" => {
                require_permission(&perms, "tasks:update:all")?;
                let req = load_schedule_request_from_args(&ctx.db, ctx.organization_id, None, &clean).await?;
                let preview = filter_preview_tasks(Scheduler::preview(&req)?, &clean)?;
                let change_count = preview.changes.len();
                (
                    format!("Apply schedule ({change_count} task changes)"),
                    Value::Null,
                    serde_json::to_value(preview)?,
                )
            }
            "create_project" => {
                require_permission(&perms, "projects:create")?;
                let project_name = req_str(&clean, "name")?;
                (
                    format!("Create project: {project_name}"),
                    Value::Null,
                    clean.clone(),
                )
            }
            "add_dependency" => {
                require_permission(&perms, "tasks:update")?;
                let pred = NodeRef::new(
                    &opt_str(&clean, "predecessor_type").unwrap_or_else(|| "task".into()),
                    req_uuid(&clean, "predecessor_id")?,
                );
                let succ = NodeRef::new(
                    &opt_str(&clean, "successor_type").unwrap_or_else(|| "task".into()),
                    req_uuid(&clean, "successor_id")?,
                );
                validate_node_in_org(&backend, ctx.organization_id, &pred).await?;
                validate_node_in_org(&backend, ctx.organization_id, &succ).await?;
                let existing_models = backend.list_dependencies(ctx.organization_id).await?;
                let existing: Vec<kejian_core::dag::Edge> = existing_models
                    .iter()
                    .map(|m| kejian_core::dag::Edge::new(m.predecessor_node(), m.successor_node()))
                    .collect();
                let candidate = kejian_core::dag::Edge::new(pred.clone(), succ.clone());
                kejian_core::dag::ensure_acyclic(&existing, &candidate)?;
                (
                    format!("Add dependency {pred} -> {succ}"),
                    Value::Null,
                    clean.clone(),
                )
            }
            "resolve_conflict" => {
                let conflict_id = req_uuid(&clean, "conflict_id")?;
                let c = conflict::load_conflict(&ctx.db, conflict_id).await?;
                if c.organization_id != ctx.organization_id {
                    return Err(KejianError::NotFound("sync_conflict".into()));
                }
                check_conflict_access(&perms, ctx.user_id, &c)?;
                (
                    format!("Resolve conflict {} ({})", c.id, c.entity_type),
                    conflict_json(&c),
                    clean.clone(),
                )
            }
            "create_habit" => {
                require_permission(&perms, "tasks:view")?;
                let title = req_str(&clean, "title")?;
                (format!("Create habit: {title}"), Value::Null, clean.clone())
            }
            "checkin_habit" => {
                require_permission(&perms, "tasks:view")?;
                let hid = req_uuid(&clean, "habit_id")?;
                let dir = req_str(&clean, "direction")?;
                (format!("Check in habit {hid} ({dir})"), Value::Null, clean.clone())
            }
            "create_reward" => {
                require_permission(&perms, "tasks:view")?;
                let title = req_str(&clean, "title")?;
                (format!("Create reward: {title}"), Value::Null, clean.clone())
            }
            "plan_gamified_goals" => {
                require_permission(&perms, "tasks:create")?;
                let summary = opt_str(&clean, "goal_summary").unwrap_or_else(|| "国风目标与功课规划".into());
                let tc = clean.get("tasks").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                let hc = clean.get("habits").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                let rc = clean.get("rewards").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                (
                    format!("Apply gamified plan: {summary} ({tc} tasks, {hc} habits, {rc} rewards)"),
                    Value::Null,
                    clean.clone(),
                )
            }
            _ => (
                format!("Execute tool {name}"),
                Value::Null,
                clean.clone(),
            ),
        };

        Ok(json!({
            "tool": name,
            "risk": tool.risk(),
            "summary": summary,
            "before": before,
            "after": after,
        }))
    }
}

// ===========================================================================
// 共享鉴权、解析与序列化助手
// ===========================================================================

async fn require_member(ctx: &ToolContext) -> KejianResult<(members::Model, Vec<String>)> {
    let perms = auth::permissions_in_org(&ctx.db, ctx.user_id, ctx.organization_id).await?;
    if perms.is_empty() {
        return Err(KejianError::Forbidden("not an active organization member".into()));
    }
    let backend = KejianBackend::new(ctx.db.clone(), "ai");
    let member = backend
        .repos()
        .membership_of_user(ctx.user_id, ctx.organization_id)
        .await?
        .ok_or_else(|| KejianError::Forbidden("not an active organization member".into()))?;
    Ok((member, perms))
}

fn require_any_perm(perms: &[String], candidates: &[&str]) -> KejianResult<()> {
    if candidates.iter().any(|p| has_permission(perms, p)) {
        Ok(())
    } else {
        Err(KejianError::Forbidden(format!(
            "缺少权限（需其一）：{}",
            candidates.join(" | ")
        )))
    }
}

fn require_entry_perm(
    perms: &[String],
    caller_member_id: Id,
    target_member_id: Id,
    own_perm: &str,
    all_perm: &str,
) -> KejianResult<()> {
    if has_permission(perms, all_perm) {
        return Ok(());
    }
    if target_member_id == caller_member_id && has_permission(perms, own_perm) {
        return Ok(());
    }
    Err(KejianError::Forbidden(format!(
        "缺少权限：{all_perm}（或仅限本人：{own_perm}）"
    )))
}

async fn resolve_target_member(
    db: &DatabaseConnection,
    org_id: Id,
    caller: &members::Model,
    perms: &[String],
    args: &Value,
    own_perm: &str,
    all_perm: &str,
) -> KejianResult<Id> {
    let target = opt_uuid(args, "member_id")?.unwrap_or(caller.id);
    require_entry_perm(perms, caller.id, target, own_perm, all_perm)?;
    let backend = KejianBackend::new(db.clone(), "ai");
    backend
        .repos()
        .find_member_in_org(target, org_id)
        .await?
        .ok_or_else(|| KejianError::NotFound("member".into()))?;
    Ok(target)
}

async fn ensure_project_visible(
    backend: &KejianBackend,
    ctx: &ToolContext,
    perms: &[String],
    project_id: Id,
    all_perm: &str,
) -> KejianResult<()> {
    let vis = if has_permission(perms, all_perm) {
        None
    } else {
        Some(ctx.user_id)
    };
    if !backend
        .repos()
        .project_exists(project_id, ctx.organization_id, vis)
        .await?
    {
        return Err(KejianError::NotFound("project".into()));
    }
    Ok(())
}

async fn visible_project_ids_in_org(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
) -> KejianResult<HashSet<Id>> {
    let public = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(org_id))
        .filter(projects::Column::IsPublic.eq(true))
        .filter(projects::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let pms = kejian_core::entities::project_members::Entity::find()
        .filter(kejian_core::entities::project_members::Column::UserId.eq(user_id))
        .filter(kejian_core::entities::project_members::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut ids: HashSet<Id> = public.into_iter().map(|p| p.id).collect();
    ids.extend(pms.into_iter().map(|pm| pm.project_id));
    Ok(ids)
}

async fn load_note_checked(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    note_id: Id,
) -> KejianResult<notes::Model> {
    let svc = NotesService::new(db.clone());
    let note = svc.get_note(org_id, note_id).await?;
    if note.visibility == "private" && note.author_id != user_id {
        return Err(KejianError::Forbidden("无权访问他人私密笔记".into()));
    }
    Ok(note)
}

fn private_note_author(c: &sync_conflicts::Model) -> Option<Id> {
    if c.entity_type != "note" {
        return None;
    }
    [Some(&c.local_json), Some(&c.remote_json), c.base_json.as_ref()]
        .into_iter()
        .flatten()
        .find(|p| p.get("visibility").and_then(Value::as_str) == Some("private"))
        .and_then(|p| p.get("author_id").and_then(Value::as_str))
        .and_then(|a| Uuid::parse_str(a).ok())
}

fn check_conflict_access(
    perms: &[String],
    user_id: Id,
    c: &sync_conflicts::Model,
) -> KejianResult<()> {
    match c.entity_type.as_str() {
        "note" => {
            require_permission(perms, "organizations:view")?;
            if let Some(author) = private_note_author(c)
                && author != user_id
            {
                return Err(KejianError::Forbidden("私密笔记的冲突仅作者可操作".into()));
            }
        }
        "task" | "task_dependency" => require_permission(perms, "tasks:update")?,
        "project" => require_permission(perms, "projects:update")?,
        "time_entry" => require_any_perm(perms, &["time-entries:update:all", "time-entries:update:own"])?,
        "client" => require_permission(perms, "clients:update")?,
        "tag" => require_permission(perms, "tags:update")?,
        "member" => require_permission(perms, "members:update")?,
        _ => require_permission(perms, "organizations:update")?,
    }
    Ok(())
}

async fn validate_node_in_org(
    backend: &KejianBackend,
    org_id: Id,
    node: &NodeRef,
) -> KejianResult<()> {
    match node.entity_type.as_str() {
        "task" => {
            if backend.repos().task_find_in_org(node.id, org_id).await?.is_none() {
                return Err(KejianError::NotFound(format!("task {}", node.id)));
            }
            Ok(())
        }
        "project" => {
            if backend.repos().project_find_in_org(node.id, org_id).await?.is_none() {
                return Err(KejianError::NotFound(format!("project {}", node.id)));
            }
            Ok(())
        }
        other => Err(KejianError::BadRequest(format!(
            "invalid dependency node type: {other}"
        ))),
    }
}

fn req_str(args: &Value, key: &str) -> KejianResult<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| KejianError::BadRequest(format!("missing or empty string field: {key}")))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn req_uuid(args: &Value, key: &str) -> KejianResult<Id> {
    let s = req_str(args, key)?;
    Uuid::parse_str(&s).map_err(|e| KejianError::BadRequest(format!("invalid UUID for {key}: {e}")))
}

fn opt_uuid(args: &Value, key: &str) -> KejianResult<Option<Id>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| KejianError::BadRequest(format!("{key} must be a UUID string")))?;
            if s.trim().is_empty() {
                return Ok(None);
            }
            Uuid::parse_str(s.trim())
                .map(Some)
                .map_err(|e| KejianError::BadRequest(format!("invalid UUID for {key}: {e}")))
        }
    }
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn opt_i32(args: &Value, key: &str) -> Option<i32> {
    args.get(key).and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok())
}

fn opt_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn opt_str_vec(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

fn opt_uuid_vec(args: &Value, key: &str) -> KejianResult<Vec<Id>> {
    let Some(arr) = args.get(key).and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| KejianError::BadRequest(format!("{key} elements must be UUID strings")))?;
        let id = Uuid::parse_str(s.trim())
            .map_err(|e| KejianError::BadRequest(format!("invalid UUID in {key}: {e}")))?;
        out.push(id);
    }
    Ok(out)
}

fn parse_datetime_utc(raw: &str) -> KejianResult<DateTime<Utc>> {
    let s = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(Utc.from_utc_datetime(&ndt));
        }
    }
    if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && let Some(ndt) = nd.and_hms_opt(0, 0, 0)
    {
        return Ok(Utc.from_utc_datetime(&ndt));
    }
    Err(KejianError::BadRequest(format!("invalid datetime: {raw}")))
}

fn parse_naive_date(raw: &str) -> KejianResult<NaiveDate> {
    NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .map_err(|e| KejianError::BadRequest(format!("invalid date {raw}: {e}")))
}

fn parse_hhmm_minutes(raw: &str, fallback: u16) -> u16 {
    NaiveTime::parse_from_str(raw.trim(), "%H:%M")
        .map(|t| (chrono::Timelike::hour(&t) * 60 + chrono::Timelike::minute(&t)) as u16)
        .unwrap_or(fallback)
}

fn parse_hex_color(raw: &str) -> KejianResult<String> {
    let s = raw.trim();
    let hex = s.strip_prefix('#').unwrap_or("");
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(format!("#{}", hex.to_ascii_lowercase()))
    } else {
        Err(KejianError::BadRequest(format!("color must be #RRGGBB: {raw}")))
    }
}

fn org_json(o: &organizations::Model, role: Option<&str>) -> Value {
    json!({
        "id": o.id,
        "name": o.name,
        "personal_team": o.personal_team,
        "currency": o.currency,
        "role": role,
        "allow_overlapping_entries": o.allow_overlapping_entries,
        "allow_multiple_running_timers": o.allow_multiple_running_timers,
        "default_daily_capacity_minutes": o.default_daily_capacity_minutes,
        "workday_start": o.workday_start,
        "workday_end": o.workday_end,
        "workdays_mask": o.workdays_mask,
    })
}

fn project_json(p: &projects::Model) -> Value {
    json!({
        "id": p.id,
        "organization_id": p.organization_id,
        "name": p.name,
        "color": p.color,
        "client_id": p.client_id,
        "is_public": p.is_public,
        "is_billable": p.is_billable,
        "billable_rate": p.billable_rate,
        "estimated_time": p.estimated_time,
        "spent_time": p.spent_time,
        "archived_at": p.archived_at.map(|d| d.to_string()),
    })
}

fn task_json(t: &tasks::Model) -> Value {
    json!({
        "id": t.id,
        "organization_id": t.organization_id,
        "project_id": t.project_id,
        "name": t.name,
        "status": t.status,
        "priority": t.priority,
        "estimate_minutes": t.estimate_minutes,
        "remaining_minutes": t.remaining_minutes,
        "estimated_time": t.estimated_time,
        "spent_time": t.spent_time,
        "due_at": t.due_at.map(|d| d.to_rfc3339()),
        "scheduled_start": t.scheduled_start.map(|d| d.to_rfc3339()),
        "scheduled_end": t.scheduled_end.map(|d| d.to_rfc3339()),
        "schedule_pinned": t.schedule_pinned,
        "assignee_id": t.assignee_id,
        "parent_id": t.parent_id,
        "order_key": t.order_key,
        "recurrence_rule": t.recurrence_rule,
        "difficulty": t.difficulty,
        "done_at": t.done_at.map(|d| d.to_string()),
    })
}

fn entry_json(e: &time_entries::Model) -> Value {
    json!({
        "id": e.id,
        "organization_id": e.organization_id,
        "user_id": e.user_id,
        "member_id": e.member_id,
        "project_id": e.project_id,
        "task_id": e.task_id,
        "description": e.description,
        "start": Utc.from_utc_datetime(&e.start).to_rfc3339(),
        "end": e.end_.map(|d| Utc.from_utc_datetime(&d).to_rfc3339()),
        "duration_seconds": e.get_duration_seconds(),
        "billable": e.billable,
        "type": e.type_,
        "tags": e.tags,
    })
}

fn note_json(n: &notes::Model, include_body: bool) -> Value {
    let mut obj = json!({
        "id": n.id,
        "organization_id": n.organization_id,
        "author_id": n.author_id,
        "visibility": n.visibility,
        "title": n.title,
        "format": n.format,
        "project_id": n.project_id,
        "task_id": n.task_id,
        "time_entry_id": n.time_entry_id,
        "parent_note_id": n.parent_note_id,
        "pinned": n.pinned,
        "archived": n.archived,
        "tags": n.tags,
        "auto_extract_tasks": n.auto_extract_tasks,
        "updated_at": n.updated_at.map(|d| d.to_string()),
    });
    if include_body
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("body".to_string(), Value::String(n.body.clone()));
    }
    obj
}

fn conflict_json(c: &sync_conflicts::Model) -> Value {
    json!({
        "id": c.id,
        "organization_id": c.organization_id,
        "entity_type": c.entity_type,
        "entity_id": c.entity_id,
        "base_json": c.base_json,
        "local_json": c.local_json,
        "remote_json": c.remote_json,
        "conflict_fields": c.conflict_fields(),
        "status": c.status,
        "resolved_by": c.resolved_by,
        "resolved_at": c.resolved_at.map(|d| d.to_rfc3339()),
    })
}

// ===========================================================================
// 排班请求装载与 SeaORM ScheduleStore 适配
// ===========================================================================

async fn load_schedule_request_from_args(
    db: &DatabaseConnection,
    org_id: Id,
    visible_only_for_user: Option<Id>,
    args: &Value,
) -> KejianResult<ScheduleRequest> {
    let backend = KejianBackend::new(db.clone(), "ai");
    let org = backend.repos().find_organization(org_id).await?;
    let calendar = WorkCalendar {
        workdays_mask: org.workdays_mask as u8,
        workday_start: parse_hhmm_minutes(&org.workday_start, 9 * 60),
        workday_end: parse_hhmm_minutes(&org.workday_end, 18 * 60),
    };

    let calendars = resource_calendars::Entity::find()
        .filter(resource_calendars::Column::OrganizationId.eq(org_id))
        .filter(resource_calendars::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let default_cal = calendars.iter().find(|c| c.member_id.is_none());
    let cal_by_member: HashMap<Id, &resource_calendars::Model> = calendars
        .iter()
        .filter_map(|c| c.member_id.map(|mid| (mid, c)))
        .collect();

    let member_rows = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(org_id))
        .filter(members::Column::DeletedAt.is_null())
        .find_also_related(users::Entity)
        .all(db)
        .await?;
    let mut member_caps = Vec::new();
    for (m, u_opt) in member_rows {
        if m.role.as_deref() == Some("placeholder") {
            continue;
        }
        let daily_cap = cal_by_member
            .get(&m.id)
            .copied()
            .or(default_cal)
            .map(|c| {
                let s = parse_hhmm_minutes(&c.shift_start, calendar.workday_start) as i32;
                let e = parse_hhmm_minutes(&c.shift_end, calendar.workday_end) as i32;
                let span = (e - s).max(0);
                span * c.capacity_percent.clamp(1, 100) / 100
            })
            .unwrap_or(org.default_daily_capacity_minutes);
        let name = u_opt
            .map(|u| u.name)
            .unwrap_or_else(|| m.id.simple().to_string());
        member_caps.push(MemberCapacity {
            member_id: m.id,
            name,
            daily_capacity_minutes: daily_cap.max(0),
        });
    }

    let leave_rows = member_leaves::Entity::find()
        .filter(member_leaves::Column::OrganizationId.eq(org_id))
        .filter(member_leaves::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let leaves = leave_rows
        .into_iter()
        .map(|l| LeaveInterval {
            member_id: l.member_id,
            start: l.start.naive_utc(),
            end: l.end.naive_utc(),
            reason: l.reason,
        })
        .collect();

    let event_rows = fixed_events::Entity::find()
        .filter(fixed_events::Column::OrganizationId.eq(org_id))
        .filter(fixed_events::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let fixed = event_rows
        .into_iter()
        .map(|e| FixedEvent {
            member_id: e.member_id,
            title: e.title,
            start: e.start.naive_utc(),
            end: e.end.naive_utc(),
        })
        .collect();

    let dep_rows = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org_id))
        .filter(task_dependencies::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut deps_by_succ: HashMap<Id, Vec<TaskDep>> = HashMap::new();
    for d in dep_rows {
        if d.predecessor_type == "task" && d.successor_type == "task" {
            deps_by_succ.entry(d.successor_id).or_default().push(TaskDep {
                predecessor_id: d.predecessor_id,
                dep_type: d.dep_type_enum(),
                lag_minutes: d.lag_minutes,
            });
        }
    }

    let visible_projects = match visible_only_for_user {
        Some(uid) => Some(visible_project_ids_in_org(db, org_id, uid).await?),
        None => None,
    };
    let task_rows = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::DeletedAt.is_null())
        .filter(tasks::Column::DoneAt.is_null())
        .filter(tasks::Column::Status.is_not_in(["done", "dropped"]))
        .all(db)
        .await?;
    let mut sched_tasks = Vec::new();
    for t in task_rows {
        if let Some(ref allowed) = visible_projects
            && let Some(pid) = t.project_id
            && !allowed.contains(&pid)
        {
            continue;
        }
        let est = t
            .estimate_minutes
            .or_else(|| t.estimated_time.map(|s| (s / 60) as i32));
        let status = t.status_enum();
        sched_tasks.push(SchedTask {
            task_id: t.id,
            title: t.name,
            status,
            estimate_minutes: est,
            duration_minutes: est,
            minutes_spent: (t.spent_time / 60) as i32,
            priority: t.priority,
            deadline: t.due_at.map(|d| d.date_naive()),
            assignee: t.assignee_id,
            deps: deps_by_succ.remove(&t.id).unwrap_or_default(),
            schedule_pinned: t.schedule_pinned,
            scheduled_start: t.scheduled_start.map(|d| d.naive_utc()),
            scheduled_end: t.scheduled_end.map(|d| d.naive_utc()),
        });
    }

    let now_utc = Utc::now();
    let schedule_from = match opt_str(args, "from_date") {
        Some(s) => parse_naive_date(&s)?,
        None => now_utc.date_naive(),
    };
    let horizon_days = opt_i32(args, "horizon_days").unwrap_or(60).clamp(1, 365) as u16;
    // Note: kejian-ai does not depend on chrono-tz, so schedule timestamps use UTC wall clock.
    Ok(ScheduleRequest {
        org_id,
        org_name: org.name,
        timezone: "UTC".to_string(),
        calendar,
        members: member_caps,
        leaves,
        fixed_events: fixed,
        tasks: sched_tasks,
        schedule_from,
        now: now_utc.naive_utc(),
        horizon_days,
    })
}

fn filter_preview_tasks(
    mut preview: kejian_sched::model::SchedulePreview,
    args: &Value,
) -> KejianResult<kejian_sched::model::SchedulePreview> {
    let filter_ids = opt_uuid_vec(args, "task_ids")?;
    if !filter_ids.is_empty() {
        let keep: HashSet<Id> = filter_ids.into_iter().collect();
        preview.changes.retain(|c| keep.contains(&c.task_id));
    }
    Ok(preview)
}

struct DbScheduleStore {
    db: DatabaseConnection,
    user_id: Id,
    device_id: String,
    updated_payloads: Vec<(Id, i64, Value)>,
}

impl ScheduleStore for DbScheduleStore {
    async fn load_request(&self, org_id: Id) -> KejianResult<ScheduleRequest> {
        load_schedule_request_from_args(&self.db, org_id, None, &json!({})).await
    }

    async fn apply_changes(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
    ) -> KejianResult<()> {
        let tx = self.db.begin().await?;
        let now = Utc::now().naive_utc();
        let mut payloads = Vec::with_capacity(changes.len());
        for ch in changes {
            let task = tasks::Entity::find_by_id(ch.task_id)
                .filter(tasks::Column::OrganizationId.eq(org_id))
                .filter(tasks::Column::DeletedAt.is_null())
                .one(&tx)
                .await?
                .ok_or_else(|| KejianError::NotFound(format!("task {}", ch.task_id)))?;
            if task.schedule_pinned {
                let _ = tx.rollback().await;
                return Err(KejianError::PolicyDenied(format!(
                    "任务 {} 已被手动锁定（schedule_pinned），拒绝移动其计划块",
                    task.id.simple()
                )));
            }
            let new_version = task.sync_version + 1;
            let mut am: tasks::ActiveModel = task.into();
            am = am.reset_all();
            am.scheduled_start = Set(ch.new_start.map(|d| Utc.from_utc_datetime(&d)));
            am.scheduled_end = Set(ch.new_end.map(|d| Utc.from_utc_datetime(&d)));
            if ch.assignee.is_some() {
                am.assignee_id = Set(ch.assignee);
            }
            am.sync_version = Set(new_version);
            am.updated_at = Set(Some(now));
            am.last_modified_by = Set(Some(self.user_id));
            am.last_device_id = Set(Some(self.device_id.clone()));
            let updated = am.update(&tx).await?;
            payloads.push((updated.id, updated.sync_version, task_json(&updated)));
        }
        tx.commit().await?;
        self.updated_payloads = payloads;
        Ok(())
    }

    async fn append_change_log(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
        summary: &str,
    ) -> KejianResult<()> {
        let tx = self.db.begin().await?;
        for (task_id, version, payload) in &self.updated_payloads {
            insert_change_row(
                &tx,
                NewChange {
                    organization_id: org_id,
                    entity_type: "task",
                    entity_id: *task_id,
                    op: SyncOp::Upsert,
                    version: *version,
                    device_id: &self.device_id,
                    actor_user_id: Some(self.user_id),
                    payload,
                },
            )
            .await?;
        }
        tx.commit().await?;

        let user_row = users::Entity::find_by_id(self.user_id).one(&self.db).await?;
        audit::record(
            &self.db,
            &AuditEntry {
                user: user_row.as_ref(),
                event: "schedule_applied",
                auditable_table: "organizations",
                auditable_id: org_id,
                old_values: None,
                new_values: Some(json!({ "summary": summary, "changed_count": changes.len() })),
                url: None,
                ip_address: None,
                user_agent: None,
                disabled: false,
            },
        )
        .await?;
        Ok(())
    }
}

/// 供 `pending::approve_pending` 复用（允许透传 `SyncEventBus` 实时通知 SSE）。
pub(crate) async fn execute_resolve_conflict(
    ctx: &ToolContext,
    bus_opt: Option<&SyncEventBus>,
    args: Value,
    device_id: &str,
) -> KejianResult<Value> {
    let (_member, perms) = require_member(ctx).await?;
    let conflict_id = req_uuid(&args, "conflict_id")?;
    let conflict_row = conflict::load_conflict(&ctx.db, conflict_id).await?;
    if conflict_row.organization_id != ctx.organization_id {
        return Err(KejianError::NotFound("sync_conflict".into()));
    }
    check_conflict_access(&perms, ctx.user_id, &conflict_row)?;

    let resolution: Resolution = if let Some(res_val) = args.get("resolution") {
        if let Some(kind_str) = res_val.as_str() {
            match kind_str {
                "keep_local" => Resolution::KeepLocal,
                "keep_remote" => Resolution::KeepRemote,
                other => {
                    return Err(KejianError::BadRequest(format!(
                        "invalid resolution kind: {other}"
                    )));
                }
            }
        } else {
            serde_json::from_value(res_val.clone())
                .map_err(|e| KejianError::BadRequest(format!("invalid resolution: {e}")))?
        }
    } else {
        let kind = req_str(&args, "kind")?;
        match kind.as_str() {
            "keep_local" => Resolution::KeepLocal,
            "keep_remote" => Resolution::KeepRemote,
            "merge" => {
                let fields = args
                    .get("fields")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let note_body = opt_str(&args, "note_body");
                Resolution::Merge { fields, note_body }
            }
            other => {
                return Err(KejianError::BadRequest(format!(
                    "invalid resolution kind: {other}"
                )));
            }
        }
    };

    let record = conflict::resolve_conflict_scoped(
        &ctx.db,
        bus_opt,
        conflict_id,
        ctx.organization_id,
        resolution,
        Some(ctx.user_id),
        device_id,
        None,
    )
    .await?;
    Ok(serde_json::to_value(record)?)
}

// ===========================================================================
// Read 工具（10 个）
// ===========================================================================

struct ListOrgsTool;
impl Tool for ListOrgsTool {
    fn name(&self) -> &'static str {
        "list_orgs"
    }
    fn description(&self) -> &'static str {
        "List organizations the authenticated user belongs to."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, _args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let list = backend.repos().memberships_of_user(ctx.user_id).await?;
            let items: Vec<Value> = list
                .into_iter()
                .filter(|(_, o)| o.deleted_at.is_none())
                .map(|(m, o)| org_json(&o, m.role.as_deref()))
                .collect();
            Ok(json!({ "organizations": items }))
        })
    }
}

struct ListProjectsTool;
impl Tool for ListProjectsTool {
    fn name(&self) -> &'static str {
        "list_projects"
    }
    fn description(&self) -> &'static str {
        "List active (or archived) projects in the current organization."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "archived": { "type": "string", "enum": ["false", "true", "all"] },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "projects:view")?;
            let archived = opt_str(&args, "archived").unwrap_or_else(|| "false".to_string());
            let limit = opt_i64(&args, "limit").unwrap_or(100).clamp(1, 500);
            let offset = opt_i64(&args, "offset").unwrap_or(0).max(0);
            let visible_only = (!has_permission(&perms, "projects:view:all")).then_some(ctx.user_id);
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let (rows, total) = backend
                .repos()
                .project_list_page(ctx.organization_id, &archived, visible_only, limit, offset)
                .await?;
            let items: Vec<Value> = rows.iter().map(project_json).collect();
            Ok(json!({ "projects": items, "total": total }))
        })
    }
}

struct ListTasksTool;
impl Tool for ListTasksTool {
    fn name(&self) -> &'static str {
        "list_tasks"
    }
    fn description(&self) -> &'static str {
        "List tasks in the current organization, optionally filtered by project, inbox, done state, or status."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "project_id": { "type": "string" },
                "inbox": { "type": "boolean" },
                "done": { "type": "string", "enum": ["false", "true", "all"] },
                "status": { "type": "string", "enum": ["todo", "doing", "done", "dropped"] },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let project_id = opt_uuid(&args, "project_id")?;
            let inbox = opt_bool(&args, "inbox").unwrap_or(false);
            let done = opt_str(&args, "done").unwrap_or_else(|| "all".to_string());
            let status = opt_str(&args, "status");
            let limit = opt_i64(&args, "limit").unwrap_or(100).clamp(1, 500);
            let offset = opt_i64(&args, "offset").unwrap_or(0).max(0);
            let visible_only = (!has_permission(&perms, "tasks:view:all")).then_some(ctx.user_id);
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let (rows, total) = backend
                .repos()
                .task_list_page(
                    ctx.organization_id,
                    project_id,
                    inbox,
                    &done,
                    status.as_deref(),
                    visible_only,
                    limit,
                    offset,
                )
                .await?;
            let items: Vec<Value> = rows.iter().map(task_json).collect();
            Ok(json!({ "tasks": items, "total": total }))
        })
    }
}

struct GetTodaySummaryTool;
impl Tool for GetTodaySummaryTool {
    fn name(&self) -> &'static str {
        "get_today_summary"
    }
    fn description(&self) -> &'static str {
        "Get today's running timers, due/scheduled tasks, overdue tasks, and dual-metric tracked time."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "date": { "type": "string", "description": "YYYY-MM-DD (defaults to UTC today)" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            require_permission(&perms, "tasks:view")?;
            require_any_perm(&perms, &["time-entries:view:all", "time-entries:view:own"])?;

            let now = Utc::now();
            let today = match opt_str(&args, "date") {
                Some(s) => parse_naive_date(&s)?,
                None => now.date_naive(),
            };
            let day_start = Utc.from_utc_datetime(&today.and_hms_opt(0, 0, 0).expect("valid"));
            let day_end = day_start + chrono::Duration::days(1);

            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let repos = backend.repos();
            let running = repos
                .running_entries_of_member(ctx.organization_id, member.id)
                .await?;
            let filter = TimeEntryFilter {
                member_id: (!has_permission(&perms, "time-entries:view:all")).then_some(member.id),
                start: Some(day_start),
                end: Some(day_end),
                ..Default::default()
            };
            let entries = repos
                .list_time_entries(ctx.organization_id, &filter, i64::MAX, 0)
                .await?;
            let dual = kejian_core::aggregation::get_dual_aggregated_time_entries(
                &entries,
                now,
                None,
                None,
                "UTC",
                WeekdayEnum::Monday,
                false,
            );

            let vis_only = (!has_permission(&perms, "tasks:view:all")).then_some(ctx.user_id);
            let (all_open_tasks, _) = repos
                .task_list_page(ctx.organization_id, None, false, "false", None, vis_only, 500, 0)
                .await?;
            let mut due_today = Vec::new();
            let mut overdue = Vec::new();
            for t in &all_open_tasks {
                if let Some(due) = t.due_at {
                    let d = due.date_naive();
                    if d < today {
                        overdue.push(task_json(t));
                    } else if d == today {
                        due_today.push(task_json(t));
                    }
                } else if let Some(s) = t.scheduled_start
                    && s.date_naive() == today
                {
                    due_today.push(task_json(t));
                }
            }

            Ok(json!({
                "date": today.to_string(),
                "running_timers": running.iter().map(entry_json).collect::<Vec<_>>(),
                "due_or_scheduled_today": due_today,
                "overdue_tasks": overdue,
                "task_cumulative_seconds": dual.task_cumulative_seconds,
                "wall_clock_seconds": dual.wall_clock_seconds,
                "open_task_count": all_open_tasks.len(),
            }))
        })
    }
}

struct ListTimeEntriesTool;
impl Tool for ListTimeEntriesTool {
    fn name(&self) -> &'static str {
        "list_time_entries"
    }
    fn description(&self) -> &'static str {
        "List time entries in the current organization scoped by RBAC."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "member_id": { "type": "string" },
                "start": { "type": "string" },
                "end": { "type": "string" },
                "active": { "type": "boolean" },
                "billable": { "type": "boolean" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (member, perms) = require_member(ctx).await?;
            require_any_perm(&perms, &["time-entries:view:all", "time-entries:view:own"])?;
            let can_all = has_permission(&perms, "time-entries:view:all");
            let requested_member = opt_uuid(&args, "member_id")?;
            let scoped_member = if can_all {
                requested_member
            } else {
                if let Some(mid) = requested_member
                    && mid != member.id
                {
                    return Err(KejianError::Forbidden("仅可查看本人工时记录".into()));
                }
                Some(member.id)
            };
            let filter = TimeEntryFilter {
                member_id: scoped_member,
                start: opt_str(&args, "start").as_deref().map(parse_datetime_utc).transpose()?,
                end: opt_str(&args, "end").as_deref().map(parse_datetime_utc).transpose()?,
                active: opt_bool(&args, "active"),
                billable: opt_bool(&args, "billable"),
                ..Default::default()
            };
            let limit = opt_i64(&args, "limit").unwrap_or(100).clamp(1, 500);
            let offset = opt_i64(&args, "offset").unwrap_or(0).max(0);
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let entries = backend
                .repos()
                .list_time_entries(ctx.organization_id, &filter, limit, offset)
                .await?;
            Ok(json!({
                "time_entries": entries.iter().map(entry_json).collect::<Vec<_>>(),
            }))
        })
    }
}

struct AggregateTimeTool;
impl Tool for AggregateTimeTool {
    fn name(&self) -> &'static str {
        "aggregate_time"
    }
    fn description(&self) -> &'static str {
        "Aggregate time entries with dual metrics (task_cumulative_seconds + wall_clock_seconds)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "group": { "type": "string" },
                "sub_group": { "type": "string" },
                "member_id": { "type": "string" },
                "start": { "type": "string" },
                "end": { "type": "string" },
                "active": { "type": "boolean" },
                "billable": { "type": "boolean" },
                "dual": { "type": "boolean" },
                "timezone": { "type": "string" },
                "week_start": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (member, perms) = require_member(ctx).await?;
            require_any_perm(&perms, &["time-entries:view:all", "time-entries:view:own"])?;
            let can_all = has_permission(&perms, "time-entries:view:all");
            let requested_member = opt_uuid(&args, "member_id")?;
            let scoped_member = if can_all {
                requested_member
            } else {
                if let Some(mid) = requested_member
                    && mid != member.id
                {
                    return Err(KejianError::Forbidden("仅可聚合本人工时记录".into()));
                }
                Some(member.id)
            };
            let filter = TimeEntryFilter {
                member_id: scoped_member,
                start: opt_str(&args, "start").as_deref().map(parse_datetime_utc).transpose()?,
                end: opt_str(&args, "end").as_deref().map(parse_datetime_utc).transpose()?,
                active: opt_bool(&args, "active"),
                billable: opt_bool(&args, "billable"),
                ..Default::default()
            };
            let g1 = match opt_str(&args, "group") {
                Some(s) => Some(AggType::from_value(&s).ok_or_else(|| {
                    KejianError::BadRequest(format!("invalid group key: {s}"))
                })?),
                None => None,
            };
            let g2 = match opt_str(&args, "sub_group") {
                Some(s) => Some(AggType::from_value(&s).ok_or_else(|| {
                    KejianError::BadRequest(format!("invalid sub_group key: {s}"))
                })?),
                None => None,
            };
            let tz = opt_str(&args, "timezone").unwrap_or_else(|| "UTC".to_string());
            let week_start = opt_str(&args, "week_start")
                .as_deref()
                .and_then(WeekdayEnum::from_value)
                .unwrap_or(WeekdayEnum::Monday);
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let org = backend.repos().find_organization(ctx.organization_id).await?;
            let show_rate = can_all
                || has_permission(&perms, "billing")
                || org.employees_can_see_billable_rates;
            if opt_bool(&args, "dual").unwrap_or(true) {
                let res = backend
                    .aggregate_dual(ctx.organization_id, &filter, g1, g2, &tz, week_start, show_rate)
                    .await?;
                Ok(serde_json::to_value(res)?)
            } else {
                let range = filter.start.zip(filter.end);
                let res = backend
                    .aggregate(
                        ctx.organization_id,
                        &filter,
                        g1,
                        g2,
                        &tz,
                        week_start,
                        false,
                        range,
                        show_rate,
                    )
                    .await?;
                Ok(serde_json::to_value(res)?)
            }
        })
    }
}

struct SearchNotesTool;
impl Tool for SearchNotesTool {
    fn name(&self) -> &'static str {
        "search_notes"
    }
    fn description(&self) -> &'static str {
        "Search visible notes in the current organization (keyword, tag, or pinyin)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let query = opt_str(&args, "query").unwrap_or_default();
            let limit = opt_u64(&args, "limit").unwrap_or(20).clamp(1, 100);
            let svc = NotesService::new(ctx.db.clone());
            if query.trim().is_empty() {
                let mut rows = svc.list_notes(ctx.organization_id, ctx.user_id, false).await?;
                rows.truncate(limit as usize);
                let items: Vec<Value> = rows.iter().map(|n| note_json(n, false)).collect();
                Ok(json!({ "notes": items }))
            } else {
                let hits = svc
                    .search_notes(ctx.organization_id, ctx.user_id, &query, limit)
                    .await?;
                let items: Vec<Value> = hits
                    .into_iter()
                    .map(|h| json!({ "id": h.id, "title": h.title, "snippet": h.snippet, "pinyin": h.pinyin }))
                    .collect();
                Ok(json!({ "notes": items }))
            }
        })
    }
}

struct GetNoteTool;
impl Tool for GetNoteTool {
    fn name(&self) -> &'static str {
        "get_note"
    }
    fn description(&self) -> &'static str {
        "Read a single note by ID (private notes are restricted to their author)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["note_id"],
            "properties": {
                "note_id": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let note_id = req_uuid(&args, "note_id")?;
            let note = load_note_checked(&ctx.db, ctx.organization_id, ctx.user_id, note_id).await?;
            let mut v = note_json(&note, true);
            if (note.format == "docxml" || note_engine::looks_like_docxml(&note.body))
                && let Some(obj) = v.as_object_mut()
            {
                let md = note_engine::doc_to_markdown(&note.body, &note.title, note.format_enum());
                obj.insert("body_markdown".to_string(), Value::String(md));
            }
            Ok(v)
        })
    }
}

struct PreviewScheduleTool;
impl Tool for PreviewScheduleTool {
    fn name(&self) -> &'static str {
        "preview_schedule"
    }
    fn description(&self) -> &'static str {
        "Run pure-function CPM + 15-minute slot packing preview without modifying tasks."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "from_date": { "type": "string", "description": "YYYY-MM-DD" },
                "horizon_days": { "type": "integer", "minimum": 1, "maximum": 365 },
                "task_ids": { "type": "array", "items": { "type": "string" } }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let vis_only = (!has_permission(&perms, "tasks:view:all")).then_some(ctx.user_id);
            let req = load_schedule_request_from_args(&ctx.db, ctx.organization_id, vis_only, &args).await?;
            let preview = filter_preview_tasks(Scheduler::preview(&req)?, &args)?;
            Ok(serde_json::to_value(preview)?)
        })
    }
}

struct ListSyncConflictsTool;
impl Tool for ListSyncConflictsTool {
    fn name(&self) -> &'static str {
        "list_sync_conflicts"
    }
    fn description(&self) -> &'static str {
        "List sync conflicts in the current organization (hiding other users' private note conflicts)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "status": { "type": "string", "enum": ["open", "resolved_local", "resolved_remote", "resolved_merged", "all"] }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let status = opt_str(&args, "status").unwrap_or_else(|| "open".to_string());
            let mut query = sync_conflicts::Entity::find()
                .filter(sync_conflicts::Column::OrganizationId.eq(ctx.organization_id));
            if status != "all" {
                query = query.filter(sync_conflicts::Column::Status.eq(status));
            }
            let rows = query
                .order_by_desc(sync_conflicts::Column::CreatedAt)
                .all(&ctx.db)
                .await?;
            let items: Vec<Value> = rows
                .iter()
                .filter(|c| match private_note_author(c) {
                    Some(author) => author == ctx.user_id,
                    None => true,
                })
                .map(conflict_json)
                .collect();
            Ok(json!({ "conflicts": items }))
        })
    }
}

// ===========================================================================
// WriteLow 工具（6 个，可入免确认白名单）
// ===========================================================================

struct StartTimerTool(String);
impl Tool for StartTimerTool {
    fn name(&self) -> &'static str {
        "start_timer"
    }
    fn description(&self) -> &'static str {
        "Start a running time entry timer honoring organization concurrency policy."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": { "type": "string" },
                "project_id": { "type": "string" },
                "task_id": { "type": "string" },
                "member_id": { "type": "string" },
                "start": { "type": "string" },
                "tags": { "type": "array", "items": { "type": "string" } }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (member, perms) = require_member(ctx).await?;
            let target_member = resolve_target_member(
                &ctx.db,
                ctx.organization_id,
                &member,
                &perms,
                &args,
                "time-entries:create:own",
                "time-entries:create:all",
            )
            .await?;
            let project_id = opt_uuid(&args, "project_id")?;
            let task_id = opt_uuid(&args, "task_id")?;
            let description = opt_str(&args, "description").unwrap_or_default();
            let start = opt_str(&args, "start")
                .as_deref()
                .map(parse_datetime_utc)
                .transpose()?
                .unwrap_or_else(Utc::now);
            let tags = opt_uuid_vec(&args, "tags")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let entry = backend
                .start_timer(
                    ctx.organization_id,
                    ctx.user_id,
                    target_member,
                    project_id,
                    task_id,
                    &description,
                    start,
                    tags,
                )
                .await?;
            Ok(entry_json(&entry))
        })
    }
}

struct StopTimerTool(String);
impl Tool for StopTimerTool {
    fn name(&self) -> &'static str {
        "stop_timer"
    }
    fn description(&self) -> &'static str {
        "Stop a running time entry timer."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["entry_id"],
            "properties": {
                "entry_id": { "type": "string" },
                "end": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (member, perms) = require_member(ctx).await?;
            let entry_id = req_uuid(&args, "entry_id")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let existing = backend
                .repos()
                .time_entry_find_in_org(entry_id, ctx.organization_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("time_entry".into()))?;
            require_entry_perm(
                &perms,
                member.id,
                existing.member_id,
                "time-entries:update:own",
                "time-entries:update:all",
            )?;
            let end = opt_str(&args, "end")
                .as_deref()
                .map(parse_datetime_utc)
                .transpose()?;
            let updated = backend
                .stop_timer(ctx.organization_id, entry_id, end)
                .await?;
            Ok(entry_json(&updated))
        })
    }
}

struct CreateTaskTool(String);
impl Tool for CreateTaskTool {
    fn name(&self) -> &'static str {
        "create_task"
    }
    fn description(&self) -> &'static str {
        "Create a new task in a project or the inbox (project_id omitted)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "project_id": { "type": ["string", "null"] },
                "estimate_minutes": { "type": "integer", "minimum": 0 },
                "status": { "type": "string", "enum": ["todo", "doing", "done", "dropped"] },
                "priority": { "type": "integer" },
                "assignee_id": { "type": "string" },
                "parent_id": { "type": "string" },
                "due_at": { "type": "string" },
                "recurrence_rule": { "type": ["string", "null"], "description": "daily|weekdays|weekly:1,3,5|monthly:15|interval:3d|after_done:7d" },
                "difficulty": { "type": "string", "enum": ["trivial", "easy", "normal", "hard"] }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:create")?;
            let name = req_str(&args, "name")?;
            let project_id = opt_uuid(&args, "project_id")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let repos = backend.repos();
            if let Some(pid) = project_id {
                ensure_project_visible(&backend, ctx, &perms, pid, "tasks:create:all").await?;
            }
            let assignee_id = opt_uuid(&args, "assignee_id")?;
            if let Some(aid) = assignee_id
                && repos.find_member_in_org(aid, ctx.organization_id).await?.is_none()
            {
                return Err(KejianError::NotFound("assignee member".into()));
            }
            let parent_id = opt_uuid(&args, "parent_id")?;
            if let Some(pid) = parent_id
                && repos.task_find_in_org(pid, ctx.organization_id).await?.is_none()
            {
                return Err(KejianError::NotFound("parent task".into()));
            }
            let estimate_minutes = opt_i32(&args, "estimate_minutes");
            let estimated_time = estimate_minutes.map(|m| i64::from(m) * 60);
            let status = match opt_str(&args, "status") {
                Some(s) => TaskStatus::parse(&s)
                    .ok_or_else(|| KejianError::BadRequest(format!("invalid status: {s}")))?,
                None => TaskStatus::Todo,
            };
            let priority = opt_i32(&args, "priority").unwrap_or(0);
            let due_at = opt_str(&args, "due_at")
                .as_deref()
                .map(parse_datetime_utc)
                .transpose()?;
            let recurrence_rule = opt_str(&args, "recurrence_rule");
            let difficulty = opt_str(&args, "difficulty");
            let mut task = backend
                .create_task_with_gamification(
                    ctx.organization_id,
                    &name,
                    project_id,
                    estimated_time,
                    estimate_minutes,
                    status,
                    priority,
                    assignee_id,
                    parent_id,
                    recurrence_rule.as_deref(),
                    difficulty.as_deref(),
                )
                .await?;
            if due_at.is_some() {
                let mut am: tasks::ActiveModel = task.into();
                am = am.reset_all();
                am.due_at = Set(due_at);
                am.updated_at = Set(Some(Utc::now().naive_utc()));
                task = am.update(&ctx.db).await?;
            }
            Ok(task_json(&task))
        })
    }
}

struct CreateNoteTool(String);
impl Tool for CreateNoteTool {
    fn name(&self) -> &'static str {
        "create_note"
    }
    fn description(&self) -> &'static str {
        "Create a markdown note in the current organization."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["title"],
            "properties": {
                "title": { "type": "string" },
                "body": { "type": "string" },
                "visibility": { "type": "string", "enum": ["org", "private"] },
                "project_id": { "type": "string" },
                "task_id": { "type": "string" },
                "time_entry_id": { "type": "string" },
                "parent_note_id": { "type": "string" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "auto_extract_tasks": { "type": "boolean" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let title = req_str(&args, "title")?;
            let body = opt_str(&args, "body").unwrap_or_default();
            let visibility = match opt_str(&args, "visibility").as_deref() {
                Some("private") => NoteVisibility::Private,
                Some("org") | None => NoteVisibility::Org,
                Some(other) => {
                    return Err(KejianError::BadRequest(format!(
                        "invalid note visibility: {other}"
                    )));
                }
            };
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let repos = backend.repos();
            let project_id = opt_uuid(&args, "project_id")?;
            if let Some(pid) = project_id
                && !repos.project_exists(pid, ctx.organization_id, None).await?
            {
                return Err(KejianError::NotFound("project".into()));
            }
            let task_id = opt_uuid(&args, "task_id")?;
            if let Some(tid) = task_id
                && repos.task_find_in_org(tid, ctx.organization_id).await?.is_none()
            {
                return Err(KejianError::NotFound("task".into()));
            }
            let time_entry_id = opt_uuid(&args, "time_entry_id")?;
            if let Some(eid) = time_entry_id
                && repos.time_entry_find_in_org(eid, ctx.organization_id).await?.is_none()
            {
                return Err(KejianError::NotFound("time_entry".into()));
            }
            let parent_note_id = opt_uuid(&args, "parent_note_id")?;
            if let Some(pnid) = parent_note_id {
                load_note_checked(&ctx.db, ctx.organization_id, ctx.user_id, pnid).await?;
            }
            let tags = opt_str_vec(&args, "tags").unwrap_or_default();
            let auto_extract_tasks = opt_bool(&args, "auto_extract_tasks").unwrap_or(true);
            let svc = NotesService::new(ctx.db.clone());
            let note = svc
                .create_note(NewNote {
                    organization_id: ctx.organization_id,
                    author_id: ctx.user_id,
                    visibility,
                    title,
                    format: NoteFormat::Markdown,
                    body,
                    project_id,
                    task_id,
                    time_entry_id,
                    parent_note_id,
                    tags,
                    auto_extract_tasks,
                    device_id: Some(device_id.clone()),
                })
                .await?;
            let payload = note_json(&note, true);
            append_change(
                &ctx.db,
                None,
                NewChange {
                    organization_id: ctx.organization_id,
                    entity_type: "note",
                    entity_id: note.id,
                    op: SyncOp::Upsert,
                    version: note.sync_version,
                    device_id: &device_id,
                    actor_user_id: Some(ctx.user_id),
                    payload: &payload,
                },
            )
            .await?;
            Ok(payload)
        })
    }
}

struct AppendNoteTool(String);
impl Tool for AppendNoteTool {
    fn name(&self) -> &'static str {
        "append_note"
    }
    fn description(&self) -> &'static str {
        "Append text to an existing visible note, creating a revision snapshot."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["note_id", "text"],
            "properties": {
                "note_id": { "type": "string" },
                "text": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let note_id = req_uuid(&args, "note_id")?;
            let text = req_str(&args, "text")?;
            let note = load_note_checked(&ctx.db, ctx.organization_id, ctx.user_id, note_id).await?;
            let new_body = if note.format_enum() == NoteFormat::Docxml
                || note_engine::looks_like_docxml(&note.body)
            {
                let mut doc =
                    note_engine::parse_note_document(&note.body, &note.title, note.format_enum());
                let extra = note_engine::parse_markdown(&text, &note.title, None);
                doc.blocks.extend(extra.blocks);
                note_engine::render_docxml(&doc)
            } else if note.body.is_empty() {
                text
            } else if note.body.ends_with('\n') {
                format!("{}{text}", note.body)
            } else {
                format!("{}\n{text}", note.body)
            };
            let updated = save_note_body_revision_only(
                &ctx.db,
                &note,
                None,
                Some(new_body),
                None,
                None,
                None,
                None,
                None,
                ctx.user_id,
                &device_id,
                "AI append",
            )
            .await?;
            Ok(note_json(&updated, true))
        })
    }
}

struct LogTimeEntryTool(String);
impl Tool for LogTimeEntryTool {
    fn name(&self) -> &'static str {
        "log_time_entry"
    }
    fn description(&self) -> &'static str {
        "Log a completed time entry with explicit start and end UTC timestamps."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["start", "end"],
            "properties": {
                "description": { "type": "string" },
                "start": { "type": "string" },
                "end": { "type": "string" },
                "project_id": { "type": "string" },
                "task_id": { "type": "string" },
                "member_id": { "type": "string" },
                "billable": { "type": "boolean" },
                "tags": { "type": "array", "items": { "type": "string" } }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (member, perms) = require_member(ctx).await?;
            let target_member = resolve_target_member(
                &ctx.db,
                ctx.organization_id,
                &member,
                &perms,
                &args,
                "time-entries:create:own",
                "time-entries:create:all",
            )
            .await?;
            let start = parse_datetime_utc(&req_str(&args, "start")?)?;
            let end = parse_datetime_utc(&req_str(&args, "end")?)?;
            let description = opt_str(&args, "description").unwrap_or_default();
            let project_id = opt_uuid(&args, "project_id")?;
            let task_id = opt_uuid(&args, "task_id")?;
            let billable = opt_bool(&args, "billable").unwrap_or(true);
            let tags = opt_uuid_vec(&args, "tags")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let entry = backend
                .create_time_entry(
                    ctx.organization_id,
                    ctx.user_id,
                    target_member,
                    project_id,
                    task_id,
                    &description,
                    billable,
                    tags,
                    start,
                    Some(end),
                )
                .await?;
            Ok(entry_json(&entry))
        })
    }
}

// ===========================================================================
// WriteHigh 工具（7 个，恒需人工确认卡片）
// ===========================================================================

struct UpdateTaskTool(String);
impl Tool for UpdateTaskTool {
    fn name(&self) -> &'static str {
        "update_task"
    }
    fn description(&self) -> &'static str {
        "Update fields on an existing task in the current organization."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["task_id"],
            "properties": {
                "task_id": { "type": "string" },
                "name": { "type": "string" },
                "status": { "type": "string", "enum": ["todo", "doing", "done", "dropped"] },
                "project_id": { "type": ["string", "null"] },
                "estimate_minutes": { "type": ["integer", "null"] },
                "remaining_minutes": { "type": ["integer", "null"] },
                "priority": { "type": "integer" },
                "assignee_id": { "type": ["string", "null"] },
                "parent_id": { "type": ["string", "null"] },
                "due_at": { "type": ["string", "null"] },
                "schedule_pinned": { "type": "boolean" },
                "order_key": { "type": ["string", "null"] },
                "recurrence_rule": { "type": ["string", "null"] },
                "difficulty": { "type": "string", "enum": ["trivial", "easy", "normal", "hard"] }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:update")?;
            let task_id = req_uuid(&args, "task_id")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let repos = backend.repos();
            let existing = repos
                .task_find_in_org(task_id, ctx.organization_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("task".into()))?;
            if let Some(pid) = existing.project_id {
                ensure_project_visible(&backend, ctx, &perms, pid, "tasks:update:all").await?;
            }

            let was_done = existing.status_enum() == TaskStatus::Done;
            let requested_status = match opt_str(&args, "status") {
                Some(s) => Some(
                    TaskStatus::parse(&s)
                        .ok_or_else(|| KejianError::BadRequest(format!("invalid status: {s}")))?,
                ),
                None => None,
            };
            let transitioning_to_done = !was_done && requested_status == Some(TaskStatus::Done);
            let new_version = existing.sync_version + 1;
            let mut am: tasks::ActiveModel = existing.into();
            am = am.reset_all();
            if let Some(n) = opt_str(&args, "name") {
                if n.trim().is_empty() {
                    return Err(KejianError::BadRequest("task name must not be empty".into()));
                }
                am.name = Set(n.trim().to_string());
            }
            if !transitioning_to_done
                && let Some(st) = requested_status
            {
                am.set_status(st);
            }
            if args.get("project_id").is_some() {
                let pid = opt_uuid(&args, "project_id")?;
                if let Some(p) = pid {
                    ensure_project_visible(&backend, ctx, &perms, p, "tasks:update:all").await?;
                }
                am.project_id = Set(pid);
            }
            if args.get("estimate_minutes").is_some() {
                let em = opt_i32(&args, "estimate_minutes");
                am.estimate_minutes = Set(em);
                am.estimated_time = Set(em.map(|m| i64::from(m) * 60));
            }
            if args.get("remaining_minutes").is_some() {
                am.remaining_minutes = Set(opt_i32(&args, "remaining_minutes"));
            }
            if let Some(p) = opt_i32(&args, "priority") {
                am.priority = Set(p);
            }
            if args.get("assignee_id").is_some() {
                let aid = opt_uuid(&args, "assignee_id")?;
                if let Some(a) = aid
                    && repos.find_member_in_org(a, ctx.organization_id).await?.is_none()
                {
                    return Err(KejianError::NotFound("assignee member".into()));
                }
                am.assignee_id = Set(aid);
            }
            if args.get("parent_id").is_some() {
                let pid = opt_uuid(&args, "parent_id")?;
                if pid == Some(task_id) {
                    return Err(KejianError::BadRequest("task cannot be its own parent".into()));
                }
                if let Some(p) = pid
                    && repos.task_find_in_org(p, ctx.organization_id).await?.is_none()
                {
                    return Err(KejianError::NotFound("parent task".into()));
                }
                am.parent_id = Set(pid);
            }
            if args.get("due_at").is_some() {
                let due = match args.get("due_at") {
                    Some(Value::Null) | None => None,
                    Some(Value::String(s)) if s.trim().is_empty() => None,
                    Some(Value::String(s)) => Some(parse_datetime_utc(s)?),
                    _ => return Err(KejianError::BadRequest("due_at must be a string or null".into())),
                };
                am.due_at = Set(due);
            }
            if let Some(pinned) = opt_bool(&args, "schedule_pinned") {
                am.schedule_pinned = Set(pinned);
            }
            if args.get("order_key").is_some() {
                am.order_key = Set(opt_str(&args, "order_key"));
            }
            if args.get("recurrence_rule").is_some() {
                let raw = opt_str(&args, "recurrence_rule");
                am.recurrence_rule = Set(kejian_core::recurrence::normalize_recurrence_rule(raw.as_deref())?);
            }
            if let Some(diff) = opt_str(&args, "difficulty") {
                am.difficulty = Set(kejian_core::gamification::TaskDifficulty::normalize(Some(&diff))?);
            }
            am.sync_version = Set(new_version);
            am.updated_at = Set(Some(Utc::now().naive_utc()));
            am.last_modified_by = Set(Some(ctx.user_id));
            am.last_device_id = Set(Some(device_id.clone()));
            let mut updated = am.update(&ctx.db).await?;
            let mut extra_spawned = None;
            let mut extra_gam = None;
            if transitioning_to_done {
                let outcome = backend
                    .complete_task_with_gamification(
                        ctx.organization_id,
                        ctx.user_id,
                        task_id,
                        TaskStatus::Done,
                    )
                    .await?;
                updated = outcome.task;
                extra_spawned = outcome.spawned_task.as_ref().map(task_json);
                if outcome.delta_xp > 0 || outcome.delta_coins > 0 {
                    extra_gam = Some(json!({
                        "delta_xp": outcome.delta_xp,
                        "delta_coins": outcome.delta_coins,
                        "leveled_up": outcome.leveled_up,
                    }));
                }
            }
            let sync_payload = task_json(&updated);
            append_change(
                &ctx.db,
                None,
                NewChange {
                    organization_id: ctx.organization_id,
                    entity_type: "task",
                    entity_id: updated.id,
                    op: SyncOp::Upsert,
                    version: updated.sync_version,
                    device_id: &device_id,
                    actor_user_id: Some(ctx.user_id),
                    payload: &sync_payload,
                },
            )
            .await?;
            let mut resp = sync_payload;
            if let Some(sp) = extra_spawned {
                resp["spawned_task"] = sp;
            }
            if let Some(g) = extra_gam {
                resp["gamification"] = g;
            }
            Ok(resp)
        })
    }
}

struct DeleteTaskTool(String);
impl Tool for DeleteTaskTool {
    fn name(&self) -> &'static str {
        "delete_task"
    }
    fn description(&self) -> &'static str {
        "Soft-delete a task (tombstone) in the current organization."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["task_id"],
            "properties": {
                "task_id": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:delete")?;
            let task_id = req_uuid(&args, "task_id")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let existing = backend
                .repos()
                .task_find_in_org(task_id, ctx.organization_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("task".into()))?;
            if let Some(pid) = existing.project_id {
                ensure_project_visible(&backend, ctx, &perms, pid, "tasks:delete:all").await?;
            }
            let now = Utc::now();
            let new_version = existing.sync_version + 1;
            let mut am: tasks::ActiveModel = existing.into();
            am = am.reset_all();
            am.deleted_at = Set(Some(now.naive_utc()));
            am.updated_at = Set(Some(now.naive_utc()));
            am.sync_version = Set(new_version);
            am.last_modified_by = Set(Some(ctx.user_id));
            am.last_device_id = Set(Some(device_id.clone()));
            am.update(&ctx.db).await?;
            let payload = json!({ "deleted": true, "deleted_at": now.to_rfc3339() });
            append_change(
                &ctx.db,
                None,
                NewChange {
                    organization_id: ctx.organization_id,
                    entity_type: "task",
                    entity_id: task_id,
                    op: SyncOp::Delete,
                    version: new_version,
                    device_id: &device_id,
                    actor_user_id: Some(ctx.user_id),
                    payload: &payload,
                },
            )
            .await?;
            Ok(json!({ "id": task_id, "deleted": true }))
        })
    }
}

struct UpdateNoteTool(String);
impl Tool for UpdateNoteTool {
    fn name(&self) -> &'static str {
        "update_note"
    }
    fn description(&self) -> &'static str {
        "Update a visible note's title, body, visibility, tags, or flags (private notes restricted to author)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["note_id"],
            "properties": {
                "note_id": { "type": "string" },
                "title": { "type": "string" },
                "body": { "type": "string" },
                "visibility": { "type": "string", "enum": ["org", "private"] },
                "tags": { "type": "array", "items": { "type": "string" } },
                "pinned": { "type": "boolean" },
                "archived": { "type": "boolean" },
                "auto_extract_tasks": { "type": "boolean" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "organizations:view")?;
            let note_id = req_uuid(&args, "note_id")?;
            let note = load_note_checked(&ctx.db, ctx.organization_id, ctx.user_id, note_id).await?;
            let visibility = match opt_str(&args, "visibility") {
                Some(v) => {
                    if note.author_id != ctx.user_id {
                        return Err(KejianError::Forbidden("仅作者可修改笔记可见性".into()));
                    }
                    match v.as_str() {
                        "org" | "private" => Some(v),
                        other => {
                            return Err(KejianError::BadRequest(format!(
                                "invalid note visibility: {other}"
                            )));
                        }
                    }
                }
                None => None,
            };
            let title = opt_str(&args, "title");
            let body = opt_str(&args, "body");
            let tags = opt_str_vec(&args, "tags");
            let pinned = opt_bool(&args, "pinned");
            let archived = opt_bool(&args, "archived");
            let auto_extract = opt_bool(&args, "auto_extract_tasks");
            let updated = save_note_body_revision_only(
                &ctx.db,
                &note,
                title,
                body,
                visibility,
                tags,
                pinned,
                archived,
                auto_extract,
                ctx.user_id,
                &device_id,
                "AI update",
            )
            .await?;
            Ok(note_json(&updated, true))
        })
    }
}

struct ApplyScheduleTool(String);
impl Tool for ApplyScheduleTool {
    fn name(&self) -> &'static str {
        "apply_schedule"
    }
    fn description(&self) -> &'static str {
        "Compute and apply schedule changes for unpinned tasks (schedule_pinned tasks are protected)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "from_date": { "type": "string", "description": "YYYY-MM-DD" },
                "horizon_days": { "type": "integer", "minimum": 1, "maximum": 365 },
                "task_ids": { "type": "array", "items": { "type": "string" } }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:update:all")?;
            let req = load_schedule_request_from_args(&ctx.db, ctx.organization_id, None, &args).await?;
            let preview = filter_preview_tasks(Scheduler::preview(&req)?, &args)?;
            let mut store = DbScheduleStore {
                db: ctx.db.clone(),
                user_id: ctx.user_id,
                device_id,
                updated_payloads: Vec::new(),
            };
            let applied_count = Scheduler::apply(&mut store, ctx.organization_id, &preview).await?;
            Ok(json!({
                "applied_count": applied_count,
                "preview": serde_json::to_value(preview)?,
            }))
        })
    }
}

struct CreateProjectTool(String);
impl Tool for CreateProjectTool {
    fn name(&self) -> &'static str {
        "create_project"
    }
    fn description(&self) -> &'static str {
        "Create a new project in the current organization."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "color": { "type": "string", "description": "#RRGGBB" },
                "client_id": { "type": "string" },
                "is_public": { "type": "boolean" },
                "is_billable": { "type": "boolean" },
                "billable_rate": { "type": "integer" },
                "estimated_minutes": { "type": "integer", "minimum": 0 }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "projects:create")?;
            let name = req_str(&args, "name")?;
            let color = match opt_str(&args, "color") {
                Some(c) => parse_hex_color(&c)?,
                None => "#4f46e5".to_string(),
            };
            let client_id = opt_uuid(&args, "client_id")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let repos = backend.repos();
            if let Some(cid) = client_id
                && clients::Entity::find_by_id(cid)
                    .filter(clients::Column::OrganizationId.eq(ctx.organization_id))
                    .filter(clients::Column::DeletedAt.is_null())
                    .one(&ctx.db)
                    .await?
                    .is_none()
            {
                return Err(KejianError::NotFound("client".into()));
            }
            if repos
                .project_name_exists(&name, ctx.organization_id, client_id, None)
                .await?
            {
                return Err(KejianError::BadRequest(
                    "The name has already been taken.".into(),
                ));
            }
            let now = Utc::now().naive_utc();
            let am = projects::ActiveModel {
                id: Set(Uuid::new_v4()),
                name: Set(name),
                color: Set(color),
                billable_rate: Set(opt_i32(&args, "billable_rate")),
                is_public: Set(opt_bool(&args, "is_public").unwrap_or(true)),
                client_id: Set(client_id),
                organization_id: Set(ctx.organization_id),
                is_billable: Set(opt_bool(&args, "is_billable").unwrap_or(false)),
                estimated_time: Set(opt_i32(&args, "estimated_minutes").map(|m| i64::from(m) * 60)),
                spent_time: Set(0),
                archived_at: Set(None),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(ctx.user_id)),
                last_device_id: Set(Some(device_id.clone())),
            };
            let project = repos.project_insert(am).await?;
            let payload = project_json(&project);
            append_change(
                &ctx.db,
                None,
                NewChange {
                    organization_id: ctx.organization_id,
                    entity_type: "project",
                    entity_id: project.id,
                    op: SyncOp::Upsert,
                    version: project.sync_version,
                    device_id: &device_id,
                    actor_user_id: Some(ctx.user_id),
                    payload: &payload,
                },
            )
            .await?;
            Ok(payload)
        })
    }
}

struct AddDependencyTool(String);
impl Tool for AddDependencyTool {
    fn name(&self) -> &'static str {
        "add_dependency"
    }
    fn description(&self) -> &'static str {
        "Add a task/project dependency edge after DAG cycle validation."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["predecessor_id", "successor_id"],
            "properties": {
                "predecessor_type": { "type": "string", "enum": ["task", "project"] },
                "predecessor_id": { "type": "string" },
                "successor_type": { "type": "string", "enum": ["task", "project"] },
                "successor_id": { "type": "string" },
                "dep_type": { "type": "string", "enum": ["FS", "SS", "FF", "SF"] },
                "lag_minutes": { "type": "integer" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:update")?;
            let pred_type = opt_str(&args, "predecessor_type").unwrap_or_else(|| "task".into());
            let succ_type = opt_str(&args, "successor_type").unwrap_or_else(|| "task".into());
            let pred = NodeRef::new(&pred_type, req_uuid(&args, "predecessor_id")?);
            let succ = NodeRef::new(&succ_type, req_uuid(&args, "successor_id")?);
            let dep_type = match opt_str(&args, "dep_type").as_deref() {
                Some("FS") | None => DepType::Fs,
                Some("SS") => DepType::Ss,
                Some("FF") => DepType::Ff,
                Some("SF") => DepType::Sf,
                Some(other) => {
                    return Err(KejianError::BadRequest(format!("invalid dep_type: {other}")));
                }
            };
            let lag_minutes = opt_i32(&args, "lag_minutes").unwrap_or(0);
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            validate_node_in_org(&backend, ctx.organization_id, &pred).await?;
            validate_node_in_org(&backend, ctx.organization_id, &succ).await?;
            let dep = backend
                .add_dependency(ctx.organization_id, pred, succ, dep_type, lag_minutes)
                .await?;
            Ok(json!({
                "id": dep.id,
                "organization_id": dep.organization_id,
                "predecessor_type": dep.predecessor_type,
                "predecessor_id": dep.predecessor_id,
                "successor_type": dep.successor_type,
                "successor_id": dep.successor_id,
                "dep_type": dep.dep_type,
                "lag_minutes": dep.lag_minutes,
            }))
        })
    }
}

struct ResolveConflictTool(String);
impl Tool for ResolveConflictTool {
    fn name(&self) -> &'static str {
        "resolve_conflict"
    }
    fn description(&self) -> &'static str {
        "Resolve an open sync conflict via scoped three-way resolution."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["conflict_id"],
            "properties": {
                "conflict_id": { "type": "string" },
                "kind": { "type": "string", "enum": ["keep_local", "keep_remote", "merge"] },
                "fields": { "type": "object" },
                "note_body": { "type": "string" },
                "resolution": { "type": ["string", "object"] }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move { execute_resolve_conflict(ctx, None, args, &device_id).await })
    }
}

// ===========================================================================
// 笔记修订安全保存（不注入伪造 EntitySink，D13 提取留给带 sink 的 save_body）
// ===========================================================================

#[allow(clippy::too_many_arguments)]
async fn save_note_body_revision_only(
    db: &DatabaseConnection,
    note: &notes::Model,
    title: Option<String>,
    body: Option<String>,
    visibility: Option<String>,
    tags: Option<Vec<String>>,
    pinned: Option<bool>,
    archived: Option<bool>,
    auto_extract_tasks: Option<bool>,
    actor_user_id: Id,
    device_id: &str,
    summary: &str,
) -> KejianResult<notes::Model> {
    let tx = db.begin().await?;
    let now = Utc::now().naive_utc();
    let new_title = title.unwrap_or_else(|| note.title.clone());
    let (new_body, new_format) = match body {
        Some(b) => {
            if note_engine::looks_like_docxml(&b) {
                let _ = note_engine::parse_docxml(&b)?;
                (b, "docxml".to_string())
            } else if note.format_enum() == NoteFormat::Docxml {
                (note_engine::markdown_to_docxml(&b, &new_title), "docxml".to_string())
            } else {
                (b, note.format.clone())
            }
        }
        None => (note.body.clone(), note.format.clone()),
    };
    if new_body != note.body {
        note_revisions::ActiveModel {
            id: Set(Uuid::new_v4()),
            note_id: Set(note.id),
            organization_id: Set(note.organization_id),
            author_id: Set(actor_user_id),
            body: Set(note.body.clone()),
            summary: Set(Some(summary.to_string())),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(actor_user_id)),
            last_device_id: Set(Some(device_id.to_string())),
        }
        .insert(&tx)
        .await?;
    }
    let new_version = note.sync_version + 1;
    let am = notes::ActiveModel {
        id: Unchanged(note.id),
        title: Set(new_title.clone()),
        slug: Set(Some(kejian_notes::slugify(&new_title))),
        format: Set(new_format),
        body: Set(new_body.clone()),
        body_plain: Set(note_engine::plain_text(&new_body, &new_title)),
        visibility: Set(visibility.unwrap_or_else(|| note.visibility.clone())),
        tags: Set(match tags {
            Some(t) => serde_json::json!(t),
            None => note.tags.clone(),
        }),
        pinned: Set(pinned.unwrap_or(note.pinned)),
        archived: Set(archived.unwrap_or(note.archived)),
        auto_extract_tasks: Set(auto_extract_tasks.unwrap_or(note.auto_extract_tasks)),
        updated_at: Set(Some(now)),
        sync_version: Set(new_version),
        last_modified_by: Set(Some(actor_user_id)),
        last_device_id: Set(Some(device_id.to_string())),
        ..Default::default()
    };
    let updated = am.update(&tx).await?;
    let payload = note_json(&updated, true);
    insert_change_row(
        &tx,
        NewChange {
            organization_id: updated.organization_id,
            entity_type: "note",
            entity_id: updated.id,
            op: SyncOp::Upsert,
            version: updated.sync_version,
            device_id,
            actor_user_id: Some(actor_user_id),
            payload: &payload,
        },
    )
    .await?;
    tx.commit().await?;

    let svc = NotesService::new(db.clone());
    let _ = svc
        .refresh_note_links(updated.organization_id, updated.id)
        .await;
    Ok(updated)
}

// ===========================================================================
// 国风游戏化 / 功课 / 雅赏 / AI 目标规划工具（M0006，共 7 个）
// ===========================================================================

struct ListHabitsTool;
impl Tool for ListHabitsTool {
    fn name(&self) -> &'static str {
        "list_habits"
    }
    fn description(&self) -> &'static str {
        "List the authenticated user's active habits (功课/日课) in the current organization."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "include_archived": { "type": "boolean" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let include_archived = opt_bool(&args, "include_archived").unwrap_or(false);
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let rows = backend
                .list_habits(ctx.organization_id, ctx.user_id, include_archived)
                .await?;
            let data: Vec<Value> = rows
                .iter()
                .map(kejian_core::resources::habit_json)
                .collect();
            Ok(json!({ "habits": data, "count": data.len() }))
        })
    }
}

struct ListRewardsTool;
impl Tool for ListRewardsTool {
    fn name(&self) -> &'static str {
        "list_rewards"
    }
    fn description(&self) -> &'static str {
        "List the authenticated user's custom rewards (雅赏阁) redeemable with 青蚨 coins."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "include_archived": { "type": "boolean" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let include_archived = opt_bool(&args, "include_archived").unwrap_or(false);
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let rows = backend
                .list_rewards(ctx.organization_id, ctx.user_id, include_archived)
                .await?;
            let data: Vec<Value> = rows
                .iter()
                .map(kejian_core::resources::reward_json)
                .collect();
            Ok(json!({ "rewards": data, "count": data.len() }))
        })
    }
}

struct GetGamificationStatusTool;
impl Tool for GetGamificationStatusTool {
    fn name(&self) -> &'static str {
        "get_gamification_status"
    }
    fn description(&self) -> &'static str {
        "Get the caller's Chinese-style gamification profile (品阶/修为/心力/青蚨/休沐模式/篆印徽章)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }
    fn args_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, _args: Value) -> ToolFuture<'a> {
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let backend = KejianBackend::new(ctx.db.clone(), "ai");
            let prof = backend
                .get_or_create_gamification_profile(ctx.organization_id, ctx.user_id)
                .await?;
            let habits = backend.list_habits(ctx.organization_id, ctx.user_id, true).await?;
            let rewards = backend.list_rewards(ctx.organization_id, ctx.user_id, true).await?;
            let best_streak = habits.iter().map(|h| h.best_streak).max().unwrap_or(0);
            let total_pos = habits.iter().map(|h| h.positive_count).sum();
            let total_redeemed = rewards.iter().map(|r| r.redeemed_count).sum();
            let seals = kejian_core::gamification::evaluate_seals(
                prof.level,
                best_streak,
                prof.total_focus_xp_minutes,
                total_redeemed,
                total_pos,
            );
            let mut val = kejian_core::resources::gamification_profile_json(&prof);
            val["seals"] = Value::Array(
                seals
                    .into_iter()
                    .map(|s| {
                        json!({
                            "code": s.code,
                            "name": s.name,
                            "condition": s.condition,
                            "unlocked": s.unlocked,
                        })
                    })
                    .collect(),
            );
            Ok(val)
        })
    }
}

struct CreateHabitTool(String);
impl Tool for CreateHabitTool {
    fn name(&self) -> &'static str {
        "create_habit"
    }
    fn description(&self) -> &'static str {
        "Create a new habit (功课/日课) for the authenticated user."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["title"],
            "properties": {
                "title": { "type": "string" },
                "project_id": { "type": ["string", "null"] },
                "kind": { "type": "string", "enum": ["positive", "negative", "both"] },
                "cadence_rule": { "type": "string", "description": "daily|weekdays|weekly:1,3,5|monthly:1|interval:2d|free" },
                "difficulty": { "type": "string", "enum": ["trivial", "easy", "normal", "hard"] },
                "target_time": { "type": "string" },
                "color": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let title = req_str(&args, "title")?;
            let project_id = opt_uuid(&args, "project_id")?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let h = backend
                .create_habit(
                    ctx.organization_id,
                    ctx.user_id,
                    project_id,
                    &title,
                    opt_str(&args, "kind").as_deref(),
                    opt_str(&args, "cadence_rule").as_deref(),
                    opt_str(&args, "difficulty").as_deref(),
                    opt_str(&args, "target_time").as_deref(),
                    opt_str(&args, "color").as_deref(),
                )
                .await?;
            Ok(kejian_core::resources::habit_json(&h))
        })
    }
}

struct CheckinHabitTool(String);
impl Tool for CheckinHabitTool {
    fn name(&self) -> &'static str {
        "checkin_habit"
    }
    fn description(&self) -> &'static str {
        "Check in a habit (direction: pos|neg|skip) and update streaks, XP (修为), HP (心力), and coins (青蚨)."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["habit_id", "direction"],
            "properties": {
                "habit_id": { "type": "string" },
                "direction": { "type": "string", "enum": ["pos", "neg", "skip"] },
                "log_date": { "type": "string", "description": "YYYY-MM-DD" },
                "note": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let habit_id = req_uuid(&args, "habit_id")?;
            let direction = req_str(&args, "direction")?;
            let date = opt_str(&args, "log_date")
                .as_deref()
                .map(|s| {
                    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                        .map_err(|_| KejianError::BadRequest("invalid log_date".into()))
                })
                .transpose()?;
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let out = backend
                .checkin_habit(
                    ctx.organization_id,
                    ctx.user_id,
                    habit_id,
                    &direction,
                    date,
                    opt_str(&args, "note").as_deref(),
                )
                .await?;
            Ok(json!({
                "habit": kejian_core::resources::habit_json(&out.habit),
                "log": kejian_core::resources::habit_log_json(&out.log),
                "profile": kejian_core::resources::gamification_profile_json(&out.profile),
                "leveled_up": out.leveled_up,
                "hp_reset": out.hp_reset,
            }))
        })
    }
}

struct CreateRewardTool(String);
impl Tool for CreateRewardTool {
    fn name(&self) -> &'static str {
        "create_reward"
    }
    fn description(&self) -> &'static str {
        "Create a custom redeemable reward (雅赏) in the caller's reward shop."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteLow
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["title"],
            "properties": {
                "title": { "type": "string" },
                "description": { "type": "string" },
                "cost_coins": { "type": "integer", "minimum": 1, "maximum": 100000 },
                "color": { "type": "string" }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:view")?;
            let title = req_str(&args, "title")?;
            let cost = opt_i32(&args, "cost_coins").unwrap_or(20);
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let rw = backend
                .create_reward(
                    ctx.organization_id,
                    ctx.user_id,
                    &title,
                    opt_str(&args, "description").as_deref(),
                    cost,
                    opt_str(&args, "color").as_deref(),
                )
                .await?;
            Ok(kejian_core::resources::reward_json(&rw))
        })
    }
}

struct PlanGamifiedGoalsTool(String);
impl Tool for PlanGamifiedGoalsTool {
    fn name(&self) -> &'static str {
        "plan_gamified_goals"
    }
    fn description(&self) -> &'static str {
        "Batch-create a cohesive Chinese-style gamified plan (recurring tasks, habits, and custom rewards) for a user goal. Always staged for human approval."
    }
    fn risk(&self) -> RiskLevel {
        RiskLevel::WriteHigh
    }
    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["goal_summary"],
            "properties": {
                "goal_summary": { "type": "string" },
                "project_id": { "type": ["string", "null"] },
                "tasks": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["title"],
                        "properties": {
                            "title": { "type": "string" },
                            "recurrence_rule": { "type": ["string", "null"] },
                            "difficulty": { "type": "string", "enum": ["trivial", "easy", "normal", "hard"] },
                            "estimate_minutes": { "type": "integer", "minimum": 5, "maximum": 480 }
                        }
                    }
                },
                "habits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["title"],
                        "properties": {
                            "title": { "type": "string" },
                            "kind": { "type": "string", "enum": ["positive", "negative", "both"] },
                            "cadence_rule": { "type": "string" },
                            "difficulty": { "type": "string", "enum": ["trivial", "easy", "normal", "hard"] }
                        }
                    }
                },
                "rewards": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["title"],
                        "properties": {
                            "title": { "type": "string" },
                            "description": { "type": "string" },
                            "cost_coins": { "type": "integer", "minimum": 1, "maximum": 100000 }
                        }
                    }
                }
            }
        })
    }
    fn call<'a>(&'a self, ctx: &'a ToolContext, args: Value) -> ToolFuture<'a> {
        let device_id = self.0.clone();
        Box::pin(async move {
            let (_member, perms) = require_member(ctx).await?;
            require_permission(&perms, "tasks:create")?;
            let project_id = opt_uuid(&args, "project_id")?;
            let summary = opt_str(&args, "goal_summary").unwrap_or_else(|| "AI 目标规划".into());
            let mut draft = kejian_core::gamification::GamifiedPlanDraft {
                summary: summary.clone(),
                tasks: Vec::new(),
                habits: Vec::new(),
                rewards: Vec::new(),
            };
            if let Some(arr) = args.get("tasks").and_then(Value::as_array) {
                for item in arr {
                    if let Some(title) = item.get("title").and_then(Value::as_str) {
                        draft.tasks.push(kejian_core::gamification::PlannedTaskDraft {
                            title: title.to_string(),
                            recurrence_rule: item
                                .get("recurrence_rule")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            difficulty: item
                                .get("difficulty")
                                .and_then(Value::as_str)
                                .unwrap_or("normal")
                                .to_string(),
                            estimate_minutes: item
                                .get("estimate_minutes")
                                .and_then(Value::as_i64)
                                .unwrap_or(30) as i32,
                            selected: true,
                        });
                    }
                }
            }
            if let Some(arr) = args.get("habits").and_then(Value::as_array) {
                for item in arr {
                    if let Some(title) = item.get("title").and_then(Value::as_str) {
                        draft.habits.push(kejian_core::gamification::PlannedHabitDraft {
                            title: title.to_string(),
                            kind: item
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("positive")
                                .to_string(),
                            cadence_rule: item
                                .get("cadence_rule")
                                .and_then(Value::as_str)
                                .unwrap_or("daily")
                                .to_string(),
                            difficulty: item
                                .get("difficulty")
                                .and_then(Value::as_str)
                                .unwrap_or("normal")
                                .to_string(),
                            selected: true,
                        });
                    }
                }
            }
            if let Some(arr) = args.get("rewards").and_then(Value::as_array) {
                for item in arr {
                    if let Some(title) = item.get("title").and_then(Value::as_str) {
                        draft.rewards.push(kejian_core::gamification::PlannedRewardDraft {
                            title: title.to_string(),
                            description: item
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            cost_coins: item
                                .get("cost_coins")
                                .and_then(Value::as_i64)
                                .unwrap_or(20) as i32,
                            selected: true,
                        });
                    }
                }
            }
            let backend = KejianBackend::new(ctx.db.clone(), &device_id);
            let applied = backend
                .apply_gamified_plan(ctx.organization_id, ctx.user_id, project_id, &draft)
                .await?;
            Ok(json!({
                "summary": summary,
                "applied": applied,
            }))
        })
    }
}
