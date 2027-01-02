//! 离线 HTMX 两栏 WebUI 路由与表单动作处理（`GET /` 内容协商 + `/web/*`）。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{NaiveDate, NaiveTime, Offset, TimeZone, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::Deserialize;
use kejian_ai::contracts::{ChatRequest, UpsertProviderInput};
use kejian_core::backend::KejianBackend;
use kejian_core::dag::NodeRef;
use kejian_core::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use kejian_core::db_enums::{Role, WeekdayEnum};
use kejian_core::entities::{
    fixed_events, member_leaves, note_entity_refs, notes, resource_calendars, settings,
    sync_conflicts, sync_state, task_dependencies, tasks, time_entries, users,
};
use kejian_core::oauth::Passport;
use kejian_core::repository::{LocalizationDefaults, Repositories};
use kejian_core::requests::TimeEntryFilter;
use kejian_core::short_syntax::{ParseContext, parse as parse_short_syntax};
use kejian_core::{
    DepType, EntityLineChange, NoteFormat, NoteVisibility, Resolution, TaskStatus, TimeRange,
};
use kejian_notes::{NewNote, NotesService};
use kejian_sched::{ScheduleStore, Scheduler};
use kejian_sync::conflict::{diff_for_ui, load_conflict, resolve_conflict_scoped};
use uuid::Uuid;

use crate::ai_bridge;
use crate::auth_mw::{
    AuthUser, OptionalAuthUser, active_org_for_user, can_edit_note, can_view_note,
    clear_session_cookie_header, create_db_session, delete_db_session, require_org_member,
    require_org_perm, session_cookie_header,
};
use crate::contracts::ServerState;
use crate::error::{ApiError, ApiResult};
use crate::note_sink::{save_note_with_d13, sync_entity_back_to_notes_with_sync};
use crate::routes_api;
use crate::sched_store::DbScheduleStore;
use crate::sync_applier::CoreEntityApplier;
use crate::views::{self, ShellCtx, ViewTab};
use crate::web;

const ALLOWLIST_SETTING_KEY: &str = "ai.auto_allow_tools";

pub fn router() -> Router<ServerState> {
    Router::new()
        .route("/", get(root_negotiate))
        .route("/web", get(web_home))
        .route("/web/login", post(web_login))
        .route("/web/register", post(web_register))
        .route("/web/logout", post(web_logout))
        .route("/web/org/switch", post(web_org_switch))
        .route("/web/orgs", post(web_org_create))
        .route("/web/quick-capture", post(web_quick_capture))
        .route("/web/timers/start", post(web_timer_start))
        .route("/web/timers/stop-all", post(web_timer_stop_all))
        .route("/web/timers/{id}/stop", post(web_timer_stop))
        .route("/web/fixed-events", post(web_fixed_event_create))
        .route("/web/projects", post(web_project_create))
        .route("/web/tasks", get(web_tab_tasks).post(web_task_create))
        .route("/web/tasks/{id}/update", post(web_task_update))
        .route("/web/tasks/{id}/status", post(web_task_status))
        .route("/web/tasks/{id}/reschedule", post(web_task_reschedule))
        .route("/web/tasks/{id}/delete", post(web_task_delete))
        .route("/web/deps", post(web_dep_create))
        .route("/web/deps/{id}/delete", post(web_dep_delete))
        .route("/web/leaves", post(web_leave_create))
        .route("/web/schedule/apply", post(web_schedule_apply))
        .route("/web/notes", get(web_tab_notes).post(web_note_create))
        .route(
            "/web/notes/render-rich",
            post(web_note_render_rich).layer(DefaultBodyLimit::max(192 * 1024)),
        )
        .route("/web/notes/{id}/save", post(web_note_save))
        .route("/web/notes/{id}/delete", post(web_note_delete))
        .route("/web/notes/{id}/auto-extract", post(web_note_auto_extract))
        .route(
            "/web/notes/{id}/sync-directives",
            post(web_note_sync_directives),
        )
        .route("/web/notes/{id}/start-timer", post(web_note_start_timer))
        .route(
            "/web/notes/{id}/revisions/{rev_id}/restore",
            post(web_note_restore_revision),
        )
        .route("/web/ai/chat", post(web_ai_chat))
        .route("/web/ai/pending/{id}/approve", post(web_ai_approve))
        .route("/web/ai/pending/{id}/reject", post(web_ai_reject))
        .route(
            "/web/sync/conflicts/{id}/resolve",
            post(web_conflict_resolve),
        )
        .route("/web/invitations", post(web_invitation_create))
        .route("/web/tokens", post(web_token_create))
        .route("/web/tokens/{id}/revoke", post(web_token_revoke))
        .route("/web/2fa/enable", post(web_2fa_enable))
        .route("/web/2fa/confirm", post(web_2fa_confirm))
        .route("/web/2fa/disable", post(web_2fa_disable))
        .route("/web/settings/policy", post(web_settings_policy))
        .route("/web/settings/ai-provider", post(web_settings_ai_provider))
        .route("/web/settings/allowlist", post(web_settings_allowlist))
        .route("/web/{tab}", get(web_tab))
        .layer(axum::middleware::from_fn(crate::auth_mw::csrf_same_origin_guard))
}

fn render_semaphore() -> Arc<tokio::sync::Semaphore> {
    static SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| {
        let permits = std::thread::available_parallelism()
            .map(|n| (n.get() * 2).clamp(4, 16))
            .unwrap_or(8);
        Arc::new(tokio::sync::Semaphore::new(permits))
    })
    .clone()
}

fn header_prefers_dark(headers: &HeaderMap) -> bool {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|cookie| {
            cookie
                .split(';')
                .any(|kv| matches!(kv.trim(), "kejian_theme=dark" | "theme=dark"))
        })
}

/// 静态路径 GET /web/tasks 复用 `web_tab`（避免仅注册 POST 遮蔽 `/web/{tab}` 返回 405）。
async fn web_tab_tasks(
    State(state): State<ServerState>,
    OptionalAuthUser(opt_auth): OptionalAuthUser,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    web_tab(
        State(state),
        OptionalAuthUser(opt_auth),
        Path("tasks".to_string()),
        Query(q),
        headers,
    )
    .await
}

/// 静态路径 GET /web/notes 复用 `web_tab`（避免仅注册 POST 遮蔽 `/web/{tab}` 返回 405）。
async fn web_tab_notes(
    State(state): State<ServerState>,
    OptionalAuthUser(opt_auth): OptionalAuthUser,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    web_tab(
        State(state),
        OptionalAuthUser(opt_auth),
        Path("notes".to_string()),
        Query(q),
        headers,
    )
    .await
}

/// `GET /`：严格对齐 `rumi-ocr` 内容协商（`Vary: Accept` + `?format=json`）。
async fn root_negotiate(
    State(state): State<ServerState>,
    OptionalAuthUser(opt_auth): OptionalAuthUser,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let force_json = q
        .get("format")
        .is_some_and(|v| v.eq_ignore_ascii_case("json"));
    let mut resp = if !force_json && web::accept_wants_html(&headers) {
        match opt_auth {
            Some(auth) => render_tab_response(&state, &auth, ViewTab::Timeline, &q, None).await,
            None => views::render_auth_page(None).into_response(),
        }
    } else {
        routes_api::status_json(&state).into_response()
    };
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept"));
    resp
}

async fn web_home(
    State(state): State<ServerState>,
    OptionalAuthUser(opt_auth): OptionalAuthUser,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    match opt_auth {
        Some(auth) => render_tab_response(&state, &auth, ViewTab::Timeline, &q, None).await,
        None => views::render_auth_page(None).into_response(),
    }
}

async fn web_tab(
    State(state): State<ServerState>,
    OptionalAuthUser(opt_auth): OptionalAuthUser,
    Path(tab_slug): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let dark = header_prefers_dark(&headers);
    match opt_auth {
        Some(auth) => {
            render_tab_response_themed(&state, &auth, ViewTab::parse(&tab_slug), &q, None, dark)
                .await
        }
        None => views::render_auth_page(None).into_response(),
    }
}

async fn load_shell_ctx(
    state: &ServerState,
    auth: &AuthUser,
    tab: ViewTab,
    flash: Option<(String, String)>,
) -> ApiResult<ShellCtx> {
    let repos = Repositories { db: &state.db };
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let memberships = repos.memberships_of_user(auth.user.id).await?;
    let perms = kejian_core::auth::permissions_in_org(&state.db, auth.user.id, org.id).await?;
    let running_timers = repos.running_entries_of_member(org.id, member.id).await?;
    let open_conflicts = sync_conflicts::Entity::find()
        .filter(sync_conflicts::Column::OrganizationId.eq(org.id))
        .filter(sync_conflicts::Column::Status.eq("open"))
        .all(&state.db)
        .await?;
    Ok(ShellCtx {
        user: auth.user.clone(),
        org,
        member,
        memberships,
        perms,
        running_timers,
        open_conflict_count: open_conflicts.len(),
        tab,
        flash,
        device_id: state.device_id.clone(),
        now_utc: Utc::now(),
    })
}

