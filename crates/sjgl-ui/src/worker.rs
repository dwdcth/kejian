//! 后台 Tokio 工作线程：承接全部 SQLite / 同步 / 排班 / 笔记 / 导入导出 IO，
//! 严禁阻塞 CPUI 主渲染线程。
//!
//! 剪贴板访问也收口在此模块，使用 `arboard` 单例 `Mutex` 适配纯 Wayland 环境。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use chrono::{NaiveDateTime, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use sjgl_ai::contracts::{LlmProviderView, UpsertProviderInput};
use sjgl_core::backend::SjglBackend;
use sjgl_core::entities::{
    ai_messages, ai_providers, ai_sessions, members, note_entity_refs, notes, projects, settings,
    sync_conflicts, sync_state, task_dependencies, tasks, time_entries, users,
};
use sjgl_core::enums::NoteVisibility;
use sjgl_core::short_syntax::{self, ParseContext};
use sjgl_core::timer::assign_lanes;
use sjgl_core::timeline_colors::{synced_setting_id, TIMELINE_COLOR_PREFS_KEY};
use sjgl_core::{
    ConflictStatus, Id, NoteFormat, RiskLevel, SjglError, SjglResult, TaskStatus,
};
use sjgl_import::{export_detailed_csv, export_solidtime_zip, run_import_path, ImportOptions};
use sjgl_notes::directives::CoreSyntaxAdapter;
use sjgl_notes::engine::outline;
use sjgl_notes::fs_sync::export_notes_to_dir;
use sjgl_notes::service::{NewNote, NotesService};
use sjgl_sched::{
    export_proj, DiagnosticSeverity, FixedEvent, LeaveInterval, MemberCapacity, SchedTask,
    SchedulePreview, ScheduleRequest, Scheduler, TaskDep, WorkCalendar, parse_dep_type,
};
use sjgl_sync::conflict::diff_for_ui;
use uuid::Uuid;

use crate::bus::{AppMsg, ExportKind, ToastTone, UiBus, WorkerCmd};
use crate::state::{
    resolve_block_color, AiMessageVm, BlockKind, ConflictFieldVm, ConflictHunkVm, ConflictVm,
    GanttBarVm, MemberVm, NoteRevisionVm, NoteVm, OrgVm, ProjectVm, ProviderVm, ReportRowVm,
    RunningTimerVm, SchedChangeVm, SchedDiagVm, ScheduleVm, SyncStatusVm, TaskVm, TimelineBlock,
    TimelineColorPrefs, ToolAllowVm, WorkspaceSnapshot,
};

const ALLOWLIST_SETTING_KEY: &str = "ai.auto_allow_tools";

/// 进程级唯一 `arboard` 剪贴板（Wayland 下保证数据源常驻）。
fn clipboard() -> Result<MutexGuard<'static, arboard::Clipboard>, String> {
    static CLIP: OnceLock<Result<Mutex<arboard::Clipboard>, String>> = OnceLock::new();
    match CLIP.get_or_init(|| {
        arboard::Clipboard::new()
            .map(Mutex::new)
            .map_err(|e| e.to_string())
    }) {
        Ok(m) => m.lock().map_err(|_| "剪贴板锁异常".to_string()),
        Err(e) => Err(e.clone()),
    }
}

pub fn copy_text(text: &str) -> Result<(), String> {
    clipboard()?
        .set_text(text.to_string())
        .map_err(|e| format!("写入剪贴板失败：{e}"))
}

pub fn paste_text() -> Result<String, String> {
    clipboard()?
        .get_text()
        .map_err(|e| format!("读取剪贴板失败：{e}"))
}

/// 启动唯一后台 Tokio 运行时线程，返回异步无界命令发送端与退出等待句柄。
pub fn spawn_worker(
    bus: UiBus,
) -> (
    tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
    std::thread::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<WorkerCmd>();
    let tx_loop = tx.clone();
    let handle = std::thread::Builder::new()
        .name("sjgl-ui-worker".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    bus.send(AppMsg::Error(format!("启动后台 Tokio 运行时失败：{e}")));
                    return;
                }
            };
            rt.block_on(worker_loop(rx, tx_loop, bus));
        })
        .expect("spawn sjgl-ui-worker thread");
    (tx, handle)
}

struct AutoSyncCfg {
    remote_url: String,
    token: String,
    interval_secs: u64,
    last_run: std::time::Instant,
}

struct WorkerState {
    backend: Option<SjglBackend>,
    org_id: Option<Id>,
    user_id: Option<Id>,
    member_id: Option<Id>,
    report_group_by: String,
    last_preview: Option<SchedulePreview>,
    auto_sync: Option<AutoSyncCfg>,
    sync_in_flight: Arc<AtomicBool>,
    worker_tx: tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
}

struct ResetInFlight(Arc<AtomicBool>);

impl Drop for ResetInFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn local_parse_context() -> ParseContext {
    let local_now = chrono::Local::now();
    ParseContext::new(local_now.date_naive(), Utc::now(), *local_now.offset())
}

async fn worker_loop(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    worker_tx: tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
    bus: UiBus,
) {
    let mut state = WorkerState {
        backend: None,
        org_id: None,
        user_id: None,
        member_id: None,
        report_group_by: "project".into(),
        last_preview: None,
        auto_sync: None,
        sync_in_flight: Arc::new(AtomicBool::new(false)),
        worker_tx,
    };

    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(WorkerCmd::Shutdown) | None => break,
                Some(cmd) => {
                    if let Err(e) = handle_cmd(&mut state, cmd, &bus).await {
                        bus.send(AppMsg::Error(e.to_string()));
                    }
                }
            },
            _ = tick.tick() => {
                let due = state.auto_sync.as_ref().and_then(|cfg| {
                    if cfg.interval_secs > 0
                        && !cfg.remote_url.trim().is_empty()
                        && !cfg.token.trim().is_empty()
                        && state.backend.is_some()
                        && cfg.last_run.elapsed().as_secs() >= cfg.interval_secs
                    {
                        Some((cfg.remote_url.clone(), cfg.token.clone()))
                    } else {
                        None
                    }
                });
                if let Some((remote_url, token)) = due {
                    if let Some(ref mut cfg) = state.auto_sync {
                        cfg.last_run = std::time::Instant::now();
                    }
                    let _ = spawn_sync_task(&state, remote_url, token, &bus, true);
                }
            }
        }
    }
}

