//! REST API `/api/v1/*`、状态端点 `/api`、本地 SVG 头像 `/avatar` 与加固存储 `/storage/{disk}/{*path}`。

use std::collections::HashMap;
use std::path::{Component, Path as StdPath, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, NaiveDate, Offset, TimeZone, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::Deserialize;
use serde_json::{Value, json};
use kejian_ai::contracts::{ChatRequest, UpsertProviderInput};
use kejian_core::backend::KejianBackend;
use kejian_core::dag::NodeRef;
use kejian_core::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use kejian_core::db_enums::{Role, WeekdayEnum};
use kejian_core::entities::{
    fixed_events, member_leaves, members, note_entity_refs, notes, oauth_access_tokens,
    organizations, projects, reports, resource_calendars, settings, tasks, users,
};
use kejian_core::oauth::Passport;
use kejian_core::permissions::has_permission;
use kejian_core::repository::{LocalizationDefaults, Repositories};
use kejian_core::requests::{
    ClientIndexQuery, ClientStoreBody, ClientUpdateBody, InvitationStoreBody, MemberUpdateBody,
    OrganizationStoreBody, OrganizationUpdateBody, PageQuery, ProjectIndexQuery, ProjectStoreBody,
    ProjectUpdateBody, ReportStoreBody, TagStoreBody, TaskIndexQuery, TaskStoreBody,
    TaskUpdateBody, TimeEntryAggregateQuery, TimeEntryIndexQuery, TimeEntryStoreBody,
    TimeEntryUpdateBody, parse_utc_fixed,
};
use kejian_core::resources;
use kejian_core::short_syntax::{ParseContext, parse as parse_short_syntax};
use kejian_core::storage::{Storage, StorageDisk};
use kejian_core::{
    DepType, EntityLineChange, NoteFormat, NoteVisibility, TaskStatus, TimeRange,
};
use kejian_import::{ImportKind, ImportOptions};
use kejian_notes::{NewNote, NotesService, export_note_md};
use kejian_sched::{Scheduler, export_proj};
use uuid::Uuid;

use crate::ai_bridge;
use crate::auth_mw::{
    AuthUser, active_org_for_user, can_edit_note, can_view_note, clear_session_cookie_header,
    create_db_session, delete_db_session, find_user_member, require_org_member, require_org_perm,
    session_cookie_header,
};
use crate::contracts::ServerState;
use crate::error::{ApiError, ApiResult};
use crate::html::esc;
use crate::note_sink::{save_note_with_d13, sync_entity_back_to_notes_with_sync};
use crate::sched_store::DbScheduleStore;

/// 服务端 status JSON（`GET /api` 与 `GET /` JSON 分支共用）。
pub fn status_json(state: &ServerState) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "app": "kejian",
        "version": env!("CARGO_PKG_VERSION"),
        "device_id": state.device_id,
        "uptime_s": state.started.elapsed().as_secs(),
    }))
}

