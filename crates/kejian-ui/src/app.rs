//! `KejianApp` 主壳层：CPUI 0.4.3 纯两栏工作台（D6）。
//!
//! 生命周期与平台红线：
//! - 默认原生标题栏 `decorations(true)`，严禁自绘 macOS 右侧 `[−][□][×]`；
//! - `APP_ID = "io.kejian.desktop"` 在 `Options::app_id`、`Tray`、`GlobalShortcuts`、`SingleInstance` 严格一致；
//! - Close-to-tray 严禁调用 `hide_window()`：在 `close_requested` 返回 `true` 关闭 `Window::MAIN` 保持驻留，
//!   由托盘 / 热键 / 二开实例置 `reopen_main = true` 重开并聚焦；
//! - `UiBus`、`Tray`、`GlobalShortcuts`、`Notifications`、`SingleInstance` 均在 `App::update` 懒初始化并 `.wake_with(app.waker())`；
//! - `ui.file_dialog_result(...)` 在 `App::ui` 顶层每帧无条件轮询；
//! - 绘制弹窗前记录 `modal_was_open`，任一弹窗打开时禁止 `Esc` 触发关闭/隐藏主窗。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::mpsc;

use cpui::{
    App, AppControl, Appearance, FileDialog, IconName, Key, Options, Shortcut, Sizing, Style,
    ToastPosition, Tone, Ui, Window,
};
use cpui_desktop::{Acquired, Event as ShortcutEvent, SingleInstance, Tray, TrayEvent};

use crate::bus::{AppMsg, ExportKind, ToastTone, UiBus, WorkerCmd};
use crate::config::{self, UiSettings};
use crate::hotkey::HotkeyManager;
use crate::notify::Notifier;
use crate::state::{
    should_escape_hide_window, NoteVm, SettingsSubTab, Tab, TaskVm, TimelineRange,
    WorkspaceSnapshot,
};
use crate::theme::{brand_logo, build_theme, divider_h, divider_v};
use crate::views;
use crate::worker;

const DEFAULT_WIN: (f32, f32) = (1280.0, 800.0);
const MIN_WIN: (f32, f32) = (980.0, 640.0);

/// 笔记标题内联双击重命名触发来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteRenameSource {
    Tab,
    Breadcrumb,
}

/// 笔记界面按修订号/指纹缓存的派生视图数据，避免 60fps 帧循环重复扫描文档与计算 LCS diff。
#[derive(Default)]
pub struct NoteUiCache {
    pub stats_key: (Option<kejian_core::Id>, u64),
    pub stats: kejian_notes::rich_editor::DocStats,
    pub outline_key: (Option<kejian_core::Id>, u64),
    pub outline: Vec<(kejian_notes::fdl_core::model::BlockId, u8, String)>,
    pub wl_fingerprint: u64,
    pub backlinks_key: (Option<kejian_core::Id>, u64),
    pub backlinks: Vec<(kejian_core::Id, String, String)>,
    pub mentions: Vec<(kejian_core::Id, String, String)>,
    pub rev_diffs_key: (Option<kejian_core::Id>, usize, usize),
    pub rev_diffs: HashMap<kejian_core::Id, kejian_notes::DocDiff>,
}

impl NoteUiCache {
    /// 清空全部派生视图缓存并归还 Vec/HashMap 容量。
    pub fn clear(&mut self) {
        self.stats_key = (None, 0);
        self.stats = kejian_notes::rich_editor::DocStats::default();
        self.outline_key = (None, 0);
        self.outline.clear();
        self.outline.shrink_to_fit();
        self.wl_fingerprint = 0;
        self.backlinks_key = (None, 0);
        self.backlinks.clear();
        self.backlinks.shrink_to_fit();
        self.mentions.clear();
        self.mentions.shrink_to_fit();
        self.rev_diffs_key = (None, 0, 0);
        self.rev_diffs.clear();
        self.rev_diffs.shrink_to_fit();
    }
}

pub fn notes_fingerprint(notes: &[NoteVm]) -> u64 {
    let mut h = DefaultHasher::new();
    notes.len().hash(&mut h);
    for n in notes {
        n.id.hash(&mut h);
        n.is_folder.hash(&mut h);
        n.title.hash(&mut h);
        n.tags.hash(&mut h);
        n.body.len().hash(&mut h);
        n.updated_label.hash(&mut h);
    }
    h.finish()
}

pub struct KejianApp {
    // ── 平台与异步总线 ──
    tx_msg: mpsc::Sender<AppMsg>,
    rx_msg: mpsc::Receiver<AppMsg>,
    bus: Option<UiBus>,
    worker_tx: Option<tokio::sync::mpsc::UnboundedSender<WorkerCmd>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
    worker_disconnected: bool,
    instance: Option<SingleInstance>,
    tray: Option<Tray>,
    tray_tried: bool,
    pub hotkeys: Option<HotkeyManager>,
    notifier: Option<Notifier>,
    headless_demo: bool,

    // ── 窗口驻留状态机 ──
    pub should_quit: bool,
    reopen_main: bool,
    reopen_token: Option<String>,
    trim_heap_pending: bool,
    background_hold: bool,
    revisions_evicted_on_close: bool,
    config_corrupted: bool,
    last_window_size: Option<(f32, f32)>,

    // ── 配置与导航 ──
    pub settings: UiSettings,
    pub active_tab: Tab,
    pub right_panel_open: bool,
    pub notes_sidebar_open: bool,
    pub notes_sidebar_mode: crate::state::NotesSidebarMode,
    pub notes_tag_filter: Option<String>,
    pub timeline_range: TimelineRange,
    pub timeline_anchor_date: chrono::NaiveDate,
    pub timeline_canvas: crate::timeline_canvas::TimelineCanvasState,
    pub settings_sub_tab: SettingsSubTab,

    // ── 视图业务快照与局部编辑草稿 ──
    pub snap: WorkspaceSnapshot,
    pub quick_capture_draft: String,
    pub quick_capture_focus_req: bool,
    pub header_text_focused: bool,
    pub timeline_timer_draft: String,
    pub timeline_text_focused: bool,
    pub new_task_draft: String,
    pub task_search: String,
    pub task_filter: crate::state::TaskFilter,
    pub adding_task_in_project: Option<kejian_core::Id>,
    pub project_task_draft: String,
    pub project_task_focus_req: bool,
    pub note_search: String,
    pub note_body_draft: String,
    pub source_split_dirty: bool,
    note_save_token: u64,
    note_last_dirty_sig: (Option<kejian_core::Id>, u64, u64),
    note_last_edit_at: Option<std::time::Instant>,
    note_autosave_wake_until: Option<std::time::Instant>,
    note_in_flight_save: Option<(kejian_core::Id, u64)>,
    pub note_autosave_status: Option<String>,
    pub note_editor_mode: crate::state::NoteEditorMode,
    pub note_canvas: crate::rich_canvas::NoteCanvasState,
    pub expanded_note_folders: HashSet<kejian_core::Id>,
    known_note_folder_ids: HashSet<kejian_core::Id>,
    pub selected_folder_id: Option<kejian_core::Id>,
    pub open_note_tabs: Vec<kejian_core::Id>,
    pub note_find_open: bool,
    pub note_find_query: String,
    pub note_find_idx: usize,
    pub note_replace_open: bool,
    pub note_replace_query: String,
    pub note_focus_mode: bool,
    note_focus_saved_panels: (bool, bool),
    pub note_read_only: bool,
    pub note_nav_history: Vec<kejian_core::Id>,
    pub note_nav_idx: usize,
    navigating_history: bool,
    pub note_tag_draft: String,
    pub selected_revision_id: Option<kejian_core::Id>,
    pub pending_note_scroll_y: Option<f32>,
    pub last_notes_scroll_y: f32,
    pub editing_equation: Option<(kejian_notes::fdl_core::editor::core::Pos, String)>,
    pub editing_db_cell: Option<(kejian_notes::fdl_core::model::BlockId, u64, u64, String, String)>,
    pub inspecting_db_block: Option<kejian_notes::fdl_core::model::BlockId>,
    pub new_db_col_name: String,
    pub new_db_col_type: String,
    pub new_db_col_formula: String,
    pub show_page_style_picker: bool,
    pub note_find_focus_req: bool,
    pub note_ui_cache: NoteUiCache,
    pub note_tree_inline_op: Option<crate::state::NoteTreeInlineOp>,
    pub note_tree_inline_draft: String,
    pub note_tree_inline_focus_req: bool,
    pub renaming_note_inline: Option<(kejian_core::Id, NoteRenameSource)>,
    pub renaming_note_draft: String,
    pub renaming_note_focus_req: bool,
    pub context_menu_was_open: bool,
    pub context_menu_open_this_frame: bool,
    pending_image_insert: bool,
    pub ai_input_draft: String,
    pub selected_task_id: Option<kejian_core::Id>,
    pub selected_note_id: Option<kejian_core::Id>,
    pub selected_conflict_id: Option<kejian_core::Id>,
    pub selected_report_idx: Option<usize>,

    // ── 导入导出与提供商草稿 ──
    pub import_kind_key: String,
    pub import_dry_run: bool,
    pub last_import_summary: Option<kejian_import::ImportSummary>,
    pending_export_kind: Option<ExportKind>,
    pub provider_name_draft: String,
    pub provider_url_draft: String,
    pub provider_model_draft: String,
    pub provider_key_draft: String,

    // ── 一次性弹窗触发器与 Toast 队列 ──
    pub show_conflict_modal: bool,
    pub show_ai_confirm_modal: bool,
    pub show_help_modal: bool,
    pub show_command_palette: bool,
    pub show_time_record_modal: bool,
    pub time_record_modal: crate::state::TimeRecordModalState,
    pub show_timeline_colors_modal: bool,
    pub timeline_color_modal: crate::state::TimelineColorModalState,
    pub palette_query: String,
    pub palette_selected_idx: usize,
    pending_toasts: Vec<(ToastTone, String)>,
}

impl KejianApp {
    /// 桌面运行构造器（启动后在 `App::update` 懒初始化工作线程与系统集成）。
    pub fn new(settings: UiSettings, instance: Option<SingleInstance>) -> Self {
        let (tx_msg, rx_msg) = mpsc::channel();
        let snap = WorkspaceSnapshot::demo();
        let initial_folders: HashSet<kejian_core::Id> = snap
            .notes
            .iter()
            .filter(|n| n.is_folder)
            .map(|n| n.id)
            .collect();
        let (
            first_note_id,
            first_note_title,
            first_note_body,
            first_note_format,
            first_folder_id,
        ) = snap
            .notes
            .iter()
            .find(|n| !n.is_folder)
            .map(|n| {
                (
                    Some(n.id),
                    n.title.clone(),
                    n.body.clone(),
                    n.format,
                    n.parent_note_id,
                )
            })
            .unwrap_or((
                None,
                String::new(),
                String::new(),
                kejian_core::NoteFormat::Docxml,
                None,
            ));
        let first_note_md = kejian_notes::engine::doc_to_markdown(
            &first_note_body,
            &first_note_title,
            first_note_format,
        );
        let note_canvas = crate::rich_canvas::NoteCanvasState::new_from_note(
            first_note_id,
            &first_note_title,
            &first_note_body,
            first_note_format,
        );
        let first_task_id = snap.tasks.first().map(|t| t.id);
        let first_conflict_id = snap.conflicts.first().map(|c| c.id);

        Self {
            tx_msg,
            rx_msg,
            bus: None,
            worker_tx: None,
            worker_handle: None,
            worker_disconnected: false,
            instance,
            tray: None,
            tray_tried: false,
            hotkeys: None,
            notifier: None,
            headless_demo: false,

            should_quit: false,
            reopen_main: false,
            reopen_token: None,
            trim_heap_pending: false,
            background_hold: false,
            revisions_evicted_on_close: false,
            config_corrupted: false,
            last_window_size: None,

            settings,
            active_tab: Tab::Timeline,
            right_panel_open: true,
            notes_sidebar_open: true,
            notes_sidebar_mode: crate::state::NotesSidebarMode::Tree,
            notes_tag_filter: None,
            timeline_range: TimelineRange::Day,
            timeline_anchor_date: chrono::Local::now().date_naive(),
            timeline_canvas: crate::timeline_canvas::TimelineCanvasState::default(),
            settings_sub_tab: SettingsSubTab::ImportExport,

            snap,
            quick_capture_draft: String::new(),
            quick_capture_focus_req: false,
            header_text_focused: false,
            timeline_timer_draft: String::new(),
            timeline_text_focused: false,
            new_task_draft: String::new(),
            task_search: String::new(),
            task_filter: crate::state::TaskFilter::All,
            adding_task_in_project: None,
            project_task_draft: String::new(),
            project_task_focus_req: false,
            note_search: String::new(),
            note_body_draft: first_note_md,
            source_split_dirty: false,
            note_save_token: 0,
            note_last_dirty_sig: (None, 0, 0),
            note_last_edit_at: None,
            note_autosave_wake_until: None,
            note_in_flight_save: None,
            note_autosave_status: None,
            note_editor_mode: crate::state::NoteEditorMode::Wysiwyg,
            note_canvas,
            expanded_note_folders: initial_folders.clone(),
            known_note_folder_ids: initial_folders,
            selected_folder_id: first_folder_id,
            open_note_tabs: first_note_id.into_iter().collect(),
            note_find_open: false,
            note_find_query: String::new(),
            note_find_idx: 0,
            note_replace_open: false,
            note_replace_query: String::new(),
            note_focus_mode: false,
            note_focus_saved_panels: (true, true),
            note_read_only: false,
            note_nav_history: first_note_id.into_iter().collect(),
            note_nav_idx: 0,
            navigating_history: false,
            note_tag_draft: String::new(),
            selected_revision_id: None,
            pending_note_scroll_y: None,
            last_notes_scroll_y: 0.0,
            editing_equation: None,
            editing_db_cell: None,
            inspecting_db_block: None,
            new_db_col_name: String::new(),
            new_db_col_type: "text".into(),
            new_db_col_formula: "{工时} * 200".into(),
            show_page_style_picker: false,
            note_find_focus_req: false,
            note_ui_cache: NoteUiCache::default(),
            note_tree_inline_op: None,
            note_tree_inline_draft: String::new(),
            note_tree_inline_focus_req: false,
            renaming_note_inline: None,
            renaming_note_draft: String::new(),
            renaming_note_focus_req: false,
            context_menu_was_open: false,
            context_menu_open_this_frame: false,
            pending_image_insert: false,
            ai_input_draft: String::new(),
            selected_task_id: first_task_id,
            selected_note_id: first_note_id,
            selected_conflict_id: first_conflict_id,
            selected_report_idx: Some(0),

            import_kind_key: "pagico3".into(),
            import_dry_run: true,
            last_import_summary: None,
            pending_export_kind: None,
            provider_name_draft: String::new(),
            provider_url_draft: String::new(),
            provider_model_draft: String::new(),
            provider_key_draft: String::new(),

            show_conflict_modal: false,
            show_ai_confirm_modal: false,
            show_help_modal: false,
            show_command_palette: false,
            show_time_record_modal: false,
            time_record_modal: crate::state::TimeRecordModalState::default(),
            show_timeline_colors_modal: false,
            timeline_color_modal: crate::state::TimelineColorModalState::default(),
            palette_query: String::new(),
            palette_selected_idx: 0,
            pending_toasts: Vec::new(),
        }
    }

    /// 离屏视觉回归测试专用构造器（零 IO、零托盘、零 DB）。
    pub fn for_demo(tab: Tab, dark: bool) -> Self {
        let mut settings = UiSettings::default();
        settings.dark_mode = dark;
        let mut app = Self::new(settings, None);
        app.headless_demo = true;
        app.active_tab = tab;
        app
    }

