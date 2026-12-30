//! `ai_pending_actions` 分层确认状态机（SPEC §4.9 / D8）。
//!
//! 写操作拦截后落库 `status = "pending"`，经用户显式批准才执行工具、
//! 记审计、写 `change_log` 并置为 `"applied"`；拒绝置 `"rejected"`；超时可过期为 `"expired"`。

use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
    Unchanged,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use kejian_core::audit::{self, AuditEntry};
use kejian_core::auth;
use kejian_core::contracts::{Id, PendingAction, SyncOp, ToolContext};
use kejian_core::entities::{ai_pending_actions, ai_sessions};
use kejian_core::error::{KejianError, KejianResult};
use kejian_core::permissions::has_permission;
use kejian_sync::SyncEventBus;
use kejian_sync::change_log::{NewChange, append_change};
use uuid::Uuid;

use crate::registry::{ToolRegistry, sanitize_tool_args};

/// 批准执行后的结果信封。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovedAction {
    pub action: PendingAction,
    pub result: Value,
}

fn truncate_title(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "New Chat".to_string();
    }
    trimmed.chars().take(max_chars).collect()
}

/// 加载或创建对话会话（严格校验 `organization_id` 与会话归属 `user_id`）。
pub async fn ensure_session(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    session_id_opt: Option<Id>,
    title_hint: &str,
    device_id: &str,
) -> KejianResult<ai_sessions::Model> {
    if let Some(sid) = session_id_opt {
        let session = ai_sessions::Entity::find_by_id(sid)
            .filter(ai_sessions::Column::OrganizationId.eq(org_id))
            .filter(ai_sessions::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .ok_or_else(|| KejianError::NotFound("ai_session".into()))?;
        if session.user_id != user_id {
            return Err(KejianError::Forbidden("cannot access another user's AI session".into()));
        }
        return Ok(session);
    }

    let now = Utc::now().naive_utc();
    let am = ai_sessions::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org_id),
        user_id: Set(user_id),
        title: Set(Some(truncate_title(title_hint, 60))),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(user_id)),
        last_device_id: Set(Some(device_id.to_string())),
    };
    Ok(am.insert(db).await?)
}

/// 复用或创建用于 MCP 的持久会话。
pub async fn ensure_named_session(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    title: &str,
    device_id: &str,
) -> KejianResult<ai_sessions::Model> {
    let existing = ai_sessions::Entity::find()
        .filter(ai_sessions::Column::OrganizationId.eq(org_id))
        .filter(ai_sessions::Column::UserId.eq(user_id))
        .filter(ai_sessions::Column::Title.eq(title))
        .filter(ai_sessions::Column::DeletedAt.is_null())
        .order_by_asc(ai_sessions::Column::CreatedAt)
        .one(db)
        .await?;
    if let Some(s) = existing {
        return Ok(s);
    }
    ensure_session(db, org_id, user_id, None, title, device_id).await
}

fn action_change_payload(m: &ai_pending_actions::Model) -> Value {
    json!({
        "id": m.id,
        "organization_id": m.organization_id,
        "session_id": m.session_id,
        "tool_name": m.tool_name,
        "args_json": m.args_json,
        "preview_diff_json": m.preview_diff_json,
        "status": m.status,
    })
}

