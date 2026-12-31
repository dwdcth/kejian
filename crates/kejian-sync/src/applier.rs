//! 同步内核的业务表物化适配器（[`EntityApplier`] 实现）、标准载荷构造与
//! 服务端未发布变更提升逻辑。
//!
//! 同一实现同时服务于：
//! - `kejian-server`（[`CoreEntityApplier::server`]：严格校验 `time_entry` 归属 RBAC）；
//! - `kejian-ui` 桌面端（[`CoreEntityApplier::client`]：信任服务端已授权的 pull/裁决变更）。

use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, NaiveDateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, Set, TransactionTrait,
};
use serde_json::Value;
use kejian_core::entities::{
    ai_pending_actions, ai_providers, clients, fixed_events, gamification_profiles, habit_logs,
    habits, member_leaves, note_entity_refs, notes, projects, resource_calendars, rewards,
    settings, tags, task_dependencies, tasks, time_entries,
};
use kejian_core::{EntityType, Id, KejianError, KejianResult, SyncEvent, SyncOp};

use crate::change_log::{insert_change_row, make_tombstone, NewChange};
use crate::engine::{load_server_state, ApplyContext, EntityApplier};
use crate::entities;
use crate::events::SyncEventBus;

/// 实体写入所需的 RBAC 权限名映射（同步 push 使用）。
pub fn sync_write_permission(entity_type: &str) -> &'static str {
    match entity_type {
        "task" => "tasks:update",
        "time_entry" => "time-entries:update:own",
        "project" => "projects:update",
        "client" => "clients:update",
        "tag" => "tags:update",
        "note" | "note_revision" | "note_link" | "note_entity_ref" => "tasks:view",
        "habit" | "habit_log" | "reward" | "gamification_profile" => "tasks:view",
        "task_dependency" => "tasks:update",
        "resource_calendar" | "member_leave" | "fixed_event" => "organizations:update",
        "ai_provider" | "ai_pending_action" => "organizations:update",
        "setting" => "organizations:update",
        "organization" => "organizations:update",
        "member" => "members:update",
        _ => "organizations:update",
    }
}

/// 实体是否属于受支持的可同步实体（单一权威来源：`EntityType::is_synced`）。
pub fn is_valid_sync_entity(entity_type: &str) -> bool {
    EntityType::from_str_opt(entity_type).is_some_and(|t| t.is_synced())
}

/// 项目标准同步载荷（供服务端发布与桌面端推送共享）。
pub fn project_payload(p: &projects::Model) -> Value {
    serde_json::json!({
        "name": p.name,
        "color": p.color,
        "billable_rate": p.billable_rate,
        "is_billable": p.is_billable,
        "is_public": p.is_public,
        "client_id": p.client_id,
        "estimated_time": p.estimated_time,
    })
}

/// 任务标准同步载荷（供服务端发布与桌面端推送共享）。
pub fn task_payload(t: &tasks::Model) -> Value {
    serde_json::json!({
        "name": t.name,
        "project_id": t.project_id,
        "status": t.status,
        "priority": t.priority,
        "estimate_minutes": t.estimate_minutes,
        "remaining_minutes": t.remaining_minutes,
        "due_at": t.due_at.map(|d| d.to_rfc3339()),
        "scheduled_start": t.scheduled_start.map(|d| d.to_rfc3339()),
        "scheduled_end": t.scheduled_end.map(|d| d.to_rfc3339()),
        "schedule_pinned": t.schedule_pinned,
        "assignee_id": t.assignee_id,
        "parent_id": t.parent_id,
        "order_key": t.order_key,
        "recurrence_rule": t.recurrence_rule,
        "difficulty": t.difficulty,
    })
}

/// 功课/习惯标准同步载荷。
pub fn habit_payload(h: &habits::Model) -> Value {
    serde_json::json!({
        "user_id": h.user_id,
        "project_id": h.project_id,
        "title": h.title,
        "kind": h.kind,
        "cadence_rule": h.cadence_rule,
        "difficulty": h.difficulty,
        "target_time": h.target_time,
        "color": h.color,
        "streak": h.streak,
        "best_streak": h.best_streak,
        "positive_count": h.positive_count,
        "negative_count": h.negative_count,
        "archived": h.archived,
    })
}

/// 功课打卡流水标准同步载荷。
pub fn habit_log_payload(l: &habit_logs::Model) -> Value {
    serde_json::json!({
        "habit_id": l.habit_id,
        "user_id": l.user_id,
        "log_date": l.log_date,
        "direction": l.direction,
        "delta_xp": l.delta_xp,
        "delta_hp": l.delta_hp,
        "delta_coins": l.delta_coins,
        "note": l.note,
    })
}

/// 雅赏阁奖励标准同步载荷。
pub fn reward_payload(r: &rewards::Model) -> Value {
    serde_json::json!({
        "user_id": r.user_id,
        "title": r.title,
        "description": r.description,
        "cost_coins": r.cost_coins,
        "redeemed_count": r.redeemed_count,
        "color": r.color,
        "archived": r.archived,
    })
}

/// 用户级国风修为档案标准同步载荷。
pub fn gamification_profile_payload(p: &gamification_profiles::Model) -> Value {
    serde_json::json!({
        "user_id": p.user_id,
        "enabled": p.enabled,
        "forgiving_mode": p.forgiving_mode,
        "level": p.level,
        "xp": p.xp,
        "hp": p.hp,
        "max_hp": p.max_hp,
        "coins": p.coins,
        "total_focus_xp_minutes": p.total_focus_xp_minutes,
        "streak_freeze_count": p.streak_freeze_count,
        "last_settled_date": p.last_settled_date,
    })
}

/// 工时条目标准同步载荷（供服务端发布与桌面端推送共享）。
pub fn time_entry_payload(e: &time_entries::Model) -> Value {
    serde_json::json!({
        "description": e.description,
        "start": e.start.and_utc().to_rfc3339(),
        "end": e.end_.map(|d| d.and_utc().to_rfc3339()),
        "billable_rate": e.billable_rate,
        "billable": e.billable,
        "type": e.type_,
        "tags": e.tags,
        "user_id": e.user_id,
        "member_id": e.member_id,
        "project_id": e.project_id,
        "client_id": e.client_id,
        "task_id": e.task_id,
        "color": e.color,
    })
}

/// 组织级 `synced` 设置标准同步载荷（供服务端发布与桌面端推送共享）。
pub fn setting_payload(s: &settings::Model) -> Value {
    serde_json::json!({
        "key": s.key,
        "scope": s.scope,
        "value_json": s.value_json,
    })
}

/// D13 `note_entity_refs` 标准同步载荷（携带父笔记可见性/作者以保证 pull/push 隐私隔离）。
pub fn note_entity_ref_payload(
    r: &note_entity_refs::Model,
    note_visibility: Option<&str>,
    note_author_id: Option<Id>,
) -> Value {
    serde_json::json!({
        "note_id": r.note_id,
        "anchor_id": r.anchor_id,
        "entity_type": r.entity_type,
        "entity_id": r.entity_id,
        "line_hash": r.line_hash,
        "visibility": note_visibility.unwrap_or("org"),
        "author_id": note_author_id,
    })
}

/// 排班依赖边标准同步载荷。
pub fn task_dependency_payload(d: &task_dependencies::Model) -> Value {
    serde_json::json!({
        "predecessor_type": d.predecessor_type,
        "predecessor_id": d.predecessor_id,
        "successor_type": d.successor_type,
        "successor_id": d.successor_id,
        "dep_type": d.dep_type,
        "lag_minutes": d.lag_minutes,
    })
}

/// 组织级 AI 提供商脱敏同步载荷（严禁包含明文或本机包裹后的密文 `api_key_encrypted`）。
pub fn ai_provider_payload(p: &ai_providers::Model) -> Value {
    serde_json::json!({
        "id": p.id,
        "organization_id": p.organization_id,
        "name": p.name,
        "base_url": p.base_url,
        "model": p.model,
        "api_key_hint": p.api_key_hint,
        "has_api_key": p.api_key_encrypted.is_some(),
        "enabled": p.enabled,
    })
}

/// 笔记标准同步载荷（含 `pinned`/`archived`/`parent_note_id`/`format`/`visibility`/`author_id`）。
pub fn note_payload(n: &notes::Model) -> Value {
    serde_json::json!({
        "title": n.title,
        "body": n.body,
        "visibility": n.visibility,
        "author_id": n.author_id,
        "format": n.format,
        "project_id": n.project_id,
        "task_id": n.task_id,
        "time_entry_id": n.time_entry_id,
        "parent_note_id": n.parent_note_id,
        "pinned": n.pinned,
        "archived": n.archived,
        "auto_extract_tasks": n.auto_extract_tasks,
        "tags": n.tags,
    })
}

/// 将 `kejian-sync` 裁决后的变更同事务物化到核心业务表。
#[derive(Debug, Clone, Copy)]
pub struct CoreEntityApplier {
    enforce_time_entry_rbac: bool,
}

impl Default for CoreEntityApplier {
    fn default() -> Self {
        Self::server()
    }
}

impl CoreEntityApplier {
    /// 服务端严格模式：修改/删除他人 `time_entry` 时强制校验 `:all` 权限。
    pub const fn server() -> Self {
        Self {
            enforce_time_entry_rbac: true,
        }
    }

    /// 客户端物化模式：信任服务端授权下发的变更（即使本机缺少同事 `member_id` 行）。
    pub const fn client() -> Self {
        Self {
            enforce_time_entry_rbac: false,
        }
    }
}