    /// 供 `main.rs` 构造主窗口选项（严格保持原生 `decorations(true)`）。
    pub fn main_window_options(&self) -> Options {
        let w = self.settings.window_w.clamp(MIN_WIN.0, 2560.0);
        let h = self.settings.window_h.clamp(MIN_WIN.1, 1600.0);
        let appearance = if self.settings.dark_mode {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        Options::new(crate::platform::window_title())
            .app_id(crate::APP_ID)
            .size(w.max(DEFAULT_WIN.0 * 0.75), h.max(DEFAULT_WIN.1 * 0.75))
            .min_size(MIN_WIN.0, MIN_WIN.1)
            .decorations(true)
            .appearance(appearance)
            .themes(
                build_theme(false, self.settings.accent_seed, self.settings.compact),
                build_theme(true, self.settings.accent_seed, self.settings.compact),
            )
            .icon(crate::icon::window_bitmap(self.settings.accent_seed))
    }

    /// 测试或启动时尝试获取单实例锁。
    pub fn acquire_single_instance() -> Option<SingleInstance> {
        match SingleInstance::acquire(crate::APP_ID) {
            Ok(Acquired::Held(inst)) => Some(inst),
            Ok(Acquired::Forwarded) => None,
            Err(e) => {
                tracing::warn!(error = %e, "单实例检测不可用，继续运行");
                None
            }
        }
    }

    pub fn set_background_hold(&mut self, hold: bool) {
        self.background_hold = hold;
    }

    pub fn mark_config_corrupted(&mut self) {
        self.config_corrupted = true;
        self.push_toast(
            ToastTone::Warning,
            "检测到桌面配置文件损坏，已备份为 desktop.toml.corrupt.bak 并临时使用默认配置",
        );
    }

    /// 关窗时无条件释放可重建的纯业务 UI 派生缓存及快照内历史修订正文，下次唤窗自动重建。
    pub fn clear_ui_caches(&mut self) {
        self.note_ui_cache.clear();
        self.note_canvas.release_render_caches();
        self.timeline_canvas.release_render_caches();
        for n in &mut self.snap.notes {
            if !n.revisions.is_empty() {
                n.revisions = std::sync::Arc::new(Vec::new());
                self.revisions_evicted_on_close = true;
            }
        }
    }

    /// 处理主窗口关闭：冲刷脏笔记、按需持久化最新窗口尺寸、清空业务缓存与修订正文、首次驻留发送提示，
    /// 并延后到 `Runner::remove` 后的 `update` 执行堆回收。
    pub fn on_main_window_closed(&mut self) {
        self.flush_dirty_note_if_needed();
        let mut settings_dirty = false;
        if !self.config_corrupted
            && let Some((w, h)) = self.last_window_size
            && ((w - self.settings.window_w).abs() >= 2.0
                || (h - self.settings.window_h).abs() >= 2.0)
        {
            self.settings.window_w = w;
            self.settings.window_h = h;
            settings_dirty = true;
        }
        self.clear_ui_caches();
        if self.settings.close_to_tray && !self.should_quit {
            self.trim_heap_pending = true;
            if self.tray.is_some() && !self.settings.tray_resident_hint_shown {
                self.settings.tray_resident_hint_shown = true;
                settings_dirty = true;
                if let Some(ref n) = self.notifier {
                    n.send(
                        "tray-resident",
                        crate::platform::app_display_name(),
                        "刻简已退居系统托盘并释放界面缓存，点击托盘图标可重新打开工作台",
                    );
                }
            }
        } else {
            self.should_quit = true;
            self.trim_heap_pending = false;
        }
        if settings_dirty && !self.config_corrupted {
            self.persist_settings();
        }
    }

    /// 在 `App::update` 同步托盘驻留态（macOS 动态切换 Dock 图标；无窗非退出态触发 OS 堆回收）。
    pub fn sync_tray_residence(&mut self, windows_empty: bool, quit_now: bool) {
        if !windows_empty {
            self.trim_heap_pending = false;
            crate::platform::set_dock_visible(true);
        } else if !quit_now {
            crate::platform::set_dock_visible(false);
            if std::mem::take(&mut self.trim_heap_pending) {
                crate::platform::trim_heap();
            }
        }
    }

    pub fn active_org(&self) -> Option<&crate::state::OrgVm> {
        self.snap
            .orgs
            .iter()
            .find(|o| o.id == self.snap.active_org_id)
            .or_else(|| self.snap.orgs.first())
    }

    pub fn push_toast(&mut self, tone: ToastTone, text: impl Into<String>) {
        self.pending_toasts.push((tone, text.into()));
    }

    pub fn persist_settings(&mut self) {
        if self.headless_demo {
            return;
        }
        let path = UiSettings::default_path();
        match self.settings.save_to(&path) {
            Ok(()) => self.config_corrupted = false,
            Err(e) => self.push_toast(ToastTone::Danger, e),
        }
        self.send_cmd(WorkerCmd::ConfigureAutoSync {
            remote_url: self.settings.remote_url.clone(),
            token: self.settings.remote_token.clone(),
            interval_secs: self.settings.auto_sync_secs,
        });
    }

    fn send_cmd(&mut self, cmd: WorkerCmd) {
        if let Some(ref tx) = self.worker_tx {
            let _ = tx.send(cmd);
        }
    }

    pub fn switch_org(&mut self, org_id: kejian_core::Id) {
        self.flush_dirty_note_if_needed();
        self.snap.active_org_id = org_id;
        self.settings.active_org_id = Some(org_id);
        self.persist_settings();
        self.send_cmd(WorkerCmd::SwitchOrg(org_id));
    }

    pub fn submit_quick_capture(&mut self, raw: &str) {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::QuickCapture(text));
        } else {
            let local_now = chrono::Local::now();
            let ctx = kejian_core::short_syntax::ParseContext::new(
                local_now.date_naive(),
                chrono::Utc::now(),
                *local_now.offset(),
            );
            let parsed = kejian_core::short_syntax::parse(&text, &ctx);
            if let Some(range) = parsed.time {
                let desc = if parsed.title.trim().is_empty() {
                    "快速记录工时".to_string()
                } else {
                    parsed.title.clone()
                };
                use chrono::Timelike;
                let s_local = range.start.with_timezone(&chrono::Local);
                let e_local = range.end.with_timezone(&chrono::Local);
                let start_min = (s_local.hour() * 60 + s_local.minute()) as i32;
                let end_min = (e_local.hour() * 60 + e_local.minute()) as i32;
                self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                    id: uuid::Uuid::new_v4(),
                    title: desc.clone(),
                    project: parsed
                        .project
                        .clone()
                        .unwrap_or_else(|| "当前工作区".into()),
                    project_id: None,
                    task_id: None,
                    tags: crate::timeline_canvas::extract_inline_tags(&desc),
                    kind: crate::state::BlockKind::Actual,
                    date: s_local.date_naive(),
                    day_idx: chrono::Datelike::weekday(&s_local.date_naive()).num_days_from_monday()
                        as usize,
                    start_min,
                    end_min: end_min.max(start_min + 15),
                    lane: 0,
                    lane_count: 1,
                    color: self.settings.accent_seed,
                    color_override: None,
                    running: false,
                    pinned: false,
                });
                crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
                let dur_secs = (range.end - range.start).num_seconds().max(0);
                self.snap.today_cumulative_secs += dur_secs;
                self.snap.today_wall_clock_secs += dur_secs;
                self.push_toast(ToastTone::Success, format!("演示模式已记录工时：{desc}"));
            } else {
                let matched_proj = parsed.project.as_deref().and_then(|pn| {
                    self.snap
                        .projects
                        .iter()
                        .find(|p| p.name.to_lowercase().contains(&pn.to_lowercase()))
                });
                let project_id = matched_proj.map(|p| p.id);
                let project_name = matched_proj
                    .map(|p| p.name.clone())
                    .or_else(|| parsed.project.clone())
                    .unwrap_or_else(|| "收件箱".into());
                let title = if parsed.title.trim().is_empty() {
                    text.clone()
                } else {
                    parsed.title.clone()
                };
                let est = parsed.estimate_minutes.unwrap_or(30);
                let id = uuid::Uuid::new_v4();
                self.snap.tasks.insert(
                    0,
                    TaskVm {
                        id,
                        title: title.clone(),
                        project_id,
                        project_name: project_name.clone(),
                        status: kejian_core::TaskStatus::Todo,
                        priority: 500,
                        estimate_minutes: est,
                        spent_minutes: 0,
                        due_label: parsed
                            .deadline
                            .or(parsed.date)
                            .map(|d| d.format("%Y-%m-%d").to_string()),
                        scheduled_label: None,
                        schedule_pinned: false,
                        overdue: false,
                        today: parsed.date == Some(local_now.date_naive()),
                        tags: parsed.tags.clone(),
                        deps: vec![],
                        linked_notes: vec![],
                    },
                );
                self.selected_task_id = Some(id);
                self.push_toast(
                    ToastTone::Success,
                    format!("演示模式已创建任务：{title}（{project_name} · {est}m）"),
                );
            }
        }
    }

    pub fn create_project_task(&mut self, title: &str, project_id: Option<kejian_core::Id>) {
        let clean = title.trim();
        if clean.is_empty() {
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTask {
                title: clean.to_string(),
                project_id,
                estimate_minutes: None,
            });
        } else {
            let project_name = project_id
                .and_then(|pid| self.snap.projects.iter().find(|p| p.id == pid))
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "收件箱".into());
            let id = uuid::Uuid::new_v4();
            self.snap.tasks.insert(
                0,
                TaskVm {
                    id,
                    title: clean.to_string(),
                    project_id,
                    project_name: project_name.clone(),
                    status: kejian_core::TaskStatus::Todo,
                    priority: 500,
                    estimate_minutes: 30,
                    spent_minutes: 0,
                    due_label: None,
                    scheduled_label: None,
                    schedule_pinned: false,
                    overdue: false,
                    today: true,
                    tags: vec![],
                    deps: vec![],
                    linked_notes: vec![],
                },
            );
            self.selected_task_id = Some(id);
            self.push_toast(
                ToastTone::Success,
                format!("已添加到 {project_name}：{clean}"),
            );
        }
    }

    pub fn create_note_with_markdown(
        &mut self,
        title: &str,
        body_md: &str,
        tags: Vec<String>,
    ) {
        let clean_title = title.trim();
        if clean_title.is_empty() {
            return;
        }
        self.active_tab = Tab::Notes;
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateNoteWithBody {
                title: clean_title.to_string(),
                body_md: body_md.to_string(),
                project_id: None,
                parent_note_id: self.selected_folder_id,
                tags,
            });
        } else {
            let id = uuid::Uuid::new_v4();
            let body = kejian_notes::engine::markdown_to_docxml(body_md, clean_title);
            self.snap.notes.insert(
                0,
                NoteVm {
                    id,
                    title: clean_title.to_string(),
                    visibility: "org".into(),
                    body: body.clone(),
                    project_id: None,
                    project_name: None,
                    task_id: None,
                    parent_note_id: self.selected_folder_id,
                    format: kejian_core::NoteFormat::Docxml,
                    is_folder: false,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: true,
                    tags,
                    updated_label: "刚刚".into(),
                    outline: vec![],
                    backlinks: vec![],
                    revisions: std::sync::Arc::new(vec![]),
                },
            );
            self.note_ui_cache.wl_fingerprint = 0;
            self.select_note(id);
            self.push_toast(ToastTone::Success, format!("已保存为新笔记：{clean_title}"));
        }
    }

    pub fn set_report_group_by(&mut self, key: String) {
        self.snap.report_group_by = key.clone();
        self.selected_report_idx = None;
        self.send_cmd(WorkerCmd::SetReportGroupBy(key));
    }

    pub fn clear_ai_messages(&mut self) {
        self.snap.ai_messages.clear();
        self.push_toast(ToastTone::Info, "已清空当前会话显示");
    }

    pub fn jump_to_task(&mut self, task_id: kejian_core::Id) {
        self.selected_task_id = Some(task_id);
        self.active_tab = Tab::Tasks;
    }

    pub fn open_note_by_title(&mut self, title: &str) {
        self.active_tab = Tab::Notes;
        self.open_or_create_wikilink(title);
    }

    pub fn create_inbox_task(&mut self, title: &str) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTask {
                title: title.to_string(),
                project_id: None,
                estimate_minutes: None,
            });
        } else {
            self.snap.tasks.insert(
                0,
                TaskVm {
                    id: uuid::Uuid::new_v4(),
                    title: title.to_string(),
                    project_id: None,
                    project_name: "收件箱".into(),
                    status: kejian_core::TaskStatus::Todo,
                    priority: 500,
                    estimate_minutes: 30,
                    spent_minutes: 0,
                    due_label: None,
                    scheduled_label: None,
                    schedule_pinned: false,
                    overdue: false,
                    today: true,
                    tags: vec![],
                    deps: vec![],
                    linked_notes: vec![],
                },
            );
            self.push_toast(ToastTone::Success, format!("已添加到收件箱：{title}"));
        }
    }

    pub fn set_task_status(&mut self, task_id: kejian_core::Id, status: kejian_core::TaskStatus) {
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id) {
            tk.status = status;
            if status == kejian_core::TaskStatus::Done || status == kejian_core::TaskStatus::Dropped {
                tk.overdue = false;
            }
        }
        self.send_cmd(WorkerCmd::SetTaskStatus { task_id, status });
    }

    pub fn reschedule_task_tomorrow(&mut self, task_id: kejian_core::Id) {
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id) {
            tk.overdue = false;
            tk.due_label = Some("明天".into());
        }
        self.send_cmd(WorkerCmd::RescheduleTaskTomorrow { task_id });
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Info, "已将逾期任务改期至明天");
        }
    }

    pub fn toggle_task_pin(&mut self, task_id: kejian_core::Id) {
        let mut next_label = None;
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id) {
            tk.schedule_pinned = !tk.schedule_pinned;
            next_label = Some(if tk.schedule_pinned { "锁定" } else { "解锁" });
        }
        self.send_cmd(WorkerCmd::ToggleTaskPin { task_id });
        if self.worker_tx.is_none()
            && let Some(state) = next_label
        {
            self.push_toast(ToastTone::Info, format!("任务排班已{state}"));
        }
    }

    pub fn start_quick_timer(&mut self, title: &str) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::StartTimer {
                title: title.to_string(),
                project_id: None,
                task_id: None,
            });
        } else {
            use chrono::{Datelike, Timelike};
            let local_now = chrono::Local::now();
            let started_hhmm = local_now.format("%H:%M").to_string();
            let smin = (local_now.hour() * 60 + local_now.minute()) as i32;
            let tid = uuid::Uuid::new_v4();
            let tags = crate::timeline_canvas::extract_inline_tags(title);
            let resolved_color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                None,
                crate::state::BlockKind::Actual,
                &tags,
                None,
            );
            self.snap.running_timers.push(crate::state::RunningTimerVm {
                id: tid,
                title: title.to_string(),
                project: "当前工作区".into(),
                elapsed_secs: 0,
                started_hhmm,
                color: resolved_color,
            });
            self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                id: tid,
                title: title.to_string(),
                project: "当前工作区".into(),
                project_id: None,
                task_id: None,
                tags,
                kind: crate::state::BlockKind::Actual,
                date: local_now.date_naive(),
                day_idx: local_now.date_naive().weekday().num_days_from_monday() as usize,
                start_min: smin.clamp(0, 1425),
                end_min: (smin + 15).clamp(15, 1440),
                lane: 0,
                lane_count: 1,
                color: resolved_color,
                color_override: None,
                running: true,
                pinned: false,
            });
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.push_toast(ToastTone::Success, format!("计时已开始：{title}"));
        }
    }

    pub fn timeline_shift_period(&mut self, delta: i64) {
        let step = if self.timeline_range == TimelineRange::Week {
            delta * 7
        } else {
            delta
        };
        self.timeline_anchor_date += chrono::Duration::days(step);
    }

    pub fn timeline_jump_today(&mut self) {
        self.timeline_anchor_date = chrono::Local::now().date_naive();
    }

    pub fn open_create_time_record_modal(
        &mut self,
        date: chrono::NaiveDate,
        start_min: i32,
        end_min: i32,
        running: bool,
    ) {
        let s = start_min.clamp(0, 1435);
        let e = end_min.clamp((s + 5).min(1440), 1440);
        let prefill_desc = self
            .timeline_canvas
            .active_tag_filter
            .as_ref()
            .filter(|tg| *tg != "未分类")
            .map(|tg| format!("#{tg} "))
            .unwrap_or_default();
        let d_str = date.format("%Y-%m-%d").to_string();
        self.time_record_modal = crate::state::TimeRecordModalState {
            editing_id: None,
            editing_was_completed: false,
            mode: if running {
                crate::state::TimeRecordMode::StartedEarlier
            } else {
                crate::state::TimeRecordMode::AlreadyDone
            },
            description: prefill_desc,
            project_id_str: String::new(),
            date_str: d_str.clone(),
            end_date_str: d_str,
            start_hhmm: crate::timeline_canvas::format_hhmm(s),
            end_hhmm: crate::timeline_canvas::format_hhmm(e),
            duration_str: crate::timeline_canvas::format_duration_hm((e - s).max(1)),
            helper_tab: None,
            focus_desc_req: true,
            color_override: None,
            color_hex_draft: String::new(),
        };
        self.show_time_record_modal = true;
    }

    pub fn open_edit_time_record_modal(&mut self, block_id: kejian_core::Id) {
        let Some(blk) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id && b.kind == crate::state::BlockKind::Actual)
            .cloned()
        else {
            return;
        };
        let d_str = blk.date.format("%Y-%m-%d").to_string();
        let color_override = blk.color_override;
        let color_hex_draft = color_override
            .map(crate::theme::format_hex_rgb)
            .unwrap_or_default();
        self.timeline_canvas.selected_block_id = Some(block_id);
        self.time_record_modal = crate::state::TimeRecordModalState {
            editing_id: Some(block_id),
            editing_was_completed: !blk.running,
            mode: if blk.running {
                crate::state::TimeRecordMode::StartedEarlier
            } else {
                crate::state::TimeRecordMode::AlreadyDone
            },
            description: blk.title,
            project_id_str: blk.project_id.map(|id| id.to_string()).unwrap_or_default(),
            date_str: d_str.clone(),
            end_date_str: d_str,
            start_hhmm: crate::timeline_canvas::format_hhmm(blk.start_min),
            end_hhmm: crate::timeline_canvas::format_hhmm(blk.end_min),
            duration_str: crate::timeline_canvas::format_duration_hm(
                (blk.end_min - blk.start_min).max(1),
            ),
            helper_tab: None,
            focus_desc_req: true,
            color_override,
            color_hex_draft,
        };
        self.show_time_record_modal = true;
    }

    pub fn submit_time_record_modal(&mut self) -> bool {
        use crate::state::TimeRecordMode;
        use chrono::Timelike;
        let m = self.time_record_modal.clone();
        let is_running = m.is_running();

        let (date, start_min, end_date, end_min, start_utc, end_utc_opt) = match m.mode {
            TimeRecordMode::StartNow => {
                let now_loc = chrono::Local::now();
                let d = now_loc.date_naive();
                let sm = (now_loc.hour() * 60 + now_loc.minute()) as i32;
                let em = (sm + 15).min(1440);
                (d, sm, d, em, now_loc.with_timezone(&chrono::Utc), None)
            }
            TimeRecordMode::StartedEarlier => {
                let Ok(d) = chrono::NaiveDate::parse_from_str(m.date_str.trim(), "%Y-%m-%d") else {
                    self.push_toast(ToastTone::Danger, "日期格式应为 YYYY-MM-DD");
                    return false;
                };
                let Some(sm) = crate::timeline_canvas::parse_hhmm(&m.start_hhmm) else {
                    self.push_toast(ToastTone::Danger, "开始时间格式应为 HH:MM");
                    return false;
                };
                let em = (sm + 15).min(1440);
                (d, sm, d, em, local_min_to_utc(d, sm), None)
            }
            TimeRecordMode::AlreadyDone => {
                let Ok(d) = chrono::NaiveDate::parse_from_str(m.date_str.trim(), "%Y-%m-%d") else {
                    self.push_toast(ToastTone::Danger, "开始日期格式应为 YYYY-MM-DD");
                    return false;
                };
                let ed_raw = if m.end_date_str.trim().is_empty() {
                    m.date_str.trim()
                } else {
                    m.end_date_str.trim()
                };
                let Ok(ed) = chrono::NaiveDate::parse_from_str(ed_raw, "%Y-%m-%d") else {
                    self.push_toast(ToastTone::Danger, "结束日期格式应为 YYYY-MM-DD");
                    return false;
                };
                let Some(sm) = crate::timeline_canvas::parse_hhmm(&m.start_hhmm) else {
                    self.push_toast(ToastTone::Danger, "开始时间格式应为 HH:MM");
                    return false;
                };
                let Some(em) = crate::timeline_canvas::parse_hhmm(&m.end_hhmm) else {
                    self.push_toast(ToastTone::Danger, "结束时间格式应为 HH:MM");
                    return false;
                };
                let s_utc = local_min_to_utc(d, sm);
                let e_utc = local_min_to_utc(ed, em);
                if e_utc <= s_utc {
                    self.push_toast(ToastTone::Danger, "结束时间必须晚于开始时间");
                    return false;
                }
                (d, sm, ed, em, s_utc, Some(e_utc))
            }
        };
        let display_end_min = if end_date > date {
            1440
        } else {
            end_min.max((start_min + 5).min(1440))
        };

        let mut title = m.description.trim().to_string();
        if title.is_empty() {
            title = "时间记录".into();
        }
        let explicit_proj = (!m.project_id_str.trim().is_empty())
            .then(|| uuid::Uuid::parse_str(m.project_id_str.trim()).ok())
            .flatten();
        let matched_proj_id = explicit_proj.or_else(|| {
            let local_now = chrono::Local::now();
            let ctx = kejian_core::short_syntax::ParseContext::new(
                local_now.date_naive(),
                chrono::Utc::now(),
                *local_now.offset(),
            );
            let parsed = kejian_core::short_syntax::parse(&title, &ctx);
            parsed.project.as_deref().and_then(|pn| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(pn))
                    .map(|p| p.id)
            })
        });
        let (pname, pcolor_opt) = matched_proj_id
            .and_then(|pid| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| (p.name.clone(), Some(p.color)))
            })
            .unwrap_or_else(|| ("未归属".into(), None));
        let parsed_tags = crate::timeline_canvas::extract_inline_tags(&title);

        if let Some(editing_id) = m.editing_id {
            let masked_override = m.color_override.map(|c| c & 0x00FF_FFFF);
            let resolved_color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                masked_override,
                crate::state::BlockKind::Actual,
                &parsed_tags,
                pcolor_opt,
            );
            let was_running = self
                .snap
                .timeline_blocks
                .iter()
                .find(|b| b.id == editing_id)
                .is_some_and(|b| b.running);
            if let Some(b) = self
                .snap
                .timeline_blocks
                .iter_mut()
                .find(|b| b.id == editing_id)
            {
                use chrono::Datelike;
                b.title = title.clone();
                b.project_id = matched_proj_id;
                b.project = pname.clone();
                b.color = resolved_color;
                b.color_override = masked_override;
                b.tags = parsed_tags;
                b.date = date;
                b.day_idx = date.weekday().num_days_from_monday() as usize;
                b.start_min = start_min;
                b.end_min = display_end_min;
                b.running = is_running;
            }
            if was_running && !is_running {
                self.snap.running_timers.retain(|t| t.id != editing_id);
            } else if let Some(rt) = self
                .snap
                .running_timers
                .iter_mut()
                .find(|t| t.id == editing_id)
            {
                rt.title = title.clone();
                rt.project = pname.clone();
                rt.color = resolved_color;
            }
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.recalc_demo_today_totals();
            if self.worker_tx.is_some() {
                let end_patch = if is_running {
                    None
                } else {
                    Some(end_utc_opt)
                };
                self.send_cmd(WorkerCmd::UpdateTimeEntry {
                    entry_id: editing_id,
                    title: Some(title),
                    project_id: Some(matched_proj_id),
                    start: Some(start_utc),
                    end: end_patch,
                    color_override: Some(masked_override),
                });
            } else {
                self.push_toast(ToastTone::Success, "已更新时间记录");
            }
        } else if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTimeEntry {
                title,
                project_id: matched_proj_id,
                task_id: None,
                start: start_utc,
                end: end_utc_opt,
                color_override: m.color_override.map(|c| c & 0x00FF_FFFF),
            });
        } else {
            use chrono::Datelike;
            let nid = uuid::Uuid::new_v4();
            let masked_override = m.color_override.map(|c| c & 0x00FF_FFFF);
            let resolved_color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                masked_override,
                crate::state::BlockKind::Actual,
                &parsed_tags,
                pcolor_opt,
            );
            self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                id: nid,
                title: title.clone(),
                project: pname.clone(),
                project_id: matched_proj_id,
                task_id: None,
                tags: parsed_tags,
                kind: crate::state::BlockKind::Actual,
                date,
                day_idx: date.weekday().num_days_from_monday() as usize,
                start_min,
                end_min: display_end_min,
                lane: 0,
                lane_count: 1,
                color: resolved_color,
                color_override: masked_override,
                running: is_running,
                pinned: false,
            });
            if is_running {
                self.snap.running_timers.push(crate::state::RunningTimerVm {
                    id: nid,
                    title: title.clone(),
                    project: pname,
                    elapsed_secs: (chrono::Utc::now() - start_utc).num_seconds().max(0),
                    started_hhmm: crate::timeline_canvas::format_hhmm(start_min),
                    color: resolved_color,
                });
            }
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.recalc_demo_today_totals();
            self.timeline_canvas.selected_block_id = Some(nid);
            self.push_toast(ToastTone::Success, format!("已记录工时：{title}"));
        }
        true
    }

    pub fn commit_timeline_block_time(
        &mut self,
        block_id: kejian_core::Id,
        date: chrono::NaiveDate,
        start_min: i32,
        end_min: i32,
    ) {
        let s = start_min.clamp(0, 1439);
        let e = end_min.clamp((s + 1).min(1440), 1440);
        let running = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id)
            .is_some_and(|b| b.running);
        if let Some(blk) = self
            .snap
            .timeline_blocks
            .iter_mut()
            .find(|b| b.id == block_id && b.kind == crate::state::BlockKind::Actual)
        {
            use chrono::Datelike;
            blk.date = date;
            blk.day_idx = date.weekday().num_days_from_monday() as usize;
            blk.start_min = s;
            if !running {
                blk.end_min = e;
            }
        }
        crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
        self.recalc_demo_today_totals();
        if self.worker_tx.is_some() {
            let start_utc = local_min_to_utc(date, s);
            let end_patch = (!running).then(|| Some(local_min_to_utc(date, e)));
            self.send_cmd(WorkerCmd::UpdateTimeEntry {
                entry_id: block_id,
                title: None,
                project_id: None,
                start: Some(start_utc),
                end: end_patch,
                color_override: None,
            });
        } else {
            self.push_toast(
                ToastTone::Info,
                format!(
                    "已调整时段为 {}–{}",
                    crate::timeline_canvas::format_hhmm(s),
                    crate::timeline_canvas::format_hhmm(e)
                ),
            );
        }
    }

    pub fn start_timer_from_time(
        &mut self,
        date: chrono::NaiveDate,
        start_min: i32,
        title: &str,
        project_id: Option<kejian_core::Id>,
    ) {
        let s = start_min.clamp(0, 1439);
        let start_utc = local_min_to_utc(date, s);
        let clean = if title.trim().is_empty() {
            "专注计时"
        } else {
            title.trim()
        };
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTimeEntry {
                title: clean.to_string(),
                project_id,
                task_id: None,
                start: start_utc,
                end: None,
                color_override: None,
            });
        } else {
            use chrono::Datelike;
            let nid = uuid::Uuid::new_v4();
            let (pname, pcolor_opt) = project_id
                .and_then(|pid| {
                    self.snap
                        .projects
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| (p.name.clone(), Some(p.color)))
                })
                .unwrap_or_else(|| ("当前工作区".into(), None));
            let tags = crate::timeline_canvas::extract_inline_tags(clean);
            let resolved_color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                None,
                crate::state::BlockKind::Actual,
                &tags,
                pcolor_opt,
            );
            self.snap.running_timers.push(crate::state::RunningTimerVm {
                id: nid,
                title: clean.to_string(),
                project: pname.clone(),
                elapsed_secs: (chrono::Utc::now() - start_utc).num_seconds().max(0),
                started_hhmm: crate::timeline_canvas::format_hhmm(s),
                color: resolved_color,
            });
            self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                id: nid,
                title: clean.to_string(),
                project: pname,
                project_id,
                task_id: None,
                tags,
                kind: crate::state::BlockKind::Actual,
                date,
                day_idx: date.weekday().num_days_from_monday() as usize,
                start_min: s,
                end_min: (s + 15).min(1440),
                lane: 0,
                lane_count: 1,
                color: resolved_color,
                color_override: None,
                running: true,
                pinned: false,
            });
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.push_toast(
                ToastTone::Success,
                format!(
                    "已从 {} 开始计时：{clean}",
                    crate::timeline_canvas::format_hhmm(s)
                ),
            );
        }
    }

    pub fn resume_timeline_block(&mut self, block_id: kejian_core::Id) {
        let Some(blk) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id)
            .cloned()
        else {
            return;
        };
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::StartTimer {
                title: blk.title,
                project_id: blk.project_id,
                task_id: blk.task_id,
            });
        } else {
            self.start_quick_timer(&blk.title);
        }
    }

    pub fn split_timeline_block(&mut self, block_id: kejian_core::Id) {
        let Some(blk) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id && b.kind == crate::state::BlockKind::Actual && !b.running)
            .cloned()
        else {
            self.push_toast(ToastTone::Warning, "仅已完成的实际工时块支持拆分");
            return;
        };
        let dur = blk.end_min - blk.start_min;
        if dur < 10 {
            self.push_toast(ToastTone::Warning, "时长不足 10 分钟，无法拆分");
            return;
        }
        let mid = blk.start_min + dur / 2;
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::SplitTimeEntry {
                entry_id: block_id,
                split_at: local_min_to_utc(blk.date, mid),
            });
        } else {
            if let Some(orig) = self
                .snap
                .timeline_blocks
                .iter_mut()
                .find(|b| b.id == block_id)
            {
                orig.end_min = mid;
            }
            let mut second = blk;
            second.id = uuid::Uuid::new_v4();
            second.start_min = mid;
            self.snap.timeline_blocks.push(second);
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.push_toast(ToastTone::Success, "已拆分为两段连续时间记录");
        }
    }

    pub fn snap_timeline_block_to_neighbor(&mut self, block_id: kejian_core::Id, to_prev: bool) {
        let Some(blk) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id && b.kind == crate::state::BlockKind::Actual)
            .cloned()
        else {
            return;
        };
        if to_prev {
            let prev_end = self
                .snap
                .timeline_blocks
                .iter()
                .filter(|b| {
                    b.id != block_id
                        && b.date == blk.date
                        && b.kind == crate::state::BlockKind::Actual
                        && b.end_min <= blk.start_min
                })
                .map(|b| b.end_min)
                .max();
            if let Some(pe) = prev_end {
                self.commit_timeline_block_time(block_id, blk.date, pe, blk.end_min);
            } else {
                self.push_toast(ToastTone::Info, "左侧没有可贴齐的相邻记录");
            }
        } else {
            if blk.running {
                self.push_toast(ToastTone::Warning, "运行中计时无法贴齐后方记录");
                return;
            }
            let next_start = self
                .snap
                .timeline_blocks
                .iter()
                .filter(|b| {
                    b.id != block_id
                        && b.date == blk.date
                        && b.kind == crate::state::BlockKind::Actual
                        && b.start_min >= blk.end_min
                })
                .map(|b| b.start_min)
                .min();
            if let Some(ns) = next_start {
                self.commit_timeline_block_time(block_id, blk.date, blk.start_min, ns);
            } else {
                self.push_toast(ToastTone::Info, "右侧没有可贴齐的相邻记录");
            }
        }
    }

    pub fn duplicate_timeline_block(&mut self, block_id: kejian_core::Id) {
        let Some(blk) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id && b.kind == crate::state::BlockKind::Actual)
            .cloned()
        else {
            return;
        };
        let dur = (blk.end_min - blk.start_min).max(15);
        let ns = blk.end_min.min(1440 - dur);
        let ne = (ns + dur).min(1440);
        let ov_color = blk.color_override;
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTimeEntry {
                title: blk.title,
                project_id: blk.project_id,
                task_id: blk.task_id,
                start: local_min_to_utc(blk.date, ns),
                end: Some(local_min_to_utc(blk.date, ne)),
                color_override: ov_color,
            });
        } else {
            let mut copy = blk;
            copy.id = uuid::Uuid::new_v4();
            copy.running = false;
            copy.start_min = ns;
            copy.end_min = ne;
            copy.color_override = ov_color;
            self.snap.timeline_blocks.push(copy);
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.recalc_demo_today_totals();
            self.push_toast(ToastTone::Success, "已复制紧邻时段记录");
        }
    }

    pub fn delete_timeline_block(&mut self, block_id: kejian_core::Id) {
        self.snap.timeline_blocks.retain(|b| b.id != block_id);
        self.snap.running_timers.retain(|t| t.id != block_id);
        if self.timeline_canvas.selected_block_id == Some(block_id) {
            self.timeline_canvas.selected_block_id = None;
        }
        crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
        self.recalc_demo_today_totals();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::DeleteTimeEntry(block_id));
        } else {
            self.push_toast(ToastTone::Info, "已删除时间记录");
        }
    }

    pub fn reapply_timeline_colors(&mut self) {
        for b in &mut self.snap.timeline_blocks {
            let pcol = b.project_id.and_then(|pid| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.color)
            });
            b.color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                b.color_override,
                b.kind,
                &b.tags,
                pcol,
            );
        }
        for rt in &mut self.snap.running_timers {
            if let Some(blk) = self.snap.timeline_blocks.iter().find(|b| b.id == rt.id) {
                rt.color = blk.color;
            }
        }
        self.timeline_canvas
            .sync_color_prefs(&self.snap.timeline_color_prefs);
    }

    pub fn open_timeline_colors_modal(
        &mut self,
        tab: crate::state::TimelineColorTab,
        focus_tag: Option<String>,
    ) {
        self.timeline_color_modal.tab = tab;
        self.timeline_color_modal.new_tag_draft.clear();
        self.timeline_color_modal.focused_tag = None;
        self.timeline_color_modal.focused_project_id = None;
        self.timeline_color_modal.tag_hex_draft.clear();
        self.timeline_color_modal.project_hex_draft.clear();
        if let Some(ref tg) = focus_tag {
            let key = crate::state::TimelineColorPrefs::normalize_tag_key(tg);
            self.timeline_color_modal.tag_hex_draft = self
                .snap
                .timeline_color_prefs
                .tag_colors
                .get(&key)
                .map(|c| crate::theme::format_hex_rgb(*c))
                .unwrap_or_default();
            self.timeline_color_modal.focused_tag = Some(key);
        }
        self.show_timeline_colors_modal = true;
    }

    pub fn save_timeline_color_prefs(&mut self) {
        self.reapply_timeline_colors();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::SaveTimelineColorPrefs(
                self.snap.timeline_color_prefs.clone(),
            ));
        } else {
            self.push_toast(ToastTone::Info, "时间块配色已更新（演示模式）");
        }
    }

    pub fn set_entry_color_override(&mut self, entry_id: kejian_core::Id, color: Option<u32>) {
        let masked = color.map(|c| c & 0x00FF_FFFF);
        if let Some(blk) = self
            .snap
            .timeline_blocks
            .iter_mut()
            .find(|b| b.id == entry_id && b.kind == crate::state::BlockKind::Actual)
        {
            blk.color_override = masked;
        }
        self.reapply_timeline_colors();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::UpdateTimeEntry {
                entry_id,
                title: None,
                project_id: None,
                start: None,
                end: None,
                color_override: Some(masked),
            });
        } else {
            self.push_toast(ToastTone::Info, "时间块独立配色已更新（演示模式）");
        }
    }

    pub fn clear_all_entry_color_overrides(&mut self) {
        for blk in &mut self.snap.timeline_blocks {
            if blk.kind == crate::state::BlockKind::Actual {
                blk.color_override = None;
            }
        }
        self.reapply_timeline_colors();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::ClearAllTimeEntryColors);
        } else {
            self.push_toast(ToastTone::Info, "已清除全部单条覆盖（演示模式）");
        }
    }

    pub fn set_tag_color_rule(&mut self, tag: &str, color: Option<u32>) {
        match color {
            Some(rgb) => self.snap.timeline_color_prefs.set_tag_color(tag, rgb),
            None => self.snap.timeline_color_prefs.clear_tag_color(tag),
        }
        self.save_timeline_color_prefs();
    }

    pub fn set_project_color(&mut self, project_id: kejian_core::Id, rgb: u32) {
        let masked = rgb & 0x00FF_FFFF;
        if let Some(p) = self.snap.projects.iter_mut().find(|p| p.id == project_id) {
            p.color = masked;
        }
        self.reapply_timeline_colors();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::UpdateProjectColor {
                project_id,
                color_hex: crate::theme::format_hex_rgb(masked),
            });
        } else {
            self.push_toast(ToastTone::Info, "项目配色已更新（演示模式）");
        }
    }

    pub fn set_timeline_color_priority(
        &mut self,
        priority: crate::state::TimelineColorPriority,
    ) {
        if self.snap.timeline_color_prefs.priority != priority {
            self.snap.timeline_color_prefs.priority = priority;
            self.save_timeline_color_prefs();
        }
    }

    pub fn reset_timeline_color_prefs(&mut self) {
        self.snap.timeline_color_prefs = crate::state::TimelineColorPrefs::default();
        self.timeline_color_modal.focused_tag = None;
        self.timeline_color_modal.focused_project_id = None;
        self.timeline_color_modal.tag_hex_draft.clear();
        self.timeline_color_modal.project_hex_draft.clear();
        self.save_timeline_color_prefs();
    }

    fn recalc_demo_today_totals(&mut self) {
        if self.worker_tx.is_some() {
            return;
        }
        let today = chrono::Local::now().date_naive();
        let mut cum = 0i64;
        let mut ivs = Vec::new();
        for b in &self.snap.timeline_blocks {
            if b.kind != crate::state::BlockKind::Actual || b.date != today {
                continue;
            }
            let s_min = b.start_min.clamp(0, 1439);
            let e_min = b.end_min.clamp(s_min, 1440);
            cum += i64::from(e_min - s_min) * 60;
            if let Some(base) = today.and_hms_opt(0, 0, 0) {
                ivs.push((
                    base + chrono::Duration::minutes(i64::from(s_min)),
                    base + chrono::Duration::minutes(i64::from(e_min)),
                ));
            }
        }
        self.snap.today_cumulative_secs = cum;
        self.snap.today_wall_clock_secs = kejian_core::aggregation::wall_clock_seconds(&ivs);
    }

    pub fn start_task_timer(&mut self, tk: &TaskVm) {
        self.send_cmd(WorkerCmd::StartTimer {
            title: tk.title.clone(),
            project_id: tk.project_id,
            task_id: Some(tk.id),
        });
        if self.worker_tx.is_none() {
            self.start_quick_timer(&tk.title);
        }
    }

    pub fn toggle_primary_timer(&mut self) {
        if let Some(id) = self.snap.running_timers.first().map(|t| t.id) {
            self.stop_timer(id);
        } else {
            self.start_quick_timer("专注计时");
        }
    }

    pub fn start_note_timer(&mut self, note: &NoteVm) {
        let title = format!("笔记：{}", note.title);
        self.send_cmd(WorkerCmd::StartTimer {
            title: title.clone(),
            project_id: note.project_id,
            task_id: note.task_id,
        });
        if self.worker_tx.is_none() {
            self.start_quick_timer(&title);
        }
    }

    pub fn start_directive_timer(
        &mut self,
        note_id: kejian_core::Id,
        anchor_id: Option<String>,
        title: &str,
        project_id: Option<kejian_core::Id>,
    ) {
        self.send_cmd(WorkerCmd::StartDirectiveTimer {
            note_id,
            anchor_id,
            title: title.to_string(),
            project_id,
        });
        if self.worker_tx.is_none() {
            self.start_quick_timer(title);
        }
    }

    pub fn stop_timer(&mut self, entry_id: kejian_core::Id) {
        self.snap.running_timers.retain(|t| t.id != entry_id);
        self.send_cmd(WorkerCmd::StopTimer(entry_id));
    }

    pub fn stop_all_timers(&mut self) {
        self.snap.running_timers.clear();
        self.send_cmd(WorkerCmd::StopAllTimers);
        self.push_toast(ToastTone::Info, "已停止全部运行中计时器");
    }

    pub fn select_note(&mut self, note_id: kejian_core::Id) {
        let is_target_folder = self
            .snap
            .notes
            .iter()
            .find(|x| x.id == note_id)
            .is_some_and(|x| x.is_folder);
        if !is_target_folder && self.selected_note_id != Some(note_id) {
            self.flush_dirty_note_if_needed();
        }
        if let Some(n) = self.snap.notes.iter().find(|x| x.id == note_id) {
            if n.is_folder {
                self.selected_folder_id = Some(note_id);
                if self.expanded_note_folders.contains(&note_id) {
                    self.expanded_note_folders.remove(&note_id);
                } else {
                    self.expanded_note_folders.insert(note_id);
                }
                return;
            }
            let title = n.title.clone();
            let body = n.body.clone();
            let format = n.format;
            self.selected_folder_id = n.parent_note_id;
            self.selected_note_id = Some(note_id);
            if !self.open_note_tabs.contains(&note_id) {
                self.open_note_tabs.push(note_id);
            }
            self.selected_revision_id = None;
            self.note_find_idx = 0;
            if !self.navigating_history {
                if !self.note_nav_history.is_empty() && self.note_nav_idx + 1 < self.note_nav_history.len()
                {
                    self.note_nav_history.truncate(self.note_nav_idx + 1);
                }
                if self.note_nav_history.last().copied() != Some(note_id) {
                    self.note_nav_history.push(note_id);
                }
                self.note_nav_idx = self.note_nav_history.len().saturating_sub(1);
            }
            self.note_body_draft = kejian_notes::engine::doc_to_markdown(&body, &title, format);
            self.source_split_dirty = false;
            self.note_canvas
                .sync_from_note(Some(note_id), &title, &body, format);
        } else {
            self.selected_note_id = Some(note_id);
            self.source_split_dirty = false;
            self.note_canvas.sync_from_note(
                Some(note_id),
                "",
                "",
                kejian_core::NoteFormat::Markdown,
            );
        }
        self.note_canvas.open_block_menu = None;
        self.note_canvas.slash_selected_idx = 0;
        self.last_notes_scroll_y = 0.0;
        self.editing_equation = None;
        self.editing_db_cell = None;
        self.inspecting_db_block = None;
        self.show_page_style_picker = false;
        if self
            .renaming_note_inline
            .is_some_and(|(rid, _)| rid != note_id)
        {
            self.renaming_note_inline = None;
            self.renaming_note_draft.clear();
        }
    }

    pub fn can_nav_back(&self) -> bool {
        (0..self.note_nav_idx).rev().any(|i| {
            let id = self.note_nav_history[i];
            self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
        })
    }

    pub fn can_nav_forward(&self) -> bool {
        (self.note_nav_idx + 1..self.note_nav_history.len()).any(|i| {
            let id = self.note_nav_history[i];
            self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
        })
    }

    pub fn nav_back(&mut self) {
        if let Some(i) = (0..self.note_nav_idx).rev().find(|&i| {
            let id = self.note_nav_history[i];
            self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
        }) {
            let target = self.note_nav_history[i];
            self.note_nav_idx = i;
            self.navigating_history = true;
            self.select_note(target);
            self.navigating_history = false;
        }
    }

    pub fn nav_forward(&mut self) {
        if let Some(i) = (self.note_nav_idx + 1..self.note_nav_history.len()).find(|&i| {
            let id = self.note_nav_history[i];
            self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
        }) {
            let target = self.note_nav_history[i];
            self.note_nav_idx = i;
            self.navigating_history = true;
            self.select_note(target);
            self.navigating_history = false;
        }
    }

    pub fn toggle_note_focus_mode(&mut self) {
        if self.note_focus_mode {
            let (left, right) = self.note_focus_saved_panels;
            self.notes_sidebar_open = left;
            self.right_panel_open = right;
            self.note_focus_mode = false;
        } else {
            self.note_focus_saved_panels = (self.notes_sidebar_open, self.right_panel_open);
            self.notes_sidebar_open = false;
            self.right_panel_open = false;
            self.note_focus_mode = true;
        }
    }

    pub fn close_note_tab(&mut self, note_id: kejian_core::Id) {
        let Some(pos) = self.open_note_tabs.iter().position(|&id| id == note_id) else {
            return;
        };
        if self.selected_note_id == Some(note_id) {
            self.flush_dirty_note_if_needed();
        }
        self.open_note_tabs.remove(pos);
        if self.selected_note_id == Some(note_id) {
            let next = if !self.open_note_tabs.is_empty() {
                self.open_note_tabs
                    .get(pos.min(self.open_note_tabs.len() - 1))
                    .copied()
            } else {
                self.snap.notes.iter().find(|n| !n.is_folder).map(|n| n.id)
            };
            if let Some(nid) = next {
                self.select_note(nid);
            } else {
                self.selected_note_id = None;
                self.note_body_draft.clear();
                self.source_split_dirty = false;
                self.note_canvas
                    .sync_from_note(None, "", "", kejian_core::NoteFormat::Markdown);
            }
        }
    }

    pub fn open_or_create_daily_note(&mut self) {
        self.flush_dirty_note_if_needed();
        let date_str = chrono::Local::now().format("%Y-%m-%d").to_string();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::OpenOrCreateDailyNote { date_str });
            return;
        }
        if let Some(existing) = self
            .snap
            .notes
            .iter()
            .find(|n| !n.is_folder && n.title == date_str)
            .map(|n| n.id)
        {
            self.select_note(existing);
            return;
        }
        let folder_id = if let Some(fid) = self
            .snap
            .notes
            .iter()
            .find(|n| n.is_folder && n.title == "日记")
            .map(|n| n.id)
        {
            fid
        } else {
            let fid = uuid::Uuid::new_v4();
            self.snap.notes.push(NoteVm {
                id: fid,
                title: "日记".into(),
                visibility: "private".into(),
                body: String::new(),
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: None,
                format: kejian_core::NoteFormat::Folder,
                is_folder: true,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: "刚刚".into(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
            self.known_note_folder_ids.insert(fid);
            self.expanded_note_folders.insert(fid);
            fid
        };
        let nid = uuid::Uuid::new_v4();
        let md = format!("# {date_str}\n\n## 今日重点\n\n- [ ] \n\n## 时间记录\n\n- @time 09:00-09:30 晨间规划\n");
        let body = kejian_notes::engine::markdown_to_docxml(&md, &date_str);
        self.snap.notes.push(NoteVm {
            id: nid,
            title: date_str.clone(),
            visibility: "private".into(),
            body,
            project_id: None,
            project_name: None,
            task_id: None,
            parent_note_id: Some(folder_id),
            format: kejian_core::NoteFormat::Docxml,
            is_folder: false,
            pinned: false,
            archived: false,
            auto_extract_tasks: true,
            tags: vec!["日记".into()],
            updated_label: "刚刚".into(),
            outline: vec![],
            backlinks: vec![],
            revisions: std::sync::Arc::new(vec![]),
        });
        self.select_note(nid);
        self.push_toast(ToastTone::Success, format!("已打开今日日记：{date_str}"));
    }

    pub fn open_or_create_wikilink(&mut self, title: &str) {
        let clean = title.trim();
        if clean.is_empty() {
            return;
        }
        self.flush_dirty_note_if_needed();
        let target_lower = clean.to_lowercase();
        if let Some(existing) = self
            .snap
            .notes
            .iter()
            .find(|n| !n.is_folder && n.title.to_lowercase() == target_lower)
            .map(|n| n.id)
        {
            self.select_note(existing);
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateNote {
                title: clean.to_string(),
                project_id: None,
                parent_note_id: self.selected_folder_id,
                is_folder: false,
            });
        } else {
            let nid = uuid::Uuid::new_v4();
            let md = format!("# {clean}\n\n");
            let body = kejian_notes::engine::markdown_to_docxml(&md, clean);
            self.snap.notes.push(NoteVm {
                id: nid,
                title: clean.to_string(),
                visibility: "org".into(),
                body,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: self.selected_folder_id,
                format: kejian_core::NoteFormat::Docxml,
                is_folder: false,
                pinned: false,
                archived: false,
                auto_extract_tasks: true,
                tags: vec![],
                updated_label: "刚刚".into(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
            self.select_note(nid);
            self.push_toast(ToastTone::Success, format!("已新建并打开双链笔记：{clean}"));
        }
    }

    pub fn update_note_meta(
        &mut self,
        note_id: kejian_core::Id,
        pinned: Option<bool>,
        tags: Option<Vec<String>>,
        visibility: Option<String>,
    ) {
        if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == note_id) {
            if let Some(p) = pinned {
                n.pinned = p;
            }
            if let Some(ref tg) = tags {
                n.tags = tg.clone();
            }
            if let Some(ref v) = visibility {
                n.visibility = v.clone();
            }
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::UpdateNoteMeta {
                note_id,
                pinned,
                tags,
                visibility,
            });
        } else {
            self.push_toast(ToastTone::Success, "文档属性已更新");
        }
    }

    pub fn restore_note_revision(&mut self, note_id: kejian_core::Id, revision_id: kejian_core::Id) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::RestoreNoteRevision {
                note_id,
                revision_id,
            });
            self.selected_revision_id = None;
            return;
        }
        if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == note_id)
            && let Some(rev_body) = n
                .revisions
                .iter()
                .find(|r| r.id == revision_id)
                .map(|r| r.body.clone())
        {
            let title = n.title.clone();
            let next_fmt = if kejian_notes::engine::looks_like_docxml(&rev_body) {
                kejian_core::NoteFormat::Docxml
            } else {
                kejian_core::NoteFormat::Markdown
            };
            n.format = next_fmt;
            let format = next_fmt;
            let old_body = std::mem::replace(&mut n.body, rev_body.clone());
            std::sync::Arc::make_mut(&mut n.revisions).insert(
                0,
                crate::state::NoteRevisionVm {
                    id: uuid::Uuid::new_v4(),
                    summary: "恢复前快照".into(),
                    created_label: "刚刚".into(),
                    body: old_body,
                },
            );
            n.updated_label = "刚刚".into();
            self.note_body_draft = kejian_notes::engine::doc_to_markdown(&rev_body, &title, format);
            self.source_split_dirty = false;
            self.note_canvas.dirty = false;
            self.note_canvas
                .sync_from_note(Some(note_id), &title, &rev_body, format);
            self.note_canvas.dirty = false;
            self.selected_revision_id = None;
            self.push_toast(ToastTone::Success, "已恢复到选中历史版本");
        }
    }

    pub fn convert_unlinked_mention(&mut self, source_note_id: kejian_core::Id, target_title: &str) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::LinkMentionInNote {
                source_note_id,
                target_title: target_title.to_string(),
            });
            return;
        }
        if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == source_note_id)
            && let Some(updated) =
                link_first_mention_for_format(&n.body, &n.title, n.format, target_title)
        {
            n.body = updated;
            self.push_toast(ToastTone::Success, format!("已转为双链：[[{target_title}]]"));
        }
    }

    pub fn toggle_note_folder(&mut self, folder_id: kejian_core::Id) {
        self.selected_folder_id = Some(folder_id);
        if self.expanded_note_folders.contains(&folder_id) {
            self.expanded_note_folders.remove(&folder_id);
        } else {
            self.expanded_note_folders.insert(folder_id);
        }
    }

    pub fn create_note_in_folder(&mut self, parent_note_id: Option<kejian_core::Id>) {
        self.flush_dirty_note_if_needed();
        let note_count = self.snap.notes.iter().filter(|n| !n.is_folder).count();
        let title = format!("新笔记 {}", note_count + 1);
        if let Some(pid) = parent_note_id {
            self.expanded_note_folders.insert(pid);
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateNote {
                title,
                project_id: None,
                parent_note_id,
                is_folder: false,
            });
        } else {
            let id = uuid::Uuid::new_v4();
            let md = format!("# {title}\n\n- [ ] 待办任务 +项目 30m\n");
            let body = kejian_notes::engine::markdown_to_docxml(&md, &title);
            self.snap.notes.insert(
                0,
                NoteVm {
                    id,
                    title: title.clone(),
                    visibility: "org".into(),
                    body: body.clone(),
                    project_id: None,
                    project_name: None,
                    task_id: None,
                    parent_note_id,
                    format: kejian_core::NoteFormat::Docxml,
                    is_folder: false,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: true,
                    tags: vec![],
                    updated_label: "刚刚".into(),
                    outline: vec![],
                    backlinks: vec![],
                    revisions: std::sync::Arc::new(vec![]),
                },
            );
            self.selected_note_id = Some(id);
            if !self.open_note_tabs.contains(&id) {
                self.open_note_tabs.push(id);
            }
            self.selected_folder_id = parent_note_id;
            self.note_body_draft = md;
            self.source_split_dirty = false;
            self.note_canvas.sync_from_note(
                Some(id),
                &title,
                &body,
                kejian_core::NoteFormat::Docxml,
            );
            self.note_canvas.open_block_menu = None;
            self.note_canvas.slash_selected_idx = 0;
        }
    }

    pub fn create_folder_in(&mut self, parent_note_id: Option<kejian_core::Id>, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        if let Some(pid) = parent_note_id {
            self.expanded_note_folders.insert(pid);
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateNote {
                title: title.to_string(),
                project_id: None,
                parent_note_id,
                is_folder: true,
            });
        } else {
            let id = uuid::Uuid::new_v4();
            self.snap.notes.push(NoteVm {
                id,
                title: title.to_string(),
                visibility: "org".into(),
                body: String::new(),
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id,
                format: kejian_core::NoteFormat::Folder,
                is_folder: true,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: "刚刚".into(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
            self.known_note_folder_ids.insert(id);
            self.expanded_note_folders.insert(id);
            self.selected_folder_id = Some(id);
            self.push_toast(ToastTone::Success, format!("已创建文件夹：{title}"));
        }
    }

    pub fn start_inline_rename(
        &mut self,
        note_id: kejian_core::Id,
        source: NoteRenameSource,
        current_title: &str,
    ) {
        self.renaming_note_inline = Some((note_id, source));
        self.renaming_note_draft = current_title.to_string();
        self.renaming_note_focus_req = true;
    }

    pub fn close_other_note_tabs(&mut self, keep_id: kejian_core::Id) {
        if !self.open_note_tabs.contains(&keep_id) {
            return;
        }
        if self.selected_note_id != Some(keep_id) {
            self.flush_dirty_note_if_needed();
        }
        self.open_note_tabs.retain(|&id| id == keep_id);
        if self.selected_note_id != Some(keep_id) {
            self.select_note(keep_id);
        }
    }

    pub fn close_right_note_tabs(&mut self, pivot_id: kejian_core::Id) {
        let Some(pos) = self.open_note_tabs.iter().position(|&id| id == pivot_id) else {
            return;
        };
        let closing_active = self
            .selected_note_id
            .is_some_and(|sid| self.open_note_tabs[pos + 1..].contains(&sid));
        if closing_active {
            self.flush_dirty_note_if_needed();
        }
        self.open_note_tabs.truncate(pos + 1);
        if self
            .selected_note_id
            .is_some_and(|sid| !self.open_note_tabs.contains(&sid))
        {
            self.select_note(pivot_id);
        }
    }

    pub fn duplicate_note(&mut self, note_id: kejian_core::Id) {
        if self.selected_note_id == Some(note_id) {
            self.flush_dirty_note_if_needed();
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::DuplicateNote { note_id });
            return;
        }
        let Some(src) = self
            .snap
            .notes
            .iter()
            .find(|n| n.id == note_id && !n.is_folder)
            .cloned()
        else {
            return;
        };
        let new_id = uuid::Uuid::new_v4();
        let copy_title = format!("{} 副本", src.title);
        let mut cloned = src;
        cloned.id = new_id;
        cloned.title = copy_title.clone();
        cloned.pinned = false;
        cloned.updated_label = "刚刚".into();
        cloned.revisions = std::sync::Arc::new(Vec::new());
        self.snap.notes.insert(0, cloned);
        self.note_ui_cache.wl_fingerprint = 0;
        self.select_note(new_id);
        self.push_toast(ToastTone::Success, format!("已复制笔记副本：{copy_title}"));
    }

    pub fn expand_all_note_folders(&mut self, expand: bool) {
        if expand {
            for n in &self.snap.notes {
                if n.is_folder {
                    self.expanded_note_folders.insert(n.id);
                }
            }
        } else {
            self.expanded_note_folders.clear();
        }
    }

    pub fn rename_note_or_folder(&mut self, note_id: kejian_core::Id, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == note_id) {
            n.title = title.to_string();
        }
        self.note_ui_cache.wl_fingerprint = 0;
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::RenameNote {
                note_id,
                title: title.to_string(),
            });
        } else {
            self.push_toast(ToastTone::Success, format!("已重命名为：{title}"));
        }
    }

    pub fn move_note_or_folder(
        &mut self,
        note_id: kejian_core::Id,
        parent_note_id: Option<kejian_core::Id>,
    ) {
        if parent_note_id == Some(note_id) {
            return;
        }
        if let Some(pid) = parent_note_id {
            self.expanded_note_folders.insert(pid);
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::MoveNote {
                note_id,
                parent_note_id,
            });
        } else if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == note_id) {
            n.parent_note_id = parent_note_id;
            self.push_toast(ToastTone::Success, "已移动位置");
        }
    }

    pub fn delete_note_or_folder(&mut self, note_id: kejian_core::Id) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::DeleteNote { note_id });
        } else {
            let parent = self
                .snap
                .notes
                .iter()
                .find(|x| x.id == note_id)
                .and_then(|x| x.parent_note_id);
            for child in self.snap.notes.iter_mut() {
                if child.parent_note_id == Some(note_id) {
                    child.parent_note_id = parent;
                }
            }
            self.snap.notes.retain(|x| x.id != note_id);
            self.open_note_tabs.retain(|&id| id != note_id);
            self.expanded_note_folders.remove(&note_id);
            self.known_note_folder_ids.remove(&note_id);
            if self.selected_folder_id == Some(note_id) {
                self.selected_folder_id = parent;
            }
            if self.selected_note_id == Some(note_id) {
                let next = self.snap.notes.iter().find(|n| !n.is_folder).cloned();
                if let Some(n) = next {
                    self.select_note(n.id);
                } else {
                    self.selected_note_id = None;
                    self.note_body_draft.clear();
                    self.source_split_dirty = false;
                    self.note_canvas
                        .sync_from_note(None, "", "", kejian_core::NoteFormat::Markdown);
                }
            }
            self.push_toast(ToastTone::Info, "已删除（子项已自动上移）");
        }
    }

    pub fn queue_insert_image(&mut self) {
        self.pending_image_insert = true;
    }

    pub fn save_note_image_bytes(&mut self, bytes: Vec<u8>, caption: Option<String>) {
        if bytes.len() > kejian_notes::image_store::MAX_NOTE_IMAGE_BYTES {
            self.push_toast(ToastTone::Danger, "图片大小超过 8 MiB 上限");
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::SaveNoteImage { bytes, caption });
        } else {
            match kejian_notes::image_store::detect_image_ext(&bytes) {
                Some((ext, _mime)) => {
                    self.push_toast(
                        ToastTone::Info,
                        format!("演示模式已校验图片（{ext}，{} 字节）", bytes.len()),
                    );
                }
                None => {
                    self.push_toast(
                        ToastTone::Danger,
                        "不支持的图片格式，仅支持 PNG/JPEG/GIF/WebP",
                    );
                }
            }
        }
    }

    fn handle_picked_note_image(&mut self, path: std::path::PathBuf) {
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                self.push_toast(ToastTone::Danger, format!("读取图片信息失败：{e}"));
                return;
            }
        };
        if meta.len() > kejian_notes::image_store::MAX_NOTE_IMAGE_BYTES as u64 {
            self.push_toast(ToastTone::Danger, "图片大小超过 8 MiB 上限");
            return;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.push_toast(ToastTone::Danger, format!("读取图片失败：{e}"));
                return;
            }
        };
        if bytes.len() > kejian_notes::image_store::MAX_NOTE_IMAGE_BYTES {
            self.push_toast(ToastTone::Danger, "图片大小超过 8 MiB 上限");
            return;
        }
        let caption = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::SaveNoteImage { bytes, caption });
        } else {
            let storage = kejian_core::storage::Storage::default();
            match kejian_notes::image_store::save_note_image(
                &storage,
                self.snap.active_org_id,
                &bytes,
            ) {
                Ok((url, _mime)) => {
                    self.note_canvas
                        .insert_uploaded_image(&url, caption.as_deref());
                    self.note_body_draft = self.note_canvas.to_markdown();
                    self.source_split_dirty = false;
                    self.note_canvas.dirty = true;
                    self.note_canvas.invalidate_layout();
                    self.push_toast(ToastTone::Success, "图片已保存并插入笔记");
                }
                Err(e) => self.push_toast(ToastTone::Danger, e.to_string()),
            }
        }
    }

    pub fn create_quick_note(&mut self) {
        self.create_note_in_folder(self.selected_folder_id);
    }

    pub fn is_active_note_dirty(&self) -> bool {
        self.selected_note_id.is_some() && (self.note_canvas.dirty || self.source_split_dirty)
    }

    fn active_note_edit_sig(&self) -> (Option<kejian_core::Id>, u64, u64) {
        let draft_hash = if self.source_split_dirty {
            let mut h = DefaultHasher::new();
            self.note_body_draft.hash(&mut h);
            h.finish()
        } else {
            0
        };
        (
            self.selected_note_id,
            self.note_canvas.session.revision(),
            draft_hash,
        )
    }

    fn track_note_edit_activity(&mut self) {
        if !self.is_active_note_dirty() {
            self.note_last_edit_at = None;
            return;
        }
        let sig = self.active_note_edit_sig();
        if sig != self.note_last_dirty_sig || self.note_last_edit_at.is_none() {
            self.note_last_dirty_sig = sig;
            self.note_last_edit_at = Some(std::time::Instant::now());
        }
        if !self.headless_demo
            && self.worker_tx.is_some()
            && self.note_autosave_wake_until.is_none()
        {
            self.send_cmd(WorkerCmd::WakeAfterMs(1600));
            self.note_autosave_wake_until =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1600));
        }
    }

    fn maybe_trigger_note_autosave(&mut self) {
        if self
            .note_autosave_wake_until
            .is_some_and(|until| std::time::Instant::now() >= until)
        {
            self.note_autosave_wake_until = None;
        }
        if !self.is_active_note_dirty() || self.note_canvas.is_composing_ime() {
            return;
        }
        if let Some(last) = self.note_last_edit_at {
            let elapsed = last.elapsed();
            if elapsed >= std::time::Duration::from_millis(1500) {
                self.save_active_note_internal(true);
            } else if self.worker_tx.is_some() && self.note_autosave_wake_until.is_none() {
                let rem_ms = 1550u64.saturating_sub(elapsed.as_millis() as u64).clamp(100, 1600);
                self.send_cmd(WorkerCmd::WakeAfterMs(rem_ms));
                self.note_autosave_wake_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(rem_ms));
            }
        }
    }

    /// 立即静默落盘当前脏笔记（切换笔记/标签/组织、同步、关闭窗口或退出前调用）。
    pub fn flush_dirty_note_if_needed(&mut self) {
        if self.is_active_note_dirty() {
            self.save_active_note_internal(true);
        }
    }

    /// 优雅停止后台工作线程：先冲刷未保存笔记与配置，再发送 `Shutdown` 并 `join` 等待全部落盘。
    pub fn shutdown_worker_gracefully(&mut self) {
        self.flush_dirty_note_if_needed();
        if !self.headless_demo && self.worker_tx.is_some() {
            self.persist_settings();
        }
        if let Some(tx) = self.worker_tx.take() {
            let _ = tx.send(WorkerCmd::Shutdown);
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }

    pub fn save_active_note(&mut self) {
        self.save_active_note_internal(false);
    }

    fn save_active_note_internal(&mut self, silent: bool) {
        if silent && !self.is_active_note_dirty() {
            return;
        }
        let Some(note_id) = self.selected_note_id else {
            return;
        };
        let (title, auto_extract) = self
            .snap
            .notes
            .iter()
            .find(|n| n.id == note_id)
            .map(|n| (n.title.clone(), n.auto_extract_tasks))
            .unwrap_or_else(|| (String::new(), true));
        let (body, fmt) = match self.note_editor_mode {
            crate::state::NoteEditorMode::Wysiwyg => {
                if !silent {
                    self.note_body_draft = self.note_canvas.to_markdown();
                }
                self.source_split_dirty = false;
                (self.note_canvas.to_docxml(), kejian_core::NoteFormat::Docxml)
            }
            crate::state::NoteEditorMode::SourceSplit if !self.source_split_dirty => (
                self.note_canvas.to_docxml(),
                kejian_core::NoteFormat::Docxml,
            ),
            crate::state::NoteEditorMode::SourceSplit => {
                let xml = kejian_notes::engine::markdown_to_docxml(&self.note_body_draft, &title);
                self.note_canvas.dirty = false;
                self.note_canvas.sync_from_note(
                    Some(note_id),
                    &title,
                    &xml,
                    kejian_core::NoteFormat::Docxml,
                );
                self.source_split_dirty = false;
                (xml, kejian_core::NoteFormat::Docxml)
            }
        };
        self.note_save_token = self.note_save_token.wrapping_add(1).max(1);
        let save_token = self.note_save_token;
        self.note_in_flight_save = Some((note_id, save_token));
        if let Some(n) = self.snap.notes.iter_mut().find(|n| n.id == note_id) {
            n.body = body.clone();
            n.format = fmt;
            n.updated_label = "刚刚".into();
        }
        self.note_canvas
            .mark_synced_snapshot(Some(note_id), &title, &body, fmt);
        self.note_canvas.dirty = false;
        self.source_split_dirty = false;
        self.note_last_edit_at = None;
        self.note_last_dirty_sig = self.active_note_edit_sig();
        let has_worker = self.worker_tx.is_some();
        self.send_cmd(WorkerCmd::SaveNote {
            note_id,
            body,
            auto_extract,
            save_token,
            silent,
        });
        if !has_worker {
            self.note_in_flight_save = None;
            let now_hm = chrono::Local::now().format("%H:%M:%S");
            self.note_autosave_status = Some(format!(
                "{} {now_hm}",
                if silent { "已自动保存" } else { "已保存" }
            ));
            if !silent {
                self.push_toast(ToastTone::Success, "笔记已保存（D13 锚点演示同步完成）");
            }
        }
    }

    pub fn set_note_auto_extract(&mut self, note_id: kejian_core::Id, enabled: bool) {
        if let Some(n) = self.snap.notes.iter_mut().find(|n| n.id == note_id) {
            n.auto_extract_tasks = enabled;
        }
        self.send_cmd(WorkerCmd::SetNoteAutoExtract { note_id, enabled });
        if self.worker_tx.is_none() {
            self.push_toast(
                ToastTone::Info,
                if enabled {
                    "已开启本笔记 D13 自动提取"
                } else {
                    "已关闭本笔记 D13 自动提取"
                },
            );
        }
    }

    pub fn toggle_draft_task_line(&mut self, line_no: usize, done: bool) {
        let mut lines: Vec<String> = self.note_body_draft.lines().map(str::to_string).collect();
        if let Some(line) = lines.get_mut(line_no) {
            if done {
                *line = line.replacen("[ ]", "[x]", 1);
            } else {
                *line = line.replacen("[x]", "[ ]", 1).replacen("[X]", "[ ]", 1);
            }
            self.note_body_draft = lines.join("\n");
            self.source_split_dirty = true;
            self.note_canvas.dirty = true;
        }
    }

    pub fn preview_schedule(&mut self) {
        self.send_cmd(WorkerCmd::PreviewSchedule);
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Info, "排班预览已刷新（保留锁定块）");
        }
    }

    pub fn apply_schedule(&mut self) {
        self.send_cmd(WorkerCmd::ApplySchedule);
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Success, "排班预览已应用");
        }
    }

    pub fn pair_remote(&mut self) {
        self.persist_settings();
        let url = self.settings.remote_url.clone();
        let tok = self.settings.remote_token.clone();
        self.send_cmd(WorkerCmd::PairRemote {
            remote_url: url,
            token: tok,
        });
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Info, "演示模式：无后台同步连接");
        }
    }

    pub fn sync_now(&mut self) {
        self.flush_dirty_note_if_needed();
        self.persist_settings();
        let url = self.settings.remote_url.clone();
        let tok = self.settings.remote_token.clone();
        self.send_cmd(WorkerCmd::SyncNow {
            remote_url: url,
            token: tok,
        });
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Info, "演示模式：无后台同步连接");
        }
    }

    pub fn resolve_conflict(&mut self, conflict_id: kejian_core::Id, resolution: kejian_core::Resolution) {
        self.snap.conflicts.retain(|c| c.id != conflict_id);
        if self.selected_conflict_id == Some(conflict_id) {
            self.selected_conflict_id = self.snap.conflicts.first().map(|c| c.id);
        }
        let remote_url = self.settings.remote_url.clone();
        let token = self.settings.remote_token.clone();
        self.send_cmd(WorkerCmd::ResolveConflict {
            conflict_id,
            resolution,
            remote_url,
            token,
        });
        self.refresh_tray();
    }

    pub fn request_export_dialog(&mut self, kind: ExportKind) {
        self.pending_export_kind = Some(kind);
    }

    pub fn start_import(&mut self) {
        let Some(kind) = kejian_import::ImportKind::parse(&self.import_kind_key) else {
            self.push_toast(ToastTone::Danger, "未知的导入格式");
            return;
        };
        let path_str = self.settings.import_source_path.trim().to_string();
        if path_str.is_empty() {
            self.push_toast(ToastTone::Warning, "请先选择导入文件或目录");
            return;
        }
        self.send_cmd(WorkerCmd::RunImport {
            kind,
            path: std::path::PathBuf::from(path_str),
            dry_run: self.import_dry_run,
        });
    }

    pub fn update_timer_policy(&mut self, allow_multi: bool, allow_overlap: bool) {
        if let Some(org) = self
            .snap
            .orgs
            .iter_mut()
            .find(|o| o.id == self.snap.active_org_id)
        {
            org.allow_multiple_running_timers = allow_multi;
            org.allow_overlapping_entries = allow_overlap;
        }
        self.send_cmd(WorkerCmd::UpdateTimerPolicy {
            allow_multiple: allow_multi,
            allow_overlapping: allow_overlap,
        });
    }

    pub fn save_tool_allowlist(&mut self) {
        let allowed_tools: Vec<String> = self
            .snap
            .tool_allows
            .iter()
            .filter(|t| t.auto_allowed && t.risk == kejian_core::RiskLevel::WriteLow)
            .map(|t| t.name.clone())
            .collect();
        self.send_cmd(WorkerCmd::SaveToolAllowlist { allowed_tools });
    }

    pub fn send_ai_prompt(&mut self, prompt: &str) {
        self.snap.ai_messages.push(crate::state::AiMessageVm {
            id: uuid::Uuid::new_v4(),
            role: "user".into(),
            content: prompt.to_string(),
            timestamp: "刚刚".into(),
        });
        let allow: Vec<String> = self
            .snap
            .tool_allows
            .iter()
            .filter(|t| t.auto_allowed && t.risk == kejian_core::RiskLevel::WriteLow)
            .map(|t| t.name.clone())
            .collect();
        self.send_cmd(WorkerCmd::SendAiMessage {
            prompt: prompt.to_string(),
            auto_allow_tools: allow,
        });
    }

    pub fn confirm_selected_ai_actions(&mut self) {
        let mut approved = Vec::new();
        let mut rejected = Vec::new();
        for a in &self.snap.ai_pending {
            if a.checked {
                approved.push(a.id);
            } else {
                rejected.push(a.id);
            }
        }
        let n = approved.len();
        self.snap.ai_pending.clear();
        self.send_cmd(WorkerCmd::DecideAiActions {
            approved_ids: approved,
            rejected_ids: rejected,
        });
        self.push_toast(ToastTone::Success, format!("已提交执行 {n} 项 AI 变更"));
    }

    pub fn reject_all_ai_actions(&mut self) {
        let rejected: Vec<_> = self.snap.ai_pending.iter().map(|a| a.id).collect();
        self.snap.ai_pending.clear();
        self.send_cmd(WorkerCmd::DecideAiActions {
            approved_ids: vec![],
            rejected_ids: rejected,
        });
        self.push_toast(ToastTone::Info, "已拒绝全部待确认 AI 写操作");
    }

    pub fn save_new_provider(&mut self) {
        let name = self.provider_name_draft.trim().to_string();
        let base_url = self.provider_url_draft.trim().to_string();
        let model = self.provider_model_draft.trim().to_string();
        if name.is_empty() || base_url.is_empty() || model.is_empty() {
            self.push_toast(ToastTone::Warning, "请完整填写名称、Base URL 与模型名");
            return;
        }
        let api_key = (!self.provider_key_draft.trim().is_empty())
            .then(|| self.provider_key_draft.trim().to_string());
        self.provider_name_draft.clear();
        self.provider_url_draft.clear();
        self.provider_model_draft.clear();
        self.provider_key_draft.clear();
        self.send_cmd(WorkerCmd::SaveProvider {
            name,
            base_url,
            model,
            api_key,
            enabled: true,
        });
    }

    pub fn apply_hotkey_setting(&mut self) {
        if let Err(e) = crate::hotkey::validate(&self.settings.hotkey) {
            self.push_toast(ToastTone::Danger, e);
            return;
        }
        if let Some(ref mut mgr) = self.hotkeys {
            mgr.rebind(&self.settings.hotkey);
        }
        self.refresh_tray();
        self.push_toast(ToastTone::Success, format!("已更新全局热键：{}", self.settings.hotkey));
    }

    pub fn copy_to_clipboard(&mut self, text: &str, ok_msg: &str) {
        match worker::copy_text(text) {
            Ok(()) => self.push_toast(ToastTone::Success, ok_msg),
            Err(e) => self.push_toast(ToastTone::Danger, e),
        }
    }

    fn refresh_tray(&self) {
        if let Some(ref tray) = self.tray {
            crate::tray::refresh(
                tray,
                &self.settings.hotkey,
                self.snap.running_timers.len(),
                self.snap.conflicts.len(),
            );
        }
    }

    fn poll_file_dialogs_unconditionally(&mut self, ui: &mut Ui<'_>) {
        // 若其他视图触发了导出请求，在本帧弹出对应原生文件对话框
        if let Some(kind) = self.pending_export_kind.take() {
            match kind {
                ExportKind::SolidtimeZip => ui.show_file_dialog(
                    "save_export_zip",
                    FileDialog::save_file()
                        .title("导出 Solidtime 兼容 ZIP")
                        .file_name("kejian-export.zip"),
                ),
                ExportKind::Csv => ui.show_file_dialog(
                    "save_export_csv",
                    FileDialog::save_file()
                        .title("导出工时明细 CSV")
                        .file_name("kejian-time-entries.csv"),
                ),
                ExportKind::MdDir => ui.show_file_dialog(
                    "pick_export_md_dir",
                    FileDialog::open_folder().title("选择 Markdown 导出目录"),
                ),
                ExportKind::Proj => ui.show_file_dialog(
                    "save_export_proj",
                    FileDialog::save_file()
                        .title("导出排班 .proj 文件")
                        .file_name("kejian-schedule.proj"),
                ),
            }
        }

        if std::mem::take(&mut self.pending_image_insert) {
            ui.show_file_dialog(
                "kejian-note-image",
                FileDialog::open_file()
                    .title("插入图片")
                    .filter("图片", &["png", "jpg", "jpeg", "webp", "gif"]),
            );
        }

        // 每帧顶层无条件轮询全部 FileDialog 结果（绝不嵌套在 if button 中！）
        let picked_image = ui
            .file_dialog_result("kejian-note-image")
            .and_then(|paths| paths.first().cloned());
        if let Some(p) = picked_image {
            self.handle_picked_note_image(p);
        }
        if let Some(paths) = ui.file_dialog_result("pick_import_file")
            && let Some(p) = paths.first()
        {
            self.settings.import_source_path = p.to_string_lossy().into_owned();
            self.settings.import_source_autofilled = true;
            self.persist_settings();
        }
        if let Some(paths) = ui.file_dialog_result("pick_import_dir")
            && let Some(p) = paths.first()
        {
            self.settings.import_source_path = p.to_string_lossy().into_owned();
            self.settings.import_source_autofilled = true;
            self.persist_settings();
        }
        if let Some(paths) = ui.file_dialog_result("save_export_zip")
            && let Some(p) = paths.first().cloned()
        {
            self.send_cmd(WorkerCmd::RunExport {
                kind: ExportKind::SolidtimeZip,
                out_path: p,
            });
        }
        if let Some(paths) = ui.file_dialog_result("save_export_csv")
            && let Some(p) = paths.first().cloned()
        {
            self.send_cmd(WorkerCmd::RunExport {
                kind: ExportKind::Csv,
                out_path: p,
            });
        }
        if let Some(paths) = ui.file_dialog_result("pick_export_md_dir")
            && let Some(p) = paths.first().cloned()
        {
            self.send_cmd(WorkerCmd::RunExport {
                kind: ExportKind::MdDir,
                out_path: p,
            });
        }
        if let Some(paths) = ui.file_dialog_result("save_export_proj")
            && let Some(p) = paths.first().cloned()
        {
            self.send_cmd(WorkerCmd::RunExport {
                kind: ExportKind::Proj,
                out_path: p,
            });
        }
    }

    fn drain_toasts(&mut self, ui: &mut Ui<'_>) {
        let toasts: Vec<_> = self.pending_toasts.drain(..).collect();
        for (tone, text) in toasts {
            match tone {
                ToastTone::Info => {
                    ui.toast(text);
                }
                ToastTone::Success => {
                    ui.toast(text).success();
                }
                ToastTone::Warning => {
                    ui.toast(text).warning();
                }
                ToastTone::Danger => {
                    ui.toast(text).danger();
                }
            }
        }
    }

    /// 渲染顶部紧凑 Header（D6：无左侧边栏；组织切换 + 8 Tab + Quick Capture + 运行中计时胶囊 + 冲突徽章 + 折叠右栏）。
    fn render_header(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let surface = t.surface;
        let border = t.border;
        let accent = t.accent;
        let danger = t.danger;
        let success = t.success;

        let org_opts: Vec<(kejian_core::Id, String)> = self
            .snap
            .orgs
            .iter()
            .map(|o| (o.id, o.name.clone()))
            .collect();
        let mut org_sel = self.snap.active_org_id;
        let mut switch_org_to = None;
        let mut submitted_quick = false;
        let mut clear_quick = false;
        let mut stop_all = false;
        let mut stop_one: Option<kejian_core::Id> = None;
        let mut start_quick = false;
        let mut open_palette = false;
        let mut trigger_sync = false;
        let mut toggle_theme = false;
        let mut jump_conflicts = false;
        let mut jump_timeline = false;
        let mut ctx_menu_active = false;
        let focus_quick = std::mem::take(&mut self.quick_capture_focus_req);
        let quick_preview = {
            let trimmed = self.quick_capture_draft.trim();
            if trimmed.is_empty() {
                None
            } else {
                let local_now = chrono::Local::now();
                let ctx = kejian_core::short_syntax::ParseContext::new(
                    local_now.date_naive(),
                    chrono::Utc::now(),
                    *local_now.offset(),
                );
                Some(kejian_core::short_syntax::parse(trimmed, &ctx))
            }
        };

        ui.column().w_fill().bg(surface).children(|ui| {
            // 第一行：品牌 + 组织切换 + 快速录入 + 命令面板 + 计时胶囊 + 同步徽章 + 主题/右栏开关
            ui.row()
                .w_fill()
                .px(14)
                .py(8)
                .gap(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        brand_logo(ui, 26.0);
                        ui.text(crate::platform::app_display_name())
                            .text_size(16)
                            .font_bold();
                        if !org_opts.is_empty()
                            && ui.select(&mut org_sel, &org_opts).small().w(188).changed()
                        {
                            switch_org_to = Some(org_sel);
                        }
                    });

                    // 全局自然语言快速录入框
                    ui.row().w(Sizing::FILL).gap(6).items_center().children(|ui| {
                        let resp = ui
                            .text_input(&mut self.quick_capture_draft)
                            .placeholder("快速录入 (⌘L)：+项目 #tag 30m @今天 !周五 / @time 09:00-10:30 …")
                            .icon(IconName::Zap)
                            .small()
                            .w_fill()
                            .response();
                        self.header_text_focused = resp.focused();
                        if focus_quick {
                            ui.focus(&resp);
                        }
                        if resp.submitted() {
                            submitted_quick = true;
                        }
                        if !self.quick_capture_draft.trim().is_empty()
                            && ui.button("录入").primary().small().clicked()
                        {
                            submitted_quick = true;
                        }
                        if ui
                            .button("")
                            .ghost()
                            .small()
                            .icon(IconName::Help)
                            .icon_only()
                            .tooltip("Short Syntax 与快捷键速查 (⌘/)")
                            .clicked()
                        {
                            self.show_help_modal = true;
                        }
                    });

                    // 右侧状态胶囊组
                    ui.row().gap(6).items_center().children(|ui| {
                        if ui
                            .button("⌘K")
                            .outline()
                            .small()
                            .icon(IconName::Search)
                            .tooltip("命令面板与快速跳转 (⌘K / ⌘P)")
                            .clicked()
                        {
                            open_palette = true;
                        }

                        let running_n = self.snap.running_timers.len();
                        if running_n > 0 {
                            let first_elapsed = self.snap.running_timers[0].elapsed_secs;
                            let timers_snapshot: Vec<(kejian_core::Id, String)> = self
                                .snap
                                .running_timers
                                .iter()
                                .map(|tm| (tm.id, tm.title.clone()))
                                .collect();
                            let resp = ui
                                .button(format!(
                                    "{running_n} ⏱ {}",
                                    crate::theme::fmt_hms(first_elapsed)
                                ))
                                .danger()
                                .small()
                                .tooltip("点击停止全部运行中计时器；右键可单独停止")
                                .response();
                            if resp.clicked() {
                                stop_all = true;
                            }
                            ui.context_menu(&resp).children(|ui| {
                                ctx_menu_active = true;
                                for (tid, ttitle) in &timers_snapshot {
                                    ui.key(*tid, |ui| {
                                        if ui.menu_item(format!("停止：{ttitle}")).clicked() {
                                            stop_one = Some(*tid);
                                        }
                                    });
                                }
                                ui.menu_separator();
                                if ui.menu_item("前往时间轴").clicked() {
                                    jump_timeline = true;
                                }
                                if ui.menu_item("停止全部计时器").danger().clicked() {
                                    stop_all = true;
                                }
                            });
                        } else if ui
                            .button("▶ 计时")
                            .outline()
                            .small()
                            .tooltip("一键开始专注计时")
                            .clicked()
                        {
                            start_quick = true;
                        }

                        let conflict_n = self.snap.conflicts.len();
                        if conflict_n > 0 {
                            if ui
                                .button(format!("⚠ {conflict_n} 冲突"))
                                .outline()
                                .small()
                                .tooltip("跳转同步与冲突裁决器")
                                .clicked()
                            {
                                jump_conflicts = true;
                            }
                            let _ = danger;
                        } else if ui
                            .button("↻ 已同步")
                            .ghost()
                            .small()
                            .icon(IconName::Refresh)
                            .tooltip("点击立即双向同步")
                            .clicked()
                        {
                            trigger_sync = true;
                            let _ = success;
                        }

                        if ui
                            .button("")
                            .ghost()
                            .small()
                            .icon(if self.settings.dark_mode {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            })
                            .icon_only()
                            .tooltip("切换明/暗主题")
                            .clicked()
                        {
                            toggle_theme = true;
                        }
                        if ui
                            .button("")
                            .ghost()
                            .small()
                            .icon(if self.right_panel_open {
                                IconName::PanelRight
                            } else {
                                IconName::PanelRightCollapsed
                            })
                            .icon_only()
                            .tooltip("折叠/展开右侧上下文面板 (⌘⇧\\)")
                            .clicked()
                        {
                            self.right_panel_open = !self.right_panel_open;
                        }
                    });
                });

            // 实时 Short Syntax 解析预览条（输入非空时出现）
            if let Some(ref parsed) = quick_preview {
                ui.row()
                    .w_fill()
                    .px(14)
                    .py(4)
                    .gap(6)
                    .items_center()
                    .bg(t.muted.alpha(0.65))
                    .children(|ui| {
                        if parsed.time.is_some() {
                            ui.badge("工时记录").tone(Tone::Success);
                        } else {
                            ui.badge("新建任务").tone(Tone::Accent);
                        }
                        let title_preview = if parsed.title.trim().is_empty() {
                            "（回车提交）"
                        } else {
                            parsed.title.trim()
                        };
                        ui.text(title_preview).text_sm().font_medium().truncate();
                        if let Some(ref proj) = parsed.project {
                            ui.badge(format!("+{proj}")).primary();
                        }
                        if let Some(est) = parsed.estimate_minutes {
                            ui.badge(format!("估时 {est}m")).tone(Tone::Neutral);
                        }
                        if let Some(d) = parsed.date {
                            ui.badge(format!("@{}", d.format("%m/%d"))).tone(Tone::Neutral);
                        }
                        if let Some(dl) = parsed.deadline {
                            ui.badge(format!("!{}", dl.format("%m/%d"))).tone(Tone::Warning);
                        }
                        for tg in parsed.tags.iter().take(3) {
                            ui.key(tg.as_str(), |ui| {
                                ui.badge(format!("#{tg}")).tone(Tone::Neutral);
                            });
                        }
                        ui.spacer();
                        if ui.button("清空").ghost().small().clicked() {
                            clear_quick = true;
                        }
                    });
            }

            divider_h(ui, border.alpha(0.6));

            // 第二行：8 模块顶栏 Tab 条（每项包 ui.key）
            ui.row()
                .w_fill()
                .px(14)
                .py(5)
                .gap(4)
                .items_center()
                .children(|ui| {
                    for (idx, tab) in Tab::ALL.into_iter().enumerate() {
                        let sel = self.active_tab == tab;
                        ui.key(tab.label(), |ui| {
                            let badge = match tab {
                                Tab::SyncConflicts if !self.snap.conflicts.is_empty() => {
                                    format!(" ({})", self.snap.conflicts.len())
                                }
                                Tab::Ai if !self.snap.ai_pending.is_empty() => {
                                    format!(" ({})", self.snap.ai_pending.len())
                                }
                                Tab::Tasks => {
                                    let inbox_n = self
                                        .snap
                                        .tasks
                                        .iter()
                                        .filter(|x| {
                                            x.project_id.is_none()
                                                && x.status != kejian_core::TaskStatus::Done
                                        })
                                        .count();
                                    if inbox_n > 0 {
                                        format!(" ({inbox_n})")
                                    } else {
                                        String::new()
                                    }
                                }
                                _ => String::new(),
                            };
                            let text = format!("{}{badge}", tab.label());
                            let btn = ui
                                .button(text)
                                .tooltip(format!("{} (Alt+{})", tab.label(), idx + 1));
                            let clicked = if sel {
                                btn.primary().small().clicked()
                            } else {
                                btn.ghost().small().clicked()
                            };
                            if clicked {
                                self.active_tab = tab;
                            }
                        });
                    }
                    ui.spacer();
                    ui.text(&self.snap.user_name).text_sm().muted();
                    let _ = accent;
                });

            divider_h(ui, border);
        });

        self.context_menu_open_this_frame |= ctx_menu_active;

        if let Some(oid) = switch_org_to {
            self.switch_org(oid);
        }
        if clear_quick {
            self.quick_capture_draft.clear();
        }
        if submitted_quick {
            let raw = std::mem::take(&mut self.quick_capture_draft);
            self.submit_quick_capture(&raw);
        }
        if open_palette {
            self.show_command_palette = true;
            self.palette_query.clear();
            self.palette_selected_idx = 0;
        }
        if start_quick {
            self.start_quick_timer("专注计时");
        }
        if let Some(tid) = stop_one {
            self.stop_timer(tid);
        } else if stop_all {
            self.stop_all_timers();
        }
        if trigger_sync {
            self.sync_now();
        }
        if jump_timeline {
            self.active_tab = Tab::Timeline;
        }
        if jump_conflicts {
            self.active_tab = Tab::SyncConflicts;
        }
        if toggle_theme {
            self.settings.dark_mode = !self.settings.dark_mode;
            self.persist_settings();
        }
    }

    fn handle_app_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::SnapshotLoaded(snap) => {
                let prev_note = self.selected_note_id;
                let prev_task = self.selected_task_id;
                let prev_conflict = self.selected_conflict_id;
                self.snap = *snap;
                // 应用一次性自动回填守卫（若 DB 有远端 URL 则首次填入）
                if !self.snap.sync_status.remote_url.is_empty() {
                    let mut dummy_auto = !self.settings.remote_url.is_empty();
                    config::apply_autofill_guard(
                        &mut self.settings.remote_url,
                        &mut dummy_auto,
                        &self.snap.sync_status.remote_url,
                    );
                }
                // 新出现的文件夹默认展开一次（保留用户手动折叠态）
                for n in &self.snap.notes {
                    if n.is_folder && self.known_note_folder_ids.insert(n.id) {
                        self.expanded_note_folders.insert(n.id);
                    }
                }
                if self
                    .selected_folder_id
                    .is_some_and(|fid| !self.snap.notes.iter().any(|n| n.id == fid && n.is_folder))
                {
                    self.selected_folder_id = None;
                }
                self.open_note_tabs
                    .retain(|id| self.snap.notes.iter().any(|n| n.id == *id && !n.is_folder));
                if prev_note.is_none_or(|id| {
                    !self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
                }) {
                    if let Some(first) = self.snap.notes.iter().find(|n| !n.is_folder) {
                        self.selected_note_id = Some(first.id);
                        if !self.open_note_tabs.contains(&first.id) {
                            self.open_note_tabs.push(first.id);
                        }
                        self.note_body_draft = kejian_notes::engine::doc_to_markdown(
                            &first.body,
                            &first.title,
                            first.format,
                        );
                        self.source_split_dirty = false;
                        self.note_canvas.sync_from_note(
                            Some(first.id),
                            &first.title,
                            &first.body,
                            first.format,
                        );
                        self.note_canvas.open_block_menu = None;
                        self.note_canvas.slash_selected_idx = 0;
                    } else {
                        self.selected_note_id = None;
                        self.note_body_draft.clear();
                        self.source_split_dirty = false;
                        self.note_canvas.sync_from_note(
                            None,
                            "",
                            "",
                            kejian_core::NoteFormat::Markdown,
                        );
                    }
                } else if let Some(sel_id) = self.selected_note_id
                    && let Some(note) = self
                        .snap
                        .notes
                        .iter()
                        .find(|n| n.id == sel_id && !n.is_folder)
                    && !self.is_active_note_dirty()
                    && !self.note_in_flight_save.is_some_and(|(id, _)| id == sel_id)
                    && (self.note_canvas.note_id != Some(sel_id)
                        || !self.note_canvas.matches_loaded_snapshot(
                            Some(sel_id),
                            &note.title,
                            &note.body,
                            note.format,
                        ))
                {
                    if self.note_editor_mode == crate::state::NoteEditorMode::Wysiwyg
                        || self.note_canvas.note_id != Some(sel_id)
                    {
                        self.note_body_draft = kejian_notes::engine::doc_to_markdown(
                            &note.body,
                            &note.title,
                            note.format,
                        );
                        self.source_split_dirty = false;
                    }
                    self.note_canvas.sync_from_note(
                        Some(sel_id),
                        &note.title,
                        &note.body,
                        note.format,
                    );
                    self.note_canvas.open_block_menu = None;
                    self.note_canvas.slash_selected_idx = 0;
                }
                if prev_task.is_none_or(|id| !self.snap.tasks.iter().any(|t| t.id == id)) {
                    self.selected_task_id = self.snap.tasks.first().map(|t| t.id);
                }
                if prev_conflict.is_none_or(|id| !self.snap.conflicts.iter().any(|c| c.id == id)) {
                    self.selected_conflict_id = self.snap.conflicts.first().map(|c| c.id);
                }
                self.refresh_tray();
            }
            AppMsg::Toast { tone, text } => self.push_toast(tone, text),
            AppMsg::ImportFinished(summary) => {
                let msg = format!(
                    "导入 [{}] 完成：项目 +{} 任务 +{} 工时 +{} 笔记 +{} 跳过 {}",
                    summary.kind,
                    summary.projects_created,
                    summary.tasks_created,
                    summary.time_entries_created,
                    summary.notes_created,
                    summary.skipped_existing
                );
                self.last_import_summary = Some(summary);
                self.push_toast(ToastTone::Success, msg);
            }
            AppMsg::ExportFinished { path, summary } => {
                self.push_toast(ToastTone::Success, format!("{summary} → {path}"));
            }
            AppMsg::SyncFinished { message, ok } => {
                if ok {
                    self.note_canvas.clear_missing_image_cache();
                }
                self.push_toast(
                    if ok { ToastTone::Success } else { ToastTone::Danger },
                    message.clone(),
                );
                if let Some(ref n) = self.notifier {
                    n.send("sync", "刻简 同步结果", &message);
                }
            }
            AppMsg::RemoteBound { org_id } => {
                self.snap.active_org_id = org_id;
                self.settings.active_org_id = Some(org_id);
                self.persist_settings();
            }
            AppMsg::ConflictResolved(_id) => {
                self.refresh_tray();
            }
            AppMsg::NoteSaved {
                note_id,
                new_body,
                created_count,
                save_token,
                silent,
            } => {
                let is_authoritative = save_token == 0;
                let is_current_in_flight =
                    is_authoritative || self.note_in_flight_save == Some((note_id, save_token));
                if self.note_in_flight_save == Some((note_id, save_token))
                    || (is_authoritative
                        && self.note_in_flight_save.is_some_and(|(id, _)| id == note_id))
                {
                    self.note_in_flight_save = None;
                }
                let still_clean_same_note = self.selected_note_id == Some(note_id)
                    && (is_authoritative || (!self.is_active_note_dirty() && is_current_in_flight));
                let is_xml = kejian_notes::engine::looks_like_docxml(&new_body);
                let mut saved_fmt = kejian_core::NoteFormat::Docxml;
                let mut title = String::new();
                if self.selected_note_id != Some(note_id) || still_clean_same_note {
                    if let Some(n) = self.snap.notes.iter_mut().find(|n| n.id == note_id) {
                        n.body = new_body.clone();
                        if is_xml {
                            n.format = kejian_core::NoteFormat::Docxml;
                        }
                        saved_fmt = n.format;
                        title = n.title.clone();
                    }
                }
                if still_clean_same_note {
                    let should_resync_canvas = created_count > 0
                        || (!silent
                            && !self.note_canvas.matches_loaded_snapshot(
                                Some(note_id),
                                &title,
                                &new_body,
                                saved_fmt,
                            ));
                    if should_resync_canvas {
                        self.note_body_draft =
                            kejian_notes::engine::doc_to_markdown(&new_body, &title, saved_fmt);
                        self.source_split_dirty = false;
                        self.note_canvas.dirty = false;
                        self.note_canvas
                            .sync_from_note(Some(note_id), &title, &new_body, saved_fmt);
                        self.note_canvas.dirty = false;
                        self.note_canvas.open_block_menu = None;
                        self.note_canvas.slash_selected_idx = 0;
                    } else {
                        self.note_canvas
                            .mark_synced_snapshot(Some(note_id), &title, &new_body, saved_fmt);
                    }
                }
                let now_hm = chrono::Local::now().format("%H:%M:%S");
                self.note_autosave_status = Some(format!(
                    "{} {now_hm}",
                    if silent { "已自动保存" } else { "已保存" }
                ));
                if !silent {
                    self.push_toast(
                        ToastTone::Success,
                        format!("笔记已保存（D13 新同步 {created_count} 项实体）"),
                    );
                } else if created_count > 0 {
                    self.push_toast(
                        ToastTone::Info,
                        format!("已自动保存并提取 {created_count} 项 D13 实体"),
                    );
                }
            }
            AppMsg::NoteSaveFailed {
                note_id,
                save_token,
                error,
            } => {
                if self.note_in_flight_save == Some((note_id, save_token)) {
                    self.note_in_flight_save = None;
                }
                if self.selected_note_id == Some(note_id) {
                    self.note_canvas.dirty = true;
                }
                self.push_toast(ToastTone::Danger, format!("笔记保存失败：{error}"));
            }
            AppMsg::NoteCreated { note_id, is_folder } => {
                if is_folder {
                    self.expanded_note_folders.insert(note_id);
                    self.selected_folder_id = Some(note_id);
                } else {
                    self.selected_note_id = Some(note_id);
                    if !self.open_note_tabs.contains(&note_id) {
                        self.open_note_tabs.push(note_id);
                    }
                }
            }
            AppMsg::NoteImageSaved { url, caption } => {
                self.note_canvas
                    .insert_uploaded_image(&url, caption.as_deref());
                self.note_body_draft = self.note_canvas.to_markdown();
                self.source_split_dirty = false;
                self.note_canvas.dirty = true;
                self.note_canvas.invalidate_layout();
            }
            AppMsg::AiReply { text } => {
                self.snap.ai_messages.push(crate::state::AiMessageVm {
                    id: uuid::Uuid::new_v4(),
                    role: "assistant".into(),
                    content: text,
                    timestamp: "刚刚".into(),
                });
            }
            AppMsg::Error(err) => {
                self.push_toast(ToastTone::Danger, err);
            }
        }
    }
}