pub fn router() -> Router<ServerState> {
    Router::new()
        .route("/api", get(api_status))
        .route("/avatar", get(avatar_svg))
        .route("/storage/{disk}/{*path}", get(storage_get))
        // Auth
        .route("/api/v1/auth/register", post(auth_register))
        .route("/api/v1/auth/login", post(auth_login))
        .route("/api/v1/auth/logout", post(auth_logout))
        .route("/api/v1/auth/me", get(auth_me))
        .route(
            "/api/v1/auth/tokens",
            get(tokens_list).post(tokens_create),
        )
        .route("/api/v1/auth/tokens/{id}", delete(tokens_revoke))
        .route("/api/v1/auth/2fa", get(twofa_status).delete(twofa_disable))
        .route("/api/v1/auth/2fa/enable", post(twofa_enable))
        .route("/api/v1/auth/2fa/confirm", post(twofa_confirm))
        // Organizations
        .route(
            "/api/v1/organizations",
            get(orgs_list).post(orgs_create),
        )
        .route(
            "/api/v1/organizations/{org_id}",
            get(org_get).put(org_update).delete(org_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/timer-policy",
            put(org_timer_policy),
        )
        .route("/api/v1/organizations/{org_id}/switch", post(org_switch))
        // Members & Invitations
        .route(
            "/api/v1/organizations/{org_id}/members",
            get(members_list),
        )
        .route(
            "/api/v1/organizations/{org_id}/members/{member_id}",
            put(member_update).delete(member_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/invitations",
            get(invitations_list).post(invitations_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/invitations/{id}",
            delete(invitations_delete),
        )
        // Clients / Projects / Tags
        .route(
            "/api/v1/organizations/{org_id}/clients",
            get(clients_list).post(clients_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/clients/{id}",
            put(clients_update).delete(clients_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/projects",
            get(projects_list).post(projects_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/projects/{id}",
            put(projects_update).delete(projects_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/tags",
            get(tags_list).post(tags_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/tags/{id}",
            put(tags_update).delete(tags_delete),
        )
        // Tasks
        .route(
            "/api/v1/organizations/{org_id}/tasks",
            get(tasks_list).post(tasks_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/tasks/quick",
            post(tasks_quick_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/tasks/{id}",
            put(tasks_update).delete(tasks_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/tasks/{id}/schedule-block",
            put(task_update_schedule_block),
        )
        // Time entries & Aggregate & Charts
        .route(
            "/api/v1/organizations/{org_id}/time-entries",
            get(time_entries_list)
                .post(time_entries_create)
                .put(time_entries_update_multiple),
        )
        .route(
            "/api/v1/organizations/{org_id}/time-entries/running",
            get(time_entries_running),
        )
        .route(
            "/api/v1/organizations/{org_id}/time-entries/start",
            post(time_entries_start),
        )
        .route(
            "/api/v1/organizations/{org_id}/time-entries/stop-all",
            post(time_entries_stop_all),
        )
        .route(
            "/api/v1/organizations/{org_id}/time-entries/aggregate",
            get(time_entries_aggregate),
        )
        .route(
            "/api/v1/organizations/{org_id}/time-entries/{id}",
            put(time_entries_update).delete(time_entries_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/time-entries/{id}/stop",
            post(time_entries_stop),
        )
        .route("/api/v1/organizations/{org_id}/charts", get(charts_overview))
        // Reports
        .route(
            "/api/v1/organizations/{org_id}/reports",
            get(reports_list).post(reports_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/reports/{id}",
            get(reports_get).delete(reports_delete),
        )
        .route("/api/v1/public/reports/{id}", get(public_report_get))
        // Dependencies / Calendars / Leaves / Fixed events
        .route(
            "/api/v1/organizations/{org_id}/task-dependencies",
            get(deps_list).post(deps_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/task-dependencies/{id}",
            delete(deps_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/resource-calendars",
            get(calendars_list).post(calendars_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/resource-calendars/{id}",
            delete(calendars_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/member-leaves",
            get(leaves_list).post(leaves_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/member-leaves/{id}",
            delete(leaves_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/fixed-events",
            get(fixed_events_list).post(fixed_events_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/fixed-events/{id}",
            delete(fixed_events_delete),
        )
        // Notes + D13
        .route(
            "/api/v1/organizations/{org_id}/notes",
            get(notes_list).post(notes_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/search",
            get(notes_search),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/images",
            post(notes_upload_image)
                .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024)),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/images/{filename}",
            get(notes_get_named_image)
                .put(notes_put_named_image)
                .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024)),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/attachments/{filename}",
            get(notes_get_named_attachment)
                .put(notes_put_named_attachment)
                .layer(axum::extract::DefaultBodyLimit::max(52 * 1024 * 1024)),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}",
            get(notes_get).put(notes_update).delete(notes_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/revisions",
            get(notes_revisions),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/revisions/diff",
            get(notes_revision_diff),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/revisions/{rev_id}/restore",
            post(notes_revision_restore),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/backlinks",
            get(notes_backlinks),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/auto-extract",
            put(notes_toggle_auto_extract),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/sync-directives",
            post(notes_sync_directives),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/start-timer",
            post(notes_start_timer),
        )
        .route(
            "/api/v1/organizations/{org_id}/notes/{id}/export.md",
            get(notes_export_md),
        )
        // Schedule
        .route(
            "/api/v1/organizations/{org_id}/schedule/preview",
            get(schedule_preview),
        )
        .route(
            "/api/v1/organizations/{org_id}/schedule/apply",
            post(schedule_apply),
        )
        .route(
            "/api/v1/organizations/{org_id}/schedule/export.proj",
            get(schedule_export_proj),
        )
        // Habits, Rewards & Gamification (M0006)
        .route(
            "/api/v1/organizations/{org_id}/habits",
            get(habits_list).post(habits_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/habits/{id}",
            put(habits_update).delete(habits_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/habits/{id}/checkin",
            post(habits_checkin),
        )
        .route(
            "/api/v1/organizations/{org_id}/rewards",
            get(rewards_list).post(rewards_create),
        )
        .route(
            "/api/v1/organizations/{org_id}/rewards/{id}",
            delete(rewards_delete),
        )
        .route(
            "/api/v1/organizations/{org_id}/rewards/{id}/redeem",
            post(rewards_redeem),
        )
        .route(
            "/api/v1/organizations/{org_id}/gamification/profile",
            get(gamification_profile_get).put(gamification_profile_update),
        )
        .route(
            "/api/v1/organizations/{org_id}/gamification/plan",
            post(gamification_plan_apply),
        )
        // Import / Export
        .route(
            "/api/v1/import",
            post(import_data).layer(axum::extract::DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route("/api/v1/export/solidtime.zip", get(export_solidtime))
        .route("/api/v1/export/backup.zip", get(export_solidtime))
        .route("/api/v1/export/detailed.csv", get(export_csv))
        // AI
        .route(
            "/api/v1/ai/providers",
            get(ai_providers_list).post(ai_providers_upsert),
        )
        .route("/api/v1/ai/chat", post(ai_chat))
        .route("/api/v1/ai/pending", get(ai_pending_list))
        .route(
            "/api/v1/ai/pending/{id}/approve",
            post(ai_pending_approve),
        )
        .route(
            "/api/v1/ai/pending/{id}/reject",
            post(ai_pending_reject),
        )
        // Settings (two-tier local vs synced, redacted secrets)
        .route(
            "/api/v1/settings",
            get(settings_get).put(settings_update),
        )
        .layer(axum::middleware::from_fn(crate::auth_mw::csrf_same_origin_guard))
}

async fn api_status(State(state): State<ServerState>) -> Json<Value> {
    status_json(&state)
}

async fn avatar_svg(Query(q): Query<HashMap<String, String>>) -> Response {
    let initials: String = q
        .get("name")
        .map(|s| s.replace('+', " "))
        .unwrap_or_else(|| "S".into())
        .chars()
        .take(3)
        .collect();
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#EBF4FF"/><text x="32" y="40" text-anchor="middle" font-family="sans-serif" font-size="24" font-weight="700" fill="#3B6EF5">{}</text></svg>"##,
        esc(&initials)
    );
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/svg+xml")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        svg,
    )
        .into_response()
}

// ===========================================================================
// 加固存储端点（路径穿越 + 逐段 symlink/悬空符号链接拒绝）
// ===========================================================================

fn resolve_storage_hardened(
    storage: &Storage,
    disk: &str,
    rel_path: &str,
) -> Result<PathBuf, StatusCode> {
    if !matches!(disk, "local" | "public" | "private") {
        return Err(StatusCode::NOT_FOUND);
    }
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.contains("..")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let root = match storage.disk(disk) {
        StorageDisk::Local { root } => root,
        #[allow(unreachable_patterns)]
        _ => return Err(StatusCode::NOT_FOUND),
    };
    let rel = StdPath::new(rel_path);
    if rel.is_absolute() {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut cur = root.to_path_buf();
    let mut saw_normal = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                saw_normal = true;
                cur.push(seg);
                // 逐段使用 symlink_metadata（可拦截悬空符号链接与符号链接目录）
                let meta = std::fs::symlink_metadata(&cur).map_err(|_| StatusCode::NOT_FOUND)?;
                if meta.file_type().is_symlink() {
                    return Err(StatusCode::FORBIDDEN);
                }
            }
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StatusCode::FORBIDDEN);
            }
        }
    }
    if !saw_normal {
        return Err(StatusCode::FORBIDDEN);
    }
    let meta = std::fs::symlink_metadata(&cur).map_err(|_| StatusCode::NOT_FOUND)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(StatusCode::FORBIDDEN);
    }
    let root_canon = std::fs::canonicalize(root).map_err(|_| StatusCode::NOT_FOUND)?;
    let cur_canon = std::fs::canonicalize(&cur).map_err(|_| StatusCode::NOT_FOUND)?;
    if !cur_canon.starts_with(&root_canon) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(cur_canon)
}

fn safe_storage_mime(path: &StdPath) -> (&'static str, bool) {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => ("image/png", false),
        Some("jpg" | "jpeg") => ("image/jpeg", false),
        Some("webp") => ("image/webp", false),
        Some("gif") => ("image/gif", false),
        Some("txt" | "md" | "log") => ("text/plain; charset=utf-8", false),
        Some("csv") => ("text/csv; charset=utf-8", true),
        Some("json") => ("application/json; charset=utf-8", false),
        Some("pdf") => ("application/pdf", false),
        _ => ("application/octet-stream", true),
    }
}

async fn storage_get(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path((disk, path)): Path<(String, String)>,
) -> Response {
    let authed_opt = if disk == "local" || disk == "private" {
        match crate::auth_mw::resolve_auth_from_headers(&state.db, &headers).await {
            Ok(Some(u)) => Some(u),
            Ok(None) => return ApiError::unauthorized().into_response(),
            Err(err) => return err.into_response(),
        }
    } else {
        None
    };

    let resolved = match resolve_storage_hardened(&state.storage, &disk, &path) {
        Ok(p) => p,
        Err(code) => {
            return (code, Json(json!({ "code": code.as_u16(), "error": "access denied" })))
                .into_response();
        }
    };

    if let Some(auth_user) = authed_opt {
        let mut segments = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty());
        let first = segments.next().unwrap_or("");
        let allowed = if let Ok(seg_org) = Uuid::parse_str(first) {
            kejian_core::auth::permissions_in_org(&state.db, auth_user.user.id, seg_org)
                .await
                .is_ok_and(|p| !p.is_empty())
        } else if first == "users" {
            segments
                .next()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|uid| uid == auth_user.user.id)
        } else {
            match active_org_for_user(&state.db, &auth_user.user).await {
                Ok((_, org)) => kejian_core::auth::permissions_in_org(
                    &state.db,
                    auth_user.user.id,
                    org.id,
                )
                .await
                .is_ok_and(|p| has_permission(&p, "organizations:update")),
                Err(_) => false,
            }
        };
        if !allowed {
            return ApiError::forbidden("storage object access denied").into_response();
        }
    }
    let bytes = match tokio::fs::read(&resolved).await {
        Ok(b) => b,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let (mime, mut force_download) = safe_storage_mime(&resolved);
    let is_attachment = path
        .trim_start_matches('/')
        .split('/')
        .nth(1)
        == Some("attachments");
    if is_attachment {
        force_download = true;
    }
    let mut resp = (StatusCode::OK, bytes).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if force_download {
        h.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
    resp
}

// ===========================================================================
// Auth
// ===========================================================================

#[derive(Deserialize)]
struct RegisterBody {
    name: String,
    email: String,
    password: String,
    timezone: Option<String>,
    week_start: Option<String>,
}

async fn auth_register(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<RegisterBody>,
) -> ApiResult<Response> {
    if body.name.trim().is_empty() || body.email.trim().is_empty() || body.password.len() < 6 {
        return Err(ApiError::bad_request(
            "name, valid email and password (>=6 chars) required",
        ));
    }
    let repos = Repositories { db: &state.db };
    let user = repos
        .register_user(
            body.name.trim(),
            body.email.trim(),
            &body.password,
            body.timezone.as_deref().unwrap_or("UTC"),
            body.week_start.as_deref().unwrap_or("monday"),
            true,
        )
        .await?;
    let token = repos.issue_token(&user, "web-register").await?;
    let sid = create_db_session(&state.db, user.id, &headers).await?;
    let mut resp = (
        StatusCode::CREATED,
        Json(json!({
            "user": resources::user_json(&user),
            "token": token,
            "current_organization_id": user.current_team_id,
        })),
    )
        .into_response();
    if let Some(cookie) = session_cookie_header(&sid) {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(resp)
}

#[derive(Deserialize)]
struct LoginBody {
    email: String,
    password: String,
    totp_code: Option<String>,
}

async fn auth_login(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> ApiResult<Response> {
    let repos = Repositories { db: &state.db };
    let user = repos
        .login_user(&body.email, &body.password)
        .await?
        .ok_or_else(ApiError::unauthorized)?;
    if user.two_factor_confirmed_at.is_some()
        && let Some(ref secret) = user.two_factor_secret
    {
        let code = body.totp_code.as_deref().unwrap_or("");
        let ok = kejian_core::twofactor::verify(secret, code)?
            || user
                .two_factor_recovery_codes
                .as_deref()
                .is_some_and(|rc| kejian_core::twofactor::verify_recovery_code(rc, code));
        if !ok {
            return Err(ApiError::unauthorized());
        }
    }
    let token = repos.issue_token(&user, "api-login").await?;
    let sid = create_db_session(&state.db, user.id, &headers).await?;
    let mut resp = (
        StatusCode::OK,
        Json(json!({
            "user": resources::user_json(&user),
            "token": token,
            "current_organization_id": user.current_team_id,
        })),
    )
        .into_response();
    if let Some(cookie) = session_cookie_header(&sid) {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(resp)
}

async fn auth_logout(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Response> {
    if let Some(tok) = auth.token_id {
        let _ = Passport { db: &state.db }.revoke_token(&tok).await;
    }
    if let Some(sid) = auth.session_id {
        let _ = delete_db_session(&state.db, &sid).await;
    }
    let mut resp = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    resp.headers_mut()
        .append(header::SET_COOKIE, clear_session_cookie_header());
    Ok(resp)
}

async fn auth_me(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Json<Value>> {
    let memberships = Repositories { db: &state.db }
        .memberships_of_user(auth.user.id)
        .await?;
    Ok(Json(json!({
        "user": resources::user_json(&auth.user),
        "current_organization_id": auth.user.current_team_id,
        "two_factor_enabled": auth.user.two_factor_confirmed_at.is_some(),
        "organizations": memberships.iter().map(|(m, o)| resources::membership_json(m, o)).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
struct TokenCreateBody {
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
}

async fn tokens_list(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Json<Value>> {
    let tokens = Passport { db: &state.db }
        .list_api_tokens(auth.user.id)
        .await?;
    let data: Vec<Value> = tokens
        .into_iter()
        .map(|t| {
            // 仅返回独立公开 token_id 与前缀提示，绝不回显完整令牌明文
            let hint = t.token_hint.unwrap_or_else(|| "…".into());
            json!({
                "id": t.id,
                "hint": hint,
                "name": t.name,
                "scopes": t.scopes,
                "expires_at": t.expires_at.map(|d| d.to_string()),
                "created_at": t.created_at.map(|d| d.to_string()),
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn tokens_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(body): Json<TokenCreateBody>,
) -> ApiResult<Json<Value>> {
    if body.name.trim().is_empty() {
        return Err(ApiError::bad_request("token name is required"));
    }
    const ALLOWED_SCOPES: &[&str] = &["read", "create", "update", "delete"];
    let scopes: Vec<String> = if body.scopes.is_empty() {
        vec!["read".into()]
    } else {
        let mut deduped = Vec::with_capacity(body.scopes.len());
        for raw in body.scopes {
            let s = raw.trim().to_ascii_lowercase();
            if !ALLOWED_SCOPES.contains(&s.as_str()) {
                return Err(ApiError::bad_request(format!("invalid token scope: {raw}")));
            }
            if !deduped.contains(&s) {
                deduped.push(s);
            }
        }
        deduped
    };
    let issued = Passport { db: &state.db }
        .create_personal_access_token(auth.user.id, body.name.trim(), &scopes)
        .await?;
    Ok(Json(json!({
        "id": issued.token_id,
        "access_token": issued.access_token,
        "expires_at": issued.expires_at.to_string(),
    })))
}

async fn tokens_revoke(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = oauth_access_tokens::Entity::find_by_id(id.clone())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("token"))?;
    if row.user_id != Some(auth.user.id) {
        return Err(ApiError::forbidden("not token owner"));
    }
    Passport { db: &state.db }.revoke_token(&id).await?;
    Ok(Json(json!({ "revoked": true })))
}

async fn twofa_status(auth: AuthUser) -> Json<Value> {
    Json(json!({
        "enabled": auth.user.two_factor_confirmed_at.is_some(),
        "pending": auth.user.two_factor_secret.is_some() && auth.user.two_factor_confirmed_at.is_none(),
    }))
}

#[derive(Deserialize, Default)]
struct TwofaReauthBody {
    password: Option<String>,
    code: Option<String>,
}

async fn verify_twofa_reauth(
    db: &sea_orm::DatabaseConnection,
    user: &users::Model,
    password: Option<&str>,
    code: Option<&str>,
) -> ApiResult<()> {
    if let Some(pw) = password.filter(|s| !s.is_empty()) {
        let repos = Repositories { db };
        if repos.login_user(&user.email, pw).await?.is_some() {
            return Ok(());
        }
    }
    if let Some(c) = code.map(str::trim).filter(|s| !s.is_empty())
        && let Some(secret) = user.two_factor_secret.as_deref()
        && kejian_core::twofactor::verify(secret, c)?
    {
        return Ok(());
    }
    Err(ApiError::forbidden("2fa re-authentication required"))
}

async fn twofa_enable(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Json<Value>> {
    if auth.user.two_factor_confirmed_at.is_some() {
        return Err(ApiError::forbidden(
            "disable existing 2fa before re-enrolling",
        ));
    }
    let secret = kejian_core::twofactor::generate_secret();
    let recovery = kejian_core::twofactor::generate_recovery_codes()?;
    let mut am: users::ActiveModel = auth.user.clone().into();
    am = am.reset_all();
    am.two_factor_secret = Set(Some(secret.clone()));
    am.two_factor_recovery_codes = Set(Some(recovery.clone()));
    am.two_factor_confirmed_at = Set(None);
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    let otpauth = format!(
        "otpauth://totp/kejian:{}?secret={secret}&issuer=Kejian",
        auth.user.email
    );
    Ok(Json(json!({
        "secret": secret,
        "otpauth_uri": otpauth,
        "recovery_codes": serde_json::from_str::<Vec<String>>(&recovery).unwrap_or_default(),
    })))
}

#[derive(Deserialize)]
struct TwofaConfirmBody {
    code: String,
}

async fn twofa_confirm(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(body): Json<TwofaConfirmBody>,
) -> ApiResult<Json<Value>> {
    let secret = auth
        .user
        .two_factor_secret
        .as_deref()
        .ok_or_else(|| ApiError::bad_request("2fa not initialized"))?;
    if !kejian_core::twofactor::verify(secret, body.code.trim())? {
        return Err(ApiError::bad_request("invalid totp code"));
    }
    let mut am: users::ActiveModel = auth.user.into();
    am = am.reset_all();
    am.two_factor_confirmed_at = Set(Some(Utc::now().naive_utc()));
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "enabled": true })))
}

async fn twofa_disable(
    State(state): State<ServerState>,
    auth: AuthUser,
    body: Option<Json<TwofaReauthBody>>,
) -> ApiResult<Json<Value>> {
    if auth.user.two_factor_confirmed_at.is_some() {
        let reauth = body.map(|Json(b)| b).unwrap_or_default();
        verify_twofa_reauth(
            &state.db,
            &auth.user,
            reauth.password.as_deref(),
            reauth.code.as_deref(),
        )
        .await?;
    }
    let mut am: users::ActiveModel = auth.user.into();
    am = am.reset_all();
    am.two_factor_secret = Set(None);
    am.two_factor_recovery_codes = Set(None);
    am.two_factor_confirmed_at = Set(None);
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "enabled": false })))
}

// ===========================================================================
// Organizations / Members / Invitations
// ===========================================================================

async fn orgs_list(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Json<Value>> {
    let rows = Repositories { db: &state.db }
        .memberships_of_user(auth.user.id)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(|(m, o)| resources::membership_json(m, o)).collect::<Vec<_>>(),
    })))
}

async fn orgs_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(body): Json<OrganizationStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let trimmed_name = body.name.trim();
    if trimmed_name.is_empty() {
        return Err(ApiError::bad_request("organization name required"));
    }
    let normalized_currency = match body.currency.as_deref().map(str::trim) {
        Some(c) if !c.is_empty() => {
            if c.len() != 3 || !c.chars().all(|ch| ch.is_ascii_alphabetic()) {
                return Err(ApiError::bad_request("currency must be a 3-letter ISO code"));
            }
            Some(c.to_ascii_uppercase())
        }
        _ => None,
    };

    if let Some(req_id) = body.id {
        if req_id.is_nil() {
            return Err(ApiError::bad_request("organization id cannot be nil"));
        }
        if let Some(existing) = organizations::Entity::find_by_id(req_id)
            .one(&state.db)
            .await?
        {
            if existing.deleted_at.is_some() {
                return Err(ApiError(kejian_core::KejianError::PolicyDenied(
                    "organization id already deleted".into(),
                )));
            }
            let is_member = members::Entity::find()
                .filter(members::Column::OrganizationId.eq(req_id))
                .filter(members::Column::UserId.eq(auth.user.id))
                .filter(members::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .is_some();
            if is_member {
                return Ok((
                    StatusCode::OK,
                    Json(json!({ "data": resources::organization_json(&existing, true) })),
                ));
            }
            return Err(ApiError::forbidden("organization id belongs to another account"));
        }
        let org = Repositories { db: &state.db }
            .create_organization_with_id(
                req_id,
                trimmed_name,
                &auth.user,
                false,
                normalized_currency.as_deref(),
                &LocalizationDefaults::default(),
            )
            .await?;
        return Ok((
            StatusCode::CREATED,
            Json(json!({ "data": resources::organization_json(&org, true) })),
        ));
    }

    let org = Repositories { db: &state.db }
        .create_organization(
            trimmed_name,
            &auth.user,
            false,
            normalized_currency.as_deref(),
            &LocalizationDefaults::default(),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::organization_json(&org, true) })),
    ))
}

async fn org_get(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let org = Repositories { db: &state.db }
        .find_organization(org_id)
        .await?;
    let show_rate = has_permission(&perms, "billing") || org.employees_can_see_billable_rates;
    Ok(Json(json!({
        "data": resources::organization_json(&org, show_rate)
    })))
}

async fn org_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<OrganizationUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:update").await?;
    let repos = Repositories { db: &state.db };
    let mut org = repos.find_organization(org_id).await?;
    if let Some(n) = body.name {
        org.name = n;
    }
    if let Some(c) = body.currency {
        org.currency = c;
    }
    if let Some(r) = body.billable_rate {
        org.billable_rate = Some(r);
    }
    if let Some(b) = body.employees_can_see_billable_rates {
        org.employees_can_see_billable_rates = b;
    }
    if let Some(b) = body.employees_can_manage_tasks {
        org.employees_can_manage_tasks = b;
    }
    if let Some(b) = body.prevent_overlapping_time_entries {
        org.prevent_overlapping_time_entries = b;
        org.allow_overlapping_entries = !b;
    }
    if let Some(b) = body.breaks_enabled {
        org.breaks_enabled = b;
    }
    if let Some(v) = body.number_format {
        org.number_format = v;
    }
    if let Some(v) = body.currency_format {
        org.currency_format = v;
    }
    if let Some(v) = body.date_format {
        org.date_format = v;
    }
    if let Some(v) = body.interval_format {
        org.interval_format = v;
    }
    if let Some(v) = body.time_format {
        org.time_format = v;
    }
    if let Some(b) = body.allow_overlapping_entries {
        org.allow_overlapping_entries = b;
        org.prevent_overlapping_time_entries = !b;
    }
    if let Some(b) = body.allow_multiple_running_timers {
        org.allow_multiple_running_timers = b;
    }
    if let Some(v) = body.default_daily_capacity_minutes {
        org.default_daily_capacity_minutes = v.clamp(60, 24 * 60);
    }
    if let Some(v) = body.workday_start {
        org.workday_start = v;
    }
    if let Some(v) = body.workday_end {
        org.workday_end = v;
    }
    if let Some(v) = body.workdays_mask {
        org.workdays_mask = v.clamp(0, 127);
    }
    let updated = repos.organization_update(org).await?;
    Ok(Json(json!({ "data": resources::organization_json(&updated, true) })))
}

#[derive(Deserialize)]
struct TimerPolicyBody {
    allow_multiple_running_timers: bool,
    allow_overlapping_entries: bool,
}

async fn org_timer_policy(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<TimerPolicyBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:update").await?;
    let updated = KejianBackend::new(state.db.clone(), &state.device_id)
        .set_timer_policy(
            org_id,
            body.allow_multiple_running_timers,
            body.allow_overlapping_entries,
        )
        .await?;
    Ok(Json(json!({ "data": resources::organization_json(&updated, true) })))
}

async fn org_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:delete").await?;
    Repositories { db: &state.db }
        .delete_organization(org_id)
        .await?;
    Ok(Json(json!({ "deleted": true })))
}

async fn org_switch(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    Repositories { db: &state.db }
        .switch_current_organization(&auth.user, org_id)
        .await?;
    Ok(Json(json!({ "current_organization_id": org_id })))
}

async fn members_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "members:view").await?;
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .member_list_page(org_id, limit, offset)
        .await?;
    let data: Vec<Value> = rows
        .iter()
        .filter_map(|(m, u)| u.as_ref().map(|u| resources::member_json(m, u)))
        .collect();
    Ok(Json(json!({ "data": data, "total": total })))
}

async fn member_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, member_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<MemberUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "members:update").await?;
    let repos = Repositories { db: &state.db };
    let member = repos
        .member_find_in_org(member_id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("member"))?;
    let mut am: members::ActiveModel = member.clone().into();
    let mut transferred_owner = false;
    if let Some(ref role_s) = body.role {
        let new_role = Role::from_value(role_s)
            .ok_or_else(|| ApiError::bad_request("invalid role"))?;
        Repositories::change_role_guards(&member, new_role)?;
        if new_role == Role::Owner {
            require_org_perm(&state.db, auth.user.id, org_id, "members:change-ownership").await?;
            repos.change_ownership(org_id, &member).await?;
            transferred_owner = true;
        } else {
            am.role = Set(Some(new_role.value().to_string()));
        }
    }
    if let Some(rate) = body.billable_rate {
        am.billable_rate = Set(Some(rate));
    }
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    let updated = if transferred_owner && body.billable_rate.is_none() {
        repos
            .member_find_in_org(member_id, org_id)
            .await?
            .ok_or_else(|| ApiError::not_found("member"))?
    } else {
        am.update(&state.db).await?
    };
    Ok(Json(json!({ "id": updated.id, "role": updated.role, "billable_rate": updated.billable_rate })))
}

async fn member_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, member_id)): Path<(Uuid, Uuid)>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "members:delete").await?;
    let repos = Repositories { db: &state.db };
    let member = repos
        .member_find_in_org(member_id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("member"))?;
    let user = users::Entity::find_by_id(member.user_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("user"))?;
    let with_relations = q.get("delete_related").is_some_and(|v| v == "true");
    repos.remove_member(&member, &user, with_relations).await?;
    Ok(Json(json!({ "deleted": true })))
}

async fn invitations_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "invitations:view").await?;
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .invitation_list_page(org_id, limit, offset)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(resources::invitation_json).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn invitations_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<InvitationStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "invitations:create").await?;
    let role = Role::from_value(&body.role)
        .filter(|r| !matches!(r, Role::Owner | Role::Placeholder))
        .ok_or_else(|| ApiError::bad_request("invalid invitation role"))?;
    let inv = Repositories { db: &state.db }
        .invite_user(org_id, &body.email, role)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::invitation_json(&inv) })),
    ))
}