async fn render_tab_response(
    state: &ServerState,
    auth: &AuthUser,
    tab: ViewTab,
    q: &HashMap<String, String>,
    override_flash: Option<(String, String)>,
) -> Response {
    render_tab_response_themed(state, auth, tab, q, override_flash, false).await
}

async fn render_tab_response_themed(
    state: &ServerState,
    auth: &AuthUser,
    tab: ViewTab,
    q: &HashMap<String, String>,
    override_flash: Option<(String, String)>,
    dark: bool,
) -> Response {
    let flash = override_flash.or_else(|| {
        q.get("msg").map(|m| {
            let var = q.get("v").cloned().unwrap_or_else(|| "info".into());
            (var, m.clone())
        })
    });
    let ctx = match load_shell_ctx(state, auth, tab, flash).await {
        Ok(c) => c,
        Err(err) => return err.into_response(),
    };
    let (main_html, aside_html) =
        match render_tab_inner_themed(state, &ctx, q, None, None, dark).await {
            Ok(pair) => pair,
            Err(err) => return err.into_response(),
        };
    if q.get("partial").is_some_and(|v| v == "1") {
        views::render_shell_grid_fragment(&main_html, &aside_html).into_response()
    } else {
        views::render_workspace_shell(&ctx, &main_html, &aside_html).into_response()
    }
}

async fn render_tab_inner(
    state: &ServerState,
    ctx: &ShellCtx,
    q: &HashMap<String, String>,
    issued_token_once: Option<String>,
    twofa_setup_secret: Option<String>,
) -> ApiResult<(crate::html::Html, crate::html::Html)> {
    render_tab_inner_themed(state, ctx, q, issued_token_once, twofa_setup_secret, false).await
}