/// 持久化一条待确认写操作卡片（会剥离任何伪造的 `organization_id`/`user_id`/`_confirmed`）。
#[allow(clippy::too_many_arguments)]
pub async fn stage_pending_action(
    db: &DatabaseConnection,
    bus_opt: Option<&SyncEventBus>,
    org_id: Id,
    session_id: Id,
    tool_name: &str,
    args_json: Value,
    preview_diff_json: Value,
    actor_user_id: Id,
    device_id: &str,
) -> KejianResult<PendingAction> {
    // 校验会话属于当前组织与调用者（或具备组织管理权限）。
    let perms = auth::permissions_in_org(db, actor_user_id, org_id).await?;
    if perms.is_empty() {
        return Err(KejianError::Forbidden("not an active organization member".into()));
    }
    let session = ai_sessions::Entity::find_by_id(session_id)
        .filter(ai_sessions::Column::OrganizationId.eq(org_id))
        .filter(ai_sessions::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("ai_session".into()))?;
    if session.user_id != actor_user_id && !has_permission(&perms, "organizations:update") {
        return Err(KejianError::Forbidden(
            "cannot stage pending action on another user's session".into(),
        ));
    }

    let clean_args = sanitize_tool_args(args_json);
    let now = Utc::now().naive_utc();
    let model = ai_pending_actions::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org_id),
        session_id: Set(session_id),
        tool_name: Set(tool_name.to_string()),
        args_json: Set(clean_args),
        preview_diff_json: Set(preview_diff_json),
        status: Set("pending".to_string()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(actor_user_id)),
        last_device_id: Set(Some(device_id.to_string())),
    }
    .insert(db)
    .await?;

    let payload = action_change_payload(&model);
    let rec = append_change(
        db,
        bus_opt,
        NewChange {
            organization_id: org_id,
            entity_type: "ai_pending_action",
            entity_id: model.id,
            op: SyncOp::Upsert,
            version: model.sync_version,
            device_id,
            actor_user_id: Some(actor_user_id),
            payload: &payload,
        },
    )
    .await?;
    kejian_sync::entities::upsert_snapshot(
        db,
        org_id,
        "ai_pending_action",
        model.id,
        &payload,
        model.sync_version,
    )
    .await?;
    let mut seq_am: ai_pending_actions::ActiveModel = model.clone().into();
    seq_am = seq_am.reset_all();
    seq_am.sync_seq = Set(rec.seq);
    seq_am.update(db).await?;

    Ok(model.pending_action())
}

/// 复位因崩溃卡在 `"executing"` 超过 5 分钟的待确认卡片回 `"pending"`。
pub async fn recover_stale_executing(
    db: &DatabaseConnection,
    org_id: Id,
) -> KejianResult<u64> {
    let cutoff = Utc::now().naive_utc() - chrono::Duration::minutes(5);
    let res = ai_pending_actions::Entity::update_many()
        .col_expr(
            ai_pending_actions::Column::Status,
            sea_orm::sea_query::Expr::value("pending"),
        )
        .col_expr(
            ai_pending_actions::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(Some(Utc::now().naive_utc())),
        )
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::Status.eq("executing"))
        .filter(ai_pending_actions::Column::DeletedAt.is_null())
        .filter(ai_pending_actions::Column::UpdatedAt.lt(cutoff))
        .exec(db)
        .await?;
    Ok(res.rows_affected)
}

/// 查询组织内待确认卡片列表（按创建时间升序）。
pub async fn list_pending_actions(
    db: &DatabaseConnection,
    org_id: Id,
    session_id_opt: Option<Id>,
) -> KejianResult<Vec<PendingAction>> {
    let _ = recover_stale_executing(db, org_id).await;
    let mut query = ai_pending_actions::Entity::find()
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::DeletedAt.is_null());
    if let Some(sid) = session_id_opt {
        query = query.filter(ai_pending_actions::Column::SessionId.eq(sid));
    }
    let rows = query
        .order_by_asc(ai_pending_actions::Column::CreatedAt)
        .order_by_asc(ai_pending_actions::Column::Id)
        .all(db)
        .await?;
    Ok(rows.iter().map(ai_pending_actions::Model::pending_action).collect())
}

/// 带成员权限与会话归属过滤的待确认卡片查询（供 HTTP/UI 接口直接调用）。
pub async fn list_pending_actions_for_user(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    session_id_opt: Option<Id>,
) -> KejianResult<Vec<PendingAction>> {
    let perms = auth::permissions_in_org(db, user_id, org_id).await?;
    if perms.is_empty() {
        return Err(KejianError::Forbidden("not an active organization member".into()));
    }
    let is_admin = has_permission(&perms, "organizations:update");
    if let Some(sid) = session_id_opt {
        let session = ai_sessions::Entity::find_by_id(sid)
            .filter(ai_sessions::Column::OrganizationId.eq(org_id))
            .filter(ai_sessions::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .ok_or_else(|| KejianError::NotFound("ai_session".into()))?;
        if session.user_id != user_id && !is_admin {
            return Err(KejianError::Forbidden(
                "cannot view pending actions of another user's session".into(),
            ));
        }
        return list_pending_actions(db, org_id, Some(sid)).await;
    }

    if is_admin {
        return list_pending_actions(db, org_id, None).await;
    }
    let own_session_ids: Vec<Id> = ai_sessions::Entity::find()
        .filter(ai_sessions::Column::OrganizationId.eq(org_id))
        .filter(ai_sessions::Column::UserId.eq(user_id))
        .filter(ai_sessions::Column::DeletedAt.is_null())
        .all(db)
        .await?
        .into_iter()
        .map(|s| s.id)
        .collect();
    if own_session_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = ai_pending_actions::Entity::find()
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::SessionId.is_in(own_session_ids))
        .filter(ai_pending_actions::Column::DeletedAt.is_null())
        .order_by_asc(ai_pending_actions::Column::CreatedAt)
        .order_by_asc(ai_pending_actions::Column::Id)
        .all(db)
        .await?;
    Ok(rows.iter().map(ai_pending_actions::Model::pending_action).collect())
}

