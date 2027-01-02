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
use kejian_ai::contracts::{LlmProviderView, UpsertProviderInput};
use kejian_core::backend::KejianBackend;
use kejian_core::entities::{
    ai_messages, ai_providers, ai_sessions, members, note_entity_refs, notes, organizations,
    projects, settings, sync_conflicts, sync_state, task_dependencies, tasks, time_entries, users,
};
use kejian_core::enums::NoteVisibility;
use kejian_core::short_syntax::{self, ParseContext};
use kejian_core::timer::assign_lanes;
use kejian_core::timeline_colors::TIMELINE_COLOR_PREFS_KEY;
use kejian_core::{
    ConflictStatus, Id, NoteFormat, RiskLevel, KejianError, KejianResult, TaskStatus,
};
use kejian_import::{export_detailed_csv, export_solidtime_zip, run_import_path, ImportOptions};
use kejian_notes::directives::CoreSyntaxAdapter;
use kejian_notes::fs_sync::export_notes_to_dir;
use kejian_notes::service::{NewNote, NotesService};
use kejian_sched::{
    export_proj, DiagnosticSeverity, FixedEvent, LeaveInterval, MemberCapacity, SchedTask,
    SchedulePreview, ScheduleRequest, Scheduler, TaskDep, WorkCalendar, parse_dep_type,
};
use kejian_sync::conflict::diff_for_ui;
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
        .name("kejian-ui-worker".into())
        .stack_size(8 * 1024 * 1024)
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
        .expect("spawn kejian-ui-worker thread");
    (tx, handle)
}

struct AutoSyncCfg {
    remote_url: String,
    token: String,
    interval_secs: u64,
    last_run: std::time::Instant,
}