async fn invitations_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "invitations:remove").await?;
    let repos = Repositories { db: &state.db };
    let inv = repos
        .invitation_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("invitation"))?;
    let mut am: kejian_core::entities::organization_invitations::ActiveModel = inv.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "deleted": true })))
}

// ===========================================================================
// Clients / Projects / Tags
// ===========================================================================

async fn clients_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<ClientIndexQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_perm(&state.db, auth.user.id, org_id, "clients:view").await?;
    let vis = (!has_permission(&perms, "clients:view:all")).then_some(auth.user.id);
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .client_list_page(org_id, q.get_filter_archived(), vis, limit, offset)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(resources::client_json).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn clients_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<ClientStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "clients:create").await?;
    let repos = Repositories { db: &state.db };
    if repos.client_name_exists(&body.name, org_id, None).await? {
        return Err(ApiError::bad_request("client name already exists"));
    }
    let c = repos.client_insert(body.name.trim(), org_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::client_json(&c) })),
    ))
}

async fn clients_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ClientUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "clients:update").await?;
    let repos = Repositories { db: &state.db };
    if repos.client_find_in_org(id, org_id).await?.is_none() {
        return Err(ApiError::not_found("client"));
    }
    repos
        .client_update(id, body.name.trim(), body.is_archived)
        .await?;
    Ok(Json(json!({ "updated": true })))
}

async fn clients_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "clients:delete").await?;
    let repos = Repositories { db: &state.db };
    if repos.client_find_in_org(id, org_id).await?.is_none() {
        return Err(ApiError::not_found("client"));
    }
    if repos.client_in_use(id).await? {
        return Err(ApiError::bad_request("client is still in use"));
    }
    repos.client_delete(id).await?;
    Ok(Json(json!({ "deleted": true })))
}

async fn projects_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<ProjectIndexQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_perm(&state.db, auth.user.id, org_id, "projects:view").await?;
    let org = Repositories { db: &state.db }
        .find_organization(org_id)
        .await?;
    let show_rate = has_permission(&perms, "billing") || org.employees_can_see_billable_rates;
    let vis = (!has_permission(&perms, "projects:view:all")).then_some(auth.user.id);
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .project_list_page(org_id, q.get_filter_archived(), vis, limit, offset)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(|p| resources::project_json(p, show_rate)).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn projects_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<ProjectStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "projects:create").await?;
    let repos = Repositories { db: &state.db };
    let client_id = body.client_id.flatten();
    if repos
        .project_name_exists(&body.name, org_id, client_id, None)
        .await?
    {
        return Err(ApiError::bad_request("project name already exists"));
    }
    let now = Utc::now().naive_utc();
    let active = projects::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set(body.name.trim().to_string()),
        color: Set(body.color),
        billable_rate: Set(body.billable_rate),
        is_public: Set(body.is_public.unwrap_or(false)),
        client_id: Set(client_id),
        organization_id: Set(org_id),
        is_billable: Set(body.is_billable),
        estimated_time: Set(body.estimated_time.map(i64::from)),
        spent_time: Set(0),
        archived_at: Set(None),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    let proj = repos.project_insert(active).await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::project_json(&proj, true) })),
    ))
}

async fn projects_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ProjectUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "projects:update").await?;
    let repos = Repositories { db: &state.db };
    let proj = repos
        .project_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("project"))?;
    let mut am: projects::ActiveModel = proj.into();
    am = am.reset_all();
    am.name = Set(body.name.trim().to_string());
    am.color = Set(body.color);
    am.is_billable = Set(body.is_billable);
    if let Some(arch) = body.is_archived {
        am.archived_at = Set(arch.then(|| Utc::now().naive_utc()));
    }
    if let Some(pub_f) = body.is_public {
        am.is_public = Set(pub_f);
    }
    if let Some(cid) = body.client_id {
        am.client_id = Set(cid);
    }
    if body.billable_rate.is_some() {
        am.billable_rate = Set(body.billable_rate);
    }
    if body.estimated_time.is_some() {
        am.estimated_time = Set(body.estimated_time.map(i64::from));
    }
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.sync_seq = Set(0);
    let updated = am.update(&state.db).await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": resources::project_json(&updated, true) })))
}

async fn projects_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "projects:delete").await?;
    let repos = Repositories { db: &state.db };
    if repos.project_find_in_org(id, org_id).await?.is_none() {
        return Err(ApiError::not_found("project"));
    }
    if repos.project_has_tasks(id).await? || repos.project_has_time_entries(id).await? {
        return Err(ApiError::bad_request("project is still in use"));
    }
    repos.project_destroy(id).await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

async fn tags_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tags:view").await?;
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .tag_list_page(org_id, limit, offset)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(resources::tag_json).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn tags_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<TagStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "tags:create").await?;
    let repos = Repositories { db: &state.db };
    if repos.tag_name_exists(&body.name, org_id, None).await? {
        return Err(ApiError::bad_request("tag name already exists"));
    }
    let tag = repos.tag_insert(body.name.trim(), org_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::tag_json(&tag) })),
    ))
}