async fn render_tab_inner_themed(
    state: &ServerState,
    ctx: &ShellCtx,
    q: &HashMap<String, String>,
    issued_token_once: Option<String>,
    twofa_setup_secret: Option<String>,
    dark: bool,
) -> ApiResult<(crate::html::Html, crate::html::Html)> {
    let repos = Repositories { db: &state.db };
    let org_id = ctx.org_id();

    match ctx.tab {
        ViewTab::Timeline => {
            let user_tz: chrono_tz::Tz = ctx
                .user
                .timezone
                .parse()
                .unwrap_or(chrono_tz::UTC);
            let tz_offset = {
                use chrono::Offset;
                chrono::TimeZone::offset_from_utc_datetime(&user_tz, &ctx.now_utc.naive_utc()).fix()
            };
            let backend = KejianBackend::new(state.db.clone(), &state.device_id);
            if let Err(e) = backend
                .rollover_overnight_timers(org_id, ctx.member.id, tz_offset, ctx.now_utc)
                .await
            {
                tracing::warn!(error = %e, org_id = %org_id, member_id = %ctx.member.id, tab = ?ctx.tab, "rollover_overnight_timers failed");
            }
            let day = q
                .get("day")
                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                .unwrap_or_else(|| (ctx.now_utc.naive_utc() + tz_offset).date());
            let day_start_utc = day.and_hms_opt(0, 0, 0).unwrap() - tz_offset;
            let day_end_utc = (day + chrono::Duration::days(1)).and_hms_opt(0, 0, 0).unwrap() - tz_offset;
            let mut te_cond = sea_orm::Condition::all()
                .add(kejian_core::entities::time_entries::Column::OrganizationId.eq(org_id))
                .add(kejian_core::entities::time_entries::Column::DeletedAt.is_null())
                .add(kejian_core::entities::time_entries::Column::Start.lt(day_end_utc))
                .add(
                    sea_orm::Condition::any()
                        .add(kejian_core::entities::time_entries::Column::End.is_null())
                        .add(kejian_core::entities::time_entries::Column::End.gt(day_start_utc)),
                );
            if !ctx.has_perm("time-entries:view:all") {
                te_cond = te_cond
                    .add(kejian_core::entities::time_entries::Column::MemberId.eq(ctx.member.id));
            }
            let entries = {
                use sea_orm::QuerySelect;
                kejian_core::entities::time_entries::Entity::find()
                    .filter(te_cond)
                    .order_by_desc(kejian_core::entities::time_entries::Column::Start)
                    .limit(500)
                    .all(&state.db)
                    .await?
            };
            let filter = TimeEntryFilter {
                member_id: (!ctx.has_perm("time-entries:view:all")).then_some(ctx.member.id),
                start: Some(Utc.from_utc_datetime(&day_start_utc)),
                end: Some(Utc.from_utc_datetime(&day_end_utc)),
                ..Default::default()
            };
            let (tasks_list, _) = repos
                .task_list_page(org_id, None, false, "all", None, None, 500, 0)
                .await?;
            let (projects_list, _) = repos
                .project_list_page(org_id, "false", None, 200, 0)
                .await?;
            let fixed = fixed_events::Entity::find()
                .filter(fixed_events::Column::OrganizationId.eq(org_id))
                .filter(fixed_events::Column::DeletedAt.is_null())
                .all(&state.db)
                .await?;
            let now_naive = ctx.now_utc.naive_utc();
            let mut day_raw_ivs = Vec::new();
            let mut day_cum = 0i64;
            for e in &entries {
                let (s, en) = e.interval_at(now_naive);
                let cs = s.max(day_start_utc);
                let ce = en.min(day_end_utc);
                if ce > cs {
                    day_cum += (ce - cs).num_seconds().max(0);
                    day_raw_ivs.push((cs, ce));
                }
            }
            let day_wall = kejian_core::aggregation::wall_clock_seconds(&day_raw_ivs);
            let _ = filter;
            let color_prefs = settings::Entity::find()
                .filter(settings::Column::Key.eq(kejian_core::timeline_colors::TIMELINE_COLOR_PREFS_KEY))
                .filter(settings::Column::Scope.eq("synced"))
                .filter(settings::Column::OrganizationId.eq(org_id))
                .filter(settings::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?
                .and_then(|r| serde_json::from_value(r.value_json).ok())
                .unwrap_or_default();
            Ok(views::timeline::render(
                ctx,
                &views::timeline::TimelineData {
                    day,
                    entries,
                    tasks: tasks_list,
                    fixed,
                    projects: projects_list,
                    color_prefs,
                    today_cumulative_secs: day_cum,
                    today_wall_secs: day_wall,
                    flash_error: q.get("err").and_then(|code| match code.as_str() {
                        "bad_time" => Some(
                            "请填写有效的开始与结束时间（例如 09:00 和 10:30），或勾选「自动计时」。"
                                .to_string(),
                        ),
                        "conflict_auto_time" => Some(
                            "已勾选「自动计时」且填写了起止时间；若需手动补录，请先取消勾选「自动计时」。"
                                .to_string(),
                        ),
                        _ => None,
                    }),
                },
            ))
        }
        ViewTab::Tasks => {
            let (tasks_list, _) = repos
                .task_list_page(org_id, None, false, "all", None, None, 500, 0)
                .await?;
            let (projects_list, _) = repos
                .project_list_page(org_id, "false", None, 200, 0)
                .await?;
            let selected_id = q.get("selected").and_then(|s| Uuid::parse_str(s).ok());
            let selected = selected_id
                .and_then(|id| tasks_list.iter().find(|t| t.id == id).cloned());
            let (selected_deps, selected_entries, selected_notes) = if let Some(sel) = &selected {
                let deps = task_dependencies::Entity::find()
                    .filter(task_dependencies::Column::OrganizationId.eq(org_id))
                    .filter(task_dependencies::Column::DeletedAt.is_null())
                    .all(&state.db)
                    .await?
                    .into_iter()
                    .filter(|d| d.predecessor_id == sel.id || d.successor_id == sel.id)
                    .collect();
                let entries = time_entries::Entity::find()
                    .filter(time_entries::Column::OrganizationId.eq(org_id))
                    .filter(time_entries::Column::TaskId.eq(sel.id))
                    .filter(time_entries::Column::DeletedAt.is_null())
                    .order_by_desc(time_entries::Column::Start)
                    .all(&state.db)
                    .await?;
                let n_rows = notes::Entity::find()
                    .filter(notes::Column::OrganizationId.eq(org_id))
                    .filter(notes::Column::TaskId.eq(sel.id))
                    .filter(notes::Column::DeletedAt.is_null())
                    .all(&state.db)
                    .await?
                    .into_iter()
                    .filter(|n| can_view_note(n, ctx.user.id))
                    .collect();
                (deps, entries, n_rows)
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };
            Ok(views::tasks::render(
                ctx,
                &views::tasks::TasksData {
                    tasks: tasks_list,
                    projects: projects_list,
                    selected,
                    selected_deps,
                    selected_entries,
                    selected_notes,
                },
            ))
        }
        ViewTab::Schedule => {
            let (tasks_list, _) = repos
                .task_list_page(org_id, None, false, "all", None, None, 500, 0)
                .await?;
            let deps = task_dependencies::Entity::find()
                .filter(task_dependencies::Column::OrganizationId.eq(org_id))
                .filter(task_dependencies::Column::DeletedAt.is_null())
                .all(&state.db)
                .await?;
            let calendars = resource_calendars::Entity::find()
                .filter(resource_calendars::Column::OrganizationId.eq(org_id))
                .filter(resource_calendars::Column::DeletedAt.is_null())
                .all(&state.db)
                .await?;
            let leaves = member_leaves::Entity::find()
                .filter(member_leaves::Column::OrganizationId.eq(org_id))
                .filter(member_leaves::Column::DeletedAt.is_null())
                .all(&state.db)
                .await?;
            let (members_list, _) = repos.member_list_page(org_id, 200, 0).await?;
            let (preview, preview_error) = if q.get("preview").is_some_and(|v| v == "1") {
                let store = DbScheduleStore::new(
                    state.db.clone(),
                    state.bus.clone(),
                    state.device_id.clone(),
                    Some(ctx.user.id),
                    ctx.user.timezone.clone(),
                );
                match store.load_request(org_id).await {
                    Ok(req) => match Scheduler::preview(&req) {
                        Ok(p) => (Some(p), None),
                        Err(e) => (None, Some(e.to_string())),
                    },
                    Err(e) => (None, Some(e.to_string())),
                }
            } else {
                (None, None)
            };
            Ok(views::schedule::render(
                ctx,
                &views::schedule::ScheduleData {
                    tasks: tasks_list,
                    deps,
                    preview,
                    preview_error,
                    calendars,
                    leaves,
                    members: members_list,
                },
            ))
        }
        ViewTab::Notes => {
            let svc = NotesService::new(state.db.clone());
            let list = svc.list_notes(org_id, ctx.user.id, false).await?;
            let search_query = q.get("q").cloned().unwrap_or_default();
            let search_hits = if !search_query.trim().is_empty() {
                Some(
                    svc.search_notes(org_id, ctx.user.id, search_query.trim(), 50)
                        .await?,
                )
            } else {
                None
            };
            let selected = match q.get("selected").and_then(|s| Uuid::parse_str(s).ok()) {
                Some(id) => svc
                    .get_note(org_id, id)
                    .await
                    .ok()
                    .filter(|n| can_view_note(n, ctx.user.id)),
                None => list.first().cloned(),
            };
            let (backlinks, refs, linked_tasks, revisions, revision_diff) =
                if let Some(sel) = &selected {
                    let bl: Vec<notes::Model> = svc
                        .backlinks(org_id, sel.id)
                        .await?
                        .into_iter()
                        .filter(|n| can_view_note(n, ctx.user.id))
                        .collect();
                    let r_rows = note_entity_refs::Entity::find()
                        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
                        .filter(note_entity_refs::Column::NoteId.eq(sel.id))
                        .filter(note_entity_refs::Column::DeletedAt.is_null())
                        .all(&state.db)
                        .await?;
                    let mut lt = HashMap::new();
                    for r in &r_rows {
                        if r.entity_type == "task"
                            && let Some(t) = repos.task_find_in_org(r.entity_id, org_id).await?
                        {
                            lt.insert(t.id, t);
                        }
                    }
                    let revs = svc.list_revisions(org_id, sel.id).await?;
                    let rdiff = if revs.len() >= 2 {
                        let older = &revs[revs.len() - 2];
                        let newer = &revs[revs.len() - 1];
                        svc.revision_diff(org_id, sel.id, older.id, newer.id)
                            .await
                            .ok()
                    } else {
                        None
                    };
                    (bl, r_rows, lt, revs, rdiff)
                } else {
                    (Vec::new(), Vec::new(), HashMap::new(), Vec::new(), None)
                };
            let precomputed_preview = if let Some(ref sel) = selected {
                let body = sel.body.clone();
                let title = sel.title.clone();
                let fmt = sel.format_enum();
                let sem = render_semaphore();
                if let Ok(Ok(_permit)) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), sem.acquire_owned())
                        .await
                {
                    tokio::task::spawn_blocking(move || {
                        let is_docxml = fmt == kejian_core::NoteFormat::Docxml
                            || kejian_notes::engine::looks_like_docxml(&body);
                        if is_docxml {
                            let sess = kejian_notes::RichEditorSession::from_note_body(
                                &body, &title, fmt,
                            );
                            crate::html::TrustedHtml::from_escaped_builder(
                                kejian_notes::sanitize::document_to_safe_html_themed(
                                    sess.doc(),
                                    dark,
                                ),
                            )
                        } else {
                            let md_view = kejian_notes::engine::doc_to_markdown(&body, &title, fmt);
                            let cleaned =
                                views::notes::strip_d13_anchors_for_preview(&md_view);
                            crate::html::TrustedHtml::from_escaped_builder(
                                kejian_notes::sanitize::render_markdown_safe_themed(
                                    &cleaned, &title, dark,
                                ),
                            )
                        }
                    })
                    .await
                    .ok()
                } else {
                    None
                }
            } else {
                None
            };
            Ok(views::notes::render(
                ctx,
                &views::notes::NotesData {
                    list,
                    search_query,
                    search_hits,
                    selected,
                    backlinks,
                    refs,
                    linked_tasks,
                    revisions,
                    revision_diff,
                    precomputed_preview,
                },
            ))
        }
        ViewTab::Reports => {
            let user_tz: chrono_tz::Tz = ctx
                .user
                .timezone
                .parse()
                .unwrap_or(chrono_tz::UTC);
            let tz_offset = {
                use chrono::Offset;
                chrono::TimeZone::offset_from_utc_datetime(&user_tz, &ctx.now_utc.naive_utc()).fix()
            };
            let backend = KejianBackend::new(state.db.clone(), &state.device_id);
            if let Err(e) = backend
                .rollover_overnight_timers(org_id, ctx.member.id, tz_offset, ctx.now_utc)
                .await
            {
                tracing::warn!(error = %e, org_id = %org_id, member_id = %ctx.member.id, tab = ?ctx.tab, "rollover_overnight_timers failed");
            }
            let group = q
                .get("group")
                .cloned()
                .unwrap_or_else(|| "project".into());
            let sub_group = q.get("sub_group").cloned().unwrap_or_default();
            let start_s = q.get("start").cloned().unwrap_or_default();
            let end_s = q.get("end").cloned().unwrap_or_default();
            let metric = q
                .get("metric")
                .map(|s| kejian_core::aggregation::HeatmapMetric::from_str_lossy(s))
                .unwrap_or_default();
            let start_dt = NaiveDate::parse_from_str(&start_s, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|n| Utc.from_utc_datetime(&n));
            let end_dt = NaiveDate::parse_from_str(&end_s, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(23, 59, 59))
                .map(|n| Utc.from_utc_datetime(&n));
            let filter = TimeEntryFilter {
                member_id: (!ctx.has_perm("time-entries:view:all")).then_some(ctx.member.id),
                start: start_dt,
                end: end_dt,
                ..Default::default()
            };
            let g1 = AggType::from_value(&group).or(Some(AggType::Project));
            let g2 = AggType::from_value(&sub_group);
            let show_rate = ctx.has_perm("billing") || ctx.org.employees_can_see_billable_rates;
            let week_start =
                WeekdayEnum::from_value(&ctx.user.week_start).unwrap_or(WeekdayEnum::Monday);
            let dual = backend
                .aggregate_dual(org_id, &filter, g1, g2, &ctx.user.timezone, week_start, show_rate)
                .await?;
            let (saved, _) = repos.report_list_page(org_id, 100, 0).await?;

            // 近 53 周 GitHub 风格活动热力图（额外多拉 7 天缓冲覆盖周一回退对齐）
            let today_local = (ctx.now_utc.naive_utc() + tz_offset).date();
            let hm_start_utc = (today_local - chrono::Duration::days(53 * 7 + 7))
                .and_hms_opt(0, 0, 0)
                .unwrap()
                - tz_offset;
            let now_naive = ctx.now_utc.naive_utc();
            let mut hm_te_cond = sea_orm::Condition::all()
                .add(kejian_core::entities::time_entries::Column::OrganizationId.eq(org_id))
                .add(kejian_core::entities::time_entries::Column::DeletedAt.is_null())
                .add(
                    sea_orm::Condition::any()
                        .add(kejian_core::entities::time_entries::Column::End.is_null())
                        .add(kejian_core::entities::time_entries::Column::End.gte(hm_start_utc)),
                );
            let view_all_entries = ctx.has_perm("time-entries:view:all");
            if !view_all_entries {
                hm_te_cond = hm_te_cond
                    .add(kejian_core::entities::time_entries::Column::MemberId.eq(ctx.member.id));
            }
            let hm_entries = kejian_core::entities::time_entries::Entity::find()
                .filter(hm_te_cond)
                .all(&state.db)
                .await
                .unwrap_or_default();
            let hm_time_ivs: Vec<(chrono::NaiveDateTime, chrono::NaiveDateTime)> = hm_entries
                .iter()
                .map(|e| {
                    kejian_core::aggregation::heatmap_entry_interval(
                        e.start, e.end_, now_naive, tz_offset,
                    )
                })
                .collect();
            let hm_notes: Vec<(Uuid, Option<chrono::NaiveDateTime>, Option<chrono::NaiveDateTime>)> = {
                use sea_orm::QuerySelect;
                notes::Entity::find()
                    .select_only()
                    .column(notes::Column::Id)
                    .column(notes::Column::CreatedAt)
                    .column(notes::Column::UpdatedAt)
                    .filter(notes::Column::OrganizationId.eq(org_id))
                    .filter(notes::Column::DeletedAt.is_null())
                    .filter(notes::Column::Format.ne("folder"))
                    .filter(
                        sea_orm::Condition::any()
                            .add(notes::Column::CreatedAt.gte(hm_start_utc))
                            .add(notes::Column::UpdatedAt.gte(hm_start_utc)),
                    )
                    .into_tuple()
                    .all(&state.db)
                    .await
                    .unwrap_or_default()
            };
            let hm_revs: Vec<(Uuid, Option<chrono::NaiveDateTime>)> = {
                use sea_orm::QuerySelect;
                kejian_core::entities::note_revisions::Entity::find()
                    .select_only()
                    .column(kejian_core::entities::note_revisions::Column::NoteId)
                    .column(kejian_core::entities::note_revisions::Column::CreatedAt)
                    .filter(kejian_core::entities::note_revisions::Column::OrganizationId.eq(org_id))
                    .filter(kejian_core::entities::note_revisions::Column::DeletedAt.is_null())
                    .filter(kejian_core::entities::note_revisions::Column::CreatedAt.gte(hm_start_utc))
                    .into_tuple()
                    .all(&state.db)
                    .await
                    .unwrap_or_default()
            };
            let mut hm_note_events = Vec::with_capacity(hm_notes.len() * 2 + hm_revs.len());
            for (nid, ca, ua) in hm_notes {
                if let Some(d) = ca {
                    hm_note_events.push(((d + tz_offset).date(), nid));
                }
                if let Some(d) = ua {
                    hm_note_events.push(((d + tz_offset).date(), nid));
                }
            }
            for (nid, ca) in hm_revs {
                if let Some(d) = ca {
                    hm_note_events.push(((d + tz_offset).date(), nid));
                }
            }
            let hm_tasks = kejian_core::entities::tasks::Entity::find()
                .filter(kejian_core::entities::tasks::Column::OrganizationId.eq(org_id))
                .filter(kejian_core::entities::tasks::Column::DeletedAt.is_null())
                .filter(kejian_core::entities::tasks::Column::Status.eq("done"))
                .filter(
                    sea_orm::Condition::any()
                        .add(kejian_core::entities::tasks::Column::DoneAt.gte(hm_start_utc))
                        .add(
                            sea_orm::Condition::all()
                                .add(kejian_core::entities::tasks::Column::DoneAt.is_null())
                                .add(kejian_core::entities::tasks::Column::CreatedAt.gte(hm_start_utc)),
                        ),
                )
                .all(&state.db)
                .await
                .unwrap_or_default();
            let hm_task_dates: Vec<NaiveDate> = hm_tasks
                .iter()
                .filter_map(|t| {
                    t.done_at
                        .map(|d| (d + tz_offset).date())
                        .or_else(|| t.created_at.map(|d| (d + tz_offset).date()))
                })
                .collect();
            let heatmap = kejian_core::aggregation::build_activity_heatmap(
                today_local,
                53,
                &hm_time_ivs,
                &hm_note_events,
                &hm_task_dates,
                tz_offset,
            );
            let scope_label = if view_all_entries {
                "全组织"
            } else {
                "仅本人"
            };

            Ok(views::reports::render(
                ctx,
                &views::reports::ReportsData {
                    group,
                    sub_group,
                    start: start_s,
                    end: end_s,
                    metric,
                    scope_label,
                    heatmap,
                    dual,
                    saved,
                    currency_symbol: kejian_core::permissions::currency_symbol(&ctx.org.currency),
                },
            ))
        }
        ViewTab::Ai => {
            let (session_id, messages) =
                ai_bridge::list_session_messages(&state.db, org_id, ctx.user.id, None).await?;
            let pending = ai_bridge::list_pending_actions(&state.db, org_id, ctx.user.id).await?;
            Ok(views::ai::render(
                ctx,
                &views::ai::AiData {
                    session_id,
                    messages,
                    pending,
                    tools: ai_bridge::builtin_tool_specs(),
                },
            ))
        }
        ViewTab::Sync => {
            kejian_sync::applier::publish_dirty_server_entities(
                &state.db,
                Some(&state.bus),
                org_id,
                &state.device_id,
            )
            .await?;
            let st = sync_state::Entity::find_by_id(org_id)
                .one(&state.db)
                .await?;
            let since_seq = st.as_ref().map(|s| s.last_pulled_seq).unwrap_or(0);
            let can_view_all_entries =
                kejian_core::permissions::has_permission(&ctx.perms, "time-entries:view:all");
            let remote_status = kejian_sync::change_log::compute_remote_sync_status(
                &state.db,
                org_id,
                since_seq,
                Some(ctx.user.id),
                can_view_all_entries,
            )
            .await?;
            let conflicts: Vec<_> = sync_conflicts::Entity::find()
                .filter(sync_conflicts::Column::OrganizationId.eq(org_id))
                .order_by_desc(sync_conflicts::Column::CreatedAt)
                .all(&state.db)
                .await?
                .into_iter()
                .filter(|c| !crate::routes_sync::private_note_hidden(c, ctx.user.id))
                .collect();
            let (selected_diff, selected_raw) =
                if let Some(cid) = q.get("conflict").and_then(|s| Uuid::parse_str(s).ok()) {
                    match load_conflict(&state.db, cid).await {
                        Ok(c)
                            if c.organization_id == org_id
                                && !crate::routes_sync::private_note_hidden(&c, ctx.user.id) =>
                        {
                            let d = diff_for_ui(&state.db, cid).await.ok();
                            (d, Some(c))
                        }
                        _ => (None, None),
                    }
                } else {
                    (None, None)
                };
            Ok(views::sync::render(
                ctx,
                &views::sync::SyncData {
                    state: st,
                    status: remote_status,
                    conflicts,
                    selected_diff,
                    selected_raw,
                },
            ))
        }
        ViewTab::Settings => {
            let (members_list, _) = repos.member_list_page(org_id, 200, 0).await?;
            let (invitations, _) = repos.invitation_list_page(org_id, 200, 0).await?;
            let tokens = Passport { db: &state.db }
                .list_api_tokens(ctx.user.id)
                .await?;
            let providers = ai_bridge::list_providers(&state.db, org_id, ctx.user.id).await?;
            let allow_row = settings::Entity::find()
                .filter(settings::Column::Key.eq(ALLOWLIST_SETTING_KEY))
                .filter(settings::Column::Scope.eq("synced"))
                .filter(settings::Column::OrganizationId.eq(org_id))
                .filter(settings::Column::DeletedAt.is_null())
                .one(&state.db)
                .await?;
            let allowlist: Vec<String> = allow_row
                .and_then(|r| serde_json::from_value(r.value_json).ok())
                .unwrap_or_default();
            Ok(views::settings::render(
                ctx,
                &views::settings::SettingsData {
                    members: members_list,
                    invitations,
                    tokens,
                    providers,
                    tools: ai_bridge::builtin_tool_specs(),
                    allowlist,
                    twofa_enabled: ctx.user.two_factor_confirmed_at.is_some(),
                    issued_token_once,
                    twofa_setup_secret,
                },
            ))
        }
    }
}