impl App for KejianApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // 每帧同步明暗主题与紧凑密度
        let theme = build_theme(
            self.settings.dark_mode,
            self.settings.accent_seed,
            self.settings.compact,
        );
        ui.set_theme(theme);
        ui.set_toast_position(ToastPosition::BottomRight);

        // 记录有效窗口尺寸供关窗持久化
        let ws = ui.window_size();
        if ws.0.is_finite()
            && ws.1.is_finite()
            && ws.0 >= MIN_WIN.0
            && ws.1 >= MIN_WIN.1
            && ws.0 <= 3840.0
            && ws.1 <= 2400.0
        {
            self.last_window_size = Some(ws);
        }

        // 跨平台关闭窗口快捷键（macOS ⌘W / Windows & Linux Alt+F4），必须走 ui.request_close()
        crate::platform::handle_close_window_shortcut(ui);

        // 无条件轮询原生文件对话框回调（红线：严禁嵌套在按钮 if 分支内！）
        self.poll_file_dialogs_unconditionally(ui);

        // 排空后台推送的 Toast 队列
        self.drain_toasts(ui);

        // 绘制弹窗前捕获是否有弹窗打开，防止 Esc 顺带隐藏主窗！
        let modal_was_open = views::modals::any_open(ui);
        self.context_menu_was_open = self.context_menu_open_this_frame;
        self.context_menu_open_this_frame = false;

        let t = ui.theme();
        let bg = t.background;
        let surface = t.surface;
        let border = t.border;

        // 纯两栏式工作台壳层（D6：顶栏 + 左主工作区 + 右侧可折叠上下文面板，无永久左侧边栏）
        ui.column().fill().bg(bg).children(|ui| {
            self.render_header(ui);

            ui.row().fill().children(|ui| {
                // 仅在「笔记」视图显示左侧文件夹树边栏
                if self.active_tab == Tab::Notes && self.notes_sidebar_open {
                    views::notes::render_left_sidebar(self, ui);
                    divider_v(ui, border);
                }

                // 主工作区
                ui.scroll().fill().children(|ui| {
                    ui.column().w_fill().p(16).gap(12).children(|ui| match self.active_tab {
                        Tab::Timeline => views::timeline::render_main(self, ui),
                        Tab::Tasks => views::tasks::render_main(self, ui),
                        Tab::Schedule => views::schedule::render_main(self, ui),
                        Tab::Notes => views::notes::render_main(self, ui),
                        Tab::Reports => views::reports::render_main(self, ui),
                        Tab::Ai => views::ai::render_main(self, ui),
                        Tab::SyncConflicts => views::sync_conflicts::render_main(self, ui),
                        Tab::Settings => views::settings::render_main(self, ui),
                    });
                });

                // 右侧可折叠上下文面板
                if self.right_panel_open {
                    divider_v(ui, border);
                    ui.container(Style::column().w(332).h_fill().bg(surface))
                        .children(|ui| {
                            ui.scroll().fill().children(|ui| {
                                ui.column().w_fill().p(14).gap(10).children(|ui| {
                                    match self.active_tab {
                                        Tab::Timeline => views::timeline::render_right(self, ui),
                                        Tab::Tasks => views::tasks::render_right(self, ui),
                                        Tab::Schedule => views::schedule::render_right(self, ui),
                                        Tab::Notes => views::notes::render_right(self, ui),
                                        Tab::Reports => views::reports::render_right(self, ui),
                                        Tab::Ai => views::ai::render_right(self, ui),
                                        Tab::SyncConflicts => {
                                            views::sync_conflicts::render_right(self, ui)
                                        }
                                        Tab::Settings => views::settings::render_right(self, ui),
                                    }
                                });
                            });
                        });
                }
            });
        });

        // 统一收口渲染全部模态框
        views::modals::render_all(self, ui);

        self.track_note_edit_activity();

        if self.pending_image_insert {
            ui.request_repaint();
        }

        // Esc 守卫：仅当弹窗、树内联输入与富文本浮层均未打开时，才允许 Esc 触发关闭主窗至托盘
        let modal_is_open = views::modals::any_open(ui);

        // 全局键盘快捷键（模态框打开期间屏蔽，避免误切页面或触发保存）
        if !modal_was_open && !modal_is_open {
            if ui.shortcut_pressed(Shortcut::command('k'))
                || ui.shortcut_pressed(Shortcut::command('p'))
            {
                self.show_command_palette = true;
                self.palette_query.clear();
                self.palette_selected_idx = 0;
            } else if ui.shortcut_pressed(Shortcut::command('l')) {
                self.quick_capture_focus_req = true;
            } else if ui.shortcut_pressed(Shortcut::command('\\').shift()) {
                self.right_panel_open = !self.right_panel_open;
            } else if ui.shortcut_pressed(Shortcut::command('\\')) && self.active_tab == Tab::Notes
            {
                self.notes_sidebar_open = !self.notes_sidebar_open;
            } else if ui.shortcut_pressed(Shortcut::command('n'))
                && self.active_tab == Tab::Notes
                && !self.note_read_only
            {
                self.create_note_in_folder(self.selected_folder_id);
            } else if ui.shortcut_pressed(Shortcut::command('s'))
                && self.active_tab == Tab::Notes
                && !self.note_canvas.is_focused()
            {
                self.save_active_note();
            } else if ui.shortcut_pressed(Shortcut::command('f')) && self.active_tab == Tab::Notes {
                self.note_find_open = true;
                self.note_find_focus_req = true;
            } else if ui.shortcut_pressed(Shortcut::command('/')) {
                self.show_help_modal = true;
            } else {
                const TAB_KEYS: [(char, Tab); 8] = [
                    ('1', Tab::Timeline),
                    ('2', Tab::Tasks),
                    ('3', Tab::Schedule),
                    ('4', Tab::Notes),
                    ('5', Tab::Reports),
                    ('6', Tab::Ai),
                    ('7', Tab::SyncConflicts),
                    ('8', Tab::Settings),
                ];
                for (ch, tab) in TAB_KEYS {
                    if ui.shortcut_pressed(Shortcut::new(ch).alt()) {
                        self.active_tab = tab;
                        break;
                    }
                }
                if self.active_tab == Tab::Timeline
                    && !self.header_text_focused
                    && !self.timeline_text_focused
                {
                    if ui.key_pressed(Key::Left) {
                        self.timeline_shift_period(-1);
                    } else if ui.key_pressed(Key::Right) {
                        self.timeline_shift_period(1);
                    } else if ui.shortcut_pressed(Shortcut::new('t')) {
                        self.timeline_jump_today();
                    } else if ui.shortcut_pressed(Shortcut::new('d')) {
                        self.timeline_range = TimelineRange::Day;
                    } else if ui.shortcut_pressed(Shortcut::new('w')) {
                        self.timeline_range = TimelineRange::Week;
                    } else if ui.shortcut_pressed(Shortcut::new('n')) {
                        use chrono::Timelike;
                        let now = chrono::Local::now();
                        let now_m = (now.hour() * 60 + now.minute()) as i32;
                        let date = self.timeline_anchor_date;
                        let now_opt = (date == now.date_naive()).then_some(now_m);
                        let (s, e) = crate::timeline_canvas::find_gap_around(
                            &self.snap.timeline_blocks,
                            date,
                            now_m,
                            now_opt,
                        );
                        self.open_create_time_record_modal(date, s, e, false);
                    } else if ui.shortcut_pressed(Shortcut::new('r')) {
                        self.toggle_primary_timer();
                    } else if ui.shortcut_pressed(Shortcut::new('='))
                        || ui.shortcut_pressed(Shortcut::new('+').shift())
                        || ui.shortcut_pressed(Shortcut::new('+'))
                    {
                        self.timeline_canvas.zoom_around(1.25, 0.5);
                    } else if ui.shortcut_pressed(Shortcut::new('-')) {
                        self.timeline_canvas.zoom_around(0.8, 0.5);
                    } else if ui.shortcut_pressed(Shortcut::new('0')) {
                        self.timeline_canvas.fit_workday();
                    }
                }
            }
        }

        let esc_pressed = ui.key_pressed(Key::Escape);
        if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.adding_task_in_project.is_some()
        {
            self.adding_task_in_project = None;
            self.project_task_draft.clear();
        } else if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.renaming_note_inline.is_some()
        {
            self.renaming_note_inline = None;
            self.renaming_note_draft.clear();
        } else if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.note_tree_inline_op.is_some()
        {
            self.note_tree_inline_op = None;
            self.note_tree_inline_draft.clear();
        } else if esc_pressed && !modal_was_open && !modal_is_open && self.editing_equation.is_some()
        {
            self.editing_equation = None;
        } else if esc_pressed && !modal_was_open && !modal_is_open && self.editing_db_cell.is_some()
        {
            self.editing_db_cell = None;
        } else if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.inspecting_db_block.is_some()
        {
            self.inspecting_db_block = None;
        } else if esc_pressed && !modal_was_open && !modal_is_open && self.show_page_style_picker {
            self.show_page_style_picker = false;
        } else if esc_pressed && !modal_was_open && !modal_is_open && self.note_find_open {
            self.note_find_open = false;
            self.note_replace_open = false;
            self.note_canvas.set_find_highlight("", 0);
        } else if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.note_canvas.has_active_popover()
        {
            self.note_canvas.dismiss_popovers();
        } else if esc_pressed && !modal_was_open && !modal_is_open && self.note_focus_mode {
            self.toggle_note_focus_mode();
        } else if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.active_tab == Tab::Timeline
            && self.timeline_canvas.cancel_drag_or_selection()
        {
            // 已取消时间轴拖拽或选中态，不触发隐藏主窗
        } else if should_escape_hide_window(modal_was_open, modal_is_open, esc_pressed)
            && !self.context_menu_was_open
            && !self.context_menu_open_this_frame
            && !self.headless_demo
            && self.settings.close_to_tray
            && self.tray.is_some()
        {
            ui.request_close();
        }
    }

    fn paint(&mut self, tag: u32, frame: &mut cpui::Frame<'_>, rect: cpui::Rect) {
        let theme = build_theme(
            self.settings.dark_mode,
            self.settings.accent_seed,
            self.settings.compact,
        );
        if tag == crate::rich_canvas::NOTE_CANVAS_TAG {
            self.note_canvas
                .paint(frame, rect, &theme, self.settings.dark_mode);
        } else if tag == crate::timeline_canvas::TIMELINE_CANVAS_TAG {
            self.timeline_canvas
                .paint(frame, rect, &theme, self.settings.dark_mode);
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == Window::MAIN {
            self.on_main_window_closed();
        }
        true
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if self.headless_demo {
            return;
        }

        let waker = app.waker();

        // 懒初始化 UiBus + 后台 Tokio 工作线程
        if self.bus.is_none() {
            let bus = UiBus::new(self.tx_msg.clone(), waker.clone());
            let (worker_tx, worker_handle) = worker::spawn_worker(bus.clone());
            let _ = worker_tx.send(WorkerCmd::ConnectAndLoad {
                database_url: self.settings.database_url(),
                active_org_id: self.settings.active_org_id,
            });
            let _ = worker_tx.send(WorkerCmd::ConfigureAutoSync {
                remote_url: self.settings.remote_url.clone(),
                token: self.settings.remote_token.clone(),
                interval_secs: self.settings.auto_sync_secs,
            });
            self.bus = Some(bus);
            self.worker_tx = Some(worker_tx);
            self.worker_handle = Some(worker_handle);
        }

        // 懒初始化 SingleInstance 唤醒
        if let Some(ref inst) = self.instance {
            inst.wake_with(waker.clone());
            let acts: Vec<_> = inst.activations().collect();
            if let Some(last) = acts.last() {
                self.reopen_main = true;
                self.reopen_token = last.activation_token().map(str::to_owned);
            }
        }

        // 懒初始化系统托盘
        if !self.tray_tried {
            self.tray_tried = true;
            if let Ok(tray) = crate::tray::create(
                waker.clone(),
                self.settings.accent_seed,
                &self.settings.hotkey,
                self.snap.running_timers.len(),
                self.snap.conflicts.len(),
            ) {
                self.tray = Some(tray);
            }
        }

        // 懒初始化全局热键
        if self.hotkeys.is_none() {
            self.hotkeys = Some(HotkeyManager::init(waker.clone(), &self.settings.hotkey));
        }

        // 懒初始化原生桌面通知
        if self.notifier.is_none() {
            self.notifier = Some(Notifier::init(waker, self.settings.notify_enabled));
        }

        // 消费后台消息（显式处理工作线程异常断开，避免静默冻结旧快照）
        loop {
            match self.rx_msg.try_recv() {
                Ok(msg) => self.handle_app_msg(msg),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if !self.worker_disconnected && !self.headless_demo {
                        self.worker_disconnected = true;
                        self.worker_tx = None;
                        self.push_toast(
                            ToastTone::Danger,
                            "后台工作线程已断开，请重启应用以防数据不同步",
                        );
                    }
                    break;
                }
            }
        }

        // 防抖静默自动保存（输入停顿 1.5s 且不在 IME 组合态时触发）
        self.maybe_trigger_note_autosave();

        // 消费托盘事件
        let tray_events: Vec<TrayEvent> = self
            .tray
            .iter()
            .flat_map(Tray::events)
            .collect();
        for ev in tray_events {
            match ev {
                TrayEvent::Clicked => {
                    self.reopen_main = true;
                }
                TrayEvent::Menu(id) => match id.as_str() {
                    crate::tray::ID_SHOW => {
                        self.reopen_main = true;
                    }
                    crate::tray::ID_QUICK_CAPTURE => {
                        self.reopen_main = true;
                        self.active_tab = Tab::Tasks;
                    }
                    crate::tray::ID_STOP_ALL => self.stop_all_timers(),
                    crate::tray::ID_SYNC_NOW => self.sync_now(),
                    crate::tray::ID_CONFLICTS => {
                        self.reopen_main = true;
                        self.active_tab = Tab::SyncConflicts;
                    }
                    crate::tray::ID_QUIT => self.should_quit = true,
                    _ => {}
                },
                _ => {}
            }
        }

        // 消费全局热键事件
        let hk_events = self
            .hotkeys
            .as_mut()
            .map(HotkeyManager::poll_events)
            .unwrap_or_default();
        for ev in hk_events {
            if matches!(ev, ShortcutEvent::Pressed(_)) {
                self.reopen_main = true;
                self.active_tab = Tab::Timeline;
            }
        }

        // 消费通知点击事件
        if let Some(ref n) = self.notifier {
            for _key in n.drain_clicked() {
                self.reopen_main = true;
                self.active_tab = Tab::SyncConflicts;
            }
        }

        // 后台静默启动状态机：开窗后自动清标；无托盘服务时安全回退弹出主窗
        let mut opened_this_tick = false;
        if self.background_hold {
            if !app.windows().is_empty() {
                self.background_hold = false;
            } else if self.tray_tried && self.tray.is_none() {
                self.background_hold = false;
                self.reopen_main = true;
            }
        }

        // 重开并聚焦主窗（Wayland 传递 activation token；macOS 恢复 Regular 并前置激活）
        if std::mem::take(&mut self.reopen_main) && !self.should_quit {
            let token = self.reopen_token.take();
            crate::platform::set_dock_visible(true);
            if !app.windows().contains(&Window::MAIN) {
                opened_this_tick = true;
                app.open_window(Window::MAIN, self.main_window_options());
                if std::mem::take(&mut self.revisions_evicted_on_close) {
                    self.send_cmd(WorkerCmd::RefreshSnapshot);
                }
            }
            app.focus_window_with_token(Window::MAIN, token.as_deref());
            crate::platform::activate_app_foreground();
        }

        // 注意：AppControl::open_window 入队延迟生效，同 tick 内 app.windows() 仍为空
        let windows_empty = app.windows().is_empty() && !opened_this_tick;
        let tray_active = (self.settings.close_to_tray || self.background_hold) && self.tray.is_some();
        let quit_now = self.should_quit || (windows_empty && !tray_active);
        self.sync_tray_residence(windows_empty, quit_now);
        if quit_now {
            self.shutdown_worker_gracefully();
            app.quit();
        }
    }
}