async fn tags_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<TagStoreBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tags:update").await?;
    let repos = Repositories { db: &state.db };
    if repos.tag_find_in_org(id, org_id).await?.is_none() {
        return Err(ApiError::not_found("tag"));
    }
    repos.tag_update_name(id, body.name.trim()).await?;
    Ok(Json(json!({ "updated": true })))
}

async fn tags_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tags:delete").await?;
    let repos = Repositories { db: &state.db };
    if repos.tag_find_in_org(id, org_id).await?.is_none() {
        return Err(ApiError::not_found("tag"));
    }
    if repos.tag_in_use(id, org_id).await? {
        return Err(ApiError::bad_request("tag is still in use"));
    }
    repos.tag_delete(id).await?;
    Ok(Json(json!({ "deleted": true })))
}

// ===========================================================================
// Tasks
// ===========================================================================

fn parse_optional_due(s: Option<&str>) -> Option<DateTime<Utc>> {
    let raw = s?.trim();
    if raw.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(18, 0, 0))
                .map(|n| Utc.from_utc_datetime(&n))
        })
}

async fn tasks_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<TaskIndexQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_perm(&state.db, auth.user.id, org_id, "tasks:view").await?;
    let vis = (!has_permission(&perms, "tasks:view:all")).then_some(auth.user.id);
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .task_list_page(
            org_id,
            q.project_id,
            q.get_filter_inbox(),
            q.get_filter_done(),
            q.status.as_deref(),
            vis,
            limit,
            offset,
        )
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(resources::task_json).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn tasks_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<TaskStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:create").await?;
    if let Some(mid) = body.assignee_id {
        let exists = members::Entity::find_by_id(mid)
            .filter(members::Column::OrganizationId.eq(org_id))
            .filter(members::Column::DeletedAt.is_null())
            .one(&state.db)
            .await?
            .is_some();
        if !exists {
            return Err(ApiError::bad_request("assignee not found in organization"));
        }
    }
    if let Some(pid) = body.parent_id {
        let repos = Repositories { db: &state.db };
        if repos.task_find_in_org(pid, org_id).await?.is_none() {
            return Err(ApiError::bad_request("parent task not found in organization"));
        }
    }
    let status = body
        .status
        .as_deref()
        .and_then(TaskStatus::parse)
        .unwrap_or(TaskStatus::Todo);
    let created = KejianBackend::new(state.db.clone(), &state.device_id)
        .create_task_with_gamification(
            org_id,
            body.name.trim(),
            body.project_id.flatten(),
            body.estimated_time.map(i64::from),
            body.estimate_minutes,
            status,
            body.priority.unwrap_or(0),
            body.assignee_id,
            body.parent_id,
            body.recurrence_rule.as_deref(),
            body.difficulty.as_deref(),
        )
        .await?;
    if let Some(due) = parse_optional_due(body.due_at.as_deref()) {
        let mut am: tasks::ActiveModel = created.clone().into();
        am = am.reset_all();
        am.due_at = Set(Some(due));
        let updated = am.update(&state.db).await?;
        publish_org_dirty(&state, org_id).await;
        return Ok((
            StatusCode::CREATED,
            Json(json!({ "data": resources::task_json(&updated) })),
        ));
    }
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::task_json(&created) })),
    ))
}

#[derive(Deserialize)]
struct QuickCaptureBody {
    text: String,
}

async fn tasks_quick_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<QuickCaptureBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:create").await?;
    let tz: chrono_tz::Tz = auth.user.timezone.parse().unwrap_or(chrono_tz::UTC);
    let now_utc = Utc::now();
    let offset = tz.offset_from_utc_datetime(&now_utc.naive_utc()).fix();
    let today = now_utc.with_timezone(&tz).date_naive();
    let parsed = parse_short_syntax(&body.text, &ParseContext::new(today, now_utc, offset));
    if parsed.title.trim().is_empty() {
        return Err(ApiError::bad_request("empty task title"));
    }
    let repos = Repositories { db: &state.db };
    let project_id = match parsed.project.as_deref() {
        Some(pname) => {
            let (projs, _) = repos.project_list_page(org_id, "false", None, 200, 0).await?;
            projs
                .into_iter()
                .find(|p| p.name.eq_ignore_ascii_case(pname))
                .map(|p| p.id)
        }
        None => None,
    };
    let created = KejianBackend::new(state.db.clone(), &state.device_id)
        .create_task(
            org_id,
            &parsed.title,
            project_id,
            parsed.estimate_minutes.map(|m| i64::from(m) * 60),
            parsed.estimate_minutes,
            TaskStatus::Todo,
            0,
            None,
            None,
        )
        .await?;
    let due_date = parsed.deadline.or(parsed.date);
    let final_task = if let Some(d) = due_date {
        let mut am: tasks::ActiveModel = created.into();
        am = am.reset_all();
        am.due_at = Set(d.and_hms_opt(18, 0, 0).map(|n| Utc.from_utc_datetime(&n)));
        am.update(&state.db).await?
    } else {
        created
    };
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::task_json(&final_task), "parsed": parsed })),
    ))
}

async fn tasks_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<TaskUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:update").await?;
    let repos = Repositories { db: &state.db };
    let task = repos
        .task_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("task"))?;
    let old_done = task.status_enum() == TaskStatus::Done;
    let mut requested_status: Option<TaskStatus> = None;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    if let Some(n) = body.name {
        am.name = Set(n.trim().to_string());
    }
    if let Some(is_done) = body.is_done {
        requested_status = Some(if is_done {
            TaskStatus::Done
        } else {
            TaskStatus::Todo
        });
    }
    if let Some(st_s) = body.status.as_deref()
        && let Some(st) = TaskStatus::parse(st_s)
    {
        requested_status = Some(st);
    }
    let transitioning_to_done = !old_done && requested_status == Some(TaskStatus::Done);
    if !transitioning_to_done
        && let Some(st) = requested_status
    {
        am.set_status(st);
    }
    if let Some(e) = body.estimated_time {
        am.estimated_time = Set(Some(i64::from(e)));
    }
    if let Some(e) = body.estimate_minutes {
        am.estimate_minutes = Set(Some(e));
    }
    if let Some(r) = body.remaining_minutes {
        am.remaining_minutes = Set(Some(r));
    }
    if let Some(p) = body.priority {
        am.priority = Set(p);
    }
    if let Some(a) = body.assignee_id {
        let exists = members::Entity::find_by_id(a)
            .filter(members::Column::OrganizationId.eq(org_id))
            .filter(members::Column::DeletedAt.is_null())
            .one(&state.db)
            .await?
            .is_some();
        if !exists {
            return Err(ApiError::bad_request("assignee not found in organization"));
        }
        am.assignee_id = Set(Some(a));
    }
    if let Some(p) = body.parent_id {
        if p == id || repos.task_find_in_org(p, org_id).await?.is_none() {
            return Err(ApiError::bad_request("invalid parent_id in organization"));
        }
        let mut cur = Some(p);
        let mut hops = 0usize;
        while let Some(aid) = cur {
            if hops >= 256 {
                return Err(ApiError::bad_request("parent_id hierarchy too deep"));
            }
            if aid == id {
                return Err(ApiError::bad_request("parent_id cycle detected"));
            }
            cur = repos
                .task_find_in_org(aid, org_id)
                .await?
                .and_then(|t| t.parent_id);
            hops += 1;
        }
        am.parent_id = Set(Some(p));
    }
    if let Some(d) = body.due_at.as_deref() {
        am.due_at = Set(parse_optional_due(Some(d)));
    }
    if let Some(k) = body.order_key {
        am.order_key = Set(Some(k));
    }
    if let Some(rr) = body.recurrence_rule {
        let norm = kejian_core::recurrence::normalize_recurrence_rule(rr.as_deref())?;
        am.recurrence_rule = Set(norm);
    }
    if let Some(diff) = body.difficulty {
        let norm = kejian_core::gamification::TaskDifficulty::normalize(Some(&diff))?;
        am.difficulty = Set(norm);
    }
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.sync_seq = Set(0);
    let mut updated = am.update(&state.db).await?;
    let mut spawned_json: Option<Value> = None;
    let mut gam_json: Option<Value> = None;
    if transitioning_to_done {
        let outcome = KejianBackend::new(state.db.clone(), &state.device_id)
            .complete_task_with_gamification(org_id, auth.user.id, id, TaskStatus::Done)
            .await?;
        updated = outcome.task;
        spawned_json = outcome.spawned_task.as_ref().map(resources::task_json);
        if outcome.delta_xp > 0 || outcome.delta_coins > 0 {
            gam_json = Some(json!({
                "delta_xp": outcome.delta_xp,
                "delta_coins": outcome.delta_coins,
                "leveled_up": outcome.leveled_up,
                "new_level": outcome.new_level,
            }));
        }
    }
    let new_done = updated.status_enum() == TaskStatus::Done;
    if new_done != old_done {
        let _ = sync_entity_back_to_notes_with_sync(
            &state.db,
            Some(&state.bus),
            &state.device_id,
            Some(auth.user.id),
            org_id,
            "task",
            id,
            EntityLineChange::TaskDone { done: new_done },
        )
        .await;
    }
    publish_org_dirty(&state, org_id).await;
    let mut resp = json!({ "data": resources::task_json(&updated) });
    if let Some(st) = spawned_json {
        resp["spawned_task"] = st;
    }
    if let Some(gj) = gam_json {
        resp["gamification"] = gj;
    }
    Ok(Json(resp))
}

#[derive(Deserialize)]
struct ScheduleBlockBody {
    scheduled_start: Option<String>,
    scheduled_end: Option<String>,
    schedule_pinned: Option<bool>,
}

async fn task_update_schedule_block(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ScheduleBlockBody>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:update").await?;
    let task = Repositories { db: &state.db }
        .task_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("task"))?;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.scheduled_start = Set(parse_optional_due(body.scheduled_start.as_deref()));
    am.scheduled_end = Set(parse_optional_due(body.scheduled_end.as_deref()));
    if let Some(pinned) = body.schedule_pinned {
        am.schedule_pinned = Set(pinned);
    }
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.sync_seq = Set(0);
    let updated = am.update(&state.db).await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": resources::task_json(&updated) })))
}

async fn tasks_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:delete").await?;
    let task = Repositories { db: &state.db }
        .task_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("task"))?;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.sync_seq = Set(0);
    am.update(&state.db).await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

// ===========================================================================
// Time entries / Running timers / Aggregate / Charts
// ===========================================================================

async fn time_entries_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<TimeEntryIndexQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    q.validate().map_err(ApiError::bad_request)?;
    let mut filter = q.filter();
    if !has_permission(&perms, "time-entries:view:all") {
        let member = find_user_member(&state.db, auth.user.id, org_id).await?;
        filter.member_id = Some(member.id);
    }
    let repos = Repositories { db: &state.db };
    let rows = repos
        .list_time_entries(org_id, &filter, q.get_limit(), q.get_offset())
        .await?;
    let total = repos.count_time_entries(org_id, &filter).await?;
    Ok(Json(json!({
        "data": rows.iter().map(resources::time_entry_json).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn time_entries_running(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let (running, lanes) = KejianBackend::new(state.db.clone(), &state.device_id)
        .running_timers_with_lanes(org_id, member.id)
        .await?;
    Ok(Json(json!({
        "data": running.iter().map(|e| {
            let mut v = resources::time_entry_json(e);
            v["lane"] = json!(lanes.get(&e.id).copied().unwrap_or(0));
            v
        }).collect::<Vec<_>>()
    })))
}

async fn time_entries_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<TimeEntryStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let caller_member = find_user_member(&state.db, auth.user.id, org_id).await?;
    if body.member_id != caller_member.id && !has_permission(&perms, "time-entries:create:all") {
        return Err(ApiError::forbidden("cannot create time entry for another member"));
    }
    let start = parse_utc_fixed(&body.start)
        .ok_or_else(|| ApiError::bad_request("invalid start format"))?;
    let end = match body.end.as_deref() {
        Some(e) => Some(parse_utc_fixed(e).ok_or_else(|| ApiError::bad_request("invalid end format"))?),
        None => None,
    };
    let color_clean = body.color.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(c) = color_clean
        && kejian_core::timeline_colors::normalize_hex_color(c).is_none()
    {
        return Err(ApiError::bad_request("invalid color format, expected #RRGGBB"));
    }
    let entry = KejianBackend::new(state.db.clone(), &state.device_id)
        .create_time_entry_with_color(
            org_id,
            auth.user.id,
            body.member_id,
            body.project_id,
            body.task_id,
            body.description.as_deref().unwrap_or(""),
            body.billable,
            body.tags.unwrap_or_default(),
            start,
            end,
            color_clean,
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::time_entry_json(&entry) })),
    ))
}