impl EntityApplier for CoreEntityApplier {
    fn apply<'a>(
        &'a self,
        txn: &'a DatabaseTransaction,
        ctx: ApplyContext<'a>,
    ) -> Pin<Box<dyn Future<Output = KejianResult<()>> + Send + 'a>> {
        let enforce = self.enforce_time_entry_rbac;
        Box::pin(apply_entity(txn, ctx, enforce))
    }
}

fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn opt_bool(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(Value::as_bool)
}

fn opt_i64(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(Value::as_i64)
}

fn opt_i32(v: &Value, key: &str) -> Option<i32> {
    opt_i64(v, key).and_then(|n| i32::try_from(n).ok())
}

fn opt_uuid(v: &Value, key: &str) -> Option<Id> {
    v.get(key)
        .and_then(Value::as_str)
        .and_then(|s| Id::parse_str(s).ok())
}

fn opt_dt_utc(v: &Value, key: &str) -> Option<DateTime<Utc>> {
    v.get(key)
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn opt_naive_dt(v: &Value, key: &str) -> Option<NaiveDateTime> {
    let s = v.get(key)?.as_str()?;
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.naive_utc())
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ"))
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
        .ok()
}

async fn apply_entity(
    txn: &DatabaseTransaction,
    ctx: ApplyContext<'_>,
    enforce_time_entry_rbac: bool,
) -> KejianResult<()> {
    let now = Utc::now().naive_utc();
    let deleted_at = if ctx.op == SyncOp::Delete {
        Some(now)
    } else {
        None
    };

    match EntityType::from_str_opt(ctx.entity_type) {
        Some(EntityType::Note) => apply_note(txn, &ctx, now, deleted_at).await,
        Some(EntityType::NoteEntityRef) => apply_note_entity_ref(txn, &ctx, now, deleted_at).await,
        Some(EntityType::Task) => apply_task(txn, &ctx, now, deleted_at).await,
        Some(EntityType::TimeEntry) => {
            apply_time_entry(txn, &ctx, now, deleted_at, enforce_time_entry_rbac).await
        }
        Some(EntityType::Project) => apply_project(txn, &ctx, now, deleted_at).await,
        Some(EntityType::Client) => apply_client(txn, &ctx, now, deleted_at).await,
        Some(EntityType::Tag) => apply_tag(txn, &ctx, now, deleted_at).await,
        Some(EntityType::TaskDependency) => apply_dep(txn, &ctx, now, deleted_at).await,
        Some(EntityType::ResourceCalendar) => apply_calendar(txn, &ctx, now, deleted_at).await,
        Some(EntityType::MemberLeave) => apply_leave(txn, &ctx, now, deleted_at).await,
        Some(EntityType::FixedEvent) => apply_fixed_event(txn, &ctx, now, deleted_at).await,
        Some(EntityType::AiProvider) => apply_ai_provider(txn, &ctx, now, deleted_at).await,
        Some(EntityType::AiPendingAction) => {
            apply_ai_pending_action(txn, &ctx, now, deleted_at).await
        }
        Some(EntityType::Setting) => apply_setting(txn, &ctx, now, deleted_at).await,
        Some(EntityType::Habit) => {
            apply_habit(txn, &ctx, now, deleted_at, enforce_time_entry_rbac).await
        }
        Some(EntityType::HabitLog) => {
            apply_habit_log(txn, &ctx, now, deleted_at, enforce_time_entry_rbac).await
        }
        Some(EntityType::Reward) => {
            apply_reward(txn, &ctx, now, deleted_at, enforce_time_entry_rbac).await
        }
        Some(EntityType::GamificationProfile) => {
            apply_gamification_profile(txn, &ctx, now, deleted_at, enforce_time_entry_rbac).await
        }
        Some(
            EntityType::Organization
            | EntityType::Member
            | EntityType::Role
            | EntityType::NoteRevision
            | EntityType::NoteLink
            | EntityType::AiSession
            | EntityType::AiMessage,
        )
        | None => Err(KejianError::BadRequest(format!(
            "unsupported sync entity_type: {}",
            ctx.entity_type
        ))),
    }
}