// ===========================================================================
// Auth Web Forms
// ===========================================================================

#[derive(Deserialize)]
struct WebLoginForm {
    email: String,
    password: String,
    #[serde(default)]
    totp_code: String,
}

async fn web_login(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Form(form): Form<WebLoginForm>,
) -> Response {
    let repos = Repositories { db: &state.db };
    let user = match repos.login_user(&form.email, &form.password).await {
        Ok(Some(u)) => u,
        _ => return views::render_auth_page(Some("邮箱或密码错误")).into_response(),
    };
    if user.two_factor_confirmed_at.is_some()
        && let Some(ref secret) = user.two_factor_secret
    {
        let code = form.totp_code.trim();
        let ok = kejian_core::twofactor::verify(secret, code).unwrap_or(false)
            || user
                .two_factor_recovery_codes
                .as_deref()
                .is_some_and(|rc| kejian_core::twofactor::verify_recovery_code(rc, code));
        if !ok {
            return views::render_auth_page(Some("2FA 验证码无效")).into_response();
        }
    }
    let sid = match create_db_session(&state.db, user.id, &headers).await {
        Ok(s) => s,
        Err(e) => return ApiError(e).into_response(),
    };
    let mut resp = Redirect::to("/web/timeline").into_response();
    if let Some(cookie) = session_cookie_header(&sid) {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

#[derive(Deserialize)]
struct WebRegisterForm {
    name: String,
    email: String,
    password: String,
}

async fn web_register(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Form(form): Form<WebRegisterForm>,
) -> Response {
    let repos = Repositories { db: &state.db };
    let user = match repos
        .register_user(&form.name, &form.email, &form.password, "UTC", "monday", true)
        .await
    {
        Ok(u) => u,
        Err(e) => return views::render_auth_page(Some(&e.to_string())).into_response(),
    };
    let sid = match create_db_session(&state.db, user.id, &headers).await {
        Ok(s) => s,
        Err(e) => return ApiError(e).into_response(),
    };
    let mut resp = Redirect::to("/web/timeline").into_response();
    if let Some(cookie) = session_cookie_header(&sid) {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

async fn web_logout(State(state): State<ServerState>, auth: AuthUser) -> Response {
    if let Some(sid) = auth.session_id {
        let _ = delete_db_session(&state.db, &sid).await;
    }
    let mut resp = Redirect::to("/web").into_response();
    resp.headers_mut()
        .append(header::SET_COOKIE, clear_session_cookie_header());
    resp
}

// ===========================================================================
// Workspace Web Actions
// ===========================================================================

#[derive(Deserialize)]
struct OrgSwitchForm {
    organization_id: Uuid,
}

async fn web_org_switch(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<OrgSwitchForm>,
) -> ApiResult<Redirect> {
    require_org_member(&state.db, auth.user.id, f.organization_id).await?;
    Repositories { db: &state.db }
        .switch_current_organization(&auth.user, f.organization_id)
        .await?;
    Ok(Redirect::to("/web/timeline"))
}

#[derive(Deserialize)]
struct NameForm {
    name: String,
}

async fn web_org_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<NameForm>,
) -> ApiResult<Redirect> {
    let org = Repositories { db: &state.db }
        .create_organization(
            f.name.trim(),
            &auth.user,
            false,
            None,
            &LocalizationDefaults::default(),
        )
        .await?;
    Repositories { db: &state.db }
        .switch_current_organization(&auth.user, org.id)
        .await?;
    Ok(Redirect::to("/web/settings"))
}

#[derive(Deserialize)]
struct QuickCaptureForm {
    text: String,
}

async fn web_quick_capture(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<QuickCaptureForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:create").await?;
    let tz: chrono_tz::Tz = auth.user.timezone.parse().unwrap_or(chrono_tz::UTC);
    let now_utc = Utc::now();
    let offset = tz.offset_from_utc_datetime(&now_utc.naive_utc()).fix();
    let today = now_utc.with_timezone(&tz).date_naive();
    let parsed = parse_short_syntax(&f.text, &ParseContext::new(today, now_utc, offset));
    if !parsed.title.trim().is_empty() {
        let repos = Repositories { db: &state.db };
        let project_id = match parsed.project.as_deref() {
            Some(pname) => {
                let (projs, _) = repos.project_list_page(org.id, "false", None, 200, 0).await?;
                projs
                    .into_iter()
                    .find(|p| p.name.eq_ignore_ascii_case(pname))
                    .map(|p| p.id)
            }
            None => None,
        };
        let created = KejianBackend::new(state.db.clone(), &state.device_id)
            .create_task(
                org.id,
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
        if let Some(d) = parsed.deadline.or(parsed.date) {
            let mut am: tasks::ActiveModel = created.into();
            am = am.reset_all();
            am.due_at = Set(d.and_hms_opt(18, 0, 0).map(|n| Utc.from_utc_datetime(&n)));
            am.update(&state.db).await?;
        }
    }
    Ok(Redirect::to("/web/tasks"))
}

#[derive(Deserialize, Default)]
struct TimerStartForm {
    task_id: Option<String>,
    description: Option<String>,
    auto_timer: Option<String>,
    auto_timer_present: Option<String>,
    date: Option<String>,
    start_time: Option<String>,
    end_time: Option<String>,
}

async fn web_timer_start(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<TimerStartForm>,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let task_id = f
        .task_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s.trim()).ok());
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let desc = f.description.as_deref().unwrap_or("");
    let user_tz: chrono_tz::Tz = auth.user.timezone.parse().unwrap_or(chrono_tz::UTC);
    let now_utc = Utc::now();
    let tz_offset = user_tz
        .offset_from_utc_datetime(&now_utc.naive_utc())
        .fix();
    let today_local = (now_utc.naive_utc() + tz_offset).date();
    let explicit_day = f
        .date
        .as_deref()
        .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok());
    let day = explicit_day.unwrap_or(today_local);

    let start_raw = f.start_time.as_deref().map(str::trim).unwrap_or("");
    let end_raw = f.end_time.as_deref().map(str::trim).unwrap_or("");
    let any_manual_input = !start_raw.is_empty() || !end_raw.is_empty();

    let auto_timer = if f.auto_timer.is_some() {
        !matches!(
            f.auto_timer.as_deref().map(str::trim),
            Some("0" | "false" | "off")
        )
    } else if f.auto_timer_present.is_some() {
        false
    } else {
        true
    };

    if !auto_timer {
        let parse_t = |s: &str| {
            chrono::NaiveTime::parse_from_str(s, "%H:%M")
                .or_else(|_| chrono::NaiveTime::parse_from_str(s, "%H:%M:%S"))
                .ok()
        };
        let (Some(st), Some(et)) = (parse_t(start_raw), parse_t(end_raw)) else {
            return Ok(Redirect::to(&format!("/web/timeline?day={day}&err=bad_time")));
        };
        let to_utc = |d: NaiveDate, t: chrono::NaiveTime| {
            let local = d.and_time(t);
            user_tz
                .from_local_datetime(&local)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|| Utc.from_utc_datetime(&(local - tz_offset)))
        };
        let s_utc = to_utc(day, st);
        let mut e_utc = to_utc(day, et);
        if e_utc <= s_utc {
            e_utc = to_utc(day + chrono::Duration::days(1), et);
            if e_utc <= s_utc {
                e_utc = s_utc + chrono::Duration::days(1);
            }
        }
        let _ = backend
            .create_time_entry(
                org.id,
                auth.user.id,
                member.id,
                None,
                task_id,
                desc,
                true,
                Vec::new(),
                s_utc,
                Some(e_utc),
            )
            .await?;
        return Ok(Redirect::to(&format!("/web/timeline?day={day}")));
    }

    if any_manual_input {
        return Ok(Redirect::to(&format!(
            "/web/timeline?day={day}&err=conflict_auto_time"
        )));
    }

    let _ = backend
        .start_timer(
            org.id,
            auth.user.id,
            member.id,
            None,
            task_id,
            desc,
            now_utc,
            Vec::new(),
        )
        .await?;
    let target = if explicit_day.is_some() {
        format!("/web/timeline?day={day}")
    } else {
        "/web/timeline".to_string()
    };
    Ok(Redirect::to(&target))
}