async fn load_and_authorize_action(
    db: &DatabaseConnection,
    org_id: Id,
    user_id: Id,
    action_id: Id,
) -> KejianResult<ai_pending_actions::Model> {
    let _ = recover_stale_executing(db, org_id).await;
    let perms = auth::permissions_in_org(db, user_id, org_id).await?;
    if perms.is_empty() {
        return Err(KejianError::Forbidden("not an active organization member".into()));
    }
    let action = ai_pending_actions::Entity::find_by_id(action_id)
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("ai_pending_action".into()))?;
    let session = ai_sessions::Entity::find_by_id(action.session_id)
        .filter(ai_sessions::Column::OrganizationId.eq(org_id))
        .filter(ai_sessions::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("ai_session".into()))?;
    if session.user_id != user_id && !has_permission(&perms, "organizations:update") {
        return Err(KejianError::Forbidden(
            "only session owner or org admin can decide pending action".into(),
        ));
    }
    if action.status != "pending" {
        return Err(KejianError::BadRequest(format!(
            "pending action is already '{}'",
            action.status
        )));
    }
    Ok(action)
}

/// 批准并执行待确认动作：原子抢占 `"pending" -> "executing"` 防止并发双执行，
/// 执行成功置 `"applied"` 并写审计与 `change_log`；失败回滚为 `"pending"`。
pub async fn approve_pending(
    db: &DatabaseConnection,
    bus_opt: Option<&SyncEventBus>,
    org_id: Id,
    user_id: Id,
    action_id: Id,
    device_id: &str,
) -> KejianResult<ApprovedAction> {
    let registry = ToolRegistry::with_default_tools().with_device_id(device_id);
    approve_pending_with_registry(db, bus_opt, &registry, org_id, user_id, action_id, device_id)
        .await
}