fn local_min_to_utc(date: chrono::NaiveDate, min: i32) -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    let clamped = min.clamp(0, 1440);
    let base = date
        .and_hms_opt(0, 0, 0)
        .unwrap_or_else(chrono::NaiveDateTime::default);
    let local_naive = base + chrono::Duration::minutes(i64::from(clamped));
    match chrono::Local.from_local_datetime(&local_naive) {
        chrono::LocalResult::Single(dt) => dt.with_timezone(&chrono::Utc),
        chrono::LocalResult::Ambiguous(a, _) => a.with_timezone(&chrono::Utc),
        chrono::LocalResult::None => chrono::Utc::now(),
    }
}

impl Drop for KejianApp {
    fn drop(&mut self) {
        self.shutdown_worker_gracefully();
    }
}

/// 按笔记格式将正文中首个未链接的 `target_title` 转为双链：
/// - DocxXML：在原文档模型内把首个匹配文本段切分为 `quiet-wiki:` link run 并无损重序列化；
/// - Markdown：委托 [`link_first_mention`] 插入 `[[target_title]]`。
pub fn link_first_mention_for_format(
    body: &str,
    title: &str,
    format: kejian_core::NoteFormat,
    target_title: &str,
) -> Option<String> {
    let clean = target_title.trim();
    if clean.is_empty() {
        return None;
    }
    if format == kejian_core::NoteFormat::Docxml || kejian_notes::engine::looks_like_docxml(body) {
        let mut doc = kejian_notes::engine::parse_note_document(body, title, format);
        let t_lower = clean.to_lowercase();

        fn find_match_ci(s: &str, needle_lower: &str) -> Option<(usize, usize)> {
            let mut cursor = 0usize;
            while cursor < s.len() {
                let rest = &s[cursor..];
                if rest.starts_with("[[")
                    && let Some(end) = rest.find("]]")
                {
                    cursor += end + 2;
                    continue;
                }
                let mut acc = String::new();
                let mut end_off = cursor;
                for ch in rest.chars() {
                    acc.extend(ch.to_lowercase());
                    end_off += ch.len_utf8();
                    if acc.len() >= needle_lower.len() {
                        break;
                    }
                }
                if acc == needle_lower {
                    return Some((cursor, end_off));
                }
                let step = rest.chars().next().map_or(1, char::len_utf8);
                cursor += step;
            }
            None
        }

        fn patch_blocks(
            blocks: &mut [kejian_notes::fdl_core::model::Block],
            clean: &str,
            t_lower: &str,
        ) -> bool {
            use kejian_notes::fdl_core::model::{BlockKind, RichText};
            for b in blocks {
                if !matches!(b.kind, BlockKind::Code { .. }) && b.kind.has_text() {
                    let mut hit = false;
                    let mut next = RichText::default();
                    for (range, marks) in b.text.spans() {
                        let seg = &b.text.text[range];
                        if !hit
                            && marks.link.is_none()
                            && !marks.code
                            && let Some((s, e)) = find_match_ci(seg, t_lower)
                        {
                            next.push(&seg[..s], marks.clone());
                            let mut link_marks = marks.clone();
                            link_marks.link = Some(format!("quiet-wiki:{clean}"));
                            next.push(&seg[s..e], link_marks);
                            next.push(&seg[e..], marks.clone());
                            hit = true;
                        } else {
                            next.push(seg, marks.clone());
                        }
                    }
                    if hit {
                        b.text = next;
                        return true;
                    }
                }
                if patch_blocks(&mut b.children, clean, t_lower) {
                    return true;
                }
                if let BlockKind::Table(t) = &mut b.kind {
                    for cell in t.rows.iter_mut().flatten() {
                        if patch_blocks(&mut cell.blocks, clean, t_lower) {
                            return true;
                        }
                    }
                }
            }
            false
        }

        if patch_blocks(&mut doc.blocks, clean, &t_lower) {
            return Some(kejian_notes::engine::render_docxml(&doc));
        }
        return None;
    }
    link_first_mention(body, clean)
}