#[derive(Deserialize, Default)]
struct StartTimerBody {
    project_id: Option<Uuid>,
    task_id: Option<Uuid>,
    description: Option<String>,
    #[serde(default)]
    tags: Vec<Uuid>,
}

async fn time_entries_start(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<StartTimerBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let repos = Repositories { db: &state.db };
    if let Some(pid) = body.project_id
        && !repos.project_exists(pid, org_id, None).await?
    {
        return Err(ApiError::bad_request("project not found in organization"));
    }
    if let Some(tid) = body.task_id
        && repos.task_find_in_org(tid, org_id).await?.is_none()
    {
        return Err(ApiError::bad_request("task not found in organization"));
    }
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let entry = KejianBackend::new(state.db.clone(), &state.device_id)
        .start_timer(
            org_id,
            auth.user.id,
            member.id,
            body.project_id,
            body.task_id,
            body.description.as_deref().unwrap_or(""),
            Utc::now(),
            body.tags,
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::time_entry_json(&entry) })),
    ))
}

async fn time_entries_stop(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let entry = Repositories { db: &state.db }
        .time_entry_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("time entry"))?;
    if entry.user_id != auth.user.id && !has_permission(&perms, "time-entries:update:all") {
        return Err(ApiError::forbidden("cannot stop another user's timer"));
    }
    let stopped = KejianBackend::new(state.db.clone(), &state.device_id)
        .stop_timer(org_id, id, Some(Utc::now()))
        .await?;
    if let Some(end_n) = stopped.end_ {
        let secs = (end_n - stopped.start).num_seconds().max(0);
        let _ = KejianBackend::new(state.db.clone(), &state.device_id)
            .award_focus_for_entry(org_id, auth.user.id, stopped.start, end_n)
            .await;
        let _ = sync_entity_back_to_notes_with_sync(
            &state.db,
            Some(&state.bus),
            &state.device_id,
            Some(auth.user.id),
            org_id,
            "time_entry",
            id,
            EntityLineChange::TimeEntryDuration {
                range: TimeRange {
                    start: Utc.from_utc_datetime(&stopped.start),
                    end: Utc.from_utc_datetime(&end_n),
                },
                seconds: secs,
            },
        )
        .await;
    }
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": resources::time_entry_json(&stopped) })))
}

async fn time_entries_stop_all(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let running = backend
        .repos()
        .running_entries_of_member(org_id, member.id)
        .await?;
    let now = Utc::now();
    let mut stopped_ids = Vec::new();
    for e in running {
        if let Ok(s) = backend.stop_timer(org_id, e.id, Some(now)).await {
            stopped_ids.push(s.id);
        }
    }
    if !stopped_ids.is_empty() {
        publish_org_dirty(&state, org_id).await;
    }
    Ok(Json(json!({ "stopped": stopped_ids })))
}

async fn time_entries_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<TimeEntryUpdateBody>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let entry = Repositories { db: &state.db }
        .time_entry_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("time entry"))?;
    if entry.user_id != auth.user.id && !has_permission(&perms, "time-entries:update:all") {
        return Err(ApiError::forbidden("cannot update another user's entry"));
    }
    let start = match body.start.as_deref() {
        Some(s) => Some(parse_utc_fixed(s).ok_or_else(|| ApiError::bad_request("invalid start"))?),
        None => None,
    };
    let end = match body.end {
        Some(Some(ref e)) => Some(Some(
            parse_utc_fixed(e).ok_or_else(|| ApiError::bad_request("invalid end"))?,
        )),
        Some(None) => Some(None),
        None => None,
    };
    let color_patch: Option<Option<&str>> = match body.color.as_ref() {
        None => None,
        Some(None) => Some(None),
        Some(Some(c)) => {
            let trimmed = c.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if kejian_core::timeline_colors::normalize_hex_color(trimmed).is_none() {
                    return Err(ApiError::bad_request("invalid color format, expected #RRGGBB"));
                }
                Some(Some(trimmed))
            }
        }
    };
    let updated = KejianBackend::new(state.db.clone(), &state.device_id)
        .update_time_entry_with_color(
            org_id,
            id,
            body.member_id,
            body.project_id,
            body.task_id,
            start,
            end,
            body.billable,
            body.type_,
            body.description.flatten(),
            body.tags.flatten(),
            color_patch,
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": resources::time_entry_json(&updated) })))
}

async fn time_entries_update_multiple(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<kejian_core::requests::TimeEntryUpdateMultipleBody>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let mut seen = std::collections::HashSet::with_capacity(body.ids.len());
    let mut unique_ids = Vec::with_capacity(body.ids.len());
    for id in body.ids {
        if seen.insert(id) {
            unique_ids.push(id);
        }
    }
    if unique_ids.is_empty() || unique_ids.len() > 500 {
        return Err(ApiError::bad_request(
            "ids must contain between 1 and 500 unique time entry ids",
        ));
    }
    let ch = body.changes;
    let color_patch: Option<Option<&str>> = match ch.color.as_ref() {
        None => None,
        Some(None) => Some(None),
        Some(Some(c)) => {
            let trimmed = c.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if kejian_core::timeline_colors::normalize_hex_color(trimmed).is_none() {
                    return Err(ApiError::bad_request(
                        "invalid color format, expected #RRGGBB",
                    ));
                }
                Some(Some(trimmed))
            }
        }
    };
    let repos = Repositories { db: &state.db };
    let can_update_all = has_permission(&perms, "time-entries:update:all");
    for &id in &unique_ids {
        let entry = repos
            .time_entry_find_in_org(id, org_id)
            .await?
            .ok_or_else(|| ApiError::not_found("time entry"))?;
        if entry.user_id != auth.user.id && !can_update_all {
            return Err(ApiError::forbidden("cannot update another user's entry"));
        }
    }
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let updated_models = backend
        .update_time_entries_multiple_with_color(
            org_id,
            &unique_ids,
            ch.member_id,
            ch.project_id,
            ch.task_id,
            ch.billable,
            ch.type_,
            ch.description.flatten(),
            ch.tags.flatten(),
            color_patch,
        )
        .await?;
    let updated_rows: Vec<Value> = updated_models
        .iter()
        .map(resources::time_entry_json)
        .collect();
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({
        "updated": updated_rows.len(),
        "data": updated_rows,
    })))
}

async fn time_entries_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let entry = Repositories { db: &state.db }
        .time_entry_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("time entry"))?;
    if entry.user_id != auth.user.id && !has_permission(&perms, "time-entries:delete:all") {
        return Err(ApiError::forbidden("cannot delete another user's entry"));
    }
    KejianBackend::new(state.db.clone(), &state.device_id)
        .delete_time_entry(org_id, id)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

async fn time_entries_aggregate(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<TimeEntryAggregateQuery>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    q.validate().map_err(ApiError::bad_request)?;
    let mut filter = q.filter();
    if !has_permission(&perms, "time-entries:view:all") {
        let member = find_user_member(&state.db, auth.user.id, org_id).await?;
        filter.member_id = Some(member.id);
    }
    let org = Repositories { db: &state.db }
        .find_organization(org_id)
        .await?;
    let show_rate = has_permission(&perms, "billing") || org.employees_can_see_billable_rates;
    let group1 = q.group.as_deref().and_then(AggType::from_value);
    let group2 = q.sub_group.as_deref().and_then(AggType::from_value);
    let week_start = WeekdayEnum::from_value(&auth.user.week_start).unwrap_or(WeekdayEnum::Monday);
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let cumulative = backend
        .aggregate(
            org_id,
            &filter,
            group1,
            group2,
            &auth.user.timezone,
            week_start,
            q.get_fill_gaps(),
            filter.start.zip(filter.end),
            show_rate,
        )
        .await?;
    let dual = backend
        .aggregate_dual(
            org_id,
            &filter,
            group1,
            group2,
            &auth.user.timezone,
            week_start,
            show_rate,
        )
        .await?;
    Ok(Json(json!({
        "data": kejian_core::aggregation::top_level_value(&cumulative),
        "dual": dual,
    })))
}

async fn charts_overview(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let repos = Repositories { db: &state.db };
    let now = Utc::now().naive_utc();
    let week_start = now - chrono::Duration::days(7);
    let weekly = repos
        .weekly_project_overview(auth.user.id, org_id, week_start, now)
        .await?;
    let latest_tasks = repos.latest_tasks(auth.user.id, org_id).await?;
    let team = repos.latest_team_activity(org_id).await?;
    Ok(Json(json!({
        "weekly_projects": weekly.into_iter().map(|(pid, secs)| json!({"project_id": pid, "seconds": secs})).collect::<Vec<_>>(),
        "latest_tasks": latest_tasks.into_iter().map(|(t, p)| json!({"task": resources::task_json(&t), "project_name": p.map(|x| x.name)})).collect::<Vec<_>>(),
        "team_activity": team.into_iter().map(|(m, u, e)| json!({"member_id": m.id, "name": u.name, "entry": resources::time_entry_json(&e)})).collect::<Vec<_>>(),
    })))
}

// ===========================================================================
// Reports & Public Reports (X-Api-Key)
// ===========================================================================

async fn reports_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "reports:view").await?;
    let (limit, offset) = q.limit_offset();
    let (rows, total) = Repositories { db: &state.db }
        .report_list_page(org_id, limit, offset)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(|r| resources::report_json(r, &format!("/api/v1/public/reports/{}", r.id))).collect::<Vec<_>>(),
        "total": total,
    })))
}

async fn reports_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<ReportStoreBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "reports:create").await?;
    let props = Repositories::report_properties_from_body(
        &body.properties,
        &auth.user.week_start,
        &auth.user.timezone,
    )?;
    let public_until = body
        .public_until
        .as_deref()
        .and_then(parse_utc_fixed)
        .map(|d| d.naive_utc());
    let report = Repositories { db: &state.db }
        .report_insert(
            org_id,
            body.name.trim(),
            body.description.as_deref(),
            body.is_public,
            public_until,
            props,
        )
        .await?;
    let url = format!("/api/v1/public/reports/{}", report.id);
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::detailed_report_json(&report, &url) })),
    ))
}

async fn reports_get(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "reports:view").await?;
    let report = Repositories { db: &state.db }
        .report_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("report"))?;
    let url = format!("/api/v1/public/reports/{}", report.id);
    Ok(Json(json!({ "data": resources::detailed_report_json(&report, &url) })))
}

async fn reports_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "reports:delete").await?;
    let report = Repositories { db: &state.db }
        .report_find_in_org(id, org_id)
        .await?
        .ok_or_else(|| ApiError::not_found("report"))?;
    let mut am: reports::ActiveModel = report.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "deleted": true })))
}

async fn public_report_get(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let report = reports::Entity::find_by_id(id)
        .filter(reports::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("report"))?;
    if !report.is_public {
        return Err(ApiError::not_found("report"));
    }
    if let Some(until) = report.public_until
        && until < Utc::now().naive_utc()
    {
        return Err(ApiError::not_found("report expired"));
    }
    let provided = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| q.get("X-Api-Key").map(String::as_str))
        .unwrap_or("");
    let expected = report.share_secret.as_deref().unwrap_or("");
    if expected.is_empty() || !constant_time_eq(provided, expected) {
        return Err(ApiError::unauthorized());
    }
    Ok(Json(json!({
        "data": resources::detailed_report_json(&report, &format!("/api/v1/public/reports/{}", report.id)),
    })))
}

// ===========================================================================
// Dependencies (DAG cycle -> 400) / Calendars / Leaves / Fixed Events
// ===========================================================================

#[derive(Deserialize)]
struct DepCreateBody {
    #[serde(default = "default_task_type")]
    predecessor_type: String,
    predecessor_id: Uuid,
    #[serde(default = "default_task_type")]
    successor_type: String,
    successor_id: Uuid,
    #[serde(default = "default_fs")]
    dep_type: String,
    #[serde(default)]
    lag_minutes: i32,
}

fn default_task_type() -> String {
    "task".into()
}
fn default_fs() -> String {
    "FS".into()
}

async fn deps_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = KejianBackend::new(state.db.clone(), &state.device_id)
        .list_dependencies(org_id)
        .await?;
    Ok(Json(json!({
        "data": rows.into_iter().map(|d| json!({
            "id": d.id,
            "predecessor_type": d.predecessor_type,
            "predecessor_id": d.predecessor_id,
            "successor_type": d.successor_type,
            "successor_id": d.successor_id,
            "dep_type": d.dep_type,
            "lag_minutes": d.lag_minutes,
        })).collect::<Vec<_>>()
    })))
}