struct WorkerState {
    backend: Option<KejianBackend>,
    org_id: Option<Id>,
    user_id: Option<Id>,
    member_id: Option<Id>,
    active_note_id: Option<Id>,
    cached_note_titles: std::collections::HashMap<Id, (String, Option<Id>)>,
    report_group_by: String,
    last_preview: Option<SchedulePreview>,
    auto_sync: Option<AutoSyncCfg>,
    sync_in_flight: Arc<AtomicBool>,
    backlinks_seq: Arc<std::sync::atomic::AtomicU64>,
    backup_handle: Option<tokio::task::JoinHandle<()>>,
    worker_tx: tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReloadScope {
    Full,
    NonNotes,
}

fn note_header_patch_from_model(m: &notes::Model) -> crate::bus::NoteHeaderPatch {
    crate::bus::NoteHeaderPatch {
        id: m.id,
        title: m.title.clone(),
        parent_note_id: m.parent_note_id,
        pinned: m.pinned,
        archived: m.archived,
        visibility: m.visibility.clone(),
        tags: serde_json::from_value(m.tags.clone()).unwrap_or_default(),
        auto_extract_tasks: m.auto_extract_tasks,
        updated_label: m
            .updated_at
            .map(|d| d.format("%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "刚刚".into()),
    }
}

struct ResetInFlight(Arc<AtomicBool>);

impl Drop for ResetInFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

async fn cmd_start_timer(
    st: &mut WorkerState,
    title: String,
    project_id: Option<Id>,
    task_id: Option<Id>,
    project_name_hint: Option<String>,
    create_linked_task: bool,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let ctx = local_parse_context();
    let parsed = short_syntax::parse_rich(&title, &ctx);
    let resolved_proj = Box::pin(resolve_project_for_cmd(
        backend,
        org_id,
        user_id,
        project_id,
        project_name_hint
            .as_deref()
            .or(parsed.directive.project.as_deref()),
    ))
    .await?;
    let clean = short_syntax::strip_project_and_time_for_entry(&title, &ctx);
    let desc = if clean.is_empty() {
        title.trim().to_string()
    } else {
        clean
    };
    let now_utc = Utc::now();
    let local_date = now_utc.with_timezone(&chrono::Local).date_naive();
    let linked_task_id = Box::pin(resolve_or_create_linked_task(
        backend,
        org_id,
        user_id,
        member_id,
        task_id,
        create_linked_task,
        &desc,
        resolved_proj,
        local_date,
        None,
        true,
        ctx.tz,
    ))
    .await?;
    backend
        .start_timer(
            org_id,
            user_id,
            member_id,
            resolved_proj,
            linked_task_id,
            &desc,
            now_utc,
            vec![],
        )
        .await?;
    let msg = if task_id.is_none() && linked_task_id.is_some() {
        format!("计时已开始：{desc}（已同步待办）")
    } else {
        format!("计时已开始：{desc}")
    };
    bus.toast(ToastTone::Success, msg);
    Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_create_time_entry(
    st: &mut WorkerState,
    title: String,
    project_id: Option<Id>,
    task_id: Option<Id>,
    start: chrono::DateTime<Utc>,
    end: Option<chrono::DateTime<Utc>>,
    color_override: Option<u32>,
    project_name_hint: Option<String>,
    create_linked_task: bool,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let ctx = local_parse_context();
    let parsed = short_syntax::parse_rich(&title, &ctx);
    let resolved_proj = Box::pin(resolve_project_for_cmd(
        backend,
        org_id,
        user_id,
        project_id,
        project_name_hint
            .as_deref()
            .or(parsed.directive.project.as_deref()),
    ))
    .await?;
    let stripped = short_syntax::strip_project_and_time_for_entry(&title, &ctx);
    let clean_title = if stripped.trim().is_empty() {
        "时间记录".to_string()
    } else {
        stripped
    };
    let local_date = start.with_timezone(&chrono::Local).date_naive();
    let dur_mins = end.map(|e| ((e - start).num_minutes().max(5)) as i32);
    let linked_task_id = Box::pin(resolve_or_create_linked_task(
        backend,
        org_id,
        user_id,
        member_id,
        task_id,
        create_linked_task,
        &clean_title,
        resolved_proj,
        local_date,
        dur_mins,
        end.is_none(),
        ctx.tz,
    ))
    .await?;
    let color_hex_owned = color_override.map(crate::theme::format_hex_rgb);
    backend
        .create_time_entry_with_color(
            org_id,
            user_id,
            member_id,
            resolved_proj,
            linked_task_id,
            &clean_title,
            true,
            vec![],
            start,
            end,
            color_hex_owned.as_deref(),
        )
        .await?;
    let mut msg = if end.is_none() {
        format!("计时已开始：{clean_title}")
    } else {
        format!("已记录工时：{clean_title}")
    };
    if task_id.is_none() && linked_task_id.is_some() {
        msg.push_str("（已同步待办）");
    }
    if let Some(end_dt) = end
        && let Ok((dxp, dcoins, _)) = backend
            .award_focus_for_entry(org_id, user_id, start.naive_utc(), end_dt.naive_utc())
            .await
        && (dxp > 0 || dcoins > 0)
    {
        msg.push_str(&format!("（+{dxp} 修为 / +{dcoins} 青蚨）"));
    }
    bus.toast(ToastTone::Success, msg);
    Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_update_time_entry(
    st: &mut WorkerState,
    entry_id: Id,
    title: Option<String>,
    project_id: Option<Option<Id>>,
    task_id: Option<Option<Id>>,
    start: Option<chrono::DateTime<Utc>>,
    end: Option<Option<chrono::DateTime<Utc>>>,
    color_override: Option<Option<u32>>,
    project_name_hint: Option<String>,
    create_linked_task: bool,
    bus: &UiBus,
) -> KejianResult<()> {
    use chrono::TimeZone;
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let ctx = local_parse_context();
    let mut proj_patch = project_id;
    let mut title_patch = title;
    if let Some(raw_t) = title_patch.take() {
        let parsed = short_syntax::parse_rich(&raw_t, &ctx);
        let hint = project_name_hint
            .as_deref()
            .or(parsed.directive.project.as_deref());
        if proj_patch.flatten().is_none() && hint.is_some() {
            let resolved = Box::pin(resolve_project_for_cmd(
                backend, org_id, user_id, None, hint,
            ))
            .await?;
            if resolved.is_some() {
                proj_patch = Some(resolved);
            }
        }
        let stripped = short_syntax::strip_project_and_time_for_entry(&raw_t, &ctx);
        title_patch = Some(if stripped.trim().is_empty() {
            raw_t.trim().to_string()
        } else {
            stripped
        });
    } else if proj_patch.flatten().is_none() && project_name_hint.is_some() {
        let resolved = Box::pin(resolve_project_for_cmd(
            backend,
            org_id,
            user_id,
            None,
            project_name_hint.as_deref(),
        ))
        .await?;
        if resolved.is_some() {
            proj_patch = Some(resolved);
        }
    }
    let mut task_patch = task_id;
    if create_linked_task || matches!(task_patch, Some(Some(_))) {
        let existing = backend
            .repos()
            .time_entry_find_in_org(entry_id, org_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
        if create_linked_task {
            let eff_title = title_patch.as_deref().unwrap_or(&existing.description);
            let eff_proj = proj_patch.unwrap_or(existing.project_id);
            let eff_start = start.unwrap_or_else(|| Utc.from_utc_datetime(&existing.start));
            let eff_end = match end {
                Some(v) => v,
                None => existing.end_.map(|d| Utc.from_utc_datetime(&d)),
            };
            let local_date = eff_start.with_timezone(&chrono::Local).date_naive();
            let dur_mins = eff_end.map(|e| ((e - eff_start).num_minutes().max(5)) as i32);
            let linked = Box::pin(resolve_or_create_linked_task(
                backend,
                org_id,
                user_id,
                member_id,
                None,
                true,
                eff_title,
                eff_proj,
                local_date,
                dur_mins,
                eff_end.is_none(),
                ctx.tz,
            ))
            .await?;
            task_patch = Some(linked);
        } else if let Some(Some(tid)) = task_patch
            && let Some(t) = backend.repos().task_find_in_org(tid, org_id).await?
        {
            let eff_proj = proj_patch.unwrap_or(existing.project_id);
            if eff_proj.is_some() && t.project_id != eff_proj {
                proj_patch = Some(t.project_id);
            }
        }
    }
    let hex_owned = color_override.map(|ov| ov.map(crate::theme::format_hex_rgb));
    let color_patch = hex_owned.as_ref().map(|ov| ov.as_deref());
    match backend
        .update_time_entry_with_color(
            org_id,
            entry_id,
            None,
            proj_patch,
            task_patch,
            start,
            end,
            None,
            None,
            title_patch,
            None,
            color_patch,
        )
        .await
    {
        Ok(updated) => {
            if let Some(end_n) = updated.end_ {
                let secs = (end_n - updated.start).num_seconds().max(0);
                let range = kejian_core::TimeRange {
                    start: chrono::TimeZone::from_utc_datetime(&Utc, &updated.start),
                    end: chrono::TimeZone::from_utc_datetime(&Utc, &end_n),
                };
                if let Ok(written) = sync_entity_back_to_notes_local(
                    backend,
                    org_id,
                    user_id,
                    "time_entry",
                    entry_id,
                    kejian_core::EntityLineChange::TimeEntryDuration {
                        range,
                        seconds: secs,
                    },
                    ctx.tz,
                )
                .await
                {
                    for (nid, next_body) in written {
                        bus.send(AppMsg::NoteSaved {
                            note_id: nid,
                            new_body: next_body,
                            created_count: 0,
                            save_token: 0,
                            silent: true,
                        });
                    }
                }
            }
        }
        Err(e) => {
            bus.send(AppMsg::Error(e.to_string()));
            Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
            return Ok(());
        }
    }
    bus.toast(ToastTone::Info, "时间记录已更新");
    Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
    Ok(())
}

async fn cmd_schedule_task(
    st: &mut WorkerState,
    task_id: Id,
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
    pin: bool,
    bus: &UiBus,
) -> KejianResult<()> {
    if end <= start {
        return Err(KejianError::BadRequest(
            "排入结束时间必须晚于开始时间".into(),
        ));
    }
    let (backend, org_id, user_id, _) = require_ctx(st)?;
    let task = backend
        .repos()
        .task_find_in_org(task_id, org_id)
        .await?
        .ok_or_else(|| KejianError::NotFound("task".into()))?;
    let next_ver = task.sync_version + 1;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.scheduled_start = Set(Some(start));
    am.scheduled_end = Set(Some(end));
    am.schedule_pinned = Set(pin);
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.sync_seq = Set(0);
    am.sync_version = Set(next_ver);
    am.last_modified_by = Set(Some(user_id));
    am.last_device_id = Set(Some(backend.device_id().to_string()));
    am.update(backend.db()).await?;
    Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
    Ok(())
}

async fn cmd_unschedule_task(
    st: &mut WorkerState,
    task_id: Id,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, org_id, user_id, _) = require_ctx(st)?;
    let task = backend
        .repos()
        .task_find_in_org(task_id, org_id)
        .await?
        .ok_or_else(|| KejianError::NotFound("task".into()))?;
    let next_ver = task.sync_version + 1;
    let mut am: tasks::ActiveModel = task.into();
    am = am.reset_all();
    am.scheduled_start = Set(None);
    am.scheduled_end = Set(None);
    am.schedule_pinned = Set(false);
    am.updated_at = Set(Some(Utc::now().naive_utc()));
    am.sync_seq = Set(0);
    am.sync_version = Set(next_ver);
    am.last_modified_by = Set(Some(user_id));
    am.last_device_id = Set(Some(backend.device_id().to_string()));
    am.update(backend.db()).await?;
    bus.toast(ToastTone::Info, "已取消排入时间轴");
    Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
    Ok(())
}

async fn cmd_promote_time_entry_to_task(
    st: &mut WorkerState,
    entry_id: Id,
    bus: &UiBus,
) -> KejianResult<()> {
    use chrono::TimeZone;
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let ctx = local_parse_context();
    let existing = backend
        .repos()
        .time_entry_find_in_org(entry_id, org_id)
        .await?
        .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
    if existing.task_id.is_some() {
        bus.toast(ToastTone::Info, "该时间记录已关联待办");
        return Ok(());
    }
    if is_generic_timer_title(&existing.description) {
        bus.toast(
            ToastTone::Warning,
            "通用标题无法自动转待办，请先编辑记录描述",
        );
        return Ok(());
    }
    let local_date = Utc
        .from_utc_datetime(&existing.start)
        .with_timezone(&chrono::Local)
        .date_naive();
    let dur_mins = existing
        .end_
        .map(|e| ((e - existing.start).num_minutes().max(5)) as i32);
    let linked = Box::pin(resolve_or_create_linked_task(
        backend,
        org_id,
        user_id,
        member_id,
        None,
        true,
        &existing.description,
        existing.project_id,
        local_date,
        dur_mins,
        existing.end_.is_none(),
        ctx.tz,
    ))
    .await?;
    if let Some(tid) = linked {
        backend
            .update_time_entry_with_color(
                org_id,
                entry_id,
                None,
                None,
                Some(Some(tid)),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        bus.toast(ToastTone::Success, "已添加到待办清单并关联工时");
        Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
    }
    Ok(())
}

/// 同步顶层分发器：把高频/大栈命令直接 Box::pin 独立执行，绕过 handle_cmd 巨大的调试栈帧。
fn dispatch_cmd<'a>(
    st: &'a mut WorkerState,
    cmd: WorkerCmd,
    bus: &'a UiBus,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = KejianResult<()>> + Send + 'a>> {
    match cmd {
        WorkerCmd::StartTimer {
            title,
            project_id,
            task_id,
            project_name_hint,
            create_linked_task,
        } => Box::pin(cmd_start_timer(
            st,
            title,
            project_id,
            task_id,
            project_name_hint,
            create_linked_task,
            bus,
        )),
        WorkerCmd::CreateTimeEntry {
            title,
            project_id,
            task_id,
            start,
            end,
            color_override,
            project_name_hint,
            create_linked_task,
        } => Box::pin(cmd_create_time_entry(
            st,
            title,
            project_id,
            task_id,
            start,
            end,
            color_override,
            project_name_hint,
            create_linked_task,
            bus,
        )),
        WorkerCmd::UpdateTimeEntry {
            entry_id,
            title,
            project_id,
            task_id,
            start,
            end,
            color_override,
            project_name_hint,
            create_linked_task,
        } => Box::pin(cmd_update_time_entry(
            st,
            entry_id,
            title,
            project_id,
            task_id,
            start,
            end,
            color_override,
            project_name_hint,
            create_linked_task,
            bus,
        )),
        WorkerCmd::ScheduleTask {
            task_id,
            start,
            end,
            pin,
        } => Box::pin(cmd_schedule_task(st, task_id, start, end, pin, bus)),
        WorkerCmd::UnscheduleTask { task_id } => Box::pin(cmd_unschedule_task(st, task_id, bus)),
        WorkerCmd::PromoteTimeEntryToTask { entry_id } => {
            Box::pin(cmd_promote_time_entry_to_task(st, entry_id, bus))
        }
        WorkerCmd::QuickCapture(raw) => Box::pin(handle_quick_capture_cmd(st, raw, bus)),
        WorkerCmd::CreateTaskQuick(input) => Box::pin(handle_create_task_quick_cmd(st, input, bus)),
        other => Box::pin(handle_cmd(st, other, bus)),
    }
}

fn local_parse_context() -> ParseContext {
    let local_now = chrono::Local::now();
    ParseContext::new(local_now.date_naive(), Utc::now(), *local_now.offset())
}

fn is_generic_timer_title(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.is_empty()
        || matches!(trimmed, "专注计时" | "时间记录" | "快速记录工时")
}

fn local_day_end_utc(
    date: chrono::NaiveDate,
    tz: chrono::FixedOffset,
) -> Option<chrono::DateTime<Utc>> {
    date.and_hms_opt(23, 59, 0)
        .map(|dt| chrono::TimeZone::from_utc_datetime(&Utc, &(dt - tz)))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_or_create_linked_task(
    backend: &KejianBackend,
    org_id: Id,
    user_id: Id,
    member_id: Id,
    explicit_task_id: Option<Id>,
    create_if_missing: bool,
    title: &str,
    project_id: Option<Id>,
    local_date: chrono::NaiveDate,
    duration_mins: Option<i32>,
    is_running: bool,
    tz: chrono::FixedOffset,
) -> KejianResult<Option<Id>> {
    use chrono::TimeZone;
    let now = Utc::now().naive_utc();
    if let Some(tid) = explicit_task_id {
        if let Some(task) = backend.repos().task_find_in_org(tid, org_id).await? {
            if is_running && task.status_enum() == TaskStatus::Todo {
                let next_ver = task.sync_version + 1;
                let mut am: tasks::ActiveModel = task.into();
                am = am.reset_all();
                am.set_status(TaskStatus::Doing);
                am.updated_at = Set(Some(now));
                am.sync_seq = Set(0);
                am.sync_version = Set(next_ver);
                am.last_modified_by = Set(Some(user_id));
                am.last_device_id = Set(Some(backend.device_id().to_string()));
                am.update(backend.db()).await?;
            }
            return Ok(Some(tid));
        }
        return Err(KejianError::NotFound("关联待办任务不存在".into()));
    }
    if !create_if_missing || is_generic_timer_title(title) {
        return Ok(None);
    }
    let trimmed = title.trim();
    let existing_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::DeletedAt.is_null())
        .all(backend.db())
        .await?;
    if let Some(matched) = existing_tasks.into_iter().find(|t| {
        !matches!(t.status_enum(), TaskStatus::Done | TaskStatus::Dropped)
            && t.name.trim().eq_ignore_ascii_case(trimmed)
            && (project_id.is_none() || t.project_id == project_id)
    }) {
        let tid = matched.id;
        let need_doing = is_running && matched.status_enum() == TaskStatus::Todo;
        let need_due = matched.due_at.is_none() && matched.scheduled_start.is_none();
        if need_doing || need_due {
            let next_ver = matched.sync_version + 1;
            let mut am: tasks::ActiveModel = matched.into();
            am = am.reset_all();
            if need_doing {
                am.set_status(TaskStatus::Doing);
            }
            if need_due {
                am.due_at = Set(local_day_end_utc(local_date, tz));
            }
            am.updated_at = Set(Some(now));
            am.sync_seq = Set(0);
            am.sync_version = Set(next_ver);
            am.last_modified_by = Set(Some(user_id));
            am.last_device_id = Set(Some(backend.device_id().to_string()));
            am.update(backend.db()).await?;
        }
        return Ok(Some(tid));
    }

    let est = duration_mins.map(|m| m.clamp(5, 1440));
    let status = if is_running {
        TaskStatus::Doing
    } else {
        TaskStatus::Todo
    };
    let mut active = tasks::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set(trimmed.to_string()),
        project_id: Set(project_id),
        organization_id: Set(org_id),
        estimated_time: Set(est.map(|m| i64::from(m) * 60)),
        estimate_minutes: Set(est),
        spent_time: Set(0),
        priority: Set(500),
        assignee_id: Set(Some(member_id)),
        parent_id: Set(None),
        due_at: Set(local_day_end_utc(local_date, tz).or_else(|| {
            local_date
                .and_hms_opt(23, 59, 0)
                .map(|dt| Utc.from_utc_datetime(&dt))
        })),
        scheduled_start: Set(None),
        scheduled_end: Set(None),
        recurrence_rule: Set(None),
        difficulty: Set("normal".into()),
        status: Set(status.as_str().to_string()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        last_modified_by: Set(Some(user_id)),
        last_device_id: Set(Some(backend.device_id().to_string())),
        ..Default::default()
    };
    active.set_status(status);
    let created = backend.repos().task_insert(active).await?;
    Ok(Some(created.id))
}

struct CatchUnwindFuture<F: ?Sized>(std::pin::Pin<Box<F>>);

impl<F: std::future::Future + ?Sized> std::future::Future for CatchUnwindFuture<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let fut = self.0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.poll(cx))) {
            Ok(std::task::Poll::Ready(val)) => std::task::Poll::Ready(Ok(val)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(payload) => std::task::Poll::Ready(Err(payload)),
        }
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知 panic 异常".to_string()
    }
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
        active_note_id: None,
        cached_note_titles: std::collections::HashMap::new(),
        report_group_by: "project".into(),
        last_preview: None,
        auto_sync: None,
        sync_in_flight: Arc::new(AtomicBool::new(false)),
        backlinks_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        backup_handle: None,
        worker_tx,
    };

    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_local_date = chrono::Local::now().date_naive();

    loop {
        tokio::select! {
            biased;
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(WorkerCmd::Shutdown) | None => break,
                Some(cmd) => {
                    match CatchUnwindFuture(dispatch_cmd(&mut state, cmd, &bus)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => bus.send(AppMsg::Error(e.to_string())),
                        Err(payload) => {
                            let msg = panic_payload_message(payload);
                            tracing::error!("kejian-ui worker panicked: {msg}");
                            bus.send(AppMsg::Error(format!(
                                "后台任务发生异常（已自动恢复）：{msg}"
                            )));
                        }
                    }
                }
            },
            _ = tick.tick() => {
                let today_now = chrono::Local::now().date_naive();
                if today_now != last_local_date {
                    last_local_date = today_now;
                    if state.backend.is_some() {
                        if let Err(e) =
                            reload_and_send_scoped(&mut state, &bus, ReloadScope::NonNotes).await
                        {
                            tracing::warn!(error = %e, "midnight rollover reload failed");
                        }
                    }
                }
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

    if let Some(h) = state.backup_handle.take() {
        let _ = h.await;
    }
    if let Some(ref backend) = state.backend
        && sea_orm::ConnectionTrait::get_database_backend(backend.db())
            == sea_orm::DatabaseBackend::Sqlite
    {
        let _ = sea_orm::ConnectionTrait::execute_unprepared(
            backend.db(),
            "PRAGMA wal_checkpoint(TRUNCATE)",
        )
        .await;
    }
}

/// 将现有 SQLite 主库及 `-wal`/`-shm` 伴生文件安全重命名为带时间戳的备份文件（绝不删除数据）。
pub fn backup_sqlite_files(db_path: &std::path::Path) -> Result<Option<PathBuf>, String> {
    if !db_path.exists() {
        return Ok(None);
    }
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let file_name = db_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "数据库文件名包含非 UTF-8 字符".to_string())?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut seq = 0usize;
    let backup_name = loop {
        let candidate = if seq == 0 {
            format!("{file_name}.bak.{ts}")
        } else {
            format!("{file_name}.bak.{ts}-{seq}")
        };
        let clash = parent.join(&candidate).exists()
            || parent.join(format!("{candidate}-wal")).exists()
            || parent.join(format!("{candidate}-shm")).exists();
        if !clash {
            break candidate;
        }
        seq += 1;
    };
    let backup_path = parent.join(&backup_name);
    std::fs::rename(db_path, &backup_path)
        .map_err(|e| format!("备份旧数据库失败：{e}"))?;
    for suffix in ["-wal", "-shm"] {
        let old_side = parent.join(format!("{file_name}{suffix}"));
        if old_side.exists() {
            let new_side = parent.join(format!("{backup_name}{suffix}"));
            if let Err(e) = std::fs::rename(&old_side, &new_side) {
                tracing::warn!(error = %e, path = %old_side.display(), "备份伴生 WAL/SHM 文件失败");
            }
        }
    }
    Ok(Some(backup_path))
}

fn clear_worker_conn(st: &mut WorkerState) {
    if let Some(h) = st.backup_handle.take() {
        h.abort();
    }
    st.backend = None;
    st.org_id = None;
    st.user_id = None;
    st.member_id = None;
    st.active_note_id = None;
    st.cached_note_titles.clear();
    st.last_preview = None;
}

fn display_db_path(database_url: &str) -> String {
    kejian_core::backend::sqlite_path_from_url(database_url)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| database_url.to_string())
}

async fn connect_and_load(
    st: &mut WorkerState,
    database_url: String,
    active_org_id: Option<Id>,
    bus: &UiBus,
) -> KejianResult<()> {
    if let Some(parent) = database_url
        .strip_prefix("sqlite://")
        .and_then(|s| s.split('?').next())
        .map(PathBuf::from)
        .and_then(|p| p.parent().map(PathBuf::from))
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let device_id = format!("desktop-{}", Uuid::new_v4().simple());
    let backend = KejianBackend::connect(&database_url, &device_id).await?;
    let sys_cur = crate::platform::default_currency_for_system();
    let (user, default_org) = backend
        .bootstrap_local_user_with_locale(
            "本地用户",
            "local@kejian.local",
            "local-kejian-pass",
            Some(sys_cur),
        )
        .await?;
    let mut chosen: Option<(Id, Id, Id)> = None;
    if let Some(oid) = active_org_id {
        // 优先恢复已配对远端组织的远端 owner 成员身份（重启后保持同步绑定）
        let org_members = members::Entity::find()
            .filter(members::Column::OrganizationId.eq(oid))
            .filter(members::Column::DeletedAt.is_null())
            .all(backend.db())
            .await?;
        let bound_owner_id = if sync_state::Entity::find_by_id(oid)
            .one(backend.db())
            .await?
            .and_then(|s| s.remote_url)
            .is_some_and(|u| !u.trim().is_empty())
        {
            organizations::Entity::find_by_id(oid)
                .one(backend.db())
                .await?
                .map(|o| o.user_id)
        } else {
            None
        };
        if let Some(m) = bound_owner_id
            .and_then(|owner_id| org_members.iter().find(|m| m.user_id == owner_id))
            .or_else(|| org_members.iter().find(|m| m.user_id == user.id))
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
        return Err(KejianError::Internal("无法确定当前组织成员".into()));
    };
    st.org_id = Some(org_id);
    st.user_id = Some(uid);
    st.member_id = Some(member_id);
    st.backend = Some(backend);
    // 启动时后台预热 usvg、charts-rs 系统字体库与 two_face 语法库，消除首帧 UI 线程卡顿
    tokio::task::spawn_blocking(|| {
        kejian_notes::svg_raster::warm_up_fonts();
        kejian_notes::code_highlight::warm_up_syntax();
    });
    reload_and_send(st, bus).await?;
    if let Some(db_path) = kejian_core::backend::sqlite_path_from_url(&database_url)
        && let Some(ref backend) = st.backend
    {
        let db = backend.db().clone();
        st.backup_handle = Some(tokio::spawn(async move {
            if let Err(e) = kejian_core::backend::backup_daily_sqlite(&db, &db_path, 14).await {
                tracing::warn!(error = %e, "daily sqlite backup failed");
            }
        }));
    }
    Ok(())
}

async fn handle_cmd(st: &mut WorkerState, cmd: WorkerCmd, bus: &UiBus) -> KejianResult<()> {
    match cmd {
        WorkerCmd::ConnectAndLoad {
            database_url,
            active_org_id,
        } => {
            if let Err(e) = connect_and_load(st, database_url.clone(), active_org_id, bus).await {
                clear_worker_conn(st);
                bus.send(AppMsg::ConnectFailed {
                    db_path: display_db_path(&database_url),
                    error: e.to_string(),
                });
            }
        }
        WorkerCmd::BackupAndResetDb { database_url } => {
            let db_path = kejian_core::backend::sqlite_path_from_url(&database_url)
                .ok_or_else(|| KejianError::BadRequest("当前数据库不是本地 SQLite 文件，无法执行备份重建".into()))?;
            // 必须先释放连接池句柄再重命名主库与 WAL/SHM 文件
            clear_worker_conn(st);
            let backup_path = backup_sqlite_files(&db_path).map_err(KejianError::Internal)?;
            if let Err(e) = connect_and_load(st, database_url.clone(), None, bus).await {
                clear_worker_conn(st);
                bus.send(AppMsg::ConnectFailed {
                    db_path: display_db_path(&database_url),
                    error: e.to_string(),
                });
            } else if let Some(bak) = backup_path {
                bus.toast(
                    ToastTone::Success,
                    format!("已将旧库备份至 {} 并重建本地库", bak.display()),
                );
            } else {
                bus.toast(ToastTone::Success, "已创建全新本地库");
            }
        }
        WorkerCmd::SwitchOrg(org_id) => {
            let (backend, _, _, _) = require_ctx(st)?;
            let org_members = members::Entity::find()
                .filter(members::Column::OrganizationId.eq(org_id))
                .filter(members::Column::DeletedAt.is_null())
                .all(backend.db())
                .await?;
            let bound_owner_id = if sync_state::Entity::find_by_id(org_id)
                .one(backend.db())
                .await?
                .and_then(|s| s.remote_url)
                .is_some_and(|u| !u.trim().is_empty())
            {
                organizations::Entity::find_by_id(org_id)
                    .one(backend.db())
                    .await?
                    .map(|o| o.user_id)
            } else {
                None
            };
            let picked = bound_owner_id
                .and_then(|owner_id| org_members.iter().find(|m| m.user_id == owner_id))
                .or_else(|| st.user_id.and_then(|uid| org_members.iter().find(|m| m.user_id == uid)))
                .or_else(|| org_members.first());
            if let Some(m) = picked {
                st.org_id = Some(org_id);
                st.user_id = Some(m.user_id);
                st.member_id = Some(m.id);
                st.active_note_id = None;
                st.cached_note_titles.clear();
                st.last_preview = None;
                reload_and_send(st, bus).await?;
            } else {
                return Err(KejianError::NotFound("目标团队不存在或无有效成员".into()));
            }
        }
        WorkerCmd::StartTimer { .. }
        | WorkerCmd::CreateTimeEntry { .. }
        | WorkerCmd::UpdateTimeEntry { .. }
        | WorkerCmd::ScheduleTask { .. }
        | WorkerCmd::UnscheduleTask { .. }
        | WorkerCmd::PromoteTimeEntryToTask { .. }
        | WorkerCmd::QuickCapture(_)
        | WorkerCmd::CreateTaskQuick(_) => {}
        WorkerCmd::CreateProject { name } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let (proj, created) = backend
                .resolve_or_create_project(org_id, user_id, &name)
                .await?;
            bus.toast(
                ToastTone::Success,
                if created {
                    format!("已创建项目：{}", proj.name)
                } else {
                    format!("已匹配项目：{}", proj.name)
                },
            );
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::StopTimer(entry_id) => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let stopped = backend.stop_timer(org_id, entry_id, Some(Utc::now())).await?;
            let mut msg = "计时已停止".to_string();
            if let Some(end_n) = stopped.end_ {
                let ctx = local_parse_context();
                let secs = (end_n - stopped.start).num_seconds().max(0);
                let range = kejian_core::TimeRange {
                    start: chrono::TimeZone::from_utc_datetime(&Utc, &stopped.start),
                    end: chrono::TimeZone::from_utc_datetime(&Utc, &end_n),
                };
                if let Ok(written) = sync_entity_back_to_notes_local(
                    backend,
                    org_id,
                    user_id,
                    "time_entry",
                    entry_id,
                    kejian_core::EntityLineChange::TimeEntryDuration { range, seconds: secs },
                    ctx.tz,
                )
                .await
                {
                    for (nid, next_body) in written {
                        bus.send(AppMsg::NoteSaved {
                            note_id: nid,
                            new_body: next_body,
                            created_count: 0,
                            save_token: 0,
                            silent: true,
                        });
                    }
                }
                if let Ok((dxp, dcoins, lv_up)) = backend
                    .award_focus_for_entry(org_id, user_id, stopped.start, end_n)
                    .await
                    && (dxp > 0 || dcoins > 0)
                {
                    msg = format!("计时已停止 · 专注奖励 +{dxp} 修为 / +{dcoins} 青蚨");
                    if lv_up > 0 {
                        msg.push_str(" · 品阶晋升！");
                    }
                }
            }
            bus.toast(ToastTone::Info, msg);
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::StopAllTimers => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            let running = backend
                .repos()
                .running_entries_of_member(org_id, member_id)
                .await?;
            let count = running.len();
            let mut total_xp = 0;
            let mut total_coins = 0;
            for e in running {
                if let Ok(stopped) = backend.stop_timer(org_id, e.id, Some(Utc::now())).await
                    && let Some(end_n) = stopped.end_
                {
                    let ctx = local_parse_context();
                    let secs = (end_n - stopped.start).num_seconds().max(0);
                    let range = kejian_core::TimeRange {
                        start: chrono::TimeZone::from_utc_datetime(&Utc, &stopped.start),
                        end: chrono::TimeZone::from_utc_datetime(&Utc, &end_n),
                    };
                    if let Ok(written) = sync_entity_back_to_notes_local(
                        backend,
                        org_id,
                        user_id,
                        "time_entry",
                        e.id,
                        kejian_core::EntityLineChange::TimeEntryDuration { range, seconds: secs },
                        ctx.tz,
                    )
                    .await
                    {
                        for (nid, next_body) in written {
                            bus.send(AppMsg::NoteSaved {
                                note_id: nid,
                                new_body: next_body,
                                created_count: 0,
                                save_token: 0,
                                silent: true,
                            });
                        }
                    }
                    if let Ok((dxp, dcoins, _)) = backend
                        .award_focus_for_entry(org_id, user_id, stopped.start, end_n)
                        .await
                    {
                        total_xp += dxp;
                        total_coins += dcoins;
                    }
                }
            }
            if total_xp > 0 || total_coins > 0 {
                bus.toast(
                    ToastTone::Success,
                    format!("已停止 {count} 个计时器 · 专注 +{total_xp} 修为 / +{total_coins} 青蚨"),
                );
            } else {
                bus.toast(ToastTone::Info, format!("已停止 {count} 个运行中计时器"));
            }
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::DeleteTimeEntry(entry_id) => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            backend.delete_time_entry(org_id, entry_id).await?;
            bus.toast(ToastTone::Info, "已删除时间记录");
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::SplitTimeEntry { entry_id, split_at } => {
            let (backend, org_id, user_id, member_id) = require_ctx(st)?;
            let existing = backend
                .repos()
                .time_entry_find_in_org(entry_id, org_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
            let Some(orig_end) = existing.end_ else {
                return Err(KejianError::BadRequest("运行中的计时无法拆分，请先停止".into()));
            };
            let split_naive = split_at.naive_utc();
            if split_naive <= existing.start || split_naive >= orig_end {
                return Err(KejianError::BadRequest("拆分时间必须位于起止区间内部".into()));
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::SaveTimelineColorPrefs(prefs) => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let prefs = prefs.normalized();
            if let Err(e) = save_timeline_color_prefs(backend, org_id, user_id, &prefs).await {
                bus.send(AppMsg::Error(e.to_string()));
                reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
                return Ok(());
            }
            bus.toast(ToastTone::Success, "时间块配色已保存");
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::ClearAllTimeEntryColors => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            match backend.clear_all_time_entry_colors(org_id, None).await {
                Ok(cleared) => {
                    bus.toast(
                        ToastTone::Success,
                        format!("已清除 {cleared} 条时间块的独立配色"),
                    );
                }
                Err(e) => {
                    bus.send(AppMsg::Error(e.to_string()));
                }
            }
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::UpdateProjectColor {
            project_id,
            color_hex,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let update_res: KejianResult<()> = async {
                let rgb = crate::theme::parse_hex_rgb(&color_hex)
                    .ok_or_else(|| KejianError::BadRequest("无效的项目色值，应为 #RRGGBB".into()))?;
                let normalized_hex = crate::theme::format_hex_rgb(rgb);
                let existing = projects::Entity::find_by_id(project_id)
                    .filter(projects::Column::OrganizationId.eq(org_id))
                    .filter(projects::Column::DeletedAt.is_null())
                    .one(backend.db())
                    .await?
                    .ok_or_else(|| KejianError::NotFound("project".into()))?;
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
                Ok(())
            }
            .await;
            if let Err(e) = update_res {
                bus.send(AppMsg::Error(e.to_string()));
            } else {
                bus.toast(ToastTone::Success, "项目配色已更新");
            }
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::CreateTaskExtended { .. }
        | WorkerCmd::UpdateTaskMeta { .. }
        | WorkerCmd::CreateHabit { .. }
        | WorkerCmd::CheckinHabit { .. }
        | WorkerCmd::DeleteHabit(_)
        | WorkerCmd::CreateReward { .. }
        | WorkerCmd::RedeemReward(_)
        | WorkerCmd::DeleteReward(_)
        | WorkerCmd::UpdateGamificationSettings { .. }
        | WorkerCmd::ApplyGamifiedPlan { .. } => {
            Box::pin(handle_gamification_cmd(st, cmd, bus)).await?;
        }
        WorkerCmd::SetTaskStatus { task_id, status } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let outcome = backend
                .complete_task_with_gamification(org_id, user_id, task_id, status)
                .await?;
            let ctx = local_parse_context();
            if let Ok(written) = sync_entity_back_to_notes_local(
                backend,
                org_id,
                user_id,
                "task",
                task_id,
                kejian_core::EntityLineChange::TaskDone {
                    done: status == TaskStatus::Done,
                },
                ctx.tz,
            )
            .await
            {
                for (nid, next_body) in written {
                    bus.send(AppMsg::NoteSaved {
                        note_id: nid,
                        new_body: next_body,
                        created_count: 0,
                        save_token: 0,
                        silent: true,
                    });
                }
            }
            let mut msg = format!("任务状态已更新为 {}", status.as_str());
            if outcome.delta_xp > 0 || outcome.delta_coins > 0 {
                msg.push_str(&format!(
                    " · +{} 修为 / +{} 青蚨",
                    outcome.delta_xp, outcome.delta_coins
                ));
            }
            if let Some(ref sp) = outcome.spawned_task {
                msg.push_str(&format!(" · 已生成下期「{}」", sp.name));
            }
            if outcome.leveled_up > 0
                && let Some(lv) = outcome.new_level
            {
                let rk = kejian_core::gamification::rank_for_level(lv);
                msg.push_str(&format!(" · 晋升 {lv} 级·{}！", rk.title));
            }
            bus.toast(ToastTone::Success, msg);
            Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await?;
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
                        kejian_notes::engine::markdown_to_docxml(&md, &title)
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
            if !is_folder {
                st.active_note_id = Some(created.id);
            }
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
        WorkerCmd::CreateLinkedTaskNote {
            task_id,
            title,
            project_id,
            parent_note_id,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let body = kejian_notes::engine::markdown_to_docxml(&format!("# {title}\n\n"), &title);
            let created = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility: NoteVisibility::Private,
                    title: title.clone(),
                    format: NoteFormat::Docxml,
                    body,
                    project_id,
                    task_id: Some(task_id),
                    time_entry_id: None,
                    parent_note_id,
                    tags: vec![],
                    auto_extract_tasks: true,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            st.active_note_id = Some(created.id);
            bus.send(AppMsg::NoteCreated {
                note_id: created.id,
                is_folder: false,
            });
            bus.toast(ToastTone::Success, format!("已创建任务关联笔记：{title}"));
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
            let body = kejian_notes::engine::markdown_to_docxml(&body_md, &title);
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
            st.active_note_id = Some(created.id);
            bus.send(AppMsg::NoteCreated {
                note_id: created.id,
                is_folder: false,
            });
            bus.toast(ToastTone::Success, format!("已保存为新笔记：{title}"));
            reload_and_send(st, bus).await?;
        }
        WorkerCmd::SetReportGroupBy(key) => {
            st.report_group_by = key;
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::LoadNoteDetail { note_id } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let db_note = backend.db().clone();
            let svc = NotesService::new(db_note.clone());
            let note = svc.get_note(org_id, note_id).await?;
            if note.format == "folder" {
                return Ok(());
            }
            st.active_note_id = Some(note_id);
            let revs: Vec<NoteRevisionVm> = svc
                .list_revisions_for_active_note(note_id)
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
            let fmt = note.format_enum();
            let note_title = note.title.clone();
            // 两段式极速开文：先立即回传正文与修订，再独立 task 补发反链（不阻塞 worker_loop）
            bus.send(AppMsg::NoteDetailLoaded {
                note_id,
                title: note.title,
                body: note.body,
                format: fmt,
                revisions: revs,
                backlinks: Vec::new(),
                mentions: Vec::new(),
            });
            let seq = st.backlinks_seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            let db_bl = db_note;
            let bus_bl = bus.clone();
            let seq_guard = Arc::clone(&st.backlinks_seq);
            tokio::spawn(async move {
                if seq_guard.load(Ordering::SeqCst) != seq {
                    return;
                }
                let svc = NotesService::new(db_bl);
                let (backlinks, mentions) = svc
                    .note_backlinks_and_mentions(org_id, user_id, note_id, &note_title, 20)
                    .await
                    .unwrap_or_default();
                if seq_guard.load(Ordering::SeqCst) == seq {
                    bus_bl.send(AppMsg::NoteBacklinksLoaded {
                        note_id,
                        backlinks,
                        mentions,
                    });
                }
            });
        }
        WorkerCmd::SearchNoteBodies { query, seq } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let ids = svc
                .search_note_ids_by_body(org_id, user_id, &query, 200)
                .await
                .unwrap_or_default();
            bus.send(AppMsg::NoteSearchHits { seq, query, ids });
        }
        WorkerCmd::RenameNote { note_id, title } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let updated = svc
                .update_meta(org_id, note_id, Some(title.clone()), None, None, None, None)
                .await?;
            if updated.format != "folder" {
                st.cached_note_titles
                    .insert(updated.id, (updated.title.clone(), updated.task_id));
            }
            bus.send(AppMsg::NoteHeaderPatched(Box::new(
                note_header_patch_from_model(&updated),
            )));
            bus.toast(ToastTone::Success, format!("已重命名为：{title}"));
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
            let updated = svc.move_note(org_id, note_id, parent_note_id).await?;
            bus.send(AppMsg::NoteHeaderPatched(Box::new(
                note_header_patch_from_model(&updated),
            )));
            bus.toast(ToastTone::Success, "已移动位置");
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
            let all = svc.list_note_headers(org_id, user_id, false).await?;
            if let Some(existing) = all
                .iter()
                .find(|n| n.format != "folder" && n.title == date_str)
            {
                st.active_note_id = Some(existing.id);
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
            let body = kejian_notes::engine::markdown_to_docxml(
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
        WorkerCmd::AppendDailyNote { date_str, text } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                bus.toast(ToastTone::Info, "便签内容为空");
                return Ok(());
            }
            let svc = NotesService::new(backend.db().clone());
            let all = svc.list_note_headers(org_id, user_id, false).await?;
            let target = if let Some(existing) = all
                .iter()
                .find(|n| n.format != "folder" && n.title == date_str)
            {
                svc.get_note(org_id, existing.id).await?
            } else {
                let folder_id = if let Some(f) = all
                    .iter()
                    .find(|n| n.format == "folder" && n.title == "日记")
                {
                    f.id
                } else {
                    svc.create_note(NewNote {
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
                    .await?
                    .id
                };
                let body = kejian_notes::engine::markdown_to_docxml(
                    &format!(
                        "# {date_str}\n\n## 今日重点\n\n- [ ] \n\n## 时间记录\n\n- @time 09:00-09:30 晨间规划\n"
                    ),
                    &date_str,
                );
                svc.create_note(NewNote {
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
                .await?
            };
            let appended_xml = kejian_notes::engine::markdown_to_docxml(trimmed, &target.title);
            let mut new_body = target.body.clone();
            if new_body.contains("</doc>") {
                let inner = appended_xml
                    .split_once("<body>")
                    .and_then(|(_, rest)| rest.rsplit_once("</body>"))
                    .map(|(b, _)| b)
                    .unwrap_or(trimmed);
                if let Some(pos) = new_body.rfind("</body>") {
                    new_body.insert_str(pos, &format!("\n{inner}\n"));
                }
            } else {
                new_body.push_str("\n\n");
                new_body.push_str(trimmed);
            }
            let ctx = local_parse_context();
            let adapter = CoreSyntaxAdapter::new(&ctx);
            let syntax = adapter.syntax();
            let mut sink = BufferingSink::default();
            // 追加原文不隐式创建重复任务；提取任务由用户显式点击「提取待办/工时」触发
            let (saved, _outcome) = svc
                .save_body(
                    org_id,
                    target.id,
                    &new_body,
                    "快速便签追加",
                    user_id,
                    Some(backend.device_id()),
                    &syntax,
                    &mut sink,
                )
                .await?;
            bus.send(AppMsg::NoteCreated {
                note_id: saved.id,
                is_folder: false,
            });
            bus.toast(ToastTone::Success, format!("已追加至今日日记（{date_str}）"));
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
            let mut updated = svc
                .update_meta(org_id, note_id, None, pinned, None, None, tags)
                .await?;
            if let Some(vis) = visibility {
                let next_ver = updated.sync_version + 1;
                let mut am: notes::ActiveModel = updated.into();
                am.visibility = Set(vis);
                am.updated_at = Set(Some(Utc::now().naive_utc()));
                am.sync_seq = Set(0);
                am.sync_version = Set(next_ver);
                updated = am.update(backend.db()).await?;
            }
            if updated.format != "folder" {
                st.cached_note_titles
                    .insert(updated.id, (updated.title.clone(), updated.task_id));
            }
            bus.send(AppMsg::NoteHeaderPatched(Box::new(
                note_header_patch_from_model(&updated),
            )));
            bus.toast(ToastTone::Success, "文档属性已更新");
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
            st.active_note_id = Some(note_id);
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
            let save_res: KejianResult<(String, usize, bool)> = async {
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
                let touched_entities = !sink.ops.is_empty();
                let now_naive = Utc::now().naive_utc();
                for op in sink.ops {
                    match op {
                        PendingDirectiveOp::CreateTask {
                            entity_id,
                            title,
                            done,
                            estimate,
                            project_hint,
                            date,
                            deadline,
                        } => {
                            let status = if done { TaskStatus::Done } else { TaskStatus::Todo };
                            let resolved_proj = if project_hint.is_some() {
                                Box::pin(resolve_project_for_cmd(
                                    backend,
                                    org_id,
                                    user_id,
                                    None,
                                    project_hint.as_deref(),
                                ))
                                .await?
                                .or(existing.project_id)
                            } else {
                                existing.project_id
                            };
                            let due_at = deadline
                                .or(date)
                                .and_then(|d| d.and_hms_opt(23, 59, 0))
                                .map(|dt| chrono::TimeZone::from_utc_datetime(&Utc, &(dt - ctx.tz)));
                            let mut am = tasks::ActiveModel {
                                id: Set(entity_id),
                                name: Set(title),
                                project_id: Set(resolved_proj),
                                organization_id: Set(org_id),
                                estimated_time: Set(estimate.map(|m| i64::from(m) * 60)),
                                estimate_minutes: Set(estimate),
                                due_at: Set(due_at),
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
                        PendingDirectiveOp::UpdateTask {
                            entity_id,
                            title,
                            done,
                            estimate,
                            deadline,
                        } => {
                            if let Some(existing_task) =
                                backend.repos().task_find_in_org(entity_id, org_id).await?
                            {
                                let status = if done {
                                    TaskStatus::Done
                                } else if existing_task.status_enum() == TaskStatus::Done {
                                    TaskStatus::Todo
                                } else {
                                    existing_task.status_enum()
                                };
                                let next_ver = existing_task.sync_version + 1;
                                let mut am: tasks::ActiveModel = existing_task.into();
                                am = am.reset_all();
                                if !title.is_empty() {
                                    am.name = Set(title);
                                }
                                am.set_status(status);
                                if let Some(est) = estimate {
                                    am.estimate_minutes = Set(Some(est));
                                    am.estimated_time = Set(Some(i64::from(est) * 60));
                                }
                                if let Some(d) = deadline
                                    && let Some(dt) = d.and_hms_opt(23, 59, 0)
                                {
                                    am.due_at = Set(Some(chrono::TimeZone::from_utc_datetime(
                                        &Utc,
                                        &(dt - ctx.tz),
                                    )));
                                }
                                am.updated_at = Set(Some(now_naive));
                                am.sync_seq = Set(0);
                                am.sync_version = Set(next_ver);
                                am.last_modified_by = Set(Some(user_id));
                                am.last_device_id = Set(Some(backend.device_id().to_string()));
                                am.update(backend.db()).await?;
                            }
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
                        PendingDirectiveOp::UpdateTimeEntry {
                            entity_id,
                            title,
                            range,
                        } => {
                            if let Some(existing_entry) = backend
                                .repos()
                                .time_entry_find_in_org(entity_id, org_id)
                                .await?
                            {
                                let next_ver = existing_entry.sync_version + 1;
                                let mut am: time_entries::ActiveModel = existing_entry.into();
                                am = am.reset_all();
                                if !title.is_empty() {
                                    am.description = Set(title);
                                }
                                if let Some(r) = range {
                                    am.start = Set(r.start.naive_utc());
                                    am.end_ = Set(Some(r.end.naive_utc()));
                                }
                                am.updated_at = Set(Some(now_naive));
                                am.sync_seq = Set(0);
                                am.sync_version = Set(next_ver);
                                am.last_modified_by = Set(Some(user_id));
                                am.last_device_id = Set(Some(backend.device_id().to_string()));
                                am.update(backend.db()).await?;
                            }
                        }
                    }
                }
                Ok((updated.body, outcome.created_total(), touched_entities))
            }
            .await;

            match save_res {
                Ok((new_body, created_count, touched_entities)) => {
                    st.active_note_id = Some(note_id);
                    bus.send(AppMsg::NoteSaved {
                        note_id,
                        new_body,
                        created_count,
                        save_token,
                        silent,
                    });
                    if created_count > 0 || touched_entities {
                        reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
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
            let storage = kejian_core::storage::Storage::default();
            let (url, _ext) = kejian_notes::image_store::save_note_image(&storage, org_id, &bytes)?;
            bus.send(AppMsg::NoteImageSaved { url, caption });
            bus.toast(ToastTone::Success, "图片已保存并插入笔记");
        }
        WorkerCmd::RescheduleTaskTomorrow { task_id } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let task = backend
                .repos()
                .task_find_in_org(task_id, org_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("task".into()))?;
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::ToggleTaskPin { task_id } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let task = backend
                .repos()
                .task_find_in_org(task_id, org_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("task".into()))?;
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::SetNoteAutoExtract { note_id, enabled } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            let updated = svc
                .update_meta(org_id, note_id, None, None, None, Some(enabled), None)
                .await?;
            bus.send(AppMsg::NoteHeaderPatched(Box::new(
                note_header_patch_from_model(&updated),
            )));
            bus.toast(
                ToastTone::Info,
                if enabled {
                    "已开启本笔记 D13 自动提取"
                } else {
                    "已关闭本笔记 D13 自动提取"
                },
            );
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::PairRemote { remote_url, token } => {
            let (backend, cur_org_id, cur_user_id, _) = require_ctx(st)?;
            let insp = crate::sync_engine::inspect_remote_binding(
                backend.db(),
                cur_org_id,
                cur_user_id,
                &remote_url,
                &token,
            )
            .await?;
            if insp.remote_has_current {
                let paired = crate::sync_engine::pair_with_remote(
                    backend.db(),
                    backend.device_id(),
                    &remote_url,
                    &token,
                    Some(cur_org_id),
                )
                .await?;
                crate::sync_engine::realign_local_org_ownership(
                    backend.db(),
                    cur_org_id,
                    paired.user_id,
                    paired.member_id,
                )
                .await?;
                st.user_id = Some(paired.user_id);
                st.org_id = Some(paired.org_id);
                st.member_id = Some(paired.member_id);
                st.active_note_id = None;
                st.cached_note_titles.clear();
                st.last_preview = None;
                bus.send(AppMsg::RemoteBound {
                    org_id: paired.org_id,
                });
                bus.toast(
                    ToastTone::Success,
                    format!("已绑定远端账号 {} · 组织「{}」", paired.user_name, paired.org_name),
                );
                reload_and_send(st, bus).await?;
            } else {
                bus.send(AppMsg::SyncBindChoiceRequired(Box::new(
                    to_bind_choice_vm(insp, remote_url, token, false),
                )));
            }
        }
        WorkerCmd::PublishLocalOrgAndBind {
            remote_url,
            token,
            org_id,
            sync_after,
        } => {
            let backend = st
                .backend
                .as_ref()
                .ok_or_else(|| KejianError::Internal("本地数据库尚未初始化".into()))?;
            let paired = crate::sync_engine::publish_local_org_to_remote(
                backend.db(),
                backend.device_id(),
                org_id,
                &remote_url,
                &token,
            )
            .await?;
            st.user_id = Some(paired.user_id);
            st.org_id = Some(paired.org_id);
            st.member_id = Some(paired.member_id);
            st.active_note_id = None;
            st.cached_note_titles.clear();
            st.last_preview = None;
            bus.send(AppMsg::RemoteBound {
                org_id: paired.org_id,
            });
            bus.toast(
                ToastTone::Success,
                format!(
                    "已将空间「{}」发布并绑定到远端账号 {}",
                    paired.org_name, paired.user_name
                ),
            );
            reload_and_send(st, bus).await?;
            if sync_after {
                spawn_sync_task(st, remote_url, token, bus, false)?;
            }
        }
        WorkerCmd::BindExistingRemoteOrg {
            remote_url,
            token,
            target_org_id,
            sync_after,
        } => {
            let backend = st
                .backend
                .as_ref()
                .ok_or_else(|| KejianError::Internal("本地数据库尚未初始化".into()))?;
            let paired = crate::sync_engine::pair_with_remote(
                backend.db(),
                backend.device_id(),
                &remote_url,
                &token,
                Some(target_org_id),
            )
            .await?;
            st.user_id = Some(paired.user_id);
            st.org_id = Some(paired.org_id);
            st.member_id = Some(paired.member_id);
            st.active_note_id = None;
            st.cached_note_titles.clear();
            st.last_preview = None;
            bus.send(AppMsg::RemoteBound {
                org_id: paired.org_id,
            });
            bus.toast(
                ToastTone::Success,
                format!("已绑定并切换至远端空间「{}」", paired.org_name),
            );
            reload_and_send(st, bus).await?;
            if sync_after {
                spawn_sync_task(st, remote_url, token, bus, false)?;
            }
        }
        WorkerCmd::SyncNow { remote_url, token } => {
            spawn_sync_task(st, remote_url, token, bus, false)?;
        }
        WorkerCmd::ProbeSyncStatus {
            remote_url,
            token,
            manual,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let db = backend.db().clone();
            let bus_bg = bus.clone();
            tokio::spawn(async move {
                match crate::sync_engine::probe_sync_status(&db, org_id, user_id, &remote_url, &token)
                    .await
                {
                    Ok(vm) => {
                        bus_bg.send(AppMsg::SyncProgress(Box::new(vm)));
                    }
                    Err(err) => {
                        tracing::debug!("探测远端同步统计失败：{err}");
                        let local_inv =
                            kejian_sync::compute_sync_inventory(&db, org_id, Some(user_id), true)
                                .await
                                .unwrap_or_default();
                        let vm = crate::state::SyncProgressVm {
                            active: false,
                            phase: crate::state::SyncPhase::Failed,
                            phase_detail: format!("探测远端统计失败：{err}"),
                            local_total: local_inv.total,
                            local_synced: local_inv.synced,
                            local_pending: local_inv.pending_push,
                            local_notes: local_inv.notes,
                            local_tasks: local_inv.tasks,
                            local_projects: local_inv.projects,
                            local_time_entries: local_inv.time_entries,
                            local_other: local_inv.other,
                            ..Default::default()
                        };
                        bus_bg.send(AppMsg::SyncProgress(Box::new(vm)));
                        if manual {
                            bus_bg.toast(ToastTone::Warning, format!("刷新远端统计失败：{err}"));
                        }
                    }
                }
            });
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
                storage: Some(kejian_core::storage::Storage::default()),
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
                    "完整备份 ZIP 已导出".to_string()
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
                    "排班计划文件已导出".to_string()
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
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::CreateOrganization { name } => {
            Box::pin(handle_create_org_cmd(st, name, bus)).await?;
        }
        WorkerCmd::UpdateOrgCurrency { currency } => {
            Box::pin(handle_org_currency_cmd(st, currency, bus)).await?;
        }
        WorkerCmd::CreateApiToken { name, scopes } => {
            Box::pin(handle_create_api_token_cmd(st, name, scopes, bus)).await?;
        }
        WorkerCmd::RevokeApiToken { token_id } => {
            Box::pin(handle_revoke_api_token_cmd(st, token_id, bus)).await?;
        }
        WorkerCmd::SaveToolAllowlist { allowed_tools } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let registry = kejian_ai::ToolRegistry::with_default_tools();
            let filtered: Vec<String> = allowed_tools
                .into_iter()
                .filter(|name| {
                    registry
                        .get(name)
                        .is_some_and(|t| t.risk() == RiskLevel::WriteLow)
                })
                .collect();
            let value = serde_json::json!(filtered);
            backend
                .repos()
                .upsert_setting(
                    org_id,
                    "synced",
                    ALLOWLIST_SETTING_KEY,
                    value,
                    Some(user_id),
                    Some(backend.device_id()),
                )
                .await?;
            bus.toast(ToastTone::Success, "AI 工具免确认白名单已持久化");
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::SendAiMessage {
            prompt,
            auto_allow_tools,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let req = kejian_ai::contracts::ChatRequest {
                organization_id: org_id,
                user_id,
                session_id: None,
                provider_id: None,
                message: prompt,
                auto_allow_tools,
            };
            let registry = kejian_ai::ToolRegistry::with_default_tools()
                .with_device_id(backend.device_id());
            let resp = kejian_ai::AiService::new()
                .chat(backend.db(), None, &registry, req, backend.device_id())
                .await?;
            bus.send(AppMsg::AiReply { text: resp.reply });
            if !resp.pending_actions.is_empty() {
                bus.toast(
                    ToastTone::Info,
                    format!("已生成 {} 条待确认 AI 操作卡片", resp.pending_actions.len()),
                );
            }
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::DecideAiActions {
            approved_ids,
            rejected_ids,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            for id in approved_ids {
                kejian_ai::pending::approve_pending(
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
                kejian_ai::pending::reject_pending(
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
            kejian_ai::providers::upsert_provider(
                backend.db(),
                user_id,
                input,
                backend.device_id(),
            )
            .await?;
            bus.toast(ToastTone::Success, "AI 提供商已安全加密保存（密钥已脱敏）");
            reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await?;
        }
        WorkerCmd::RenderDiagram {
            key,
            kind,
            source,
            dark,
            max_w,
            dpr,
        } => {
            static DIAG_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
            let sem = DIAG_SEM
                .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
                .clone();
            let bus_tx = bus.clone();
            tokio::spawn(async move {
                let Ok(permit) = sem.acquire_owned().await else {
                    return;
                };
                let res = tokio::task::spawn_blocking(move || {
                    let _keep = permit;
                    kejian_notes::render_diagram_svg(kind, &source, dark, max_w).and_then(|diag| {
                        kejian_notes::rasterize_svg_to_rgba(&diag.svg, max_w, 560.0, dpr)
                            .map(|bmp| (bmp, diag.prefer_light_paper))
                    })
                })
                .await
                .unwrap_or_else(|_| Err("图表渲染任务异常退出".into()));
                bus_tx.send(AppMsg::DiagramRendered { key, result: res });
            });
        }
        WorkerCmd::DecodeNoteImage {
            note_id,
            url,
            remote_mode,
        } => {
            use crate::config::RemoteImageMode;
            if !crate::remote_image::is_remote_image_url(&url) {
                let bus_tx = bus.clone();
                tokio::task::spawn_blocking(move || {
                    let decoded = crate::rich_canvas::decode_storage_image_raw(&url);
                    bus_tx.send(AppMsg::NoteImageDecoded {
                        note_id,
                        url,
                        persisted_local_url: None,
                        decoded,
                    });
                });
            } else if remote_mode == RemoteImageMode::Disabled {
                bus.send(AppMsg::NoteImageDecoded {
                    note_id,
                    url,
                    persisted_local_url: None,
                    decoded: None,
                });
            } else {
                static REMOTE_IMG_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
                let sem = REMOTE_IMG_SEM
                    .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(6)))
                    .clone();
                let org_id = st.org_id;
                let bus_tx = bus.clone();
                tokio::spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return;
                    };
                    let effective_mode = if remote_mode == RemoteImageMode::PersistToLibrary
                        && org_id.is_some()
                    {
                        RemoteImageMode::PersistToLibrary
                    } else {
                        RemoteImageMode::CacheOnly
                    };
                    let cache_dir = crate::remote_image::default_cache_dir();

                    // 1. 已入库幂等复用（零网络重复下载）
                    if effective_mode == RemoteImageMode::PersistToLibrary
                        && let Some(oid) = org_id
                    {
                        let url_probe = url.clone();
                        let hit = tokio::task::spawn_blocking(move || {
                            let storage = kejian_core::storage::Storage::default();
                            let (local_url, bytes) =
                                crate::remote_image::find_existing_persisted_remote_image(
                                    &storage, oid, &url_probe,
                                )?;
                            let ext_hint = local_url.rsplit_once('.').map(|(_, e)| e);
                            let decoded =
                                crate::rich_canvas::decode_image_bytes_raw(&bytes, ext_hint);
                            Some((local_url, decoded))
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some((local_url, decoded)) = hit {
                            bus_tx.send(AppMsg::NoteImageDecoded {
                                note_id,
                                url,
                                persisted_local_url: Some(local_url),
                                decoded,
                            });
                            return;
                        }
                    }

                    // 2. 尝试读取本机磁盘缓存（兼容 CacheOnly 复读及无缝晋升入库）
                    let url_c = url.clone();
                    let dir_c = cache_dir.clone();
                    let cached_bytes = tokio::task::spawn_blocking(move || {
                        crate::remote_image::read_cached_remote_image(&dir_c, &url_c)
                    })
                    .await
                    .ok()
                    .flatten();

                    let (raw_bytes, from_cache) = match cached_bytes {
                        Some(b) => (b, true),
                        None => match crate::remote_image::fetch_remote_image_bytes(&url).await {
                            Ok(b) => (b, false),
                            Err(err) => {
                                tracing::warn!("拉取外链图片失败 url={url}: {err}");
                                bus_tx.send(AppMsg::NoteImageDecoded {
                                    note_id,
                                    url,
                                    persisted_local_url: None,
                                    decoded: None,
                                });
                                return;
                            }
                        },
                    };

                    // 3. 归一化、落盘（入库或缓存）并解码 RGBA
                    let url_w = url.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let (ext, norm_bytes) =
                            match crate::remote_image::normalize_remote_image(&raw_bytes, &url_w) {
                                Ok(v) => v,
                                Err(err) => {
                                    tracing::warn!("校验外链图片失败 url={url_w}: {err}");
                                    return (None, None);
                                }
                            };
                        let persisted_local_url = if effective_mode
                            == RemoteImageMode::PersistToLibrary
                            && let Some(oid) = org_id
                        {
                            let storage = kejian_core::storage::Storage::default();
                            match crate::remote_image::persist_remote_image_to_library(
                                &storage,
                                oid,
                                &url_w,
                                ext,
                                &norm_bytes,
                            ) {
                                Ok(local_url) => Some(local_url),
                                Err(err) => {
                                    tracing::warn!("外链图片入库失败 url={url_w}: {err}");
                                    if !from_cache {
                                        let _ = crate::remote_image::write_cached_remote_image(
                                            &cache_dir,
                                            &url_w,
                                            &norm_bytes,
                                        );
                                    }
                                    None
                                }
                            }
                        } else {
                            if !from_cache
                                && let Err(err) = crate::remote_image::write_cached_remote_image(
                                    &cache_dir,
                                    &url_w,
                                    &norm_bytes,
                                )
                            {
                                tracing::warn!("写入外链图片缓存失败 url={url_w}: {err}");
                            }
                            None
                        };
                        let decoded =
                            crate::rich_canvas::decode_image_bytes_raw(&norm_bytes, Some(ext));
                        (persisted_local_url, decoded)
                    })
                    .await
                    .unwrap_or((None, None));

                    bus_tx.send(AppMsg::NoteImageDecoded {
                        note_id,
                        url,
                        persisted_local_url: res.0,
                        decoded: res.1,
                    });
                });
            }
        }
        WorkerCmd::RewriteNoteImageUrl {
            note_id,
            from_url,
            to_url,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let svc = NotesService::new(backend.db().clone());
            if let Err(err) = svc
                .rewrite_image_url_in_note(
                    org_id,
                    note_id,
                    &from_url,
                    &to_url,
                    user_id,
                    Some(backend.device_id()),
                )
                .await
            {
                tracing::warn!("改写笔记外链图片路径失败 note_id={note_id}: {err}");
            }
        }
        WorkerCmd::ClearRemoteImageCache => {
            let bus_tx = bus.clone();
            tokio::task::spawn_blocking(move || {
                let (removed, freed) = crate::remote_image::clear_remote_image_cache(
                    &crate::remote_image::default_cache_dir(),
                );
                let kb = (freed as f64 / 1024.0).round() as u64;
                bus_tx.toast(
                    ToastTone::Success,
                    format!("已清理 {removed} 个外链图片缓存文件（约 {kb} KB）"),
                );
            });
        }
        WorkerCmd::Shutdown => {}
    }
    Ok(())
}

fn require_ctx(st: &WorkerState) -> KejianResult<(&KejianBackend, Id, Id, Id)> {
    match (&st.backend, st.org_id, st.user_id, st.member_id) {
        (Some(b), Some(o), Some(u), Some(m)) => Ok((b, o, u, m)),
        _ => Err(KejianError::Internal("本地数据库尚未初始化".into())),
    }
}

fn spawn_sync_task(
    st: &WorkerState,
    remote_url: String,
    token: String,
    bus: &UiBus,
    is_auto: bool,
) -> KejianResult<()> {
    let (backend, org_id, user_id, _) = require_ctx(st)?;
    if remote_url.trim().is_empty() {
        if is_auto {
            return Ok(());
        }
        return Err(KejianError::BadRequest("请先填写远端同步服务地址".into()));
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
            is_auto,
            &bus_bg,
            &worker_tx,
        )
        .await
        {
            Ok(should_refresh) => {
                if should_refresh {
                    let _ = worker_tx.send(WorkerCmd::RefreshSnapshot);
                }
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

#[allow(clippy::too_many_arguments)]
async fn execute_sync_now(
    db: sea_orm::DatabaseConnection,
    device_id: String,
    org_id: Id,
    mut user_id: Id,
    remote_url: String,
    token: String,
    is_auto: bool,
    bus: &UiBus,
    worker_tx: &tokio::sync::mpsc::UnboundedSender<WorkerCmd>,
) -> KejianResult<bool> {
    let trimmed_url = remote_url.trim().trim_end_matches('/');
    let already_bound = sync_state::Entity::find_by_id(org_id)
        .one(&db)
        .await?
        .and_then(|s| s.remote_url)
        .is_some_and(|u| u.trim_end_matches('/') == trimmed_url);
    if !already_bound {
        if is_auto {
            return Ok(false);
        }
        let insp = crate::sync_engine::inspect_remote_binding(
            &db,
            org_id,
            user_id,
            trimmed_url,
            &token,
        )
        .await?;
        if !insp.remote_has_current {
            bus.send(AppMsg::SyncBindChoiceRequired(Box::new(
                to_bind_choice_vm(insp, trimmed_url.to_string(), token, true),
            )));
            return Ok(false);
        }
        let paired = crate::sync_engine::pair_with_remote(
            &db,
            &device_id,
            trimmed_url,
            &token,
            Some(org_id),
        )
        .await?;
        crate::sync_engine::realign_local_org_ownership(
            &db,
            org_id,
            paired.user_id,
            paired.member_id,
        )
        .await?;
        user_id = paired.user_id;
        bus.send(AppMsg::RemoteBound { org_id });
        let _ = worker_tx.send(WorkerCmd::SwitchOrg(org_id));
    }
    let storage = kejian_core::storage::Storage::default();
    let bus_prog = bus.clone();
    let on_progress: crate::sync_engine::SyncProgressCb = Arc::new(move |vm| {
        bus_prog.send(AppMsg::SyncProgress(Box::new(vm)));
    });
    let summary = crate::sync_engine::sync_once_with_progress(
        &db,
        &device_id,
        org_id,
        user_id,
        trimmed_url,
        &token,
        200,
        &storage,
        Some(on_progress),
    )
    .await?;
    let has_changes = summary.pushed > 0
        || summary.merged > 0
        || summary.conflicts > 0
        || summary.rejected > 0
        || summary.pulled > 0
        || summary.images_uploaded > 0
        || summary.images_downloaded > 0;
    if is_auto && !has_changes {
        return Ok(false);
    }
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
    Ok(true)
}

fn to_bind_choice_vm(
    insp: crate::sync_engine::RemoteBindingInspection,
    remote_url: String,
    token: String,
    sync_after_bind: bool,
) -> crate::state::SyncBindChoiceVm {
    crate::state::SyncBindChoiceVm {
        remote_url,
        token,
        remote_user_name: insp.remote_user_name,
        local_org_id: insp.local_org_id,
        local_org_name: insp.local_org_name,
        local_item_count: insp.local_item_count,
        remote_orgs: insp
            .remote_orgs
            .into_iter()
            .map(|(id, name, role)| crate::state::RemoteOrgChoiceVm { id, name, role })
            .collect(),
        sync_after_bind,
    }
}

enum PendingDirectiveOp {
    CreateTask {
        entity_id: Id,
        title: String,
        done: bool,
        estimate: Option<i32>,
        project_hint: Option<String>,
        date: Option<chrono::NaiveDate>,
        deadline: Option<chrono::NaiveDate>,
    },
    UpdateTask {
        entity_id: Id,
        title: String,
        done: bool,
        estimate: Option<i32>,
        deadline: Option<chrono::NaiveDate>,
    },
    CreateTimeEntry {
        entity_id: Id,
        title: String,
        start: chrono::DateTime<Utc>,
        end: chrono::DateTime<Utc>,
    },
    UpdateTimeEntry {
        entity_id: Id,
        title: String,
        range: Option<kejian_core::TimeRange>,
    },
}

#[derive(Default)]
struct BufferingSink {
    ops: Vec<PendingDirectiveOp>,
}

impl kejian_notes::directives::EntitySink for BufferingSink {
    fn create_task(
        &mut self,
        _anchor: &kejian_core::AnchorId,
        d: &kejian_core::NoteDirective,
    ) -> KejianResult<Id> {
        let entity_id = Uuid::new_v4();
        let done = matches!(d.kind, kejian_core::DirectiveKind::Task { done: true });
        self.ops.push(PendingDirectiveOp::CreateTask {
            entity_id,
            title: d.text.title.clone(),
            done,
            estimate: d.text.estimate_minutes,
            project_hint: d.text.project.clone(),
            date: d.text.date,
            deadline: d.text.deadline,
        });
        Ok(entity_id)
    }

    fn update_task(
        &mut self,
        _anchor: &kejian_core::AnchorId,
        entity_id: Id,
        d: &kejian_core::NoteDirective,
    ) -> KejianResult<()> {
        let done = matches!(d.kind, kejian_core::DirectiveKind::Task { done: true });
        self.ops.push(PendingDirectiveOp::UpdateTask {
            entity_id,
            title: d.text.title.clone(),
            done,
            estimate: d.text.estimate_minutes,
            deadline: d.text.deadline.or(d.text.date),
        });
        Ok(())
    }

    fn create_time_entry(
        &mut self,
        _anchor: &kejian_core::AnchorId,
        d: &kejian_core::NoteDirective,
    ) -> KejianResult<Id> {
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
        _anchor: &kejian_core::AnchorId,
        entity_id: Id,
        d: &kejian_core::NoteDirective,
    ) -> KejianResult<()> {
        self.ops.push(PendingDirectiveOp::UpdateTimeEntry {
            entity_id,
            title: d.text.title.clone(),
            range: d.text.time,
        });
        Ok(())
    }

    fn line_removed(&mut self, _anchor: &kejian_core::AnchorId, _entity_id: Id) -> KejianResult<()> {
        Ok(())
    }

    fn write_note_body(&mut self, _body: &str) -> KejianResult<()> {
        Ok(())
    }
}

/// 桌面端 D13“实体 → 笔记行”本地回写（使用 `ctx.tz` 本地墙钟格式化，保持跨端一致）。
async fn sync_entity_back_to_notes_local(
    backend: &KejianBackend,
    org_id: Id,
    user_id: Id,
    entity_type: &str,
    entity_id: Id,
    change: kejian_core::EntityLineChange,
    tz: chrono::FixedOffset,
) -> KejianResult<Vec<(Id, String)>> {
    let db = backend.db();
    let refs = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
        .filter(note_entity_refs::Column::EntityType.eq(entity_type))
        .filter(note_entity_refs::Column::EntityId.eq(entity_id))
        .filter(note_entity_refs::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut updated = Vec::new();
    for r in refs {
        let Some(note) = notes::Entity::find_by_id(r.note_id)
            .filter(notes::Column::OrganizationId.eq(org_id))
            .filter(notes::Column::DeletedAt.is_null())
            .one(db)
            .await?
        else {
            continue;
        };
        let update = kejian_core::EntityLineUpdate {
            anchor: kejian_core::AnchorId(r.anchor_id.clone()),
            entity_type: entity_type.to_string(),
            entity_id,
            change: change.clone(),
        };
        let next_body = kejian_notes::update_note_line_from_entity_tz(&note.body, &update, tz);
        if next_body != note.body {
            let next_ver = note.sync_version + 1;
            let now_naive = Utc::now().naive_utc();
            let note_id = note.id;
            let mut am: notes::ActiveModel = note.into();
            am = am.reset_all();
            am.body = Set(next_body.clone());
            am.body_plain = Set(kejian_notes::engine::plain_text(&next_body, ""));
            am.updated_at = Set(Some(now_naive));
            am.sync_seq = Set(0);
            am.sync_version = Set(next_ver);
            am.last_modified_by = Set(Some(user_id));
            am.last_device_id = Set(Some(backend.device_id().to_string()));
            am.update(db).await?;
            updated.push((note_id, next_body));
        }
    }
    Ok(updated)
}

async fn load_schedule_request(backend: &KejianBackend, org_id: Id) -> KejianResult<ScheduleRequest> {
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
    let member_user_ids: Vec<Id> = db_members.iter().map(|m| m.user_id).collect();
    let user_names_map: std::collections::HashMap<Id, String> = if member_user_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        users::Entity::find()
            .filter(users::Column::Id.is_in(member_user_ids))
            .all(backend.db())
            .await?
            .into_iter()
            .map(|u| (u.id, u.name))
            .collect()
    };
    for m in &db_members {
        req.members.push(MemberCapacity {
            member_id: m.id,
            name: user_names_map
                .get(&m.user_id)
                .cloned()
                .unwrap_or_else(|| "成员".into()),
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
            dep_type: parse_dep_type(&d.dep_type).unwrap_or(kejian_core::DepType::Fs),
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

    let leaves = kejian_core::entities::member_leaves::Entity::find()
        .filter(kejian_core::entities::member_leaves::Column::OrganizationId.eq(org_id))
        .filter(kejian_core::entities::member_leaves::Column::DeletedAt.is_null())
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

    let fixed = kejian_core::entities::fixed_events::Entity::find()
        .filter(kejian_core::entities::fixed_events::Column::OrganizationId.eq(org_id))
        .filter(kejian_core::entities::fixed_events::Column::DeletedAt.is_null())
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
) -> KejianResult<TimelineColorPrefs> {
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
    backend: &KejianBackend,
    org_id: Id,
    user_id: Id,
    prefs: &TimelineColorPrefs,
) -> KejianResult<()> {
    let value = serde_json::to_value(prefs)
        .map_err(|e| KejianError::BadRequest(format!("序列化时间块配色失败: {e}")))?;
    backend
        .repos()
        .upsert_setting(
            org_id,
            "synced",
            TIMELINE_COLOR_PREFS_KEY,
            value,
            Some(user_id),
            Some(backend.device_id()),
        )
        .await?;
    Ok(())
}

async fn resolve_project_for_cmd(
    backend: &KejianBackend,
    org_id: Id,
    user_id: Id,
    explicit_id: Option<Id>,
    name_hint: Option<&str>,
) -> KejianResult<Option<Id>> {
    if let Some(pid) = explicit_id {
        return Ok(Some(pid));
    }
    let Some(name) = name_hint.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let (proj, _) = backend
        .resolve_or_create_project(org_id, user_id, name)
        .await?;
    Ok(Some(proj.id))
}

async fn handle_quick_capture_cmd(
    st: &mut WorkerState,
    raw: String,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let ctx = local_parse_context();
    let parsed = short_syntax::parse_rich(&raw, &ctx);
    let trimmed_title = parsed.directive.title.trim();
    if trimmed_title.is_empty() && parsed.directive.time.is_none() {
        return Err(KejianError::BadRequest("快速录入内容不能为空".into()));
    }
    let project_id = resolve_project_for_cmd(
        backend,
        org_id,
        user_id,
        None,
        parsed.directive.project.as_deref(),
    )
    .await?;
    let mut created_note = false;
    if let Some(range) = parsed.directive.time {
        let stripped = short_syntax::strip_project_and_time_for_entry(&raw, &ctx);
        let desc = if stripped.trim().is_empty() {
            if trimmed_title.is_empty() {
                "快速记录工时".to_string()
            } else {
                trimmed_title.to_string()
            }
        } else {
            stripped
        };
        let local_date = range.start.with_timezone(&chrono::Local).date_naive();
        let dur_mins = ((range.end - range.start).num_minutes().max(5)) as i32;
        let linked_task_id = if !is_generic_timer_title(&desc) {
            let mut task_qpr = parsed.clone();
            task_qpr.directive.title = desc.clone();
            task_qpr.directive.time = None;
            task_qpr.scheduled_at = None;
            task_qpr.scheduled_time = None;
            task_qpr.directive.date = Some(local_date);
            if task_qpr.directive.estimate_minutes.is_none() {
                task_qpr.directive.estimate_minutes = Some(dur_mins.clamp(5, 1440));
            }
            let existing_tasks = tasks::Entity::find()
                .filter(tasks::Column::OrganizationId.eq(org_id))
                .filter(tasks::Column::DeletedAt.is_null())
                .all(backend.db())
                .await?;
            let existing_match = existing_tasks.into_iter().find(|t| {
                !matches!(t.status_enum(), TaskStatus::Done | TaskStatus::Dropped)
                    && t.name.trim().eq_ignore_ascii_case(desc.trim())
                    && (project_id.is_none() || t.project_id == project_id)
            });
            let tid = if let Some(m) = existing_match {
                let tid = m.id;
                if m.due_at.is_none() && m.scheduled_start.is_none() {
                    let next_ver = m.sync_version + 1;
                    let mut am: tasks::ActiveModel = m.into();
                    am = am.reset_all();
                    am.due_at = Set(local_day_end_utc(local_date, ctx.tz));
                    am.updated_at = Set(Some(Utc::now().naive_utc()));
                    am.sync_seq = Set(0);
                    am.sync_version = Set(next_ver);
                    am.last_modified_by = Set(Some(user_id));
                    am.last_device_id = Set(Some(backend.device_id().to_string()));
                    am.update(backend.db()).await?;
                }
                tid
            } else {
                let created = backend
                    .create_task_from_quick_capture(org_id, member_id, &task_qpr, project_id, ctx.tz)
                    .await?;
                if let Some(ref note_text) = parsed.note
                    && !note_text.trim().is_empty()
                {
                    let svc = NotesService::new(backend.db().clone());
                    let body =
                        kejian_notes::engine::markdown_to_docxml(note_text.trim(), &created.name);
                    let _ = svc
                        .create_note(NewNote {
                            organization_id: org_id,
                            author_id: user_id,
                            visibility: NoteVisibility::Private,
                            title: created.name.clone(),
                            format: NoteFormat::Docxml,
                            body,
                            project_id,
                            task_id: Some(created.id),
                            time_entry_id: None,
                            parent_note_id: None,
                            tags: parsed.directive.tags.clone(),
                            auto_extract_tasks: false,
                            device_id: Some(backend.device_id().to_string()),
                        })
                        .await?;
                    created_note = true;
                }
                created.id
            };
            Some(tid)
        } else {
            None
        };
        backend
            .create_time_entry(
                org_id,
                user_id,
                member_id,
                project_id,
                linked_task_id,
                &desc,
                false,
                vec![],
                range.start,
                Some(range.end),
            )
            .await?;
        bus.toast(
            ToastTone::Success,
            if linked_task_id.is_some() {
                format!("已创建任务并记录工时：{desc}")
            } else {
                format!("已记录工时：{desc}")
            },
        );
    } else {
        let created = backend
            .create_task_from_quick_capture(org_id, member_id, &parsed, project_id, ctx.tz)
            .await?;
        let has_note = if let Some(ref note_text) = parsed.note
            && !note_text.trim().is_empty()
        {
            let svc = NotesService::new(backend.db().clone());
            let body = kejian_notes::engine::markdown_to_docxml(note_text.trim(), &created.name);
            let _ = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility: NoteVisibility::Private,
                    title: created.name.clone(),
                    format: NoteFormat::Docxml,
                    body,
                    project_id,
                    task_id: Some(created.id),
                    time_entry_id: None,
                    parent_note_id: None,
                    tags: parsed.directive.tags.clone(),
                    auto_extract_tasks: false,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            true
        } else {
            false
        };
        created_note = has_note;
        bus.toast(
            ToastTone::Success,
            if has_note {
                format!("已创建任务：{}（含关联笔记）", created.name)
            } else {
                format!("已创建任务：{}", created.name)
            },
        );
    }
    reload_and_send_scoped(
        st,
        bus,
        if created_note {
            ReloadScope::Full
        } else {
            ReloadScope::NonNotes
        },
    )
    .await
}

async fn handle_create_task_quick_cmd(
    st: &mut WorkerState,
    input: crate::bus::QuickTaskInput,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let ctx = local_parse_context();
    let trimmed_title = input.title.trim();
    if trimmed_title.is_empty() && input.time_range.is_none() {
        return Err(KejianError::BadRequest("任务标题不能为空".into()));
    }
    let project_id = resolve_project_for_cmd(
        backend,
        org_id,
        user_id,
        input.project_id,
        input.project_name_hint.as_deref(),
    )
    .await?;
    let mut created_note = false;
    if let Some(range) = input.time_range {
        let desc = if trimmed_title.is_empty() {
            "快速记录工时"
        } else {
            trimmed_title
        };
        let local_date = range.start.with_timezone(&chrono::Local).date_naive();
        let dur_mins = ((range.end - range.start).num_minutes().max(5)) as i32;
        let linked_task_id = if !is_generic_timer_title(desc) {
            let prio = if input.add_to_top {
                Some(input.priority.unwrap_or(950).max(950))
            } else {
                input.priority
            };
            let existing_tasks = tasks::Entity::find()
                .filter(tasks::Column::OrganizationId.eq(org_id))
                .filter(tasks::Column::DeletedAt.is_null())
                .all(backend.db())
                .await?;
            let existing_match = existing_tasks.into_iter().find(|t| {
                !matches!(t.status_enum(), TaskStatus::Done | TaskStatus::Dropped)
                    && t.name.trim().eq_ignore_ascii_case(desc.trim())
                    && (project_id.is_none() || t.project_id == project_id)
            });
            let tid = if let Some(m) = existing_match {
                let tid = m.id;
                if m.due_at.is_none() && m.scheduled_start.is_none() {
                    let next_ver = m.sync_version + 1;
                    let mut am: tasks::ActiveModel = m.into();
                    am = am.reset_all();
                    am.due_at = Set(local_day_end_utc(local_date, ctx.tz));
                    am.updated_at = Set(Some(Utc::now().naive_utc()));
                    am.sync_seq = Set(0);
                    am.sync_version = Set(next_ver);
                    am.last_modified_by = Set(Some(user_id));
                    am.last_device_id = Set(Some(backend.device_id().to_string()));
                    am.update(backend.db()).await?;
                }
                tid
            } else {
                let qpr = kejian_core::short_syntax::QuickParseResult {
                    directive: kejian_core::NoteDirectiveText {
                        title: desc.to_string(),
                        project: input.project_name_hint.clone(),
                        tags: input.tags.clone(),
                        estimate_minutes: input.estimate_minutes.or(Some(dur_mins.clamp(5, 1440))),
                        date: Some(local_date),
                        deadline: input.deadline,
                        time: None,
                    },
                    scheduled_at: None,
                    scheduled_time: None,
                    is_now: false,
                    spent_minutes: input.spent_minutes,
                    priority: prio,
                    recurrence_rule: input.recurrence_rule.clone(),
                    nl_time_label: None,
                    note: input.note_body.clone(),
                    add_to_top: input.add_to_top,
                };
                let created = backend
                    .create_task_from_quick_capture(org_id, member_id, &qpr, project_id, ctx.tz)
                    .await?;
                if let Some(ref note_text) = input.note_body
                    && !note_text.trim().is_empty()
                {
                    let svc = NotesService::new(backend.db().clone());
                    let body =
                        kejian_notes::engine::markdown_to_docxml(note_text.trim(), &created.name);
                    let _ = svc
                        .create_note(NewNote {
                            organization_id: org_id,
                            author_id: user_id,
                            visibility: NoteVisibility::Private,
                            title: created.name.clone(),
                            format: NoteFormat::Docxml,
                            body,
                            project_id,
                            task_id: Some(created.id),
                            time_entry_id: None,
                            parent_note_id: None,
                            tags: input.tags.clone(),
                            auto_extract_tasks: false,
                            device_id: Some(backend.device_id().to_string()),
                        })
                        .await?;
                    created_note = true;
                }
                created.id
            };
            Some(tid)
        } else {
            None
        };
        backend
            .create_time_entry(
                org_id,
                user_id,
                member_id,
                project_id,
                linked_task_id,
                desc,
                false,
                vec![],
                range.start,
                Some(range.end),
            )
            .await?;
        bus.toast(
            ToastTone::Success,
            if linked_task_id.is_some() {
                format!("已创建任务并记录工时：{desc}")
            } else {
                format!("已记录工时：{desc}")
            },
        );
    } else {
        let prio = if input.add_to_top {
            Some(input.priority.unwrap_or(950).max(950))
        } else {
            input.priority
        };
        let qpr = kejian_core::short_syntax::QuickParseResult {
            directive: kejian_core::NoteDirectiveText {
                title: trimmed_title.to_string(),
                project: input.project_name_hint.clone(),
                tags: input.tags.clone(),
                estimate_minutes: input.estimate_minutes,
                date: input.scheduled_date,
                deadline: input.deadline,
                time: None,
            },
            scheduled_at: input.scheduled_at,
            scheduled_time: None,
            is_now: false,
            spent_minutes: input.spent_minutes,
            priority: prio,
            recurrence_rule: input.recurrence_rule.clone(),
            nl_time_label: None,
            note: input.note_body.clone(),
            add_to_top: input.add_to_top,
        };
        let created = backend
            .create_task_from_quick_capture(org_id, member_id, &qpr, project_id, ctx.tz)
            .await?;
        let has_note = if let Some(ref note_text) = input.note_body
            && !note_text.trim().is_empty()
        {
            let svc = NotesService::new(backend.db().clone());
            let body = kejian_notes::engine::markdown_to_docxml(note_text.trim(), &created.name);
            let _ = svc
                .create_note(NewNote {
                    organization_id: org_id,
                    author_id: user_id,
                    visibility: NoteVisibility::Private,
                    title: created.name.clone(),
                    format: NoteFormat::Docxml,
                    body,
                    project_id,
                    task_id: Some(created.id),
                    time_entry_id: None,
                    parent_note_id: None,
                    tags: input.tags.clone(),
                    auto_extract_tasks: false,
                    device_id: Some(backend.device_id().to_string()),
                })
                .await?;
            true
        } else {
            false
        };
        created_note = has_note;
        bus.toast(
            ToastTone::Success,
            if has_note {
                format!("已创建任务：{}（含关联笔记）", created.name)
            } else {
                format!("已创建任务：{}", created.name)
            },
        );
    }
    reload_and_send_scoped(
        st,
        bus,
        if created_note {
            ReloadScope::Full
        } else {
            ReloadScope::NonNotes
        },
    )
    .await
}

async fn handle_create_org_cmd(
    st: &mut WorkerState,
    name: String,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, _, user_id, _) = require_ctx(st)?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(KejianError::BadRequest("工作空间名称不能为空".into()));
    }
    if trimmed.chars().count() > 80 {
        return Err(KejianError::BadRequest("工作空间名称不能超过 80 个字符".into()));
    }
    let user = users::Entity::find_by_id(user_id)
        .one(backend.db())
        .await?
        .ok_or_else(|| KejianError::NotFound("当前用户不存在".into()))?;
    let sys_cur = crate::platform::default_currency_for_system();
    let org = backend
        .repos()
        .create_organization(
            trimmed,
            &user,
            false,
            Some(sys_cur),
            &kejian_core::repository::LocalizationDefaults::default(),
        )
        .await?;
    backend
        .repos()
        .switch_current_organization(&user, org.id)
        .await?;
    let member = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(org.id))
        .filter(members::Column::UserId.eq(user.id))
        .filter(members::Column::DeletedAt.is_null())
        .one(backend.db())
        .await?
        .ok_or_else(|| KejianError::Internal("创建工作空间后未找到所有者成员记录".into()))?;
    st.org_id = Some(org.id);
    st.user_id = Some(user.id);
    st.member_id = Some(member.id);
    st.active_note_id = None;
    st.cached_note_titles.clear();
    st.last_preview = None;
    bus.toast(
        ToastTone::Success,
        format!("已新建并切换至工作空间：{}", org.name),
    );
    reload_and_send(st, bus).await
}

async fn handle_org_currency_cmd(
    st: &mut WorkerState,
    currency: Option<String>,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, org_id, _, _) = require_ctx(st)?;
    let (code, customized, msg) = match currency {
        Some(c) => {
            let norm = c.trim().to_ascii_uppercase();
            let zh = kejian_core::permissions::currency_label_zh(&norm);
            (norm, true, format!("已将币种设为{zh}"))
        }
        None => {
            let sys_cur = crate::platform::default_currency_for_system().to_string();
            let zh = kejian_core::permissions::currency_label_zh(&sys_cur);
            (
                sys_cur,
                false,
                format!("已恢复跟随系统语言（当前：{zh}）"),
            )
        }
    };
    backend.set_org_currency(org_id, &code, customized).await?;
    bus.toast(ToastTone::Success, msg);
    reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await
}

async fn handle_create_api_token_cmd(
    st: &mut WorkerState,
    name: String,
    scopes: Vec<String>,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, _, user_id, _) = require_ctx(st)?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bus.toast(ToastTone::Warning, "请输入令牌名称");
        return Ok(());
    }
    const ALLOWED_SCOPES: &[&str] = &["read", "create", "update", "delete"];
    let valid_scopes: Vec<String> = if scopes.is_empty() {
        ALLOWED_SCOPES.iter().map(|s| (*s).to_string()).collect()
    } else {
        let mut deduped = Vec::new();
        for raw in scopes {
            let s = raw.trim().to_ascii_lowercase();
            if ALLOWED_SCOPES.contains(&s.as_str()) && !deduped.contains(&s) {
                deduped.push(s);
            }
        }
        if deduped.is_empty() {
            vec!["read".to_string()]
        } else {
            deduped
        }
    };
    let issued = kejian_core::oauth::Passport { db: backend.db() }
        .create_personal_access_token(user_id, trimmed, &valid_scopes)
        .await?;
    bus.send(AppMsg::ApiTokenIssued {
        name: trimmed.to_string(),
        access_token: issued.access_token,
        expires_at: issued.expires_at.format("%Y-%m-%d").to_string(),
    });
    bus.toast(
        ToastTone::Success,
        "已生成 API 令牌（明文仅展示一次，请立即复制保存）",
    );
    reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await
}

async fn handle_revoke_api_token_cmd(
    st: &mut WorkerState,
    token_id: String,
    bus: &UiBus,
) -> KejianResult<()> {
    let (backend, _, user_id, _) = require_ctx(st)?;
    let db = backend.db();
    let row = kejian_core::entities::oauth_access_tokens::Entity::find_by_id(token_id.clone())
        .one(db)
        .await?
        .ok_or_else(|| kejian_core::KejianError::NotFound("API 令牌不存在".into()))?;
    if row.user_id != Some(user_id) {
        return Err(kejian_core::KejianError::Forbidden("无权吊销他人的 API 令牌".into()));
    }
    kejian_core::oauth::Passport { db }
        .revoke_token(&token_id)
        .await?;
    bus.toast(ToastTone::Success, "已吊销 API 令牌");
    reload_and_send_scoped(st, bus, ReloadScope::NonNotes).await
}

async fn reload_and_send(st: &mut WorkerState, bus: &UiBus) -> KejianResult<()> {
    reload_and_send_scoped(st, bus, ReloadScope::Full).await
}

async fn reload_and_send_scoped(
    st: &mut WorkerState,
    bus: &UiBus,
    scope: ReloadScope,
) -> KejianResult<()> {
    let (backend, org_id, user_id, member_id) = require_ctx(st)?;
    let local_offset = *chrono::Local::now().offset();
    match backend
        .rollover_overnight_timers(org_id, member_id, local_offset, Utc::now())
        .await
    {
        Ok(rollover) => {
            if !rollover.rolled_over_titles.is_empty() {
                bus.toast(
                    ToastTone::Info,
                    format!(
                        "跨夜计时「{}」已在 00:00 自动切分并延续至今日",
                        rollover.rolled_over_titles.join("、")
                    ),
                );
            }
            if !rollover.capped_stale_titles.is_empty() {
                bus.toast(
                    ToastTone::Warning,
                    format!(
                        "已自动截断多日前未结束的计时「{}」",
                        rollover.capped_stale_titles.join("、")
                    ),
                );
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, org_id = %org_id, member_id = %member_id, "rollover_overnight_timers failed in worker reload");
        }
    }
    let db = backend.db();
    let timeline_color_prefs = load_timeline_color_prefs(db, org_id).await?;

    let all_users = users::Entity::find()
        .filter(users::Column::IsPlaceholder.eq(false))
        .all(db)
        .await?;
    let mut seen_org_ids = std::collections::HashSet::new();
    let mut raw_orgs = Vec::new();
    for u in &all_users {
        for (_, o) in backend.repos().memberships_of_user(u.id).await? {
            if seen_org_ids.insert(o.id) {
                raw_orgs.push(o);
            }
        }
    }
    let org_ids: Vec<Id> = raw_orgs.iter().map(|o| o.id).collect();
    let currency_custom_map: std::collections::HashMap<Id, bool> = if org_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        kejian_core::entities::settings::Entity::find()
            .filter(kejian_core::entities::settings::Column::OrganizationId.is_in(org_ids))
            .filter(kejian_core::entities::settings::Column::Scope.eq("local"))
            .filter(
                kejian_core::entities::settings::Column::Key
                    .eq(kejian_core::backend::KejianBackend::ORG_CURRENCY_CUSTOMIZED_KEY),
            )
            .filter(kejian_core::entities::settings::Column::DeletedAt.is_null())
            .all(db)
            .await?
            .into_iter()
            .filter_map(|s| {
                s.organization_id
                    .map(|oid| (oid, s.value_json.as_bool().unwrap_or(false)))
            })
            .collect()
    };
    let mut org_entries: Vec<((bool, Option<NaiveDateTime>, String, Id), OrgVm)> = raw_orgs
        .into_iter()
        .map(|o| {
            let currency_customized = currency_custom_map.get(&o.id).copied().unwrap_or(false);
            let sort_key = (!o.personal_team, o.created_at, o.name.clone(), o.id);
            (
                sort_key,
                OrgVm {
                    id: o.id,
                    name: o.name,
                    currency: o.currency,
                    currency_customized,
                    allow_multiple_running_timers: o.allow_multiple_running_timers,
                    allow_overlapping_entries: o.allow_overlapping_entries,
                    default_daily_capacity_minutes: o.default_daily_capacity_minutes,
                    workday_start: o.workday_start,
                    workday_end: o.workday_end,
                },
            )
        })
        .collect();
    org_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let orgs: Vec<OrgVm> = org_entries.into_iter().map(|(_, vm)| vm).collect();
    let active_org = orgs.iter().find(|o| o.id == org_id);
    let daily_cap = active_org
        .map(|o| o.default_daily_capacity_minutes)
        .unwrap_or(480);

    let user_name = all_users
        .iter()
        .find(|u| u.id == user_id)
        .map(|u| u.name.clone())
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
    let mut task_created_at: BTreeMap<Id, Option<NaiveDateTime>> = BTreeMap::new();
    let local_today = chrono::Local::now().date_naive();
    let mut task_vms = Vec::with_capacity(db_tasks.len());
    let mut today_est = 0i32;

    for t in &db_tasks {
        task_names.insert(t.id, t.name.clone());
        task_created_at.insert(t.id, t.created_at);
        if let Some(pid) = t.project_id {
            *task_counts.entry(pid).or_default() += 1;
        }
        let status = t.status_enum();
        let overdue = t.due_at.is_some_and(|d| {
            d.with_timezone(&chrono::Local).date_naive() < local_today && status != TaskStatus::Done
        });
        let is_today = t
            .due_at
            .is_some_and(|d| d.with_timezone(&chrono::Local).date_naive() == local_today)
            || t.scheduled_start
                .is_some_and(|d| d.with_timezone(&chrono::Local).date_naive() == local_today)
            || overdue;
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
            due_label: t
                .due_at
                .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()),
            scheduled_label: match (t.scheduled_start, t.scheduled_end) {
                (Some(s), Some(e)) => Some(format!(
                    "{}–{}",
                    s.with_timezone(&chrono::Local).format("%m/%d %H:%M"),
                    e.with_timezone(&chrono::Local).format("%H:%M")
                )),
                _ => None,
            },
            schedule_pinned: t.schedule_pinned,
            overdue,
            today: is_today,
            tags: vec![],
            deps: vec![],
            linked_notes: vec![],
            recurrence_label: kejian_core::recurrence::format_recurrence_label(
                t.recurrence_rule.as_deref(),
            ),
            recurrence_rule: t.recurrence_rule.clone(),
            difficulty: t.difficulty.clone(),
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
    let member_user_ids: Vec<Id> = db_members.iter().map(|m| m.user_id).collect();
    let member_users_map: std::collections::HashMap<Id, (String, String)> =
        if member_user_ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            users::Entity::find()
                .filter(users::Column::Id.is_in(member_user_ids))
                .all(db)
                .await?
                .into_iter()
                .map(|u| (u.id, (u.name, u.email)))
                .collect()
        };
    let mut member_vms = Vec::with_capacity(db_members.len());
    let mut member_names: BTreeMap<Id, String> = BTreeMap::new();
    for m in &db_members {
        let (name, email) = member_users_map
            .get(&m.user_id)
            .cloned()
            .unwrap_or_else(|| ("成员".into(), "".into()));
        member_names.insert(m.id, name.clone());
        member_vms.push(MemberVm {
            id: m.id,
            name,
            email,
            role: m.role.clone().unwrap_or_else(|| "employee".into()),
            rate_cents: m.billable_rate,
        });
    }

    let now_utc = Utc::now();
    let now_naive = now_utc.naive_utc();
    let local_offset = *chrono::Local::now().offset();
    let today_local = chrono::Local::now().date_naive();
    let win_start = today_local - chrono::Duration::days(60);
    let win_end = today_local + chrono::Duration::days(14);
    let db_entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org_id))
        .filter(time_entries::Column::DeletedAt.is_null())
        .order_by_desc(time_entries::Column::Start)
        .order_by_asc(time_entries::Column::Id)
        .all(db)
        .await?;
    let mut running_timers = Vec::new();
    let mut today_raw_intervals = Vec::new();
    let mut today_cum = 0i64;
    let mut timeline_blocks = Vec::new();
    let mut blocks_by_date: BTreeMap<
        chrono::NaiveDate,
        Vec<(Id, NaiveDateTime, NaiveDateTime, bool)>,
    > = BTreeMap::new();
    let mut report_map: BTreeMap<String, (i64, Vec<(NaiveDateTime, NaiveDateTime)>, i64, usize)> =
        BTreeMap::new();

    use chrono::{Datelike, Timelike};
    let to_local = |dt: NaiveDateTime| {
        chrono::DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).with_timezone(&chrono::Local)
    };
    let split_report_by_day = matches!(
        st.report_group_by.as_str(),
        "day" | "week" | "month" | "year"
    );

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
        let total_secs = (en - s).num_seconds().max(0);
        let day_slices =
            kejian_core::aggregation::split_interval_by_fixed_offset(s, en, local_offset);

        if split_report_by_day && !day_slices.is_empty() {
            for &(d_slice, ss, se) in &day_slices {
                let slice_secs = (se - ss).num_seconds().max(0);
                let slice_cost = (slice_secs as f64 * e.billable_rate.unwrap_or(0) as f64
                    / 3600.0)
                    .round() as i64;
                let bucket_key = match st.report_group_by.as_str() {
                    "day" => d_slice.format("%Y-%m-%d").to_string(),
                    "week" => d_slice.format("%G-W%V").to_string(),
                    "month" => d_slice.format("%Y-%m").to_string(),
                    _ => d_slice.format("%Y").to_string(),
                };
                let bucket = report_map.entry(bucket_key).or_default();
                bucket.0 += slice_secs;
                bucket.1.push((ss, se));
                bucket.2 += slice_cost;
                bucket.3 += 1;
            }
        } else {
            let cost =
                (total_secs as f64 * e.billable_rate.unwrap_or(0) as f64 / 3600.0).round() as i64;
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
            bucket.0 += total_secs;
            bucket.1.push((s, en));
            bucket.2 += cost;
            bucket.3 += 1;
        }

        let s_loc = to_local(s);
        if e.end_.is_none() && e.member_id == member_id {
            running_timers.push(RunningTimerVm {
                id: e.id,
                title: e.description.clone(),
                project: pname.clone(),
                elapsed_secs: total_secs,
                started_at: chrono::DateTime::<Utc>::from_naive_utc_and_offset(s, Utc),
                started_hhmm: s_loc.format("%H:%M").to_string(),
                color: resolved_color,
            });
        }
        if day_slices.is_empty() {
            let d_loc = s_loc.date_naive();
            if d_loc == today_local {
                today_cum += total_secs;
                today_raw_intervals.push((s, en));
            }
            if d_loc >= win_start && d_loc <= win_end {
                blocks_by_date
                    .entry(d_loc)
                    .or_default()
                    .push((e.id, s, en, e.end_.is_none()));
            }
        } else {
            let last_idx = day_slices.len() - 1;
            for (idx, &(d_slice, ss, se)) in day_slices.iter().enumerate() {
                let slice_secs = (se - ss).num_seconds().max(0);
                if d_slice == today_local {
                    today_cum += slice_secs;
                    today_raw_intervals.push((ss, se));
                }
                if d_slice >= win_start && d_slice <= win_end {
                    let slice_running = e.end_.is_none() && idx == last_idx;
                    blocks_by_date
                        .entry(d_slice)
                        .or_default()
                        .push((e.id, ss, se, slice_running));
                }
            }
        }
    }

    let entry_by_id: std::collections::HashMap<Id, &time_entries::Model> =
        db_entries.iter().map(|e| (e.id, e)).collect();
    for (date, intervals) in blocks_by_date {
        let lane_input: Vec<(usize, NaiveDateTime, NaiveDateTime)> = intervals
            .iter()
            .enumerate()
            .map(|(i, &(_, ss, se, _))| (i, ss, se))
            .collect();
        let lane_map = assign_lanes(&lane_input);
        let max_lanes = lane_map.values().copied().max().map(|m| m + 1).unwrap_or(1);
        for (i, (id, s, en, slice_running)) in intervals.into_iter().enumerate() {
            if let Some(entry) = entry_by_id.get(&id).copied() {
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
                    lane: lane_map.get(&i).copied().unwrap_or(0),
                    lane_count: max_lanes,
                    color: resolved_color,
                    color_override: entry_override,
                    running: slice_running,
                    pinned: false,
                });
            }
        }
    }
    let today_wall = kejian_core::aggregation::wall_clock_seconds(&today_raw_intervals);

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
    let db_fixed = kejian_core::entities::fixed_events::Entity::find()
        .filter(kejian_core::entities::fixed_events::Column::OrganizationId.eq(org_id))
        .filter(kejian_core::entities::fixed_events::Column::DeletedAt.is_null())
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

    // 统一对 Actual / Planned / Fixed 全部时间块按重叠连通簇确定性分配泳道
    crate::timeline_canvas::assign_day_lanes_all_kinds(&mut timeline_blocks);

    let report_rows: Vec<ReportRowVm> = report_map
        .into_iter()
        .map(|(key, (cum, ivs, cost, entries))| ReportRowVm {
            key,
            cumulative_secs: cum,
            wall_clock_secs: kejian_core::aggregation::wall_clock_seconds(&ivs),
            cost_cents: cost,
            entries,
        })
        .collect();

    let (note_vms, notes_unchanged, refreshed_note_titles) = if scope == ReloadScope::Full {
        let svc = NotesService::new(db.clone());
        let db_notes = svc.list_note_headers(org_id, user_id, false).await?;
        let preload_id = st
            .active_note_id
            .filter(|id| db_notes.iter().any(|h| h.id == *id && h.format != "folder"))
            .or_else(|| db_notes.iter().find(|h| h.format != "folder").map(|h| h.id));
        let preloaded = if let Some(pid) = preload_id {
            match svc.get_note(org_id, pid).await {
                Ok(note) => {
                    let revs: Vec<NoteRevisionVm> = svc
                        .list_revisions(org_id, pid)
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
                    Some((note.id, note.body, revs))
                }
                Err(_) => None,
            }
        } else {
            None
        };

        let mut titles = std::collections::HashMap::with_capacity(db_notes.len());
        let mut vms = Vec::with_capacity(db_notes.len());
        for n in db_notes {
            let is_folder = n.format == "folder";
            if !is_folder {
                titles.insert(n.id, (n.title.clone(), n.task_id));
            }
            let (body, body_loaded, revs) = if is_folder {
                (String::new(), true, Vec::new())
            } else if let Some((pid, ref pbody, ref prevs)) = preloaded
                && pid == n.id
            {
                (pbody.clone(), true, prevs.clone())
            } else {
                (String::new(), false, Vec::new())
            };
            let n_format = n.format_enum();
            let pname = n
                .project_id
                .and_then(|pid| proj_names.get(&pid).map(|x| x.0.clone()));
            vms.push(NoteVm {
                id: n.id,
                title: n.title,
                visibility: n.visibility,
                body,
                body_loaded,
                project_id: n.project_id,
                project_name: pname,
                task_id: n.task_id,
                parent_note_id: n.parent_note_id,
                format: n_format,
                is_folder,
                pinned: n.pinned,
                archived: n.archived,
                auto_extract_tasks: n.auto_extract_tasks,
                tags: serde_json::from_value(n.tags).unwrap_or_default(),
                updated_label: n
                    .updated_at
                    .map(|d| d.format("%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "刚刚".into()),
                outline: Vec::new(),
                backlinks: Vec::new(),
                revisions: std::sync::Arc::new(revs),
            });
        }
        (vms, false, Some(titles))
    } else {
        (Vec::new(), true, None)
    };

    // 关联笔记标题回填至 TaskVm（合并 notes.task_id 与 D13 note_entity_refs），并按优先级降序 + 创建时间降序排列。
    let active_task_refs = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
        .filter(note_entity_refs::Column::EntityType.eq("task"))
        .filter(note_entity_refs::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut linked_by_task: BTreeMap<Id, Vec<String>> = BTreeMap::new();
    let title_map = refreshed_note_titles
        .as_ref()
        .unwrap_or(&st.cached_note_titles);
    for (ntitle, task_id_opt) in title_map.values() {
        if let Some(tid) = task_id_opt {
            let entry = linked_by_task.entry(*tid).or_default();
            if !entry.contains(ntitle) {
                entry.push(ntitle.clone());
            }
        }
    }
    for r in active_task_refs {
        if let Some((ntitle, _)) = title_map.get(&r.note_id) {
            let entry = linked_by_task.entry(r.entity_id).or_default();
            if !entry.contains(ntitle) {
                entry.push(ntitle.clone());
            }
        }
    }
    for tv in &mut task_vms {
        if let Some(titles) = linked_by_task.remove(&tv.id) {
            tv.linked_notes = titles;
        }
    }
    task_vms.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| task_created_at.get(&b.id).cmp(&task_created_at.get(&a.id)))
    });

    // 复用已加载的 db_tasks / member_names / db_members 构建 ScheduleVm（避免重复查询 organizations/members/users/tasks/fixed_events）
    let sched_deps = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org_id))
        .filter(task_dependencies::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut sched_dep_map: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for d in sched_deps {
        sched_dep_map
            .entry(d.successor_id)
            .or_default()
            .push(d.predecessor_id);
    }
    let sched_from = Utc::now().date_naive();
    let task_title_map: BTreeMap<Id, &str> =
        db_tasks.iter().map(|t| (t.id, t.name.as_str())).collect();
    let bars: Vec<GanttBarVm> = db_tasks
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let est = t.estimate_minutes.unwrap_or(60);
            let spent = (t.spent_time / 60) as i32;
            let rem = (est - spent).max(0);
            let dur = (rem.max(30) as f32 / 480.0).max(0.4);
            let prev_start = st
                .last_preview
                .as_ref()
                .and_then(|p| p.changes.iter().find(|c| c.task_id == t.id))
                .and_then(|c| c.new_start)
                .map(|dt| (dt.date() - sched_from).num_days().max(0) as f32);
            let progress_pct = if est <= 0 {
                0
            } else {
                ((spent as f64 / est as f64) * 100.0).round().clamp(0.0, 100.0) as u8
            };
            GanttBarVm {
                task_id: t.id,
                title: t.name.clone(),
                assignee: t
                    .assignee_id
                    .and_then(|aid| member_names.get(&aid).cloned())
                    .unwrap_or_else(|| "未指派".into()),
                start_day: (idx as f32 * 0.6).min(8.0),
                duration_days: dur,
                preview_start_day: prev_start,
                critical: st
                    .last_preview
                    .as_ref()
                    .is_some_and(|p| p.critical_path.contains(&t.id)),
                pinned: t.schedule_pinned,
                progress_pct,
                deps: sched_dep_map.remove(&t.id).unwrap_or_default(),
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
                    let title = task_title_map
                        .get(&c.task_id)
                        .map(|s| (*s).to_string())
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
                    let t = task_title_map
                        .get(id)
                        .map(|s| (*s).to_string())
                        .unwrap_or_else(|| id.simple().to_string());
                    (t, why.clone())
                })
                .collect()
        })
        .unwrap_or_default();
    let member_loads = db_members
        .iter()
        .map(|m| {
            (
                member_names
                    .get(&m.id)
                    .cloned()
                    .unwrap_or_else(|| "成员".into()),
                0,
                daily_cap,
            )
        })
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

    let local_inv = kejian_sync::compute_sync_inventory(db, org_id, Some(user_id), true)
        .await
        .unwrap_or_default();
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
            local_total: local_inv.total,
            local_synced: local_inv.synced,
            local_pending: local_inv.pending_push,
            local_notes: local_inv.notes,
            local_tasks: local_inv.tasks,
            local_projects: local_inv.projects,
            local_time_entries: local_inv.time_entries,
            local_other: local_inv.other,
        },
        None => SyncStatusVm {
            connected: false,
            remote_url: String::new(),
            device_id: backend.device_id().to_string(),
            last_sync_at: "纯单机模式".into(),
            last_pulled_seq: 0,
            last_pushed_seq: 0,
            last_error: None,
            local_total: local_inv.total,
            local_synced: local_inv.synced,
            local_pending: local_inv.pending_push,
            local_notes: local_inv.notes,
            local_tasks: local_inv.tasks,
            local_projects: local_inv.projects,
            local_time_entries: local_inv.time_entries,
            local_other: local_inv.other,
        },
    };

    let db_providers = ai_providers::Entity::find()
        .filter(ai_providers::Column::DeletedAt.is_null())
        .filter(
            sea_orm::Condition::any()
                .add(ai_providers::Column::OrganizationId.is_null())
                .add(ai_providers::Column::OrganizationId.eq(org_id)),
        )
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
    let tool_allows: Vec<ToolAllowVm> = kejian_ai::ToolRegistry::with_default_tools()
        .specs()
        .into_iter()
        .filter(|spec| spec.risk != RiskLevel::Read)
        .map(|spec| {
            let allowed = spec.risk == RiskLevel::WriteLow
                && saved_allows.iter().any(|n| n == &spec.name);
            let (_, zh_desc) = crate::theme::tool_label_zh(&spec.name);
            ToolAllowVm {
                name: spec.name.to_string(),
                description: zh_desc.to_string(),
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

    let db_pending = kejian_core::entities::ai_pending_actions::Entity::find()
        .filter(kejian_core::entities::ai_pending_actions::Column::OrganizationId.eq(org_id))
        .filter(kejian_core::entities::ai_pending_actions::Column::Status.eq("pending"))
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

    let api_tokens: Vec<crate::state::ApiTokenVm> = kejian_core::oauth::Passport { db }
        .list_api_tokens(user_id)
        .await?
        .into_iter()
        .map(|t| {
            let scopes = t
                .scopes
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| vec!["read".into()]);
            crate::state::ApiTokenVm {
                id: t.id,
                name: t
                    .name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "未命名令牌".into()),
                hint: t.token_hint.unwrap_or_else(|| "••••".into()),
                scopes,
                created_at: t
                    .created_at
                    .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "-".into()),
                expires_at: t
                    .expires_at
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| "长期有效".into()),
            }
        })
        .collect();