/// 同 [`approve_pending`]，支持注入自定义 `ToolRegistry`。
pub async fn approve_pending_with_registry(
    db: &DatabaseConnection,
    bus_opt: Option<&SyncEventBus>,
    registry: &ToolRegistry,
    org_id: Id,
    user_id: Id,
    action_id: Id,
    device_id: &str,
) -> KejianResult<ApprovedAction> {
    let action = load_and_authorize_action(db, org_id, user_id, action_id).await?;
    let now = Utc::now().naive_utc();

    // 原子抢占：仅当状态仍为 pending 时切换为 executing，防并发重复执行。
    let claimed = ai_pending_actions::Entity::update_many()
        .col_expr(
            ai_pending_actions::Column::Status,
            sea_orm::sea_query::Expr::value("executing"),
        )
        .col_expr(
            ai_pending_actions::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(Some(now)),
        )
        .filter(ai_pending_actions::Column::Id.eq(action_id))
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::Status.eq("pending"))
        .filter(ai_pending_actions::Column::DeletedAt.is_null())
        .exec(db)
        .await?;
    if claimed.rows_affected != 1 {
        return Err(KejianError::BadRequest(
            "pending action was already claimed or resolved".into(),
        ));
    }

    let ctx = ToolContext {
        organization_id: org_id,
        user_id,
        db: db.clone(),
    };
    let clean_args = sanitize_tool_args(action.args_json.clone());
    let exec_result = if action.tool_name == "resolve_conflict" {
        crate::registry::execute_resolve_conflict(&ctx, bus_opt, clean_args, device_id).await
    } else {
        registry.execute(&ctx, &action.tool_name, clean_args).await
    };

    let result = match exec_result {
        Ok(val) => val,
        Err(err) => {
            let _ = ai_pending_actions::Entity::update_many()
                .col_expr(
                    ai_pending_actions::Column::Status,
                    sea_orm::sea_query::Expr::value("pending"),
                )
                .col_expr(
                    ai_pending_actions::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(Some(Utc::now().naive_utc())),
                )
                .filter(ai_pending_actions::Column::Id.eq(action_id))
                .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
                .filter(ai_pending_actions::Column::Status.eq("executing"))
                .exec(db)
                .await;
            return Err(err);
        }
    };

    let finished_at = Utc::now().naive_utc();
    let updated = ai_pending_actions::ActiveModel {
        id: Unchanged(action.id),
        status: Set("applied".to_string()),
        updated_at: Set(Some(finished_at)),
        sync_version: Set(action.sync_version + 1),
        last_modified_by: Set(Some(user_id)),
        last_device_id: Set(Some(device_id.to_string())),
        ..Default::default()
    }
    .update(db)
    .await?;

    let user_row = kejian_core::entities::users::Entity::find_by_id(user_id)
        .one(db)
        .await?;
    audit::record(
        db,
        &AuditEntry {
            user: user_row.as_ref(),
            event: "ai_action_applied",
            auditable_table: "ai_pending_actions",
            auditable_id: updated.id,
            old_values: Some(json!({ "status": "pending", "tool_name": updated.tool_name })),
            new_values: Some(json!({
                "status": "applied",
                "tool_name": updated.tool_name,
                "result": result,
            })),
            url: None,
            ip_address: None,
            user_agent: None,
            disabled: false,
        },
    )
    .await?;

    let payload = action_change_payload(&updated);
    let rec = append_change(
        db,
        bus_opt,
        NewChange {
            organization_id: org_id,
            entity_type: "ai_pending_action",
            entity_id: updated.id,
            op: SyncOp::Upsert,
            version: updated.sync_version,
            device_id,
            actor_user_id: Some(user_id),
            payload: &payload,
        },
    )
    .await?;
    kejian_sync::entities::upsert_snapshot(
        db,
        org_id,
        "ai_pending_action",
        updated.id,
        &payload,
        updated.sync_version,
    )
    .await?;
    let mut seq_am: ai_pending_actions::ActiveModel = updated.clone().into();
    seq_am = seq_am.reset_all();
    seq_am.sync_seq = Set(rec.seq);
    seq_am.update(db).await?;

    Ok(ApprovedAction {
        action: updated.pending_action(),
        result,
    })
}

/// 拒绝待确认动作并置为 `"rejected"`。
pub async fn reject_pending(
    db: &DatabaseConnection,
    bus_opt: Option<&SyncEventBus>,
    org_id: Id,
    user_id: Id,
    action_id: Id,
    device_id: &str,
) -> KejianResult<PendingAction> {
    let action = load_and_authorize_action(db, org_id, user_id, action_id).await?;
    let now = Utc::now().naive_utc();
    let res = ai_pending_actions::Entity::update_many()
        .col_expr(
            ai_pending_actions::Column::Status,
            sea_orm::sea_query::Expr::value("rejected"),
        )
        .col_expr(
            ai_pending_actions::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(Some(now)),
        )
        .col_expr(
            ai_pending_actions::Column::SyncVersion,
            sea_orm::sea_query::Expr::value(action.sync_version + 1),
        )
        .col_expr(
            ai_pending_actions::Column::LastModifiedBy,
            sea_orm::sea_query::Expr::value(Some(user_id)),
        )
        .col_expr(
            ai_pending_actions::Column::LastDeviceId,
            sea_orm::sea_query::Expr::value(Some(device_id.to_string())),
        )
        .filter(ai_pending_actions::Column::Id.eq(action_id))
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::Status.eq("pending"))
        .filter(ai_pending_actions::Column::DeletedAt.is_null())
        .exec(db)
        .await?;
    if res.rows_affected != 1 {
        return Err(KejianError::BadRequest(
            "pending action was already claimed or resolved".into(),
        ));
    }

    let updated = ai_pending_actions::Entity::find_by_id(action_id)
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("ai_pending_action".into()))?;

    let user_row = kejian_core::entities::users::Entity::find_by_id(user_id)
        .one(db)
        .await?;
    audit::record(
        db,
        &AuditEntry {
            user: user_row.as_ref(),
            event: "ai_action_rejected",
            auditable_table: "ai_pending_actions",
            auditable_id: updated.id,
            old_values: Some(json!({ "status": "pending", "tool_name": updated.tool_name })),
            new_values: Some(json!({ "status": "rejected", "tool_name": updated.tool_name })),
            url: None,
            ip_address: None,
            user_agent: None,
            disabled: false,
        },
    )
    .await?;

    let payload = action_change_payload(&updated);
    let rec = append_change(
        db,
        bus_opt,
        NewChange {
            organization_id: org_id,
            entity_type: "ai_pending_action",
            entity_id: updated.id,
            op: SyncOp::Upsert,
            version: updated.sync_version,
            device_id,
            actor_user_id: Some(user_id),
            payload: &payload,
        },
    )
    .await?;
    kejian_sync::entities::upsert_snapshot(
        db,
        org_id,
        "ai_pending_action",
        updated.id,
        &payload,
        updated.sync_version,
    )
    .await?;
    let mut seq_am: ai_pending_actions::ActiveModel = updated.clone().into();
    seq_am = seq_am.reset_all();
    seq_am.sync_seq = Set(rec.seq);
    seq_am.update(db).await?;

    Ok(updated.pending_action())
}