async fn web_timer_stop(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let entry = backend
        .repos()
        .time_entry_find_in_org(id, org.id)
        .await?
        .ok_or_else(|| ApiError::not_found("time entry"))?;
    let perms = kejian_core::auth::permissions_in_org(&state.db, auth.user.id, org.id).await?;
    if entry.user_id != auth.user.id
        && !kejian_core::permissions::has_permission(&perms, "time-entries:update:all")
    {
        return Err(ApiError::forbidden("not time entry owner"));
    }
    let stopped = backend.stop_timer(org.id, id, Some(Utc::now())).await?;
    if let Some(end_n) = stopped.end_ {
        let secs = (end_n - stopped.start).num_seconds().max(0);
        let _ = sync_entity_back_to_notes_with_sync(
            &state.db,
            Some(&state.bus),
            &state.device_id,
            Some(auth.user.id),
            org.id,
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
    Ok(Redirect::to("/web/timeline"))
}

async fn web_timer_stop_all(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let backend = KejianBackend::new(state.db.clone(), &state.device_id);
    let running = backend
        .repos()
        .running_entries_of_member(org.id, member.id)
        .await?;
    let now = Utc::now();
    for e in running {
        let _ = backend.stop_timer(org.id, e.id, Some(now)).await;
    }
    Ok(Redirect::to("/web/timeline"))
}

#[derive(Deserialize)]
struct FixedEventForm {
    title: String,
    date: String,
    start_time: String,
    end_time: String,
}

async fn web_fixed_event_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<FixedEventForm>,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let perms = kejian_core::auth::permissions_in_org(&state.db, auth.user.id, org.id).await?;
    let member_id = if kejian_core::permissions::has_permission(&perms, "organizations:update") {
        None
    } else {
        Some(member.id)
    };
    let day = NaiveDate::parse_from_str(&f.date, "%Y-%m-%d")
        .map_err(|_| ApiError::bad_request("invalid date"))?;
    let st = NaiveTime::parse_from_str(&f.start_time, "%H:%M")
        .map_err(|_| ApiError::bad_request("invalid start_time"))?;
    let en = NaiveTime::parse_from_str(&f.end_time, "%H:%M")
        .map_err(|_| ApiError::bad_request("invalid end_time"))?;
    if en <= st {
        return Err(ApiError::bad_request("end must be after start"));
    }
    let now = Utc::now().naive_utc();
    fixed_events::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org.id),
        member_id: Set(member_id),
        title: Set(f.title.trim().to_string()),
        start: Set(Utc.from_utc_datetime(&day.and_time(st))),
        end: Set(Utc.from_utc_datetime(&day.and_time(en))),
        category: Set(Some("event".into())),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    Ok(Redirect::to(&format!("/web/timeline?day={}", f.date)))
}

