//! 双向同步 REST 端点与 SSE 实时事件流。
//!
//! 安全红线：
//! - `GET /api/v1/sync/pull` **严格使用** token/session 中的 `auth.user.id`，
//!   绝不读取 `?user_id=` 参数；
//! - `POST /api/v1/sync/push` 强制覆写 `change.actor_user_id = Some(auth.user.id)`，
//!   并使用真实 RBAC 权限校验回调 + `CoreEntityApplier`；
//! - `POST /api/v1/sync/conflicts/{id}/resolve` 必须调用
//!   `kejian_sync::resolve_conflict_scoped` 校验调用者所属组织与作者归属；
//! - `GET /events` SSE 仅向调用者已授权的组织推送事件。

use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::Router;
use futures_util::stream::{Stream, StreamExt};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};
use kejian_core::auth::permissions_in_org;
use kejian_core::entities::sync_conflicts;
use kejian_core::permissions::{has_permission, require_permission};
use kejian_core::{PushRequest, Resolution, KejianError};
use kejian_sync::change_log::{compute_remote_sync_status, MAX_PULL_LIMIT, pull_changes_scoped};
use kejian_sync::conflict::{diff_for_ui, load_conflict, resolve_conflict_scoped};
use kejian_sync::push_changes;
use tokio_stream::wrappers::{BroadcastStream, errors::BroadcastStreamRecvError};
use uuid::Uuid;

use crate::auth_mw::{AuthUser, active_org_for_user, require_org_member};
use crate::contracts::ServerState;
use crate::error::{ApiError, ApiResult};
use crate::sync_applier::{CoreEntityApplier, is_valid_sync_entity, sync_write_permission};

pub fn router() -> Router<ServerState> {
    Router::new()
        .route("/api/v1/sync/status", get(sync_status))
        .route("/api/v1/sync/push", post(sync_push))
        .route("/api/v1/sync/pull", get(sync_pull))
        .route("/api/v1/sync/conflicts", get(list_conflicts))
        .route("/api/v1/sync/conflicts/{id}/diff", get(conflict_diff))
        .route(
            "/api/v1/sync/conflicts/{id}/resolve",
            post(conflict_resolve),
        )
        .route("/events", get(sse_events))
        .layer(axum::middleware::from_fn(crate::auth_mw::csrf_same_origin_guard))
}

#[derive(Debug, Deserialize)]
struct PullQuery {
    #[serde(alias = "org_id")]
    organization_id: Uuid,
    #[serde(default)]
    since_seq: i64,
    limit: Option<u64>,
    // 刻意不声明 user_id：即使客户端伪造 ?user_id=... 也完全忽略
}

#[derive(Debug, Deserialize)]
struct ConflictsQuery {
    #[serde(alias = "org_id")]
    organization_id: Option<Uuid>,
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResolveRequest {
    #[serde(alias = "org_id")]
    organization_id: Option<Uuid>,
    #[serde(flatten)]
    resolution: Resolution,
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(alias = "org_id")]
    organization_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct StatusQuery {
    #[serde(alias = "org_id")]
    organization_id: Uuid,
    #[serde(default)]
    since_seq: i64,
}

async fn sync_status(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<StatusQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, q.organization_id).await?;
    kejian_sync::applier::publish_dirty_server_entities(
        &state.db,
        Some(&state.bus),
        q.organization_id,
        &state.device_id,
    )
    .await?;
    let can_view_all_entries = has_permission(&perms, "time-entries:view:all");
    let status = compute_remote_sync_status(
        &state.db,
        q.organization_id,
        q.since_seq,
        Some(auth.user.id),
        can_view_all_entries,
    )
    .await?;
    Ok(Json(serde_json::to_value(status).unwrap_or_else(|_| json!({}))))
}

async fn sync_push(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(mut req): Json<PushRequest>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, req.organization_id).await?;
    kejian_sync::applier::publish_dirty_server_entities(
        &state.db,
        Some(&state.bus),
        req.organization_id,
        &state.device_id,
    )
    .await?;
    // 严格防止客户端伪造他人 actor_user_id 或越权实体类型
    for ch in &mut req.changes {
        ch.actor_user_id = Some(auth.user.id);
    }

    let caller_id = auth.user.id;
    let rbac = |actor: Uuid, entity_type: &str| {
        if actor != caller_id {
            return Err(KejianError::Forbidden("actor mismatch".into()));
        }
        // engine.rs 内部归属校验回调（time_entry :all 提权检查）
        match entity_type {
            "time_entry:create:all" => {
                return require_permission(&perms, "time-entries:create:all");
            }
            "time_entry:update:all" => {
                return require_permission(&perms, "time-entries:update:all");
            }
            "time_entry:delete:all" => {
                return require_permission(&perms, "time-entries:delete:all");
            }
            _ => {}
        }
        if !is_valid_sync_entity(entity_type) {
            return Err(KejianError::Forbidden(format!(
                "unsupported sync entity_type: {entity_type}"
            )));
        }
        let needed = sync_write_permission(entity_type);
        require_permission(&perms, needed)
    };

    let applier = CoreEntityApplier::server();
    let outcomes = push_changes(
        &state.db,
        Some(&state.bus),
        &req,
        &rbac,
        Some(&applier),
    )
    .await?;

    let val = serde_json::to_value(&outcomes)
        .map_err(|e| ApiError(KejianError::Internal(format!("serialize push outcomes: {e}"))))?;
    Ok(Json(json!({ "outcomes": val })))
}