/// 将超时仍处于 `"pending"` 的待确认动作标记为 `"expired"`，返回过期条数。
pub async fn expire_stale_pending(
    db: &DatabaseConnection,
    bus_opt: Option<&SyncEventBus>,
    org_id: Id,
    older_than_seconds: i64,
    device_id: &str,
) -> KejianResult<u64> {
    let now = Utc::now().naive_utc();
    let cutoff = now - Duration::seconds(older_than_seconds.max(0));
    let stale = ai_pending_actions::Entity::find()
        .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(ai_pending_actions::Column::Status.eq("pending"))
        .filter(ai_pending_actions::Column::DeletedAt.is_null())
        .filter(ai_pending_actions::Column::CreatedAt.lt(cutoff))
        .all(db)
        .await?;

    let mut expired = 0u64;
    for row in stale {
        let res = ai_pending_actions::Entity::update_many()
            .col_expr(
                ai_pending_actions::Column::Status,
                sea_orm::sea_query::Expr::value("expired"),
            )
            .col_expr(
                ai_pending_actions::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Some(now)),
            )
            .col_expr(
                ai_pending_actions::Column::SyncVersion,
                sea_orm::sea_query::Expr::value(row.sync_version + 1),
            )
            .col_expr(
                ai_pending_actions::Column::LastDeviceId,
                sea_orm::sea_query::Expr::value(Some(device_id.to_string())),
            )
            .filter(ai_pending_actions::Column::Id.eq(row.id))
            .filter(ai_pending_actions::Column::OrganizationId.eq(org_id))
            .filter(ai_pending_actions::Column::Status.eq("pending"))
            .exec(db)
            .await?;
        if res.rows_affected == 1 {
            expired += 1;
            let mut updated_model = row;
            updated_model.status = "expired".to_string();
            updated_model.sync_version += 1;
            let payload = action_change_payload(&updated_model);
            let rec = append_change(
                db,
                bus_opt,
                NewChange {
                    organization_id: org_id,
                    entity_type: "ai_pending_action",
                    entity_id: updated_model.id,
                    op: SyncOp::Upsert,
                    version: updated_model.sync_version,
                    device_id,
                    actor_user_id: None,
                    payload: &payload,
                },
            )
            .await?;
            kejian_sync::entities::upsert_snapshot(
                db,
                org_id,
                "ai_pending_action",
                updated_model.id,
                &payload,
                updated_model.sync_version,
            )
            .await?;
            let mut seq_am: ai_pending_actions::ActiveModel = updated_model.into();
            seq_am = seq_am.reset_all();
            seq_am.sync_seq = Set(rec.seq);
            seq_am.update(db).await?;
        }
    }
    Ok(expired)
}