#[derive(Deserialize)]
struct ProjectForm {
    name: String,
    #[serde(default = "default_color")]
    color: String,
    is_billable: Option<String>,
}
fn default_color() -> String {
    "#3B6EF5".into()
}

async fn web_project_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<ProjectForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "projects:create").await?;
    let now = Utc::now().naive_utc();
    Repositories { db: &state.db }
        .project_insert(kejian_core::entities::projects::ActiveModel {
            id: Set(Uuid::new_v4()),
            name: Set(f.name.trim().to_string()),
            color: Set(f.color),
            billable_rate: Set(None),
            is_public: Set(true),
            client_id: Set(None),
            organization_id: Set(org.id),
            is_billable: Set(f.is_billable.is_some()),
            estimated_time: Set(None),
            spent_time: Set(0),
            archived_at: Set(None),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        })
        .await?;
    Ok(Redirect::to("/web/tasks"))
}

#[derive(Deserialize)]
struct TaskCreateForm {
    name: String,
    project_id: Option<String>,
    estimate_minutes: Option<String>,
    due_date: Option<String>,
}

async fn web_task_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<TaskCreateForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:create").await?;
    let project_id = f
        .project_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s.trim()).ok());
    let est = f
        .estimate_minutes
        .as_deref()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|&m| m > 0);
    let created = KejianBackend::new(state.db.clone(), &state.device_id)
        .create_task(
            org.id,
            f.name.trim(),
            project_id,
            est.map(|m| i64::from(m) * 60),
            est,
            TaskStatus::Todo,
            0,
            None,
            None,
        )
        .await?;
    if let Some(d_str) = f.due_date.as_deref()
        && let Ok(d) = NaiveDate::parse_from_str(d_str.trim(), "%Y-%m-%d")
    {
        let mut am: tasks::ActiveModel = created.into();
        am = am.reset_all();
        am.due_at = Set(d.and_hms_opt(18, 0, 0).map(|n| Utc.from_utc_datetime(&n)));
        am.update(&state.db).await?;
    }
    Ok(Redirect::to("/web/tasks"))
}

#[derive(Deserialize)]
struct TaskUpdateForm {
    name: String,
    status: String,
    estimate_minutes: Option<String>,
    due_date: Option<String>,
    priority: Option<String>,
}

async fn web_task_update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Form(f): Form<TaskUpdateForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:update").await?;
    let task = Repositories { db: &state.db }
        .task_find_in_org(id, org.id)
        .await?
        .ok_or_else(|| ApiError::not_found("task"))?;
    let old_done = task.status_enum() == TaskStatus::Done;
    let st = TaskStatus::parse(&f.status).unwrap_or(TaskStatus::Todo);
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.name = Set(f.name.trim().to_string());
    am.set_status(st);
    am.estimate_minutes = Set(f
        .estimate_minutes
        .as_deref()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|&m| m > 0));
    am.priority = Set(f
        .priority
        .as_deref()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(0));
    am.due_at = Set(f
        .due_date
        .as_deref()
        .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(18, 0, 0))
        .map(|n| Utc.from_utc_datetime(&n)));
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    if (st == TaskStatus::Done) != old_done {
        let _ = sync_entity_back_to_notes_with_sync(
            &state.db,
            Some(&state.bus),
            &state.device_id,
            Some(auth.user.id),
            org.id,
            "task",
            id,
            EntityLineChange::TaskDone {
                done: st == TaskStatus::Done,
            },
        )
        .await;
    }
    Ok(Redirect::to(&format!("/web/tasks?selected={id}")))
}

#[derive(Deserialize)]
struct TaskStatusForm {
    status: String,
    return_note: Option<String>,
}

async fn web_task_status(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Form(f): Form<TaskStatusForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:update").await?;
    let st = TaskStatus::parse(&f.status).unwrap_or(TaskStatus::Todo);
    let _ = KejianBackend::new(state.db.clone(), &state.device_id)
        .set_task_status(org.id, id, st)
        .await?;
    let _ = sync_entity_back_to_notes_with_sync(
        &state.db,
        Some(&state.bus),
        &state.device_id,
        Some(auth.user.id),
        org.id,
        "task",
        id,
        EntityLineChange::TaskDone {
            done: st == TaskStatus::Done,
        },
    )
    .await;
    if let Some(nid) = f.return_note.filter(|s| !s.is_empty()) {
        Ok(Redirect::to(&format!("/web/notes?selected={nid}")))
    } else {
        Ok(Redirect::to("/web/tasks"))
    }
}

#[derive(Deserialize)]
struct RescheduleForm {
    due_date: String,
}

async fn web_task_reschedule(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Form(f): Form<RescheduleForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:update").await?;
    let task = Repositories { db: &state.db }
        .task_find_in_org(id, org.id)
        .await?
        .ok_or_else(|| ApiError::not_found("task"))?;
    let due = NaiveDate::parse_from_str(f.due_date.trim(), "%Y-%m-%d")
        .map_err(|_| ApiError::bad_request("invalid date"))?;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.due_at = Set(due.and_hms_opt(18, 0, 0).map(|n| Utc.from_utc_datetime(&n)));
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Redirect::to("/web/timeline"))
}

async fn web_task_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:delete").await?;
    let task = Repositories { db: &state.db }
        .task_find_in_org(id, org.id)
        .await?
        .ok_or_else(|| ApiError::not_found("task"))?;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.deleted_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Redirect::to("/web/tasks"))
}

#[derive(Deserialize)]
struct DepForm {
    predecessor_id: Uuid,
    successor_id: Uuid,
    dep_type: String,
    #[serde(default)]
    lag_minutes: i32,
}

async fn web_dep_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<DepForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:update").await?;
    let dep_type = match f.dep_type.as_str() {
        "SS" => DepType::Ss,
        "FF" => DepType::Ff,
        "SF" => DepType::Sf,
        _ => DepType::Fs,
    };
    KejianBackend::new(state.db.clone(), &state.device_id)
        .add_dependency(
            org.id,
            NodeRef::task(f.predecessor_id),
            NodeRef::task(f.successor_id),
            dep_type,
            f.lag_minutes,
        )
        .await?;
    Ok(Redirect::to("/web/schedule"))
}

async fn web_dep_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:update").await?;
    KejianBackend::new(state.db.clone(), &state.device_id)
        .remove_dependency(org.id, id)
        .await?;
    Ok(Redirect::to("/web/tasks"))
}

#[derive(Deserialize)]
struct LeaveForm {
    member_id: Uuid,
    start: String,
    end: String,
    reason: Option<String>,
}

async fn web_leave_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<LeaveForm>,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let target = kejian_core::entities::members::Entity::find_by_id(f.member_id)
        .filter(kejian_core::entities::members::Column::OrganizationId.eq(org.id))
        .filter(kejian_core::entities::members::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::bad_request("member not found in organization"))?;
    if target.id != member.id {
        let perms = kejian_core::auth::permissions_in_org(&state.db, auth.user.id, org.id).await?;
        if !kejian_core::permissions::has_permission(&perms, "organizations:update") {
            return Err(ApiError::forbidden("cannot create leave for another member"));
        }
    }
    let s = NaiveDate::parse_from_str(f.start.trim(), "%Y-%m-%d")
        .map_err(|_| ApiError::bad_request("invalid start"))?;
    let e = NaiveDate::parse_from_str(f.end.trim(), "%Y-%m-%d")
        .map_err(|_| ApiError::bad_request("invalid end"))?;
    if e < s {
        return Err(ApiError::bad_request("end must be on or after start"));
    }
    let now = Utc::now().naive_utc();
    member_leaves::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(org.id),
        member_id: Set(f.member_id),
        start: Set(Utc.from_utc_datetime(&s.and_hms_opt(0, 0, 0).unwrap())),
        end: Set(Utc.from_utc_datetime(&e.and_hms_opt(23, 59, 59).unwrap())),
        reason: Set(f.reason.filter(|r| !r.trim().is_empty())),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;
    Ok(Redirect::to("/web/schedule"))
}