/// 将正文中首个位于代码块之外的未链接 `target_title` 替换为 `[[target_title]]`。
pub fn link_first_mention(body: &str, target_title: &str) -> Option<String> {
    let clean = target_title.trim();
    if clean.is_empty() {
        return None;
    }
    let t_lower = clean.to_lowercase();
    let mut in_fence = false;
    let mut changed = false;
    let mut out = Vec::new();
    for line in body.split('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push(line.to_string());
            continue;
        }
        if !in_fence && !changed {
            // 按行跳过已有的 [[...]] 区间再匹配
            let mut cursor = 0usize;
            let mut replaced = None;
            while cursor < line.len() {
                let rest = &line[cursor..];
                if rest.starts_with("[[")
                    && let Some(end) = rest.find("]]")
                {
                    cursor += end + 2;
                    continue;
                }
                if let Some(sub) = rest.get(..clean.len())
                    && sub.to_lowercase() == t_lower
                {
                    replaced = Some((cursor, cursor + clean.len()));
                    break;
                }
                let ch_len = rest.chars().next().map_or(1, char::len_utf8);
                cursor += ch_len;
            }
            if let Some((s, e)) = replaced {
                let orig = &line[s..e];
                let repl = if orig == clean {
                    format!("[[{clean}]]")
                } else {
                    format!("[[{clean}|{orig}]]")
                };
                out.push(format!("{}{repl}{}", &line[..s], &line[e..]));
                changed = true;
                continue;
            }
        }
        out.push(line.to_string());
    }
    changed.then(|| out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{NoteRenameSource, KejianApp};
    use crate::config::UiSettings;

    #[test]
    fn inline_rename_duplicate_tabs_and_expand_folders_work() {
        let mut app = KejianApp::new(UiSettings::default(), None);
        let first_id = app.selected_note_id.expect("initial note");

        // 1. 双击开始内联重命名 + 重命名提交 + 清空状态
        app.start_inline_rename(first_id, NoteRenameSource::Tab, "旧标题");
        assert_eq!(app.renaming_note_inline, Some((first_id, NoteRenameSource::Tab)));
        assert!(app.renaming_note_focus_req);
        app.rename_note_or_folder(first_id, "重命名后的标题");
        let renamed_title = app
            .snap
            .notes
            .iter()
            .find(|n| n.id == first_id)
            .map(|n| n.title.clone())
            .expect("note exists");
        assert_eq!(renamed_title, "重命名后的标题");

        // 2. 复制副本并打开页签
        app.duplicate_note(first_id);
        let copy_id = app.selected_note_id.expect("copy selected");
        assert_ne!(copy_id, first_id);
        assert!(app
            .snap
            .notes
            .iter()
            .any(|n| n.id == copy_id && n.title == "重命名后的标题 副本"));

        // 3. 再新建一篇，测试关闭右侧页签与关闭其他页签
        app.create_note_in_folder(None);
        let third_id = app.selected_note_id.expect("third note");
        assert!(app.open_note_tabs.len() >= 3);
        app.close_right_note_tabs(copy_id);
        assert!(!app.open_note_tabs.contains(&third_id));
        assert_eq!(app.selected_note_id, Some(copy_id));

        app.close_other_note_tabs(first_id);
        assert_eq!(app.open_note_tabs, vec![first_id]);
        assert_eq!(app.selected_note_id, Some(first_id));

        // 4. 全部折叠 / 全部展开文件夹
        let folder_count = app.snap.notes.iter().filter(|n| n.is_folder).count();
        assert!(folder_count > 0);
        app.expand_all_note_folders(false);
        assert!(app.expanded_note_folders.is_empty());
        app.expand_all_note_folders(true);
        assert_eq!(app.expanded_note_folders.len(), folder_count);
    }

    #[test]
    fn dirty_notes_flush_on_switches_and_stale_save_ack_does_not_clobber() {
        let mut app = KejianApp::new(UiSettings::default(), None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.worker_tx = Some(tx);

        let note_ids: Vec<_> = app
            .snap
            .notes
            .iter()
            .filter(|n| !n.is_folder)
            .map(|n| n.id)
            .collect();
        assert!(note_ids.len() >= 2, "demo should have at least 2 notes");
        let n1 = note_ids[0];
        let n2 = note_ids[1];

        // 1. 切换笔记时自动静默冲刷脏笔记
        app.select_note(n1);
        app.note_canvas.dirty = true;
        app.select_note(n2);
        let flushed_token = match rx.try_recv().expect("select_note must flush dirty note") {
            crate::bus::WorkerCmd::SaveNote {
                note_id,
                save_token,
                silent,
                ..
            } => {
                assert_eq!(note_id, n1);
                assert!(silent);
                save_token
            }
            _ => panic!("expected SaveNote command"),
        };
        assert!(flushed_token > 0);

        // 2. 过期 save_token 的 NoteSaved 不得覆盖当前编辑，也不得清掉 dirty 标记
        app.note_canvas.dirty = true;
        app.note_in_flight_save = Some((n2, 999));
        let orig_body = app
            .snap
            .notes
            .iter()
            .find(|n| n.id == n2)
            .unwrap()
            .body
            .clone();
        app.handle_app_msg(crate::bus::AppMsg::NoteSaved {
            note_id: n2,
            new_body: "<doc><p>STALE</p></doc>".into(),
            created_count: 0,
            save_token: 1,
            silent: true,
        });
        assert!(app.note_canvas.dirty, "stale ack must keep dirty=true");
        assert_eq!(app.note_in_flight_save, Some((n2, 999)));
        assert_eq!(
            app.snap.notes.iter().find(|n| n.id == n2).unwrap().body,
            orig_body
        );

        // 3. 匹配 token 的静默 NoteSaved 在无新增 D13 实体时不重置 canvas
        app.note_canvas.dirty = false;
        let rev_before = app.note_canvas.session.revision();
        app.handle_app_msg(crate::bus::AppMsg::NoteSaved {
            note_id: n2,
            new_body: orig_body.clone(),
            created_count: 0,
            save_token: 999,
            silent: true,
        });
        assert_eq!(app.note_in_flight_save, None);
        assert_eq!(app.note_canvas.session.revision(), rev_before);
        assert!(app
            .note_autosave_status
            .as_deref()
            .is_some_and(|s| s.starts_with("已自动保存")));

        // 4. NoteSaveFailed 恢复 dirty 标记以便重试
        app.note_in_flight_save = Some((n2, 1000));
        app.handle_app_msg(crate::bus::AppMsg::NoteSaveFailed {
            note_id: n2,
            save_token: 1000,
            error: "disk full".into(),
        });
        assert!(app.note_canvas.dirty);
        assert_eq!(app.note_in_flight_save, None);

        // 5. 关闭当前标签时触发冲刷
        app.close_note_tab(n2);
        match rx.try_recv().expect("close_note_tab must flush dirty note") {
            crate::bus::WorkerCmd::SaveNote { note_id, silent, .. } => {
                assert_eq!(note_id, n2);
                assert!(silent);
            }
            _ => panic!("expected SaveNote command on close_note_tab"),
        }

        // 6. 切换组织时触发冲刷（先 SaveNote 后 SwitchOrg）
        let fake_org = uuid::Uuid::new_v4();
        app.note_canvas.dirty = true;
        // 避免测试调用 persist_settings 触碰真实 $HOME 配置：标记 headless_demo = true
        app.headless_demo = true;
        app.switch_org(fake_org);
        assert!(matches!(
            rx.try_recv().expect("flush before SwitchOrg"),
            crate::bus::WorkerCmd::SaveNote { silent: true, .. }
        ));
        assert!(matches!(
            rx.try_recv().expect("SwitchOrg follows SaveNote"),
            crate::bus::WorkerCmd::SwitchOrg(id) if id == fake_org
        ));
        // 丢弃 mock worker_tx，避免 Drop 再向已关闭通道发消息
        app.worker_tx = None;
    }

    #[test]
    fn worker_shutdown_drains_queued_note_save_and_creates_daily_backup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("kejian.sqlite");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

        let (tx_msg, rx_msg) = std::sync::mpsc::channel();
        let bus = crate::bus::UiBus::new(tx_msg, cpui::Waker::new(|| {}));
        let (worker_tx, handle) = crate::worker::spawn_worker(bus);

        worker_tx
            .send(crate::bus::WorkerCmd::ConnectAndLoad {
                database_url: db_url.clone(),
                active_org_id: None,
            })
            .expect("send connect");

        // 等待首次 SnapshotLoaded 完成（空库初始无笔记），随后创建一篇真实笔记并取回 note_id
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut connected = false;
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200))
                && matches!(msg, crate::bus::AppMsg::SnapshotLoaded(_))
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "worker should emit initial SnapshotLoaded");

        worker_tx
            .send(crate::bus::WorkerCmd::CreateNote {
                title: "DrainTest".into(),
                project_id: None,
                parent_note_id: None,
                is_folder: false,
            })
            .expect("send create note");

        let mut target_note_id = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200))
                && let crate::bus::AppMsg::NoteCreated { note_id, .. } = msg
            {
                target_note_id = Some(note_id);
                break;
            }
        }
        let note_id = target_note_id.expect("worker should create initial note");

        // 紧跟 SaveNote 后立刻发送 Shutdown 并 join —— 验证 FIFO 完整排空落盘
        let marker = "GRACEFUL_SHUTDOWN_PERSISTED_MARKER_42";
        let xml = kejian_notes::engine::markdown_to_docxml(&format!("# Title\n\n{marker}"), "Title");
        worker_tx
            .send(crate::bus::WorkerCmd::SaveNote {
                note_id,
                body: xml,
                auto_extract: false,
                save_token: 77,
                silent: true,
            })
            .expect("send save");
        worker_tx
            .send(crate::bus::WorkerCmd::Shutdown)
            .expect("send shutdown");
        drop(worker_tx);
        handle.join().expect("worker thread join");

        // 验证每日滚动备份文件已自动生成
        let backup_dir = tmp.path().join("backups");
        let backups: Vec<_> = std::fs::read_dir(&backup_dir)
            .expect("backup dir should exist")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".sqlite"))
            .collect();
        assert!(!backups.is_empty(), "expected daily rolling backup file");

        // 重新打开磁盘 SQLite 验证 SaveNote 确已持久化
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let db = kejian_core::backend::KejianBackend::connect(&db_url, "verify-drain")
                .await
                .expect("reopen db");
            use sea_orm::EntityTrait;
            let saved = kejian_core::entities::notes::Entity::find_by_id(note_id)
                .one(db.db())
                .await
                .expect("query note")
                .expect("note exists");
            assert!(
                saved.body.contains(marker),
                "expected persisted marker in body: {}",
                saved.body
            );
        });
    }

    #[test]
    fn rx_msg_disconnected_sets_flag_and_emits_single_danger_toast() {
        let mut app = super::KejianApp::for_demo(crate::state::Tab::Timeline, false);
        app.headless_demo = false;
        let (_tx_new, rx_new) = std::sync::mpsc::channel();
        app.rx_msg = rx_new;
        drop(_tx_new);

        let before = app.pending_toasts.len();
        loop {
            match app.rx_msg.try_recv() {
                Ok(msg) => app.handle_app_msg(msg),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if !app.worker_disconnected && !app.headless_demo {
                        app.worker_disconnected = true;
                        app.worker_tx = None;
                        app.push_toast(
                            crate::bus::ToastTone::Danger,
                            "后台工作线程已断开，请重启应用以防数据不同步",
                        );
                    }
                    break;
                }
            }
        }
        assert!(app.worker_disconnected);
        assert_eq!(app.pending_toasts.len(), before + 1);
    }

    #[test]
    fn close_to_tray_clears_ui_caches_and_defers_trim_heap() {
        let mut app = super::KejianApp::for_demo(crate::state::Tab::Notes, false);
        app.settings.close_to_tray = true;
        app.note_ui_cache.wl_fingerprint = 42;
        app.note_ui_cache
            .outline
            .push((kejian_notes::fdl_core::model::BlockId(1), 1, "标题".into()));
        app.note_canvas
            .seed_test_image("/api/v1/notes/images/test.png", 2, 2, vec![255; 16]);
        assert_eq!(app.note_canvas.cached_image_count(), 1);

        app.on_main_window_closed();
        assert!(!app.should_quit);
        assert!(app.trim_heap_pending);
        assert_eq!(app.note_ui_cache.wl_fingerprint, 0);
        assert!(app.note_ui_cache.outline.is_empty());
        assert_eq!(app.note_canvas.cached_image_count(), 0);
        assert!(!app.note_canvas.has_layout_cache());
        assert!(app.revisions_evicted_on_close);
        assert!(app.snap.notes.iter().all(|n| n.revisions.is_empty()));

        // 模拟 Runner::remove 完成后的 update 回调触发堆回收并清标
        app.sync_tray_residence(true, false);
        assert!(!app.trim_heap_pending);
    }

    #[test]
    fn display_name_is_chinese_while_app_id_unchanged() {
        assert_eq!(crate::APP_ID, "io.kejian.desktop");
        assert_eq!(crate::platform::app_display_name(), "刻简");
        let app = super::KejianApp::for_demo(crate::state::Tab::Timeline, false);
        let opts_dbg = format!("{:?}", app.main_window_options());
        assert!(opts_dbg.contains("刻简"));
        assert!(crate::platform::window_title().contains("刻简"));
        assert!(crate::platform::tray_tooltip().contains("刻简"));
    }
}