    let (gamification_vm, habit_vms, reward_vms) =
        Box::pin(load_gamification_vms(backend, org_id, user_id)).await?;

    // 构建近 53 周 GitHub 风格活动热力图（额外多拉 7 天缓冲覆盖周一回退对齐；绝不读取笔记正文）
    let heatmap_start_date = today_local - chrono::Duration::days(53 * 7 + 7);
    let heatmap_start_utc =
        heatmap_start_date.and_hms_opt(0, 0, 0).expect("00:00 valid") - local_offset;
    let time_ivs_for_hm: Vec<(NaiveDateTime, NaiveDateTime)> = db_entries
        .iter()
        .map(|e| {
            kejian_core::aggregation::heatmap_entry_interval(
                e.start, e.end_, now_naive, local_offset,
            )
        })
        .collect();
    let note_ts_rows: Vec<(Id, Option<NaiveDateTime>, Option<NaiveDateTime>)> = {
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
                    .add(notes::Column::CreatedAt.gte(heatmap_start_utc))
                    .add(notes::Column::UpdatedAt.gte(heatmap_start_utc)),
            )
            .into_tuple()
            .all(db)
            .await
            .unwrap_or_default()
    };
    let rev_ts_rows: Vec<(Id, Option<NaiveDateTime>)> = {
        use sea_orm::QuerySelect;
        kejian_core::entities::note_revisions::Entity::find()
            .select_only()
            .column(kejian_core::entities::note_revisions::Column::NoteId)
            .column(kejian_core::entities::note_revisions::Column::CreatedAt)
            .filter(kejian_core::entities::note_revisions::Column::OrganizationId.eq(org_id))
            .filter(kejian_core::entities::note_revisions::Column::DeletedAt.is_null())
            .filter(kejian_core::entities::note_revisions::Column::CreatedAt.gte(heatmap_start_utc))
            .into_tuple()
            .all(db)
            .await
            .unwrap_or_default()
    };
    let mut note_events_hm: Vec<(chrono::NaiveDate, Id)> =
        Vec::with_capacity(note_ts_rows.len() * 2 + rev_ts_rows.len());
    for (nid, ca, ua) in note_ts_rows {
        if let Some(d) = ca {
            note_events_hm.push(((d + local_offset).date(), nid));
        }
        if let Some(d) = ua {
            note_events_hm.push(((d + local_offset).date(), nid));
        }
    }
    for (nid, ca) in rev_ts_rows {
        if let Some(d) = ca {
            note_events_hm.push(((d + local_offset).date(), nid));
        }
    }
    let task_done_dates_hm: Vec<chrono::NaiveDate> = db_tasks
        .iter()
        .filter(|t| t.status_enum() == TaskStatus::Done)
        .filter_map(|t| {
            t.done_at
                .map(|d| (d + local_offset).date())
                .or_else(|| t.created_at.map(|d| (d + local_offset).date()))
        })
        .collect();
    let activity_heatmap = kejian_core::aggregation::build_activity_heatmap(
        today_local,
        53,
        &time_ivs_for_hm,
        &note_events_hm,
        &task_done_dates_hm,
        local_offset,
    );

    if let Some(titles) = refreshed_note_titles {
        st.cached_note_titles = titles;
    }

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
        notes_unchanged,
        schedule: ScheduleVm {
            horizon_days: 14,
            bars,
            diagnostics,
            preview_changes,
            unscheduled,
            member_loads,
        },
        report_rows,
        report_group_by: st.report_group_by.clone(),
        activity_heatmap,
        ai_messages,
        ai_pending,
        providers,
        tool_allows,
        conflicts: conflict_vms,
        sync_status,
        members: member_vms,
        api_tokens,
        today_cumulative_secs: today_cum,
        today_wall_clock_secs: today_wall,
        today_estimate_mins: today_est,
        daily_capacity_mins: daily_cap,
        note_ref_counts: BTreeMap::new(),
        gamification: gamification_vm,
        habits: habit_vms,
        rewards: reward_vms,
    })));
    Ok(())
}