async fn web_schedule_apply(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "tasks:update").await?;
    let mut store = DbScheduleStore::new(
        state.db.clone(),
        state.bus.clone(),
        state.device_id.clone(),
        Some(auth.user.id),
        auth.user.timezone.clone(),
    );
    let req = store.load_request(org.id).await?;
    let preview = Scheduler::preview(&req)?;
    let _ = Scheduler::apply(&mut store, org.id, &preview).await?;
    Ok(Redirect::to("/web/schedule"))
}

// ===========================================================================
// Notes Web Actions (D13)
// ===========================================================================

#[derive(Deserialize)]
struct NoteCreateForm {
    title: String,
    #[serde(default)]
    visibility: String,
}

async fn web_note_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<NoteCreateForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let vis = if f.visibility == "org" {
        NoteVisibility::Org
    } else {
        NoteVisibility::Private
    };
    let title = f.title.trim().to_string();
    let created = NotesService::new(state.db.clone())
        .create_note(NewNote {
            organization_id: org.id,
            author_id: auth.user.id,
            visibility: vis,
            title: title.clone(),
            format: NoteFormat::Docxml,
            body: kejian_notes::engine::markdown_to_docxml("", &title),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: Vec::new(),
            auto_extract_tasks: true,
            device_id: Some(state.device_id.clone()),
        })
        .await?;
    Ok(Redirect::to(&format!("/web/notes?selected={}", created.id)))
}

#[derive(Deserialize)]
struct NoteSaveForm {
    title: String,
    body: String,
    #[serde(default)]
    summary: String,
}

async fn web_note_save(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Form(f): Form<NoteSaveForm>,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org.id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    svc.update_meta(org.id, id, Some(f.title.trim().to_string()), None, None, None, None)
        .await?;
    let summary = if f.summary.trim().is_empty() {
        "Web 保存"
    } else {
        f.summary.trim()
    };
    let save_body = if note.format_enum() == NoteFormat::Docxml
        && !kejian_notes::engine::looks_like_docxml(&f.body)
    {
        kejian_notes::engine::markdown_to_docxml(&f.body, f.title.trim())
    } else {
        f.body.clone()
    };
    let _ = save_note_with_d13(
        &state.db,
        &state.device_id,
        org.id,
        id,
        &save_body,
        summary,
        auth.user.id,
        member.id,
        &auth.user.timezone,
    )
    .await?;
    Ok(Redirect::to(&format!("/web/notes?selected={id}")))
}

#[derive(Deserialize)]
struct RenderRichReq {
    kind: String,
    #[serde(default)]
    lang: String,
    source: String,
    #[serde(default)]
    display: bool,
    #[serde(default)]
    dark: bool,
}

#[derive(serde::Serialize)]
struct RenderRichResp {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default)]
    prefer_light_paper: bool,
}

/// 已登录鉴权的离线图表/五线谱/公式 SVG 渲染端点（限并发 + `spawn_blocking` + 仅返回白名单 `data:image/svg+xml;base64,...`）。
async fn web_note_render_rich(
    _auth: AuthUser,
    Json(req): Json<RenderRichReq>,
) -> Json<RenderRichResp> {
    let sem = render_semaphore();
    let permit = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sem.acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return Json(RenderRichResp {
                ok: false,
                data_uri: None,
                error: Some("渲染队列繁忙，请稍后重试".to_string()),
                prefer_light_paper: false,
            });
        }
    };

    let task = tokio::task::spawn_blocking(move || {
        let _keep = permit;
        let rendered: Result<(String, bool), String> = if req.kind == "math" {
            let pt = if req.display { 16.0 } else { 14.0 };
            kejian_notes::math_render::render_latex_svg(&req.source, req.display, pt, [24, 24, 27])
                .map(|m| (m.svg, false))
        } else if let Some(dk) = kejian_notes::diagram_render::detect_diagram_kind(&req.lang) {
            kejian_notes::diagram_render::render_diagram_svg(dk, &req.source, req.dark, 780.0)
                .map(|d| (d.svg, d.prefer_light_paper))
        } else {
            Err("不支持的渲染类型".to_string())
        };
        match rendered {
            Ok((svg, prefer_light_paper)) => {
                match kejian_notes::sanitize::svg_to_safe_data_uri(&svg) {
                    Some(uri) => RenderRichResp {
                        ok: true,
                        data_uri: Some(uri),
                        error: None,
                        prefer_light_paper,
                    },
                    None => RenderRichResp {
                        ok: false,
                        data_uri: None,
                        error: Some("SVG 未通过安全校验".to_string()),
                        prefer_light_paper: false,
                    },
                }
            }
            Err(err) => RenderRichResp {
                ok: false,
                data_uri: None,
                error: Some(err),
                prefer_light_paper: false,
            },
        }
    });

    match task.await {
        Ok(resp) => Json(resp),
        Err(_) => Json(RenderRichResp {
            ok: false,
            data_uri: None,
            error: Some("后台渲染任务异常退出".to_string()),
            prefer_light_paper: false,
        }),
    }
}

async fn web_note_delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org.id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    svc.soft_delete_note(org.id, id).await?;
    Ok(Redirect::to("/web/notes"))
}

#[derive(Deserialize)]
struct AutoExtractForm {
    auto_extract_tasks: Option<String>,
}

async fn web_note_auto_extract(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Form(f): Form<AutoExtractForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org.id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let enabled = f.auto_extract_tasks.is_some();
    svc.update_meta(org.id, id, None, None, None, Some(enabled), None)
        .await?;
    Ok(Redirect::to(&format!("/web/notes?selected={id}")))
}

async fn web_note_sync_directives(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org.id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let _ = save_note_with_d13(
        &state.db,
        &state.device_id,
        org.id,
        id,
        &note.body,
        "D13 同步",
        auth.user.id,
        member.id,
        &auth.user.timezone,
    )
    .await?;
    Ok(Redirect::to(&format!("/web/notes?selected={id}")))
}

async fn web_note_start_timer(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Form(f): Form<TimerStartForm>,
) -> ApiResult<Redirect> {
    let (member, org) = active_org_for_user(&state.db, &auth.user).await?;
    let note = NotesService::new(state.db.clone())
        .get_note(org.id, id)
        .await?;
    if !can_view_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    let tid = f
        .task_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .or(note.task_id);
    let desc = f
        .description
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| note.title.clone());
    let _ = KejianBackend::new(state.db.clone(), &state.device_id)
        .start_timer(
            org.id,
            auth.user.id,
            member.id,
            note.project_id,
            tid,
            &desc,
            Utc::now(),
            Vec::new(),
        )
        .await?;
    Ok(Redirect::to(&format!("/web/notes?selected={id}")))
}

async fn web_note_restore_revision(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path((id, rev_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let svc = NotesService::new(state.db.clone());
    let note = svc.get_note(org.id, id).await?;
    if !can_edit_note(&note, auth.user.id) {
        return Err(ApiError::forbidden("private note"));
    }
    svc.restore_revision(org.id, id, rev_id, auth.user.id)
        .await?;
    Ok(Redirect::to(&format!("/web/notes?selected={id}")))
}

// ===========================================================================
// AI Web Actions
// ===========================================================================

#[derive(Deserialize)]
struct AiChatForm {
    session_id: Option<String>,
    message: String,
}

async fn web_ai_chat(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<AiChatForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let allow_row = settings::Entity::find()
        .filter(settings::Column::Key.eq(ALLOWLIST_SETTING_KEY))
        .filter(settings::Column::Scope.eq("synced"))
        .filter(settings::Column::OrganizationId.eq(org.id))
        .filter(settings::Column::DeletedAt.is_null())
        .one(&state.db)
        .await?;
    let auto_allow_tools: Vec<String> = allow_row
        .and_then(|r| serde_json::from_value(r.value_json).ok())
        .unwrap_or_default();
    let sid = f
        .session_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s.trim()).ok());
    let _ = ai_bridge::chat(
        &state,
        ChatRequest {
            organization_id: org.id,
            user_id: auth.user.id,
            session_id: sid,
            provider_id: None,
            message: f.message,
            auto_allow_tools,
        },
    )
    .await?;
    Ok(Redirect::to("/web/ai"))
}

async fn web_ai_approve(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let _ = ai_bridge::approve_pending_action(&state, org.id, auth.user.id, id).await?;
    Ok(Redirect::to("/web/ai"))
}

async fn web_ai_reject(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let _ = ai_bridge::reject_pending_action(&state, org.id, auth.user.id, id).await?;
    Ok(Redirect::to("/web/ai"))
}

// ===========================================================================
// Sync Conflict Resolution Web Action
// ===========================================================================

fn decode_url_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_form_pairs(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);
    text.split('&')
        .filter(|seg| !seg.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_url_component(k), decode_url_component(v))
        })
        .collect()
}