async fn handle_cmd(st: &mut WorkerState, cmd: WorkerCmd, bus: &UiBus) -> SjglResult<()> {
    match cmd {
        WorkerCmd::ConnectAndLoad {
            database_url,
            active_org_id,
        } => {
            if let Some(parent) = database_url
                .strip_prefix("sqlite://")
                .and_then(|s| s.split('?').next())
                .map(PathBuf::from)
                .and_then(|p| p.parent().map(PathBuf::from))
            {
                let _ = std::fs::create_dir_all(parent);
            }
            let device_id = format!("desktop-{}", Uuid::new_v4().simple());
            let backend = SjglBackend::connect(&database_url, &device_id).await?;
            let (user, default_org) = backend
                .bootstrap_local_user("本地用户", "local@sjgl.local", "local-sjgl-pass")
                .await?;
            if let Some(db_path) = sjgl_core::backend::sqlite_path_from_url(&database_url)
                && let Err(e) = backend.backup_daily_sqlite(&db_path, 14).await
            {
                tracing::warn!(error = %e, "daily sqlite backup failed");
            }
            let mut chosen: Option<(Id, Id, Id)> = None;
            if let Some(oid) = active_org_id {
                // 优先恢复已配对远端组织的成员身份（重启后保持同步绑定）
                let org_members = members::Entity::find()
                    .filter(members::Column::OrganizationId.eq(oid))
                    .filter(members::Column::DeletedAt.is_null())
                    .all(backend.db())
                    .await?;
                if let Some(m) = org_members
                    .iter()
                    .find(|m| m.user_id == user.id)
                    .or_else(|| org_members.first())
                {
                    chosen = Some((m.user_id, oid, m.id));
                }
            }
            if chosen.is_none() {
                let target_org = active_org_id.unwrap_or(default_org.id);
                let memberships = backend.repos().memberships_of_user(user.id).await?;
                chosen = memberships
                    .iter()
                    .find(|(_, o)| o.id == target_org)
                    .or_else(|| memberships.first())
                    .map(|(m, o)| (user.id, o.id, m.id));
            }
            let Some((uid, org_id, member_id)) = chosen else {
                return Err(SjglError::Internal("无法确定当前组织成员".into()));
            };
            st.org_id = Some(org_id);
            st.user_id = Some(uid);
            st.member_id = Some(member_id);
            st.backend = Some(backend);
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SwitchOrg(org_id) => {
            if let Some(backend) = &st.backend {
                let org_members = members::Entity::find()
                    .filter(members::Column::OrganizationId.eq(org_id))
                    .filter(members::Column::DeletedAt.is_null())
                    .all(backend.db())
                    .await?;
                let picked = st
                    .user_id
                    .and_then(|uid| org_members.iter().find(|m| m.user_id == uid))
                    .or_else(|| org_members.first());
                if let Some(m) = picked {
                    st.org_id = Some(org_id);
                    st.user_id = Some(m.user_id);
                    st.member_id = Some(m.id);
                    st.last_preview = None;
                    reload_and_send(st, bus).await?;
                }
            }
        }
        WorkerCmd::QuickCapture(raw) => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            let ctx = local_parse_context();
            let parsed = short_syntax::parse(&raw, &ctx);
            if parsed.title.trim().is_empty() && parsed.time.is_none() {
                return Err(SjglError::BadRequest("快速录入内容不能为空".into()));
            }
            let project_id = if let Some(ref pname) = parsed.project {
                projects::Entity::find()
                    .filter(projects::Column::OrganizationId.eq(org_id))
                    .filter(projects::Column::DeletedAt.is_null())
                    .all(backend.db())
                    .await?
                    .into_iter()
                    .find(|p| p.name.eq_ignore_ascii_case(pname))
                    .map(|p| p.id)
            } else {
                None
            };
            if let Some(range) = parsed.time {
                let desc = if parsed.title.is_empty() {
                    "快速记录工时"
                } else {
                    &parsed.title
                };
                backend
                    .create_time_entry(
                        org_id,
                        user_id,
                        member_id,
                        project_id,
                        None,
                        desc,
                        false,
                        vec![],
                        range.start,
                        Some(range.end),
                    )
                    .await?;
                bus.toast(ToastTone::Success, format!("已记录工时：{desc}"));
            } else {
                let est = parsed.estimate_minutes;
                let _ = backend
                    .create_task(
                        org_id,
                        &parsed.title,
                        project_id,
                        est.map(|m| i64::from(m) * 60),
                        est,
                        TaskStatus::Todo,
                        500,
                        Some(member_id),
                        None,
                    )
                    .await?;
                bus.toast(ToastTone::Success, format!("已创建任务：{}", parsed.title));
            }
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::StartTimer {
            title,
            project_id,
            task_id,
        } => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            backend
                .start_timer(
                    org_id,
                    user_id,
                    member_id,
                    project_id,
                    task_id,
                    &title,
                    Utc::now(),
                    vec![],
                )
                .await?;
            bus.toast(ToastTone::Success, format!("计时已开始：{title}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::StartDirectiveTimer {
            note_id,
            anchor_id,
            title,
            project_id,
        } => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            let task_id = if let Some(ref aid) = anchor_id {
                note_entity_refs::Entity::find()
                    .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
                    .filter(note_entity_refs::Column::NoteId.eq(note_id))
                    .filter(note_entity_refs::Column::AnchorId.eq(aid))
                    .filter(note_entity_refs::Column::EntityType.eq("task"))
                    .filter(note_entity_refs::Column::DeletedAt.is_null())
                    .one(backend.db())
                    .await?
                    .map(|r| r.entity_id)
            } else {
                None
            };
            backend
                .start_timer(
                    org_id,
                    user_id,
                    member_id,
                    project_id,
                    task_id,
                    &title,
                    Utc::now(),
                    vec![],
                )
                .await?;
            bus.toast(
                ToastTone::Success,
                if task_id.is_some() {
                    format!("已关联任务并开始计时：{title}")
                } else {
                    format!("计时已开始：{title}")
                },
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::StopTimer(entry_id) => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            backend.stop_timer(org_id, entry_id, Some(Utc::now())).await?;
            bus.toast(ToastTone::Info, "计时已停止");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::StopAllTimers => {
            let (backend, org_id, _, member_id) = require_ctx(st)?;
            let running = backend
                .repos()
                .running_entries_of_member(org_id, member_id)
                .await?;
            let count = running.len();
            for e in running {
                let _ = backend.stop_timer(org_id, e.id, Some(Utc::now())).await;
            }
            bus.toast(ToastTone::Info, format!("已停止 {count} 个运行中计时器"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::CreateTimeEntry {
            title,
            project_id,
            task_id,
            start,
            end,
            color_override,
        } => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            let ctx = local_parse_context();
            let parsed = short_syntax::parse(&title, &ctx);
            let resolved_proj = if project_id.is_some() {
                project_id
            } else if let Some(ref pname) = parsed.project {
                projects::Entity::find()
                    .filter(projects::Column::OrganizationId.eq(org_id))
                    .filter(projects::Column::DeletedAt.is_null())
                    .all(backend.db())
                    .await?
                    .into_iter()
                    .find(|p| p.name.eq_ignore_ascii_case(pname))
                    .map(|p| p.id)
            } else {
                None
            };
            let clean_title = if title.trim().is_empty() {
                "时间记录"
            } else {
                title.trim()
            };
            let color_hex_owned = color_override.map(crate::theme::format_hex_rgb);
            backend
                .create_time_entry_with_color(
                    org_id,
                    user_id,
                    member_id,
                    resolved_proj,
                    task_id,
                    clean_title,
                    true,
                    vec![],
                    start,
                    end,
                    color_hex_owned.as_deref(),
                )
                .await?;
            bus.toast(
                ToastTone::Success,
                if end.is_none() {
                    format!("计时已开始：{clean_title}")
                } else {
                    format!("已记录工时：{clean_title}")
                },
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::UpdateTimeEntry {
            entry_id,
            title,
            project_id,
            start,
            end,
            color_override,
        } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let hex_owned = color_override.map(|ov| ov.map(crate::theme::format_hex_rgb));
            let color_patch = hex_owned.as_ref().map(|ov| ov.as_deref());
            if let Err(e) = backend
                .update_time_entry_with_color(
                    org_id,
                    entry_id,
                    None,
                    project_id,
                    None,
                    start,
                    end,
                    None,
                    None,
                    title,
                    None,
                    color_patch,
                )
                .await
            {
                bus.send(AppMsg::Error(e.to_string()));
                reload_and_send(st, bus).await?;
                return Ok(());
            }
            bus.toast(ToastTone::Info, "时间记录已更新");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::DeleteTimeEntry(entry_id) => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            backend.delete_time_entry(org_id, entry_id).await?;
            bus.toast(ToastTone::Info, "已删除时间记录");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SplitTimeEntry { entry_id, split_at } => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            let existing = backend
                .repos()
                .time_entry_find_in_org(entry_id, org_id)
                .await?
                .ok_or_else(|| SjglError::NotFound("time entry".into()))?;
            let Some(orig_end) = existing.end_ else {
                return Err(SjglError::BadRequest("运行中的计时无法拆分，请先停止".into()));
            };
            let split_naive = split_at.naive_utc();
            if split_naive <= existing.start || split_naive >= orig_end {
                return Err(SjglError::BadRequest("拆分时间必须位于起止区间内部".into()));
            }
            let orig_end_utc = chrono::DateTime::<Utc>::from_naive_utc_and_offset(orig_end, Utc);
            let tags: Vec<Uuid> = serde_json::from_value(existing.tags.clone()).unwrap_or_default();
            backend
                .update_time_entry(
                    org_id,
                    entry_id,
                    None,
                    None,
                    None,
                    None,
                    Some(Some(split_at)),
                    None,
                    None,
                    None,
                    None,
                )
                .await?;
            backend
                .create_time_entry_with_color(
                    org_id,
                    user_id,
                    member_id,
                    existing.project_id,
                    existing.task_id,
                    &existing.description,
                    existing.billable,
                    tags,
                    split_at,
                    Some(orig_end_utc),
                    existing.color.as_deref(),
                )
                .await?;
            bus.toast(ToastTone::Success, "已拆分为两段连续时间记录");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SaveTimelineColorPrefs(prefs) => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let prefs = prefs.normalized();
            save_timeline_color_prefs(backend, org_id, user_id, &prefs).await?;
            bus.toast(ToastTone::Success, "时间块配色已保存");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::ClearAllTimeEntryColors => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let cleared = backend.clear_all_time_entry_colors(org_id, None).await?;
            bus.toast(
                ToastTone::Success,
                format!("已清除 {cleared} 条时间块的独立配色"),
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::UpdateProjectColor {
            project_id,
            color_hex,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let rgb = crate::theme::parse_hex_rgb(&color_hex)
                .ok_or_else(|| SjglError::BadRequest("无效的项目色值，应为 #RRGGBB".into()))?;
            let normalized_hex = crate::theme::format_hex_rgb(rgb);
            let existing = projects::Entity::find_by_id(project_id)
                .filter(projects::Column::OrganizationId.eq(org_id))
                .filter(projects::Column::DeletedAt.is_null())
                .one(backend.db())
                .await?
                .ok_or_else(|| SjglError::NotFound("project".into()))?;
            let next_ver = existing.sync_version + 1;
            let now = Utc::now().naive_utc();
            let mut am: projects::ActiveModel = existing.into();
            am = am.reset_all();
            am.color = Set(normalized_hex);
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(0);
            am.sync_version = Set(next_ver);
            am.last_modified_by = Set(Some(user_id));
            am.last_device_id = Set(Some(backend.device_id().to_string()));
            am.update(backend.db()).await?;
            bus.toast(ToastTone::Success, "项目配色已更新");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::CreateTask {
            title,
            project_id,
            estimate_minutes,
        } => {
            let (backend, org_id, _, member_id) = require_ctx(st)?;
            let _ = backend
                .create_task(
                    org_id,
                    &title,
                    project_id,
                    estimate_minutes.map(|m| i64::from(m) * 60),
                    estimate_minutes,
                    TaskStatus::Todo,
                    500,
                    Some(member_id),
                    None,
                )
                .await?;
            bus.toast(ToastTone::Success, format!("已添加任务：{title}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SetTaskStatus { task_id, status } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            backend.set_task_status(org_id, task_id, status).await?;
            bus.toast(ToastTone::Success, format!("任务状态已更新为 {}", status.as_str()));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::CreateNote {
            title,
            project_id,
            parent_note_id,
            is_folder,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let created = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility: NoteVisibility::Org,
                    title: title.clone(),
                    format: if is_folder {
                        NoteFormat::Folder
                    } else {
                        NoteFormat::Docxml
                    },
                    body: if is_folder {
                        String::new()
                    } else {
                        let md = format!("# {title}\n\n- [ ] 待办事项 +项目 30m\n");
                        sjgl_notes::engine::markdown_to_docxml(&md, &title)
                    },
                    project_id,
                    task_id: None,
                    time_entry_id: None,
                    parent_note_id,
                    tags: vec![],
                    auto_extract_tasks: !is_folder,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            bus.send(AppMsg::NoteCreated {
                note_id: created.id,
                is_folder,
            });
            bus.toast(
                ToastTone::Success,
                if is_folder {
                    format!("已创建文件夹：{title}")
                } else {
                    format!("已创建笔记：{title}")
                },
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::CreateNoteWithBody {
            title,
            body_md,
            project_id,
            parent_note_id,
            tags,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let body = sjgl_notes::engine::markdown_to_docxml(&body_md, &title);
            let created = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility: NoteVisibility::Org,
                    title: title.clone(),
                    format: NoteFormat::Docxml,
                    body,
                    project_id,
                    task_id: None,
                    time_entry_id: None,
                    parent_note_id,
                    tags,
                    auto_extract_tasks: true,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            bus.send(AppMsg::NoteCreated {
                note_id: created.id,
                is_folder: false,
            });
            bus.toast(ToastTone::Success, format!("已保存为新笔记：{title}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SetReportGroupBy(key) => {
            st.report_group_by = key;
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::RenameNote { note_id, title } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let _ = svc
                .update_meta(org_id, note_id, Some(title.clone()), None, None, None, None)
                .await?;
            bus.toast(ToastTone::Success, format!("已重命名为：{title}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::DuplicateNote { note_id } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let src = svc.get_note(org_id, note_id).await?;
            if src.format == "folder" {
                return Ok(());
            }
            let src_format = src.format_enum();
            let copy_title = format!("{} 副本", src.title);
            let tags: Vec<String> = serde_json::from_value(src.tags).unwrap_or_default();
            let visibility = if src.visibility == "private" {
                NoteVisibility::Private
            } else {
                NoteVisibility::Org
            };
            let created = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility,
                    title: copy_title.clone(),
                    format: src_format,
                    body: src.body,
                    project_id: src.project_id,
                    task_id: src.task_id,
                    time_entry_id: src.time_entry_id,
                    parent_note_id: src.parent_note_id,
                    tags,
                    auto_extract_tasks: src.auto_extract_tasks,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            bus.send(AppMsg::NoteCreated {
                note_id: created.id,
                is_folder: false,
            });
            bus.toast(ToastTone::Success, format!("已复制笔记副本：{copy_title}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::MoveNote {
            note_id,
            parent_note_id,
        } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let _ = svc.move_note(org_id, note_id, parent_note_id).await?;
            bus.toast(ToastTone::Success, "已移动位置");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::DeleteNote { note_id } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            svc.delete_note_or_folder(org_id, note_id).await?;
            bus.toast(ToastTone::Info, "已删除（子项已自动上移）");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::OpenOrCreateDailyNote { date_str } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let all = svc.list_notes(org_id, user_id, false).await?;
            if let Some(existing) = all
                .iter()
                .find(|n| n.format != "folder" && n.title == date_str)
            {
                bus.send(AppMsg::NoteCreated {
                    note_id: existing.id,
                    is_folder: false,
                });
                reload_and_send(st, bus).await?;
                return Ok(());
            }
            let folder_id = if let Some(f) = all
                .iter()
                .find(|n| n.format == "folder" && n.title == "日记")
            {
                f.id
            } else {
                let f = svc
                    .create_note(NewNote {
                        organization_id: org_id,
                        author_id: user_id,
                        visibility: NoteVisibility::Private,
                        title: "日记".into(),
                        format: NoteFormat::Folder,
                        body: String::new(),
                        project_id: None,
                        task_id: None,
                        time_entry_id: None,
                        parent_note_id: None,
                        tags: vec![],
                        auto_extract_tasks: false,
                        device_id: Some(backend.device_id().to_string()),
                    })
                    .await?;
                f.id
            };
            let body = sjgl_notes::engine::markdown_to_docxml(
                &format!(
                    "# {date_str}\n\n## 今日重点\n\n- [ ] \n\n## 时间记录\n\n- @time 09:00-09:30 晨间规划\n"
                ),
                &date_str,
            );
            let created = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility: NoteVisibility::Private,
                    title: date_str.clone(),
                    format: NoteFormat::Docxml,
                    body,
                    project_id: None,
                    task_id: None,
                    time_entry_id: None,
                    parent_note_id: Some(folder_id),
                    tags: vec!["日记".into()],
                    auto_extract_tasks: true,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            bus.send(AppMsg::NoteCreated {
                note_id: created.id,
                is_folder: false,
            });
            bus.toast(ToastTone::Success, format!("已打开今日日记：{date_str}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::UpdateNoteMeta {
            note_id,
            pinned,
            tags,
            visibility,
        } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let _ = svc
                .update_meta(org_id, note_id, None, pinned, None, None, tags)
                .await?;
            if let Some(vis) = visibility {
                let model = svc.get_note(org_id, note_id).await?;
                let next_ver = model.sync_version + 1;
                let mut am: notes::ActiveModel = model.into();
                am.visibility = Set(vis);
                am.updated_at = Set(Some(Utc::now().naive_utc()));
                am.sync_seq = Set(0);
                am.sync_version = Set(next_ver);
                am.update(backend.db()).await?;
            }
            bus.toast(ToastTone::Success, "文档属性已更新");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::RestoreNoteRevision {
            note_id,
            revision_id,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let updated = svc
                .restore_revision(org_id, note_id, revision_id, user_id)
                .await?;
            bus.send(AppMsg::NoteSaved {
                note_id,
                new_body: updated.body,
                created_count: 0,
                save_token: 0,
                silent: false,
            });
            bus.toast(ToastTone::Success, "已恢复到选中历史版本");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::LinkMentionInNote {
            source_note_id,
            target_title,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let src = svc.get_note(org_id, source_note_id).await?;
            if let Some(updated_body) = crate::app::link_first_mention_for_format(
                &src.body,
                &src.title,
                src.format_enum(),
                &target_title,
            ) {
                let ctx = local_parse_context();
                let adapter = CoreSyntaxAdapter::new(&ctx);
                let syntax = adapter.syntax();
                let mut sink = BufferingSink::default();
                let _ = svc
                    .save_body(
                        org_id,
                        source_note_id,
                        &updated_body,
                        "潜在提及转双链",
                        user_id,
                        Some(backend.device_id()),
                        &syntax,
                        &mut sink,
                    )
                    .await?;
                bus.toast(ToastTone::Success, format!("已转为双链：[[{target_title}]]"));
                reload_and_send(st, bus).await?;
            }
        }
        WorkerCmd::WakeAfterMs(ms) => {
            let bus_wake = bus.clone();
            let delay = std::time::Duration::from_millis(ms.min(10_000));
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                bus_wake.wake();
            });
        }
        WorkerCmd::SaveNote {
            note_id,
            body,
            auto_extract,
            save_token,
            silent,
        } => {
            let save_res: SjglResult<(String, usize)> = async {
                let (backend, org_id, user_id, member_id) = require_ctx(st)?;
                let svc = NotesService::new(backend.db().clone());
                let existing = svc.get_note(org_id, note_id).await?;
                let _ = svc
                    .update_meta(org_id, note_id, None, None, None, Some(auto_extract), None)
                    .await?;
                let ctx = local_parse_context();
                let adapter = CoreSyntaxAdapter::new(&ctx);
                let syntax = adapter.syntax();
                let mut sink = BufferingSink::default();
                let summary = if silent { "自动保存" } else { "桌面端保存" };
                let (updated, outcome) = svc
                    .save_body(
                        org_id,
                        note_id,
                        &body,
                        summary,
                        user_id,
                        Some(backend.device_id()),
                        &syntax,
                        &mut sink,
                    )
                    .await?;
                // 按预分配 id 异步落库 D13 实体（保证 note_entity_refs.entity_id 与业务表主键严格一致，零 block_on）。
                let now_naive = Utc::now().naive_utc();
                for op in sink.ops {
                    match op {
                        PendingDirectiveOp::CreateTask {
                            entity_id,
                            title,
                            done,
                            estimate,
                        } => {
                            let status = if done { TaskStatus::Done } else { TaskStatus::Todo };
                            let mut am = tasks::ActiveModel {
                                id: Set(entity_id),
                                name: Set(title),
                                project_id: Set(existing.project_id),
                                organization_id: Set(org_id),
                                estimated_time: Set(estimate.map(|m| i64::from(m) * 60)),
                                estimate_minutes: Set(estimate),
                                priority: Set(500),
                                assignee_id: Set(Some(member_id)),
                                created_at: Set(Some(now_naive)),
                                updated_at: Set(Some(now_naive)),
                                sync_seq: Set(0),
                                sync_version: Set(1),
                                last_modified_by: Set(Some(user_id)),
                                last_device_id: Set(Some(backend.device_id().to_string())),
                                ..Default::default()
                            };
                            am.set_status(status);
                            tasks::Entity::insert(am).exec(backend.db()).await?;
                        }
                        PendingDirectiveOp::UpdateTask { entity_id, done } => {
                            let status = if done { TaskStatus::Done } else { TaskStatus::Todo };
                            backend.set_task_status(org_id, entity_id, status).await?;
                        }
                        PendingDirectiveOp::CreateTimeEntry {
                            entity_id,
                            title,
                            start,
                            end,
                        } => {
                            let am = time_entries::ActiveModel {
                                id: Set(entity_id),
                                description: Set(title),
                                start: Set(start.naive_utc()),
                                end_: Set(Some(end.naive_utc())),
                                billable: Set(false),
                                type_: Set("work".into()),
                                tags: Set(serde_json::json!([])),
                                user_id: Set(user_id),
                                member_id: Set(member_id),
                                is_imported: Set(false),
                                organization_id: Set(org_id),
                                project_id: Set(existing.project_id),
                                task_id: Set(existing.task_id),
                                created_at: Set(Some(now_naive)),
                                updated_at: Set(Some(now_naive)),
                                sync_seq: Set(0),
                                sync_version: Set(1),
                                last_modified_by: Set(Some(user_id)),
                                last_device_id: Set(Some(backend.device_id().to_string())),
                                ..Default::default()
                            };
                            time_entries::Entity::insert(am).exec(backend.db()).await?;
                        }
                    }
                }
                Ok((updated.body, outcome.created_total()))
            }
            .await;

            match save_res {
                Ok((new_body, created_count)) => {
                    bus.send(AppMsg::NoteSaved {
                        note_id,
                        new_body,
                        created_count,
                        save_token,
                        silent,
                    });
                    if !silent || created_count > 0 {
                        reload_and_send(st, bus).await?;
                    }
                }
                Err(e) => {
                    bus.send(AppMsg::NoteSaveFailed {
                        note_id,
                        save_token,
                        error: e.to_string(),
                    });
                }
            }
        }
        WorkerCmd::SaveNoteImage { bytes, caption } => {
            let (_, org_id, _, _) = require_ctx(st)?;
            let storage = sjgl_core::storage::Storage::default();
            let (url, _ext) = sjgl_notes::image_store::save_note_image(&storage, org_id, &bytes)?;
            bus.send(AppMsg::NoteImageSaved { url, caption });
            bus.toast(ToastTone::Success, "图片已保存并插入笔记");
        }
        WorkerCmd::RescheduleTaskTomorrow { task_id } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let task = backend
                .repos()
                .task_find_in_org(task_id, org_id)
                .await?
                .ok_or_else(|| SjglError::NotFound("task".into()))?;
            let tomorrow = (Utc::now() + chrono::Duration::days(1))
                .date_naive()
                .and_hms_opt(18, 0, 0)
                .map(|nd| chrono::DateTime::<Utc>::from_naive_utc_and_offset(nd, Utc));
            let mut am: tasks::ActiveModel = task.into();
            am = am.reset_all();
            am.due_at = Set(tomorrow);
            am.updated_at = Set(Some(Utc::now().naive_utc()));
            am.sync_seq = Set(0);
            am.last_modified_by = Set(Some(user_id));
            am.last_device_id = Set(Some(backend.device_id().to_string()));
            am.update(backend.db()).await?;
            bus.toast(ToastTone::Info, "已将逾期任务改期至明天");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::ToggleTaskPin { task_id } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let task = backend
                .repos()
                .task_find_in_org(task_id, org_id)
                .await?
                .ok_or_else(|| SjglError::NotFound("task".into()))?;
            let next = !task.schedule_pinned;
            let mut am: tasks::ActiveModel = task.into();
            am = am.reset_all();
            am.schedule_pinned = Set(next);
            am.updated_at = Set(Some(Utc::now().naive_utc()));
            am.sync_seq = Set(0);
            am.last_modified_by = Set(Some(user_id));
            am.last_device_id = Set(Some(backend.device_id().to_string()));
            am.update(backend.db()).await?;
            bus.toast(
                ToastTone::Info,
                format!("任务排班已{}", if next { "锁定" } else { "解锁" }),
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SetNoteAutoExtract { note_id, enabled } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            svc.update_meta(org_id, note_id, None, None, None, Some(enabled), None)
                .await?;
            bus.toast(
                ToastTone::Info,
                if enabled {
                    "已开启本笔记 D13 自动提取"
                } else {
                    "已关闭本笔记 D13 自动提取"
                },
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::PreviewSchedule => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let req = load_schedule_request(backend, org_id).await?;
            let preview = Scheduler::preview(&req)?;
            let msg = format!(
                "排班预览完成：{} 项变更，{} 条诊断",
                preview.changes.len(),
                preview.diagnostics.len()
            );
            st.last_preview = Some(preview);
            bus.toast(ToastTone::Info, msg);
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::ApplySchedule => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let preview = match st.last_preview.clone() {
                Some(p) => p,
                None => {
                    let req = load_schedule_request(backend, org_id).await?;
                    Scheduler::preview(&req)?
                }
            };
            let mut applied = 0usize;
            for ch in &preview.changes {
                if let Some(t) = tasks::Entity::find_by_id(ch.task_id)
                    .filter(tasks::Column::OrganizationId.eq(org_id))
                    .one(backend.db())
                    .await?
                {
                    if t.schedule_pinned {
                        continue;
                    }
                    let mut am: tasks::ActiveModel = t.into();
                    am = am.reset_all();
                    am.scheduled_start = Set(ch.new_start.map(|d| d.and_utc()));
                    am.scheduled_end = Set(ch.new_end.map(|d| d.and_utc()));
                    am.updated_at = Set(Some(Utc::now().naive_utc()));
                    am.sync_seq = Set(0);
                    let _ = tasks::Entity::update(am).exec(backend.db()).await?;
                    applied += 1;
                }
            }
            st.last_preview = None;
            bus.toast(ToastTone::Success, format!("已应用 {applied} 项排班变更"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::PairRemote { remote_url, token } => {
            let backend = st
                .backend
                .as_ref()
                .ok_or_else(|| SjglError::Internal("本地数据库尚未初始化".into()))?;
            let paired = crate::sync_engine::pair_with_remote(
                backend.db(),
                backend.device_id(),
                &remote_url,
                &token,
                st.org_id,
            )
            .await?;
            st.user_id = Some(paired.user_id);
            st.org_id = Some(paired.org_id);
            st.member_id = Some(paired.member_id);
            st.last_preview = None;
            bus.send(AppMsg::RemoteBound {
                org_id: paired.org_id,
            });
            bus.toast(
                ToastTone::Success,
                format!("已绑定远端账号 {} · 组织「{}」", paired.user_name, paired.org_name),
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SyncNow { remote_url, token } => {
            spawn_sync_task(st, remote_url, token, bus, false)?;
        }
        WorkerCmd::RefreshSnapshot => {
            if st.backend.is_some() {
                reload_and_send(st, bus).await?;
            }
        }
        WorkerCmd::ConfigureAutoSync {
            remote_url,
            token,
            interval_secs,
        } => {
            if interval_secs == 0 || remote_url.trim().is_empty() || token.trim().is_empty() {
                st.auto_sync = None;
            } else {
                st.auto_sync = Some(AutoSyncCfg {
                    remote_url,
                    token,
                    interval_secs,
                    last_run: std::time::Instant::now(),
                });
            }
        }
        WorkerCmd::ResolveConflict {
            conflict_id,
            resolution,
            remote_url,
            token,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let url_opt = (!remote_url.trim().is_empty()).then_some(remote_url.as_str());
            let tok_opt = (!token.trim().is_empty()).then_some(token.as_str());
            crate::sync_engine::resolve_conflict_remote_or_local(
                backend.db(),
                backend.device_id(),
                org_id,
                user_id,
                conflict_id,
                resolution,
                url_opt,
                tok_opt,
            )
            .await?;
            bus.send(AppMsg::ConflictResolved(conflict_id));
            bus.toast(
                ToastTone::Success,
                if url_opt.is_some() && tok_opt.is_some() {
                    "冲突已在远端权威裁决并同步至本地"
                } else {
                    "冲突已在本地裁决并更新业务表"
                },
            );
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::RunImport {
            kind,
            path,
            dry_run,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let opts = ImportOptions {
                organization_id: org_id,
                actor_user_id: user_id,
                dry_run,
            };
            let summary = run_import_path(backend.db(), kind, &path, &opts).await?;
            bus.send(AppMsg::ImportFinished(summary));
            if !dry_run {
                reload_and_send(st, bus).await?;
            }
        }
        WorkerCmd::RunExport { kind, out_path } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let summary = match kind {
                ExportKind::SolidtimeZip => {
                    let bytes = export_solidtime_zip(backend.db(), org_id).await?;
                    std::fs::write(&out_path, bytes)?;
                    "Solidtime 兼容 ZIP 已导出".to_string()
                }
                ExportKind::Csv => {
                    let csv = export_detailed_csv(backend.db(), org_id).await?;
                    std::fs::write(&out_path, csv)?;
                    "工时明细 CSV 已导出".to_string()
                }
                ExportKind::MdDir => {
                    let svc = NotesService::new(backend.db().clone());
                    let list = svc.list_notes(org_id, user_id, true).await?;
                    let n = export_notes_to_dir(&list, &out_path)?;
                    format!("已导出 {n} 篇 Markdown 笔记")
                }
                ExportKind::Proj => {
                    let req = load_schedule_request(backend, org_id).await?;
                    let dsl = export_proj(&req);
                    std::fs::write(&out_path, dsl)?;
                    ".proj 排班文件已导出".to_string()
                }
            };
            bus.send(AppMsg::ExportFinished {
                path: out_path.display().to_string(),
                summary,
            });
        }
        WorkerCmd::UpdateTimerPolicy {
            allow_multiple,
            allow_overlapping,
        } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            backend
                .set_timer_policy(org_id, allow_multiple, allow_overlapping)
                .await?;
            bus.toast(ToastTone::Success, "组织计时策略已保存");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SaveToolAllowlist { allowed_tools } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let registry = sjgl_ai::ToolRegistry::with_default_tools();
            let filtered: Vec<String> = allowed_tools
                .into_iter()
                .filter(|name| {
                    registry
                        .get(name)
                        .is_some_and(|t| t.risk() == RiskLevel::WriteLow)
                })
                .collect();
            let value = serde_json::json!(filtered);
            let now = Utc::now().naive_utc();
            if let Some(existing) = settings::Entity::find()
                .filter(settings::Column::Key.eq(ALLOWLIST_SETTING_KEY))
                .filter(settings::Column::Scope.eq("synced"))
                .filter(settings::Column::OrganizationId.eq(org_id))
                .one(backend.db())
                .await?
            {
                let mut am: settings::ActiveModel = existing.into();
                am = am.reset_all();
                am.value_json = Set(value);
                am.updated_at = Set(Some(now));
                am.deleted_at = Set(None);
                am.sync_seq = Set(0);
                am.last_modified_by = Set(Some(user_id));
                am.last_device_id = Set(Some(backend.device_id().to_string()));
                am.update(backend.db()).await?;
            } else {
                settings::ActiveModel {
                    id: Set(synced_setting_id(org_id, ALLOWLIST_SETTING_KEY)),
                    key: Set(ALLOWLIST_SETTING_KEY.to_string()),
                    scope: Set("synced".to_string()),
                    organization_id: Set(Some(org_id)),
                    value_json: Set(value),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    sync_seq: Set(0),
                    sync_version: Set(1),
                    deleted_at: Set(None),
                    last_modified_by: Set(Some(user_id)),
                    last_device_id: Set(Some(backend.device_id().to_string())),
                }
                .insert(backend.db())
                .await?;
            }
            bus.toast(ToastTone::Success, "AI 工具免确认白名单已持久化");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SendAiMessage {
            prompt,
            auto_allow_tools,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let req = sjgl_ai::contracts::ChatRequest {
                organization_id: org_id,
                user_id,
                session_id: None,
                provider_id: None,
                message: prompt,
                auto_allow_tools,
            };
            let registry = sjgl_ai::ToolRegistry::with_default_tools()
                .with_device_id(backend.device_id());
            let resp = sjgl_ai::AiService::new()
                .chat(backend.db(), None, &registry, req, backend.device_id())
                .await?;
            bus.send(AppMsg::AiReply { text: resp.reply });
            if !resp.pending_actions.is_empty() {
                bus.toast(
                    ToastTone::Info,
                    format!("已生成 {} 条待确认 AI 操作卡片", resp.pending_actions.len()),
                );
            }
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::DecideAiActions {
            approved_ids,
            rejected_ids,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            for id in approved_ids {
                sjgl_ai::pending::approve_pending(
                    backend.db(),
                    None,
                    org_id,
                    user_id,
                    id,
                    backend.device_id(),
                )
                .await?;
            }
            for id in rejected_ids {
                sjgl_ai::pending::reject_pending(
                    backend.db(),
                    None,
                    org_id,
                    user_id,
                    id,
                    backend.device_id(),
                )
                .await?;
            }
            bus.toast(ToastTone::Success, "待确认 AI 操作已处理");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SaveProvider {
            name,
            base_url,
            model,
            api_key,
            enabled,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let input = UpsertProviderInput {
                id: None,
                organization_id: Some(org_id),
                name,
                base_url,
                model,
                api_key,
                enabled,
            };
            sjgl_ai::providers::upsert_provider(
                backend.db(),
                user_id,
                input,
                backend.device_id(),
            )
            .await?;
            bus.toast(ToastTone::Success, "AI 提供商已安全加密保存（密钥已脱敏）");
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::Shutdown => {}
    }
    Ok(())
}

fn require_ctx(st: &WorkerState) -> SjglResult<(&SjglBackend, Id, Id, Id)> {
    match (&st.backend, st.org_id, st.user_id, st.member_id) {
        (Some(b), Some(o), Some(u), Some(m)) => Ok((b, o, u, m)),
        _ => Err(SjglError::Internal("本地数据库尚未初始化".into())),
    }
}

fn spawn_sync_task(
    st: &WorkerState,
    remote_url: String,
    token: String,
    bus: &UiBus,
    is_auto: bool,
) -> SjglResult<()> {
    let (backend, org_id, user_id, _) = require_ctx(st)?;
    if remote_url.trim().is_empty() {
        if is_auto {
            return Ok(());
        }
        return Err(SjglError::BadRequest("请先填写远端 Server URL".into()));
    }
    if st
        .sync_in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        if !is_auto {
            bus.toast(ToastTone::Info, "同步正在后台进行中，请稍候");
        }
        return Ok(());
    }
    let db = backend.db().clone();
    let device_id = backend.device_id().to_string();
    let bus_bg = bus.clone();
    let worker_tx = st.worker_tx.clone();
    let in_flight = Arc::clone(&st.sync_in_flight);
    tokio::spawn(async move {
        let _guard = ResetInFlight(in_flight);
        match execute_sync_now(
            db,
            device_id,
            org_id,
            user_id,
            remote_url,
            token,
            &bus_bg,
            &worker_tx,
        )
        .await
        {
            Ok(()) => {
                let _ = worker_tx.send(WorkerCmd::RefreshSnapshot);
            }
            Err(e) => {
                let prefix = if is_auto { "自动同步失败：" } else { "同步失败：" };
                bus_bg.send(AppMsg::SyncFinished {
                    message: format!("{prefix}{e}"),
                    ok: false,
                });
                let _ = worker_tx.send(WorkerCmd::RefreshSnapshot);
            }
        }
    });
    Ok(())
}

async fn execute_sync_now(
    db: sea_orm::DatabaseConnection,
    device_id: String,
    mut org_id: Id,
    mut user_id: Id,
    remote_url: String,
    token: String,
    bus: &UiBus,
    worker_tx: &tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
) -> SjglResult<()> {
    let trimmed_url = remote_url.trim().trim_end_matches('/');
    let already_bound = sync_state::Entity::find_by_id(org_id)
        .one(&db)
        .await?
        .and_then(|s| s.remote_url)
        .is_some_and(|u| u.trim_end_matches('/') == trimmed_url);
    if !already_bound {
        let paired = crate::sync_engine::pair_with_remote(
            &db,
            &device_id,
            trimmed_url,
            &token,
            Some(org_id),
        )
        .await?;
        org_id = paired.org_id;
        user_id = paired.user_id;
        bus.send(AppMsg::RemoteBound { org_id });
        let _ = worker_tx.send(WorkerCmd::SwitchOrg(org_id));
    }
    let summary = crate::sync_engine::sync_once(
        &db,
        &device_id,
        org_id,
        user_id,
        trimmed_url,
        &token,
        200,
    )
    .await?;
    let img_suffix = if summary.images_uploaded > 0 || summary.images_downloaded > 0 {
        format!(
            "，图片 ↑{} ↓{}",
            summary.images_uploaded, summary.images_downloaded
        )
    } else {
        String::new()
    };
    bus.send(AppMsg::SyncFinished {
        message: format!(
            "同步完成：推送 {}，自动合并 {}，冲突 {}，拉取 {}{img_suffix}，游标 {}",
            summary.pushed, summary.merged, summary.conflicts, summary.pulled, summary.next_seq
        ),
        ok: true,
    });
    Ok(())
}

enum PendingDirectiveOp {
    CreateTask {
        entity_id: Id,
        title: String,
        done: bool,
        estimate: Option<i32>,
    },
    UpdateTask {
        entity_id: Id,
        done: bool,
    },
    CreateTimeEntry {
        entity_id: Id,
        title: String,
        start: chrono::DateTime<Utc>,
        end: chrono::DateTime<Utc>,
    },
}

#[derive(Default)]
struct BufferingSink {
    ops: Vec<PendingDirectiveOp>,
}

impl sjgl_notes::directives::EntitySink for BufferingSink {
    fn create_task(
        &mut self,
        _anchor: &sjgl_core::AnchorId,
        d: &sjgl_core::NoteDirective,
    ) -> SjglResult<Id> {
        let entity_id = Uuid::new_v4();
        let done = matches!(d.kind, sjgl_core::DirectiveKind::Task { done: true });
        self.ops.push(PendingDirectiveOp::CreateTask {
            entity_id,
            title: d.text.title.clone(),
            done,
            estimate: d.text.estimate_minutes,
        });
        Ok(entity_id)
    }

    fn update_task(
        &mut self,
        _anchor: &sjgl_core::AnchorId,
        entity_id: Id,
        d: &sjgl_core::NoteDirective,
    ) -> SjglResult<()> {
        let done = matches!(d.kind, sjgl_core::DirectiveKind::Task { done: true });
        self.ops
            .push(PendingDirectiveOp::UpdateTask { entity_id, done });
        Ok(())
    }

    fn create_time_entry(
        &mut self,
        _anchor: &sjgl_core::AnchorId,
        d: &sjgl_core::NoteDirective,
    ) -> SjglResult<Id> {
        let entity_id = Uuid::new_v4();
        let now = Utc::now();
        let (start, end) = d.text.time.map(|r| (r.start, r.end)).unwrap_or((now, now));
        self.ops.push(PendingDirectiveOp::CreateTimeEntry {
            entity_id,
            title: d.text.title.clone(),
            start,
            end,
        });
        Ok(entity_id)
    }

    fn update_time_entry(
        &mut self,
        _anchor: &sjgl_core::AnchorId,
        _entity_id: Id,
        _d: &sjgl_core::NoteDirective,
    ) -> SjglResult<()> {
        Ok(())
    }

    fn line_removed(&mut self, _anchor: &sjgl_core::AnchorId, _entity_id: Id) -> SjglResult<()> {
        Ok(())
    }

    fn write_note_body(&mut self, _body: &str) -> SjglResult<()> {
        Ok(())
    }
}

async fn load_schedule_request(backend: &SjglBackend, org_id: Id) -> SjglResult<ScheduleRequest> {
    let org = backend.repos().find_organization(org_id).await?;
    let mut req = ScheduleRequest::new(org_id, org.name);
    req.calendar = WorkCalendar {
        workdays_mask: org.workdays_mask as u8,
        workday_start: parse_hhmm_minutes(&org.workday_start).unwrap_or(9 * 60),
        workday_end: parse_hhmm_minutes(&org.workday_end).unwrap_or(18 * 60),
    };
    req.schedule_from = Utc::now().date_naive();
    req.now = Utc::now().naive_utc();
    req.horizon_days = 14;

    let db_members = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(org_id))
        .filter(members::Column::DeletedAt.is_null())
        .all(backend.db())
        .await?;
    for m in &db_members {
        let u = users::Entity::find_by_id(m.user_id)
            .one(backend.db())
            .await?;
        req.members.push(MemberCapacity {
            member_id: m.id,
            name: u.map(|u| u.name).unwrap_or_else(|| "成员".into()),
            daily_capacity_minutes: org.default_daily_capacity_minutes,
        });
    }

    let deps = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org_id))
        .filter(task_dependencies::Column::DeletedAt.is_null())
        .all(backend.db())
        .await?;
    let mut dep_map: BTreeMap<Id, Vec<TaskDep>> = BTreeMap::new();
    for d in deps {
        dep_map.entry(d.successor_id).or_default().push(TaskDep {
            predecessor_id: d.predecessor_id,
            dep_type: parse_dep_type(&d.dep_type).unwrap_or(sjgl_core::DepType::Fs),
            lag_minutes: d.lag_minutes,
        });
    }

    let db_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::DeletedAt.is_null())
        .all(backend.db())
        .await?;
    for t in db_tasks {
        let status = t.status_enum();
        if matches!(status, TaskStatus::Done | TaskStatus::Dropped) {
            continue;
        }
        req.tasks.push(SchedTask {
            task_id: t.id,
            title: t.name,
            status,
            estimate_minutes: t.estimate_minutes,
            duration_minutes: t.estimate_minutes,
            minutes_spent: (t.spent_time / 60) as i32,
            priority: t.priority,
            deadline: t.due_at.map(|d| d.date_naive()),
            assignee: t.assignee_id,
            deps: dep_map.remove(&t.id).unwrap_or_default(),
            schedule_pinned: t.schedule_pinned,
            scheduled_start: t.scheduled_start.map(|d| d.naive_utc()),
            scheduled_end: t.scheduled_end.map(|d| d.naive_utc()),
        });
    }

    let leaves = sjgl_core::entities::member_leaves::Entity::find()
        .filter(sjgl_core::entities::member_leaves::Column::OrganizationId.eq(org_id))
        .filter(sjgl_core::entities::member_leaves::Column::DeletedAt.is_null())
        .all(backend.db())
        .await?;
    for lv in leaves {
        req.leaves.push(LeaveInterval {
            member_id: lv.member_id,
            start: lv.start.naive_utc(),
            end: lv.end.naive_utc(),
            reason: lv.reason,
        });
    }

    let fixed = sjgl_core::entities::fixed_events::Entity::find()
        .filter(sjgl_core::entities::fixed_events::Column::OrganizationId.eq(org_id))
        .filter(sjgl_core::entities::fixed_events::Column::DeletedAt.is_null())
        .all(backend.db())
        .await?;
    for fe in fixed {
        req.fixed_events.push(FixedEvent {
            member_id: fe.member_id,
            title: fe.title,
            start: fe.start.naive_utc(),
            end: fe.end.naive_utc(),
        });
    }
    Ok(req)
}

fn parse_hhmm_minutes(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':')?;
    Some(h.trim().parse::<u16>().ok()? * 60 + m.trim().parse::<u16>().ok()?)
}

fn parse_hex_color(s: &str) -> u32 {
    crate::theme::parse_hex_rgb(s).unwrap_or(0x3B63D6)
}

async fn load_timeline_color_prefs(
    db: &sea_orm::DatabaseConnection,
    org_id: Id,
) -> SjglResult<TimelineColorPrefs> {
    let loaded = settings::Entity::find()
        .filter(settings::Column::Key.eq(TIMELINE_COLOR_PREFS_KEY))
        .filter(settings::Column::Scope.eq("synced"))
        .filter(settings::Column::OrganizationId.eq(org_id))
        .filter(settings::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .and_then(|r| serde_json::from_value::<TimelineColorPrefs>(r.value_json).ok())
        .unwrap_or_default();
    Ok(loaded)
}

async fn save_timeline_color_prefs(
    backend: &SjglBackend,
    org_id: Id,
    user_id: Id,
    prefs: &TimelineColorPrefs,
) -> SjglResult<()> {
    let value = serde_json::to_value(prefs)
        .map_err(|e| SjglError::BadRequest(format!("序列化时间块配色失败: {e}")))?;
    let now = Utc::now().naive_utc();
    if let Some(existing) = settings::Entity::find()
        .filter(settings::Column::Key.eq(TIMELINE_COLOR_PREFS_KEY))
        .filter(settings::Column::Scope.eq("synced"))
        .filter(settings::Column::OrganizationId.eq(org_id))
        .one(backend.db())
        .await?
    {
        let next_ver = existing.sync_version + 1;
        let mut am: settings::ActiveModel = existing.into();
        am = am.reset_all();
        am.value_json = Set(value);
        am.updated_at = Set(Some(now));
        am.deleted_at = Set(None);
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.last_modified_by = Set(Some(user_id));
        am.last_device_id = Set(Some(backend.device_id().to_string()));
        am.update(backend.db()).await?;
    } else {
        settings::ActiveModel {
            id: Set(synced_setting_id(org_id, TIMELINE_COLOR_PREFS_KEY)),
            key: Set(TIMELINE_COLOR_PREFS_KEY.to_string()),
            scope: Set("synced".to_string()),
            organization_id: Set(Some(org_id)),
            value_json: Set(value),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(user_id)),
            last_device_id: Set(Some(backend.device_id().to_string())),
        }
        .insert(backend.db())
        .await?;
    }
    Ok(())
}

async fn reload_and_send(st: &WorkerState, bus: &UiBus) -> SjglResult<()> {
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let db = backend.db();
    let timeline_color_prefs = load_timeline_color_prefs(db, org_id).await?;

    let all_users = users::Entity::find()
        .filter(users::Column::IsPlaceholder.eq(false))
        .all(db)
        .await?;
    let mut seen_org_ids = std::collections::HashSet::new();
    let mut orgs: Vec<OrgVm> = Vec::new();
    for u in &all_users {
        for (_, o) in backend.repos().memberships_of_user(u.id).await? {
            if seen_org_ids.insert(o.id) {
                orgs.push(OrgVm {
                    id: o.id,
                    name: o.name,
                    currency: o.currency,
                    allow_multiple_running_timers: o.allow_multiple_running_timers,
                    allow_overlapping_entries: o.allow_overlapping_entries,
                    default_daily_capacity_minutes: o.default_daily_capacity_minutes,
                    workday_start: o.workday_start,
                    workday_end: o.workday_end,
                });
            }
        }
    }
    let active_org = orgs.iter().find(|o| o.id == org_id);
    let daily_cap = active_org
        .map(|o| o.default_daily_capacity_minutes)
        .unwrap_or(480);

    let user_name = users::Entity::find_by_id(user_id)
        .one(db)
        .await?
        .map(|u| u.name)
        .unwrap_or_else(|| "本地用户".into());

    let db_projects = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(org_id))
        .filter(projects::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut proj_names: BTreeMap<Id, (String, u32)> = BTreeMap::new();
    for p in &db_projects {
        proj_names.insert(p.id, (p.name.clone(), parse_hex_color(&p.color)));
    }

    let db_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut task_counts: BTreeMap<Id, usize> = BTreeMap::new();
    let mut task_names: BTreeMap<Id, String> = BTreeMap::new();
    let today_date = Utc::now().date_naive();
    let mut task_vms = Vec::with_capacity(db_tasks.len());
    let mut today_est = 0i32;

    for t in &db_tasks {
        task_names.insert(t.id, t.name.clone());
        if let Some(pid) = t.project_id {
            *task_counts.entry(pid).or_default() += 1;
        }
        let status = t.status_enum();
        let overdue = t
            .due_at
            .is_some_and(|d| d.date_naive() < today_date && status != TaskStatus::Done);
        let is_today = t.due_at.is_some_and(|d| d.date_naive() == today_date) || overdue;
        let est = t.estimate_minutes.unwrap_or(0);
        if is_today && status != TaskStatus::Done && status != TaskStatus::Dropped {
            today_est += est;
        }
        let pname = t
            .project_id
            .and_then(|pid| proj_names.get(&pid).map(|x| x.0.clone()))
            .unwrap_or_else(|| "收件箱".into());
        task_vms.push(TaskVm {
            id: t.id,
            title: t.name.clone(),
            project_id: t.project_id,
            project_name: pname,
            status,
            priority: t.priority,
            estimate_minutes: est,
            spent_minutes: (t.spent_time / 60) as i32,
            due_label: t.due_at.map(|d| d.format("%Y-%m-%d").to_string()),
            scheduled_label: match (t.scheduled_start, t.scheduled_end) {
                (Some(s), Some(e)) => Some(format!(
                    "{}–{}",
                    s.format("%m/%d %H:%M"),
                    e.format("%H:%M")
                )),
                _ => None,
            },
            schedule_pinned: t.schedule_pinned,
            overdue,
            today: is_today,
            tags: vec![],
            deps: vec![],
            linked_notes: vec![],
        });
    }

    let project_vms: Vec<ProjectVm> = db_projects
        .iter()
        .map(|p| ProjectVm {
            id: p.id,
            name: p.name.clone(),
            color: parse_hex_color(&p.color),
            is_billable: p.is_billable,
            task_count: task_counts.get(&p.id).copied().unwrap_or(0),
        })
        .collect();

    let db_members = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(org_id))
        .filter(members::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut member_vms = Vec::new();
    let mut member_names: BTreeMap<Id, String> = BTreeMap::new();
    for m in db_members {
        let u = users::Entity::find_by_id(m.user_id).one(db).await?;
        let (name, email) = u
            .map(|x| (x.name, x.email))
            .unwrap_or_else(|| ("成员".into(), "".into()));
        member_names.insert(m.id, name.clone());
        member_vms.push(MemberVm {
            id: m.id,
            name,
            email,
            role: m.role.unwrap_or_else(|| "employee".into()),
            rate_cents: m.billable_rate,
        });
    }

    let now_utc = Utc::now();
    let now_naive = now_utc.naive_utc();
    let today_local = chrono::Local::now().date_naive();
    let win_start = today_local - chrono::Duration::days(60);
    let win_end = today_local + chrono::Duration::days(14);
    let db_entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org_id))
        .filter(time_entries::Column::DeletedAt.is_null())
        .order_by_desc(time_entries::Column::Start)
        .all(db)
        .await?;
    let mut running_timers = Vec::new();
    let mut today_raw_intervals = Vec::new();
    let mut today_cum = 0i64;
    let mut timeline_blocks = Vec::new();
    let mut blocks_by_date: BTreeMap<chrono::NaiveDate, Vec<(Id, NaiveDateTime, NaiveDateTime)>> =
        BTreeMap::new();
    let mut report_map: BTreeMap<String, (i64, Vec<(NaiveDateTime, NaiveDateTime)>, i64, usize)> =
        BTreeMap::new();

    use chrono::{Datelike, Timelike};
    let to_local = |dt: NaiveDateTime| {
        chrono::DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).with_timezone(&chrono::Local)
    };

    for e in &db_entries {
        let (pname, pcolor_opt) = e
            .project_id
            .and_then(|pid| proj_names.get(&pid).map(|(n, c)| (n.clone(), Some(*c))))
            .unwrap_or_else(|| ("未归属".into(), None));
        let entry_tags = crate::timeline_canvas::extract_inline_tags(&e.description);
        let entry_override = e.color.as_deref().and_then(crate::theme::parse_hex_rgb);
        let resolved_color = resolve_block_color(
            &timeline_color_prefs,
            entry_override,
            BlockKind::Actual,
            &entry_tags,
            pcolor_opt,
        );
        let (s, en) = e.interval_at(now_naive);
        let secs = (en - s).num_seconds().max(0);
        let cost = (secs as f64 * e.billable_rate.unwrap_or(0) as f64 / 3600.0).round() as i64;
        let bucket_key = match st.report_group_by.as_str() {
            "task" => e
                .task_id
                .and_then(|tid| task_names.get(&tid).cloned())
                .unwrap_or_else(|| "未关联任务".into()),
            "day" => to_local(s).format("%Y-%m-%d").to_string(),
            "week" => to_local(s).format("%G-W%V").to_string(),
            "month" => to_local(s).format("%Y-%m").to_string(),
            "year" => to_local(s).format("%Y").to_string(),
            "billable" => if e.billable { "可计费" } else { "非计费" }.into(),
            "description" => {
                let d = e.description.trim();
                if d.is_empty() {
                    "(无描述)".into()
                } else {
                    d.to_string()
                }
            }
            "user" => member_names
                .get(&e.member_id)
                .cloned()
                .unwrap_or_else(|| "成员".into()),
            "tag" => serde_json::from_value::<Vec<String>>(e.tags.clone())
                .ok()
                .and_then(|v| v.into_iter().find(|t| !t.trim().is_empty()))
                .unwrap_or_else(|| "无标签".into()),
            "project" | "client" | "type" | _ => pname.clone(),
        };
        let bucket = report_map.entry(bucket_key).or_default();
        bucket.0 += secs;
        bucket.1.push((s, en));
        bucket.2 += cost;
        bucket.3 += 1;

        let s_loc = to_local(s);
        if e.end_.is_none() && e.member_id == member_id {
            running_timers.push(RunningTimerVm {
                id: e.id,
                title: e.description.clone(),
                project: pname.clone(),
                elapsed_secs: secs,
                started_hhmm: s_loc.format("%H:%M").to_string(),
                color: resolved_color,
            });
        }
        let d_loc = s_loc.date_naive();
        if d_loc == today_local {
            today_cum += secs;
            today_raw_intervals.push((s, en));
        }
        if d_loc >= win_start && d_loc <= win_end {
            blocks_by_date.entry(d_loc).or_default().push((e.id, s, en));
        }
    }

    for (date, intervals) in blocks_by_date {
        let lane_map = assign_lanes(&intervals);
        let max_lanes = lane_map.values().copied().max().map(|m| m + 1).unwrap_or(1);
        for (id, s, en) in intervals {
            if let Some(entry) = db_entries.iter().find(|e| e.id == id) {
                let (pname, pcolor_opt) = entry
                    .project_id
                    .and_then(|pid| proj_names.get(&pid).map(|(n, c)| (n.clone(), Some(*c))))
                    .unwrap_or_else(|| ("未归属".into(), None));
                let entry_tags = crate::timeline_canvas::extract_inline_tags(&entry.description);
                let entry_override = entry.color.as_deref().and_then(crate::theme::parse_hex_rgb);
                let resolved_color = resolve_block_color(
                    &timeline_color_prefs,
                    entry_override,
                    BlockKind::Actual,
                    &entry_tags,
                    pcolor_opt,
                );
                let s_loc = to_local(s);
                let en_loc = to_local(en);
                let smin = (s_loc.hour() * 60 + s_loc.minute()) as i32;
                let emin = if en_loc.date_naive() > date {
                    1440
                } else {
                    (en_loc.hour() * 60 + en_loc.minute()) as i32
                };
                timeline_blocks.push(TimelineBlock {
                    id,
                    title: entry.description.clone(),
                    project: pname,
                    project_id: entry.project_id,
                    task_id: entry.task_id,
                    tags: entry_tags,
                    kind: BlockKind::Actual,
                    date,
                    day_idx: date.weekday().num_days_from_monday() as usize,
                    start_min: smin.clamp(0, 1435),
                    end_min: emin.clamp(smin + 5, 1440),
                    lane: lane_map.get(&id).copied().unwrap_or(0),
                    lane_count: max_lanes,
                    color: resolved_color,
                    color_override: entry_override,
                    running: entry.end_.is_none(),
                    pinned: false,
                });
            }
        }
    }
    let today_wall = sjgl_core::aggregation::wall_clock_seconds(&today_raw_intervals);

    // 补充排班计划块与固定日程块（对齐演示与真实库时间轴）
    for t in &db_tasks {
        if let (Some(ss), Some(se)) = (t.scheduled_start, t.scheduled_end) {
            let s_loc = ss.with_timezone(&chrono::Local);
            let e_loc = se.with_timezone(&chrono::Local);
            let d = s_loc.date_naive();
            if d >= win_start && d <= win_end {
                let smin = (s_loc.hour() * 60 + s_loc.minute()) as i32;
                let emin = if e_loc.date_naive() > d {
                    1440
                } else {
                    (e_loc.hour() * 60 + e_loc.minute()) as i32
                };
                let (pname, pcolor_opt) = t
                    .project_id
                    .and_then(|pid| proj_names.get(&pid).map(|(n, c)| (n.clone(), Some(*c))))
                    .unwrap_or_else(|| ("收件箱".into(), None));
                let planned_tags = crate::timeline_canvas::extract_inline_tags(&t.name);
                let planned_color = resolve_block_color(
                    &timeline_color_prefs,
                    None,
                    BlockKind::Planned,
                    &planned_tags,
                    pcolor_opt,
                );
                timeline_blocks.push(TimelineBlock {
                    id: t.id,
                    title: t.name.clone(),
                    project: pname,
                    project_id: t.project_id,
                    task_id: Some(t.id),
                    tags: planned_tags,
                    kind: BlockKind::Planned,
                    date: d,
                    day_idx: d.weekday().num_days_from_monday() as usize,
                    start_min: smin.clamp(0, 1435),
                    end_min: emin.clamp(smin + 15, 1440),
                    lane: 0,
                    lane_count: 1,
                    color: planned_color,
                    color_override: None,
                    running: false,
                    pinned: t.schedule_pinned,
                });
            }
        }
    }
    let db_fixed = sjgl_core::entities::fixed_events::Entity::find()
        .filter(sjgl_core::entities::fixed_events::Column::OrganizationId.eq(org_id))
        .filter(sjgl_core::entities::fixed_events::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    for fe in db_fixed {
        let s_loc = fe.start.with_timezone(&chrono::Local);
        let e_loc = fe.end.with_timezone(&chrono::Local);
        let d = s_loc.date_naive();
        if d >= win_start && d <= win_end {
            let smin = (s_loc.hour() * 60 + s_loc.minute()) as i32;
            let emin = if e_loc.date_naive() > d {
                1440
            } else {
                (e_loc.hour() * 60 + e_loc.minute()) as i32
            };
            let fixed_tags = crate::timeline_canvas::extract_inline_tags(&fe.title);
            let fixed_color = resolve_block_color(
                &timeline_color_prefs,
                None,
                BlockKind::Fixed,
                &fixed_tags,
                None,
            );
            timeline_blocks.push(TimelineBlock {
                id: fe.id,
                title: fe.title.clone(),
                project: "固定日程".into(),
                project_id: None,
                task_id: None,
                tags: fixed_tags,
                kind: BlockKind::Fixed,
                date: d,
                day_idx: d.weekday().num_days_from_monday() as usize,
                start_min: smin.clamp(0, 1435),
                end_min: emin.clamp(smin + 15, 1440),
                lane: 0,
                lane_count: 1,
                color: fixed_color,
                color_override: None,
                running: false,
                pinned: true,
            });
        }
    }

    let report_rows: Vec<ReportRowVm> = report_map
        .into_iter()
        .map(|(key, (cum, ivs, cost, entries))| ReportRowVm {
            key,
            cumulative_secs: cum,
            wall_clock_secs: sjgl_core::aggregation::wall_clock_seconds(&ivs),
            cost_cents: cost,
            entries,
        })
        .collect();

    let svc = NotesService::new(db.clone());
    let db_notes = svc.list_notes(org_id, user_id, false).await?;
    let mut note_vms = Vec::with_capacity(db_notes.len());
    for n in db_notes {
        let doc = sjgl_notes::engine::parse_note_document(&n.body, &n.title, n.format_enum());
        let out_items: Vec<(u8, String)> = outline(&doc)
            .into_iter()
            .map(|o| (o.level, o.text))
            .collect();
        let bl = svc
            .backlinks(org_id, n.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.title)
            .collect();
        let revs = svc
            .list_revisions(org_id, n.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| NoteRevisionVm {
                id: r.id,
                summary: r.summary.unwrap_or_else(|| "历史版本".into()),
                created_label: r
                    .created_at
                    .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default(),
                body: r.body,
            })
            .collect();
        let n_format = n.format_enum();
        let pname = n
            .project_id
            .and_then(|pid| proj_names.get(&pid).map(|x| x.0.clone()));
        note_vms.push(NoteVm {
            id: n.id,
            title: n.title,
            visibility: n.visibility,
            body: n.body,
            project_id: n.project_id,
            project_name: pname,
            task_id: n.task_id,
            parent_note_id: n.parent_note_id,
            format: n_format,
            is_folder: n.format == "folder",
            pinned: n.pinned,
            archived: n.archived,
            auto_extract_tasks: n.auto_extract_tasks,
            tags: serde_json::from_value(n.tags).unwrap_or_default(),
            updated_label: n
                .updated_at
                .map(|d| d.format("%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "刚刚".into()),
            outline: out_items,
            backlinks: bl,
            revisions: revs,
        });
    }

    let req = load_schedule_request(backend, org_id).await?;
    let bars: Vec<GanttBarVm> = req
        .tasks
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let dur = (t.remaining_minutes().max(30) as f32 / 480.0).max(0.4);
            let prev_start = st
                .last_preview
                .as_ref()
                .and_then(|p| p.changes.iter().find(|c| c.task_id == t.task_id))
                .and_then(|c| c.new_start)
                .map(|dt| (dt.date() - req.schedule_from).num_days().max(0) as f32);
            GanttBarVm {
                task_id: t.task_id,
                title: t.title.clone(),
                assignee: t
                    .assignee
                    .and_then(|aid| req.member(&aid).map(|m| m.name.clone()))
                    .unwrap_or_else(|| "未指派".into()),
                start_day: (idx as f32 * 0.6).min(8.0),
                duration_days: dur,
                preview_start_day: prev_start,
                critical: st
                    .last_preview
                    .as_ref()
                    .is_some_and(|p| p.critical_path.contains(&t.task_id)),
                pinned: t.schedule_pinned,
                progress_pct: t.percent_complete(),
                deps: t.deps.iter().map(|d| d.predecessor_id).collect(),
            }
        })
        .collect();
    let diagnostics = st
        .last_preview
        .as_ref()
        .map(|p| {
            p.diagnostics
                .iter()
                .map(|d| SchedDiagVm {
                    code: d.code.clone(),
                    severity: d.severity,
                    message: d.message.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let preview_changes = st
        .last_preview
        .as_ref()
        .map(|p| {
            p.changes
                .iter()
                .map(|c| {
                    let title = req
                        .task(&c.task_id)
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| c.task_id.simple().to_string());
                    let old_span = match (c.old_start, c.old_end) {
                        (Some(s), Some(e)) => format!("{}–{}", s.format("%m/%d %H:%M"), e.format("%H:%M")),
                        _ => "未排定".into(),
                    };
                    let new_span = match (c.new_start, c.new_end) {
                        (Some(s), Some(e)) => format!("{}–{}", s.format("%m/%d %H:%M"), e.format("%H:%M")),
                        _ => "未排定".into(),
                    };
                    SchedChangeVm {
                        task_id: c.task_id,
                        title,
                        old_span,
                        new_span,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let unscheduled = st
        .last_preview
        .as_ref()
        .map(|p| {
            p.unscheduled
                .iter()
                .map(|(id, why)| {
                    let t = req
                        .task(id)
                        .map(|x| x.title.clone())
                        .unwrap_or_else(|| id.simple().to_string());
                    (t, why.clone())
                })
                .collect()
        })
        .unwrap_or_default();
    let member_loads = req
        .members
        .iter()
        .map(|m| (m.name.clone(), 0, m.daily_capacity_minutes))
        .collect();

    let open_conflicts = sync_conflicts::Entity::find()
        .filter(sync_conflicts::Column::OrganizationId.eq(org_id))
        .filter(sync_conflicts::Column::Status.eq(ConflictStatus::Open.as_str()))
        .all(db)
        .await?;
    let mut conflict_vms = Vec::new();
    for c in open_conflicts {
        let diff = diff_for_ui(db, c.id).await.ok();
        let fields = diff
            .map(|d| {
                d.fields
                    .into_iter()
                    .map(|f| ConflictFieldVm {
                        field: f.field,
                        kind: f.kind,
                        base: f.base.to_string(),
                        local: f.local.to_string(),
                        remote: f.remote.to_string(),
                        pick_remote: false,
                        hunks: f
                            .text_hunks
                            .unwrap_or_default()
                            .into_iter()
                            .map(|h| ConflictHunkVm {
                                base_lines: h.base_lines,
                                local_lines: h.local_lines,
                                remote_lines: h.remote_lines,
                                conflicted: h.conflicted,
                            })
                            .collect(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let merged_note_body = c
            .local_json
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        conflict_vms.push(ConflictVm {
            id: c.id,
            entity_type: c.entity_type.clone(),
            entity_id: c.entity_id,
            title: format!("{} · {}", c.entity_type, &c.entity_id.simple().to_string()[..8]),
            status: c.status,
            fields,
            merged_note_body,
            is_note: c.entity_type == "note",
        });
    }

    let sstate = sync_state::Entity::find_by_id(org_id).one(db).await?;
    let sync_status = match sstate {
        Some(s) => SyncStatusVm {
            connected: s.remote_url.as_deref().is_some_and(|u| !u.is_empty()),
            remote_url: s.remote_url.unwrap_or_default(),
            device_id: s.device_id,
            last_sync_at: s
                .last_sync_at
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| "尚未同步".into()),
            last_pulled_seq: s.last_pulled_seq,
            last_pushed_seq: s.last_pushed_seq,
            last_error: s.last_error,
        },
        None => SyncStatusVm {
            connected: false,
            remote_url: String::new(),
            device_id: backend.device_id().to_string(),
            last_sync_at: "纯单机模式".into(),
            last_pulled_seq: 0,
            last_pushed_seq: 0,
            last_error: None,
        },
    };

    let db_providers = ai_providers::Entity::find()
        .filter(ai_providers::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let providers: Vec<ProviderVm> = db_providers
        .into_iter()
        .map(|p| LlmProviderView {
            id: p.id,
            organization_id: p.organization_id,
            name: p.name,
            base_url: p.base_url,
            model: p.model,
            api_key_hint: p.api_key_hint,
            has_api_key: p.api_key_encrypted.is_some(),
            enabled: p.enabled,
        })
        .map(|v| ProviderVm {
            id: v.id,
            name: v.name,
            base_url: v.base_url,
            model: v.model,
            api_key_hint: v.api_key_hint,
            enabled: v.enabled,
        })
        .collect();

    let saved_allows: Vec<String> = settings::Entity::find()
        .filter(settings::Column::Key.eq(ALLOWLIST_SETTING_KEY))
        .filter(settings::Column::Scope.eq("synced"))
        .filter(settings::Column::OrganizationId.eq(org_id))
        .filter(settings::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .and_then(|r| serde_json::from_value(r.value_json).ok())
        .unwrap_or_default();
    let tool_allows: Vec<ToolAllowVm> = sjgl_ai::ToolRegistry::with_default_tools()
        .specs()
        .into_iter()
        .filter(|spec| spec.risk != RiskLevel::Read)
        .map(|spec| {
            let allowed = spec.risk == RiskLevel::WriteLow
                && saved_allows.iter().any(|n| n == &spec.name);
            ToolAllowVm {
                name: spec.name.to_string(),
                description: spec.description.to_string(),
                risk: spec.risk,
                auto_allowed: allowed,
            }
        })
        .collect();

    let latest_session = ai_sessions::Entity::find()
        .filter(ai_sessions::Column::OrganizationId.eq(org_id))
        .filter(ai_sessions::Column::UserId.eq(user_id))
        .filter(ai_sessions::Column::DeletedAt.is_null())
        .order_by_desc(ai_sessions::Column::UpdatedAt)
        .one(db)
        .await?;
    let ai_messages: Vec<AiMessageVm> = if let Some(sess) = latest_session {
        ai_messages::Entity::find()
            .filter(ai_messages::Column::SessionId.eq(sess.id))
            .filter(ai_messages::Column::DeletedAt.is_null())
            .order_by_asc(ai_messages::Column::CreatedAt)
            .all(db)
            .await?
            .into_iter()
            .map(|m| AiMessageVm {
                id: m.id,
                role: m.role,
                content: m.content,
                timestamp: m
                    .created_at
                    .map(|d| d.format("%H:%M").to_string())
                    .unwrap_or_default(),
            })
            .collect()
    } else {
        vec![]
    };

    let db_pending = sjgl_core::entities::ai_pending_actions::Entity::find()
        .filter(sjgl_core::entities::ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(sjgl_core::entities::ai_pending_actions::Column::Status.eq("pending"))
        .all(db)
        .await?;
    let ai_pending: Vec<crate::state::PendingActionVm> = db_pending
        .into_iter()
        .map(|a| crate::state::PendingActionVm {
            id: a.id,
            risk: if a.tool_name == "apply_schedule"
                || a.tool_name == "resolve_conflict"
                || a.tool_name == "delete_task"
            {
                RiskLevel::WriteHigh
            } else {
                RiskLevel::WriteLow
            },
            summary: format!("{} {}", a.tool_name, a.preview_diff_json),
            diff_preview: serde_json::to_string_pretty(&a.preview_diff_json)
                .unwrap_or_default(),
            tool_name: a.tool_name,
            args_json: a.args_json,
            checked: true,
            status: a.status,
        })
        .collect();

    let _ = DiagnosticSeverity::Info;

    bus.send(AppMsg::SnapshotLoaded(Box::new(WorkspaceSnapshot {
        orgs,
        active_org_id: org_id,
        user_name,
        projects: project_vms,
        timeline_blocks,
        timeline_color_prefs,
        running_timers,
        tasks: task_vms,
        notes: note_vms,
        schedule: ScheduleVm {
            horizon_days: req.horizon_days as usize,
            bars,
            diagnostics,
            preview_changes,
            unscheduled,
            member_loads,
        },
        report_rows,
        report_group_by: st.report_group_by.clone(),
        ai_messages,
        ai_pending,
        providers,
        tool_allows,
        conflicts: conflict_vms,
        sync_status,
        members: member_vms,
        api_tokens: vec![],
        today_cumulative_secs: today_cum,
        today_wall_clock_secs: today_wall,
        today_estimate_mins: today_est,
        daily_capacity_mins: daily_cap,
        note_ref_counts: BTreeMap::new(),
    })));
    Ok(())
}