async fn handle_gamification_cmd(
    st: &mut WorkerState,
    cmd: WorkerCmd,
    bus: &UiBus,
) -> KejianResult<()> {
    match cmd {
        WorkerCmd::CreateTaskExtended {
            title,
            project_id,
            estimate_minutes,
            recurrence_rule,
            difficulty,
        } => {
            let (backend, org_id, _, member_id) = require_ctx(st)?;
            let _ = backend
                .create_task_with_gamification(
                    org_id,
                    &title,
                    project_id,
                    estimate_minutes.map(|m| i64::from(m) * 60),
                    estimate_minutes,
                    TaskStatus::Todo,
                    500,
                    Some(member_id),
                    None,
                    recurrence_rule.as_deref(),
                    difficulty.as_deref(),
                )
                .await?;
            bus.toast(ToastTone::Success, format!("已添加任务：{title}"));
        }
        WorkerCmd::UpdateTaskMeta {
            task_id,
            recurrence_rule,
            difficulty,
        } => {
            let (backend, org_id, _, _) = require_ctx(st)?;
            backend
                .update_task_recurrence_and_difficulty(
                    org_id,
                    task_id,
                    recurrence_rule.as_ref().map(|o| o.as_deref()),
                    difficulty.as_deref(),
                )
                .await?;
            bus.toast(ToastTone::Info, "任务重复规则/难度已更新");
        }
        WorkerCmd::CreateHabit {
            title,
            kind,
            cadence_rule,
            difficulty,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            backend
                .create_habit(
                    org_id,
                    user_id,
                    None,
                    &title,
                    Some(&kind),
                    Some(&cadence_rule),
                    Some(&difficulty),
                    None,
                    None,
                )
                .await?;
            bus.toast(ToastTone::Success, format!("已新增功课：{title}"));
        }
        WorkerCmd::CheckinHabit { habit_id, direction } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let out = backend
                .checkin_habit(org_id, user_id, habit_id, &direction, None, None)
                .await?;
            let msg = match direction.as_str() {
                "pos" => {
                    let mut s = format!(
                        "功课达成：{} · +{} 修为 / +{} 青蚨",
                        out.habit.title, out.log.delta_xp, out.log.delta_coins
                    );
                    if out.leveled_up > 0 {
                        let rk = kejian_core::gamification::rank_for_level(out.profile.level);
                        s.push_str(&format!(" · 晋升 {} 级·{}！", out.profile.level, rk.title));
                    }
                    s
                }
                "neg" => format!("已记录失守：{}（心力 {}）", out.habit.title, out.log.delta_hp),
                _ => format!("今日跳过功课：{}", out.habit.title),
            };
            bus.toast(
                if direction == "pos" {
                    ToastTone::Success
                } else {
                    ToastTone::Info
                },
                msg,
            );
        }
        WorkerCmd::DeleteHabit(habit_id) => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            backend.delete_habit(org_id, user_id, habit_id).await?;
            bus.toast(ToastTone::Info, "已移除功课");
        }
        WorkerCmd::CreateReward {
            title,
            description,
            cost_coins,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            backend
                .create_reward(
                    org_id,
                    user_id,
                    &title,
                    Some(&description),
                    cost_coins,
                    None,
                )
                .await?;
            bus.toast(ToastTone::Success, format!("已上架雅赏：{title}"));
        }
        WorkerCmd::RedeemReward(reward_id) => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let (rw, prof) = backend.redeem_reward(org_id, user_id, reward_id).await?;
            bus.toast(
                ToastTone::Success,
                format!("已兑换「{}」，剩余青蚨 {} 枚", rw.title, prof.coins),
            );
        }
        WorkerCmd::DeleteReward(reward_id) => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            backend.delete_reward(org_id, user_id, reward_id).await?;
            bus.toast(ToastTone::Info, "已移除雅赏");
        }
        WorkerCmd::UpdateGamificationSettings {
            enabled,
            forgiving_mode,
        } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            backend
                .update_gamification_settings(org_id, user_id, enabled, forgiving_mode)
                .await?;
            bus.toast(ToastTone::Info, "已更新国风激励设置");
        }
        WorkerCmd::ApplyGamifiedPlan { project_id, plan } => {
            let (backend, org_id, user_id, _) = require_ctx(st)?;
            let applied = backend
                .apply_gamified_plan(org_id, user_id, project_id, &plan)
                .await?;
            bus.toast(
                ToastTone::Success,
                format!(
                    "已落库方案：{} 任务 · {} 功课 · {} 雅赏",
                    applied.tasks_created, applied.habits_created, applied.rewards_created
                ),
            );
        }
        _ => return Ok(()),
    }
    Box::pin(reload_and_send_scoped(st, bus, ReloadScope::NonNotes)).await
}

