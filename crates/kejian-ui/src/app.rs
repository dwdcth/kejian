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
    App, AppControl, Appearance, FileDialog, IconName, Key, Options, Shortcut, Style,
    ToastPosition, Ui, Window,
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
use crate::theme::{brand_logo, build_theme, divider_h};
use crate::views;
use crate::worker;

const DEFAULT_WIN: (f32, f32) = (1280.0, 800.0);
const MIN_WIN: (f32, f32) = (760.0, 560.0);

/// 笔记标题内联双击重命名触发来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteRenameSource {
    Tab,
    Breadcrumb,
}

/// 笔记界面按修订号/指纹缓存的派生视图数据，避免 60fps 帧循环重复扫描文档与计算 LCS diff。
#[derive(Default)]
pub struct NoteUiCache {
    pub index_rev: u64,
    pub note_by_id: HashMap<kejian_core::Id, usize>,
    pub non_folder_count: usize,
    pub tree_key: (u64, u64, String, u64),
    pub tree_rows: std::sync::Arc<Vec<crate::state::NoteTreeRow>>,
    pub tags_rev: u64,
    pub all_tags: std::sync::Arc<Vec<(String, usize)>>,
    pub tag_notes_key: (u64, Option<String>, String, u64),
    pub tag_note_indices: std::sync::Arc<Vec<usize>>,
    pub search_meta_rev: u64,
    pub search_meta: std::sync::Arc<Vec<crate::state::NoteSearchMeta>>,
    pub move_targets_key: (u64, Option<kejian_core::Id>, Option<kejian_core::Id>),
    pub move_targets: std::sync::Arc<Vec<(String, String)>>,
    pub stats_key: (Option<kejian_core::Id>, u64),
    pub stats: kejian_notes::rich_editor::DocStats,
    pub outline_key: (Option<kejian_core::Id>, u64),
    pub outline: Vec<(kejian_notes::fdl_core::model::BlockId, u8, String)>,
    pub wl_rev: u64,
    pub wl_candidates: std::sync::Arc<Vec<(kejian_core::Id, String, String)>>,
    pub backlinks_key: (Option<kejian_core::Id>, u64),
    pub backlinks: Vec<(kejian_core::Id, String, String)>,
    pub mentions: Vec<(kejian_core::Id, String, String)>,
    pub rev_diffs_key: (Option<kejian_core::Id>, usize, usize),
    pub rev_diffs: HashMap<kejian_core::Id, kejian_notes::DocDiff>,
}

impl NoteUiCache {
    /// 清空全部派生视图缓存并归还 Vec/HashMap 容量。
    pub fn clear(&mut self) {
        self.index_rev = 0;
        self.note_by_id.clear();
        self.note_by_id.shrink_to_fit();
        self.non_folder_count = 0;
        self.tree_key = (0, 0, String::new(), 0);
        self.tree_rows = std::sync::Arc::new(Vec::new());
        self.tags_rev = 0;
        self.all_tags = std::sync::Arc::new(Vec::new());
        self.tag_notes_key = (0, None, String::new(), 0);
        self.tag_note_indices = std::sync::Arc::new(Vec::new());
        self.search_meta_rev = 0;
        self.search_meta = std::sync::Arc::new(Vec::new());
        self.move_targets_key = (0, None, None);
        self.move_targets = std::sync::Arc::new(Vec::new());
        self.stats_key = (None, 0);
        self.stats = kejian_notes::rich_editor::DocStats::default();
        self.outline_key = (None, 0);
        self.outline.clear();
        self.outline.shrink_to_fit();
        self.wl_rev = 0;
        self.wl_candidates = std::sync::Arc::new(Vec::new());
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
    pub(crate) headless_demo: bool,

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
    loaded_org_id: Option<kejian_core::Id>,
    pub db_connect_error: Option<(String, String)>,
    pub active_tab: Tab,
    pub right_panel_open: bool,
    pub notes_sidebar_open: bool,
    pub workbench_sidebar_open: bool,
    pub workbench_scope: crate::state::WorkbenchScope,
    pub task_workflow: crate::state::TaskWorkflowMode,
    pub workbench_tl_mode: crate::state::WorkbenchTimelineMode,
    pub workbench_center_view: crate::state::WorkbenchCenterView,
    pub workbench_later_open: bool,
    pub workbench_quick_add_focus_req: bool,
    pub quick_add: crate::state::QuickAddState,
    pub habit_title_draft: String,
    pub habit_kind_draft: String,
    pub habit_cadence_draft: String,
    pub habit_diff_draft: String,
    pub reward_title_draft: String,
    pub reward_desc_draft: String,
    pub reward_cost_draft: String,
    pub notes_sidebar_mode: crate::state::NotesSidebarMode,
    pub notes_tag_filter: Option<String>,
    pub timeline_range: TimelineRange,
    pub timeline_anchor_date: chrono::NaiveDate,
    pub timeline_canvas: crate::timeline_canvas::TimelineCanvasState,
    pub settings_sub_tab: SettingsSubTab,

    // ── 视图业务快照与局部编辑草稿 ──
    pub snap: WorkspaceSnapshot,
    pub quick_capture_draft: String,
    pub header_text_focused: bool,
    pub timeline_timer_draft: String,
    pub timeline_timer_focus_req: bool,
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
    pub note_tabs_visible_cap: usize,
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
    pub note_scroll_guard: Option<(f32, u8)>,
    pub pending_center_scroll_y: Option<f32>,
    pub last_center_scroll_y: f32,
    pub editing_equation: Option<(kejian_notes::fdl_core::editor::core::Pos, String)>,
    pub show_equation_modal: bool,
    pub close_equation_modal: bool,
    pub eq_modal_is_display: bool,
    pub eq_modal_can_toggle_mode: bool,
    pub eq_modal_focus_req: bool,
    pub eq_modal_cursor_req: Option<usize>,
    pub eq_preview_cache: Option<(String, bool, bool, Result<(cpui::Bitmap, f32, f32), String>)>,
    pub editing_db_cell: Option<(kejian_notes::fdl_core::model::BlockId, u64, u64, String, String)>,
    pub inspecting_db_block: Option<kejian_notes::fdl_core::model::BlockId>,
    pub new_db_col_name: String,
    pub new_db_col_type: String,
    pub new_db_col_formula: String,
    pub show_page_style_picker: bool,
    pub note_find_focus_req: bool,
    pub note_ui_cache: NoteUiCache,
    pub notes_rev: u64,
    pub tasks_rev: u64,
    pub expanded_folders_rev: u64,
    pub snap_tags_rev: u64,
    pub loading_note_id: Option<kejian_core::Id>,
    pub note_search_hits_query: String,
    pub note_search_hits: HashSet<kejian_core::Id>,
    pub note_search_hits_rev: u64,
    pub note_search_seq: u64,
    pub note_search_last_text: String,
    pub note_search_debounce_at: Option<std::time::Instant>,
    pub cached_known_tags_rev: u64,
    pub cached_known_tags: std::sync::Arc<Vec<String>>,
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
    pub report_heatmap_metric: kejian_core::aggregation::HeatmapMetric,
    pub selected_heatmap_date: Option<chrono::NaiveDate>,
    pub hovered_heatmap_date: Option<chrono::NaiveDate>,
    pub heatmap_rev: u64,
    pub heatmap_render_cache: Option<(
        u64,
        kejian_core::aggregation::HeatmapMetric,
        std::sync::Arc<crate::views::reports::HeatmapRenderCache>,
    )>,

    // ── 导入导出与提供商草稿 ──
    pub import_kind_key: String,
    pub import_dry_run: bool,
    pub last_import_summary: Option<kejian_import::ImportSummary>,
    pub import_warnings_expanded: bool,
    pending_export_kind: Option<ExportKind>,
    pub provider_name_draft: String,
    pub provider_url_draft: String,
    pub provider_model_draft: String,
    pub provider_key_draft: String,
    pub new_org_name_draft: String,
    pub api_token_name_draft: String,
    pub api_token_scope_write: bool,
    pub last_issued_api_token: Option<(String, String, String)>,
    pub sync_progress: crate::state::SyncProgressVm,
    pub(crate) sync_status_probed_org: Option<kejian_core::Id>,

    // ── 一次性弹窗触发器与 Toast 队列 ──
    pub show_conflict_modal: bool,
    pub show_sync_bind_choice_modal: bool,
    pub pending_sync_bind_choice: Option<crate::state::SyncBindChoiceVm>,
    pub show_ai_confirm_modal: bool,
    pub show_ai_goal_planner_modal: bool,
    pub ai_goal_planner: crate::state::AiGoalPlannerState,
    pub show_help_modal: bool,
    pub show_command_palette: bool,
    pub show_time_record_modal: bool,
    pub time_record_modal: crate::state::TimeRecordModalState,
    pub show_timeline_colors_modal: bool,
    pub timeline_color_modal: crate::state::TimelineColorModalState,
    pub show_quick_note_sheet: bool,
    pub quick_note_focus_req: bool,
    pub ai_goal_planner_focus_req: bool,
    pub show_task_detail_sheet: bool,
    pub show_left_nav_sheet: bool,
    pub show_right_panel_sheet: bool,
    pub close_nav_sheet_req: bool,
    pub close_right_sheet_req: bool,
    last_layout_tier: crate::state::LayoutTier,
    last_show_left_inline: bool,
    pub(crate) last_show_right_inline: bool,
    pending_layout_persist: bool,
    remote_url_autofilled: bool,
    pub import_running: bool,
    pub ai_busy: bool,
    pub pending_ai_chat_scroll_bottom: bool,
    pub ai_chat_scroll_y: f32,
    pub ai_chat_max_scroll_y: f32,
    pub pending_delete_timeline_block: Option<(kejian_core::Id, std::time::Instant)>,
    pub quick_note_draft: String,
    pub palette_query: String,
    pub palette_selected_idx: usize,
    pub palette_cache_key: (u64, u64, String),
    pub palette_cache: std::sync::Arc<Vec<crate::views::modals::PaletteEntry>>,
    cached_theme: Option<((bool, u32, bool), cpui::Theme)>,
    pending_toasts: Vec<(ToastTone, String)>,
}

impl KejianApp {
    /// 桌面运行构造器（启动后以空白加载态进入，在 `App::update` 懒初始化工作线程连接真实 SQLite）。
    pub fn new(settings: UiSettings, instance: Option<SingleInstance>) -> Self {
        Self::new_with_snapshot(settings, instance, WorkspaceSnapshot::empty(), false)
    }

    fn new_with_snapshot(
        settings: UiSettings,
        instance: Option<SingleInstance>,
        snap: WorkspaceSnapshot,
        headless_demo: bool,
    ) -> Self {
        let (tx_msg, rx_msg) = mpsc::channel();
        let remote_url_initially_set = !settings.remote_url.is_empty();
        let loaded_org_id = if headless_demo {
            Some(snap.active_org_id)
        } else {
            None
        };
        let initial_folders: HashSet<kejian_core::Id> = snap
            .notes
            .iter()
            .filter(|n| n.is_folder)
            .map(|n| n.id)
            .collect();
        let initial_expanded: HashSet<kejian_core::Id> =
            if headless_demo && !snap.active_org_id.is_nil() {
                settings
                    .expanded_folders_for_org(snap.active_org_id)
                    .into_iter()
                    .filter(|id| initial_folders.contains(id))
                    .collect()
            } else {
                HashSet::new()
            };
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
        let mut note_canvas = crate::rich_canvas::NoteCanvasState::new_from_note(
            first_note_id,
            &first_note_title,
            &first_note_body,
            first_note_format,
        );
        note_canvas.set_allow_remote_images(
            settings.remote_image_mode != crate::config::RemoteImageMode::Disabled,
        );
        let first_task_id = snap.tasks.first().map(|t| t.id);
        let first_conflict_id = snap.conflicts.first().map(|c| c.id);
        let selected_report_idx = (!snap.report_rows.is_empty()).then_some(0);
        let mut initial_sync_progress = crate::state::SyncProgressVm::default();
        initial_sync_progress.sync_from_status(&snap.sync_status);
        let now_local = chrono::Local::now();
        let mut timeline_canvas = crate::timeline_canvas::TimelineCanvasState::default();
        if !headless_demo {
            use chrono::Timelike;
            timeline_canvas
                .ensure_minute_visible((now_local.hour() * 60 + now_local.minute()) as f32);
        }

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
            headless_demo,

            should_quit: false,
            reopen_main: false,
            reopen_token: None,
            trim_heap_pending: false,
            background_hold: false,
            revisions_evicted_on_close: false,
            config_corrupted: false,
            last_window_size: None,

            settings,
            loaded_org_id,
            db_connect_error: None,
            active_tab: Tab::Tasks,
            right_panel_open: true,
            notes_sidebar_open: true,
            workbench_sidebar_open: true,
            workbench_scope: crate::state::WorkbenchScope::Today,
            task_workflow: crate::state::TaskWorkflowMode::Kanban,
            workbench_tl_mode: crate::state::WorkbenchTimelineMode::Auto,
            workbench_center_view: crate::state::WorkbenchCenterView::Tasks,
            workbench_later_open: false,
            workbench_quick_add_focus_req: false,
            quick_add: crate::state::QuickAddState::default(),
            habit_title_draft: String::new(),
            habit_kind_draft: "positive".into(),
            habit_cadence_draft: "daily".into(),
            habit_diff_draft: "normal".into(),
            reward_title_draft: String::new(),
            reward_desc_draft: String::new(),
            reward_cost_draft: "25".into(),
            notes_sidebar_mode: crate::state::NotesSidebarMode::Tree,
            notes_tag_filter: None,
            timeline_range: TimelineRange::Day,
            timeline_anchor_date: now_local.date_naive(),
            timeline_canvas,
            settings_sub_tab: SettingsSubTab::ImportExport,

            snap,
            quick_capture_draft: String::new(),
            header_text_focused: false,
            timeline_timer_draft: String::new(),
            timeline_timer_focus_req: false,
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
            expanded_note_folders: initial_expanded,
            known_note_folder_ids: initial_folders,
            selected_folder_id: first_folder_id,
            open_note_tabs: first_note_id.into_iter().collect(),
            note_tabs_visible_cap: 6,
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
            note_scroll_guard: None,
            pending_center_scroll_y: None,
            last_center_scroll_y: 0.0,
            editing_equation: None,
            show_equation_modal: false,
            close_equation_modal: false,
            eq_modal_is_display: false,
            eq_modal_can_toggle_mode: false,
            eq_modal_focus_req: false,
            eq_modal_cursor_req: None,
            eq_preview_cache: None,
            editing_db_cell: None,
            inspecting_db_block: None,
            new_db_col_name: String::new(),
            new_db_col_type: "text".into(),
            new_db_col_formula: "{工时} * 200".into(),
            show_page_style_picker: false,
            note_find_focus_req: false,
            note_ui_cache: NoteUiCache::default(),
            notes_rev: 1,
            tasks_rev: 1,
            expanded_folders_rev: 1,
            snap_tags_rev: 1,
            loading_note_id: None,
            note_search_hits_query: String::new(),
            note_search_hits: HashSet::new(),
            note_search_hits_rev: 0,
            note_search_seq: 0,
            note_search_last_text: String::new(),
            note_search_debounce_at: None,
            cached_known_tags_rev: 0,
            cached_known_tags: std::sync::Arc::new(Vec::new()),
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
            selected_report_idx,
            report_heatmap_metric: kejian_core::aggregation::HeatmapMetric::Combined,
            selected_heatmap_date: None,
            hovered_heatmap_date: None,
            heatmap_rev: 0,
            heatmap_render_cache: None,

            import_kind_key: kejian_import::ImportKind::all()[0].key.to_string(),
            import_dry_run: true,
            last_import_summary: None,
            import_warnings_expanded: false,
            pending_export_kind: None,
            provider_name_draft: String::new(),
            provider_url_draft: String::new(),
            provider_model_draft: String::new(),
            provider_key_draft: String::new(),
            new_org_name_draft: String::new(),
            api_token_name_draft: String::new(),
            api_token_scope_write: true,
            last_issued_api_token: None,
            sync_progress: initial_sync_progress,
            sync_status_probed_org: None,

            show_conflict_modal: false,
            show_sync_bind_choice_modal: false,
            pending_sync_bind_choice: None,
            show_ai_confirm_modal: false,
            show_ai_goal_planner_modal: false,
            ai_goal_planner: crate::state::AiGoalPlannerState::default(),
            show_help_modal: false,
            show_command_palette: false,
            show_time_record_modal: false,
            time_record_modal: crate::state::TimeRecordModalState::default(),
            show_timeline_colors_modal: false,
            timeline_color_modal: crate::state::TimelineColorModalState::default(),
            show_quick_note_sheet: false,
            quick_note_focus_req: false,
            ai_goal_planner_focus_req: false,
            show_task_detail_sheet: false,
            show_left_nav_sheet: false,
            show_right_panel_sheet: false,
            close_nav_sheet_req: false,
            close_right_sheet_req: false,
            last_layout_tier: crate::state::LayoutTier::Standard,
            last_show_left_inline: true,
            last_show_right_inline: true,
            pending_layout_persist: false,
            remote_url_autofilled: !remote_url_initially_set,
            import_running: false,
            ai_busy: false,
            pending_ai_chat_scroll_bottom: false,
            ai_chat_scroll_y: 0.0,
            ai_chat_max_scroll_y: 0.0,
            pending_delete_timeline_block: None,
            quick_note_draft: String::new(),
            palette_query: String::new(),
            palette_selected_idx: 0,
            palette_cache_key: (0, 0, String::new()),
            palette_cache: std::sync::Arc::new(Vec::new()),
            cached_theme: None,
            pending_toasts: Vec::new(),
        }
    }

    /// 离屏视觉回归测试专用构造器（零 IO、零托盘、零 DB）。
    pub fn for_demo(tab: Tab, dark: bool) -> Self {
        let mut settings = UiSettings::default();
        settings.dark_mode = dark;
        let mut app = Self::new_with_snapshot(settings, None, WorkspaceSnapshot::demo(), true);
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
            .pause_loading_when_unfocused(true)
            .popups_outside(true)
            .spare_surface_idle_timeout(std::time::Duration::from_millis(500))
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

    /// 打开 LaTeX 公式编辑弹框（自动识别当前公式是否可切换行内 / 块级）。
    pub fn open_equation_modal(
        &mut self,
        pos: kejian_notes::fdl_core::editor::core::Pos,
        source: String,
    ) {
        let (can_toggle, is_display) = self
            .note_canvas
            .session
            .core()
            .block(pos.block)
            .map_or((false, false), |b| {
                let sole = matches!(b.kind, kejian_notes::fdl_core::model::BlockKind::Text)
                    && b.text.text == "\u{fffc}"
                    && b.text.runs.len() == 1;
                (
                    sole,
                    sole && b.align == kejian_notes::fdl_core::model::Align::Center,
                )
            });
        self.editing_equation = Some((pos, source.clone()));
        self.eq_modal_can_toggle_mode = can_toggle;
        self.eq_modal_is_display = is_display;
        self.eq_modal_focus_req = true;
        self.eq_modal_cursor_req = None;
        self.show_equation_modal = true;
        self.close_equation_modal = false;
        self.editing_db_cell = None;
        self.inspecting_db_block = None;
        self.note_canvas
            .set_editing_equation_preview(Some((pos, source)));
    }

    /// 统一清理与当前富文本会话绑定的一切内联编辑浮层（公式弹框/数据库编辑条/菜单）。
    fn reset_note_editing_overlays(&mut self) {
        self.editing_equation = None;
        self.eq_preview_cache = None;
        self.show_equation_modal = false;
        self.eq_modal_focus_req = false;
        self.eq_modal_cursor_req = None;
        self.close_equation_modal = true;
        self.note_canvas.set_editing_equation_preview(None);
        self.editing_db_cell = None;
        self.inspecting_db_block = None;
        self.show_page_style_picker = false;
        self.note_canvas.dismiss_popovers();
        self.note_canvas.slash_selected_idx = 0;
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
        self.cached_theme = None;
        self.palette_cache_key = (0, 0, String::new());
        self.palette_cache = std::sync::Arc::new(Vec::new());
        self.cached_known_tags_rev = 0;
        self.cached_known_tags = std::sync::Arc::new(Vec::new());
        self.eq_preview_cache = None;
        self.last_issued_api_token = None;
        self.note_canvas.release_render_caches();
        self.timeline_canvas.release_render_caches();
        let active_id = self.selected_note_id;
        for n in &mut self.snap.notes {
            if !n.revisions.is_empty() {
                n.revisions = std::sync::Arc::new(Vec::new());
                self.revisions_evicted_on_close = true;
            }
            if !n.is_folder && Some(n.id) != active_id && n.body_loaded && self.worker_tx.is_some()
            {
                n.body.clear();
                n.body.shrink_to_fit();
                n.body_loaded = false;
            }
        }
        self.bump_notes_rev();
    }

    pub fn bump_notes_rev(&mut self) {
        self.notes_rev = self.notes_rev.wrapping_add(1).max(1);
        self.snap_tags_rev = self.snap_tags_rev.wrapping_add(1).max(1);
    }

    pub fn bump_tasks_rev(&mut self) {
        self.tasks_rev = self.tasks_rev.wrapping_add(1).max(1);
    }

    pub fn bump_expanded_rev(&mut self) {
        self.expanded_folders_rev = self.expanded_folders_rev.wrapping_add(1).max(1);
    }

    pub fn ensure_note_index(&mut self) {
        if self.note_ui_cache.index_rev == self.notes_rev {
            return;
        }
        self.note_ui_cache.note_by_id.clear();
        self.note_ui_cache.note_by_id.reserve(self.snap.notes.len());
        let mut non_folder = 0usize;
        for (idx, n) in self.snap.notes.iter().enumerate() {
            self.note_ui_cache.note_by_id.insert(n.id, idx);
            if !n.is_folder {
                non_folder += 1;
            }
        }
        self.note_ui_cache.non_folder_count = non_folder;
        self.note_ui_cache.index_rev = self.notes_rev;
    }

    pub fn ensure_note_search_meta(
        &mut self,
    ) -> std::sync::Arc<Vec<crate::state::NoteSearchMeta>> {
        if self.note_ui_cache.search_meta_rev != self.notes_rev {
            let built: Vec<crate::state::NoteSearchMeta> = self
                .snap
                .notes
                .iter()
                .map(crate::state::NoteSearchMeta::from_note)
                .collect();
            self.note_ui_cache.search_meta = std::sync::Arc::new(built);
            self.note_ui_cache.search_meta_rev = self.notes_rev;
        }
        std::sync::Arc::clone(&self.note_ui_cache.search_meta)
    }

    pub fn known_tags(&mut self) -> std::sync::Arc<Vec<String>> {
        if self.cached_known_tags_rev != self.snap_tags_rev {
            self.cached_known_tags = std::sync::Arc::new(
                crate::views::short_syntax_ui::collect_known_tags_from_snap(&self.snap),
            );
            self.cached_known_tags_rev = self.snap_tags_rev;
        }
        std::sync::Arc::clone(&self.cached_known_tags)
    }

    fn evict_distant_note_bodies(&mut self) {
        let loaded_count = self
            .snap
            .notes
            .iter()
            .filter(|n| !n.is_folder && n.body_loaded)
            .count();
        if loaded_count <= 16 {
            return;
        }
        let sel = self.selected_note_id;
        let tabs: HashSet<kejian_core::Id> = self.open_note_tabs.iter().copied().collect();
        for n in &mut self.snap.notes {
            if !n.is_folder
                && n.body_loaded
                && Some(n.id) != sel
                && !tabs.contains(&n.id)
            {
                n.body.clear();
                n.body.shrink_to_fit();
                n.body_loaded = false;
                n.revisions = std::sync::Arc::new(Vec::new());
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

    pub fn set_remote_image_mode(&mut self, mode: crate::config::RemoteImageMode) {
        if self.settings.remote_image_mode == mode {
            return;
        }
        self.settings.remote_image_mode = mode;
        self.save_settings_file_only();
        self.note_canvas
            .set_allow_remote_images(mode != crate::config::RemoteImageMode::Disabled);
        self.note_canvas.clear_remote_image_cache();
        let msg = match mode {
            crate::config::RemoteImageMode::PersistToLibrary => {
                "外链图片策略已切换为：直接入库（将自动转存为本地链接）"
            }
            crate::config::RemoteImageMode::CacheOnly => {
                "外链图片策略已切换为：仅放缓存（不修改笔记正文）"
            }
            crate::config::RemoteImageMode::Disabled => {
                "外链图片策略已切换为：不加载（纯离线模式）"
            }
        };
        self.push_toast(ToastTone::Info, msg);
    }

    pub fn clear_remote_image_cache(&mut self) {
        self.note_canvas.clear_remote_image_cache();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::ClearRemoteImageCache);
        } else {
            let (removed, freed) = crate::remote_image::clear_remote_image_cache(
                &crate::remote_image::default_cache_dir(),
            );
            let kb = (freed as f64 / 1024.0).round() as u64;
            self.push_toast(
                ToastTone::Success,
                format!("已清理 {removed} 个外链图片缓存文件（约 {kb} KB）"),
            );
        }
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

    /// 仅保存桌面配置到磁盘，不重置后台自动同步定时器（用于高频 UI 偏好如文件夹展开态）。
    fn save_settings_file_only(&mut self) {
        if self.headless_demo || self.config_corrupted {
            return;
        }
        let path = UiSettings::default_path();
        if let Err(e) = self.settings.save_to(&path) {
            self.push_toast(ToastTone::Danger, e);
        }
    }

    fn sync_and_persist_expanded_folders(&mut self) {
        self.bump_expanded_rev();
        let org_id = self.loaded_org_id.unwrap_or(self.snap.active_org_id);
        if !org_id.is_nil()
            && self
                .settings
                .set_expanded_folders_for_org(org_id, &self.expanded_note_folders)
        {
            self.save_settings_file_only();
        }
    }

    pub(crate) fn has_worker(&self) -> bool {
        self.worker_tx.is_some()
    }

    pub(crate) fn send_cmd(&mut self, cmd: WorkerCmd) {
        if let Some(ref tx) = self.worker_tx {
            let _ = tx.send(cmd);
        }
    }

    pub fn switch_org(&mut self, org_id: kejian_core::Id) {
        if self.db_connect_error.is_some() {
            self.push_toast(
                ToastTone::Danger,
                "本地数据库未连接，无法切换团队，请先处理上方错误提示",
            );
            return;
        }
        if self.loaded_org_id == Some(org_id) && self.snap.active_org_id == org_id {
            return;
        }
        self.flush_dirty_note_if_needed();
        if self.worker_tx.is_some() {
            // 等待后台 SwitchOrg 加载成功后的 SnapshotLoaded 再更新并持久化 active_org_id，
            // 避免数据库未就绪或切换失败时界面假切对勾。
            self.send_cmd(WorkerCmd::SwitchOrg(org_id));
        } else {
            self.snap.active_org_id = org_id;
            self.loaded_org_id = Some(org_id);
            self.settings.active_org_id = Some(org_id);
            self.persist_settings();
        }
    }

    /// 内联快速新建项目（供 `+项目` 自动补全按钮调用；已存在则直接返回匹配项目 ID）。
    pub fn create_project_inline(&mut self, name: &str) -> Option<kejian_core::Id> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(existing) = self
            .snap
            .projects
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            return Some(existing.id);
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateProject {
                name: trimmed.to_string(),
            });
            None
        } else {
            const PALETTE: &[u32] = &[
                0x3B63D6, 0x0D9488, 0x7C3AED, 0xE11D48, 0xD97706, 0x0284C7, 0x16A34A, 0x4F46E5,
            ];
            let hash = trimmed
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
            let id = uuid::Uuid::new_v4();
            self.snap.projects.push(crate::state::ProjectVm {
                id,
                name: trimmed.to_string(),
                color: PALETTE[hash % PALETTE.len()],
                is_billable: false,
                task_count: 0,
            });
            self.push_toast(ToastTone::Success, format!("演示模式已新建项目：{trimmed}"));
            Some(id)
        }
    }