async fn sync_pull(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<PullQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, q.organization_id).await?;
    kejian_sync::applier::publish_dirty_server_entities(
        &state.db,
        Some(&state.bus),
        q.organization_id,
        &state.device_id,
    )
    .await?;
    let limit = q.limit.unwrap_or(200).clamp(1, MAX_PULL_LIMIT);
    let can_view_all_entries = has_permission(&perms, "time-entries:view:all");
    // 严禁读取 query 参数里的 user_id —— 恒使用已认证身份 auth.user.id
    let resp = pull_changes_scoped(
        &state.db,
        q.organization_id,
        q.since_seq,
        limit,
        Some(auth.user.id),
        can_view_all_entries,
    )
    .await?;
    Ok(Json(serde_json::to_value(resp).unwrap_or_else(|_| json!({}))))
}

pub(crate) fn private_note_hidden(m: &sync_conflicts::Model, viewer_id: Uuid) -> bool {
    if m.entity_type != "note" {
        return false;
    }
    let author = [Some(&m.local_json), Some(&m.remote_json), m.base_json.as_ref()]
        .into_iter()
        .flatten()
        .find(|p| p.get("visibility").and_then(Value::as_str) == Some("private"))
        .and_then(|p| p.get("author_id").and_then(Value::as_str))
        .and_then(|a| Uuid::parse_str(a).ok());
    matches!(author, Some(a) if a != viewer_id)
}

async fn list_conflicts(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<ConflictsQuery>,
) -> ApiResult<Json<Value>> {
    let org_id = match q.organization_id {
        Some(oid) => {
            require_org_member(&state.db, auth.user.id, oid).await?;
            oid
        }
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    let mut query = sync_conflicts::Entity::find()
        .filter(sync_conflicts::Column::OrganizationId.eq(org_id))
        .order_by_desc(sync_conflicts::Column::CreatedAt);
    if let Some(status) = q.status.as_deref().filter(|s| !s.is_empty()) {
        query = query.filter(sync_conflicts::Column::Status.eq(status));
    }
    let rows = query.all(&state.db).await?;
    let data: Vec<Value> = rows
        .into_iter()
        .filter(|m| !private_note_hidden(m, auth.user.id))
        .map(|m| {
            json!({
                "id": m.id,
                "organization_id": m.organization_id,
                "entity_type": m.entity_type,
                "entity_id": m.entity_id,
                "status": m.status,
                "conflict_fields": m.conflict_fields(),
                "base_json": m.base_json,
                "local_json": m.local_json,
                "remote_json": m.remote_json,
                "resolved_by": m.resolved_by,
                "resolved_at": m.resolved_at.map(|d| d.to_rfc3339()),
                "created_at": m.created_at.map(|d| d.to_string()),
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn conflict_diff(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<ConflictsQuery>,
) -> ApiResult<Json<Value>> {
    let m = load_conflict(&state.db, id).await?;
    let expected_org = match q.organization_id {
        Some(oid) => {
            require_org_member(&state.db, auth.user.id, oid).await?;
            oid
        }
        None => {
            let perms = permissions_in_org(&state.db, auth.user.id, m.organization_id).await?;
            if perms.is_empty() {
                return Err(ApiError::not_found(format!("conflict {id}")));
            }
            m.organization_id
        }
    };
    if m.organization_id != expected_org {
        return Err(ApiError::not_found(format!("conflict {id}")));
    }
    if private_note_hidden(&m, auth.user.id) {
        return Err(ApiError::forbidden("private note conflict"));
    }
    let ui = diff_for_ui(&state.db, id).await?;
    Ok(Json(serde_json::to_value(ui).unwrap_or_else(|_| json!({}))))
}

async fn conflict_resolve(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<ConflictsQuery>,
    Json(body): Json<ResolveRequest>,
) -> ApiResult<Json<Value>> {
    let org_id = match body.organization_id.or(q.organization_id) {
        Some(oid) => {
            require_org_member(&state.db, auth.user.id, oid).await?;
            oid
        }
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    let applier = CoreEntityApplier::server();
    let rec = resolve_conflict_scoped(
        &state.db,
        Some(&state.bus),
        id,
        org_id,
        body.resolution,
        Some(auth.user.id),
        &state.device_id,
        Some(&applier),
    )
    .await?;
    Ok(Json(json!({ "change": rec })))
}

async fn sse_events(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let memberships = kejian_core::repository::Repositories { db: &state.db }
        .memberships_of_user(auth.user.id)
        .await?;
    let mut allowed: HashSet<Uuid> = memberships.into_iter().map(|(_, o)| o.id).collect();
    if let Some(target_org) = q.organization_id {
        if !allowed.contains(&target_org) {
            return Err(ApiError::forbidden("not a member of organization"));
        }
        allowed.clear();
        allowed.insert(target_org);
    }
    let allowed = Arc::new(allowed);
    let rx = state.bus.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(move |item| {
        let allowed = Arc::clone(&allowed);
        async move {
            match item {
                Ok(ev) if allowed.contains(&ev.organization_id) => {
                    let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                    Some(Ok::<Event, Infallible>(
                        Event::default().event("sync").data(data),
                    ))
                }
                Ok(_) => None,
                Err(BroadcastStreamRecvError::Lagged(n)) => Some(Ok::<Event, Infallible>(
                    Event::default()
                        .event("lagged")
                        .data(json!({ "lagged": n }).to_string()),
                )),
            }
        }
    });

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}