async fn web_conflict_resolve(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    body: Bytes,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    let pairs = parse_form_pairs(&body);
    let kind = pairs
        .iter()
        .find(|(k, _)| k == "kind")
        .map(|(_, v)| v.as_str())
        .unwrap_or("keep_local");

    let resolution = match kind {
        "keep_remote" => Resolution::KeepRemote,
        "merge" => {
            let raw = load_conflict(&state.db, id).await?;
            if raw.organization_id != org.id {
                return Err(ApiError::not_found("conflict"));
            }
            let mut fields = serde_json::Map::new();
            for (k, v) in &pairs {
                if let Some(field) = k.strip_prefix("pick_") {
                    let source = if v == "remote" {
                        &raw.remote_json
                    } else {
                        &raw.local_json
                    };
                    if let Some(val) = source.get(field) {
                        fields.insert(field.to_string(), val.clone());
                    }
                }
            }
            let note_body = pairs
                .iter()
                .find(|(k, _)| k == "note_body")
                .map(|(_, v)| v.clone());
            Resolution::Merge { fields, note_body }
        }
        _ => Resolution::KeepLocal,
    };

    let applier = CoreEntityApplier::server();
    let _ = resolve_conflict_scoped(
        &state.db,
        Some(&state.bus),
        id,
        org.id,
        resolution,
        Some(auth.user.id),
        &state.device_id,
        Some(&applier),
    )
    .await?;
    Ok(Redirect::to("/web/sync"))
}

// ===========================================================================
// Settings Web Actions
// ===========================================================================

#[derive(Deserialize)]
struct InvitationForm {
    email: String,
    role: String,
}

async fn web_invitation_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<InvitationForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "invitations:create").await?;
    let role = Role::from_value(&f.role)
        .filter(|r| !matches!(r, Role::Owner | Role::Placeholder))
        .unwrap_or(Role::Employee);
    let _ = Repositories { db: &state.db }
        .invite_user(org.id, &f.email, role)
        .await?;
    Ok(Redirect::to("/web/settings"))
}

async fn web_token_create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<NameForm>,
) -> Response {
    let passport = Passport { db: &state.db };
    let issued = match passport
        .create_personal_access_token(
            auth.user.id,
            f.name.trim(),
            &["read".into(), "create".into(), "update".into(), "delete".into()],
        )
        .await
    {
        Ok(tok) => tok,
        Err(e) => return ApiError(e).into_response(),
    };
    let ctx = match load_shell_ctx(
        &state,
        &auth,
        ViewTab::Settings,
        Some(("ok".into(), "令牌已签发，请立即复制保存。".into())),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let q = HashMap::new();
    match render_tab_inner(&state, &ctx, &q, Some(issued.access_token), None).await {
        Ok((main_h, aside_h)) => views::render_workspace_shell(&ctx, &main_h, &aside_h).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn web_token_revoke(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Redirect> {
    let row = kejian_core::entities::oauth_access_tokens::Entity::find_by_id(id.clone())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("token"))?;
    if row.user_id != Some(auth.user.id) {
        return Err(ApiError::forbidden("not token owner"));
    }
    Passport { db: &state.db }.revoke_token(&id).await?;
    Ok(Redirect::to("/web/settings"))
}

async fn web_2fa_enable(
    State(state): State<ServerState>,
    auth: AuthUser,
) -> Response {
    if auth.user.two_factor_confirmed_at.is_some() {
        return ApiError::forbidden("disable existing 2fa before re-enrolling").into_response();
    }
    let secret = kejian_core::twofactor::generate_secret();
    let recovery = match kejian_core::twofactor::generate_recovery_codes() {
        Ok(r) => r,
        Err(e) => return ApiError(e).into_response(),
    };
    let mut am: users::ActiveModel = auth.user.clone().into();
    am = am.reset_all();
    am.two_factor_secret = Set(Some(secret.clone()));
    am.two_factor_recovery_codes = Set(Some(recovery));
    am.two_factor_confirmed_at = Set(None);
    if let Err(e) = am.update(&state.db).await {
        return ApiError::from(e).into_response();
    }
    let ctx = match load_shell_ctx(&state, &auth, ViewTab::Settings, None).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let q = HashMap::new();
    match render_tab_inner(&state, &ctx, &q, None, Some(secret)).await {
        Ok((main_h, aside_h)) => views::render_workspace_shell(&ctx, &main_h, &aside_h).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
struct CodeForm {
    code: String,
}

async fn web_2fa_confirm(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<CodeForm>,
) -> ApiResult<Redirect> {
    let secret = auth
        .user
        .two_factor_secret
        .as_deref()
        .ok_or_else(|| ApiError::bad_request("2fa not initialized"))?;
    if !kejian_core::twofactor::verify(secret, f.code.trim())? {
        return Err(ApiError::bad_request("invalid totp code"));
    }
    let mut am: users::ActiveModel = auth.user.into();
    am = am.reset_all();
    am.two_factor_confirmed_at = Set(Some(Utc::now().naive_utc()));
    am.update(&state.db).await?;
    Ok(Redirect::to("/web/settings"))
}

async fn web_2fa_disable(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<CodeForm>,
) -> ApiResult<Redirect> {
    if auth.user.two_factor_confirmed_at.is_some() {
        let val = f.code.trim();
        let totp_ok = auth
            .user
            .two_factor_secret
            .as_deref()
            .is_some_and(|sec| kejian_core::twofactor::verify(sec, val).unwrap_or(false));
        let pw_ok = if !val.is_empty() {
            Repositories { db: &state.db }
                .login_user(&auth.user.email, val)
                .await?
                .is_some()
        } else {
            false
        };
        if !totp_ok && !pw_ok {
            return Err(ApiError::forbidden("2fa re-authentication required"));
        }
    }
    let mut am: users::ActiveModel = auth.user.into();
    am = am.reset_all();
    am.two_factor_secret = Set(None);
    am.two_factor_recovery_codes = Set(None);
    am.two_factor_confirmed_at = Set(None);
    am.update(&state.db).await?;
    Ok(Redirect::to("/web/settings"))
}

#[derive(Deserialize)]
struct PolicyForm {
    allow_multiple_running_timers: Option<String>,
    allow_overlapping_entries: Option<String>,
    default_daily_capacity_minutes: i32,
    workday_start: String,
    workday_end: String,
}

async fn web_settings_policy(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<PolicyForm>,
) -> ApiResult<Redirect> {
    let (_, mut org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "organizations:update").await?;
    org.allow_multiple_running_timers = f.allow_multiple_running_timers.is_some();
    org.allow_overlapping_entries = f.allow_overlapping_entries.is_some();
    org.prevent_overlapping_time_entries = !org.allow_overlapping_entries;
    org.default_daily_capacity_minutes = f.default_daily_capacity_minutes.clamp(60, 1440);
    org.workday_start = f.workday_start;
    org.workday_end = f.workday_end;
    Repositories { db: &state.db }
        .organization_update(org)
        .await?;
    Ok(Redirect::to("/web/settings"))
}

#[derive(Deserialize)]
struct AiProviderForm {
    name: String,
    base_url: String,
    model: String,
    #[serde(default)]
    api_key: String,
}

async fn web_settings_ai_provider(
    State(state): State<ServerState>,
    auth: AuthUser,
    Form(f): Form<AiProviderForm>,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "organizations:update").await?;
    let api_key = if f.api_key.trim().is_empty() {
        None
    } else {
        Some(f.api_key)
    };
    let _ = ai_bridge::upsert_provider(
        &state.db,
        org.id,
        auth.user.id,
        &state.device_id,
        UpsertProviderInput {
            id: None,
            organization_id: Some(org.id),
            name: f.name,
            base_url: f.base_url,
            model: f.model,
            api_key,
            enabled: true,
        },
    )
    .await?;
    Ok(Redirect::to("/web/settings"))
}

async fn web_settings_allowlist(
    State(state): State<ServerState>,
    auth: AuthUser,
    body: Bytes,
) -> ApiResult<Redirect> {
    let (_, org) = active_org_for_user(&state.db, &auth.user).await?;
    require_org_perm(&state.db, auth.user.id, org.id, "organizations:update").await?;
    let valid_low: Vec<&str> = ai_bridge::builtin_tool_specs()
        .into_iter()
        .filter(|t| t.risk == kejian_core::RiskLevel::WriteLow)
        .map(|t| t.name)
        .collect();
    let tools: Vec<String> = parse_form_pairs(&body)
        .into_iter()
        .filter(|(k, v)| k == "tools" && valid_low.contains(&v.as_str()))
        .map(|(_, v)| v)
        .collect();
    let val = serde_json::json!(tools);
    Repositories { db: &state.db }
        .upsert_setting(
            org.id,
            "synced",
            ALLOWLIST_SETTING_KEY,
            val,
            Some(auth.user.id),
            Some(&state.device_id),
        )
        .await?;
    if let Err(err) = kejian_sync::applier::publish_dirty_server_entities(
        &state.db,
        Some(&state.bus),
        org.id,
        &state.device_id,
    )
    .await
    {
        tracing::warn!(org_id = %org.id, error = %err, "publish_dirty_server_entities failed");
    }
    Ok(Redirect::to("/web/settings"))
}