async fn deps_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<DepCreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:update").await?;
    let repos = Repositories { db: &state.db };
    for (nt, nid) in [
        (body.predecessor_type.as_str(), body.predecessor_id),
        (body.successor_type.as_str(), body.successor_id),
    ] {
        let valid = match nt {
            "task" => repos.task_find_in_org(nid, org_id).await?.is_some(),
            "project" => repos.project_exists(nid, org_id, None).await?,
            _ => return Err(ApiError::bad_request(format!("unsupported node type: {nt}"))),
        };
        if !valid {
            return Err(ApiError::bad_request("dependency node not found in organization"));
        }
    }
    let dep_type = match body.dep_type.to_ascii_uppercase().as_str() {
        "SS" => DepType::Ss,
        "FF" => DepType::Ff,
        "SF" => DepType::Sf,
        _ => DepType::Fs,
    };
    let created = KejianBackend::new(state.db.clone(), &state.device_id)
        .add_dependency(
            org_id,
            NodeRef::new(&body.predecessor_type, body.predecessor_id),
            NodeRef::new(&body.successor_type, body.successor_id),
            dep_type,
            body.lag_minutes,
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": created.id, "dep_type": created.dep_type })),
    ))
}

async fn deps_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:update").await?;
    KejianBackend::new(state.db.clone(), &state.device_id)
        .remove_dependency(org_id, id)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

#[derive(Deserialize)]
struct CalendarBody {
    member_id: Option<Uuid>,
    name: String,
    #[serde(default = "default_tz")]
    timezone: String,
    #[serde(default = "default_mask")]
    workdays_mask: i32,
    #[serde(default = "default_shift_start")]
    shift_start: String,
    #[serde(default = "default_shift_end")]
    shift_end: String,
    #[serde(default = "default_cap")]
    capacity_percent: i32,
}
fn default_tz() -> String {
    "UTC".into()
}
fn default_mask() -> i32 {
    31
}
fn default_shift_start() -> String {
    "09:00".into()
}
fn default_shift_end() -> String {
    "18:00".into()
}
fn default_cap() -> i32 {
    100
}

async fn calendars_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = resource_calendars::Entity::find()
        .filter(resource_calendars::Column::OrganizationId.eq(org_id))
        .filter(resource_calendars::Column::DeletedAt.is_null())
        .all(&state.db)
        .await?;
    Ok(Json(json!({
        "data": rows.into_iter().map(|c| json!({
            "id": c.id, "member_id": c.member_id, "name": c.name, "timezone": c.timezone,
            "workdays_mask": c.workdays_mask, "shift_start": c.shift_start, "shift_end": c.shift_end,
            "capacity_percent": c.capacity_percent,
        })).collect::<Vec<_>>()
    })))
}

async fn calendars_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<CalendarBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:update").await?;
    let now = Utc::now().naive_utc();
    let row = resource_calendars::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org_id),
        member_id: Set(body.member_id),
        name: Set(body.name.trim().to_string()),
        timezone: Set(body.timezone),
        workdays_mask: Set(body.workdays_mask.clamp(0, 127)),
        shift_start: Set(body.shift_start),
        shift_end: Set(body.shift_end),
        capacity_percent: Set(body.capacity_percent.clamp(1, 100)),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": row.id }))))
}

async fn calendars_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:update").await?;
    let row = resource_calendars::Entity::find_by_id(id)
        .filter(resource_calendars::Column::OrganizationId.eq(org_id))
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("resource calendar"))?;
    let mut am: resource_calendars::ActiveModel = row.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "deleted": true })))
}

#[derive(Deserialize)]
struct LeaveBody {
    member_id: Uuid,
    start: String,
    end: String,
    reason: Option<String>,
}

async fn leaves_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = member_leaves::Entity::find()
        .filter(member_leaves::Column::OrganizationId.eq(org_id))
        .filter(member_leaves::Column::DeletedAt.is_null())
        .all(&state.db)
        .await?;
    Ok(Json(json!({
        "data": rows.into_iter().map(|l| json!({
            "id": l.id, "member_id": l.member_id, "start": l.start.to_rfc3339(),
            "end": l.end.to_rfc3339(), "reason": l.reason,
        })).collect::<Vec<_>>()
    })))
}

async fn leaves_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<LeaveBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let target = members::Entity::find_by_id(body.member_id)
        .filter(members::Column::OrganizationId.eq(org_id))
        .filter(members::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::bad_request("member not found in organization"))?;
    if target.user_id != auth.user.id
        && !kejian_core::permissions::has_permission(&perms, "organizations:update")
    {
        return Err(ApiError::forbidden("cannot create leave for another member"));
    }
    let start = parse_optional_due(Some(&body.start))
        .ok_or_else(|| ApiError::bad_request("invalid start"))?;
    let end = parse_optional_due(Some(&body.end))
        .ok_or_else(|| ApiError::bad_request("invalid end"))?;
    if end <= start {
        return Err(ApiError::bad_request("end must be after start"));
    }
    let now = Utc::now().naive_utc();
    let row = member_leaves::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org_id),
        member_id: Set(body.member_id),
        start: Set(start),
        end: Set(end),
        reason: Set(body.reason),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": row.id }))))
}

async fn leaves_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let row = member_leaves::Entity::find_by_id(id)
        .filter(member_leaves::Column::OrganizationId.eq(org_id))
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("member leave"))?;
    let target = members::Entity::find_by_id(row.member_id)
        .filter(members::Column::OrganizationId.eq(org_id))
        .one(&state.db)
        .await?;
    let is_own = target.is_some_and(|m| m.user_id == auth.user.id);
    if !is_own && !kejian_core::permissions::has_permission(&perms, "organizations:update") {
        return Err(ApiError::forbidden("cannot delete another member's leave"));
    }
    let mut am: member_leaves::ActiveModel = row.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "deleted": true })))
}

#[derive(Deserialize)]
struct FixedEventBody {
    member_id: Option<Uuid>,
    title: String,
    start: String,
    end: String,
    category: Option<String>,
}

async fn fixed_events_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = fixed_events::Entity::find()
        .filter(fixed_events::Column::OrganizationId.eq(org_id))
        .filter(fixed_events::Column::DeletedAt.is_null())
        .all(&state.db)
        .await?;
    Ok(Json(json!({
        "data": rows.into_iter().map(|f| json!({
            "id": f.id, "member_id": f.member_id, "title": f.title,
            "start": f.start.to_rfc3339(), "end": f.end.to_rfc3339(), "category": f.category,
        })).collect::<Vec<_>>()
    })))
}

async fn fixed_events_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<FixedEventBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let is_admin = kejian_core::permissions::has_permission(&perms, "organizations:update");
    match body.member_id {
        None => {
            if !is_admin {
                return Err(ApiError::forbidden(
                    "only org admin can create org-wide fixed events",
                ));
            }
        }
        Some(mid) => {
            let target = members::Entity::find_by_id(mid)
                .filter(members::Column::OrganizationId.eq(org_id))
                .filter(members::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .ok_or_else(|| ApiError::bad_request("member not found in organization"))?;
            if target.user_id != auth.user.id && !is_admin {
                return Err(ApiError::forbidden(
                    "cannot create fixed event for another member",
                ));
            }
        }
    }
    let start = parse_optional_due(Some(&body.start))
        .ok_or_else(|| ApiError::bad_request("invalid start"))?;
    let end = parse_optional_due(Some(&body.end))
        .ok_or_else(|| ApiError::bad_request("invalid end"))?;
    if end <= start {
        return Err(ApiError::bad_request("end must be after start"));
    }
    let now = Utc::now().naive_utc();
    let row = fixed_events::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org_id),
        member_id: Set(body.member_id),
        title: Set(body.title.trim().to_string()),
        start: Set(start),
        end: Set(end),
        category: Set(body.category),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": row.id }))))
}

async fn fixed_events_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let perms = require_org_member(&state.db, auth.user.id, org_id).await?;
    let is_admin = kejian_core::permissions::has_permission(&perms, "organizations:update");
    let row = fixed_events::Entity::find_by_id(id)
        .filter(fixed_events::Column::OrganizationId.eq(org_id))
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("fixed event"))?;
    match row.member_id {
        None if !is_admin => {
            return Err(ApiError::forbidden(
                "only org admin can delete org-wide fixed events",
            ));
        }
        Some(mid) if !is_admin => {
            let target = members::Entity::find_by_id(mid)
                .filter(members::Column::OrganizationId.eq(org_id))
                .one(&state.db)
                .await?;
            if !target.is_some_and(|m| m.user_id == auth.user.id) {
                return Err(ApiError::forbidden(
                    "cannot delete another member's fixed event",
                ));
            }
        }
        _ => {}
    }
    let mut am: fixed_events::ActiveModel = row.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Json(json!({ "deleted": true })))
}

// ===========================================================================
// Notes + D13
// ===========================================================================

fn note_json(n: &notes::Model) -> Value {
    json!({
        "id": n.id,
        "organization_id": n.organization_id,
        "author_id": n.author_id,
        "visibility": n.visibility,
        "title": n.title,
        "slug": n.slug,
        "format": n.format,
        "body": n.body,
        "project_id": n.project_id,
        "task_id": n.task_id,
        "time_entry_id": n.time_entry_id,
        "pinned": n.pinned,
        "archived": n.archived,
        "tags": n.tags_list(),
        "auto_extract_tasks": n.auto_extract_tasks,
        "sync_seq": n.sync_seq,
        "sync_version": n.sync_version,
        "updated_at": n.updated_at.map(|d| d.to_string()),
    })
}