async fn apply_note(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = notes::Entity::find_by_id(ctx.entity_id)
        .filter(notes::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: notes::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    let title = opt_str(p, "title").unwrap_or_else(|| "Untitled".into());
    let body = opt_str(p, "body").unwrap_or_default();
    let plain = kejian_notes::engine::plain_text(&body, &title);
    let visibility = match opt_str(p, "visibility").as_deref() {
        Some("org") => "org".to_string(),
        _ => "private".to_string(),
    };
    let format = match opt_str(p, "format").as_deref() {
        Some("docxml") => "docxml".to_string(),
        Some("folder") => "folder".to_string(),
        _ => "markdown".to_string(),
    };
    match existing {
        Some(m) => {
            let mut am: notes::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(t) = opt_str(p, "title") {
                am.title = Set(t.clone());
                am.slug = Set(Some(kejian_notes::slugify(&t)));
            }
            if p.get("body").is_some() {
                am.body = Set(body);
                am.body_plain = Set(plain);
            }
            if p.get("visibility").is_some() {
                am.visibility = Set(visibility);
            }
            if p.get("format").is_some() {
                am.format = Set(format);
            }
            if p.get("project_id").is_some() {
                am.project_id = Set(opt_uuid(p, "project_id"));
            }
            if p.get("task_id").is_some() {
                am.task_id = Set(opt_uuid(p, "task_id"));
            }
            if p.get("time_entry_id").is_some() {
                am.time_entry_id = Set(opt_uuid(p, "time_entry_id"));
            }
            if p.get("parent_note_id").is_some() {
                am.parent_note_id = Set(opt_uuid(p, "parent_note_id"));
            }
            if p.get("pinned").is_some() {
                am.pinned = Set(opt_bool(p, "pinned").unwrap_or(false));
            }
            if p.get("archived").is_some() {
                am.archived = Set(opt_bool(p, "archived").unwrap_or(false));
            }
            if p.get("auto_extract_tasks").is_some() {
                am.auto_extract_tasks = Set(opt_bool(p, "auto_extract_tasks").unwrap_or(true));
            }
            if let Some(tags) = p.get("tags") {
                am.tags = Set(tags.clone());
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let author_id = opt_uuid(p, "author_id")
                .or(ctx.actor_user_id)
                .ok_or_else(|| KejianError::BadRequest("note missing author_id".into()))?;
            notes::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                author_id: Set(author_id),
                visibility: Set(visibility),
                title: Set(title.clone()),
                slug: Set(Some(kejian_notes::slugify(&title))),
                format: Set(format),
                body: Set(body),
                body_plain: Set(plain),
                project_id: Set(opt_uuid(p, "project_id")),
                task_id: Set(opt_uuid(p, "task_id")),
                time_entry_id: Set(opt_uuid(p, "time_entry_id")),
                parent_note_id: Set(opt_uuid(p, "parent_note_id")),
                pinned: Set(opt_bool(p, "pinned").unwrap_or(false)),
                archived: Set(opt_bool(p, "archived").unwrap_or(false)),
                tags: Set(p
                    .get("tags")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([]))),
                auto_extract_tasks: Set(opt_bool(p, "auto_extract_tasks").unwrap_or(true)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_task(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = tasks::Entity::find_by_id(ctx.entity_id)
        .filter(tasks::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: tasks::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    match existing {
        Some(m) => {
            let mut am: tasks::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(name) = opt_str(p, "name") {
                am.name = Set(name);
            }
            if p.get("project_id").is_some() {
                am.project_id = Set(opt_uuid(p, "project_id"));
            }
            if let Some(st_s) = opt_str(p, "status")
                && let Some(st) = kejian_core::TaskStatus::parse(&st_s)
            {
                am.set_status(st);
            }
            if p.get("due_at").is_some() {
                am.due_at = Set(opt_dt_utc(p, "due_at"));
            }
            if p.get("scheduled_start").is_some() {
                am.scheduled_start = Set(opt_dt_utc(p, "scheduled_start"));
            }
            if p.get("scheduled_end").is_some() {
                am.scheduled_end = Set(opt_dt_utc(p, "scheduled_end"));
            }
            if p.get("schedule_pinned").is_some() {
                am.schedule_pinned = Set(opt_bool(p, "schedule_pinned").unwrap_or(false));
            }
            if p.get("estimate_minutes").is_some() {
                am.estimate_minutes = Set(opt_i32(p, "estimate_minutes"));
            }
            if p.get("remaining_minutes").is_some() {
                am.remaining_minutes = Set(opt_i32(p, "remaining_minutes"));
            }
            if p.get("priority").is_some() {
                am.priority = Set(opt_i32(p, "priority").unwrap_or(0));
            }
            if p.get("assignee_id").is_some() {
                am.assignee_id = Set(opt_uuid(p, "assignee_id"));
            }
            if p.get("parent_id").is_some() {
                am.parent_id = Set(opt_uuid(p, "parent_id"));
            }
            if p.get("order_key").is_some() {
                am.order_key = Set(opt_str(p, "order_key"));
            }
            if p.get("recurrence_rule").is_some() {
                let raw = opt_str(p, "recurrence_rule");
                let norm = kejian_core::recurrence::normalize_recurrence_rule(raw.as_deref())?;
                am.recurrence_rule = Set(norm);
            }
            if let Some(d) = opt_str(p, "difficulty") {
                am.difficulty = Set(kejian_core::gamification::TaskDifficulty::normalize(Some(&d))?);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let status_s = opt_str(p, "status").unwrap_or_else(|| "todo".into());
            let status =
                kejian_core::TaskStatus::parse(&status_s).unwrap_or(kejian_core::TaskStatus::Todo);
            let mut am = tasks::ActiveModel {
                id: Set(ctx.entity_id),
                name: Set(opt_str(p, "name").unwrap_or_else(|| "Untitled Task".into())),
                project_id: Set(opt_uuid(p, "project_id")),
                organization_id: Set(ctx.organization_id),
                due_at: Set(opt_dt_utc(p, "due_at")),
                scheduled_start: Set(opt_dt_utc(p, "scheduled_start")),
                scheduled_end: Set(opt_dt_utc(p, "scheduled_end")),
                schedule_pinned: Set(opt_bool(p, "schedule_pinned").unwrap_or(false)),
                estimate_minutes: Set(opt_i32(p, "estimate_minutes")),
                remaining_minutes: Set(opt_i32(p, "remaining_minutes")),
                priority: Set(opt_i32(p, "priority").unwrap_or(0)),
                assignee_id: Set(opt_uuid(p, "assignee_id")),
                parent_id: Set(opt_uuid(p, "parent_id")),
                order_key: Set(opt_str(p, "order_key")),
                recurrence_rule: Set(kejian_core::recurrence::normalize_recurrence_rule(
                    opt_str(p, "recurrence_rule").as_deref(),
                )?),
                difficulty: Set(kejian_core::gamification::TaskDifficulty::normalize(
                    opt_str(p, "difficulty").as_deref(),
                )?),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
                ..Default::default()
            };
            am.set_status(status);
            am.insert(txn).await?;
        }
    }
    Ok(())
}

fn parse_payload_color(p: &Value) -> KejianResult<Option<String>> {
    match p.get("color") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                kejian_core::timeline_colors::normalize_hex_color(trimmed)
                    .map(Some)
                    .ok_or_else(|| KejianError::BadRequest("invalid time_entry color".into()))
            }
        }
        Some(_) => Err(KejianError::BadRequest("invalid time_entry color".into())),
    }
}

async fn apply_time_entry(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    enforce_rbac: bool,
) -> KejianResult<()> {
    let existing = time_entries::Entity::find_by_id(ctx.entity_id)
        .filter(time_entries::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    if enforce_rbac
        && let (Some(m), Some(actor)) = (existing.as_ref(), ctx.actor_user_id)
        && m.user_id != actor
    {
        let perms = kejian_core::auth::permissions_in_org(txn, actor, ctx.organization_id).await?;
        let needed = match ctx.op {
            SyncOp::Delete => "time-entries:delete:all",
            SyncOp::Upsert => "time-entries:update:all",
        };
        kejian_core::permissions::require_permission(&perms, needed)?;
    }
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: time_entries::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    match existing {
        Some(m) => {
            let mut am: time_entries::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(desc) = opt_str(p, "description") {
                am.description = Set(desc);
            }
            if let Some(st) = opt_naive_dt(p, "start") {
                am.start = Set(st);
            }
            if p.get("end").is_some() {
                am.end_ = Set(opt_naive_dt(p, "end"));
            }
            if p.get("billable_rate").is_some() {
                am.billable_rate = Set(opt_i32(p, "billable_rate"));
            }
            if p.get("billable").is_some() {
                am.billable = Set(opt_bool(p, "billable").unwrap_or(false));
            }
            if let Some(ty) = opt_str(p, "type") {
                am.type_ = Set(ty);
            }
            if p.get("project_id").is_some() {
                am.project_id = Set(opt_uuid(p, "project_id"));
            }
            if p.get("client_id").is_some() {
                am.client_id = Set(opt_uuid(p, "client_id"));
            }
            if p.get("task_id").is_some() {
                am.task_id = Set(opt_uuid(p, "task_id"));
            }
            if p.get("color").is_some() {
                am.color = Set(parse_payload_color(p)?);
            }
            if let Some(tags) = p.get("tags") {
                am.tags = Set(tags.clone());
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.apply_saving_rules();
            am.update(txn).await?;
        }
        None => {
            let user_id = opt_uuid(p, "user_id")
                .or(ctx.actor_user_id)
                .ok_or_else(|| KejianError::BadRequest("time_entry missing user_id".into()))?;
            let member_id = match opt_uuid(p, "member_id") {
                Some(mid) => mid,
                None => {
                    let found = kejian_core::entities::members::Entity::find()
                        .filter(
                            kejian_core::entities::members::Column::OrganizationId
                                .eq(ctx.organization_id),
                        )
                        .filter(kejian_core::entities::members::Column::UserId.eq(user_id))
                        .filter(kejian_core::entities::members::Column::DeletedAt.is_null())
                        .one(txn)
                        .await?
                        .map(|m| m.id);
                    match (found, enforce_rbac) {
                        (Some(mid), _) => mid,
                        (None, false) => user_id,
                        (None, true) => {
                            return Err(KejianError::BadRequest(
                                "time_entry member not found in organization".into(),
                            ));
                        }
                    }
                }
            };
            let mut am = time_entries::ActiveModel {
                id: Set(ctx.entity_id),
                description: Set(opt_str(p, "description").unwrap_or_default()),
                start: Set(opt_naive_dt(p, "start").unwrap_or(now)),
                end_: Set(opt_naive_dt(p, "end")),
                billable_rate: Set(opt_i32(p, "billable_rate")),
                billable: Set(opt_bool(p, "billable").unwrap_or(true)),
                type_: Set(opt_str(p, "type").unwrap_or_else(|| "work".into())),
                tags: Set(p
                    .get("tags")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([]))),
                user_id: Set(user_id),
                member_id: Set(member_id),
                is_imported: Set(false),
                organization_id: Set(ctx.organization_id),
                project_id: Set(opt_uuid(p, "project_id")),
                client_id: Set(opt_uuid(p, "client_id")),
                task_id: Set(opt_uuid(p, "task_id")),
                color: Set(parse_payload_color(p)?),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
                ..Default::default()
            };
            am.apply_saving_rules();
            am.insert(txn).await?;
        }
    }
    Ok(())
}

async fn apply_project(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = projects::Entity::find_by_id(ctx.entity_id)
        .filter(projects::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: projects::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    match existing {
        Some(m) => {
            let mut am: projects::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(n) = opt_str(p, "name") {
                am.name = Set(n);
            }
            if let Some(c) = opt_str(p, "color") {
                am.color = Set(c);
            }
            if p.get("billable_rate").is_some() {
                am.billable_rate = Set(opt_i32(p, "billable_rate"));
            }
            if p.get("is_billable").is_some() {
                am.is_billable = Set(opt_bool(p, "is_billable").unwrap_or(false));
            }
            if p.get("is_public").is_some() {
                am.is_public = Set(opt_bool(p, "is_public").unwrap_or(false));
            }
            if p.get("estimated_time").is_some() {
                am.estimated_time = Set(opt_i64(p, "estimated_time"));
            }
            if p.get("client_id").is_some() {
                am.client_id = Set(opt_uuid(p, "client_id"));
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        None => {
            projects::ActiveModel {
                id: Set(ctx.entity_id),
                name: Set(opt_str(p, "name").unwrap_or_else(|| "Untitled Project".into())),
                color: Set(opt_str(p, "color").unwrap_or_else(|| "#3B6EF5".into())),
                billable_rate: Set(opt_i32(p, "billable_rate")),
                is_public: Set(opt_bool(p, "is_public").unwrap_or(false)),
                client_id: Set(opt_uuid(p, "client_id")),
                organization_id: Set(ctx.organization_id),
                is_billable: Set(opt_bool(p, "is_billable").unwrap_or(false)),
                estimated_time: Set(opt_i64(p, "estimated_time")),
                spent_time: Set(0),
                archived_at: Set(None),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_client(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = clients::Entity::find_by_id(ctx.entity_id)
        .filter(clients::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: clients::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    match existing {
        Some(m) => {
            let mut am: clients::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(n) = opt_str(p, "name") {
                am.name = Set(n);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        None => {
            clients::ActiveModel {
                id: Set(ctx.entity_id),
                name: Set(opt_str(p, "name").unwrap_or_else(|| "Client".into())),
                organization_id: Set(ctx.organization_id),
                archived_at: Set(None),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_tag(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = tags::Entity::find_by_id(ctx.entity_id)
        .filter(tags::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: tags::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    match existing {
        Some(m) => {
            let mut am: tags::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(n) = opt_str(p, "name") {
                am.name = Set(n);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        None => {
            tags::ActiveModel {
                id: Set(ctx.entity_id),
                name: Set(opt_str(p, "name").unwrap_or_else(|| "tag".into())),
                organization_id: Set(ctx.organization_id),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_dep(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = task_dependencies::Entity::find_by_id(ctx.entity_id)
        .filter(task_dependencies::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: task_dependencies::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    if existing.is_none()
        && let (Some(pred), Some(succ)) = (opt_uuid(p, "predecessor_id"), opt_uuid(p, "successor_id"))
    {
        task_dependencies::ActiveModel {
            id: Set(ctx.entity_id),
            organization_id: Set(ctx.organization_id),
            predecessor_type: Set(opt_str(p, "predecessor_type").unwrap_or_else(|| "task".into())),
            predecessor_id: Set(pred),
            successor_type: Set(opt_str(p, "successor_type").unwrap_or_else(|| "task".into())),
            successor_id: Set(succ),
            dep_type: Set(opt_str(p, "dep_type").unwrap_or_else(|| "FS".into())),
            lag_minutes: Set(opt_i32(p, "lag_minutes").unwrap_or(0)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(ctx.new_seq),
            sync_version: Set(ctx.new_version),
            deleted_at: Set(None),
            last_modified_by: Set(ctx.actor_user_id),
            last_device_id: Set(Some(ctx.device_id.to_owned())),
        }
        .insert(txn)
        .await?;
    }
    Ok(())
}

async fn apply_calendar(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = resource_calendars::Entity::find_by_id(ctx.entity_id)
        .filter(resource_calendars::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: resource_calendars::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    if existing.is_none() {
        resource_calendars::ActiveModel {
            id: Set(ctx.entity_id),
            organization_id: Set(ctx.organization_id),
            member_id: Set(opt_uuid(p, "member_id")),
            name: Set(opt_str(p, "name").unwrap_or_else(|| "Calendar".into())),
            timezone: Set(opt_str(p, "timezone").unwrap_or_else(|| "UTC".into())),
            workdays_mask: Set(opt_i32(p, "workdays_mask").unwrap_or(31)),
            shift_start: Set(opt_str(p, "shift_start").unwrap_or_else(|| "09:00".into())),
            shift_end: Set(opt_str(p, "shift_end").unwrap_or_else(|| "18:00".into())),
            capacity_percent: Set(opt_i32(p, "capacity_percent").unwrap_or(100)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(ctx.new_seq),
            sync_version: Set(ctx.new_version),
            deleted_at: Set(None),
            last_modified_by: Set(ctx.actor_user_id),
            last_device_id: Set(Some(ctx.device_id.to_owned())),
        }
        .insert(txn)
        .await?;
    }
    Ok(())
}

async fn apply_leave(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = member_leaves::Entity::find_by_id(ctx.entity_id)
        .filter(member_leaves::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: member_leaves::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    if existing.is_none()
        && let (Some(member_id), Some(start), Some(end)) = (
            opt_uuid(p, "member_id"),
            opt_dt_utc(p, "start"),
            opt_dt_utc(p, "end"),
        )
    {
        member_leaves::ActiveModel {
            id: Set(ctx.entity_id),
            organization_id: Set(ctx.organization_id),
            member_id: Set(member_id),
            start: Set(start),
            end: Set(end),
            reason: Set(opt_str(p, "reason")),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(ctx.new_seq),
            sync_version: Set(ctx.new_version),
            deleted_at: Set(None),
            last_modified_by: Set(ctx.actor_user_id),
            last_device_id: Set(Some(ctx.device_id.to_owned())),
        }
        .insert(txn)
        .await?;
    }
    Ok(())
}

async fn apply_fixed_event(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = fixed_events::Entity::find_by_id(ctx.entity_id)
        .filter(fixed_events::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: fixed_events::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    if existing.is_none()
        && let (Some(start), Some(end)) = (opt_dt_utc(p, "start"), opt_dt_utc(p, "end"))
    {
        fixed_events::ActiveModel {
            id: Set(ctx.entity_id),
            organization_id: Set(ctx.organization_id),
            member_id: Set(opt_uuid(p, "member_id")),
            title: Set(opt_str(p, "title").unwrap_or_else(|| "Event".into())),
            start: Set(start),
            end: Set(end),
            category: Set(opt_str(p, "category")),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(ctx.new_seq),
            sync_version: Set(ctx.new_version),
            deleted_at: Set(None),
            last_modified_by: Set(ctx.actor_user_id),
            last_device_id: Set(Some(ctx.device_id.to_owned())),
        }
        .insert(txn)
        .await?;
    }
    Ok(())
}

async fn apply_setting(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = settings::Entity::find_by_id(ctx.entity_id)
        .filter(settings::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        let target = match existing {
            Some(m) => Some(m),
            None => {
                if let Some(key) = opt_str(p, "key") {
                    settings::Entity::find()
                        .filter(settings::Column::OrganizationId.eq(ctx.organization_id))
                        .filter(settings::Column::Scope.eq("synced"))
                        .filter(settings::Column::Key.eq(key))
                        .one(txn)
                        .await?
                } else {
                    None
                }
            }
        };
        if let Some(m) = target {
            if m.scope == "local" {
                return Err(KejianError::Forbidden("cannot sync local settings".into()));
            }
            if m.id != ctx.entity_id {
                let preserved_created_at = m.created_at.or(Some(now));
                let preserved_key = m.key.clone();
                let preserved_value = m.value_json.clone();
                settings::Entity::delete_by_id(m.id).exec(txn).await?;
                kejian_core::entities::sync_base_snapshots::Entity::delete_by_id((
                    ctx.organization_id,
                    m.id,
                ))
                .exec(txn)
                .await?;
                settings::ActiveModel {
                    id: Set(ctx.entity_id),
                    key: Set(opt_str(p, "key").unwrap_or(preserved_key)),
                    scope: Set("synced".into()),
                    organization_id: Set(Some(ctx.organization_id)),
                    value_json: Set(preserved_value),
                    created_at: Set(preserved_created_at),
                    updated_at: Set(Some(now)),
                    sync_seq: Set(ctx.new_seq),
                    sync_version: Set(ctx.new_version),
                    deleted_at: Set(deleted_at),
                    last_modified_by: Set(ctx.actor_user_id),
                    last_device_id: Set(Some(ctx.device_id.to_owned())),
                }
                .insert(txn)
                .await?;
            } else {
                let mut am: settings::ActiveModel = m.into();
                am = am.reset_all();
                am.deleted_at = Set(deleted_at);
                am.updated_at = Set(Some(now));
                am.sync_seq = Set(ctx.new_seq);
                am.sync_version = Set(ctx.new_version);
                am.last_modified_by = Set(ctx.actor_user_id);
                am.last_device_id = Set(Some(ctx.device_id.to_owned()));
                am.update(txn).await?;
            }
        }
        return Ok(());
    }
    let scope = opt_str(p, "scope").unwrap_or_else(|| "synced".into());
    if scope != "synced" {
        return Err(KejianError::Forbidden("cannot sync local settings".into()));
    }
    let existing = match existing {
        Some(m) => Some(m),
        None => {
            if let Some(key) = opt_str(p, "key") {
                settings::Entity::find()
                    .filter(settings::Column::OrganizationId.eq(ctx.organization_id))
                    .filter(settings::Column::Scope.eq("synced"))
                    .filter(settings::Column::Key.eq(key))
                    .one(txn)
                    .await?
            } else {
                None
            }
        }
    };
    match existing {
        Some(m) => {
            if m.scope == "local" {
                return Err(KejianError::Forbidden("cannot sync local settings".into()));
            }
            if m.id != ctx.entity_id {
                if m.deleted_at.is_some() {
                    return Err(KejianError::Forbidden(
                        "cannot resurrect deleted setting under mismatched id".into(),
                    ));
                }
                // 旧随机 UUID 活行收敛为权威实体 ID，并同步清理旧 ID 的 base 快照，
                // 避免后续双端编辑分叉到两套 `sync_base_snapshots` 记录。
                let preserved_created_at = m.created_at.or(Some(now));
                let preserved_key = m.key.clone();
                let next_value = p.get("value_json").cloned().unwrap_or(m.value_json);
                settings::Entity::delete_by_id(m.id).exec(txn).await?;
                kejian_core::entities::sync_base_snapshots::Entity::delete_by_id((
                    ctx.organization_id,
                    m.id,
                ))
                .exec(txn)
                .await?;
                settings::ActiveModel {
                    id: Set(ctx.entity_id),
                    key: Set(opt_str(p, "key").unwrap_or(preserved_key)),
                    scope: Set("synced".into()),
                    organization_id: Set(Some(ctx.organization_id)),
                    value_json: Set(next_value),
                    created_at: Set(preserved_created_at),
                    updated_at: Set(Some(now)),
                    sync_seq: Set(ctx.new_seq),
                    sync_version: Set(ctx.new_version),
                    deleted_at: Set(None),
                    last_modified_by: Set(ctx.actor_user_id),
                    last_device_id: Set(Some(ctx.device_id.to_owned())),
                }
                .insert(txn)
                .await?;
            } else {
                let mut am: settings::ActiveModel = m.into();
                am = am.reset_all();
                if let Some(v) = p.get("value_json") {
                    am.value_json = Set(v.clone());
                }
                am.updated_at = Set(Some(now));
                am.deleted_at = Set(None);
                am.sync_seq = Set(ctx.new_seq);
                am.sync_version = Set(ctx.new_version);
                am.last_modified_by = Set(ctx.actor_user_id);
                am.last_device_id = Set(Some(ctx.device_id.to_owned()));
                am.update(txn).await?;
            }
        }
        None => {
            if let Some(key) = opt_str(p, "key") {
                settings::ActiveModel {
                    id: Set(ctx.entity_id),
                    key: Set(key),
                    scope: Set("synced".into()),
                    organization_id: Set(Some(ctx.organization_id)),
                    value_json: Set(p.get("value_json").cloned().unwrap_or(Value::Null)),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    sync_seq: Set(ctx.new_seq),
                    sync_version: Set(ctx.new_version),
                    deleted_at: Set(None),
                    last_modified_by: Set(ctx.actor_user_id),
                    last_device_id: Set(Some(ctx.device_id.to_owned())),
                }
                .insert(txn)
                .await?;
            }
        }
    }
    Ok(())
}

/// 将服务端直接经 REST / HTMX WebUI / MCP 写入、尚处于 `sync_seq = 0` 的
/// 业务实体提升进 `change_log` 与 `sync_base_snapshots`，使后续 `pull` 可见。
pub async fn publish_dirty_server_entities(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    org_id: Id,
    device_id: &str,
) -> KejianResult<usize> {
    let mut published = 0usize;

    // 1. projects
    let dirty_projects = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(org_id))
        .filter(projects::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for p in dirty_projects {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "project", p.id).await?;
        if p.deleted_at.is_some() && prev.is_none() {
            let mut am: projects::ActiveModel = p.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = project_payload(&p);
        let (op, payload) = if p.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|s| s.version + 1).unwrap_or(1).max(p.sync_version);
        let actor = p.last_modified_by;
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "project",
                entity_id: p.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "project", p.id, &payload, new_ver).await?;
        let id = p.id;
        let mut am: projects::ActiveModel = p.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "project".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 2. tasks
    let dirty_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for t in dirty_tasks {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "task", t.id).await?;
        if t.deleted_at.is_some() && prev.is_none() {
            let mut am: tasks::ActiveModel = t.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = task_payload(&t);
        let (op, payload) = if t.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|s| s.version + 1).unwrap_or(1).max(t.sync_version);
        let actor = t.last_modified_by;
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "task",
                entity_id: t.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "task", t.id, &payload, new_ver).await?;
        let id = t.id;
        let mut am: tasks::ActiveModel = t.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "task".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 3. time_entries
    let dirty_entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org_id))
        .filter(time_entries::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for e in dirty_entries {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "time_entry", e.id).await?;
        if e.deleted_at.is_some() && prev.is_none() {
            let mut am: time_entries::ActiveModel = e.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = time_entry_payload(&e);
        let (op, payload) = if e.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|s| s.version + 1).unwrap_or(1).max(e.sync_version);
        let actor = e.last_modified_by.or(Some(e.user_id));
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "time_entry",
                entity_id: e.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "time_entry", e.id, &payload, new_ver).await?;
        let id = e.id;
        let mut am: time_entries::ActiveModel = e.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "time_entry".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 4. notes
    let dirty_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_id))
        .filter(notes::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for n in dirty_notes {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "note", n.id).await?;
        if n.deleted_at.is_some() && prev.is_none() {
            let mut am: notes::ActiveModel = n.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = note_payload(&n);
        let (op, payload) = if n.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|s| s.version + 1).unwrap_or(1).max(n.sync_version);
        let actor = n.last_modified_by.or(Some(n.author_id));
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "note",
                entity_id: n.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "note", n.id, &payload, new_ver).await?;
        let id = n.id;
        let mut am: notes::ActiveModel = n.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "note".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 5. settings (scope = "synced")
    let dirty_settings = settings::Entity::find()
        .filter(settings::Column::OrganizationId.eq(org_id))
        .filter(settings::Column::Scope.eq("synced"))
        .filter(settings::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for s in dirty_settings {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "setting", s.id).await?;
        if s.deleted_at.is_some() && prev.is_none() {
            let mut am: settings::ActiveModel = s.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = setting_payload(&s);
        let (op, payload) = if s.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(s.sync_version);
        let actor = s.last_modified_by;
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "setting",
                entity_id: s.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "setting", s.id, &payload, new_ver).await?;
        let id = s.id;
        let mut am: settings::ActiveModel = s.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "setting".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 6. note_entity_refs（D13 跨设备锚点关联同步）
    let dirty_refs = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
        .filter(note_entity_refs::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for r in dirty_refs {
        let parent_note = notes::Entity::find_by_id(r.note_id)
            .filter(notes::Column::OrganizationId.eq(org_id))
            .one(db)
            .await?;
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "note_entity_ref", r.id).await?;
        if r.deleted_at.is_some() && prev.is_none() {
            let mut am: note_entity_refs::ActiveModel = r.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let (vis, author) = parent_note
            .as_ref()
            .map(|n| (Some(n.visibility.as_str()), Some(n.author_id)))
            .unwrap_or((Some("org"), None));
        let raw_payload = note_entity_ref_payload(&r, vis, author);
        let (op, payload) = if r.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1);
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "note_entity_ref",
                entity_id: r.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: author,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "note_entity_ref", r.id, &payload, new_ver).await?;
        let id = r.id;
        let mut am: note_entity_refs::ActiveModel = r.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "note_entity_ref".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 7. task_dependencies
    let dirty_deps = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org_id))
        .filter(task_dependencies::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for d in dirty_deps {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "task_dependency", d.id).await?;
        if d.deleted_at.is_some() && prev.is_none() {
            let mut am: task_dependencies::ActiveModel = d.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = task_dependency_payload(&d);
        let (op, payload) = if d.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(d.sync_version);
        let actor = d.last_modified_by;
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "task_dependency",
                entity_id: d.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "task_dependency", d.id, &payload, new_ver).await?;
        let id = d.id;
        let mut am: task_dependencies::ActiveModel = d.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "task_dependency".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 8. ai_providers（仅组织级，严禁同步密钥密文）
    let dirty_providers = ai_providers::Entity::find()
        .filter(ai_providers::Column::OrganizationId.eq(org_id))
        .filter(ai_providers::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for p in dirty_providers {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "ai_provider", p.id).await?;
        if p.deleted_at.is_some() && prev.is_none() {
            let mut am: ai_providers::ActiveModel = p.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = ai_provider_payload(&p);
        let (op, payload) = if p.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(p.sync_version);
        let actor = p.last_modified_by;
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "ai_provider",
                entity_id: p.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "ai_provider", p.id, &payload, new_ver).await?;
        let id = p.id;
        let mut am: ai_providers::ActiveModel = p.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "ai_provider".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 9. habits
    let dirty_habits = habits::Entity::find()
        .filter(habits::Column::OrganizationId.eq(org_id))
        .filter(habits::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for h in dirty_habits {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "habit", h.id).await?;
        if h.deleted_at.is_some() && prev.is_none() {
            let mut am: habits::ActiveModel = h.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = habit_payload(&h);
        let (op, payload) = if h.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(h.sync_version);
        let actor = h.last_modified_by.or(Some(h.user_id));
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "habit",
                entity_id: h.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "habit", h.id, &payload, new_ver).await?;
        let id = h.id;
        let mut am: habits::ActiveModel = h.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "habit".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 10. habit_logs
    let dirty_logs = habit_logs::Entity::find()
        .filter(habit_logs::Column::OrganizationId.eq(org_id))
        .filter(habit_logs::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for l in dirty_logs {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "habit_log", l.id).await?;
        if l.deleted_at.is_some() && prev.is_none() {
            let mut am: habit_logs::ActiveModel = l.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = habit_log_payload(&l);
        let (op, payload) = if l.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(l.sync_version);
        let actor = l.last_modified_by.or(Some(l.user_id));
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "habit_log",
                entity_id: l.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "habit_log", l.id, &payload, new_ver).await?;
        let id = l.id;
        let mut am: habit_logs::ActiveModel = l.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "habit_log".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 11. rewards
    let dirty_rewards = rewards::Entity::find()
        .filter(rewards::Column::OrganizationId.eq(org_id))
        .filter(rewards::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for r in dirty_rewards {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "reward", r.id).await?;
        if r.deleted_at.is_some() && prev.is_none() {
            let mut am: rewards::ActiveModel = r.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = reward_payload(&r);
        let (op, payload) = if r.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(r.sync_version);
        let actor = r.last_modified_by.or(Some(r.user_id));
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "reward",
                entity_id: r.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "reward", r.id, &payload, new_ver).await?;
        let id = r.id;
        let mut am: rewards::ActiveModel = r.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "reward".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    // 12. gamification_profiles
    let dirty_profiles = gamification_profiles::Entity::find()
        .filter(gamification_profiles::Column::OrganizationId.eq(org_id))
        .filter(gamification_profiles::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for gp in dirty_profiles {
        let txn = db.begin().await?;
        let prev = load_server_state(&txn, org_id, "gamification_profile", gp.id).await?;
        if gp.deleted_at.is_some() && prev.is_none() {
            let mut am: gamification_profiles::ActiveModel = gp.into();
            am = am.reset_all();
            am.sync_seq = Set(-1);
            am.update(&txn).await?;
            txn.commit().await?;
            continue;
        }
        let raw_payload = gamification_profile_payload(&gp);
        let (op, payload) = if gp.deleted_at.is_some() {
            (SyncOp::Delete, make_tombstone(Some(&raw_payload), Utc::now()))
        } else {
            (SyncOp::Upsert, raw_payload)
        };
        let new_ver = prev.map(|st| st.version + 1).unwrap_or(1).max(gp.sync_version);
        let actor = gp.last_modified_by.or(Some(gp.user_id));
        let rec = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: "gamification_profile",
                entity_id: gp.id,
                op,
                version: new_ver,
                device_id,
                actor_user_id: actor,
                payload: &payload,
            },
        )
        .await?;
        entities::upsert_snapshot(&txn, org_id, "gamification_profile", gp.id, &payload, new_ver)
            .await?;
        let id = gp.id;
        let mut am: gamification_profiles::ActiveModel = gp.into();
        am = am.reset_all();
        am.sync_seq = Set(rec.seq);
        am.sync_version = Set(new_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        if let Some(b) = bus {
            b.publish(SyncEvent {
                organization_id: org_id,
                seq: rec.seq,
                entity_type: "gamification_profile".into(),
                entity_id: id,
                op,
            });
        }
        published += 1;
    }

    Ok(published)
}

async fn apply_note_entity_ref(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let p = ctx.payload;
    let by_id = note_entity_refs::Entity::find_by_id(ctx.entity_id)
        .filter(note_entity_refs::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let existing = match by_id {
        Some(m) => Some(m),
        None => match opt_str(p, "anchor_id").filter(|s| !s.trim().is_empty()) {
            Some(anchor) => {
                note_entity_refs::Entity::find()
                    .filter(note_entity_refs::Column::OrganizationId.eq(ctx.organization_id))
                    .filter(note_entity_refs::Column::AnchorId.eq(anchor))
                    .one(txn)
                    .await?
            }
            None => None,
        },
    };

    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: note_entity_refs::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.update(txn).await?;
        }
        return Ok(());
    }

    let note_id = opt_uuid(p, "note_id")
        .ok_or_else(|| KejianError::BadRequest("note_entity_ref missing note_id".into()))?;
    let anchor_id = opt_str(p, "anchor_id")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| KejianError::BadRequest("note_entity_ref missing anchor_id".into()))?;
    let target_type = opt_str(p, "entity_type")
        .filter(|s| matches!(s.as_str(), "task" | "time_entry"))
        .ok_or_else(|| {
            KejianError::BadRequest("note_entity_ref invalid entity_type (expected task|time_entry)".into())
        })?;
    let target_id = opt_uuid(p, "entity_id")
        .ok_or_else(|| KejianError::BadRequest("note_entity_ref missing entity_id".into()))?;
    let line_hash = opt_str(p, "line_hash");

    match existing {
        Some(m) if m.id != ctx.entity_id => {
            // 迁移旧随机 UUID 行至规范 UUIDv5 主键，避免 UNIQUE(organization_id, anchor_id) 冲突。
            let preserved_created_at = m.created_at;
            note_entity_refs::Entity::delete_by_id(m.id)
                .exec(txn)
                .await?;
            kejian_core::entities::sync_base_snapshots::Entity::delete_by_id((
                ctx.organization_id,
                m.id,
            ))
            .exec(txn)
            .await?;
            note_entity_refs::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                note_id: Set(note_id),
                anchor_id: Set(anchor_id),
                entity_type: Set(target_type),
                entity_id: Set(target_id),
                line_hash: Set(line_hash),
                created_at: Set(preserved_created_at),
                updated_at: Set(Some(now)),
                deleted_at: Set(None),
                sync_seq: Set(ctx.new_seq),
            }
            .insert(txn)
            .await?;
        }
        Some(m) => {
            let mut am: note_entity_refs::ActiveModel = m.into();
            am = am.reset_all();
            am.note_id = Set(note_id);
            am.anchor_id = Set(anchor_id);
            am.entity_type = Set(target_type);
            am.entity_id = Set(target_id);
            if p.get("line_hash").is_some() {
                am.line_hash = Set(line_hash);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.update(txn).await?;
        }
        None => {
            note_entity_refs::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                note_id: Set(note_id),
                anchor_id: Set(anchor_id),
                entity_type: Set(target_type),
                entity_id: Set(target_id),
                line_hash: Set(line_hash),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                deleted_at: Set(None),
                sync_seq: Set(ctx.new_seq),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_ai_provider(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = ai_providers::Entity::find_by_id(ctx.entity_id)
        .filter(ai_providers::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;

    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: ai_providers::ActiveModel = m.into();
            am = am.reset_all();
            am.api_key_encrypted = Set(None);
            am.api_key_hint = Set(None);
            am.enabled = Set(false);
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }

    if let Some(base_url) = opt_str(p, "base_url")
        && !(base_url.starts_with("http://") || base_url.starts_with("https://"))
    {
        return Err(KejianError::BadRequest(
            "ai_provider base_url must start with http:// or https://".into(),
        ));
    }

    // 安全红线：同步层永不读取或覆写本机加密密钥 api_key_encrypted。
    match existing {
        Some(m) => {
            let has_local_key = m.api_key_encrypted.is_some();
            let mut am: ai_providers::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(name) = opt_str(p, "name") {
                am.name = Set(name);
            }
            if let Some(base_url) = opt_str(p, "base_url") {
                am.base_url = Set(base_url);
            }
            if let Some(model) = opt_str(p, "model") {
                am.model = Set(model);
            }
            if !has_local_key && p.get("api_key_hint").is_some() {
                am.api_key_hint = Set(opt_str(p, "api_key_hint"));
            }
            if let Some(enabled) = opt_bool(p, "enabled") {
                am.enabled = Set(enabled);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let name = opt_str(p, "name").unwrap_or_else(|| "Provider".into());
            let base_url = opt_str(p, "base_url")
                .ok_or_else(|| KejianError::BadRequest("ai_provider missing base_url".into()))?;
            let model = opt_str(p, "model")
                .ok_or_else(|| KejianError::BadRequest("ai_provider missing model".into()))?;
            ai_providers::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(Some(ctx.organization_id)),
                name: Set(name),
                base_url: Set(base_url),
                model: Set(model),
                api_key_encrypted: Set(None),
                api_key_hint: Set(opt_str(p, "api_key_hint")),
                enabled: Set(opt_bool(p, "enabled").unwrap_or(true)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

fn check_owner_rbac(
    enforce_rbac: bool,
    actor_user_id: Option<Id>,
    owner_user_id: Id,
) -> KejianResult<()> {
    if enforce_rbac && actor_user_id != Some(owner_user_id) {
        return Err(KejianError::Forbidden(
            "cannot modify another user's habit/reward/profile".into(),
        ));
    }
    Ok(())
}

async fn apply_habit(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    enforce_rbac: bool,
) -> KejianResult<()> {
    let existing = habits::Entity::find_by_id(ctx.entity_id)
        .filter(habits::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: habits::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    let owner = opt_uuid(p, "user_id")
        .or(ctx.actor_user_id)
        .ok_or_else(|| KejianError::BadRequest("habit missing user_id".into()))?;
    check_owner_rbac(enforce_rbac, ctx.actor_user_id, owner)?;
    let color = match opt_str(p, "color") {
        Some(c) if !c.trim().is_empty() => Some(
            kejian_core::timeline_colors::normalize_hex_color(&c)
                .ok_or_else(|| KejianError::BadRequest("invalid habit color".into()))?,
        ),
        _ => None,
    };
    match existing {
        Some(m) => {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: habits::ActiveModel = m.into();
            am = am.reset_all();
            if p.get("project_id").is_some() {
                am.project_id = Set(opt_uuid(p, "project_id"));
            }
            if let Some(t) = opt_str(p, "title") {
                am.title = Set(t);
            }
            if let Some(k) = opt_str(p, "kind") {
                am.kind = Set(kejian_core::gamification::HabitKind::normalize(Some(&k))?);
            }
            if let Some(c) = opt_str(p, "cadence_rule") {
                let norm = if c.eq_ignore_ascii_case("free") {
                    "free".into()
                } else {
                    kejian_core::recurrence::normalize_recurrence_rule(Some(&c))?
                        .unwrap_or_else(|| "daily".into())
                };
                am.cadence_rule = Set(norm);
            }
            if let Some(d) = opt_str(p, "difficulty") {
                am.difficulty = Set(kejian_core::gamification::TaskDifficulty::normalize(Some(&d))?);
            }
            if p.get("target_time").is_some() {
                am.target_time = Set(opt_str(p, "target_time"));
            }
            if p.get("color").is_some() {
                am.color = Set(color);
            }
            if let Some(v) = opt_i32(p, "streak") {
                am.streak = Set(v.max(0));
            }
            if let Some(v) = opt_i32(p, "best_streak") {
                am.best_streak = Set(v.max(0));
            }
            if let Some(v) = opt_i32(p, "positive_count") {
                am.positive_count = Set(v.max(0));
            }
            if let Some(v) = opt_i32(p, "negative_count") {
                am.negative_count = Set(v.max(0));
            }
            if let Some(v) = opt_bool(p, "archived") {
                am.archived = Set(v);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let cadence = match opt_str(p, "cadence_rule") {
                Some(c) if c.eq_ignore_ascii_case("free") => "free".into(),
                Some(c) => kejian_core::recurrence::normalize_recurrence_rule(Some(&c))?
                    .unwrap_or_else(|| "daily".into()),
                None => "daily".into(),
            };
            habits::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                user_id: Set(owner),
                project_id: Set(opt_uuid(p, "project_id")),
                title: Set(opt_str(p, "title").unwrap_or_else(|| "Habit".into())),
                kind: Set(kejian_core::gamification::HabitKind::normalize(
                    opt_str(p, "kind").as_deref(),
                )?),
                cadence_rule: Set(cadence),
                difficulty: Set(kejian_core::gamification::TaskDifficulty::normalize(
                    opt_str(p, "difficulty").as_deref(),
                )?),
                target_time: Set(opt_str(p, "target_time")),
                color: Set(color),
                streak: Set(opt_i32(p, "streak").unwrap_or(0).max(0)),
                best_streak: Set(opt_i32(p, "best_streak").unwrap_or(0).max(0)),
                positive_count: Set(opt_i32(p, "positive_count").unwrap_or(0).max(0)),
                negative_count: Set(opt_i32(p, "negative_count").unwrap_or(0).max(0)),
                archived: Set(opt_bool(p, "archived").unwrap_or(false)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_habit_log(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    enforce_rbac: bool,
) -> KejianResult<()> {
    let existing = habit_logs::Entity::find_by_id(ctx.entity_id)
        .filter(habit_logs::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: habit_logs::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    let owner = opt_uuid(p, "user_id")
        .or(ctx.actor_user_id)
        .ok_or_else(|| KejianError::BadRequest("habit_log missing user_id".into()))?;
    check_owner_rbac(enforce_rbac, ctx.actor_user_id, owner)?;
    let direction = opt_str(p, "direction").unwrap_or_else(|| "pos".into());
    if !matches!(direction.as_str(), "pos" | "neg" | "skip") {
        return Err(KejianError::BadRequest(format!(
            "habit_log invalid direction: {direction}"
        )));
    }
    match existing {
        Some(m) => {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: habit_logs::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(d) = opt_str(p, "log_date") {
                am.log_date = Set(d);
            }
            am.direction = Set(direction);
            if let Some(v) = opt_i32(p, "delta_xp") {
                am.delta_xp = Set(v);
            }
            if let Some(v) = opt_i32(p, "delta_hp") {
                am.delta_hp = Set(v);
            }
            if let Some(v) = opt_i32(p, "delta_coins") {
                am.delta_coins = Set(v);
            }
            if p.get("note").is_some() {
                am.note = Set(opt_str(p, "note"));
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let habit_id = opt_uuid(p, "habit_id")
                .ok_or_else(|| KejianError::BadRequest("habit_log missing habit_id".into()))?;
            let log_date = opt_str(p, "log_date")
                .ok_or_else(|| KejianError::BadRequest("habit_log missing log_date".into()))?;
            habit_logs::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                habit_id: Set(habit_id),
                user_id: Set(owner),
                log_date: Set(log_date),
                direction: Set(direction),
                delta_xp: Set(opt_i32(p, "delta_xp").unwrap_or(0)),
                delta_hp: Set(opt_i32(p, "delta_hp").unwrap_or(0)),
                delta_coins: Set(opt_i32(p, "delta_coins").unwrap_or(0)),
                note: Set(opt_str(p, "note")),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_reward(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    enforce_rbac: bool,
) -> KejianResult<()> {
    let existing = rewards::Entity::find_by_id(ctx.entity_id)
        .filter(rewards::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: rewards::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    let owner = opt_uuid(p, "user_id")
        .or(ctx.actor_user_id)
        .ok_or_else(|| KejianError::BadRequest("reward missing user_id".into()))?;
    check_owner_rbac(enforce_rbac, ctx.actor_user_id, owner)?;
    let color = match opt_str(p, "color") {
        Some(c) if !c.trim().is_empty() => Some(
            kejian_core::timeline_colors::normalize_hex_color(&c)
                .ok_or_else(|| KejianError::BadRequest("invalid reward color".into()))?,
        ),
        _ => None,
    };
    match existing {
        Some(m) => {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: rewards::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(t) = opt_str(p, "title") {
                am.title = Set(t);
            }
            if p.get("description").is_some() {
                am.description = Set(opt_str(p, "description"));
            }
            if let Some(c) = opt_i32(p, "cost_coins") {
                am.cost_coins = Set(c.clamp(1, 100_000));
            }
            if let Some(rc) = opt_i32(p, "redeemed_count") {
                am.redeemed_count = Set(rc.max(0));
            }
            if p.get("color").is_some() {
                am.color = Set(color);
            }
            if let Some(a) = opt_bool(p, "archived") {
                am.archived = Set(a);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            rewards::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                user_id: Set(owner),
                title: Set(opt_str(p, "title").unwrap_or_else(|| "雅赏".into())),
                description: Set(opt_str(p, "description")),
                cost_coins: Set(opt_i32(p, "cost_coins").unwrap_or(20).clamp(1, 100_000)),
                redeemed_count: Set(opt_i32(p, "redeemed_count").unwrap_or(0).max(0)),
                color: Set(color),
                archived: Set(opt_bool(p, "archived").unwrap_or(false)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_gamification_profile(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    enforce_rbac: bool,
) -> KejianResult<()> {
    let p = ctx.payload;
    let by_id = gamification_profiles::Entity::find_by_id(ctx.entity_id)
        .filter(gamification_profiles::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    if ctx.op == SyncOp::Delete {
        let existing = match by_id {
            Some(m) => Some(m),
            None => match opt_uuid(p, "user_id") {
                Some(u) => {
                    gamification_profiles::Entity::find()
                        .filter(gamification_profiles::Column::OrganizationId.eq(ctx.organization_id))
                        .filter(gamification_profiles::Column::UserId.eq(u))
                        .one(txn)
                        .await?
                }
                None => None,
            },
        };
        if let Some(m) = existing {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let mut am: gamification_profiles::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }
    let owner = opt_uuid(p, "user_id")
        .or_else(|| by_id.as_ref().map(|m| m.user_id))
        .or(ctx.actor_user_id)
        .ok_or_else(|| KejianError::BadRequest("gamification_profile missing user_id".into()))?;
    let existing = match by_id {
        Some(m) => Some(m),
        None => {
            gamification_profiles::Entity::find()
                .filter(gamification_profiles::Column::OrganizationId.eq(ctx.organization_id))
                .filter(gamification_profiles::Column::UserId.eq(owner))
                .one(txn)
                .await?
        }
    };
    check_owner_rbac(enforce_rbac, ctx.actor_user_id, owner)?;
    match existing {
        Some(m) if m.id != ctx.entity_id => {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let preserved_created_at = m.created_at;
            let enabled = opt_bool(p, "enabled").unwrap_or(m.enabled);
            let forgiving = opt_bool(p, "forgiving_mode").unwrap_or(m.forgiving_mode);
            let in_level = opt_i32(p, "level").unwrap_or(m.level).max(1);
            let in_xp = opt_i32(p, "xp").unwrap_or(m.xp).max(0);
            // 双端各自首建不同 UUID 档案合并时保留较高品阶/修为与累计专注，避免收益被整行覆盖
            let (level, xp) = if (in_level, in_xp) >= (m.level, m.xp) {
                (in_level, in_xp)
            } else {
                (m.level, m.xp)
            };
            let max_hp = opt_i32(p, "max_hp").unwrap_or(m.max_hp).max(m.max_hp).max(10);
            let hp = opt_i32(p, "hp").unwrap_or(m.hp).clamp(1, max_hp);
            let coins = opt_i32(p, "coins").unwrap_or(m.coins).max(m.coins).max(0);
            let focus_m = opt_i32(p, "total_focus_xp_minutes")
                .unwrap_or(m.total_focus_xp_minutes)
                .max(m.total_focus_xp_minutes)
                .max(0);
            let freeze = opt_i32(p, "streak_freeze_count")
                .unwrap_or(m.streak_freeze_count)
                .max(m.streak_freeze_count)
                .max(0);
            let last_settled = match (opt_str(p, "last_settled_date"), m.last_settled_date) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, b) => b,
            };
            gamification_profiles::Entity::delete_by_id(m.id)
                .exec(txn)
                .await?;
            kejian_core::entities::sync_base_snapshots::Entity::delete_by_id((
                ctx.organization_id,
                m.id,
            ))
            .exec(txn)
            .await?;
            gamification_profiles::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                user_id: Set(owner),
                enabled: Set(enabled),
                forgiving_mode: Set(forgiving),
                level: Set(level),
                xp: Set(xp),
                hp: Set(hp),
                max_hp: Set(max_hp),
                coins: Set(coins),
                total_focus_xp_minutes: Set(focus_m),
                streak_freeze_count: Set(freeze),
                last_settled_date: Set(last_settled),
                created_at: Set(preserved_created_at),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
        Some(m) => {
            check_owner_rbac(enforce_rbac, ctx.actor_user_id, m.user_id)?;
            let prev_focus_m = m.total_focus_xp_minutes;
            let max_hp = opt_i32(p, "max_hp").unwrap_or(m.max_hp).max(10);
            let mut am: gamification_profiles::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(v) = opt_bool(p, "enabled") {
                am.enabled = Set(v);
            }
            if let Some(v) = opt_bool(p, "forgiving_mode") {
                am.forgiving_mode = Set(v);
            }
            if let Some(v) = opt_i32(p, "level") {
                am.level = Set(v.max(1));
            }
            if let Some(v) = opt_i32(p, "xp") {
                am.xp = Set(v.max(0));
            }
            am.max_hp = Set(max_hp);
            if let Some(v) = opt_i32(p, "hp") {
                am.hp = Set(v.clamp(1, max_hp));
            }
            if let Some(v) = opt_i32(p, "coins") {
                am.coins = Set(v.max(0));
            }
            if let Some(v) = opt_i32(p, "total_focus_xp_minutes") {
                am.total_focus_xp_minutes = Set(v.max(prev_focus_m).max(0));
            }
            if let Some(v) = opt_i32(p, "streak_freeze_count") {
                am.streak_freeze_count = Set(v.max(0));
            }
            if p.get("last_settled_date").is_some() {
                am.last_settled_date = Set(opt_str(p, "last_settled_date"));
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let max_hp = opt_i32(p, "max_hp").unwrap_or(50).max(10);
            gamification_profiles::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                user_id: Set(owner),
                enabled: Set(opt_bool(p, "enabled").unwrap_or(true)),
                forgiving_mode: Set(opt_bool(p, "forgiving_mode").unwrap_or(false)),
                level: Set(opt_i32(p, "level").unwrap_or(1).max(1)),
                xp: Set(opt_i32(p, "xp").unwrap_or(0).max(0)),
                hp: Set(opt_i32(p, "hp").unwrap_or(max_hp).clamp(1, max_hp)),
                max_hp: Set(max_hp),
                coins: Set(opt_i32(p, "coins").unwrap_or(0).max(0)),
                total_focus_xp_minutes: Set(opt_i32(p, "total_focus_xp_minutes").unwrap_or(0).max(0)),
                streak_freeze_count: Set(opt_i32(p, "streak_freeze_count").unwrap_or(1).max(0)),
                last_settled_date: Set(opt_str(p, "last_settled_date")),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

async fn apply_ai_pending_action(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> KejianResult<()> {
    let existing = ai_pending_actions::Entity::find_by_id(ctx.entity_id)
        .filter(ai_pending_actions::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;

    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            let mut am: ai_pending_actions::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        return Ok(());
    }

    if let Some(status) = opt_str(p, "status")
        && !matches!(
            status.as_str(),
            "pending" | "executing" | "applied" | "rejected" | "expired"
        )
    {
        return Err(KejianError::BadRequest(format!(
            "ai_pending_action invalid status: {status}"
        )));
    }

    match existing {
        Some(m) => {
            let mut am: ai_pending_actions::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(tool_name) = opt_str(p, "tool_name") {
                am.tool_name = Set(tool_name);
            }
            if let Some(args) = p.get("args_json") {
                am.args_json = Set(args.clone());
            }
            if let Some(prev) = p.get("preview_diff_json") {
                am.preview_diff_json = Set(prev.clone());
            }
            if let Some(status) = opt_str(p, "status") {
                am.status = Set(status);
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.last_modified_by = Set(ctx.actor_user_id);
            am.last_device_id = Set(Some(ctx.device_id.to_owned()));
            am.update(txn).await?;
        }
        None => {
            let session_id = opt_uuid(p, "session_id")
                .ok_or_else(|| KejianError::BadRequest("ai_pending_action missing session_id".into()))?;
            let tool_name = opt_str(p, "tool_name")
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| KejianError::BadRequest("ai_pending_action missing tool_name".into()))?;
            let status = opt_str(p, "status").unwrap_or_else(|| "pending".into());
            ai_pending_actions::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                session_id: Set(session_id),
                tool_name: Set(tool_name),
                args_json: Set(p.get("args_json").cloned().unwrap_or(Value::Object(Default::default()))),
                preview_diff_json: Set(p
                    .get("preview_diff_json")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()))),
                status: Set(status),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(ctx.new_seq),
                sync_version: Set(ctx.new_version),
                deleted_at: Set(None),
                last_modified_by: Set(ctx.actor_user_id),
                last_device_id: Set(Some(ctx.device_id.to_owned())),
            }
            .insert(txn)
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kejian_core::backend::KejianBackend;

    #[tokio::test]
    async fn entity_type_registry_has_zero_drift() {
        assert_eq!(EntityType::ALL.len(), 25);
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (_, org) = backend
            .bootstrap_local_user("Owner", "reg-drift@example.com", "pw123456")
            .await
            .unwrap();
        let applier = CoreEntityApplier::client();

        for &et in EntityType::ALL {
            let s = et.as_str();
            assert_eq!(EntityType::from_str_opt(s), Some(et), "roundtrip {s}");
            assert_eq!(
                is_valid_sync_entity(s),
                et.is_synced(),
                "is_valid_sync_entity drift for {s}"
            );

            let txn = backend.db().begin().await.unwrap();
            let payload = serde_json::json!({});
            let res = applier
                .apply(
                    &txn,
                    ApplyContext {
                        organization_id: org.id,
                        entity_type: s,
                        entity_id: uuid::Uuid::new_v4(),
                        op: SyncOp::Delete,
                        payload: &payload,
                        new_version: 1,
                        new_seq: 1,
                        device_id: "test-dev",
                        actor_user_id: None,
                    },
                )
                .await;
            let _ = txn.rollback().await;
            if et.is_synced() {
                assert!(
                    res.is_ok(),
                    "synced EntityType::{et:?} ({s}) must be handled by apply_entity, got {res:?}"
                );
            } else {
                assert!(
                    res.is_err(),
                    "non-synced EntityType::{et:?} ({s}) must be rejected by apply_entity"
                );
            }
        }
        assert!(!is_valid_sync_entity("organization"));
        assert!(!is_valid_sync_entity("member"));
        assert!(is_valid_sync_entity("note_entity_ref"));
        assert!(is_valid_sync_entity("ai_provider"));
        assert!(is_valid_sync_entity("ai_pending_action"));
    }

    #[tokio::test]
    async fn ai_provider_and_pending_action_sync_roundtrip() {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (user, org) = backend
            .bootstrap_local_user("Owner", "ai-sync@example.com", "pw123456")
            .await
            .unwrap();
        let applier = CoreEntityApplier::client();
        let pid = uuid::Uuid::new_v4();
        let now = Utc::now().naive_utc();

        // 预置本机加密密钥的提供商
        ai_providers::ActiveModel {
            id: Set(pid),
            organization_id: Set(Some(org.id)),
            name: Set("Old".into()),
            base_url: Set("https://old.example.com/v1".into()),
            model: Set("gpt-old".into()),
            api_key_encrypted: Set(Some("ENC-LOCAL-SECRET".into())),
            api_key_hint: Set(Some("sk-…1234".into())),
            enabled: Set(true),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(1),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(user.id)),
            last_device_id: Set(Some("dev-a".into())),
        }
        .insert(backend.db())
        .await
        .unwrap();

        // 1. 远端更新元数据不得覆盖本机密文或 hint
        let upsert_payload = serde_json::json!({
            "name": "NewName",
            "base_url": "https://new.example.com/v1",
            "model": "gpt-new",
            "api_key_encrypted": "ATTACKER-OVERRIDE",
            "api_key_hint": "sk-…evil",
            "enabled": false,
        });
        let txn = backend.db().begin().await.unwrap();
        applier
            .apply(
                &txn,
                ApplyContext {
                    organization_id: org.id,
                    entity_type: "ai_provider",
                    entity_id: pid,
                    op: SyncOp::Upsert,
                    payload: &upsert_payload,
                    new_version: 2,
                    new_seq: 10,
                    device_id: "dev-b",
                    actor_user_id: Some(user.id),
                },
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let p_after = ai_providers::Entity::find_by_id(pid)
            .one(backend.db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p_after.name, "NewName");
        assert_eq!(p_after.model, "gpt-new");
        assert!(!p_after.enabled);
        assert_eq!(p_after.api_key_encrypted.as_deref(), Some("ENC-LOCAL-SECRET"));
        assert_eq!(p_after.api_key_hint.as_deref(), Some("sk-…1234"));

        // 2. 删除墓碑须清空本机密文和 hint
        let del_payload = serde_json::json!({ "deleted": true });
        let txn = backend.db().begin().await.unwrap();
        applier
            .apply(
                &txn,
                ApplyContext {
                    organization_id: org.id,
                    entity_type: "ai_provider",
                    entity_id: pid,
                    op: SyncOp::Delete,
                    payload: &del_payload,
                    new_version: 3,
                    new_seq: 11,
                    device_id: "dev-b",
                    actor_user_id: Some(user.id),
                },
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let p_del = ai_providers::Entity::find_by_id(pid)
            .one(backend.db())
            .await
            .unwrap()
            .unwrap();
        assert!(p_del.deleted_at.is_some());
        assert_eq!(p_del.api_key_encrypted, None);
        assert_eq!(p_del.api_key_hint, None);

        // 3. ai_pending_action 正常物化 & 非法 status 拒绝
        let aid = uuid::Uuid::new_v4();
        let sid = uuid::Uuid::new_v4();
        let action_payload = serde_json::json!({
            "session_id": sid,
            "tool_name": "delete_task",
            "args_json": { "id": "x" },
            "preview_diff_json": { "summary": "delete" },
            "status": "pending",
        });
        let txn = backend.db().begin().await.unwrap();
        applier
            .apply(
                &txn,
                ApplyContext {
                    organization_id: org.id,
                    entity_type: "ai_pending_action",
                    entity_id: aid,
                    op: SyncOp::Upsert,
                    payload: &action_payload,
                    new_version: 1,
                    new_seq: 12,
                    device_id: "dev-b",
                    actor_user_id: Some(user.id),
                },
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let act = ai_pending_actions::Entity::find_by_id(aid)
            .one(backend.db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(act.status, "pending");

        let bad_payload = serde_json::json!({
            "session_id": sid,
            "tool_name": "delete_task",
            "status": "bogus_status",
        });
        let txn = backend.db().begin().await.unwrap();
        let bad_res = applier
            .apply(
                &txn,
                ApplyContext {
                    organization_id: org.id,
                    entity_type: "ai_pending_action",
                    entity_id: aid,
                    op: SyncOp::Upsert,
                    payload: &bad_payload,
                    new_version: 2,
                    new_seq: 13,
                    device_id: "dev-b",
                    actor_user_id: Some(user.id),
                },
            )
            .await;
        let _ = txn.rollback().await;
        assert!(matches!(bad_res, Err(KejianError::BadRequest(_))));
    }

    #[tokio::test]
    async fn gamification_entities_sync_and_rbac_enforced() {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (alice, org) = backend
            .bootstrap_local_user("Alice", "alice-gam@example.com", "pw123456")
            .await
            .unwrap();
        let (bob, _) = backend
            .bootstrap_local_user("Bob", "bob-gam@example.com", "pw123456")
            .await
            .unwrap();
        let srv = CoreEntityApplier::server();
        let hid = uuid::Uuid::new_v4();
        let payload = serde_json::json!({
            "user_id": alice.id,
            "title": "晨读",
            "kind": "positive",
            "cadence_rule": "daily",
            "difficulty": "normal",
            "streak": 3,
        });

        // Bob 越权写入 Alice 功课 -> Forbidden
        let txn = backend.db().begin().await.unwrap();
        let denied = srv
            .apply(
                &txn,
                ApplyContext {
                    organization_id: org.id,
                    entity_type: "habit",
                    entity_id: hid,
                    op: SyncOp::Upsert,
                    payload: &payload,
                    new_version: 1,
                    new_seq: 1,
                    device_id: "dev-b",
                    actor_user_id: Some(bob.id),
                },
            )
            .await;
        let _ = txn.rollback().await;
        assert!(matches!(denied, Err(KejianError::Forbidden(_))));

        // Alice 自己写入成功
        let txn = backend.db().begin().await.unwrap();
        srv.apply(
            &txn,
            ApplyContext {
                organization_id: org.id,
                entity_type: "habit",
                entity_id: hid,
                op: SyncOp::Upsert,
                payload: &payload,
                new_version: 1,
                new_seq: 2,
                device_id: "dev-a",
                actor_user_id: Some(alice.id),
            },
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        let saved = habits::Entity::find_by_id(hid)
            .one(backend.db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.title, "晨读");
        assert_eq!(saved.streak, 3);
    }
}
