//! 同步内核的业务表物化适配器（[`EntityApplier`] 实现）、标准载荷构造与
//! 服务端未发布变更提升逻辑。
//!
//! 同一实现同时服务于：
//! - `sjgl-server`（[`CoreEntityApplier::server`]：严格校验 `time_entry` 归属 RBAC）；
//! - `sjgl-ui` 桌面端（[`CoreEntityApplier::client`]：信任服务端已授权的 pull/裁决变更）。

use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, NaiveDateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, Set, TransactionTrait,
};
use serde_json::Value;
use sjgl_core::entities::{
    clients, fixed_events, member_leaves, notes, projects, resource_calendars, settings, tags,
    task_dependencies, tasks, time_entries,
};
use sjgl_core::{Id, SjglError, SjglResult, SyncEvent, SyncOp};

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
        "task_dependency" => "tasks:update",
        "resource_calendar" | "member_leave" | "fixed_event" => "organizations:update",
        "setting" => "organizations:update",
        "organization" => "organizations:update",
        "member" => "members:update",
        _ => "organizations:update",
    }
}

/// 实体读取/可见所需的最低权限（pull/SSE 使用）。
pub fn is_valid_sync_entity(entity_type: &str) -> bool {
    matches!(
        entity_type,
        "organization"
            | "member"
            | "client"
            | "project"
            | "task"
            | "tag"
            | "time_entry"
            | "task_dependency"
            | "resource_calendar"
            | "member_leave"
            | "fixed_event"
            | "note"
            | "setting"
    )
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

/// 将 `sjgl-sync` 裁决后的变更同事务物化到核心业务表。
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
    ) -> Pin<Box<dyn Future<Output = SjglResult<()>> + Send + 'a>> {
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
) -> SjglResult<()> {
    let now = Utc::now().naive_utc();
    let deleted_at = if ctx.op == SyncOp::Delete {
        Some(now)
    } else {
        None
    };

    match ctx.entity_type {
        "note" => apply_note(txn, &ctx, now, deleted_at).await,
        "task" => apply_task(txn, &ctx, now, deleted_at).await,
        "time_entry" => {
            apply_time_entry(txn, &ctx, now, deleted_at, enforce_time_entry_rbac).await
        }
        "project" => apply_project(txn, &ctx, now, deleted_at).await,
        "client" => apply_client(txn, &ctx, now, deleted_at).await,
        "tag" => apply_tag(txn, &ctx, now, deleted_at).await,
        "task_dependency" => apply_dep(txn, &ctx, now, deleted_at).await,
        "resource_calendar" => apply_calendar(txn, &ctx, now, deleted_at).await,
        "member_leave" => apply_leave(txn, &ctx, now, deleted_at).await,
        "fixed_event" => apply_fixed_event(txn, &ctx, now, deleted_at).await,
        "setting" => apply_setting(txn, &ctx, now, deleted_at).await,
        _ => Ok(()),
    }
}

async fn apply_note(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
) -> SjglResult<()> {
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
    let plain = sjgl_notes::engine::plain_text(&body, &title);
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
                am.slug = Set(Some(sjgl_notes::slugify(&t)));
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
                .ok_or_else(|| SjglError::BadRequest("note missing author_id".into()))?;
            notes::ActiveModel {
                id: Set(ctx.entity_id),
                organization_id: Set(ctx.organization_id),
                author_id: Set(author_id),
                visibility: Set(visibility),
                title: Set(title.clone()),
                slug: Set(Some(sjgl_notes::slugify(&title))),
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
) -> SjglResult<()> {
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
                && let Some(st) = sjgl_core::TaskStatus::parse(&st_s)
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
                sjgl_core::TaskStatus::parse(&status_s).unwrap_or(sjgl_core::TaskStatus::Todo);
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

async fn apply_time_entry(
    txn: &DatabaseTransaction,
    ctx: &ApplyContext<'_>,
    now: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    enforce_rbac: bool,
) -> SjglResult<()> {
    let existing = time_entries::Entity::find_by_id(ctx.entity_id)
        .filter(time_entries::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    if enforce_rbac
        && let (Some(m), Some(actor)) = (existing.as_ref(), ctx.actor_user_id)
        && m.user_id != actor
    {
        let perms = sjgl_core::auth::permissions_in_org(txn, actor, ctx.organization_id).await?;
        let needed = match ctx.op {
            SyncOp::Delete => "time-entries:delete:all",
            SyncOp::Upsert => "time-entries:update:all",
        };
        sjgl_core::permissions::require_permission(&perms, needed)?;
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
                .ok_or_else(|| SjglError::BadRequest("time_entry missing user_id".into()))?;
            let member_id = match opt_uuid(p, "member_id") {
                Some(mid) => mid,
                None => {
                    let found = sjgl_core::entities::members::Entity::find()
                        .filter(
                            sjgl_core::entities::members::Column::OrganizationId
                                .eq(ctx.organization_id),
                        )
                        .filter(sjgl_core::entities::members::Column::UserId.eq(user_id))
                        .filter(sjgl_core::entities::members::Column::DeletedAt.is_null())
                        .one(txn)
                        .await?
                        .map(|m| m.id);
                    match (found, enforce_rbac) {
                        (Some(mid), _) => mid,
                        (None, false) => user_id,
                        (None, true) => {
                            return Err(SjglError::BadRequest(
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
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
) -> SjglResult<()> {
    let existing = settings::Entity::find_by_id(ctx.entity_id)
        .filter(settings::Column::OrganizationId.eq(ctx.organization_id))
        .one(txn)
        .await?;
    let p = ctx.payload;
    if ctx.op == SyncOp::Delete {
        if let Some(m) = existing {
            if m.scope == "local" {
                return Err(SjglError::Forbidden("cannot sync local settings".into()));
            }
            let mut am: settings::ActiveModel = m.into();
            am = am.reset_all();
            am.deleted_at = Set(deleted_at);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
        }
        return Ok(());
    }
    let scope = opt_str(p, "scope").unwrap_or_else(|| "synced".into());
    if scope != "synced" {
        return Err(SjglError::Forbidden("cannot sync local settings".into()));
    }
    match existing {
        Some(m) => {
            if m.scope == "local" {
                return Err(SjglError::Forbidden("cannot sync local settings".into()));
            }
            let mut am: settings::ActiveModel = m.into();
            am = am.reset_all();
            if let Some(v) = p.get("value_json") {
                am.value_json = Set(v.clone());
            }
            am.updated_at = Set(Some(now));
            am.deleted_at = Set(None);
            am.sync_seq = Set(ctx.new_seq);
            am.sync_version = Set(ctx.new_version);
            am.update(txn).await?;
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
) -> SjglResult<usize> {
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

    Ok(published)
}