    /// 提交工作台快速添加栏（合并快捷语法与工具栏覆盖项，支持附加笔记与置顶）。
    pub fn submit_quick_add(&mut self, scope: crate::state::WorkbenchScope) {
        let raw = std::mem::take(&mut self.new_task_draft);
        let text = raw.trim();
        let qa = std::mem::take(&mut self.quick_add);
        if text.is_empty() {
            self.quick_add.clear_after_submit();
            return;
        }
        let ctx = crate::views::short_syntax_ui::local_parse_context();
        let parsed = kejian_core::short_syntax::parse_rich(text, &ctx);

        let default_proj = match scope {
            crate::state::WorkbenchScope::Project(pid) => Some(pid),
            _ => None,
        };
        let (project_id, project_name_hint) = if let Some(ref pname) = parsed.directive.project {
            let matched =
                crate::views::short_syntax_ui::match_project(&self.snap.projects, pname)
                    .map(|p| p.id);
            let hint = if matched.is_none() {
                Some(pname.clone())
            } else {
                None
            };
            (matched, hint)
        } else if let Some(ov) = qa.project_override {
            (ov, None)
        } else {
            (default_proj, None)
        };

        let toolbar_sched_date = if qa.schedule_cleared {
            None
        } else {
            qa.schedule_date.or(match scope {
                crate::state::WorkbenchScope::Today => Some(ctx.today),
                _ => None,
            })
        };
        let scheduled_date = parsed.directive.date.or(toolbar_sched_date);
        let scheduled_at = parsed.scheduled_at.or_else(|| {
            if let (Some(d), Some(tm)) = (scheduled_date, qa.schedule_time) {
                use chrono::{TimeZone, Timelike};
                let naive = d.and_hms_opt(tm.hour(), tm.minute(), 0)?;
                Some(chrono::Utc.from_utc_datetime(&(naive - ctx.tz)))
            } else {
                None
            }
        });
        let deadline = parsed.directive.deadline.or(qa.deadline);
        let estimate_minutes = parsed.directive.estimate_minutes.or(qa.estimate_minutes);
        let recurrence_rule = parsed.recurrence_rule.clone().or(qa.recurrence_rule);
        let add_to_top = parsed.add_to_top || qa.add_to_top;
        let priority = match parsed.priority.or(qa.priority) {
            Some(p) if add_to_top => Some(p.max(950)),
            Some(p) => Some(p),
            None if add_to_top => Some(950),
            None => None,
        };
        let note_body = {
            let mut parts = Vec::new();
            if let Some(ref n) = parsed.note
                && !n.trim().is_empty()
            {
                parts.push(n.trim().to_string());
            }
            if !qa.note_draft.trim().is_empty() {
                parts.push(qa.note_draft.trim().to_string());
            }
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        };
        let title = if parsed.directive.title.trim().is_empty() {
            text.to_string()
        } else {
            parsed.directive.title.clone()
        };

        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTaskQuick(crate::bus::QuickTaskInput {
                title,
                project_id,
                project_name_hint,
                scheduled_date,
                scheduled_at,
                deadline,
                priority,
                estimate_minutes,
                spent_minutes: parsed.spent_minutes,
                recurrence_rule,
                note_body,
                add_to_top,
                time_range: parsed.directive.time,
                tags: parsed.directive.tags,
            }));
        } else {
            let resolved_proj_id = project_id.or_else(|| {
                project_name_hint
                    .as_deref()
                    .and_then(|pn| self.create_project_inline(pn))
            });
            let (project_name, project_color) = resolved_proj_id
                .and_then(|pid| {
                    self.snap
                        .projects
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| (p.name.clone(), Some(p.color)))
                })
                .unwrap_or_else(|| ("收件箱".into(), None));
            if let Some(range) = parsed.directive.time {
                let stripped = kejian_core::short_syntax::strip_project_and_time_for_entry(text, &ctx);
                let desc = if stripped.trim().is_empty() {
                    title.clone()
                } else {
                    stripped
                };
                use chrono::Timelike;
                let s_loc = range.start.with_timezone(&chrono::Local);
                let e_loc = range.end.with_timezone(&chrono::Local);
                let start_min = (s_loc.hour() * 60 + s_loc.minute()) as i32;
                let end_min = (e_loc.hour() * 60 + e_loc.minute()) as i32;
                let dur_est = estimate_minutes.unwrap_or((end_min - start_min).max(15));
                let linked_tid = self.resolve_or_create_demo_task(
                    &desc,
                    resolved_proj_id,
                    s_loc.date_naive(),
                    Some(dur_est),
                    false,
                    priority,
                    recurrence_rule.clone(),
                );
                let tags = crate::timeline_canvas::extract_inline_tags(&desc);
                let color = crate::state::resolve_block_color(
                    &self.snap.timeline_color_prefs,
                    None,
                    crate::state::BlockKind::Actual,
                    &tags,
                    project_color,
                );
                self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                    id: uuid::Uuid::new_v4(),
                    title: desc.clone(),
                    project: project_name,
                    project_id: resolved_proj_id,
                    task_id: linked_tid,
                    tags,
                    kind: crate::state::BlockKind::Actual,
                    date: s_loc.date_naive(),
                    day_idx: chrono::Datelike::weekday(&s_loc.date_naive()).num_days_from_monday()
                        as usize,
                    start_min,
                    end_min: end_min.max(start_min + 15),
                    lane: 0,
                    lane_count: 1,
                    color,
                    color_override: None,
                    running: false,
                    pinned: false,
                });
                crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
                self.recalc_demo_today_totals();
                self.push_toast(
                    ToastTone::Success,
                    if linked_tid.is_some() {
                        format!("演示模式已创建任务并记录工时：{desc}")
                    } else {
                        format!("演示模式已记录工时：{desc}")
                    },
                );
            } else {
                let id = uuid::Uuid::new_v4();
                let est = estimate_minutes.unwrap_or(30);
                let mut linked_notes = Vec::new();
                if let Some(ref nb) = note_body {
                    let note_title = title.clone();
                    let body = kejian_notes::engine::markdown_to_docxml(nb, &note_title);
                    self.snap.notes.push(NoteVm {
                        id: uuid::Uuid::new_v4(),
                        title: note_title.clone(),
                        visibility: "private".into(),
                        body,
                        body_loaded: true,
                        project_id: resolved_proj_id,
                        project_name: resolved_proj_id.map(|_| project_name.clone()),
                        task_id: Some(id),
                        parent_note_id: None,
                        format: kejian_core::NoteFormat::Docxml,
                        is_folder: false,
                        pinned: false,
                        archived: false,
                        auto_extract_tasks: false,
                        tags: parsed.directive.tags.clone(),
                        updated_label: "刚刚".into(),
                        outline: vec![],
                        backlinks: vec![],
                        revisions: std::sync::Arc::new(vec![]),
                    });
                    linked_notes.push(note_title);
                }
                let local_today = ctx.today;
                let rec_label =
                    kejian_core::recurrence::format_recurrence_label(recurrence_rule.as_deref());
                let new_task = TaskVm {
                    id,
                    title: title.clone(),
                    project_id: resolved_proj_id,
                    project_name: project_name.clone(),
                    status: kejian_core::TaskStatus::Todo,
                    priority: priority.unwrap_or(500),
                    estimate_minutes: est,
                    spent_minutes: parsed.spent_minutes.unwrap_or(0),
                    due_label: deadline
                        .or_else(|| scheduled_at.is_none().then_some(scheduled_date).flatten())
                        .map(|d| d.format("%Y-%m-%d").to_string()),
                    scheduled_label: scheduled_at
                        .map(|s| s.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()),
                    schedule_pinned: false,
                    overdue: false,
                    today: scheduled_date == Some(local_today)
                        || scheduled_at.is_some_and(|s| {
                            s.with_timezone(&chrono::Local).date_naive() == local_today
                        })
                        || deadline == Some(local_today),
                    tags: parsed.directive.tags,
                    deps: vec![],
                    linked_notes,
                    recurrence_rule,
                    recurrence_label: rec_label,
                    difficulty: "normal".into(),
                };
                if add_to_top {
                    self.snap.tasks.insert(0, new_task);
                } else {
                    let insert_at = self
                        .snap
                        .tasks
                        .iter()
                        .position(|t| t.priority <= priority.unwrap_or(500))
                        .unwrap_or(0);
                    self.snap.tasks.insert(insert_at, new_task);
                }
                self.selected_task_id = Some(id);
                let suffix = if note_body.is_some() {
                    " · 含笔记"
                } else {
                    ""
                };
                self.push_toast(
                    ToastTone::Success,
                    format!("演示模式已创建任务：{title}（{project_name} · {est}m{suffix}）"),
                );
            }
        }
    }

    pub fn submit_quick_capture(&mut self, raw: &str) {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::QuickCapture(text));
        } else {
            let ctx = crate::views::short_syntax_ui::local_parse_context();
            let parsed = kejian_core::short_syntax::parse_rich(&text, &ctx);
            let proj_id = parsed.directive.project.as_deref().and_then(|pn| {
                crate::views::short_syntax_ui::match_project(&self.snap.projects, pn)
                    .map(|p| p.id)
                    .or_else(|| self.create_project_inline(pn))
            });
            let (project_name, project_color) = proj_id
                .and_then(|pid| {
                    self.snap
                        .projects
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| (p.name.clone(), Some(p.color)))
                })
                .unwrap_or_else(|| ("收件箱".into(), None));
            if let Some(range) = parsed.directive.time {
                let stripped = kejian_core::short_syntax::strip_project_and_time_for_entry(&text, &ctx);
                let desc = if stripped.trim().is_empty() {
                    if parsed.directive.title.trim().is_empty() {
                        "快速记录工时".to_string()
                    } else {
                        parsed.directive.title.clone()
                    }
                } else {
                    stripped
                };
                use chrono::Timelike;
                let s_local = range.start.with_timezone(&chrono::Local);
                let e_local = range.end.with_timezone(&chrono::Local);
                let start_min = (s_local.hour() * 60 + s_local.minute()) as i32;
                let end_min = (e_local.hour() * 60 + e_local.minute()) as i32;
                let linked_tid = self.resolve_or_create_demo_task(
                    &desc,
                    proj_id,
                    s_local.date_naive(),
                    Some((end_min - start_min).max(15)),
                    false,
                    parsed.priority,
                    parsed.recurrence_rule.clone(),
                );
                let tags = crate::timeline_canvas::extract_inline_tags(&desc);
                let color = crate::state::resolve_block_color(
                    &self.snap.timeline_color_prefs,
                    None,
                    crate::state::BlockKind::Actual,
                    &tags,
                    project_color,
                );
                self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                    id: uuid::Uuid::new_v4(),
                    title: desc.clone(),
                    project: project_name,
                    project_id: proj_id,
                    task_id: linked_tid,
                    tags,
                    kind: crate::state::BlockKind::Actual,
                    date: s_local.date_naive(),
                    day_idx: chrono::Datelike::weekday(&s_local.date_naive()).num_days_from_monday()
                        as usize,
                    start_min,
                    end_min: end_min.max(start_min + 15),
                    lane: 0,
                    lane_count: 1,
                    color,
                    color_override: None,
                    running: false,
                    pinned: false,
                });
                crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
                let dur_secs = (range.end - range.start).num_seconds().max(0);
                self.snap.today_cumulative_secs += dur_secs;
                self.snap.today_wall_clock_secs += dur_secs;
                self.push_toast(
                    ToastTone::Success,
                    if linked_tid.is_some() {
                        format!("演示模式已创建任务并记录工时：{desc}")
                    } else {
                        format!("演示模式已记录工时：{desc}")
                    },
                );
            } else {
                let title = if parsed.directive.title.trim().is_empty() {
                    text.clone()
                } else {
                    parsed.directive.title.clone()
                };
                let est = parsed.directive.estimate_minutes.unwrap_or(30);
                let spent = parsed.spent_minutes.unwrap_or(0);
                let prio = parsed.priority.unwrap_or(500);
                let rr = parsed.recurrence_rule.clone();
                let rec_label = kejian_core::recurrence::format_recurrence_label(rr.as_deref());
                let local_today = ctx.today;
                let id = uuid::Uuid::new_v4();
                self.snap.tasks.insert(
                    0,
                    TaskVm {
                        id,
                        title: title.clone(),
                        project_id: proj_id,
                        project_name: project_name.clone(),
                        status: kejian_core::TaskStatus::Todo,
                        priority: prio,
                        estimate_minutes: est,
                        spent_minutes: spent,
                        due_label: parsed
                            .directive
                            .deadline
                            .or_else(|| {
                                parsed
                                    .scheduled_at
                                    .is_none()
                                    .then_some(parsed.directive.date)
                                    .flatten()
                            })
                            .map(|d| d.format("%Y-%m-%d").to_string()),
                        scheduled_label: parsed
                            .scheduled_at
                            .map(|s| s.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()),
                        schedule_pinned: false,
                        overdue: false,
                        today: parsed.directive.date == Some(local_today)
                            || parsed.scheduled_at.is_some_and(|s| {
                                s.with_timezone(&chrono::Local).date_naive() == local_today
                            }),
                        tags: parsed.directive.tags.clone(),
                        deps: vec![],
                        linked_notes: vec![],
                        recurrence_rule: rr,
                        recurrence_label: rec_label,
                        difficulty: "normal".into(),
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
                    recurrence_rule: None,
                    recurrence_label: None,
                    difficulty: "normal".into(),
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
                    body_loaded: true,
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
            self.bump_notes_rev();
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
        self.ai_busy = false;
        self.ai_chat_scroll_y = 0.0;
        self.ai_chat_max_scroll_y = 0.0;
        self.pending_ai_chat_scroll_bottom = false;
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

    /// 打开或新建与任务强绑定的关联笔记（写入 `notes.task_id = Some(task_id)`）。
    pub fn open_or_create_task_note(
        &mut self,
        task_id: kejian_core::Id,
        title: &str,
        project_id: Option<kejian_core::Id>,
    ) {
        let clean = title.trim();
        if clean.is_empty() {
            return;
        }
        self.flush_dirty_note_if_needed();
        self.active_tab = Tab::Notes;
        let target_lower = clean.to_lowercase();
        if let Some(existing_id) = self
            .snap
            .notes
            .iter()
            .find(|n| !n.is_folder && n.task_id == Some(task_id))
            .or_else(|| {
                self.snap
                    .notes
                    .iter()
                    .find(|n| !n.is_folder && n.title.to_lowercase() == target_lower)
            })
            .map(|n| n.id)
        {
            self.select_note(existing_id);
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateLinkedTaskNote {
                task_id,
                title: clean.to_string(),
                project_id,
                parent_note_id: self.selected_folder_id,
            });
        } else {
            let nid = uuid::Uuid::new_v4();
            let body = kejian_notes::engine::markdown_to_docxml(&format!("# {clean}\n\n"), clean);
            let pname = project_id.and_then(|pid| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.name.clone())
            });
            self.snap.notes.push(NoteVm {
                id: nid,
                title: clean.to_string(),
                visibility: "private".into(),
                body,
                body_loaded: true,
                project_id,
                project_name: pname,
                task_id: Some(task_id),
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
            self.bump_notes_rev();
            if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id)
                && !tk.linked_notes.iter().any(|x| x == clean)
            {
                tk.linked_notes.push(clean.to_string());
            }
            self.select_note(nid);
            self.push_toast(ToastTone::Success, format!("已创建任务关联笔记：{clean}"));
        }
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
                    recurrence_rule: None,
                    recurrence_label: None,
                    difficulty: "normal".into(),
                },
            );
            self.push_toast(ToastTone::Success, format!("已添加到收件箱：{title}"));
        }
    }

    pub fn set_task_status(&mut self, task_id: kejian_core::Id, status: kejian_core::TaskStatus) {
        let mut demo_reward_msg = None;
        let was_done = self
            .snap
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .is_some_and(|t| t.status == kejian_core::TaskStatus::Done);
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id) {
            tk.status = status;
            if status == kejian_core::TaskStatus::Done || status == kejian_core::TaskStatus::Dropped {
                tk.overdue = false;
            }
            if !was_done && status == kejian_core::TaskStatus::Done && self.worker_tx.is_none() {
                let diff = kejian_core::gamification::TaskDifficulty::parse(&tk.difficulty)
                    .unwrap_or(kejian_core::gamification::TaskDifficulty::Normal);
                let spawned_clone = tk.recurrence_rule.clone().map(|rr| (tk.clone(), rr));
                if self.snap.gamification.enabled {
                    let (xp, coins) = kejian_core::gamification::reward_for_task(diff);
                    let out = kejian_core::gamification::apply_xp_and_hp(
                        self.snap.gamification.level,
                        self.snap.gamification.xp,
                        self.snap.gamification.hp,
                        self.snap.gamification.max_hp,
                        self.snap.gamification.coins,
                        xp,
                        0,
                        coins,
                    );
                    self.snap.gamification.level = out.level;
                    self.snap.gamification.xp = out.xp;
                    self.snap.gamification.hp = out.hp;
                    self.snap.gamification.coins = out.coins;
                    self.snap.gamification.xp_next =
                        kejian_core::gamification::xp_for_next_level(out.level);
                    let rk = kejian_core::gamification::rank_for_level(out.level);
                    self.snap.gamification.rank_title = rk.title.into();
                    self.snap.gamification.rank_motto = rk.motto.into();
                    self.snap.gamification.rank_color = rk.color_hex;
                    demo_reward_msg = Some(format!("+{xp} 修为 / +{coins} 青蚨"));
                }
                if let Some((mut next_tk, rr)) = spawned_clone {
                    next_tk.id = uuid::Uuid::new_v4();
                    next_tk.status = kejian_core::TaskStatus::Todo;
                    next_tk.spent_minutes = 0;
                    next_tk.overdue = false;
                    next_tk.due_label = Some(
                        kejian_core::recurrence::RecurrenceRule::parse(&rr)
                            .map(|r| {
                                let t = chrono::Local::now().date_naive();
                                r.next_date(t, t).format("%Y-%m-%d").to_string()
                            })
                            .unwrap_or_else(|| "下期".into()),
                    );
                    self.snap.tasks.push(next_tk);
                }
            }
        }
        if let Some(m) = demo_reward_msg {
            self.push_toast(ToastTone::Success, format!("任务完成 · {m}"));
        }
        self.send_cmd(WorkerCmd::SetTaskStatus { task_id, status });
    }

    pub fn create_task_with_recurrence(
        &mut self,
        title: &str,
        project_id: Option<kejian_core::Id>,
        recurrence_rule: Option<String>,
        difficulty: Option<String>,
    ) {
        let clean = title.trim();
        if clean.is_empty() {
            return;
        }
        let rr = recurrence_rule.filter(|s| !s.trim().is_empty());
        let diff = difficulty.unwrap_or_else(|| "normal".into());
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTaskExtended {
                title: clean.to_string(),
                project_id,
                estimate_minutes: None,
                recurrence_rule: rr,
                difficulty: Some(diff),
            });
        } else {
            let project_name = project_id
                .and_then(|pid| self.snap.projects.iter().find(|p| p.id == pid))
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "收件箱".into());
            let id = uuid::Uuid::new_v4();
            let rec_label = kejian_core::recurrence::format_recurrence_label(rr.as_deref());
            self.snap.tasks.insert(
                0,
                TaskVm {
                    id,
                    title: clean.to_string(),
                    project_id,
                    project_name,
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
                    recurrence_rule: rr,
                    recurrence_label: rec_label,
                    difficulty: diff,
                },
            );
            self.selected_task_id = Some(id);
            self.push_toast(ToastTone::Success, format!("已创建重复任务：{clean}"));
        }
    }

    pub fn update_task_meta(
        &mut self,
        task_id: kejian_core::Id,
        recurrence_rule: Option<Option<String>>,
        difficulty: Option<String>,
    ) {
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id) {
            if let Some(ref rr) = recurrence_rule {
                tk.recurrence_rule = rr.clone();
                tk.recurrence_label =
                    kejian_core::recurrence::format_recurrence_label(rr.as_deref());
            }
            if let Some(ref d) = difficulty {
                tk.difficulty = d.clone();
            }
        }
        self.send_cmd(WorkerCmd::UpdateTaskMeta {
            task_id,
            recurrence_rule,
            difficulty,
        });
    }

    pub fn refresh_demo_seals(&mut self) {
        let best_streak = self.snap.habits.iter().map(|h| h.best_streak).max().unwrap_or(0);
        let total_pos: i32 = self.snap.habits.iter().map(|h| h.positive_count).sum();
        let total_redeemed: i32 = self.snap.rewards.iter().map(|r| r.redeemed_count).sum();
        self.snap.gamification.seals = kejian_core::gamification::evaluate_seals(
            self.snap.gamification.level,
            best_streak,
            self.snap.gamification.total_focus_xp_minutes,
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
    }

    pub fn create_habit(&mut self, title: &str, kind: &str, cadence_rule: &str, difficulty: &str) {
        let clean = title.trim();
        if clean.is_empty() {
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateHabit {
                title: clean.to_string(),
                kind: kind.to_string(),
                cadence_rule: cadence_rule.to_string(),
                difficulty: difficulty.to_string(),
            });
        } else {
            let cadence_label = if cadence_rule == "free" {
                "随时".into()
            } else {
                kejian_core::recurrence::format_recurrence_label(Some(cadence_rule))
                    .unwrap_or_else(|| "每日".into())
            };
            self.snap.habits.insert(
                0,
                crate::state::HabitVm {
                    id: uuid::Uuid::new_v4(),
                    title: clean.to_string(),
                    kind: kind.to_string(),
                    cadence_rule: cadence_rule.to_string(),
                    cadence_label,
                    difficulty: difficulty.to_string(),
                    target_time: None,
                    streak: 0,
                    best_streak: 0,
                    positive_count: 0,
                    negative_count: 0,
                    due_today: kind != "negative",
                    done_today: false,
                    week_dots: [0; 7],
                },
            );
            self.push_toast(ToastTone::Success, format!("已新增功课：{clean}"));
        }
    }

    pub fn checkin_habit(&mut self, habit_id: kejian_core::Id, direction: &str) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CheckinHabit {
                habit_id,
                direction: direction.to_string(),
            });
            return;
        }
        let mut toast_msg = None;
        if let Some(h) = self.snap.habits.iter_mut().find(|x| x.id == habit_id) {
            let diff = kejian_core::gamification::TaskDifficulty::parse(&h.difficulty)
                .unwrap_or(kejian_core::gamification::TaskDifficulty::Normal);
            let (dxp, dhp, dcoins) = if self.snap.gamification.enabled {
                kejian_core::gamification::delta_for_habit_checkin(
                    diff,
                    direction,
                    self.snap.gamification.forgiving_mode,
                )
            } else {
                (0, 0, 0)
            };
            match direction {
                "pos" => {
                    h.positive_count += 1;
                    if !h.done_today {
                        h.streak += 1;
                        h.best_streak = h.best_streak.max(h.streak);
                    }
                    h.done_today = true;
                    h.week_dots[6] = 1;
                    toast_msg = Some((
                        ToastTone::Success,
                        format!("功课达成：{} · +{dxp} 修为 / +{dcoins} 青蚨", h.title),
                    ));
                }
                "neg" => {
                    h.negative_count += 1;
                    if !self.snap.gamification.forgiving_mode && h.kind == "both" {
                        h.streak = 0;
                    }
                    h.week_dots[6] = 2;
                    toast_msg = Some((
                        ToastTone::Warning,
                        format!("已记录失守：{}（心力 {dhp}）", h.title),
                    ));
                }
                _ => {
                    h.done_today = true;
                    h.week_dots[6] = 3;
                    toast_msg = Some((ToastTone::Info, format!("今日跳过功课：{}", h.title)));
                }
            }
            let out = kejian_core::gamification::apply_xp_and_hp(
                self.snap.gamification.level,
                self.snap.gamification.xp,
                self.snap.gamification.hp,
                self.snap.gamification.max_hp,
                self.snap.gamification.coins,
                dxp,
                dhp,
                dcoins,
            );
            self.snap.gamification.level = out.level;
            self.snap.gamification.xp = out.xp;
            self.snap.gamification.hp = out.hp;
            self.snap.gamification.coins = out.coins;
            self.snap.gamification.xp_next =
                kejian_core::gamification::xp_for_next_level(out.level);
            let rk = kejian_core::gamification::rank_for_level(out.level);
            self.snap.gamification.rank_title = rk.title.into();
            self.snap.gamification.rank_motto = rk.motto.into();
            self.snap.gamification.rank_color = rk.color_hex;
        }
        self.refresh_demo_seals();
        if let Some((tone, msg)) = toast_msg {
            self.push_toast(tone, msg);
        }
    }

    pub fn delete_habit(&mut self, habit_id: kejian_core::Id) {
        self.snap.habits.retain(|h| h.id != habit_id);
        self.send_cmd(WorkerCmd::DeleteHabit(habit_id));
    }

    pub fn create_reward(&mut self, title: &str, description: &str, cost_coins: i32) {
        let clean = title.trim();
        if clean.is_empty() {
            return;
        }
        let cost = cost_coins.clamp(1, 100_000);
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateReward {
                title: clean.to_string(),
                description: description.trim().to_string(),
                cost_coins: cost,
            });
        } else {
            self.snap.rewards.push(crate::state::RewardVm {
                id: uuid::Uuid::new_v4(),
                title: clean.to_string(),
                description: description.trim().to_string(),
                cost_coins: cost,
                redeemed_count: 0,
            });
            self.push_toast(ToastTone::Success, format!("已上架雅赏：{clean}"));
        }
    }

    pub fn redeem_reward(&mut self, reward_id: kejian_core::Id) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::RedeemReward(reward_id));
            return;
        }
        let msg = if let Some(rw) = self.snap.rewards.iter_mut().find(|r| r.id == reward_id) {
            if self.snap.gamification.coins < rw.cost_coins {
                Some((
                    ToastTone::Warning,
                    format!("青蚨不足：当前 {} 枚，需要 {} 枚", self.snap.gamification.coins, rw.cost_coins),
                ))
            } else {
                self.snap.gamification.coins -= rw.cost_coins;
                rw.redeemed_count += 1;
                Some((
                    ToastTone::Success,
                    format!("已兑换「{}」，剩余青蚨 {} 枚", rw.title, self.snap.gamification.coins),
                ))
            }
        } else {
            None
        };
        self.refresh_demo_seals();
        if let Some((tone, text)) = msg {
            self.push_toast(tone, text);
        }
    }

    pub fn delete_reward(&mut self, reward_id: kejian_core::Id) {
        self.snap.rewards.retain(|r| r.id != reward_id);
        self.send_cmd(WorkerCmd::DeleteReward(reward_id));
    }

    pub fn update_gamification_settings(
        &mut self,
        enabled: Option<bool>,
        forgiving_mode: Option<bool>,
    ) {
        if let Some(en) = enabled {
            self.snap.gamification.enabled = en;
            if !en {
                self.workbench_center_view = crate::state::WorkbenchCenterView::Tasks;
            }
        }
        if let Some(fm) = forgiving_mode {
            self.snap.gamification.forgiving_mode = fm;
        }
        self.send_cmd(WorkerCmd::UpdateGamificationSettings {
            enabled,
            forgiving_mode,
        });
    }

    pub fn apply_gamified_plan(
        &mut self,
        project_id: Option<kejian_core::Id>,
        plan: kejian_core::gamification::GamifiedPlanDraft,
    ) {
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::ApplyGamifiedPlan { project_id, plan });
            return;
        }
        let pname = project_id
            .and_then(|pid| self.snap.projects.iter().find(|p| p.id == pid))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "收件箱".into());
        let mut tc = 0usize;
        let mut hc = 0usize;
        let mut rc = 0usize;
        for tk in &plan.tasks {
            if !tk.selected || tk.title.trim().is_empty() {
                continue;
            }
            let rec_label =
                kejian_core::recurrence::format_recurrence_label(tk.recurrence_rule.as_deref());
            self.snap.tasks.insert(
                0,
                TaskVm {
                    id: uuid::Uuid::new_v4(),
                    title: tk.title.clone(),
                    project_id,
                    project_name: pname.clone(),
                    status: kejian_core::TaskStatus::Todo,
                    priority: 500,
                    estimate_minutes: tk.estimate_minutes,
                    spent_minutes: 0,
                    due_label: Some("今天".into()),
                    scheduled_label: None,
                    schedule_pinned: false,
                    overdue: false,
                    today: true,
                    tags: vec![],
                    deps: vec![],
                    linked_notes: vec![],
                    recurrence_rule: tk.recurrence_rule.clone(),
                    recurrence_label: rec_label,
                    difficulty: tk.difficulty.clone(),
                },
            );
            tc += 1;
        }
        for hb in &plan.habits {
            if !hb.selected || hb.title.trim().is_empty() {
                continue;
            }
            let cl = kejian_core::recurrence::format_recurrence_label(Some(&hb.cadence_rule))
                .unwrap_or_else(|| "每日".into());
            self.snap.habits.insert(
                0,
                crate::state::HabitVm {
                    id: uuid::Uuid::new_v4(),
                    title: hb.title.clone(),
                    kind: hb.kind.clone(),
                    cadence_rule: hb.cadence_rule.clone(),
                    cadence_label: cl,
                    difficulty: hb.difficulty.clone(),
                    target_time: None,
                    streak: 0,
                    best_streak: 0,
                    positive_count: 0,
                    negative_count: 0,
                    due_today: hb.kind != "negative",
                    done_today: false,
                    week_dots: [0; 7],
                },
            );
            hc += 1;
        }
        for rw in &plan.rewards {
            if !rw.selected || rw.title.trim().is_empty() {
                continue;
            }
            self.snap.rewards.push(crate::state::RewardVm {
                id: uuid::Uuid::new_v4(),
                title: rw.title.clone(),
                description: rw.description.clone(),
                cost_coins: rw.cost_coins,
                redeemed_count: 0,
            });
            rc += 1;
        }
        self.push_toast(
            ToastTone::Success,
            format!("已生成并落库：{tc} 任务 · {hc} 功课 · {rc} 雅赏"),
        );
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

    pub fn running_elapsed_secs(&self, rt: &crate::state::RunningTimerVm) -> i64 {
        if self.headless_demo {
            rt.elapsed_secs
        } else {
            (chrono::Utc::now() - rt.started_at).num_seconds().max(0)
        }
    }

    fn is_generic_timer_title(title: &str) -> bool {
        let trimmed = title.trim();
        trimmed.is_empty() || matches!(trimmed, "专注计时" | "时间记录" | "快速记录工时")
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_or_create_demo_task(
        &mut self,
        title: &str,
        project_id: Option<kejian_core::Id>,
        date: chrono::NaiveDate,
        est_mins: Option<i32>,
        is_running: bool,
        priority: Option<i32>,
        recurrence_rule: Option<String>,
    ) -> Option<kejian_core::Id> {
        if Self::is_generic_timer_title(title) {
            return None;
        }
        let trimmed = title.trim();
        let local_today = chrono::Local::now().date_naive();
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| {
            !matches!(
                t.status,
                kejian_core::TaskStatus::Done | kejian_core::TaskStatus::Dropped
            ) && t.title.trim().eq_ignore_ascii_case(trimmed)
                && (project_id.is_none() || t.project_id == project_id)
        }) {
            if is_running && tk.status == kejian_core::TaskStatus::Todo {
                tk.status = kejian_core::TaskStatus::Doing;
            }
            if tk.due_label.is_none() && tk.scheduled_label.is_none() {
                tk.due_label = Some(date.format("%Y-%m-%d").to_string());
                tk.today = date <= local_today;
                tk.overdue = date < local_today;
            }
            return Some(tk.id);
        }
        let id = uuid::Uuid::new_v4();
        let pname = project_id
            .and_then(|pid| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.name.clone())
            })
            .unwrap_or_else(|| "收件箱".into());
        let rec_label =
            kejian_core::recurrence::format_recurrence_label(recurrence_rule.as_deref());
        let status = if is_running {
            kejian_core::TaskStatus::Doing
        } else {
            kejian_core::TaskStatus::Todo
        };
        self.snap.tasks.insert(
            0,
            TaskVm {
                id,
                title: trimmed.to_string(),
                project_id,
                project_name: pname,
                status,
                priority: priority.unwrap_or(500),
                estimate_minutes: est_mins.unwrap_or(30).clamp(5, 1440),
                spent_minutes: 0,
                due_label: Some(date.format("%Y-%m-%d").to_string()),
                scheduled_label: None,
                schedule_pinned: false,
                overdue: date < local_today,
                today: date <= local_today,
                tags: crate::timeline_canvas::extract_inline_tags(trimmed),
                deps: vec![],
                linked_notes: vec![],
                recurrence_rule,
                recurrence_label: rec_label,
                difficulty: "normal".into(),
            },
        );
        self.selected_task_id = Some(id);
        Some(id)
    }

    pub fn start_quick_timer(&mut self, title: &str) {
        let ctx = crate::views::short_syntax_ui::local_parse_context();
        let parsed = kejian_core::short_syntax::parse_rich(title, &ctx);
        let stripped = kejian_core::short_syntax::strip_project_and_time_for_entry(title, &ctx);
        let clean = if stripped.trim().is_empty() {
            title.trim().to_string()
        } else {
            stripped
        };
        let matched_proj_id = parsed.directive.project.as_deref().and_then(|pn| {
            crate::views::short_syntax_ui::match_project(&self.snap.projects, pn).map(|p| p.id)
        });
        let project_name_hint = if matched_proj_id.is_none() {
            parsed.directive.project.clone()
        } else {
            None
        };
        let create_linked = !Self::is_generic_timer_title(&clean);

        if self.worker_tx.is_some() {
            if let Some(range) = parsed.directive.time {
                self.send_cmd(WorkerCmd::CreateTimeEntry {
                    title: clean,
                    project_id: matched_proj_id,
                    task_id: None,
                    start: range.start,
                    end: Some(range.end),
                    color_override: None,
                    project_name_hint,
                    create_linked_task: create_linked,
                });
            } else if let Some(start_utc) = parsed.scheduled_at
                && !parsed.is_now
            {
                self.send_cmd(WorkerCmd::CreateTimeEntry {
                    title: clean,
                    project_id: matched_proj_id,
                    task_id: None,
                    start: start_utc,
                    end: None,
                    color_override: None,
                    project_name_hint,
                    create_linked_task: create_linked,
                });
            } else {
                self.send_cmd(WorkerCmd::StartTimer {
                    title: clean,
                    project_id: matched_proj_id,
                    task_id: None,
                    project_name_hint,
                    create_linked_task: create_linked,
                });
            }
        } else {
            use chrono::{Datelike, Timelike};
            let proj_id = matched_proj_id.or_else(|| {
                project_name_hint
                    .as_deref()
                    .and_then(|pn| self.create_project_inline(pn))
            });
            let (pname, pcolor_opt) = proj_id
                .and_then(|pid| {
                    self.snap
                        .projects
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| (p.name.clone(), Some(p.color)))
                })
                .unwrap_or_else(|| ("当前工作区".into(), None));
            let tags = crate::timeline_canvas::extract_inline_tags(&clean);
            let resolved_color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                None,
                crate::state::BlockKind::Actual,
                &tags,
                pcolor_opt,
            );
            if let Some(range) = parsed.directive.time {
                let s_loc = range.start.with_timezone(&chrono::Local);
                let e_loc = range.end.with_timezone(&chrono::Local);
                let sm = (s_loc.hour() * 60 + s_loc.minute()) as i32;
                let em = (e_loc.hour() * 60 + e_loc.minute()) as i32;
                let linked_tid = create_linked
                    .then(|| {
                        self.resolve_or_create_demo_task(
                            &clean,
                            proj_id,
                            s_loc.date_naive(),
                            Some((em - sm).max(15)),
                            false,
                            None,
                            None,
                        )
                    })
                    .flatten();
                self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                    id: uuid::Uuid::new_v4(),
                    title: clean.clone(),
                    project: pname,
                    project_id: proj_id,
                    task_id: linked_tid,
                    tags,
                    kind: crate::state::BlockKind::Actual,
                    date: s_loc.date_naive(),
                    day_idx: s_loc.date_naive().weekday().num_days_from_monday() as usize,
                    start_min: sm.clamp(0, 1435),
                    end_min: em.clamp((sm + 15).min(1440), 1440),
                    lane: 0,
                    lane_count: 1,
                    color: resolved_color,
                    color_override: None,
                    running: false,
                    pinned: false,
                });
                crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
                self.recalc_demo_today_totals();
                self.push_toast(ToastTone::Success, format!("演示模式已记录工时：{clean}"));
            } else {
                let local_start = parsed
                    .scheduled_at
                    .filter(|_| !parsed.is_now)
                    .map(|u| u.with_timezone(&chrono::Local))
                    .unwrap_or_else(chrono::Local::now);
                let start_utc = local_start.with_timezone(&chrono::Utc);
                let started_hhmm = local_start.format("%H:%M").to_string();
                let smin = (local_start.hour() * 60 + local_start.minute()) as i32;
                let linked_tid = create_linked
                    .then(|| {
                        self.resolve_or_create_demo_task(
                            &clean,
                            proj_id,
                            local_start.date_naive(),
                            None,
                            true,
                            None,
                            None,
                        )
                    })
                    .flatten();
                let tid = uuid::Uuid::new_v4();
                self.snap.running_timers.push(crate::state::RunningTimerVm {
                    id: tid,
                    title: clean.clone(),
                    project: pname.clone(),
                    elapsed_secs: (chrono::Utc::now() - start_utc).num_seconds().max(0),
                    started_at: start_utc,
                    started_hhmm,
                    color: resolved_color,
                });
                self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                    id: tid,
                    title: clean.clone(),
                    project: pname,
                    project_id: proj_id,
                    task_id: linked_tid,
                    tags,
                    kind: crate::state::BlockKind::Actual,
                    date: local_start.date_naive(),
                    day_idx: local_start.date_naive().weekday().num_days_from_monday() as usize,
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
                self.push_toast(ToastTone::Success, format!("计时已开始：{clean}"));
            }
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
        use chrono::Timelike;
        let now = chrono::Local::now();
        self.timeline_anchor_date = now.date_naive();
        self.timeline_canvas
            .focus_minute((now.hour() * 60 + now.minute()) as f32);
    }

    pub fn open_create_time_record_modal_with_mode(
        &mut self,
        date: chrono::NaiveDate,
        start_min: i32,
        end_min: i32,
        mode: crate::state::TimeRecordMode,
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
            mode,
            description: prefill_desc,
            project_id_str: String::new(),
            task_link_choice: crate::state::TASK_LINK_CREATE.to_string(),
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

    pub fn open_create_time_record_modal(
        &mut self,
        date: chrono::NaiveDate,
        start_min: i32,
        end_min: i32,
        running: bool,
    ) {
        use chrono::Timelike;
        let now_loc = chrono::Local::now();
        let today = now_loc.date_naive();
        let now_min = (now_loc.hour() * 60 + now_loc.minute()) as i32;
        let mode = if running {
            if date == today && start_min < now_min - 5 {
                crate::state::TimeRecordMode::StartedEarlier
            } else {
                crate::state::TimeRecordMode::StartNow
            }
        } else {
            crate::state::TimeRecordMode::AlreadyDone
        };
        self.open_create_time_record_modal_with_mode(date, start_min, end_min, mode);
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
            task_link_choice: blk.task_id.map(|id| id.to_string()).unwrap_or_default(),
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

        let raw_desc = m.description.trim().to_string();
        let ctx = crate::views::short_syntax_ui::local_parse_context();
        let parsed = kejian_core::short_syntax::parse_rich(&raw_desc, &ctx);
        let stripped = kejian_core::short_syntax::strip_project_and_time_for_entry(&raw_desc, &ctx);
        let title = if stripped.trim().is_empty() {
            if raw_desc.is_empty() {
                "时间记录".into()
            } else {
                raw_desc.clone()
            }
        } else {
            stripped
        };
        let explicit_proj = (!m.project_id_str.trim().is_empty())
            .then(|| uuid::Uuid::parse_str(m.project_id_str.trim()).ok())
            .flatten()
            .filter(|uid| self.snap.projects.iter().any(|p| p.id == *uid));
        let mut matched_proj_id = explicit_proj.or_else(|| {
            parsed.directive.project.as_deref().and_then(|pn| {
                crate::views::short_syntax_ui::match_project(&self.snap.projects, pn).map(|p| p.id)
            })
        });
        let project_name_hint = if matched_proj_id.is_none() {
            parsed.directive.project.clone()
        } else {
            None
        };
        if self.worker_tx.is_none()
            && matched_proj_id.is_none()
            && let Some(ref pn) = project_name_hint
        {
            matched_proj_id = self.create_project_inline(pn);
        }
        let (pname, pcolor_opt) = matched_proj_id
            .and_then(|pid| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| (p.name.clone(), Some(p.color)))
            })
            .unwrap_or_else(|| {
                (
                    project_name_hint
                        .clone()
                        .unwrap_or_else(|| "未归属".into()),
                    None,
                )
            });
        let parsed_tags = crate::timeline_canvas::extract_inline_tags(&title);

        let (explicit_task_id, create_linked_task) = match m.task_link_choice.trim() {
            crate::state::TASK_LINK_CREATE => (None, true),
            "" => (None, false),
            raw => (uuid::Uuid::parse_str(raw).ok(), false),
        };

        if let Some(editing_id) = m.editing_id {
            let masked_override = m.color_override.map(|c| c & 0x00FF_FFFF);
            let resolved_color = crate::state::resolve_block_color(
                &self.snap.timeline_color_prefs,
                masked_override,
                crate::state::BlockKind::Actual,
                &parsed_tags,
                pcolor_opt,
            );
            let resolved_task_opt = if self.worker_tx.is_none() && create_linked_task {
                self.resolve_or_create_demo_task(
                    &title,
                    matched_proj_id,
                    date,
                    (!is_running).then_some((display_end_min - start_min).max(5)),
                    is_running,
                    None,
                    None,
                )
            } else {
                explicit_task_id
            };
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
                b.task_id = resolved_task_opt;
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
                rt.started_at = start_utc;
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
                    task_id: (!create_linked_task).then_some(explicit_task_id),
                    start: Some(start_utc),
                    end: end_patch,
                    color_override: Some(masked_override),
                    project_name_hint,
                    create_linked_task,
                });
            } else {
                self.push_toast(ToastTone::Success, "已更新时间记录");
            }
        } else if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTimeEntry {
                title,
                project_id: matched_proj_id,
                task_id: explicit_task_id,
                start: start_utc,
                end: end_utc_opt,
                color_override: m.color_override.map(|c| c & 0x00FF_FFFF),
                project_name_hint,
                create_linked_task,
            });
        } else {
            use chrono::Datelike;
            let nid = uuid::Uuid::new_v4();
            let linked_tid = if create_linked_task {
                self.resolve_or_create_demo_task(
                    &title,
                    matched_proj_id,
                    date,
                    (!is_running).then_some((display_end_min - start_min).max(5)),
                    is_running,
                    None,
                    None,
                )
            } else {
                explicit_task_id
            };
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
                task_id: linked_tid,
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
                    started_at: start_utc,
                    started_hhmm: crate::timeline_canvas::format_hhmm(start_min),
                    color: resolved_color,
                });
            }
            crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
            self.recalc_demo_today_totals();
            self.timeline_canvas.selected_block_id = Some(nid);
            self.push_toast(
                ToastTone::Success,
                if explicit_task_id.is_none() && linked_tid.is_some() {
                    format!("已记录工时并同步待办：{title}")
                } else {
                    format!("已记录工时：{title}")
                },
            );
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
        let Some((kind, task_id_opt, running)) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == block_id)
            .map(|b| (b.kind, b.task_id, b.running))
        else {
            return;
        };
        if kind == crate::state::BlockKind::Fixed {
            return;
        }
        if let Some(blk) = self
            .snap
            .timeline_blocks
            .iter_mut()
            .find(|b| b.id == block_id)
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
        if kind == crate::state::BlockKind::Planned {
            let tid = task_id_opt.unwrap_or(block_id);
            if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == tid) {
                tk.scheduled_label = Some(format!(
                    "{} {}–{}",
                    date.format("%m/%d"),
                    crate::timeline_canvas::format_hhmm(s),
                    crate::timeline_canvas::format_hhmm(e)
                ));
                tk.schedule_pinned = true;
            }
            if self.worker_tx.is_some() {
                self.send_cmd(WorkerCmd::ScheduleTask {
                    task_id: tid,
                    start: local_min_to_utc(date, s),
                    end: local_min_to_utc(date, e),
                    pin: true,
                });
            } else {
                self.push_toast(
                    ToastTone::Info,
                    format!(
                        "已调整计划时段为 {}–{}",
                        crate::timeline_canvas::format_hhmm(s),
                        crate::timeline_canvas::format_hhmm(e)
                    ),
                );
            }
        } else if self.worker_tx.is_some() {
            let start_utc = local_min_to_utc(date, s);
            let end_patch = (!running).then(|| Some(local_min_to_utc(date, e)));
            self.send_cmd(WorkerCmd::UpdateTimeEntry {
                entry_id: block_id,
                title: None,
                project_id: None,
                task_id: None,
                start: Some(start_utc),
                end: end_patch,
                color_override: None,
                project_name_hint: None,
                create_linked_task: false,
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
        let create_linked = !Self::is_generic_timer_title(clean);
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateTimeEntry {
                title: clean.to_string(),
                project_id,
                task_id: None,
                start: start_utc,
                end: None,
                color_override: None,
                project_name_hint: None,
                create_linked_task: create_linked,
            });
        } else {
            use chrono::Datelike;
            let nid = uuid::Uuid::new_v4();
            let linked_tid = create_linked
                .then(|| {
                    self.resolve_or_create_demo_task(
                        clean, project_id, date, None, true, None, None,
                    )
                })
                .flatten();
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
                started_at: start_utc,
                started_hhmm: crate::timeline_canvas::format_hhmm(s),
                color: resolved_color,
            });
            self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                id: nid,
                title: clean.to_string(),
                project: pname,
                project_id,
                task_id: linked_tid,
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
            let create_linked = blk.task_id.is_none() && !Self::is_generic_timer_title(&blk.title);
            self.send_cmd(WorkerCmd::StartTimer {
                title: blk.title,
                project_id: blk.project_id,
                task_id: blk.task_id,
                project_name_hint: None,
                create_linked_task: create_linked,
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
                project_name_hint: None,
                create_linked_task: false,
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
                task_id: None,
                start: None,
                end: None,
                color_override: Some(masked),
                project_name_hint: None,
                create_linked_task: false,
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
        if let Some(t) = self.snap.tasks.iter_mut().find(|x| x.id == tk.id)
            && t.status == kejian_core::TaskStatus::Todo
        {
            t.status = kejian_core::TaskStatus::Doing;
        }
        self.send_cmd(WorkerCmd::StartTimer {
            title: tk.title.clone(),
            project_id: tk.project_id,
            task_id: Some(tk.id),
            project_name_hint: None,
            create_linked_task: false,
        });
        if self.worker_tx.is_none() {
            self.start_quick_timer(&tk.title);
        }
    }

    pub fn promote_time_entry_to_task(&mut self, entry_id: kejian_core::Id) {
        let Some(blk) = self
            .snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == entry_id && b.kind == crate::state::BlockKind::Actual)
            .cloned()
        else {
            return;
        };
        if blk.task_id.is_some() {
            self.push_toast(ToastTone::Info, "该时间记录已关联待办");
            return;
        }
        if Self::is_generic_timer_title(&blk.title) {
            self.push_toast(ToastTone::Warning, "通用标题无法自动转待办，请先编辑记录描述");
            return;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::PromoteTimeEntryToTask { entry_id });
        } else if let Some(tid) = self.resolve_or_create_demo_task(
            &blk.title,
            blk.project_id,
            blk.date,
            (!blk.running).then_some((blk.end_min - blk.start_min).max(5)),
            blk.running,
            None,
            None,
        ) {
            if let Some(b) = self.snap.timeline_blocks.iter_mut().find(|b| b.id == entry_id) {
                b.task_id = Some(tid);
            }
            self.push_toast(ToastTone::Success, "已添加到待办清单并关联工时");
        }
    }

    pub fn unschedule_task(&mut self, task_id: kejian_core::Id) {
        self.snap
            .timeline_blocks
            .retain(|b| !(b.kind == crate::state::BlockKind::Planned && b.task_id == Some(task_id)));
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == task_id) {
            tk.scheduled_label = None;
            tk.schedule_pinned = false;
        }
        crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::UnscheduleTask { task_id });
        } else {
            self.push_toast(ToastTone::Info, "已取消排入时间轴");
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
            project_name_hint: None,
            create_linked_task: false,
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

    pub fn reset_timer_start_to_now(&mut self, entry_id: kejian_core::Id) {
        let now_loc = chrono::Local::now();
        let now_utc = now_loc.with_timezone(&chrono::Utc);
        let hhmm = now_loc.format("%H:%M").to_string();
        let today = now_loc.date_naive();
        use chrono::Timelike;
        let now_min = (now_loc.hour() * 60 + now_loc.minute()) as i32;
        if let Some(rt) = self.snap.running_timers.iter_mut().find(|t| t.id == entry_id) {
            rt.started_at = now_utc;
            rt.started_hhmm = hhmm;
            rt.elapsed_secs = 0;
        }
        if let Some(b) = self
            .snap
            .timeline_blocks
            .iter_mut()
            .find(|b| b.id == entry_id && b.running)
        {
            b.date = today;
            b.start_min = now_min.clamp(0, 1435);
            b.end_min = (b.start_min + 5).min(1440);
        }
        self.send_cmd(WorkerCmd::UpdateTimeEntry {
            entry_id,
            title: None,
            project_id: None,
            task_id: None,
            start: Some(now_utc),
            end: None,
            color_override: None,
            project_name_hint: None,
            create_linked_task: false,
        });
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Info, "已将计时起点调整为当前时刻");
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

    pub(crate) fn record_open_note_tab(&mut self, note_id: kejian_core::Id) {
        let cap = self.note_tabs_visible_cap.max(1);
        if let Some(pos) = self.open_note_tabs.iter().position(|&id| id == note_id) {
            // 仅当目标落在当前单行可见窗口之外时提升到最近端，避免点击可见页签位置跳动
            if pos < self.open_note_tabs.len().saturating_sub(cap) {
                self.open_note_tabs.remove(pos);
                self.open_note_tabs.push(note_id);
            }
        } else {
            self.open_note_tabs.push(note_id);
        }
        while self.open_note_tabs.len() > crate::state::MAX_OPEN_NOTE_TABS {
            let active = self.selected_note_id;
            if let Some(evict_pos) = self
                .open_note_tabs
                .iter()
                .position(|&id| id != note_id && Some(id) != active)
            {
                self.open_note_tabs.remove(evict_pos);
            } else {
                break;
            }
        }
    }

    pub fn select_note(&mut self, note_id: kejian_core::Id) {
        self.ensure_note_index();
        let found = self
            .note_ui_cache
            .note_by_id
            .get(&note_id)
            .and_then(|&idx| self.snap.notes.get(idx))
            .map(|x| {
                (
                    x.is_folder,
                    x.parent_note_id,
                    x.title.clone(),
                    x.body_loaded,
                    x.format,
                    if x.body_loaded && !x.is_folder {
                        x.body.clone()
                    } else {
                        String::new()
                    },
                )
            });
        let is_target_folder = found.as_ref().is_some_and(|x| x.0);
        if !is_target_folder && self.selected_note_id != Some(note_id) {
            self.flush_dirty_note_if_needed();
        }
        if let Some((is_folder, parent_note_id, title, body_loaded, format, body)) = found {
            if is_folder {
                self.toggle_note_folder(note_id);
                return;
            }
            self.selected_folder_id = parent_note_id;
            self.selected_note_id = Some(note_id);
            self.record_open_note_tab(note_id);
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
            if !body_loaded && self.worker_tx.is_some() {
                self.loading_note_id = Some(note_id);
                self.note_body_draft.clear();
                self.source_split_dirty = false;
                self.note_canvas.dirty = false;
                self.note_canvas.sync_from_note(
                    Some(note_id),
                    &title,
                    "正在加载笔记内容…",
                    kejian_core::NoteFormat::Markdown,
                );
                self.note_canvas.dirty = false;
                self.send_cmd(WorkerCmd::LoadNoteDetail { note_id });
            } else {
                self.loading_note_id = None;
                if self.note_editor_mode == crate::state::NoteEditorMode::SourceSplit {
                    self.note_body_draft =
                        kejian_notes::engine::doc_to_markdown(&body, &title, format);
                } else {
                    self.note_body_draft.clear();
                }
                self.source_split_dirty = false;
                self.note_canvas
                    .sync_from_note(Some(note_id), &title, &body, format);
                self.note_canvas.dirty = false;
                if self.worker_tx.is_some()
                    && self.note_ui_cache.backlinks_key != (Some(note_id), self.notes_rev)
                {
                    self.send_cmd(WorkerCmd::LoadNoteDetail { note_id });
                }
            }
        } else {
            self.loading_note_id = None;
            self.selected_note_id = Some(note_id);
            self.source_split_dirty = false;
            self.note_canvas.sync_from_note(
                Some(note_id),
                "",
                "",
                kejian_core::NoteFormat::Markdown,
            );
        }
        self.last_notes_scroll_y = 0.0;
        self.pending_note_scroll_y = Some(0.0);
        self.note_scroll_guard = None;
        self.reset_note_editing_overlays();
        if self
            .renaming_note_inline
            .is_some_and(|(rid, _)| rid != note_id)
        {
            self.renaming_note_inline = None;
            self.renaming_note_draft.clear();
        }
    }

    pub fn can_nav_back(&self) -> bool {
        let idx_fresh = self.note_ui_cache.index_rev == self.notes_rev;
        (0..self.note_nav_idx).rev().any(|i| {
            let id = self.note_nav_history[i];
            if idx_fresh {
                self.note_ui_cache
                    .note_by_id
                    .get(&id)
                    .and_then(|&pos| self.snap.notes.get(pos))
                    .is_some_and(|n| !n.is_folder)
            } else {
                self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
            }
        })
    }

    pub fn can_nav_forward(&self) -> bool {
        let idx_fresh = self.note_ui_cache.index_rev == self.notes_rev;
        (self.note_nav_idx + 1..self.note_nav_history.len()).any(|i| {
            let id = self.note_nav_history[i];
            if idx_fresh {
                self.note_ui_cache
                    .note_by_id
                    .get(&id)
                    .and_then(|&pos| self.snap.notes.get(pos))
                    .is_some_and(|n| !n.is_folder)
            } else {
                self.snap.notes.iter().any(|n| n.id == id && !n.is_folder)
            }
        })
    }

    pub fn nav_back(&mut self) {
        self.ensure_note_index();
        if let Some(i) = (0..self.note_nav_idx).rev().find(|&i| {
            let id = self.note_nav_history[i];
            self.note_ui_cache
                .note_by_id
                .get(&id)
                .and_then(|&pos| self.snap.notes.get(pos))
                .is_some_and(|n| !n.is_folder)
        }) {
            let target = self.note_nav_history[i];
            self.note_nav_idx = i;
            self.navigating_history = true;
            self.select_note(target);
            self.navigating_history = false;
        }
    }

    pub fn nav_forward(&mut self) {
        self.ensure_note_index();
        if let Some(i) = (self.note_nav_idx + 1..self.note_nav_history.len()).find(|&i| {
            let id = self.note_nav_history[i];
            self.note_ui_cache
                .note_by_id
                .get(&id)
                .and_then(|&pos| self.snap.notes.get(pos))
                .is_some_and(|n| !n.is_folder)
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
                self.reset_note_editing_overlays();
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
                body_loaded: true,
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
            self.sync_and_persist_expanded_folders();
            self.bump_notes_rev();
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
            body_loaded: true,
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
        self.bump_notes_rev();
        self.select_note(nid);
        self.push_toast(ToastTone::Success, format!("已打开今日日记：{date_str}"));
    }

    pub fn open_note_link(&mut self, url: &str) {
        let trimmed = url.trim();
        if trimmed.starts_with("/storage/local/") {
            let Some(rel) = kejian_notes::image_store::storage_rel_from_url(trimmed) else {
                self.push_toast(ToastTone::Danger, "附件链接路径不合法");
                return;
            };
            let org_prefix = self.snap.active_org_id.to_string();
            let valid_scope = rel.starts_with(&format!("{org_prefix}/attachments/"))
                || rel.starts_with(&format!("{org_prefix}/notes/"));
            if !valid_scope {
                self.push_toast(ToastTone::Danger, "无权访问其他工作空间的附件");
                return;
            }
            let path = match kejian_core::storage::Storage::default().resolve_local_file("local", rel)
            {
                Ok(p) => p,
                Err(_) => {
                    self.push_toast(ToastTone::Warning, "附件文件不存在，可能需要同步或重新导入");
                    return;
                }
            };
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let safe_open = matches!(
                ext.as_str(),
                "pdf"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "txt"
                    | "md"
                    | "csv"
                    | "json"
                    | "xml"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "odt"
                    | "ods"
                    | "odp"
                    | "rtf"
                    | "epub"
                    | "mp3"
                    | "wav"
                    | "m4a"
                    | "mp4"
                    | "mov"
                    | "webm"
                    | "zip"
                    | "7z"
                    | "tar"
                    | "gz"
                    | "drawio"
                    | "xmind"
                    | "pos"
                    | "html"
                    | "htm"
            );
            let res = if safe_open {
                spawn_os_open_path(&path, false)
            } else {
                let r = spawn_os_open_path(&path, true);
                if r.is_ok() {
                    self.push_toast(
                        ToastTone::Info,
                        "出于安全考虑未直接执行，已在文件管理器中定位该附件",
                    );
                }
                r
            };
            if let Err(err) = res {
                self.push_toast(ToastTone::Danger, format!("打开附件失败：{err}"));
            }
            return;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            if let Err(err) = spawn_os_open_url(trimmed) {
                self.push_toast(ToastTone::Danger, format!("打开链接失败：{err}"));
            }
            return;
        }
        self.push_toast(ToastTone::Warning, "不支持打开该链接类型");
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
                body_loaded: true,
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
            self.bump_notes_rev();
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
            self.bump_notes_rev();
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
            n.body_loaded = true;
            self.bump_notes_rev();
            self.note_body_draft = kejian_notes::engine::doc_to_markdown(&rev_body, &title, format);
            self.source_split_dirty = false;
            self.note_canvas.dirty = false;
            self.note_canvas
                .sync_from_note(Some(note_id), &title, &rev_body, format);
            self.note_canvas.dirty = false;
            self.reset_note_editing_overlays();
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
            && n.body_loaded
            && let Some(updated) =
                link_first_mention_for_format(&n.body, &n.title, n.format, target_title)
        {
            n.body = updated;
            self.bump_notes_rev();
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
        self.sync_and_persist_expanded_folders();
    }

    pub fn create_note_in_folder(&mut self, parent_note_id: Option<kejian_core::Id>) {
        self.flush_dirty_note_if_needed();
        let note_count = self.snap.notes.iter().filter(|n| !n.is_folder).count();
        let title = format!("新笔记 {}", note_count + 1);
        if let Some(pid) = parent_note_id {
            self.expanded_note_folders.insert(pid);
            self.sync_and_persist_expanded_folders();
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
                    body_loaded: true,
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
            self.bump_notes_rev();
            self.selected_note_id = Some(id);
            self.record_open_note_tab(id);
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
            self.sync_and_persist_expanded_folders();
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
                body_loaded: true,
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
            self.sync_and_persist_expanded_folders();
            self.bump_notes_rev();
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
        self.bump_notes_rev();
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
        self.sync_and_persist_expanded_folders();
    }

    pub fn rename_note_or_folder(&mut self, note_id: kejian_core::Id, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == note_id) {
            n.title = title.to_string();
        }
        self.bump_notes_rev();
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
            self.sync_and_persist_expanded_folders();
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::MoveNote {
                note_id,
                parent_note_id,
            });
        } else if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == note_id) {
            n.parent_note_id = parent_note_id;
            self.bump_notes_rev();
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
            self.sync_and_persist_expanded_folders();
            self.bump_notes_rev();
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
                    self.reset_note_editing_overlays();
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
        if self.loading_note_id == Some(note_id) {
            return;
        }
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
            n.body_loaded = true;
            n.format = fmt;
            n.updated_label = "刚刚".into();
        }
        self.bump_notes_rev();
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

    pub fn publish_local_org_and_bind(
        &mut self,
        remote_url: String,
        token: String,
        org_id: kejian_core::Id,
        sync_after: bool,
    ) {
        self.settings.remote_url = remote_url.clone();
        self.settings.remote_token = token.clone();
        self.persist_settings();
        self.send_cmd(WorkerCmd::PublishLocalOrgAndBind {
            remote_url,
            token,
            org_id,
            sync_after,
        });
        if self.worker_tx.is_none() {
            self.push_toast(ToastTone::Info, "演示模式：无后台同步连接");
        }
    }

    pub fn bind_existing_remote_org(
        &mut self,
        remote_url: String,
        token: String,
        target_org_id: kejian_core::Id,
        sync_after: bool,
    ) {
        self.settings.remote_url = remote_url.clone();
        self.settings.remote_token = token.clone();
        self.persist_settings();
        self.send_cmd(WorkerCmd::BindExistingRemoteOrg {
            remote_url,
            token,
            target_org_id,
            sync_after,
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

    pub fn probe_sync_status(&mut self, manual: bool) {
        let org_id = self.snap.active_org_id;
        if org_id.is_nil() {
            return;
        }
        self.sync_status_probed_org = Some(org_id);
        let url = self.settings.remote_url.trim().to_string();
        let tok = self.settings.remote_token.trim().to_string();
        if self.sync_progress.active {
            return;
        }
        if !manual && (url.is_empty() || tok.is_empty()) {
            return;
        }
        self.send_cmd(WorkerCmd::ProbeSyncStatus {
            remote_url: url,
            token: tok,
            manual,
        });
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
        self.import_running = self.worker_tx.is_some();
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

    pub fn create_organization(&mut self) {
        if self.db_connect_error.is_some() {
            self.push_toast(
                ToastTone::Danger,
                "本地数据库未连接，无法新建工作空间，请先处理上方错误提示",
            );
            return;
        }
        let name = self.new_org_name_draft.trim().to_string();
        if name.is_empty() {
            self.push_toast(ToastTone::Warning, "请输入工作空间名称");
            return;
        }
        if name.chars().count() > 80 {
            self.push_toast(ToastTone::Warning, "工作空间名称不能超过 80 个字符");
            return;
        }
        self.new_org_name_draft.clear();
        self.flush_dirty_note_if_needed();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateOrganization { name });
        } else {
            let sys_cur = crate::platform::default_currency_for_system().to_string();
            let id = uuid::Uuid::new_v4();
            self.snap.orgs.push(crate::state::OrgVm {
                id,
                name: name.clone(),
                currency: sys_cur,
                currency_customized: false,
                allow_multiple_running_timers: true,
                allow_overlapping_entries: true,
                default_daily_capacity_minutes: 480,
                workday_start: "09:00".into(),
                workday_end: "18:00".into(),
            });
            self.snap.active_org_id = id;
            self.loaded_org_id = Some(id);
            self.push_toast(
                ToastTone::Success,
                format!("演示模式已新建并切换至工作空间：{name}"),
            );
        }
    }

    pub fn update_org_currency(&mut self, currency: Option<String>) {
        let resolved = currency
            .as_deref()
            .map(|c| c.trim().to_ascii_uppercase())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| crate::platform::default_currency_for_system().to_string());
        if let Some(org) = self
            .snap
            .orgs
            .iter_mut()
            .find(|o| o.id == self.snap.active_org_id)
        {
            org.currency = resolved;
            org.currency_customized = currency.is_some();
        }
        self.send_cmd(WorkerCmd::UpdateOrgCurrency { currency });
    }

    pub fn create_api_token(&mut self) {
        let name = self.api_token_name_draft.trim().to_string();
        if name.is_empty() {
            self.push_toast(ToastTone::Warning, "请输入令牌名称");
            return;
        }
        self.api_token_name_draft.clear();
        let scopes = if self.api_token_scope_write {
            vec!["read".into(), "create".into(), "update".into(), "delete".into()]
        } else {
            vec!["read".into()]
        };
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::CreateApiToken { name, scopes });
        } else {
            let demo_id = format!("tok_demo_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            let demo_secret = format!("kj_demo_{}", uuid::Uuid::new_v4().simple());
            let expires = (chrono::Local::now() + chrono::Duration::days(365))
                .format("%Y-%m-%d")
                .to_string();
            let hint = format!("{}…{}", &demo_secret[..8], &demo_secret[demo_secret.len() - 4..]);
            self.snap.api_tokens.insert(
                0,
                crate::state::ApiTokenVm {
                    id: demo_id,
                    name: name.clone(),
                    hint,
                    scopes,
                    created_at: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
                    expires_at: expires.clone(),
                },
            );
            self.last_issued_api_token = Some((name, demo_secret, expires));
            self.push_toast(ToastTone::Info, "演示模式：已模拟生成 API 令牌");
        }
    }

    pub fn revoke_api_token(&mut self, token_id: &str) {
        self.snap.api_tokens.retain(|t| t.id != token_id);
        self.send_cmd(WorkerCmd::RevokeApiToken {
            token_id: token_id.to_string(),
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
        self.ai_busy = self.worker_tx.is_some();
        self.pending_ai_chat_scroll_bottom = true;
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
            self.push_toast(ToastTone::Warning, "请完整填写名称、接口地址与模型名");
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
                        .title("导出完整备份 ZIP")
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
                        .title("导出排班计划 (.proj)")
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
    /// 将任务行拖放/快捷排入时间轴指定日期与起始分钟（持久化为计划块，不写假实际工时，不重复生成）。
    pub fn schedule_task_on_timeline(
        &mut self,
        dragged: crate::state::DraggedTask,
        date: chrono::NaiveDate,
        start_min: i32,
    ) {
        use chrono::Datelike;
        let dur = if dragged.estimate_minutes > 0 {
            dragged.estimate_minutes.clamp(15, 180)
        } else {
            30
        };
        let ns = start_min.clamp(0, 1440 - dur);
        let ne = (ns + dur).min(1440);
        let pcol = dragged
            .project_id
            .and_then(|pid| {
                self.snap
                    .projects
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.color)
            })
            .unwrap_or(self.snap.timeline_color_prefs.planned_color);
        if let Some(existing) = self.snap.timeline_blocks.iter_mut().find(|b| {
            b.kind == crate::state::BlockKind::Planned && b.task_id == Some(dragged.task_id)
        }) {
            existing.date = date;
            existing.day_idx = date.weekday().num_days_from_monday() as usize;
            existing.start_min = ns;
            existing.end_min = ne;
            existing.pinned = true;
        } else {
            self.snap.timeline_blocks.push(crate::state::TimelineBlock {
                id: dragged.task_id,
                title: dragged.title.clone(),
                project: dragged.project_name.clone(),
                project_id: dragged.project_id,
                task_id: Some(dragged.task_id),
                tags: crate::timeline_canvas::extract_inline_tags(&dragged.title),
                kind: crate::state::BlockKind::Planned,
                date,
                day_idx: date.weekday().num_days_from_monday() as usize,
                start_min: ns,
                end_min: ne,
                lane: 0,
                lane_count: 1,
                color: pcol,
                color_override: None,
                running: false,
                pinned: true,
            });
        }
        crate::timeline_canvas::reassign_day_lanes(&mut self.snap.timeline_blocks);
        if let Some(tk) = self.snap.tasks.iter_mut().find(|t| t.id == dragged.task_id) {
            tk.scheduled_label = Some(format!(
                "{} {}–{}",
                date.format("%m/%d"),
                crate::timeline_canvas::format_hhmm(ns),
                crate::timeline_canvas::format_hhmm(ne)
            ));
            tk.schedule_pinned = true;
        }
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::ScheduleTask {
                task_id: dragged.task_id,
                start: local_min_to_utc(date, ns),
                end: local_min_to_utc(date, ne),
                pin: true,
            });
        }
        self.push_toast(
            ToastTone::Success,
            format!(
                "已排入 {} {}–{}：{}（计划块，不改写实际工时）",
                date.format("%m/%d"),
                crate::timeline_canvas::format_hhmm(ns),
                crate::timeline_canvas::format_hhmm(ne),
                dragged.title
            ),
        );
    }

    /// 从 Quick Note 便签中提取 `- [ ]` 待办或 `@time` 工时行。
    pub fn extract_quick_note_lines(&mut self) {
        let lines: Vec<String> = self
            .quick_note_draft
            .lines()
            .filter_map(|ln| {
                let t = ln.trim();
                if let Some(rest) = t
                    .strip_prefix("- [ ] ")
                    .or_else(|| t.strip_prefix("* [ ] "))
                {
                    let cleaned = rest.trim();
                    (!cleaned.is_empty()).then(|| cleaned.to_string())
                } else if t.contains("@time ") || t.starts_with("- @time ") {
                    Some(t.trim_start_matches("- ").trim().to_string())
                } else {
                    None
                }
            })
            .collect();
        if lines.is_empty() {
            self.push_toast(ToastTone::Info, "未找到未完成的 - [ ] 或 @time 行");
            return;
        }
        let count = lines.len();
        for line in lines {
            self.submit_quick_capture(&line);
        }
        self.push_toast(ToastTone::Success, format!("已从便签提取 {count} 条待办/工时"));
    }

    /// 将 Quick Note 内容追加到今日日记笔记（实库模式走原子 `WorkerCmd::AppendDailyNote`，绝不误写当前其他笔记）。
    pub fn append_quick_note_to_daily(&mut self) {
        let text = self.quick_note_draft.trim().to_string();
        if text.is_empty() {
            self.push_toast(ToastTone::Info, "便签内容为空");
            return;
        }
        let date_str = chrono::Local::now().format("%Y-%m-%d").to_string();
        if self.worker_tx.is_some() {
            self.send_cmd(WorkerCmd::AppendDailyNote { date_str, text });
            self.quick_note_draft.clear();
            return;
        }
        // Demo / 离线内存模式：严格定位或创建当日日记，不碰其他已选中笔记
        let daily_id = if let Some(existing) = self
            .snap
            .notes
            .iter()
            .find(|n| !n.is_folder && n.title == date_str)
            .map(|n| n.id)
        {
            existing
        } else {
            self.open_or_create_daily_note();
            let Some(created) = self
                .snap
                .notes
                .iter()
                .find(|n| !n.is_folder && n.title == date_str)
                .map(|n| n.id)
            else {
                self.push_toast(ToastTone::Warning, "未能定位今日日记，草稿已保留");
                return;
            };
            created
        };
        let mut appended = false;
        let mut sync_info = None;
        if let Some(n) = self.snap.notes.iter_mut().find(|x| x.id == daily_id) {
            let appended_xml = kejian_notes::engine::markdown_to_docxml(&text, &n.title);
            if n.body.contains("</doc>") {
                let inner = appended_xml
                    .split_once("<body>")
                    .and_then(|(_, rest)| rest.rsplit_once("</body>"))
                    .map(|(b, _)| b)
                    .unwrap_or(&text);
                if let Some(pos) = n.body.rfind("</body>") {
                    n.body.insert_str(pos, &format!("\n{inner}\n"));
                    appended = true;
                }
            } else {
                n.body.push_str("\n\n");
                n.body.push_str(&text);
                appended = true;
            }
            if appended {
                sync_info = Some((n.id, n.title.clone(), n.body.clone(), n.format));
            }
        }
        if appended {
            self.bump_notes_rev();
            if let Some((nid, ntitle, nbody, nfmt)) = sync_info {
                self.selected_note_id = Some(nid);
                self.note_body_draft = kejian_notes::engine::doc_to_markdown(&nbody, &ntitle, nfmt);
                self.note_canvas
                    .sync_from_note(Some(nid), &ntitle, &nbody, nfmt);
            }
            self.quick_note_draft.clear();
            self.push_toast(ToastTone::Success, format!("已追加至今日日记（{date_str}）"));
        } else {
            self.push_toast(ToastTone::Warning, "追加今日日记失败，草稿已保留");
        }
    }

    fn render_header(&mut self, ui: &mut Ui<'_>, layout: crate::state::AdaptiveLayout) {
        let t = ui.theme();
        let surface = t.surface;
        let border = t.border;
        let danger = t.danger;

        let org_opts: Vec<(kejian_core::Id, String)> = self
            .snap
            .orgs
            .iter()
            .map(|o| (o.id, o.name.clone()))
            .collect();
        let mut org_sel = self.snap.active_org_id;
        let mut switch_org_to = None;
        let mut stop_all = false;
        let mut stop_one: Option<kejian_core::Id> = None;
        let mut start_quick = false;
        let mut open_palette = false;
        let mut trigger_sync = false;
        let mut toggle_theme = false;
        let mut toggle_left = false;
        let mut toggle_right = false;
        let mut jump_conflicts = false;
        let mut jump_timeline = false;
        let mut jump_settings = false;
        let mut open_qnote = false;
        let mut ctx_menu_active = false;

        let has_left = matches!(self.active_tab, Tab::Tasks | Tab::Schedule | Tab::Notes);
        let left_is_open = if self.active_tab == Tab::Notes {
            self.notes_sidebar_open
        } else {
            self.workbench_sidebar_open
        };

        // 单行极简顶栏 (48px)：左品牌/折叠 + 中 5 主模块 Tab + 右高频图标工具组
        ui.column().w_fill().bg(surface).children(|ui| {
            ui.row()
                .w_fill()
                .h(48)
                .px(10)
                .gap(4)
                .items_center()
                .justify_between()
                .children(|ui| {
                    // 左侧：左栏开关 + 方案四 Logo + 中文名 + 组织（宽屏）
                    ui.row().gap(6).items_center().children(|ui| {
                        if has_left
                            && ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(if left_is_open && layout.show_left_inline {
                                    IconName::Sidebar
                                } else {
                                    IconName::SidebarCollapsed
                                })
                                .icon_only()
                                .tooltip("折叠/展开左侧导航栏")
                                .clicked()
                        {
                            toggle_left = true;
                        }
                        brand_logo(ui, 24.0);
                        if layout.show_brand_text {
                            ui.text(crate::platform::app_display_name())
                                .text_size(15)
                                .font_bold();
                        }
                        if layout.show_org_in_topbar
                            && !org_opts.is_empty()
                            && ui.select(&mut org_sel, &org_opts).small().w(128).changed()
                        {
                            switch_org_to = Some(org_sel);
                        }
                    });

                    // 中部：5 核心主模块胶囊条（+ 全屏时间轴激活时动态显示）
                    ui.container(
                        Style::row()
                            .p(3)
                            .gap(4)
                            .items_center()
                            .bg(t.muted)
                            .rounded(t.radius),
                    )
                    .children(|ui| {
                        let today_cnt = if self.settings.show_tab_badges {
                            self.snap
                                .tasks
                                .iter()
                                .filter(|tk| {
                                    crate::state::matches_workbench_scope(
                                        tk,
                                        crate::state::WorkbenchScope::Today,
                                    )
                                })
                                .count()
                        } else {
                            0
                        };
                        let ai_cnt = if self.settings.show_tab_badges {
                            self.snap.ai_pending.len()
                        } else {
                            0
                        };
                        for (idx, tab) in Tab::PRIMARY.into_iter().enumerate() {
                            let sel = self.active_tab == tab
                                || (tab == Tab::Tasks && self.active_tab == Tab::Timeline);
                            let base_lbl = if layout.compact_topbar_tabs {
                                tab.short_label()
                            } else {
                                match tab {
                                    Tab::Tasks if self.active_tab == Tab::Timeline => "时间轴",
                                    other => other.short_label(),
                                }
                            };
                            let badge_count = match tab {
                                Tab::Tasks if self.settings.show_tab_badges && today_cnt > 0 => {
                                    today_cnt
                                }
                                Tab::Ai if self.settings.show_tab_badges && ai_cnt > 0 => ai_cnt,
                                _ => 0,
                            };
                            ui.key(format!("top-tab-{}", tab.short_label()), |ui| {
                                ui.stack().children(|ui| {
                                    let btn = ui
                                        .button(base_lbl)
                                        .tooltip(format!("{} (Alt+{})", tab.label(), idx + 2));
                                    let clicked = if sel {
                                        btn.primary().small().clicked()
                                    } else {
                                        btn.ghost().small().clicked()
                                    };
                                    if clicked {
                                        self.active_tab = tab;
                                    }
                                    if badge_count > 0 {
                                        let count_str = if badge_count > 99 {
                                            "99+".to_string()
                                        } else {
                                            badge_count.to_string()
                                        };
                                        ui.container(
                                            Style::row()
                                                .absolute()
                                                .top(-4.0)
                                                .right(-4.0)
                                                .h(15.0)
                                                .min_w(15.0)
                                                .px(if badge_count >= 10 { 4.0 } else { 3.0 })
                                                .rounded(8.0)
                                                .items_center()
                                                .justify_center()
                                                .bg(cpui::Color::hex(0xEF4444))
                                                .border(1.5, surface),
                                        )
                                        .children(|ui| {
                                            ui.text(&count_str)
                                                .text_size(9.5)
                                                .font_bold()
                                                .text_color(cpui::Color::hex(0xFFFFFF));
                                        });
                                    }
                                });
                            });
                        }
                    });

                    // 右侧：计时胶囊 + ⌘K + 同步冲突 + 快速便签 + 右栏 + 主题 + 设置
                    ui.row().gap(4).items_center().children(|ui| {
                        let running_n = self.snap.running_timers.len();
                        if running_n > 0 {
                            let first_elapsed =
                                self.running_elapsed_secs(&self.snap.running_timers[0]);
                            let timers_snapshot: Vec<(kejian_core::Id, String)> = self
                                .snap
                                .running_timers
                                .iter()
                                .map(|tm| (tm.id, tm.title.clone()))
                                .collect();
                            let lbl = if layout.compact_timer_pill {
                                crate::theme::fmt_hms(first_elapsed)
                            } else {
                                format!("{running_n} ⏱ {}", crate::theme::fmt_hms(first_elapsed))
                            };
                            let resp = ui
                                .button(lbl)
                                .danger()
                                .small()
                                .tooltip("点击停止全部运行中计时器；右键单独停止")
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
                                if ui.menu_item("前往全屏时间轴").clicked() {
                                    jump_timeline = true;
                                }
                                if ui.menu_item("停止全部计时器").danger().clicked() {
                                    stop_all = true;
                                }
                            });
                        } else if ui
                            .button(if layout.compact_timer_pill { "" } else { "计时" })
                            .outline()
                            .small()
                            .icon(IconName::Play)
                            .tooltip("一键开始专注计时")
                            .clicked()
                        {
                            start_quick = true;
                        }

                        if ui
                            .button(if layout.compact_timer_pill { "" } else { "⌘K" })
                            .outline()
                            .small()
                            .icon(IconName::Search)
                            .tooltip("快速录入 / 命令面板 (⌘K / ⌘L)")
                            .clicked()
                        {
                            open_palette = true;
                        }

                        let conflict_n = self.snap.conflicts.len();
                        let sync_resp = if self.sync_progress.active {
                            let ratio = self
                                .sync_progress
                                .progress_ratio(self.snap.sync_status.connected)
                                .clamp(0.0, 1.0);
                            let pct = (ratio * 100.0).round() as u32;
                            let tip = if self.sync_progress.phase_detail.trim().is_empty() {
                                "正在同步中（点击查看进度）"
                            } else {
                                self.sync_progress.phase_detail.as_str()
                            };
                            ui.button(format!("同步 {pct}%"))
                                .primary()
                                .small()
                                .icon(IconName::Sync)
                                .tooltip(tip)
                                .response()
                        } else if conflict_n > 0 {
                            ui.button(format!("{conflict_n}"))
                                .danger()
                                .small()
                                .icon(IconName::Sync)
                                .tooltip("待裁决同步冲突（左键打开裁决，右键立即同步）")
                                .response()
                        } else {
                            let b = ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::Sync)
                                .icon_only()
                                .tooltip("双向同步与冲突（左键查看，右键立即同步）");
                            let r = b.response();
                            let _ = danger;
                            r
                        };
                        if sync_resp.clicked() {
                            jump_conflicts = true;
                        }
                        ui.context_menu(&sync_resp).children(|ui| {
                            ctx_menu_active = true;
                            if ui.menu_item("立即双向同步").clicked() {
                                trigger_sync = true;
                            }
                            if ui.menu_item("打开冲突裁决器").clicked() {
                                jump_conflicts = true;
                            }
                        });

                        if ui
                            .button("")
                            .ghost()
                            .small()
                            .icon(IconName::FileText)
                            .icon_only()
                            .tooltip("快速便签")
                            .clicked()
                        {
                            open_qnote = true;
                        }

                        if ui
                            .button("")
                            .ghost()
                            .small()
                            .icon(if self.right_panel_open && layout.show_right_inline {
                                IconName::PanelRight
                            } else {
                                IconName::PanelRightCollapsed
                            })
                            .icon_only()
                            .tooltip("折叠/展开右侧面板（工作台时间轴 / 上下文）(⌘⇧\\)")
                            .clicked()
                        {
                            toggle_right = true;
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

                        let settings_btn = ui
                            .button("")
                            .icon(IconName::Gear)
                            .icon_only()
                            .tooltip("设置（团队 / 导入导出 / AI 策略 / 外观与桌面）(Alt+8)");
                        let settings_clicked = if self.active_tab == Tab::Settings {
                            settings_btn.primary().small().clicked()
                        } else {
                            settings_btn.ghost().small().clicked()
                        };
                        if settings_clicked {
                            jump_settings = true;
                        }
                    });
                });

            divider_h(ui, border);
        });

        self.context_menu_open_this_frame |= ctx_menu_active;

        if let Some(oid) = switch_org_to {
            self.switch_org(oid);
        }
        if toggle_left {
            if layout.tier == crate::state::LayoutTier::Wide
                || layout.tier == crate::state::LayoutTier::Standard
            {
                if self.active_tab == Tab::Notes {
                    self.notes_sidebar_open = !self.notes_sidebar_open;
                } else {
                    self.workbench_sidebar_open = !self.workbench_sidebar_open;
                }
            } else {
                self.show_left_nav_sheet = true;
            }
        }
        if toggle_right {
            if layout.tier == crate::state::LayoutTier::Narrow {
                self.show_right_panel_sheet = true;
            } else {
                self.right_panel_open = !self.right_panel_open;
            }
        }
        if open_palette {
            self.show_command_palette = true;
            self.palette_query.clear();
            self.palette_selected_idx = 0;
        }
        if open_qnote {
            self.show_quick_note_sheet = true;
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
        if jump_settings {
            self.active_tab = Tab::Settings;
        }
        if toggle_theme {
            self.settings.dark_mode = !self.settings.dark_mode;
            self.persist_settings();
        }
    }

    fn handle_app_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::ConnectFailed { db_path, error } => {
                self.db_connect_error = Some((db_path, error.clone()));
                self.ai_busy = false;
                self.import_running = false;
                self.push_toast(ToastTone::Danger, format!("本地数据库连接失败：{error}"));
            }
            AppMsg::SnapshotLoaded(mut snap) => {
                self.heatmap_rev = self.heatmap_rev.wrapping_add(1);
                self.db_connect_error = None;
                let org_switched_or_first = self.loaded_org_id != Some(snap.active_org_id);
                let org_changed = self
                    .loaded_org_id
                    .is_some_and(|prev| prev != snap.active_org_id);
                self.loaded_org_id = Some(snap.active_org_id);
                if org_changed {
                    self.selected_task_id = None;
                    self.selected_note_id = None;
                    self.selected_folder_id = None;
                    self.loading_note_id = None;
                    self.open_note_tabs.clear();
                    self.note_nav_history.clear();
                    self.note_nav_idx = 0;
                    self.expanded_note_folders.clear();
                    self.known_note_folder_ids.clear();
                    self.note_search_hits.clear();
                    self.note_search_hits_query.clear();
                    self.note_search_hits_rev = self.note_search_hits_rev.wrapping_add(1);
                    self.note_search_debounce_at = None;
                    self.selected_revision_id = None;
                    self.selected_conflict_id = None;
                    self.selected_report_idx = None;
                    self.selected_heatmap_date = None;
                    self.hovered_heatmap_date = None;
                    self.adding_task_in_project = None;
                    self.project_task_draft.clear();
                    self.notes_tag_filter = None;
                    self.note_find_open = false;
                    self.note_find_query.clear();
                    self.note_find_idx = 0;
                    self.last_issued_api_token = None;
                    self.sync_progress = crate::state::SyncProgressVm::default();
                    self.sync_status_probed_org = None;
                    self.note_autosave_status = None;
                    self.note_in_flight_save = None;
                    self.pending_delete_timeline_block = None;
                    self.show_task_detail_sheet = false;
                    self.note_canvas.dirty = false;
                    self.source_split_dirty = false;
                    self.reset_note_editing_overlays();
                    self.settings.active_org_id = Some(snap.active_org_id);
                    self.persist_settings();
                }
                let prev_note = self.selected_note_id;
                let prev_task = self.selected_task_id;
                let prev_conflict = self.selected_conflict_id;
                // 在整包替换前保存用户尚未提交的交互态（P0-1：防后台同步/AI 追问冲掉勾选与合并草稿；跨组织切换时不沿用）
                let prev_ai_checked: std::collections::HashMap<kejian_core::Id, bool> =
                    if org_changed {
                        std::collections::HashMap::new()
                    } else {
                        self.snap
                            .ai_pending
                            .iter()
                            .map(|a| (a.id, a.checked))
                            .collect()
                    };
                let prev_conflicts: std::collections::HashMap<
                    kejian_core::Id,
                    (std::collections::HashMap<String, bool>, String),
                > = if org_changed {
                    std::collections::HashMap::new()
                } else {
                    self.snap
                        .conflicts
                        .iter()
                        .map(|c| {
                            let picks = c
                                .fields
                                .iter()
                                .map(|f| (f.field.clone(), f.pick_remote))
                                .collect();
                            (c.id, (picks, c.merged_note_body.clone()))
                        })
                        .collect()
                };
                let keep_existing_notes = snap.notes_unchanged && !org_changed;
                let preserved_active_note = if !org_changed && !keep_existing_notes {
                    self.selected_note_id.and_then(|sid| {
                        self.snap
                            .notes
                            .iter()
                            .find(|n| n.id == sid && !n.is_folder && n.body_loaded)
                            .map(|n| (n.id, n.body.clone(), n.format, std::sync::Arc::clone(&n.revisions)))
                    })
                } else {
                    None
                };
                if keep_existing_notes {
                    std::mem::swap(&mut snap.notes, &mut self.snap.notes);
                }
                self.snap = *snap;
                self.bump_tasks_rev();
                if keep_existing_notes {
                    // 非笔记域增量快照：绝不递增 notes_rev，避免重建万篇笔记索引/目录树/双链候选
                    self.snap_tags_rev = self.snap_tags_rev.wrapping_add(1).max(1);
                } else {
                    if let Some((pid, pbody, pfmt, prevs)) = preserved_active_note
                        && let Some(n) = self
                            .snap
                            .notes
                            .iter_mut()
                            .find(|n| n.id == pid && !n.is_folder && !n.body_loaded)
                    {
                        n.body = pbody;
                        n.format = pfmt;
                        n.body_loaded = true;
                        n.revisions = prevs;
                    }
                    self.bump_notes_rev();
                    self.ensure_note_index();
                }
                for a in &mut self.snap.ai_pending {
                    if let Some(&checked) = prev_ai_checked.get(&a.id) {
                        a.checked = checked;
                    }
                }
                for c in &mut self.snap.conflicts {
                    if let Some((picks, merged_body)) = prev_conflicts.get(&c.id) {
                        for f in &mut c.fields {
                            if let Some(&pick) = picks.get(&f.field) {
                                f.pick_remote = pick;
                            }
                        }
                        if !merged_body.is_empty() {
                            c.merged_note_body = merged_body.clone();
                        }
                    }
                }
                // 应用一次性持久自动回填守卫（用户主动清空 URL 后不再被 60s 同步回填）
                if !self.snap.sync_status.remote_url.is_empty() {
                    config::apply_autofill_guard(
                        &mut self.settings.remote_url,
                        &mut self.remote_url_autofilled,
                        &self.snap.sync_status.remote_url,
                    );
                }
                if !self.sync_progress.active {
                    self.sync_progress.sync_from_status(&self.snap.sync_status);
                }
                if !keep_existing_notes {
                    // 刷新已知文件夹集合，并按组织恢复/裁剪已保存的展开态（未记录文件夹默认保持折叠）
                    self.known_note_folder_ids.clear();
                    for n in &self.snap.notes {
                        if n.is_folder {
                            self.known_note_folder_ids.insert(n.id);
                        }
                    }
                    if org_switched_or_first {
                        self.expanded_note_folders = self
                            .settings
                            .expanded_folders_for_org(self.snap.active_org_id)
                            .into_iter()
                            .filter(|id| self.known_note_folder_ids.contains(id))
                            .collect();
                        self.sync_and_persist_expanded_folders();
                    } else {
                        let before_exp = self.expanded_note_folders.len();
                        self.expanded_note_folders
                            .retain(|id| self.known_note_folder_ids.contains(id));
                        if self.expanded_note_folders.len() != before_exp {
                            self.sync_and_persist_expanded_folders();
                        }
                    }
                    if self.selected_folder_id.is_some_and(|fid| {
                        !self
                            .note_ui_cache
                            .note_by_id
                            .get(&fid)
                            .and_then(|&idx| self.snap.notes.get(idx))
                            .is_some_and(|n| n.is_folder)
                    }) {
                        self.selected_folder_id = None;
                    }
                    self.open_note_tabs.retain(|id| {
                        self.note_ui_cache
                            .note_by_id
                            .get(id)
                            .and_then(|&idx| self.snap.notes.get(idx))
                            .is_some_and(|n| !n.is_folder)
                    });
                    if prev_note.is_none_or(|id| {
                        !self
                            .note_ui_cache
                            .note_by_id
                            .get(&id)
                            .and_then(|&idx| self.snap.notes.get(idx))
                            .is_some_and(|n| !n.is_folder)
                    }) {
                        if let Some(first) = self.snap.notes.iter().find(|n| !n.is_folder) {
                            let first_id = first.id;
                            let first_loaded = first.body_loaded;
                            let first_title = first.title.clone();
                            let first_body = first.body.clone();
                            let first_fmt = first.format;
                            self.selected_note_id = Some(first_id);
                            self.record_open_note_tab(first_id);
                            if !first_loaded && self.worker_tx.is_some() {
                                self.loading_note_id = Some(first_id);
                                self.note_body_draft.clear();
                                self.source_split_dirty = false;
                                self.note_canvas.dirty = false;
                                self.note_canvas.sync_from_note(
                                    Some(first_id),
                                    &first_title,
                                    "正在加载笔记内容…",
                                    kejian_core::NoteFormat::Markdown,
                                );
                                self.note_canvas.dirty = false;
                                self.send_cmd(WorkerCmd::LoadNoteDetail { note_id: first_id });
                            } else {
                                self.loading_note_id = None;
                                self.note_body_draft = kejian_notes::engine::doc_to_markdown(
                                    &first_body,
                                    &first_title,
                                    first_fmt,
                                );
                                self.source_split_dirty = false;
                                self.note_canvas.sync_from_note(
                                    Some(first_id),
                                    &first_title,
                                    &first_body,
                                    first_fmt,
                                );
                                if self.worker_tx.is_some()
                                    && self.note_ui_cache.backlinks_key
                                        != (Some(first_id), self.notes_rev)
                                {
                                    self.send_cmd(WorkerCmd::LoadNoteDetail { note_id: first_id });
                                }
                            }
                            self.reset_note_editing_overlays();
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
                            self.reset_note_editing_overlays();
                        }
                    } else if let Some(sel_id) = self.selected_note_id
                        && let Some((note_loaded, note_title, note_body, note_fmt)) = self
                            .note_ui_cache
                            .note_by_id
                            .get(&sel_id)
                            .and_then(|&idx| self.snap.notes.get(idx))
                            .filter(|n| !n.is_folder)
                            .map(|n| (n.body_loaded, n.title.clone(), n.body.clone(), n.format))
                        && !self.is_active_note_dirty()
                        && !self.note_in_flight_save.is_some_and(|(id, _)| id == sel_id)
                    {
                        if !note_loaded && self.worker_tx.is_some() {
                            if self.loading_note_id != Some(sel_id) {
                                self.loading_note_id = Some(sel_id);
                                self.send_cmd(WorkerCmd::LoadNoteDetail { note_id: sel_id });
                            }
                        } else {
                            if self.note_canvas.note_id != Some(sel_id)
                                || !self.note_canvas.matches_loaded_snapshot(
                                    Some(sel_id),
                                    &note_title,
                                    &note_body,
                                    note_fmt,
                                )
                            {
                                if self.note_editor_mode == crate::state::NoteEditorMode::Wysiwyg
                                    || self.note_canvas.note_id != Some(sel_id)
                                {
                                    self.note_body_draft = kejian_notes::engine::doc_to_markdown(
                                        &note_body,
                                        &note_title,
                                        note_fmt,
                                    );
                                    self.source_split_dirty = false;
                                }
                                self.note_canvas.sync_from_note(
                                    Some(sel_id),
                                    &note_title,
                                    &note_body,
                                    note_fmt,
                                );
                                self.reset_note_editing_overlays();
                            }
                            if self.worker_tx.is_some()
                                && self.note_ui_cache.backlinks_key != (Some(sel_id), self.notes_rev)
                            {
                                self.send_cmd(WorkerCmd::LoadNoteDetail { note_id: sel_id });
                            }
                        }
                    }
                }
                if prev_task.is_none_or(|id| !self.snap.tasks.iter().any(|t| t.id == id)) {
                    self.selected_task_id = self.snap.tasks.first().map(|t| t.id);
                }
                if prev_conflict.is_none_or(|id| !self.snap.conflicts.iter().any(|c| c.id == id)) {
                    self.selected_conflict_id = self.snap.conflicts.first().map(|c| c.id);
                }
                if self.snap.report_rows.is_empty() {
                    self.selected_report_idx = None;
                } else if self
                    .selected_report_idx
                    .is_none_or(|idx| idx >= self.snap.report_rows.len())
                {
                    self.selected_report_idx = Some(0);
                }
                self.refresh_tray();
            }
            AppMsg::Toast { tone, text } => self.push_toast(tone, text),
            AppMsg::ImportFinished(summary) => {
                self.import_running = false;
                if !summary.dry_run {
                    self.note_canvas.clear_missing_image_cache();
                }
                let img_part = if summary.images_imported > 0 {
                    format!(" 图片 +{}", summary.images_imported)
                } else {
                    String::new()
                };
                let att_part = if summary.attachments_imported > 0 {
                    format!(" 附件 +{}", summary.attachments_imported)
                } else {
                    String::new()
                };
                let msg = format!(
                    "导入 [{}] 完成：项目 +{} 任务 +{} 工时 +{} 笔记 +{}{}{} 跳过 {}",
                    summary.kind,
                    summary.projects_created,
                    summary.tasks_created,
                    summary.time_entries_created,
                    summary.notes_created,
                    img_part,
                    att_part,
                    summary.skipped_existing
                );
                self.last_import_summary = Some(summary);
                self.import_warnings_expanded = false;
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
            AppMsg::SyncProgress(p) => {
                self.sync_progress = *p;
            }
            AppMsg::SyncBindChoiceRequired(choice) => {
                self.pending_sync_bind_choice = Some(*choice);
                self.show_sync_bind_choice_modal = true;
            }
            AppMsg::RemoteBound { org_id } => {
                self.snap.active_org_id = org_id;
                self.settings.active_org_id = Some(org_id);
                self.sync_status_probed_org = None;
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
                    self.ensure_note_index();
                    if let Some(&idx) = self.note_ui_cache.note_by_id.get(&note_id)
                        && let Some(n) = self.snap.notes.get_mut(idx)
                    {
                        n.body = new_body.clone();
                        n.body_loaded = true;
                        if is_xml {
                            n.format = kejian_core::NoteFormat::Docxml;
                        }
                        saved_fmt = n.format;
                        title = n.title.clone();
                    }
                    self.bump_notes_rev();
                }
                if still_clean_same_note {
                    let should_resync_canvas = is_authoritative
                        || created_count > 0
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
                        self.reset_note_editing_overlays();
                    } else {
                        self.note_canvas
                            .mark_synced_snapshot(Some(note_id), &title, &new_body, saved_fmt);
                    }
                }
                if !(is_authoritative && silent) {
                    let now_hm = chrono::Local::now().format("%H:%M:%S");
                    self.note_autosave_status = Some(format!(
                        "{} {now_hm}",
                        if silent { "已自动保存" } else { "已保存" }
                    ));
                }
                if !silent {
                    self.push_toast(
                        ToastTone::Success,
                        format!("笔记已保存（已自动同步 {created_count} 项任务/工时）"),
                    );
                } else if created_count > 0 {
                    self.push_toast(
                        ToastTone::Info,
                        format!("已自动保存并提取 {created_count} 项任务/工时"),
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
                    self.sync_and_persist_expanded_folders();
                    self.selected_folder_id = Some(note_id);
                } else {
                    self.selected_note_id = Some(note_id);
                    self.record_open_note_tab(note_id);
                }
            }
            AppMsg::NoteHeaderPatched(patch) => {
                self.ensure_note_index();
                let mut tags_changed = false;
                let mut found = false;
                if let Some(&idx) = self.note_ui_cache.note_by_id.get(&patch.id)
                    && let Some(n) = self.snap.notes.get_mut(idx)
                {
                    found = true;
                    tags_changed = n.tags != patch.tags;
                    n.title = patch.title;
                    n.parent_note_id = patch.parent_note_id;
                    n.pinned = patch.pinned;
                    n.archived = patch.archived;
                    n.visibility = patch.visibility;
                    n.tags = patch.tags;
                    n.auto_extract_tasks = patch.auto_extract_tasks;
                    n.updated_label = patch.updated_label;
                    if n.is_folder {
                        self.known_note_folder_ids.insert(n.id);
                    }
                }
                if found {
                    self.notes_rev = self.notes_rev.wrapping_add(1).max(1);
                    if tags_changed {
                        self.snap_tags_rev = self.snap_tags_rev.wrapping_add(1).max(1);
                    }
                }
            }
            AppMsg::NoteDetailLoaded {
                note_id,
                title,
                body,
                format,
                revisions,
                backlinks,
                mentions,
            } => {
                if self.loading_note_id == Some(note_id) {
                    self.loading_note_id = None;
                }
                self.ensure_note_index();
                if let Some(&idx) = self.note_ui_cache.note_by_id.get(&note_id)
                    && let Some(n) = self.snap.notes.get_mut(idx)
                {
                    let title_changed = n.title != title;
                    n.title = title.clone();
                    n.body = body.clone();
                    n.format = format;
                    n.body_loaded = true;
                    n.revisions = std::sync::Arc::new(revisions);
                    if title_changed {
                        self.bump_notes_rev();
                    }
                }
                self.evict_distant_note_bodies();
                if self.selected_note_id == Some(note_id) {
                    if backlinks.is_empty() && mentions.is_empty() {
                        // 两段式首包：清空旧笔记遗留的反链，等待 NoteBacklinksLoaded 补发
                        self.note_ui_cache.backlinks.clear();
                        self.note_ui_cache.mentions.clear();
                        self.note_ui_cache.backlinks_key = (None, 0);
                    } else {
                        self.note_ui_cache.backlinks = backlinks;
                        self.note_ui_cache.mentions = mentions;
                        self.note_ui_cache.backlinks_key = (Some(note_id), self.notes_rev);
                    }
                    if !self.is_active_note_dirty()
                        && !self.note_in_flight_save.is_some_and(|(id, _)| id == note_id)
                    {
                        if self.note_editor_mode == crate::state::NoteEditorMode::SourceSplit {
                            self.note_body_draft =
                                kejian_notes::engine::doc_to_markdown(&body, &title, format);
                        } else {
                            self.note_body_draft.clear();
                        }
                        self.source_split_dirty = false;
                        self.note_canvas.dirty = false;
                        self.note_canvas
                            .sync_from_note(Some(note_id), &title, &body, format);
                        self.note_canvas.dirty = false;
                        self.reset_note_editing_overlays();
                    }
                }
            }
            AppMsg::NoteBacklinksLoaded {
                note_id,
                backlinks,
                mentions,
            } => {
                if self.selected_note_id == Some(note_id) {
                    self.note_ui_cache.backlinks = backlinks;
                    self.note_ui_cache.mentions = mentions;
                    self.note_ui_cache.backlinks_key = (Some(note_id), self.notes_rev);
                }
            }
            AppMsg::NoteSearchHits { seq, query, ids } => {
                if seq == self.note_search_seq && query == self.note_search.trim() {
                    self.note_search_hits_query = query;
                    self.note_search_hits = ids.into_iter().collect();
                    self.note_search_hits_rev = self.note_search_hits_rev.wrapping_add(1);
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
            AppMsg::DiagramRendered { key, result } => {
                self.note_canvas.apply_diagram_render(key, result);
            }
            AppMsg::NoteImageDecoded {
                note_id,
                url,
                persisted_local_url,
                decoded,
            } => {
                if let Some(ref local_url) = persisted_local_url
                    && let Some(ref raw) = decoded
                {
                    self.note_canvas
                        .apply_decoded_image(local_url.clone(), Some(raw.clone()));
                }
                self.note_canvas.apply_decoded_image(url.clone(), decoded);

                if let (Some(nid), Some(local_url)) = (note_id, persisted_local_url) {
                    let mut note_title = String::new();
                    self.ensure_note_index();
                    if let Some(&idx) = self.note_ui_cache.note_by_id.get(&nid)
                        && let Some(n) = self.snap.notes.get_mut(idx)
                    {
                        note_title = n.title.clone();
                        if n.body_loaded
                            && let Some(rewritten) = kejian_notes::rewrite_note_image_url(
                                &n.body,
                                n.format,
                                &url,
                                &local_url,
                            )
                        {
                            n.body = rewritten;
                        }
                    }
                    if self.selected_note_id == Some(nid) {
                        let was_dirty = self.is_active_note_dirty();
                        let _ = self.note_canvas.replace_image_url(&url, &local_url);
                        if self.note_editor_mode == crate::state::NoteEditorMode::SourceSplit
                            && !self.note_body_draft.is_empty()
                            && let Some(rewritten_draft) = kejian_notes::rewrite_note_image_url(
                                &self.note_body_draft,
                                kejian_core::NoteFormat::Markdown,
                                &url,
                                &local_url,
                            )
                        {
                            self.note_body_draft = rewritten_draft;
                        }
                        if !was_dirty {
                            self.note_canvas.dirty = false;
                            self.source_split_dirty = false;
                            self.note_canvas
                                .mark_synced_image_url_replaced(&note_title, &url, &local_url);
                            self.send_cmd(WorkerCmd::RewriteNoteImageUrl {
                                note_id: nid,
                                from_url: url,
                                to_url: local_url,
                            });
                        }
                    } else {
                        self.send_cmd(WorkerCmd::RewriteNoteImageUrl {
                            note_id: nid,
                            from_url: url,
                            to_url: local_url,
                        });
                    }
                }
            }
            AppMsg::AiReply { text } => {
                self.ai_busy = false;
                let near_bottom = self.ai_chat_max_scroll_y - self.ai_chat_scroll_y < 180.0;
                self.snap.ai_messages.push(crate::state::AiMessageVm {
                    id: uuid::Uuid::new_v4(),
                    role: "assistant".into(),
                    content: text,
                    timestamp: "刚刚".into(),
                });
                if near_bottom {
                    self.pending_ai_chat_scroll_bottom = true;
                }
            }
            AppMsg::ApiTokenIssued {
                name,
                access_token,
                expires_at,
            } => {
                self.last_issued_api_token = Some((name, access_token, expires_at));
            }
            AppMsg::Error(err) => {
                self.ai_busy = false;
                self.import_running = false;
                self.push_toast(ToastTone::Danger, err);
            }
        }
    }
}