async fn notes_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = NotesService::new(state.db.clone())
        .list_notes(org_id, auth.user.id, false)
        .await?;
    Ok(Json(json!({
        "data": rows.iter().map(note_json).collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
struct NoteSearchQuery {
    q: String,
    limit: Option<u64>,
}

async fn notes_search(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Query(q): Query<NoteSearchQuery>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let hits = NotesService::new(state.db.clone())
        .search_notes(org_id, auth.user.id, &q.q, q.limit.unwrap_or(50).clamp(1, 200))
        .await?;
    Ok(Json(json!({
        "data": hits.into_iter().map(|h| json!({
            "id": h.id, "title": h.title, "snippet": h.snippet, "pinyin": h.pinyin,
        })).collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
struct NoteCreateBody {
    title: String,
    #[serde(default)]
    body: String,
    visibility: Option<String>,
    project_id: Option<Uuid>,
    task_id: Option<Uuid>,
    time_entry_id: Option<Uuid>,
    #[serde(default)]
    tags: Vec<String>,
    auto_extract_tasks: Option<bool>,
}

async fn notes_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<NoteCreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let repos = Repositories { db: &state.db };
    if let Some(pid) = body.project_id
        && !repos.project_exists(pid, org_id, None).await?
    {
        return Err(ApiError::bad_request("project not found in organization"));
    }
    if let Some(tid) = body.task_id
        && repos.task_find_in_org(tid, org_id).await?.is_none()
    {
        return Err(ApiError::bad_request("task not found in organization"));
    }
    if let Some(eid) = body.time_entry_id
        && repos.time_entry_find_in_org(eid, org_id).await?.is_none()
    {
        return Err(ApiError::bad_request("time entry not found in organization"));
    }
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let vis = match body.visibility.as_deref() {
        Some("org") => NoteVisibility::Org,
        _ => NoteVisibility::Private,
    };
    let created = NotesService::new(state.db.clone())
        .create_note(NewNote {
            organization_id: org_id,
            author_id: auth.user.id,
            visibility: vis,
            title: body.title.trim().to_string(),
            format: NoteFormat::Markdown,
            body: String::new(),
            project_id: body.project_id,
            task_id: body.task_id,
            time_entry_id: body.time_entry_id,
            parent_note_id: None,
            tags: body.tags,
            auto_extract_tasks: body.auto_extract_tasks.unwrap_or(true),
            device_id: Some(state.device_id.clone()),
        })
        .await?;
    let (final_note, _) = save_note_with_d13(
        &state.db,
        &state.device_id,
        org_id,
        created.id,
        &body.body,
        "初始创建",
        auth.user.id,
        member.id,
        &auth.user.timezone,
    )
    .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": note_json(&final_note) })),
    ))
}

async fn notes_get(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let note = NotesService::new(state.db.clone())
        .get_note(org_id, id)
        .await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let refs = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
        .filter(note_entity_refs::Column::NoteId.eq(id))
        .filter(note_entity_refs::Column::DeletedAt.is_null())
        .all(&state.db)
        .await?;
    let mut data = note_json(&note);
    data["refs"] = json!(refs.into_iter().map(|r| json!({
        "anchor_id": r.anchor_id, "entity_type": r.entity_type, "entity_id": r.entity_id,
    })).collect::<Vec<_>>());
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
struct NoteUpdateBody {
    title: Option<String>,
    body: Option<String>,
    summary: Option<String>,
    pinned: Option<bool>,
    archived: Option<bool>,
    auto_extract_tasks: Option<bool>,
    tags: Option<Vec<String>>,
}

async fn notes_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<NoteUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    if body.title.is_some()
        || body.pinned.is_some()
        || body.archived.is_some()
        || body.auto_extract_tasks.is_some()
        || body.tags.is_some()
    {
        svc.update_meta(
            org_id,
            id,
            body.title,
            body.pinned,
            body.archived,
            body.auto_extract_tasks,
            body.tags,
        )
        .await?;
    }
    let updated = if let Some(new_body) = body.body {
        let (n, _) = save_note_with_d13(
            &state.db,
            &state.device_id,
            org_id,
            id,
            &new_body,
            body.summary.as_deref().unwrap_or("API 保存"),
            auth.user.id,
            member.id,
            &auth.user.timezone,
        )
        .await?;
        n
    } else {
        svc.get_note(org_id, id).await?
    };
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": note_json(&updated) })))
}

async fn notes_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    svc.soft_delete_note(org_id, id).await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

async fn notes_revisions(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let revs = svc.list_revisions(org_id, id).await?;
    Ok(Json(json!({
        "data": revs.into_iter().map(|r| json!({
            "id": r.id, "summary": r.summary, "author_id": r.author_id,
            "created_at": r.created_at.map(|d| d.to_string()),
        })).collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
struct RevDiffQuery {
    older: Uuid,
    newer: Uuid,
}

async fn notes_revision_diff(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Query(q): Query<RevDiffQuery>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let diff = svc.revision_diff(org_id, id, q.older, q.newer).await?;
    Ok(Json(json!({
        "added": diff.added,
        "removed": diff.removed,
        "lines": diff.lines.into_iter().map(|l| json!({
            "kind": match l.kind {
                kejian_notes::DiffKind::Same => "same",
                kejian_notes::DiffKind::Added => "added",
                kejian_notes::DiffKind::Removed => "removed",
            },
            "text": l.text,
        })).collect::<Vec<_>>(),
    })))
}

async fn notes_revision_restore(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id, rev_id)): Path<(Uuid, Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let restored = svc.restore_revision(org_id, id, rev_id, auth.user.id).await?;
    Ok(Json(json!({ "data": note_json(&restored) })))
}

async fn notes_backlinks(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let links = svc.backlinks(org_id, id).await?;
    Ok(Json(json!({
        "data": links.into_iter().filter(|n| can_view_note(n, auth.user.id)).map(|n| json!({
            "id": n.id, "title": n.title,
        })).collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
struct AutoExtractBody {
    auto_extract_tasks: bool,
}

async fn notes_toggle_auto_extract(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<AutoExtractBody>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let updated = svc
        .update_meta(org_id, id, None, None, None, Some(body.auto_extract_tasks), None)
        .await?;
    Ok(Json(json!({ "data": note_json(&updated) })))
}

async fn notes_sync_directives(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org_id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let (updated, outcome) = save_note_with_d13(
        &state.db,
        &state.device_id,
        org_id,
        id,
        &note.body,
        "D13 同步",
        auth.user.id,
        member.id,
        &auth.user.timezone,
    )
    .await?;
    Ok(Json(json!({
        "data": note_json(&updated),
        "created_tasks": outcome.created_tasks,
        "created_time_entries": outcome.created_time_entries,
        "updated": outcome.updated,
        "unbound": outcome.unbound,
    })))
}

#[derive(Deserialize, Default)]
struct NoteStartTimerBody {
    task_id: Option<Uuid>,
    description: Option<String>,
}

async fn notes_start_timer(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<NoteStartTimerBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let member = find_user_member(&state.db, auth.user.id, org_id).await?;
    let note = NotesService::new(state.db.clone())
        .get_note(org_id, id)
        .await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let desc = body.description.unwrap_or_else(|| note.title.clone());
    let entry = KejianBackend::new(state.db.clone(), &state.device_id)
        .start_timer(
            org_id,
            auth.user.id,
            member.id,
            note.project_id,
            body.task_id.or(note.task_id),
            &desc,
            Utc::now(),
            Vec::new(),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::time_entry_json(&entry) })),
    ))
}

async fn notes_upload_image(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let (url, mime) =
        kejian_notes::image_store::save_note_image(&state.storage, org_id, &body)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "url": url,
            "mime": mime,
            "bytes": body.len(),
        })),
    ))
}

async fn notes_put_named_image(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, filename)): Path<(Uuid, String)>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let (url, mime) = kejian_notes::image_store::save_note_image_with_name(
        &state.storage,
        org_id,
        &filename,
        &body,
    )?;
    Ok((
        StatusCode::OK,
        Json(json!({
            "url": url,
            "mime": mime,
            "bytes": body.len(),
        })),
    ))
}

async fn notes_get_named_image(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, filename)): Path<(Uuid, String)>,
) -> ApiResult<Response> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    if !kejian_notes::image_store::is_safe_note_image_filename(&filename) {
        return Err(ApiError::bad_request("invalid image filename"));
    }
    let rel = format!("{org_id}/notes/{filename}");
    let resolved = match resolve_storage_hardened(&state.storage, "local", &rel) {
        Ok(p) => p,
        Err(code) => {
            return Ok((
                code,
                Json(json!({ "code": code.as_u16(), "error": "access denied" })),
            )
                .into_response());
        }
    };
    let bytes = match tokio::fs::read(&resolved).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(json!({ "code": 404, "error": "image not found" })),
            )
                .into_response());
        }
        Err(e) => {
            return Err(ApiError::internal(format!("read note image failed: {e}")));
        }
    };
    let mime = match filename.rsplit_once('.').map(|(_, e)| e) {
        Some("png") => "image/png",
        Some("jpg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    };
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        bytes,
    )
        .into_response())
}

async fn notes_put_named_attachment(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, filename)): Path<(Uuid, String)>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let (url, mime) = kejian_notes::image_store::save_note_attachment_with_name(
        &state.storage,
        org_id,
        &filename,
        &body,
    )?;
    Ok((
        StatusCode::OK,
        Json(json!({
            "url": url,
            "mime": mime,
            "bytes": body.len(),
        })),
    ))
}

async fn notes_get_named_attachment(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, filename)): Path<(Uuid, String)>,
) -> ApiResult<Response> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    if !kejian_notes::image_store::is_safe_note_attachment_filename(&filename) {
        return Err(ApiError::bad_request("invalid attachment filename"));
    }
    let rel = format!("{org_id}/attachments/{filename}");
    let resolved = match resolve_storage_hardened(&state.storage, "local", &rel) {
        Ok(p) => p,
        Err(code) => {
            return Ok((
                code,
                Json(json!({ "code": code.as_u16(), "error": "access denied" })),
            )
                .into_response());
        }
    };
    let bytes = match tokio::fs::read(&resolved).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(json!({ "code": 404, "error": "attachment not found" })),
            )
                .into_response());
        }
        Err(e) => {
            return Err(ApiError::internal(format!("read note attachment failed: {e}")));
        }
    };
    let ext = filename.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let mime = kejian_notes::image_store::attachment_mime_for_ext(ext);
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment"),
            ),
        ],
        bytes,
    )
        .into_response())
}

async fn notes_export_md(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Response> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let note = NotesService::new(state.db.clone())
        .get_note(org_id, id)
        .await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let md = export_note_md(&note);
    let safe_slug = note
        .slug
        .as_deref()
        .unwrap_or("note")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>();
    let fname = if safe_slug.is_empty() { "note" } else { &safe_slug };
    let mut resp = (StatusCode::OK, md).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{fname}.md\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

// ===========================================================================
// Schedule
// ===========================================================================

async fn schedule_preview(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let store = DbScheduleStore::new(
        state.db.clone(),
        state.bus.clone(),
        state.device_id.clone(),
        Some(auth.user.id),
        auth.user.timezone.clone(),
    );
    use kejian_sched::ScheduleStore;
    let req = store.load_request(org_id).await?;
    let preview = Scheduler::preview(&req)?;
    Ok(Json(serde_json::to_value(preview).unwrap_or_else(|_| json!({}))))
}

async fn schedule_apply(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:update").await?;
    let mut store = DbScheduleStore::new(
        state.db.clone(),
        state.bus.clone(),
        state.device_id.clone(),
        Some(auth.user.id),
        auth.user.timezone.clone(),
    );
    use kejian_sched::ScheduleStore;
    let req = store.load_request(org_id).await?;
    let preview = Scheduler::preview(&req)?;
    let applied = Scheduler::apply(&mut store, org_id, &preview).await?;
    Ok(Json(json!({ "applied": applied, "preview": preview })))
}

async fn schedule_export_proj(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Response> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let store = DbScheduleStore::new(
        state.db.clone(),
        state.bus.clone(),
        state.device_id.clone(),
        Some(auth.user.id),
        auth.user.timezone.clone(),
    );
    use kejian_sched::ScheduleStore;
    let req = store.load_request(org_id).await?;
    let proj_text = export_proj(&req);
    let mut resp = (StatusCode::OK, proj_text).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"schedule.proj\""),
    );
    Ok(resp)
}

// ===========================================================================
// Import / Export (DefaultBodyLimit 64 MiB applied at router level)
// ===========================================================================

#[derive(Deserialize, Default)]
struct ImportQuery {
    organization_id: Option<Uuid>,
    kind: Option<String>,
    dry_run: Option<bool>,
}

#[derive(Deserialize)]
struct ImportJsonBody {
    organization_id: Option<Uuid>,
    kind: String,
    #[serde(default)]
    dry_run: bool,
    content_base64: Option<String>,
    path: Option<String>,
}

async fn import_data(
    State(state): State<ServerState>,
    auth: AuthUser,
    headers: HeaderMap,
    Query(q): Query<ImportQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (org_id_opt, kind_str, dry_run, payload_bytes) = if ct.contains("application/json") {
        let parsed: ImportJsonBody = serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("invalid json: {e}")))?;
        if parsed.path.is_some() {
            return Err(ApiError::forbidden(
                "HTTP import accepts uploaded bytes only; use CLI for local paths",
            ));
        }
        let b64 = parsed
            .content_base64
            .ok_or_else(|| ApiError::bad_request("content_base64 is required"))?;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| ApiError::bad_request(format!("invalid base64: {e}")))?;
        (parsed.organization_id.or(q.organization_id), parsed.kind, parsed.dry_run, raw)
    } else {
        let k = q
            .kind
            .ok_or_else(|| ApiError::bad_request("kind query param required"))?;
        (q.organization_id, k, q.dry_run.unwrap_or(false), body.to_vec())
    };

    let org_id = match org_id_opt {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_perm(&state.db, auth.user.id, org_id, "import").await?;
    let kind = ImportKind::parse(&kind_str)
        .ok_or_else(|| ApiError::bad_request(format!("unknown import kind: {kind_str}")))?;
    let opts = ImportOptions {
        organization_id: org_id,
        actor_user_id: auth.user.id,
        dry_run,
        storage: Some((*state.storage).clone()),
    };
    let summary = kejian_import::run_import_bytes(&state.db, kind, &payload_bytes, &opts).await?;
    Ok(Json(json!({ "summary": summary })))
}

#[derive(Deserialize, Default)]
struct ExportQuery {
    organization_id: Option<Uuid>,
}

async fn export_solidtime(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<ExportQuery>,
) -> ApiResult<Response> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_perm(&state.db, auth.user.id, org_id, "export").await?;
    let zip_bytes = kejian_import::export_solidtime_zip(&state.db, org_id).await?;
    let mut resp = (StatusCode::OK, zip_bytes).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"solidtime-export.zip\""),
    );
    Ok(resp)
}

async fn export_csv(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<ExportQuery>,
) -> ApiResult<Response> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_perm(&state.db, auth.user.id, org_id, "export").await?;
    let csv = kejian_import::export_detailed_csv(&state.db, org_id).await?;
    let mut resp = (StatusCode::OK, csv).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"detailed-entries.csv\""),
    );
    Ok(resp)
}