async fn load_gamification_vms(
    backend: &KejianBackend,
    org_id: Id,
    user_id: Id,
) -> KejianResult<(
    crate::state::GamificationProfileVm,
    Vec<crate::state::HabitVm>,
    Vec<crate::state::RewardVm>,
)> {
    let today_local = chrono::Local::now().date_naive();
    let _ = backend
        .settle_missed_habits_if_needed(org_id, user_id, today_local)
        .await;
    let gam_prof_db = backend
        .get_or_create_gamification_profile(org_id, user_id)
        .await?;
    let db_habits = backend.list_habits(org_id, user_id, false).await?;
    let db_all_habits = backend.list_habits(org_id, user_id, true).await?;
    let since_7 = (today_local - chrono::Duration::days(6))
        .format("%Y-%m-%d")
        .to_string();
    let db_habit_logs = backend
        .list_habit_logs_since(org_id, user_id, &since_7)
        .await?;
    let db_rewards = backend.list_rewards(org_id, user_id, false).await?;
    let db_all_rewards = backend.list_rewards(org_id, user_id, true).await?;

    let today_str = today_local.format("%Y-%m-%d").to_string();
    let habit_vms: Vec<crate::state::HabitVm> = db_habits
        .into_iter()
        .map(|h| {
            let mut dots = [0u8; 7];
            for (offset, slot) in dots.iter_mut().enumerate() {
                let d_str = (today_local - chrono::Duration::days((6 - offset) as i64))
                    .format("%Y-%m-%d")
                    .to_string();
                let mut code = 0u8;
                for l in db_habit_logs.iter().filter(|l| l.habit_id == h.id && l.log_date == d_str) {
                    if l.direction == "pos" {
                        code = 1;
                        break;
                    } else if l.direction == "neg" {
                        code = 2;
                    } else if l.direction == "skip" && code == 0 {
                        code = 3;
                    }
                }
                *slot = code;
            }
            let due_today = h.kind != "negative"
                && (h.cadence_rule == "free"
                    || kejian_core::recurrence::RecurrenceRule::parse(&h.cadence_rule)
                        .map(|r| r.is_due_on(today_local))
                        .unwrap_or(true));
            let done_today = db_habit_logs.iter().any(|l| {
                l.habit_id == h.id
                    && l.log_date == today_str
                    && matches!(l.direction.as_str(), "pos" | "skip")
            });
            let cadence_label = if h.cadence_rule == "free" {
                "随时".into()
            } else {
                kejian_core::recurrence::format_recurrence_label(Some(&h.cadence_rule))
                    .unwrap_or_else(|| "每日".into())
            };
            crate::state::HabitVm {
                id: h.id,
                title: h.title,
                kind: h.kind,
                cadence_rule: h.cadence_rule,
                cadence_label,
                difficulty: h.difficulty,
                target_time: h.target_time,
                streak: h.streak,
                best_streak: h.best_streak,
                positive_count: h.positive_count,
                negative_count: h.negative_count,
                due_today,
                done_today,
                week_dots: dots,
            }
        })
        .collect();

    let reward_vms: Vec<crate::state::RewardVm> = db_rewards
        .into_iter()
        .map(|r| crate::state::RewardVm {
            id: r.id,
            title: r.title,
            description: r.description.unwrap_or_default(),
            cost_coins: r.cost_coins,
            redeemed_count: r.redeemed_count,
        })
        .collect();

    let best_streak = db_all_habits.iter().map(|h| h.best_streak).max().unwrap_or(0);
    let total_pos = db_all_habits.iter().map(|h| h.positive_count).sum();
    let total_redeemed = db_all_rewards.iter().map(|r| r.redeemed_count).sum();
    let rank = kejian_core::gamification::rank_for_level(gam_prof_db.level);
    let seals = kejian_core::gamification::evaluate_seals(
        gam_prof_db.level,
        best_streak,
        gam_prof_db.total_focus_xp_minutes,
        total_redeemed,
        total_pos,
    )
    .into_iter()
    .map(|s| crate::state::SealBadgeVm {
        code: s.code.into(),
        name: s.name.into(),
        glyph: s.glyph.into(),
        condition: s.condition.into(),
        unlocked: s.unlocked,
    })
    .collect();
    let gamification_vm = crate::state::GamificationProfileVm {
        enabled: gam_prof_db.enabled,
        forgiving_mode: gam_prof_db.forgiving_mode,
        level: gam_prof_db.level,
        rank_title: rank.title.into(),
        rank_motto: rank.motto.into(),
        rank_color: rank.color_hex,
        xp: gam_prof_db.xp,
        xp_next: kejian_core::gamification::xp_for_next_level(gam_prof_db.level),
        hp: gam_prof_db.hp,
        max_hp: gam_prof_db.max_hp,
        coins: gam_prof_db.coins,
        total_focus_xp_minutes: gam_prof_db.total_focus_xp_minutes,
        streak_freeze_count: gam_prof_db.streak_freeze_count,
        seals,
    };
    Ok((gamification_vm, habit_vms, reward_vms))
}

#[cfg(test)]
mod catch_unwind_tests {
    use super::{CatchUnwindFuture, panic_payload_message};

    #[tokio::test]
    async fn catch_unwind_future_recovers_from_async_panic() {
        let res = CatchUnwindFuture(Box::pin(async {
            panic!("boom-from-worker");
        }))
        .await;
        let payload = res.expect_err("panic must be caught as Err");
        assert_eq!(panic_payload_message(payload), "boom-from-worker");

        let ok = CatchUnwindFuture(Box::pin(async { 42 })).await;
        assert_eq!(ok.expect("normal completion"), 42);
    }
}