impl App for KejianApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // Windows 运行期将 `.rsrc` 嵌入的多尺寸图标绑定到任务栏 ICON_BIG 与标题栏 ICON_SMALL
        crate::platform::apply_windows_window_icon(ui);

        // 驱动图表源码编辑 300ms 防抖到期重绘 & 运行中计时器每秒平滑刷新
        if self.active_tab == Tab::Notes {
            if self.note_canvas.flush_mature_diagram_debounces() {
                ui.request_repaint();
            } else if let Some(delay) = self.note_canvas.next_diagram_debounce_delay() {
                ui.request_repaint_after(delay);
            }
        }
        if !self.headless_demo && !self.snap.running_timers.is_empty() {
            ui.request_repaint_after(std::time::Duration::from_secs(1));
        }

        // 按 (dark_mode, accent_seed, compact) 缓存主题，仅变化时重建与下发
        let theme_key = (
            self.settings.dark_mode,
            self.settings.accent_seed,
            self.settings.compact,
        );
        if self.cached_theme.as_ref().map(|(k, _)| *k) != Some(theme_key) {
            let theme = build_theme(theme_key.0, theme_key.1, theme_key.2);
            ui.set_theme(theme);
            self.cached_theme = Some((theme_key, theme));
        }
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
        let danger = t.danger;
        let win_w = ui.window_size().0.max(MIN_WIN.0);
        let win_h = ui.window_size().1.max(MIN_WIN.1);
        let has_left = matches!(self.active_tab, Tab::Tasks | Tab::Schedule | Tab::Notes);
        let left_pref_open = if self.active_tab == Tab::Notes {
            self.notes_sidebar_open
        } else {
            self.workbench_sidebar_open
        };
        let saved_left_w = if self.active_tab == Tab::Notes {
            self.settings.notes_left_w
        } else {
            self.settings.workbench_left_w
        };
        let saved_right_w = if self.active_tab == Tab::Tasks {
            self.settings.workbench_right_w
        } else {
            self.settings.context_right_w
        };
        let layout = crate::state::AdaptiveLayout::compute(
            win_w,
            win_h,
            left_pref_open,
            self.right_panel_open,
            saved_left_w,
            saved_right_w,
            self.workbench_tl_mode,
            has_left,
            true,
        );
        self.header_text_focused = false;

        // 跨断点时自动关闭窄屏右栏抽屉与左导航抽屉，防止与内联画布/侧栏重叠
        if self.last_layout_tier == crate::state::LayoutTier::Narrow
            && layout.tier != crate::state::LayoutTier::Narrow
        {
            self.close_right_sheet_req = true;
        }
        if !self.last_show_left_inline && layout.show_left_inline {
            self.close_nav_sheet_req = true;
        }
        self.last_layout_tier = layout.tier;
        self.last_show_left_inline = layout.show_left_inline;
        self.last_show_right_inline = layout.show_right_inline;

        let mut left_w_mut = saved_left_w;
        let mut right_w_mut = saved_right_w;

        // 自适应三栏工作台壳层（单行极简顶栏 + 可拖拽左栏 / 弹性主区 / 可拖拽右栏，窄屏自动降级抽屉）
        ui.column().fill().bg(bg).children(|ui| {
            self.render_header(ui, layout);

            let mut retry_connect = false;
            let mut backup_and_reset = false;
            let mut copy_err_db_path: Option<String> = None;
            if let Some((db_path, err_text)) = self.db_connect_error.clone() {
                ui.container(
                    Style::column()
                        .w_fill()
                        .px(14)
                        .py(10)
                        .gap(4)
                        .bg(danger.alpha(0.08))
                        .border(1, danger.alpha(0.45)),
                )
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(10)
                        .children(|ui| {
                            ui.text("本地数据库连接失败")
                                .text_sm()
                                .font_semibold()
                                .text_color(danger);
                            ui.row().gap(6).items_center().children(|ui| {
                                if ui.button("重试连接").outline().small().clicked() {
                                    retry_connect = true;
                                }
                                if ui.button("备份旧库并重建").primary().small().clicked() {
                                    backup_and_reset = true;
                                }
                                if ui.button("复制路径").ghost().small().clicked() {
                                    copy_err_db_path = Some(db_path.clone());
                                }
                            });
                        });
                    ui.text(format!("路径：{db_path}  ·  原因：{err_text}"))
                        .text_sm()
                        .muted();
                });
            }
            if retry_connect {
                self.db_connect_error = None;
                self.send_cmd(WorkerCmd::ConnectAndLoad {
                    database_url: self.settings.database_url(),
                    active_org_id: self.settings.active_org_id,
                });
            } else if backup_and_reset {
                self.db_connect_error = None;
                self.send_cmd(WorkerCmd::BackupAndResetDb {
                    database_url: self.settings.database_url(),
                });
            }
            if let Some(p) = copy_err_db_path {
                self.copy_to_clipboard(&p, "已复制数据库路径");
            }

            let render_center = |app: &mut KejianApp, ui: &mut Ui<'_>| {
                let pad = layout.main_padding;
                if app.active_tab == Tab::Ai {
                    ui.column().fill().p(pad).gap(12).children(|ui| {
                        views::ai::render_main(app, ui);
                    });
                    return;
                }
                ui.key(("center-main-scroll", app.active_tab as u8), |ui| {
                    let ((), center_scroll_resp) =
                        ui.scroll().fill().children_with_response(|ui| {
                            ui.column()
                                .w_fill()
                                .p(pad)
                                .gap(12)
                                .children(|ui| match app.active_tab {
                                    Tab::Timeline => views::timeline::render_main(app, ui),
                                    Tab::Tasks => views::tasks::render_main(app, ui, layout),
                                    Tab::Schedule => views::schedule::render_main(app, ui),
                                    Tab::Notes => views::notes::render_main(app, ui, layout),
                                    Tab::Reports => {
                                        views::reports::render_main(app, ui, layout.kpi_cols)
                                    }
                                    Tab::Ai => {}
                                    Tab::SyncConflicts => {
                                        views::sync_conflicts::render_main(app, ui, layout.kpi_cols)
                                    }
                                    Tab::Settings => views::settings::render_main(app, ui),
                                });
                        });
                    if let Some(target_y) = app.pending_center_scroll_y.take() {
                        let y = target_y.max(0.0);
                        ui.set_scroll_offset(&center_scroll_resp, y);
                        app.last_center_scroll_y = y;
                    } else if app.active_tab == Tab::Timeline && app.timeline_canvas.consumed_wheel
                    {
                        ui.set_scroll_offset(&center_scroll_resp, app.last_center_scroll_y);
                    } else {
                        app.last_center_scroll_y = ui.scroll_offset(&center_scroll_resp);
                    }
                });
            };
            let render_right_slot = |app: &mut KejianApp, ui: &mut Ui<'_>| {
                if app.active_tab == Tab::Tasks {
                    views::timeline::render_workbench_pane(app, ui, layout);
                } else {
                    ui.container(Style::column().fill().bg(surface))
                        .children(|ui| {
                            ui.scroll().fill().children(|ui| {
                                ui.column().w_fill().p(14).gap(10).children(|ui| {
                                    match app.active_tab {
                                        Tab::Timeline => views::timeline::render_right(app, ui),
                                        Tab::Schedule => views::schedule::render_right(app, ui),
                                        Tab::Notes => views::notes::render_right(app, ui),
                                        Tab::Reports => views::reports::render_right(app, ui),
                                        Tab::Ai => views::ai::render_right(app, ui),
                                        Tab::SyncConflicts => {
                                            views::sync_conflicts::render_right(app, ui)
                                        }
                                        Tab::Settings => views::settings::render_right(app, ui),
                                        Tab::Tasks => {}
                                    }
                                });
                            });
                        });
                }
            };

            if layout.show_left_inline && layout.show_right_inline {
                ui.resizable(&mut left_w_mut)
                    .min(176)
                    .max(300)
                    .min_rest(620)
                    .first(|ui| {
                        ui.container(Style::column().fill().bg(surface)).children(|ui| {
                            if self.active_tab == Tab::Notes {
                                views::notes::render_left_sidebar(self, ui);
                            } else {
                                views::tasks::render_left_sidebar(self, ui, !layout.show_org_in_topbar);
                            }
                        });
                    })
                    .second(|ui| {
                        ui.resizable(&mut right_w_mut)
                            .size_second()
                            .min(280)
                            .max(660)
                            .min_rest(320)
                            .first(|ui| render_center(self, ui))
                            .second(|ui| render_right_slot(self, ui));
                    });
            } else if layout.show_left_inline {
                ui.resizable(&mut left_w_mut)
                    .min(176)
                    .max(300)
                    .min_rest(320)
                    .first(|ui| {
                        ui.container(Style::column().fill().bg(surface)).children(|ui| {
                            if self.active_tab == Tab::Notes {
                                views::notes::render_left_sidebar(self, ui);
                            } else {
                                views::tasks::render_left_sidebar(self, ui, !layout.show_org_in_topbar);
                            }
                        });
                    })
                    .second(|ui| render_center(self, ui));
            } else if layout.show_right_inline {
                ui.resizable(&mut right_w_mut)
                    .size_second()
                    .min(280)
                    .max(660)
                    .min_rest(320)
                    .first(|ui| render_center(self, ui))
                    .second(|ui| render_right_slot(self, ui));
            } else {
                render_center(self, ui);
            }
            let _ = border;
        });

        // 写回用户拖拽分隔条后的宽度，并在松手后一次性落盘（避免拖拽中每帧写磁盘）
        let mut resized_this_frame = false;
        if (left_w_mut - saved_left_w).abs() > 0.5 {
            resized_this_frame = true;
            if self.active_tab == Tab::Notes {
                self.settings.notes_left_w = left_w_mut.clamp(176.0, 300.0);
            } else {
                self.settings.workbench_left_w = left_w_mut.clamp(176.0, 300.0);
            }
        }
        if (right_w_mut - saved_right_w).abs() > 0.5 {
            resized_this_frame = true;
            if self.active_tab == Tab::Tasks {
                self.settings.workbench_right_w = right_w_mut.clamp(280.0, 660.0);
                // 用户手动拖宽/拖窄自动回切 Auto 语义
                self.workbench_tl_mode = crate::state::WorkbenchTimelineMode::Auto;
            } else {
                self.settings.context_right_w = right_w_mut.clamp(280.0, 660.0);
            }
        }
        if resized_this_frame {
            self.pending_layout_persist = true;
        } else if self.pending_layout_persist && !ui.input().down {
            self.pending_layout_persist = false;
            self.persist_settings();
        }

        // 任务行拖拽时的浮层预览
        if let Some(dragged) = ui.drag_payload::<crate::state::DraggedTask>().cloned() {
            ui.drag_preview(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.badge(crate::theme::fmt_minutes(dragged.estimate_minutes)).primary();
                    ui.text(&dragged.title).text_sm().font_semibold().truncate();
                });
            });
        }

        // 统一收口渲染全部模态框（记录关闭前标签/笔记，防止 CPUI end_dialog 焦点恢复将长画布滚动重置为 0）
        let tab_before_modals = self.active_tab;
        let note_before_modals = self.selected_note_id;
        views::modals::render_all(self, ui);

        self.track_note_edit_activity();

        if self.pending_image_insert {
            ui.request_repaint();
        }

        // Esc 守卫：仅当弹窗、树内联输入与富文本浮层均未打开时，才允许 Esc 触发关闭主窗至托盘
        let modal_is_open = views::modals::any_open(ui);
        let popup_closed = (modal_was_open && !modal_is_open)
            || (self.context_menu_was_open && !self.context_menu_open_this_frame);
        if popup_closed && self.active_tab == tab_before_modals {
            if self.active_tab == Tab::Notes
                && self.selected_note_id == note_before_modals
                && self.pending_note_scroll_y.is_none()
                && self.last_notes_scroll_y > 0.5
            {
                self.pending_note_scroll_y = Some(self.last_notes_scroll_y);
                self.note_scroll_guard = Some((self.last_notes_scroll_y, 4));
            }
            if self.pending_center_scroll_y.is_none() && self.last_center_scroll_y > 0.5 {
                self.pending_center_scroll_y = Some(self.last_center_scroll_y);
            }
        }

        // 全局键盘快捷键（模态框打开期间屏蔽，避免误切页面或触发保存）
        if !modal_was_open && !modal_is_open {
            if ui.shortcut_pressed(Shortcut::command('k'))
                || ui.shortcut_pressed(Shortcut::command('p'))
            {
                self.show_command_palette = true;
                self.palette_query.clear();
                self.palette_selected_idx = 0;
            } else if ui.shortcut_pressed(Shortcut::command('l')) {
                if self.active_tab == Tab::Tasks {
                    self.workbench_quick_add_focus_req = true;
                } else {
                    self.show_command_palette = true;
                    self.palette_query.clear();
                    self.palette_selected_idx = 0;
                }
            } else if ui.shortcut_pressed(Shortcut::command('\\').shift()) {
                if layout.tier == crate::state::LayoutTier::Narrow {
                    self.show_right_panel_sheet = true;
                } else {
                    self.right_panel_open = !self.right_panel_open;
                }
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
                    && !self.context_menu_was_open
                    && !self.context_menu_open_this_frame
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
                        let mode = if date == now.date_naive() {
                            crate::state::TimeRecordMode::StartNow
                        } else {
                            crate::state::TimeRecordMode::AlreadyDone
                        };
                        self.open_create_time_record_modal_with_mode(date, s, e, mode);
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
            && self.quick_add.open_popover.is_some()
        {
            self.quick_add.open_popover = None;
        } else if esc_pressed
            && !modal_was_open
            && !modal_is_open
            && self.pending_delete_timeline_block.is_some()
        {
            self.pending_delete_timeline_block = None;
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
            let reqs = self.note_canvas.take_pending_diagram_requests();
            if !reqs.is_empty() {
                for r in reqs {
                    let sent = self.worker_tx.as_ref().is_some_and(|tx| {
                        tx.send(WorkerCmd::RenderDiagram {
                            key: r.key,
                            kind: r.kind,
                            source: r.source.clone(),
                            dark: r.dark,
                            max_w: r.max_w,
                            dpr: r.dpr,
                        })
                        .is_ok()
                    });
                    if !sent {
                        self.note_canvas
                            .apply_diagram_render(r.key, Err("后台渲染不可用".into()));
                    }
                }
            }
            let img_reqs = self.note_canvas.take_pending_image_requests();
            if !img_reqs.is_empty() {
                let remote_mode = self.settings.remote_image_mode;
                let active_note = self.selected_note_id;
                for url in img_reqs {
                    let sent = self.worker_tx.as_ref().is_some_and(|tx| {
                        tx.send(WorkerCmd::DecodeNoteImage {
                            note_id: active_note,
                            url: url.clone(),
                            remote_mode,
                        })
                        .is_ok()
                    });
                    if !sent && !crate::remote_image::is_remote_image_url(&url) {
                        let decoded = crate::rich_canvas::decode_storage_image_raw(&url);
                        self.note_canvas.apply_decoded_image(url, decoded);
                    }
                }
            }
            if self.note_canvas.take_height_sync_needed()
                && let Some(ref bus) = self.bus
            {
                bus.wake();
            }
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
                let now_local = chrono::Local::now();
                if self.timeline_anchor_date == now_local.date_naive() {
                    use chrono::Timelike;
                    self.timeline_canvas
                        .ensure_minute_visible((now_local.hour() * 60 + now_local.minute()) as f32);
                }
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

fn spawn_os_open_path(path: &std::path::Path, reveal_only: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if reveal_only {
            cmd.arg("-R");
        }
        cmd.arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        let target = if reveal_only {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("explorer");
        if reveal_only {
            cmd.arg(format!("/select,{}", path.display()));
        } else {
            cmd.arg(path);
        }
        cmd.creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (path, reveal_only);
        Err("当前系统暂不支持打开本地附件".into())
    }
}

fn spawn_os_open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("explorer")
            .arg(url)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = url;
        Err("当前系统暂不支持打开外部链接".into())
    }
}

#[cfg(test)]
mod tests {
    use super::{NoteRenameSource, KejianApp};
    use crate::config::UiSettings;

    #[test]
    fn inline_rename_duplicate_tabs_and_expand_folders_work() {
        let mut app = KejianApp::for_demo(crate::state::Tab::Notes, false);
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
        let mut app = KejianApp::for_demo(crate::state::Tab::Notes, false);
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

        // 1. 切换笔记时自动静默冲刷脏笔记（SaveNote 必须严格先于 LoadNoteDetail）
        app.select_note(n1);
        assert!(matches!(
            rx.try_recv().expect("select_note loads n1 detail"),
            crate::bus::WorkerCmd::LoadNoteDetail { note_id } if note_id == n1
        ));
        assert!(rx.try_recv().is_err(), "no extra command after selecting n1");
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
        assert!(matches!(
            rx.try_recv().expect("select_note loads n2 detail after flush"),
            crate::bus::WorkerCmd::LoadNoteDetail { note_id } if note_id == n2
        ));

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

        // 5. 关闭当前标签时触发冲刷（先 SaveNote，再切回 n1 的 LoadNoteDetail）
        app.close_note_tab(n2);
        match rx.try_recv().expect("close_note_tab must flush dirty note") {
            crate::bus::WorkerCmd::SaveNote { note_id, silent, .. } => {
                assert_eq!(note_id, n2);
                assert!(silent);
            }
            _ => panic!("expected SaveNote command on close_note_tab"),
        }
        assert!(matches!(
            rx.try_recv().expect("close_note_tab loads fallback note detail"),
            crate::bus::WorkerCmd::LoadNoteDetail { note_id } if note_id == n1
        ));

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
        app.note_ui_cache.wl_rev = 42;
        app.note_ui_cache
            .outline
            .push((kejian_notes::fdl_core::model::BlockId(1), 1, "标题".into()));
        app.note_canvas
            .seed_test_image("/api/v1/notes/images/test.png", 2, 2, vec![255; 16]);
        app.last_issued_api_token = Some(("测试令牌".into(), "kj_secret_plaintext".into(), "2027-12-31".into()));
        assert_eq!(app.note_canvas.cached_image_count(), 1);

        app.on_main_window_closed();
        assert!(!app.should_quit);
        assert!(app.trim_heap_pending);
        assert!(app.last_issued_api_token.is_none());
        assert_eq!(app.note_ui_cache.wl_rev, 0);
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

    #[test]
    fn snapshot_loaded_preserves_ai_checked_conflicts_and_url_autofill_guard() {
        let mut app = super::KejianApp::for_demo(crate::state::Tab::Ai, false);
        let ai_id = uuid::Uuid::new_v4();
        let conf_id = uuid::Uuid::new_v4();
        let ent_id = uuid::Uuid::new_v4();

        let make_ai = |checked: bool| crate::state::PendingActionVm {
            id: ai_id,
            tool_name: "delete_task".into(),
            summary: "删除任务".into(),
            risk: kejian_core::RiskLevel::WriteHigh,
            diff_preview: "- task".into(),
            args_json: serde_json::json!({}),
            checked,
            status: "pending".into(),
        };
        let make_conflict = |pick_remote: bool, body: &str| crate::state::ConflictVm {
            id: conf_id,
            entity_type: "note".into(),
            entity_id: ent_id,
            title: "周报".into(),
            status: "open".into(),
            is_note: true,
            merged_note_body: body.into(),
            fields: vec![crate::state::ConflictFieldVm {
                field: "title".into(),
                kind: "text".into(),
                base: "旧".into(),
                local: "本".into(),
                remote: "远".into(),
                pick_remote,
                hunks: Vec::new(),
            }],
        };

        app.snap.ai_pending = vec![make_ai(false)];
        app.snap.conflicts = vec![make_conflict(true, "用户手写合并正文")];
        app.settings.remote_url.clear();
        app.remote_url_autofilled = false;

        // 首次快照自动填入远端 URL，并保留 AI 取消勾选与冲突勾选/正文
        let mut next1 = crate::state::WorkspaceSnapshot::demo();
        next1.sync_status.remote_url = "https://sync.example.com".into();
        next1.ai_pending = vec![make_ai(true)];
        next1.conflicts = vec![make_conflict(false, "远端默认覆盖")];
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(next1)));

        assert!(!app.snap.ai_pending[0].checked, "user unchecked AI action must survive snapshot");
        assert!(app.snap.conflicts[0].fields[0].pick_remote, "conflict field pick must survive snapshot");
        assert_eq!(app.snap.conflicts[0].merged_note_body, "用户手写合并正文");
        assert_eq!(app.settings.remote_url, "https://sync.example.com");

        // 用户主动清空 URL 后，再次收到快照不得重新填回
        app.settings.remote_url.clear();
        let mut next2 = crate::state::WorkspaceSnapshot::demo();
        next2.sync_status.remote_url = "https://sync.example.com".into();
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(next2)));
        assert!(
            app.settings.remote_url.is_empty(),
            "cleared remote_url must not be autofilled again"
        );
    }

    #[test]
    fn production_new_starts_empty_without_demo_orgs() {
        let mut app = KejianApp::new(UiSettings::default(), None);
        assert!(app.snap.orgs.is_empty(), "production startup must not show demo orgs");
        assert!(app.snap.tasks.is_empty());
        assert!(app.snap.notes.is_empty());
        assert_eq!(app.loaded_org_id, None);
        assert!(app.db_connect_error.is_none());
        assert_eq!(app.import_kind_key, "siyuan");

        app.headless_demo = true;
        let mut target = cpui::Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(crate::theme::build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        let uniq_empty: std::collections::HashSet<u32> =
            target.snapshot().pixels.iter().copied().collect();
        assert!(uniq_empty.len() > 20, "empty loading state should render cleanly");

        app.db_connect_error = Some((
            "/tmp/kejian.sqlite".into(),
            "Migration file of version 'm0004_sjgl_extensions' is missing".into(),
        ));
        ctx.frame(&mut target, &mut app);
        let uniq_err: std::collections::HashSet<u32> =
            target.snapshot().pixels.iter().copied().collect();
        assert!(uniq_err.len() > 20, "db error banner should render cleanly");

        // 有连接错误时调用 switch_org 不得伪造切换
        let fake_org = uuid::Uuid::new_v4();
        app.switch_org(fake_org);
        assert_ne!(app.snap.active_org_id, fake_org);
    }

    #[test]
    fn worker_real_multi_org_switch_replaces_content_and_resets_ui_state() {
        use kejian_core::entities::{ai_providers, members, notes, organizations, projects, tasks};
        use sea_orm::{ActiveModelTrait, Set};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("kejian.sqlite");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let (org_a, org_b, note_a, note_b, task_a, task_b) = rt.block_on(async {
            let backend = kejian_core::backend::KejianBackend::connect(&db_url, "seed-org")
                .await
                .expect("connect");
            let db = backend.db();
            let (user, org_a) = backend
                .bootstrap_local_user_with_locale(
                    "本地用户",
                    "local@kejian.local",
                    "local-kejian-pass",
                    Some("CNY"),
                )
                .await
                .expect("bootstrap");
            let now = chrono::Utc::now().naive_utc();

            let org_b_id = uuid::Uuid::new_v4();
            organizations::ActiveModel {
                id: Set(org_b_id),
                user_id: Set(user.id),
                name: Set("第二团队".into()),
                personal_team: Set(false),
                currency: Set("CNY".into()),
                number_format: Set("point-comma".into()),
                currency_format: Set("symbol-before".into()),
                date_format: Set("hyphen-separated-yyyy-mm-dd".into()),
                interval_format: Set("hours-minutes".into()),
                time_format: Set("24-hours".into()),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert org_b");
            members::ActiveModel {
                id: Set(uuid::Uuid::new_v4()),
                organization_id: Set(org_b_id),
                user_id: Set(user.id),
                role: Set(Some("owner".into())),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert member_b");

            let proj_a = uuid::Uuid::new_v4();
            let proj_b = uuid::Uuid::new_v4();
            for (pid, oid, name) in [(proj_a, org_a.id, "项目甲"), (proj_b, org_b_id, "项目乙")]
            {
                projects::ActiveModel {
                    id: Set(pid),
                    name: Set(name.into()),
                    color: Set("#3B63D6".into()),
                    organization_id: Set(oid),
                    is_billable: Set(true),
                    is_public: Set(true),
                    spent_time: Set(0),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("insert project");
            }

            let task_a = uuid::Uuid::new_v4();
            let task_b = uuid::Uuid::new_v4();
            for (tid, oid, pid, name) in [
                (task_a, org_a.id, proj_a, "任务甲"),
                (task_b, org_b_id, proj_b, "任务乙"),
            ] {
                tasks::ActiveModel {
                    id: Set(tid),
                    name: Set(name.into()),
                    project_id: Set(Some(pid)),
                    organization_id: Set(oid),
                    spent_time: Set(0),
                    status: Set("todo".into()),
                    priority: Set(0),
                    schedule_pinned: Set(false),
                    difficulty: Set("normal".into()),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("insert task");
            }

            let note_a = uuid::Uuid::new_v4();
            let note_b = uuid::Uuid::new_v4();
            for (nid, oid, title, body) in [
                (note_a, org_a.id, "笔记甲", "# 笔记甲内容"),
                (note_b, org_b_id, "笔记乙", "# 笔记乙内容"),
            ] {
                notes::ActiveModel {
                    id: Set(nid),
                    organization_id: Set(oid),
                    author_id: Set(user.id),
                    visibility: Set("org".into()),
                    title: Set(title.into()),
                    format: Set("markdown".into()),
                    body: Set(body.into()),
                    body_plain: Set(body.into()),
                    pinned: Set(false),
                    archived: Set(false),
                    tags: Set(serde_json::json!([])),
                    auto_extract_tasks: Set(true),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("insert note");
            }

            for (oid, name) in [
                (Some(org_a.id), "AI甲"),
                (Some(org_b_id), "AI乙"),
                (None, "AI全局"),
            ] {
                ai_providers::ActiveModel {
                    id: Set(uuid::Uuid::new_v4()),
                    organization_id: Set(oid),
                    name: Set(name.into()),
                    base_url: Set("https://example.invalid/v1".into()),
                    model: Set("gpt-test".into()),
                    enabled: Set(true),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("insert provider");
            }

            (org_a.id, org_b_id, note_a, note_b, task_a, task_b)
        });
        drop(rt);

        let (tx_msg, rx_msg) = std::sync::mpsc::channel();
        let bus = crate::bus::UiBus::new(tx_msg, cpui::Waker::new(|| {}));
        let (worker_tx, handle) = crate::worker::spawn_worker(bus);
        worker_tx
            .send(crate::bus::WorkerCmd::ConnectAndLoad {
                database_url: db_url,
                active_org_id: Some(org_a),
            })
            .expect("send connect");

        let recv_snap = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200)) {
                    if let crate::bus::AppMsg::SnapshotLoaded(s) = msg {
                        return s;
                    }
                }
            }
            panic!("timed out waiting for SnapshotLoaded");
        };

        let mut app = KejianApp::new(UiSettings::default(), None);
        app.headless_demo = true;

        let snap_a = recv_snap();
        assert_eq!(snap_a.orgs.len(), 2);
        assert_eq!(snap_a.active_org_id, org_a);
        assert!(snap_a.projects.iter().any(|p| p.name == "项目甲"));
        assert!(!snap_a.projects.iter().any(|p| p.name == "项目乙"));
        assert!(snap_a.providers.iter().any(|p| p.name == "AI甲"));
        assert!(snap_a.providers.iter().any(|p| p.name == "AI全局"));
        assert!(!snap_a.providers.iter().any(|p| p.name == "AI乙"));

        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(snap_a));
        app.last_issued_api_token = Some(("tok".into(), "secret".into(), "2030-01-01".into()));
        assert_eq!(app.selected_task_id, Some(task_a));
        assert_eq!(app.selected_note_id, Some(note_a));
        assert_eq!(app.open_note_tabs, vec![note_a]);

        worker_tx
            .send(crate::bus::WorkerCmd::SwitchOrg(org_b))
            .expect("send switch_org");
        let snap_b = recv_snap();
        assert_eq!(snap_b.active_org_id, org_b);
        assert!(snap_b.projects.iter().any(|p| p.name == "项目乙"));
        assert!(!snap_b.projects.iter().any(|p| p.name == "项目甲"));
        assert!(snap_b.providers.iter().any(|p| p.name == "AI乙"));
        assert!(snap_b.providers.iter().any(|p| p.name == "AI全局"));
        assert!(!snap_b.providers.iter().any(|p| p.name == "AI甲"));

        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(snap_b));
        assert_eq!(app.loaded_org_id, Some(org_b));
        assert_eq!(app.last_issued_api_token, None, "cross-org switch must wipe plaintext token");
        assert_eq!(app.selected_task_id, Some(task_b));
        assert_eq!(app.selected_note_id, Some(note_b));
        assert_eq!(app.open_note_tabs, vec![note_b]);
        assert_eq!(app.settings.active_org_id, Some(org_b));

        // 切换至不存在的组织应返回明确错误而非静默忽略
        worker_tx
            .send(crate::bus::WorkerCmd::SwitchOrg(uuid::Uuid::new_v4()))
            .expect("send invalid switch_org");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got_err = false;
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200))
                && matches!(msg, crate::bus::AppMsg::Error(_))
            {
                got_err = true;
                break;
            }
        }
        assert!(got_err, "invalid SwitchOrg must emit AppMsg::Error");

        let _ = worker_tx.send(crate::bus::WorkerCmd::Shutdown);
        handle.join().expect("join worker");
    }

    #[test]
    fn worker_migration_mismatch_emits_connect_failed_and_backup_reset_recovers() {
        use sea_orm::{ConnectionTrait, Statement};

        // 先单测伴生 WAL/SHM 文件无损重命名
        let dummy_dir = tempfile::tempdir().expect("dummy tempdir");
        let dummy_db = dummy_dir.path().join("dummy.sqlite");
        std::fs::write(&dummy_db, b"main").unwrap();
        std::fs::write(dummy_dir.path().join("dummy.sqlite-wal"), b"wal").unwrap();
        std::fs::write(dummy_dir.path().join("dummy.sqlite-shm"), b"shm").unwrap();
        let bak = crate::worker::backup_sqlite_files(&dummy_db)
            .expect("backup ok")
            .expect("backup path");
        assert!(!dummy_db.exists());
        assert_eq!(std::fs::read(&bak).unwrap(), b"main");
        assert_eq!(
            std::fs::read(dummy_dir.path().join(format!("{}-wal", bak.file_name().unwrap().to_str().unwrap()))).unwrap(),
            b"wal"
        );
        assert_eq!(
            std::fs::read(dummy_dir.path().join(format!("{}-shm", bak.file_name().unwrap().to_str().unwrap()))).unwrap(),
            b"shm"
        );

        // 构造旧版 seaql_migrations 不匹配库
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("kejian.sqlite");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let backend = kejian_core::backend::KejianBackend::connect(&db_url, "old-mig")
                .await
                .expect("connect");
            backend
                .db()
                .execute(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "UPDATE seaql_migrations SET version = 'm0004_sjgl_extensions' WHERE version = 'm0004_kejian_extensions'",
                ))
                .await
                .expect("tamper migration");
        });
        drop(rt);

        let (tx_msg, rx_msg) = std::sync::mpsc::channel();
        let bus = crate::bus::UiBus::new(tx_msg, cpui::Waker::new(|| {}));
        let (worker_tx, handle) = crate::worker::spawn_worker(bus);
        worker_tx
            .send(crate::bus::WorkerCmd::ConnectAndLoad {
                database_url: db_url.clone(),
                active_org_id: None,
            })
            .expect("send connect");

        let mut app = KejianApp::new(UiSettings::default(), None);
        app.headless_demo = true;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut got_connect_failed = false;
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200)) {
                if matches!(msg, crate::bus::AppMsg::ConnectFailed { .. }) {
                    app.handle_app_msg(msg);
                    got_connect_failed = true;
                    break;
                }
            }
        }
        assert!(got_connect_failed, "expected AppMsg::ConnectFailed");
        assert!(app.db_connect_error.is_some());

        // 未连接状态下 SwitchOrg 必须返回错误而非静默吞掉
        worker_tx
            .send(crate::bus::WorkerCmd::SwitchOrg(uuid::Uuid::new_v4()))
            .expect("send switch while disconnected");
        let mut got_switch_err = false;
        let err_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < err_deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200))
                && matches!(msg, crate::bus::AppMsg::Error(_))
            {
                got_switch_err = true;
                break;
            }
        }
        assert!(got_switch_err, "SwitchOrg while disconnected must emit AppMsg::Error");

        // 执行备份重建后应生成 .bak.* 文件并成功加载 SnapshotLoaded 清除 db_connect_error
        worker_tx
            .send(crate::bus::WorkerCmd::BackupAndResetDb {
                database_url: db_url,
            })
            .expect("send backup_and_reset");
        let reset_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut recovered = false;
        let mut seen = Vec::new();
        while std::time::Instant::now() < reset_deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200)) {
                match &msg {
                    crate::bus::AppMsg::SnapshotLoaded(_) => {
                        app.handle_app_msg(msg);
                        recovered = true;
                        break;
                    }
                    crate::bus::AppMsg::ConnectFailed { db_path, error } => {
                        seen.push(format!("ConnectFailed({db_path}: {error})"));
                    }
                    crate::bus::AppMsg::Error(e) => seen.push(format!("Error({e})")),
                    crate::bus::AppMsg::Toast { text, .. } => seen.push(format!("Toast({text})")),
                    _ => seen.push("other".into()),
                }
            }
        }
        assert!(
            recovered,
            "BackupAndResetDb must recover with SnapshotLoaded; seen={seen:?}"
        );
        assert!(app.db_connect_error.is_none());
        let has_bak = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("kejian.sqlite.bak."));
        assert!(has_bak, "BackupAndResetDb must preserve old db as .bak.<ts>");

        let _ = worker_tx.send(crate::bus::WorkerCmd::Shutdown);
        handle.join().expect("join worker");
    }

    #[test]
    fn worker_create_organization_persists_switches_and_validates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("kejian.sqlite");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

        let (tx_msg, rx_msg) = std::sync::mpsc::channel();
        let bus = crate::bus::UiBus::new(tx_msg, cpui::Waker::new(|| {}));
        let (worker_tx, handle) = crate::worker::spawn_worker(bus);
        worker_tx
            .send(crate::bus::WorkerCmd::ConnectAndLoad {
                database_url: db_url,
                active_org_id: None,
            })
            .expect("send connect");

        let recv_snap = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200))
                    && let crate::bus::AppMsg::SnapshotLoaded(s) = msg
                {
                    return s;
                }
            }
            panic!("timed out waiting for SnapshotLoaded");
        };

        let mut app = KejianApp::new(UiSettings::default(), None);
        app.headless_demo = true;

        let initial = recv_snap();
        assert_eq!(initial.orgs.len(), 1);
        let default_org_id = initial.orgs[0].id;
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(initial));

        worker_tx
            .send(crate::bus::WorkerCmd::CreateOrganization {
                name: "产品研发空间".into(),
            })
            .expect("send create_org");
        let after = recv_snap();
        assert_eq!(after.orgs.len(), 2);
        assert_eq!(after.orgs[0].id, default_org_id, "personal org should stay first");
        assert_eq!(after.orgs[1].name, "产品研发空间");
        let new_org_id = after.orgs[1].id;
        assert_eq!(after.active_org_id, new_org_id);
        assert!(!after.orgs[1].currency_customized);
        assert_eq!(after.members.len(), 1);
        assert_eq!(after.members[0].role, "owner");

        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(after));
        assert_eq!(app.loaded_org_id, Some(new_org_id));
        assert_eq!(app.settings.active_org_id, Some(new_org_id));

        // 空白名称必须被后台拒绝且返回 Error
        worker_tx
            .send(crate::bus::WorkerCmd::CreateOrganization {
                name: "   ".into(),
            })
            .expect("send blank create_org");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got_err = false;
        while std::time::Instant::now() < deadline {
            if let Ok(msg) = rx_msg.recv_timeout(std::time::Duration::from_millis(200))
                && matches!(msg, crate::bus::AppMsg::Error(_))
            {
                got_err = true;
                break;
            }
        }
        assert!(got_err, "blank org name must emit AppMsg::Error");

        let _ = worker_tx.send(crate::bus::WorkerCmd::Shutdown);
        handle.join().expect("join worker");
    }

    #[test]
    fn folders_default_collapsed_lazy_load_guard_and_offscreen_15k_notes() {
        use crate::state::NoteVm;

        let mut app = KejianApp::for_demo(crate::state::Tab::Notes, false);
        assert!(
            app.expanded_note_folders.is_empty(),
            "folders must be collapsed by default on startup"
        );

        // SnapshotLoaded 新增文件夹也不得自动展开
        let mut next_snap = crate::state::WorkspaceSnapshot::demo();
        let new_folder_id = uuid::Uuid::from_u128(0x7777_0001);
        next_snap.notes.push(NoteVm {
            id: new_folder_id,
            title: "新导入根目录".into(),
            visibility: "private".into(),
            body: String::new(),
            body_loaded: true,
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
            updated_label: String::new(),
            outline: vec![],
            backlinks: vec![],
            revisions: std::sync::Arc::new(vec![]),
        });
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(next_snap)));
        assert!(
            app.expanded_note_folders.is_empty(),
            "SnapshotLoaded must keep folders collapsed by default"
        );

        // 懒加载保护：loading_note_id 匹配期间保存/冲刷必须被拦截，不发出 SaveNote
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.worker_tx = Some(tx);
        let unloaded_id = uuid::Uuid::from_u128(0x7777_0002);
        app.snap.notes.push(NoteVm {
            id: unloaded_id,
            title: "待懒加载笔记".into(),
            visibility: "private".into(),
            body: String::new(),
            body_loaded: false,
            project_id: None,
            project_name: None,
            task_id: None,
            parent_note_id: Some(new_folder_id),
            format: kejian_core::NoteFormat::Docxml,
            is_folder: false,
            pinned: false,
            archived: false,
            auto_extract_tasks: true,
            tags: vec![],
            updated_label: String::new(),
            outline: vec![],
            backlinks: vec![],
            revisions: std::sync::Arc::new(vec![]),
        });
        app.bump_notes_rev();
        app.select_note(unloaded_id);
        assert_eq!(app.loading_note_id, Some(unloaded_id));
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::bus::WorkerCmd::LoadNoteDetail { note_id }) if note_id == unloaded_id
        ));
        app.note_canvas.dirty = true;
        app.save_active_note();
        app.flush_dirty_note_if_needed();
        assert!(
            rx.try_recv().is_err(),
            "must not emit SaveNote while loading_note_id is active"
        );
        app.note_canvas.dirty = false;

        // NoteDetailLoaded 填充正文、修订与反链，并触发超 16 篇远端正文回收
        for i in 0..20usize {
            app.snap.notes.push(NoteVm {
                id: uuid::Uuid::from_u128(0x8888_0000 + i as u128),
                title: format!("已加载{i}"),
                visibility: "private".into(),
                body: format!("# 正文 {i}"),
                body_loaded: true,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: Some(new_folder_id),
                format: kejian_core::NoteFormat::Markdown,
                is_folder: false,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: String::new(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
        }
        app.handle_app_msg(crate::bus::AppMsg::NoteDetailLoaded {
            note_id: unloaded_id,
            title: "待懒加载笔记".into(),
            body: "# 真实正文".into(),
            format: kejian_core::NoteFormat::Markdown,
            revisions: vec![],
            backlinks: vec![(new_folder_id, "引用源".into(), "摘要".into())],
            mentions: vec![],
        });
        assert_eq!(app.loading_note_id, None);
        assert_eq!(app.note_ui_cache.backlinks.len(), 1);
        let loaded_after = app
            .snap
            .notes
            .iter()
            .filter(|n| !n.is_folder && n.body_loaded)
            .count();
        assert!(loaded_after <= 16, "distant note bodies must be evicted: {loaded_after}");

        // 15,000 篇笔记下 Offscreen 渲染折叠态与展开态均流畅无 panic
        let mut big = KejianApp::for_demo(crate::state::Tab::Notes, false);
        let big_root = uuid::Uuid::from_u128(0x9999_0000);
        big.snap.notes.push(NoteVm {
            id: big_root,
            title: "格物".into(),
            visibility: "private".into(),
            body: String::new(),
            body_loaded: true,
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
            updated_label: String::new(),
            outline: vec![],
            backlinks: vec![],
            revisions: std::sync::Arc::new(vec![]),
        });
        for i in 0..15_000usize {
            big.snap.notes.push(NoteVm {
                id: uuid::Uuid::from_u128(0x9999_0001 + i as u128),
                title: format!("万卷笔记 {i}"),
                visibility: "private".into(),
                body: String::new(),
                body_loaded: false,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: Some(big_root),
                format: kejian_core::NoteFormat::Docxml,
                is_folder: false,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: String::new(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
        }
        big.bump_notes_rev();
        let mut target = cpui::Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(crate::theme::build_theme(false, big.settings.accent_seed, false));
        ctx.frame(&mut target, &mut big);
        big.toggle_note_folder(big_root);
        ctx.frame(&mut target, &mut big);
    }

    #[test]
    fn expanded_folders_persist_across_restart_and_org_switch() {
        use crate::state::NoteVm;

        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("desktop.toml");

        let mk_folder = |id: uuid::Uuid, title: &str| NoteVm {
            id,
            title: title.into(),
            visibility: "private".into(),
            body: String::new(),
            body_loaded: true,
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
            updated_label: String::new(),
            outline: vec![],
            backlinks: vec![],
            revisions: std::sync::Arc::new(vec![]),
        };
        let mk_snap = |org_id: uuid::Uuid, folders: Vec<(uuid::Uuid, &str)>| {
            let mut s = crate::state::WorkspaceSnapshot::empty();
            s.active_org_id = org_id;
            for (id, title) in folders {
                s.notes.push(mk_folder(id, title));
            }
            s
        };

        let org_a = uuid::Uuid::from_u128(0xAAAA_1001);
        let org_b = uuid::Uuid::from_u128(0xBBBB_1001);
        let fa1 = uuid::Uuid::from_u128(0x00A1_0001);
        let fa2 = uuid::Uuid::from_u128(0x00A1_0002);
        let fa3 = uuid::Uuid::from_u128(0x00A1_0003);
        let fb1 = uuid::Uuid::from_u128(0x00B1_0001);
        let fb2 = uuid::Uuid::from_u128(0x00B1_0002);

        let mut app = KejianApp::new(UiSettings::default(), None);
        app.headless_demo = true;

        // 1. org_a 首次加载：默认全部折叠
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(mk_snap(
            org_a,
            vec![(fa1, "甲一"), (fa2, "甲二")],
        ))));
        assert!(app.expanded_note_folders.is_empty());

        // 2. 展开 -> 记忆；再收起 -> 清空；再展开 fa1
        app.toggle_note_folder(fa1);
        assert!(app.expanded_note_folders.contains(&fa1));
        assert!(app.settings.expanded_folders_for_org(org_a).contains(&fa1));
        app.toggle_note_folder(fa1);
        assert!(app.expanded_note_folders.is_empty());
        assert!(!app.settings.expanded_note_folders.contains_key(&org_a.to_string()));
        app.toggle_note_folder(fa1);

        // 3. 切到 org_b：默认折叠，展开 fb2，且不影响 org_a 的记忆
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(mk_snap(
            org_b,
            vec![(fb1, "乙一"), (fb2, "乙二")],
        ))));
        assert!(app.expanded_note_folders.is_empty());
        app.toggle_note_folder(fb2);
        assert!(app.settings.expanded_folders_for_org(org_a).contains(&fa1));
        assert!(app.settings.expanded_folders_for_org(org_b).contains(&fb2));

        // 4. 模拟重启：写入临时 desktop.toml 并重新加载，新增 fa3 应默认折叠
        app.settings.save_to(&cfg_path).expect("save temp settings");
        let reloaded = UiSettings::load_from(&cfg_path);
        let mut restarted = KejianApp::new(reloaded, None);
        restarted.headless_demo = true;
        assert!(restarted.expanded_note_folders.is_empty());

        restarted.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(mk_snap(
            org_a,
            vec![(fa1, "甲一"), (fa2, "甲二"), (fa3, "新导入目录")],
        ))));
        assert_eq!(restarted.expanded_note_folders.len(), 1);
        assert!(restarted.expanded_note_folders.contains(&fa1));
        assert!(!restarted.expanded_note_folders.contains(&fa2));
        assert!(!restarted.expanded_note_folders.contains(&fa3));

        // 5. 切到 org_b：恢复 fb2
        restarted.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(mk_snap(
            org_b,
            vec![(fb1, "乙一"), (fb2, "乙二")],
        ))));
        assert_eq!(restarted.expanded_note_folders.len(), 1);
        assert!(restarted.expanded_note_folders.contains(&fb2));

        // 6. 同组织刷新删除 fb2：自动裁剪内存集合与配置记录
        restarted.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(mk_snap(
            org_b,
            vec![(fb1, "乙一")],
        ))));
        assert!(restarted.expanded_note_folders.is_empty());
        assert!(restarted.settings.expanded_folders_for_org(org_b).is_empty());
        assert!(restarted.settings.expanded_folders_for_org(org_a).contains(&fa1));
    }

    #[test]
    fn open_note_tabs_caps_recent_promotes_hidden_and_renders_single_row_offscreen() {
        use crate::state::{NoteVm, MAX_OPEN_NOTE_TABS};

        let mut app = KejianApp::for_demo(crate::state::Tab::Notes, false);
        app.note_tabs_visible_cap = 4;
        app.open_note_tabs.clear();
        let ids: Vec<uuid::Uuid> = (0..24usize)
            .map(|i| uuid::Uuid::from_u128(0xABCD_0000 + i as u128))
            .collect();
        for (i, &id) in ids.iter().enumerate() {
            app.snap.notes.push(NoteVm {
                id,
                title: format!(
                    "[教程3.0] 草履虫也能学会的 Clash 配置：UI界面一键配置精确分流、链式代理 #{i}"
                ),
                visibility: "private".into(),
                body: format!("# 正文 {i}"),
                body_loaded: true,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: None,
                format: kejian_core::NoteFormat::Markdown,
                is_folder: false,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: "刚刚".into(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
        }
        app.bump_notes_rev();

        for &id in &ids {
            app.select_note(id);
        }
        assert_eq!(app.open_note_tabs.len(), MAX_OPEN_NOTE_TABS);
        assert_eq!(app.open_note_tabs.first().copied(), Some(ids[8]));
        assert_eq!(app.open_note_tabs.last().copied(), Some(ids[23]));

        // 点击可见窗口内页签不打乱顺序
        let order_before = app.open_note_tabs.clone();
        app.select_note(ids[21]);
        assert_eq!(app.open_note_tabs, order_before);

        // 点击隐藏区较早页签会提升至末尾
        app.select_note(ids[9]);
        assert_eq!(app.open_note_tabs.last().copied(), Some(ids[9]));
        assert_eq!(app.open_note_tabs.len(), MAX_OPEN_NOTE_TABS);

        // Offscreen 单行渲染无 panic 且可见容量落在 1..=8
        let mut target = cpui::Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(crate::theme::build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        assert!((1..=8).contains(&app.note_tabs_visible_cap));
    }

    #[test]
    fn non_notes_snapshot_patch_two_phase_load_and_palette_cache_work() {
        use crate::state::NoteVm;

        let mut app = KejianApp::for_demo(crate::state::Tab::Notes, false);
        let note_id = app.selected_note_id.expect("initial note");
        let rev_before = app.notes_rev;
        let orig_note_count = app.snap.notes.len();

        // 1. notes_unchanged=true 快照保留已有笔记且不递增 notes_rev
        let mut non_notes_snap = crate::state::WorkspaceSnapshot::demo();
        non_notes_snap.notes.clear();
        non_notes_snap.notes_unchanged = true;
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(non_notes_snap)));
        assert_eq!(app.notes_rev, rev_before);
        assert_eq!(app.snap.notes.len(), orig_note_count);

        // 2. NoteHeaderPatched 原地更新单篇元数据
        app.handle_app_msg(crate::bus::AppMsg::NoteHeaderPatched(Box::new(
            crate::bus::NoteHeaderPatch {
                id: note_id,
                title: "已原地重命名".into(),
                parent_note_id: None,
                pinned: true,
                archived: false,
                visibility: "org".into(),
                tags: vec!["性能优化".into()],
                auto_extract_tasks: false,
                updated_label: "刚刚".into(),
            },
        )));
        assert!(app.notes_rev > rev_before);
        app.ensure_note_index();
        let patched = &app.snap.notes[app.note_ui_cache.note_by_id[&note_id]];
        assert_eq!(patched.title, "已原地重命名");
        assert!(patched.pinned);
        assert_eq!(patched.tags, vec!["性能优化"]);

        // 3. 两段式 NoteDetailLoaded + NoteBacklinksLoaded
        //    标题未变时绝不递增 notes_rev（防万篇全库索引/目录树/双链候选风暴），且 Wysiwyg 模式不急切生成 draft
        let rev_before_detail = app.notes_rev;
        app.note_editor_mode = crate::state::NoteEditorMode::Wysiwyg;
        app.note_body_draft = "stale-draft".into();
        app.handle_app_msg(crate::bus::AppMsg::NoteDetailLoaded {
            note_id,
            title: "已原地重命名".into(),
            body: "# 极速首帧".into(),
            format: kejian_core::NoteFormat::Markdown,
            revisions: vec![],
            backlinks: vec![],
            mentions: vec![],
        });
        assert_eq!(
            app.notes_rev, rev_before_detail,
            "unchanged title in NoteDetailLoaded must not bump notes_rev"
        );
        assert!(
            app.note_body_draft.is_empty(),
            "Wysiwyg NoteDetailLoaded must not eagerly populate note_body_draft"
        );
        assert!(app.note_ui_cache.backlinks.is_empty());
        assert_eq!(app.note_ui_cache.backlinks_key, (None, 0));
        app.handle_app_msg(crate::bus::AppMsg::NoteBacklinksLoaded {
            note_id,
            backlinks: vec![(uuid::Uuid::from_u128(0x1111), "来源笔记".into(), "摘要".into())],
            mentions: vec![],
        });
        assert_eq!(app.note_ui_cache.backlinks.len(), 1);
        assert_eq!(
            app.note_ui_cache.backlinks_key,
            (Some(note_id), app.notes_rev)
        );
        // 标题确实变化时必须递增 notes_rev
        app.handle_app_msg(crate::bus::AppMsg::NoteDetailLoaded {
            note_id,
            title: "详情回填新标题".into(),
            body: "# 极速首帧".into(),
            format: kejian_core::NoteFormat::Markdown,
            revisions: vec![],
            backlinks: vec![],
            mentions: vec![],
        });
        assert!(
            app.notes_rev > rev_before_detail,
            "changed title in NoteDetailLoaded must bump notes_rev"
        );
        // evict_distant_note_bodies 不得递增 notes_rev
        let rev_before_evict = app.notes_rev;
        for i in 0..20usize {
            app.snap.notes.push(NoteVm {
                id: uuid::Uuid::from_u128(0x7700 + i as u128),
                title: format!("远端已加载-{i}"),
                visibility: "private".into(),
                body: "正文".into(),
                body_loaded: true,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: None,
                format: kejian_core::NoteFormat::Markdown,
                is_folder: false,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: String::new(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
        }
        app.evict_distant_note_bodies();
        assert_eq!(
            app.notes_rev, rev_before_evict,
            "evict_distant_note_bodies must not bump notes_rev"
        );

        // 4. O(1) can_nav_back / can_nav_forward
        let second_id = app
            .snap
            .notes
            .iter()
            .find(|n| !n.is_folder && n.id != note_id)
            .map(|n| n.id)
            .expect("second note");
        app.select_note(second_id);
        app.ensure_note_index();
        assert!(app.can_nav_back());
        assert!(!app.can_nav_forward());
        app.nav_back();
        assert_eq!(app.selected_note_id, Some(note_id));
        assert!(app.can_nav_forward());

        // 5. 15,000 篇笔记下零克隆命令面板过滤准确且快速
        for i in 0..15_000usize {
            app.snap.notes.push(NoteVm {
                id: uuid::Uuid::from_u128(0xEEEE_0000 + i as u128),
                title: if i == 14_999 {
                    "万卷检索目标".into()
                } else {
                    format!("普通笔记 {i}")
                },
                visibility: "private".into(),
                body: String::new(),
                body_loaded: false,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: None,
                format: kejian_core::NoteFormat::Markdown,
                is_folder: false,
                pinned: false,
                archived: false,
                auto_extract_tasks: false,
                tags: vec!["归档".into()],
                updated_label: String::new(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
        }
        app.bump_notes_rev();
        let hits = crate::views::modals::build_palette_entries_from_snap(
            "万卷检索目标",
            &app.snap.notes,
            &app.snap.tasks,
        );
        assert!(hits.iter().any(|e| e.label == "万卷检索目标"));
        let empty = crate::views::modals::build_palette_entries_from_snap(
            "",
            &app.snap.notes,
            &app.snap.tasks,
        );
        assert!(empty.len() <= 22);
    }

    #[test]
    fn notes_tags_sidebar_search_includes_db_body_hits_and_pinyin() {
        let mut app = KejianApp::for_demo(crate::state::Tab::Notes, false);
        app.notes_sidebar_mode = crate::state::NotesSidebarMode::Tags;
        let target_idx = app
            .snap
            .notes
            .iter()
            .position(|n| !n.is_folder)
            .expect("at least one note");
        let target_id = app.snap.notes[target_idx].id;
        app.snap.notes[target_idx].title = "读书笔记".into();
        app.snap.notes[target_idx].body = "隐藏内容".into();
        app.snap.notes[target_idx].body_loaded = false;
        app.bump_notes_rev();

        // 1. 搜索仅存在于正文的关键词，初始未收到 DB 命中时列表不包含该笔记
        app.note_search = "仅正文词".into();
        app.note_search_seq = 1;
        let mut target = cpui::Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(crate::theme::build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        assert!(
            !app.note_ui_cache
                .tag_note_indices
                .iter()
                .any(|&i| app.snap.notes[i].id == target_id)
        );

        // 2. 收到异步 DB 正文命中后，tag_notes_key 随 note_search_hits_rev 失效并立刻显示
        app.handle_app_msg(crate::bus::AppMsg::NoteSearchHits {
            seq: 1,
            query: "仅正文词".into(),
            ids: vec![target_id],
        });
        ctx.frame(&mut target, &mut app);
        assert!(
            app.note_ui_cache
                .tag_note_indices
                .iter()
                .any(|&i| app.snap.notes[i].id == target_id),
            "tags sidebar must retain DB body hits"
        );

        // 3. 标签视图下同样支持拼音检索标题
        app.note_search = "dsbj".into();
        ctx.frame(&mut target, &mut app);
        assert!(
            app.note_ui_cache
                .tag_note_indices
                .iter()
                .any(|&i| app.snap.notes[i].id == target_id),
            "tags sidebar must support pinyin search"
        );
    }

    #[test]
    fn org_switch_clears_heatmap_selection_state() {
        let mut app = KejianApp::for_demo(crate::state::Tab::Reports, false);
        let d = chrono::NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        app.selected_heatmap_date = Some(d);
        app.hovered_heatmap_date = Some(d);
        app.loaded_org_id = Some(uuid::Uuid::new_v4());
        let mut next = crate::state::WorkspaceSnapshot::demo();
        next.active_org_id = uuid::Uuid::new_v4();
        let prev_rev = app.heatmap_rev;
        app.handle_app_msg(crate::bus::AppMsg::SnapshotLoaded(Box::new(next)));
        assert!(app.selected_heatmap_date.is_none());
        assert!(app.hovered_heatmap_date.is_none());
        assert_eq!(app.heatmap_rev, prev_rev.wrapping_add(1));
    }

    #[test]
    fn main_window_options_enables_cpui_050_flags() {
        let app = KejianApp::for_demo(crate::state::Tab::Timeline, false);
        let opts = app.main_window_options();
        assert!(opts.pause_loading_when_unfocused);
        assert!(opts.popups_outside);
        assert_eq!(
            opts.spare_surface_idle_timeout,
            Some(std::time::Duration::from_millis(500))
        );
    }

    #[test]
    fn timeline_jump_today_focuses_current_local_minute() {
        use chrono::Timelike;
        let mut app = KejianApp::for_demo(crate::state::Tab::Timeline, false);
        // 先故意移到远离当前时刻的位置
        app.timeline_canvas.view_start_min = 0.0;
        app.timeline_canvas.view_span_min = 240.0;
        let before = chrono::Local::now();
        app.timeline_jump_today();
        let after = chrono::Local::now();
        assert_eq!(app.timeline_anchor_date, after.date_naive());
        let now_m = (before.hour() * 60 + before.minute()) as f32;
        let end_m = app.timeline_canvas.view_start_min + app.timeline_canvas.view_span_min;
        assert!(
            now_m >= app.timeline_canvas.view_start_min - 1.0 && now_m <= end_m + 1.0,
            "current minute {now_m} not visible in [{}, {end_m}]",
            app.timeline_canvas.view_start_min
        );
    }
}