// ===========================================================================
// AI
// ===========================================================================

#[derive(Deserialize, Default)]
struct OrgQueryOpt {
    organization_id: Option<Uuid>,
}

async fn ai_providers_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<OrgQueryOpt>,
) -> ApiResult<Json<Value>> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let providers = ai_bridge::list_providers(&state.db, org_id, auth.user.id).await?;
    Ok(Json(json!({ "data": providers })))
}

async fn ai_providers_upsert(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<UpsertProviderInput>,
) -> ApiResult<Json<Value>> {
    let org_id = match input.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:update").await?;
    let view = ai_bridge::upsert_provider(
        &state.db,
        org_id,
        auth.user.id,
        &state.device_id,
        input,
    )
    .await?;
    Ok(Json(json!({ "data": view })))
}

async fn ai_chat(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(mut req): Json<ChatRequest>,
) -> ApiResult<Json<Value>> {
    // 强制绑定调用者真实 user_id，防止伪造身份
    req.user_id = auth.user.id;
    require_org_member(&state.db, auth.user.id, req.organization_id).await?;
    let resp = ai_bridge::chat(&state, req).await?;
    Ok(Json(serde_json::to_value(resp).unwrap_or_else(|_| json!({}))))
}

async fn ai_pending_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<OrgQueryOpt>,
) -> ApiResult<Json<Value>> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let pending = ai_bridge::list_pending_actions(&state.db, org_id, auth.user.id).await?;
    Ok(Json(json!({ "data": pending })))
}

async fn ai_pending_approve(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<OrgQueryOpt>,
) -> ApiResult<Json<Value>> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let action = ai_bridge::approve_pending_action(&state, org_id, auth.user.id, id).await?;
    Ok(Json(json!({ "data": action })))
}

async fn ai_pending_reject(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<OrgQueryOpt>,
) -> ApiResult<Json<Value>> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let action = ai_bridge::reject_pending_action(&state, org_id, auth.user.id, id).await?;
    Ok(Json(json!({ "data": action })))
}

// ===========================================================================
// Settings (local vs synced, redact secrets!)
// ===========================================================================

fn is_secret_setting_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("token") || k.contains("secret") || k.contains("api_key") || k.contains("password")
}

async fn settings_get(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(q): Query<OrgQueryOpt>,
) -> ApiResult<Json<Value>> {
    let org_id = match q.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = settings::Entity::find()
        .filter(settings::Column::DeletedAt.is_null())
        .filter(settings::Column::OrganizationId.eq(org_id))
        .all(&state.db)
        .await?;
    let data: Vec<Value> = rows
        .into_iter()
        .map(|s| {
            let redacted = is_secret_setting_key(&s.key);
            json!({
                "id": s.id,
                "key": s.key,
                "scope": s.scope,
                "organization_id": s.organization_id,
                "value": if redacted { json!("***REDACTED***") } else { s.value_json },
                "redacted": redacted,
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

#[derive(Deserialize)]
struct SettingPutBody {
    organization_id: Option<Uuid>,
    key: String,
    scope: String, // "local" | "synced"
    value: Value,
}

async fn settings_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(body): Json<SettingPutBody>,
) -> ApiResult<Json<Value>> {
    if !matches!(body.scope.as_str(), "local" | "synced") {
        return Err(ApiError::bad_request("scope must be local or synced"));
    }
    let key = body.key.trim();
    if key.is_empty()
        || key.len() > 128
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ApiError::bad_request("invalid setting key"));
    }
    if key == "ai.auto_allow_tools" {
        let names: Vec<String> = serde_json::from_value(body.value.clone()).map_err(|_| {
            ApiError::bad_request("ai.auto_allow_tools must be a JSON array of tool names")
        })?;
        let registry = kejian_ai::ToolRegistry::with_default_tools();
        for name in &names {
            match registry.get(name) {
                Some(tool) if tool.risk() == kejian_core::RiskLevel::WriteLow => {}
                _ => {
                    return Err(ApiError::bad_request(format!(
                        "ai.auto_allow_tools only permits existing WriteLow tools (rejected: {name})"
                    )));
                }
            }
        }
    }
    let value_to_save = if key == kejian_core::timeline_colors::TIMELINE_COLOR_PREFS_KEY {
        if !body.value.is_object() {
            return Err(ApiError::bad_request(
                "timeline.color_prefs must be a JSON object",
            ));
        }
        let parsed: kejian_core::timeline_colors::TimelineColorPrefs =
            serde_json::from_value(body.value.clone()).map_err(|e| {
                ApiError::bad_request(format!("invalid timeline.color_prefs payload: {e}"))
            })?;
        if parsed.tag_colors.len() > 256 {
            return Err(ApiError::bad_request(
                "timeline.color_prefs tag_colors exceeds limit (256)",
            ));
        }
        for (tag, &rgb) in &parsed.tag_colors {
            if tag.trim().is_empty() || tag.chars().count() > 64 {
                return Err(ApiError::bad_request(
                    "timeline.color_prefs contains invalid tag key",
                ));
            }
            if rgb > 0x00FF_FFFF {
                return Err(ApiError::bad_request(
                    "timeline.color_prefs RGB color out of range",
                ));
            }
        }
        if parsed.unassigned_color > 0x00FF_FFFF
            || parsed.planned_color > 0x00FF_FFFF
            || parsed.fixed_color > 0x00FF_FFFF
        {
            return Err(ApiError::bad_request(
                "timeline.color_prefs RGB color out of range",
            ));
        }
        serde_json::to_value(parsed.normalized()).map_err(|e| {
            ApiError::bad_request(format!("serialize normalized timeline.color_prefs: {e}"))
        })?
    } else {
        body.value
    };
    let org_id = match body.organization_id {
        Some(oid) => oid,
        None => active_org_for_user(&state.db, &auth.user).await?.1.id,
    };
    require_org_perm(&state.db, auth.user.id, org_id, "organizations:update").await?;
    let saved = Repositories { db: &state.db }
        .upsert_setting(
            org_id,
            &body.scope,
            key,
            value_to_save,
            Some(auth.user.id),
            Some(&state.device_id),
        )
        .await?;
    let saved_scope = saved.scope.clone();
    if saved_scope == "synced" {
        publish_org_dirty(&state, org_id).await;
    }
    let redacted = is_secret_setting_key(&saved.key);
    Ok(Json(json!({
        "data": {
            "id": saved.id,
            "key": saved.key,
            "scope": saved_scope,
            "redacted": redacted,
            "value": if redacted { json!("***REDACTED***") } else { saved.value_json },
        }
    })))
}

async fn publish_org_dirty(state: &ServerState, org_id: Uuid) {
    if let Err(err) = kejian_sync::applier::publish_dirty_server_entities(
        &state.db,
        Some(&state.bus),
        org_id,
        &state.device_id,
    )
    .await
    {
        tracing::warn!(org_id = %org_id, error = %err, "publish_dirty_server_entities failed");
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ——— Habits, Rewards & Gamification Handlers (M0006) ———

#[derive(Deserialize)]
struct HabitCreateBody {
    title: String,
    project_id: Option<Uuid>,
    kind: Option<String>,
    cadence_rule: Option<String>,
    difficulty: Option<String>,
    target_time: Option<String>,
    color: Option<String>,
}

#[derive(Deserialize)]
struct HabitUpdateBody {
    title: Option<String>,
    kind: Option<String>,
    cadence_rule: Option<String>,
    difficulty: Option<String>,
    target_time: Option<Option<String>>,
    color: Option<Option<String>>,
    archived: Option<bool>,
}

#[derive(Deserialize)]
struct HabitCheckinBody {
    direction: String,
    log_date: Option<String>,
    note: Option<String>,
}

#[derive(Deserialize)]
struct RewardCreateBody {
    title: String,
    description: Option<String>,
    cost_coins: Option<i32>,
    color: Option<String>,
}

#[derive(Deserialize)]
struct GamificationSettingsBody {
    enabled: Option<bool>,
    forgiving_mode: Option<bool>,
}

#[derive(Deserialize)]
struct GamificationPlanBody {
    project_id: Option<Uuid>,
    plan: kejian_core::gamification::GamifiedPlanDraft,
}

async fn habits_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let rows = backend.list_habits(org_id, auth.user.id, false).await?;
    let data: Vec<Value> = rows.iter().map(resources::habit_json).collect();
    Ok(Json(json!({ "data": data })))
}

async fn habits_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<HabitCreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let created = backend
        .create_habit(
            org_id,
            auth.user.id,
            body.project_id,
            &body.title,
            body.kind.as_deref(),
            body.cadence_rule.as_deref(),
            body.difficulty.as_deref(),
            body.target_time.as_deref(),
            body.color.as_deref(),
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::habit_json(&created) })),
    ))
}

async fn habits_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<HabitUpdateBody>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let updated = backend
        .update_habit(
            org_id,
            auth.user.id,
            id,
            body.title.as_deref(),
            body.kind.as_deref(),
            body.cadence_rule.as_deref(),
            body.difficulty.as_deref(),
            body.target_time.as_ref().map(|o| o.as_deref()),
            body.color.as_ref().map(|o| o.as_deref()),
            body.archived,
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": resources::habit_json(&updated) })))
}

async fn habits_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    KejianBackend::new(state.db.clone(), &state.device_id)
        .delete_habit(org_id, auth.user.id, id)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

async fn habits_checkin(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
    Json(body): Json<HabitCheckinBody>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let parsed_date = match body.log_date.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(
            NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                .map_err(|_| ApiError::bad_request("invalid log_date, expected YYYY-MM-DD"))?,
        ),
        _ => None,
    };
    let out = KejianBackend::new(state.db.clone(), &state.device_id)
        .checkin_habit(
            org_id,
            auth.user.id,
            id,
            &body.direction,
            parsed_date,
            body.note.as_deref(),
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({
        "habit": resources::habit_json(&out.habit),
        "log": resources::habit_log_json(&out.log),
        "profile": resources::gamification_profile_json(&out.profile),
        "leveled_up": out.leveled_up,
        "hp_reset": out.hp_reset,
    })))
}

async fn rewards_list(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let rows = KejianBackend::new(state.db.clone(), &state.device_id)
        .list_rewards(org_id, auth.user.id, false)
        .await?;
    let data: Vec<Value> = rows.iter().map(resources::reward_json).collect();
    Ok(Json(json!({ "data": data })))
}

async fn rewards_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<RewardCreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let created = KejianBackend::new(state.db.clone(), &state.device_id)
        .create_reward(
            org_id,
            auth.user.id,
            &body.title,
            body.description.as_deref(),
            body.cost_coins.unwrap_or(20),
            body.color.as_deref(),
        )
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "data": resources::reward_json(&created) })),
    ))
}

async fn rewards_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    KejianBackend::new(state.db.clone(), &state.device_id)
        .delete_reward(org_id, auth.user.id, id)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "deleted": true })))
}

async fn rewards_redeem(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((org_id, id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let (rw, prof) = KejianBackend::new(state.db.clone(), &state.device_id)
        .redeem_reward(org_id, auth.user.id, id)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({
        "reward": resources::reward_json(&rw),
        "profile": resources::gamification_profile_json(&prof),
    })))
}

async fn gamification_profile_get(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let prof = KejianBackend::new(state.db.clone(), &state.device_id)
        .get_or_create_gamification_profile(org_id, auth.user.id)
        .await?;
    Ok(Json(json!({ "data": resources::gamification_profile_json(&prof) })))
}

async fn gamification_profile_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<GamificationSettingsBody>,
) -> ApiResult<Json<Value>> {
    require_org_member(&state.db, auth.user.id, org_id).await?;
    let prof = KejianBackend::new(state.db.clone(), &state.device_id)
        .update_gamification_settings(org_id, auth.user.id, body.enabled, body.forgiving_mode)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok(Json(json!({ "data": resources::gamification_profile_json(&prof) })))
}

async fn gamification_plan_apply(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(org_id): Path<Uuid>,
    Json(body): Json<GamificationPlanBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_org_perm(&state.db, auth.user.id, org_id, "tasks:create").await?;
    let applied = KejianBackend::new(state.db.clone(), &state.device_id)
        .apply_gamified_plan(org_id, auth.user.id, body.project_id, &body.plan)
        .await?;
    publish_org_dirty(&state, org_id).await;
    Ok((StatusCode::CREATED, Json(json!({ "data": applied }))))
}
