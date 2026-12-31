//! 纯 UI 视图模型与可单测的纯逻辑（无 IO、无 DB 依赖，方便离屏 PNG 回归测试）。

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;
pub use kejian_core::timeline_colors::{
    resolve_block_color, resolve_block_color_source, resolve_block_stripes, ColorSource,
    TimelineBlockKind as BlockKind, TimelineColorPrefs, TimelineColorPriority,
};
use kejian_core::{AnchorId, Id, NoteFormat, RiskLevel, TaskStatus};
use kejian_sched::DiagnosticSeverity;
use uuid::Uuid;

/// 顶层 8 大工作台视图（D6：顶栏切换 + 纯两栏布局，无永久左侧边栏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tab {
    Timeline,
    Tasks,
    Schedule,
    Notes,
    Reports,
    Ai,
    SyncConflicts,
    Settings,
}

impl Tab {
    pub const ALL: [Tab; 8] = [
        Self::Timeline,
        Self::Tasks,
        Self::Schedule,
        Self::Notes,
        Self::Reports,
        Self::Ai,
        Self::SyncConflicts,
        Self::Settings,
    ];

    pub const PRIMARY: [Tab; 5] = [
        Self::Tasks,
        Self::Schedule,
        Self::Notes,
        Self::Reports,
        Self::Ai,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Timeline => "时间轴",
            Self::Tasks => "工作台",
            Self::Schedule => "排班",
            Self::Notes => "笔记",
            Self::Reports => "报表",
            Self::Ai => "AI 助手",
            Self::SyncConflicts => "同步与冲突",
            Self::Settings => "设置",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Timeline => "时间轴",
            Self::Tasks => "工作台",
            Self::Schedule => "排班",
            Self::Notes => "笔记",
            Self::Reports => "报表",
            Self::Ai => "AI",
            Self::SyncConflicts => "同步",
            Self::Settings => "设置",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineRange {
    Day,
    Week,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSubTab {
    Team,
    ImportExport,
    PolicyAi,
    AppearanceDesktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteEditorMode {
    Wysiwyg,
    SourceSplit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotesSidebarMode {
    Tree,
    Tags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    All,
    Open,
    Doing,
    Done,
    Overdue,
}

/// 响应式窗口宽度断点档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutTier {
    /// ≥ 1360px：宽松三栏，右栏可自由拉宽展开双日时间轴
    Wide,
    /// 1040..1360px：标准三栏
    Standard,
    /// 820..1040px：紧凑双栏（左栏自动收为左侧抽屉）
    Compact,
    /// < 820px：窄屏单栏（左右栏均收为抽屉）
    Narrow,
}

/// 工作台任务组织方式（参考 Lunatask 宽容看板 / MSW + 保留按项目）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskWorkflowMode {
    #[default]
    Kanban,
    MustShouldWant,
    ByProject,
}

/// 工作台左侧栏筛选域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkbenchScope {
    #[default]
    Today,
    Inbox,
    AllOpen,
    Done,
    Project(Id),
}

/// 工作台右侧时间轴列模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkbenchTimelineMode {
    #[default]
    Auto,
    SingleDay,
    DualDay,
}

/// 宽容看板分组桶。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KanbanBucket {
    InProgress,
    Next,
    Waiting,
    Later,
}

/// Must / Should / Want 分组桶。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MswBucket {
    Must,
    Should,
    Want,
    Later,
}

/// 任务行拖拽到右侧时间轴时的载荷。
#[derive(Debug, Clone)]
pub struct DraggedTask {
    pub task_id: Id,
    pub title: String,
    pub estimate_minutes: i32,
    pub project_id: Option<Id>,
    pub project_name: String,
}

/// 由窗口尺寸与用户偏好计算出的纯自适应布局参数（无 UI 副作用，便于单测）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveLayout {
    pub tier: LayoutTier,
    pub win_w: f32,
    pub win_h: f32,
    pub show_left_inline: bool,
    pub show_right_inline: bool,
    pub left_w: f32,
    pub right_w: f32,
    pub workbench_dual_day: bool,
    pub show_org_in_topbar: bool,
    pub show_brand_text: bool,
    pub compact_topbar_tabs: bool,
    pub compact_timer_pill: bool,
    pub kpi_cols: usize,
    pub main_padding: f32,
}

impl AdaptiveLayout {
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        win_w: f32,
        win_h: f32,
        left_pref_open: bool,
        right_pref_open: bool,
        saved_left_w: f32,
        saved_right_w: f32,
        tl_mode: WorkbenchTimelineMode,
        has_left_pane: bool,
        has_right_pane: bool,
    ) -> Self {
        let tier = if win_w >= 1360.0 {
            LayoutTier::Wide
        } else if win_w >= 1040.0 {
            LayoutTier::Standard
        } else if win_w >= 820.0 {
            LayoutTier::Compact
        } else {
            LayoutTier::Narrow
        };

        let show_left_inline =
            has_left_pane && left_pref_open && matches!(tier, LayoutTier::Wide | LayoutTier::Standard);
        let show_right_inline = has_right_pane && right_pref_open && tier != LayoutTier::Narrow;

        const MIN_CENTER: f32 = 320.0;
        const DIVIDER_PX: f32 = 6.0;
        let mut left_w = saved_left_w.clamp(176.0, 300.0);
        let mut right_w = saved_right_w.clamp(280.0, 660.0);

        if show_left_inline && show_right_inline {
            let max_sides = (win_w - MIN_CENTER - DIVIDER_PX * 2.0).max(456.0);
            if left_w + right_w > max_sides {
                let overflow = left_w + right_w - max_sides;
                let shrink_r = overflow.min((right_w - 280.0).max(0.0));
                right_w -= shrink_r;
                let remain = overflow - shrink_r;
                let shrink_l = remain.min((left_w - 176.0).max(0.0));
                left_w -= shrink_l;
            }
        } else if show_right_inline {
            let max_r = (win_w - MIN_CENTER - DIVIDER_PX).max(280.0);
            right_w = right_w.min(max_r);
        } else if show_left_inline {
            let max_l = (win_w - MIN_CENTER - DIVIDER_PX).max(176.0);
            left_w = left_w.min(max_l);
        }

        let workbench_dual_day = match tl_mode {
            WorkbenchTimelineMode::SingleDay => false,
            WorkbenchTimelineMode::DualDay => show_right_inline && right_w >= 410.0,
            WorkbenchTimelineMode::Auto => show_right_inline && right_w >= 470.0,
        };

        Self {
            tier,
            win_w,
            win_h,
            show_left_inline,
            show_right_inline,
            left_w,
            right_w,
            workbench_dual_day,
            show_org_in_topbar: win_w >= 1180.0,
            show_brand_text: win_w >= 840.0,
            compact_topbar_tabs: win_w < 1060.0,
            compact_timer_pill: win_w < 960.0,
            kpi_cols: if win_w >= 1040.0 { 4 } else { 2 },
            main_padding: match tier {
                LayoutTier::Wide | LayoutTier::Standard => 14.0,
                LayoutTier::Compact => 12.0,
                LayoutTier::Narrow => 10.0,
            },
        }
    }
}

/// 纯函数：将任务归入宽容看板分组桶。
pub fn classify_task_kanban(tk: &TaskVm) -> KanbanBucket {
    if tk.status == TaskStatus::Doing {
        KanbanBucket::InProgress
    } else if tk.today || tk.overdue || tk.priority >= 700 || tk.scheduled_label.is_some() {
        KanbanBucket::Next
    } else if !tk.deps.is_empty() {
        KanbanBucket::Waiting
    } else {
        KanbanBucket::Later
    }
}

/// 纯函数：将任务归入 Must / Should / Want 分组桶。
pub fn classify_task_msw(tk: &TaskVm) -> MswBucket {
    if tk.overdue || tk.priority >= 800 || tk.status == TaskStatus::Doing {
        MswBucket::Must
    } else if !tk.deps.is_empty() {
        MswBucket::Later
    } else if tk.today || tk.priority >= 500 || tk.scheduled_label.is_some() {
        MswBucket::Should
    } else if tk.priority >= 300 {
        MswBucket::Want
    } else {
        MswBucket::Later
    }
}

/// 纯函数：判断任务是否命中工作台左侧筛选域。
pub fn matches_workbench_scope(tk: &TaskVm, scope: WorkbenchScope) -> bool {
    let is_closed = matches!(tk.status, TaskStatus::Done | TaskStatus::Dropped);
    match scope {
        WorkbenchScope::Done => tk.status == TaskStatus::Done,
        WorkbenchScope::Today => !is_closed && (tk.today || tk.overdue || tk.status == TaskStatus::Doing),
        WorkbenchScope::Inbox => !is_closed && tk.project_id.is_none(),
        WorkbenchScope::AllOpen => !is_closed,
        WorkbenchScope::Project(pid) => !is_closed && tk.project_id == Some(pid),
    }
}

/// 纯函数：按状态筛选与关键词匹配任务（匹配标题、项目名或标签）。
pub fn matches_task_filter(tk: &TaskVm, filter: TaskFilter, query: &str) -> bool {
    let status_ok = match filter {
        TaskFilter::All => true,
        TaskFilter::Open => matches!(tk.status, TaskStatus::Todo | TaskStatus::Doing),
        TaskFilter::Doing => tk.status == TaskStatus::Doing,
        TaskFilter::Done => tk.status == TaskStatus::Done,
        TaskFilter::Overdue => {
            tk.overdue && tk.status != TaskStatus::Done && tk.status != TaskStatus::Dropped
        }
    };
    if !status_ok {
        return false;
    }
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    tk.title.to_lowercase().contains(&q)
        || tk.project_name.to_lowercase().contains(&q)
        || tk.tags.iter().any(|tg| tg.to_lowercase().contains(&q))
}

/// 快速添加任务栏弹出的内联选项面板类型（对齐 Super Productivity）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAddPopover {
    Project,
    Schedule,
    Deadline,
    Priority,
    Estimate,
    Recurrence,
}

/// 工作台快速添加任务栏的临时工具栏状态（输入语法优先级高于此处默认值）。
#[derive(Debug, Clone, Default)]
pub struct QuickAddState {
    pub show_note: bool,
    pub note_draft: String,
    pub add_to_top: bool,
    pub project_override: Option<Option<Id>>,
    pub schedule_date: Option<chrono::NaiveDate>,
    pub schedule_time: Option<chrono::NaiveTime>,
    pub schedule_cleared: bool,
    pub deadline: Option<chrono::NaiveDate>,
    pub priority: Option<i32>,
    pub estimate_minutes: Option<i32>,
    pub recurrence_rule: Option<String>,
    pub open_popover: Option<QuickAddPopover>,
}

impl QuickAddState {
    pub fn clear_after_submit(&mut self) {
        self.note_draft.clear();
        self.show_note = false;
        self.add_to_top = false;
        self.project_override = None;
        self.schedule_date = None;
        self.schedule_time = None;
        self.schedule_cleared = false;
        self.deadline = None;
        self.priority = None;
        self.estimate_minutes = None;
        self.recurrence_rule = None;
        self.open_popover = None;
    }
}

/// 中文星期简称（`"一"` .. `"日"`）。
pub fn weekday_zh(wd: chrono::Weekday) -> &'static str {
    match wd {
        chrono::Weekday::Mon => "一",
        chrono::Weekday::Tue => "二",
        chrono::Weekday::Wed => "三",
        chrono::Weekday::Thu => "四",
        chrono::Weekday::Fri => "五",
        chrono::Weekday::Sat => "六",
        chrono::Weekday::Sun => "日",
    }
}

/// 格式化中文日期徽章，如 `"2026-12-27 周日"`。
pub fn format_zh_date_badge(date: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    format!("{} 周{}", date.format("%Y-%m-%d"), weekday_zh(date.weekday()))
}

/// 生成当周周一至周日的表头，如 `["周一 12/28", ..., "周日 01/03"]`。
pub fn format_week_headers(today: chrono::NaiveDate) -> [String; 7] {
    use chrono::Datelike;
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
    std::array::from_fn(|i| {
        let d = monday + chrono::Duration::days(i as i64);
        format!("周{} {}", weekday_zh(d.weekday()), d.format("%m/%d"))
    })
}

/// 生成甘特图日列表头（第 0 天标“今”，其余标星期）。
pub fn format_gantt_day_label(base: chrono::NaiveDate, offset_days: usize) -> String {
    use chrono::Datelike;
    let d = base + chrono::Duration::days(offset_days as i64);
    if offset_days == 0 {
        format!("{} 今", d.format("%m/%d"))
    } else {
        format!("{} {}", d.format("%m/%d"), weekday_zh(d.weekday()))
    }
}

/// 判断甘特图偏移日是否为周末。
pub fn is_weekend_day(base: chrono::NaiveDate, offset_days: usize) -> bool {
    use chrono::Datelike;
    matches!(
        (base + chrono::Duration::days(offset_days as i64)).weekday(),
        chrono::Weekday::Sat | chrono::Weekday::Sun
    )
}

/// 生成报表 Markdown 汇总表格（含合计行），用于一键复制或存为新笔记。
pub fn format_report_markdown(group_by: &str, currency: &str, rows: &[ReportRowVm]) -> String {
    let group_label = REPORT_GROUP_KEYS
        .iter()
        .find(|(k, _)| *k == group_by)
        .map(|(_, v)| *v)
        .unwrap_or(group_by);
    let mut out = format!("# 工时报表汇总（按{group_label}）\n\n");
    out.push_str("| 分组 | 条目数 | 任务累计 | 去重墙钟 | 预估金额 |\n");
    out.push_str("| --- | ---: | ---: | ---: | ---: |\n");
    let mut total_entries = 0usize;
    let mut total_cum = 0i64;
    let mut total_wall = 0i64;
    let mut total_cost = 0i64;
    for r in rows {
        total_entries += r.entries;
        total_cum += r.cumulative_secs;
        total_wall += r.wall_clock_secs;
        total_cost += r.cost_cents;
        let key_esc = r.key.replace('|', "\\|");
        out.push_str(&format!(
            "| {key_esc} | {} | {} | {} | {} |\n",
            r.entries,
            crate::theme::fmt_hours_decimal(r.cumulative_secs),
            crate::theme::fmt_hours_decimal(r.wall_clock_secs),
            crate::theme::fmt_cents(r.cost_cents, currency),
        ));
    }
    out.push_str(&format!(
        "| **合计** | **{total_entries}** | **{}** | **{}** | **{}** |\n",
        crate::theme::fmt_hours_decimal(total_cum),
        crate::theme::fmt_hours_decimal(total_wall),
        crate::theme::fmt_cents(total_cost, currency),
    ));
    out
}

#[derive(Debug, Clone)]
pub struct TimelineBlock {
    pub id: Id,
    pub title: String,
    pub project: String,
    pub project_id: Option<Id>,
    pub task_id: Option<Id>,
    pub tags: Vec<String>,
    pub kind: BlockKind,
    /// 本地自然日（用于日/周跨天导航、筛选与拖拽更新）。
    pub date: chrono::NaiveDate,
    /// 0..=6（兼容字段；渲染层优先按 `date` 对齐可见日期列）。
    pub day_idx: usize,
    /// 相对于当日 00:00 的分钟数（0..=1440）。
    pub start_min: i32,
    pub end_min: i32,
    pub lane: usize,
    pub lane_count: usize,
    pub color: u32,
    /// 单条工时记录独立覆盖色（直连 `time_entries.color`）。
    pub color_override: Option<u32>,
    pub running: bool,
    pub pinned: bool,
}

/// 新建/编辑时间记录弹窗模式（对齐 TimeTagger 三态：现在开始 / 更早开始 / 已完成）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeRecordMode {
    StartNow,
    StartedEarlier,
    #[default]
    AlreadyDone,
}

/// 弹窗描述栏下方展开的快捷辅助面板。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeRecordHelperTab {
    Recent,
    Tags,
    Presets,
}

/// 配色管理弹窗页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineColorTab {
    #[default]
    Tags,
    Projects,
    Defaults,
}

/// 配色管理弹窗状态。
#[derive(Debug, Clone)]
pub struct TimelineColorModalState {
    pub tab: TimelineColorTab,
    pub new_tag_draft: String,
    pub new_tag_color: u32,
    pub focused_tag: Option<String>,
    pub focused_project_id: Option<Id>,
    pub tag_hex_draft: String,
    pub project_hex_draft: String,
}

impl Default for TimelineColorModalState {
    fn default() -> Self {
        Self {
            tab: TimelineColorTab::Tags,
            new_tag_draft: String::new(),
            new_tag_color: 0x3B63D6,
            focused_tag: None,
            focused_project_id: None,
            tag_hex_draft: String::new(),
            project_hex_draft: String::new(),
        }
    }
}

/// 时间记录新建/编辑弹窗表单状态（TimeTagger 风格快速补录与微调）。
#[derive(Debug, Clone, Default)]
pub struct TimeRecordModalState {
    pub editing_id: Option<Id>,
    pub editing_was_completed: bool,
    pub mode: TimeRecordMode,
    pub description: String,
    pub project_id_str: String,
    pub date_str: String,
    pub end_date_str: String,
    pub start_hhmm: String,
    pub end_hhmm: String,
    pub duration_str: String,
    pub helper_tab: Option<TimeRecordHelperTab>,
    pub focus_desc_req: bool,
    pub color_override: Option<u32>,
    pub color_hex_draft: String,
}

impl TimeRecordModalState {
    pub fn is_running(&self) -> bool {
        matches!(
            self.mode,
            TimeRecordMode::StartNow | TimeRecordMode::StartedEarlier
        )
    }
}

#[derive(Debug, Clone)]
pub struct RunningTimerVm {
    pub id: Id,
    pub title: String,
    pub project: String,
    pub elapsed_secs: i64,
    pub started_hhmm: String,
    pub color: u32,
}

#[derive(Debug, Clone)]
pub struct OrgVm {
    pub id: Id,
    pub name: String,
    pub currency: String,
    pub currency_customized: bool,
    pub allow_multiple_running_timers: bool,
    pub allow_overlapping_entries: bool,
    pub default_daily_capacity_minutes: i32,
    pub workday_start: String,
    pub workday_end: String,
}

#[derive(Debug, Clone)]
pub struct ProjectVm {
    pub id: Id,
    pub name: String,
    pub color: u32,
    pub is_billable: bool,
    pub task_count: usize,
}

#[derive(Debug, Clone)]
pub struct TaskVm {
    pub id: Id,
    pub title: String,
    pub project_id: Option<Id>,
    pub project_name: String,
    pub status: TaskStatus,
    pub priority: i32,
    pub estimate_minutes: i32,
    pub spent_minutes: i32,
    pub due_label: Option<String>,
    pub scheduled_label: Option<String>,
    pub schedule_pinned: bool,
    pub overdue: bool,
    pub today: bool,
    pub tags: Vec<String>,
    pub deps: Vec<String>,
    pub linked_notes: Vec<String>,
    pub recurrence_rule: Option<String>,
    pub recurrence_label: Option<String>,
    pub difficulty: String,
}

/// 工作台中栏子视图（任务清单 / 功课与雅赏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkbenchCenterView {
    #[default]
    Tasks,
    HabitsRewards,
}

#[derive(Debug, Clone)]
pub struct SealBadgeVm {
    pub code: String,
    pub name: String,
    pub glyph: String,
    pub condition: String,
    pub unlocked: bool,
}

#[derive(Debug, Clone)]
pub struct GamificationProfileVm {
    pub enabled: bool,
    pub forgiving_mode: bool,
    pub level: i32,
    pub rank_title: String,
    pub rank_motto: String,
    pub rank_color: u32,
    pub xp: i32,
    pub xp_next: i32,
    pub hp: i32,
    pub max_hp: i32,
    pub coins: i32,
    pub total_focus_xp_minutes: i32,
    pub streak_freeze_count: i32,
    pub seals: Vec<SealBadgeVm>,
}

impl Default for GamificationProfileVm {
    fn default() -> Self {
        let rank = kejian_core::gamification::rank_for_level(1);
        let seals = kejian_core::gamification::evaluate_seals(1, 0, 0, 0, 0)
            .into_iter()
            .map(|s| SealBadgeVm {
                code: s.code.into(),
                name: s.name.into(),
                glyph: s.glyph.into(),
                condition: s.condition.into(),
                unlocked: s.unlocked,
            })
            .collect();
        Self {
            enabled: true,
            forgiving_mode: false,
            level: 1,
            rank_title: rank.title.into(),
            rank_motto: rank.motto.into(),
            rank_color: rank.color_hex,
            xp: 0,
            xp_next: kejian_core::gamification::xp_for_next_level(1),
            hp: 50,
            max_hp: 50,
            coins: 0,
            total_focus_xp_minutes: 0,
            streak_freeze_count: 1,
            seals,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HabitVm {
    pub id: Id,
    pub title: String,
    pub kind: String,
    pub cadence_rule: String,
    pub cadence_label: String,
    pub difficulty: String,
    pub target_time: Option<String>,
    pub streak: i32,
    pub best_streak: i32,
    pub positive_count: i32,
    pub negative_count: i32,
    pub due_today: bool,
    pub done_today: bool,
    /// 最近 7 日打卡矩阵（索引 6 = 今日）：0=未记, 1=pos, 2=neg, 3=skip。
    pub week_dots: [u8; 7],
}

#[derive(Debug, Clone)]
pub struct RewardVm {
    pub id: Id,
    pub title: String,
    pub description: String,
    pub cost_coins: i32,
    pub redeemed_count: i32,
}

#[derive(Debug, Clone, Default)]
pub struct AiGoalPlannerState {
    pub goal_draft: String,
    pub project_id: Option<Id>,
    pub draft: Option<kejian_core::gamification::GamifiedPlanDraft>,
}

#[derive(Debug, Clone)]
pub struct NoteVm {
    pub id: Id,
    pub title: String,
    pub visibility: String,
    pub body: String,
    pub project_id: Option<Id>,
    pub project_name: Option<String>,
    pub task_id: Option<Id>,
    pub parent_note_id: Option<Id>,
    pub format: NoteFormat,
    pub is_folder: bool,
    pub pinned: bool,
    pub archived: bool,
    pub auto_extract_tasks: bool,
    pub tags: Vec<String>,
    pub updated_label: String,
    pub outline: Vec<(u8, String)>,
    pub backlinks: Vec<String>,
    pub revisions: std::sync::Arc<Vec<NoteRevisionVm>>,
}

/// 笔记左侧边栏树行（纯视图模型，供 `views::notes::render_left_sidebar` 渲染）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteTreeRow {
    pub id: Id,
    pub depth: usize,
    pub is_folder: bool,
    pub has_children: bool,
    pub expanded: bool,
    pub child_note_count: usize,
}

/// 左侧边栏内联操作状态（新建文件夹 / 重命名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteTreeInlineOp {
    CreateFolder { parent_id: Option<Id> },
    Rename { target_id: Id },
}

/// 构造安全无环的笔记/文件夹树形展平列表。
///
/// - 孤儿节点（`parent_note_id` 指向不存在项）自动提升到根节点；
/// - 同一层文件夹优先（按标题升序），普通笔记置顶优先（保持原有相对顺序）；
/// - 非空 `search` 时仅保留匹配节点及其全部祖先（祖先强制展开）。
pub fn build_note_tree_rows(
    notes: &[NoteVm],
    expanded: &HashSet<Id>,
    search: &str,
) -> Vec<NoteTreeRow> {
    let by_id: HashMap<Id, &NoteVm> = notes.iter().map(|n| (n.id, n)).collect();
    let mut children_map: HashMap<Option<Id>, Vec<Id>> = HashMap::new();
    for n in notes {
        let key = n.parent_note_id.filter(|pid| by_id.contains_key(pid));
        children_map.entry(key).or_default().push(n.id);
    }

    for kids in children_map.values_mut() {
        kids.sort_by(|a, b| {
            let na = by_id[a];
            let nb = by_id[b];
            match (na.is_folder, nb.is_folder) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                (true, true) => na.title.to_lowercase().cmp(&nb.title.to_lowercase()),
                (false, false) => nb.pinned.cmp(&na.pinned),
            }
        });
    }

    let q = search.trim().to_ascii_lowercase();
    let include_set: Option<HashSet<Id>> = if q.is_empty() {
        None
    } else {
        let mut keep = HashSet::new();
        for n in notes {
            let matched = n.title.to_ascii_lowercase().contains(&q)
                || n.body.to_ascii_lowercase().contains(&q)
                || n.tags
                    .iter()
                    .any(|tg| tg.to_ascii_lowercase().contains(&q));
            if matched {
                keep.insert(n.id);
                let mut cur = n.parent_note_id;
                let mut steps = 0usize;
                while let Some(pid) = cur {
                    if steps > 1024 || !by_id.contains_key(&pid) || !keep.insert(pid) {
                        break;
                    }
                    cur = by_id[&pid].parent_note_id;
                    steps += 1;
                }
            }
        }
        Some(keep)
    };

    fn count_desc_notes(
        id: Id,
        by_id: &HashMap<Id, &NoteVm>,
        children_map: &HashMap<Option<Id>, Vec<Id>>,
        visited: &mut HashSet<Id>,
    ) -> usize {
        if !visited.insert(id) {
            return 0;
        }
        let mut total = 0;
        if let Some(kids) = children_map.get(&Some(id)) {
            for &kid in kids {
                if let Some(m) = by_id.get(&kid) {
                    if !m.is_folder {
                        total += 1;
                    }
                    total += count_desc_notes(kid, by_id, children_map, visited);
                }
            }
        }
        total
    }

    fn walk(
        parent: Option<Id>,
        depth: usize,
        by_id: &HashMap<Id, &NoteVm>,
        children_map: &HashMap<Option<Id>, Vec<Id>>,
        expanded: &HashSet<Id>,
        include_set: Option<&HashSet<Id>>,
        visited: &mut HashSet<Id>,
        out: &mut Vec<NoteTreeRow>,
    ) {
        let Some(kids) = children_map.get(&parent) else {
            return;
        };
        for &id in kids {
            if include_set.is_some_and(|s| !s.contains(&id)) {
                continue;
            }
            if !visited.insert(id) {
                continue;
            }
            let Some(n) = by_id.get(&id) else {
                continue;
            };
            let has_children = children_map
                .get(&Some(id))
                .is_some_and(|v| v.iter().any(|kid| include_set.is_none_or(|s| s.contains(kid))));
            let is_expanded = include_set.is_some() || expanded.contains(&id);
            let child_note_count = if n.is_folder || has_children {
                let mut cv = HashSet::new();
                count_desc_notes(id, by_id, children_map, &mut cv)
            } else {
                0
            };
            out.push(NoteTreeRow {
                id,
                depth,
                is_folder: n.is_folder,
                has_children,
                expanded: is_expanded,
                child_note_count,
            });
            if has_children && is_expanded {
                walk(
                    Some(id),
                    depth + 1,
                    by_id,
                    children_map,
                    expanded,
                    include_set,
                    visited,
                    out,
                );
            }
        }
    }

    let mut visited = HashSet::new();
    let mut out = Vec::with_capacity(notes.len());
    walk(
        None,
        0,
        &by_id,
        &children_map,
        expanded,
        include_set.as_ref(),
        &mut visited,
        &mut out,
    );
    out
}

/// 生成「移至」下拉列表候选目标（排除自身及自身全部子孙节点，防止目录成环）。
pub fn valid_move_targets(notes: &[NoteVm], moving_id: Id) -> Vec<(String, String)> {
    let by_id: HashMap<Id, &NoteVm> = notes.iter().map(|n| (n.id, n)).collect();
    let mut children_map: HashMap<Option<Id>, Vec<Id>> = HashMap::new();
    for n in notes {
        let key = n.parent_note_id.filter(|pid| by_id.contains_key(pid));
        children_map.entry(key).or_default().push(n.id);
    }

    let mut forbidden = HashSet::new();
    let mut stack = vec![moving_id];
    while let Some(cur) = stack.pop() {
        if !forbidden.insert(cur) {
            continue;
        }
        if let Some(kids) = children_map.get(&Some(cur)) {
            stack.extend(kids.iter().copied());
        }
    }

    let mut targets = vec![(String::new(), "根目录".to_string())];
    let mut parent_paths: Vec<(String, String)> = notes
        .iter()
        .filter(|n| !forbidden.contains(&n.id))
        .map(|item| {
            let mut parts = vec![item.title.clone()];
            let mut cur = item.parent_note_id;
            let mut steps = 0usize;
            while let Some(pid) = cur {
                if steps > 64 {
                    break;
                }
                let Some(anc) = by_id.get(&pid) else {
                    break;
                };
                parts.push(anc.title.clone());
                cur = anc.parent_note_id;
                steps += 1;
            }
            parts.reverse();
            let prefix = if item.is_folder { "📁 " } else { "📄 " };
            (item.id.to_string(), format!("{prefix}{}", parts.join(" / ")))
        })
        .collect();
    parent_paths.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    targets.extend(parent_paths);
    targets
}

/// 聚合全部非文件夹笔记标签，按频次降序、名称升序返回 `(tag, count)`。
pub fn collect_note_tags(notes: &[NoteVm]) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for n in notes {
        if n.is_folder {
            continue;
        }
        for tg in &n.tags {
            let trimmed = tg.trim();
            if !trimmed.is_empty() {
                *counts.entry(trimmed.to_string()).or_default() += 1;
            }
        }
    }
    let mut out: Vec<(String, usize)> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    out
}

/// 在其他非文件夹笔记中扫描对 `active.title` 的 `[[反向链接]]` 与未链接提及。
///
/// 返回 `(backlinks, unlinked_mentions)`，每项为 `(source_id, source_title, snippet_line)`。
pub fn find_backlinks_and_mentions(
    notes: &[NoteVm],
    active: &NoteVm,
) -> (Vec<(Id, String, String)>, Vec<(Id, String, String)>) {
    let title = active.title.trim();
    if title.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let t_lower = title.to_lowercase();
    let check_unlinked = title.chars().count() >= 2;
    let mut backlinks = Vec::new();
    let mut mentions = Vec::new();

    for n in notes {
        if n.is_folder || n.id == active.id {
            continue;
        }
        let mut bl_snippet: Option<String> = None;
        let mut ul_snippet: Option<String> = None;
        let mut in_fence = false;

        let md_view = kejian_notes::engine::doc_to_markdown(&n.body, &n.title, n.format);
        for raw in md_view.lines() {
            let trimmed = raw.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            let (clean, _) = strip_trailing_anchor(raw);
            let line_lower = clean.to_lowercase();

            // 匹配 [[title]] 或 [[title|alias]]
            let mut has_wiki_hit = false;
            let mut rest = clean;
            let mut scrubbed = String::with_capacity(clean.len());
            while let Some(a) = rest.find("[[") {
                scrubbed.push_str(&rest[..a]);
                let after = &rest[a + 2..];
                if let Some(e) = after.find("]]") {
                    let inner = &after[..e];
                    let target = inner.split('|').next().unwrap_or(inner).trim();
                    if target.to_lowercase() == t_lower {
                        has_wiki_hit = true;
                    }
                    rest = &after[e + 2..];
                } else {
                    scrubbed.push_str("[[");
                    rest = after;
                    break;
                }
            }
            scrubbed.push_str(rest);

            if has_wiki_hit && bl_snippet.is_none() {
                bl_snippet = Some(clean.trim().to_string());
            } else if check_unlinked
                && !has_wiki_hit
                && ul_snippet.is_none()
                && line_lower.contains(&t_lower)
                && scrubbed.to_lowercase().contains(&t_lower)
            {
                ul_snippet = Some(clean.trim().to_string());
            }
        }

        if let Some(snip) = bl_snippet {
            backlinks.push((n.id, n.title.clone(), snip));
        } else if let Some(snip) = ul_snippet {
            mentions.push((n.id, n.title.clone(), snip));
        }
    }

    (backlinks, mentions)
}

#[derive(Debug, Clone)]
pub struct NoteRevisionVm {
    pub id: Id,
    pub summary: String,
    pub created_label: String,
    pub body: String,
}

/// D13 笔记预览结构化行（隐藏行尾 `^t_<8hex>` / `^e_<8hex>` 锚点，
/// 渲染任务开表 `▶` / 完成 `✓` 胶囊与 `@time` 工时胶囊）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotePreviewLine {
    Heading { level: u8, text: String },
    Task {
        line_no: usize,
        done: bool,
        text: String,
        anchor: Option<AnchorId>,
        estimate: Option<String>,
        project: Option<String>,
    },
    TimeEntry {
        line_no: usize,
        span_label: String,
        text: String,
        anchor: Option<AnchorId>,
    },
    Bullet(String),
    Quote(String),
    CodeFence(String),
    Paragraph(String),
    Blank,
}

/// 纯函数：将 Markdown 正文解析为预览结构行，**严格跳过围栏代码块内的指令解析**，
/// 剥除任务/工时行尾的 `^t_<8hex>` / `^e_<8hex>` 锚点（预览区绝不裸露锚点）。
pub fn parse_note_preview_lines(md: &str) -> Vec<NotePreviewLine> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut fence_marker: char = '`';
    let mut fence_buf: Vec<String> = Vec::new();

    for (line_no, raw) in md.lines().enumerate() {
        let trimmed = raw.trim_start();
        if let Some(ch) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let run = trimmed.chars().take_while(|&c| c == ch).count();
            if run >= 3 {
                if !in_fence {
                    in_fence = true;
                    fence_marker = ch;
                    fence_buf.clear();
                    continue;
                } else if ch == fence_marker {
                    in_fence = false;
                    out.push(NotePreviewLine::CodeFence(fence_buf.join("\n")));
                    fence_buf.clear();
                    continue;
                }
            }
        }
        if in_fence {
            fence_buf.push(raw.to_string());
            continue;
        }
        if trimmed.is_empty() {
            out.push(NotePreviewLine::Blank);
            continue;
        }
        if trimmed.starts_with('#') {
            let level = trimmed.chars().take_while(|&c| c == '#').count().min(6) as u8;
            let rest = trimmed[level as usize..].trim_start();
            if !rest.is_empty() && trimmed.as_bytes().get(level as usize) == Some(&b' ') {
                out.push(NotePreviewLine::Heading {
                    level,
                    text: rest.to_string(),
                });
                continue;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push(NotePreviewLine::Quote(rest.to_string()));
            continue;
        }
        let (clean, anchor) = strip_trailing_anchor(raw);
        let ctrim = clean.trim_start();
        if let Some(after_bullet) = ctrim.strip_prefix("- ").or_else(|| ctrim.strip_prefix("* ")) {
            if let Some(task_body) = after_bullet.strip_prefix("[ ] ") {
                let (title, est, proj) = extract_quick_pills(task_body);
                out.push(NotePreviewLine::Task {
                    line_no,
                    done: false,
                    text: title,
                    anchor,
                    estimate: est,
                    project: proj,
                });
                continue;
            }
            if let Some(task_body) = after_bullet
                .strip_prefix("[x] ")
                .or_else(|| after_bullet.strip_prefix("[X] "))
            {
                let (title, est, proj) = extract_quick_pills(task_body);
                out.push(NotePreviewLine::Task {
                    line_no,
                    done: true,
                    text: title,
                    anchor,
                    estimate: est,
                    project: proj,
                });
                continue;
            }
            if let Some(time_body) = after_bullet.strip_prefix("@time ") {
                let mut parts = time_body.split_whitespace();
                let first = parts.next().unwrap_or("");
                let (span, rest_start) = if first.len() == 10 && first.as_bytes().get(4) == Some(&b'-') {
                    let second = parts.next().unwrap_or("");
                    (format!("{first} {second}"), 2)
                } else {
                    (first.to_string(), 1)
                };
                let rest: Vec<&str> = time_body.split_whitespace().skip(rest_start).collect();
                out.push(NotePreviewLine::TimeEntry {
                    line_no,
                    span_label: span,
                    text: rest.join(" "),
                    anchor,
                });
                continue;
            }
            out.push(NotePreviewLine::Bullet(after_bullet.to_string()));
            continue;
        }
        out.push(NotePreviewLine::Paragraph(clean.trim_end().to_string()));
    }
    if in_fence && !fence_buf.is_empty() {
        out.push(NotePreviewLine::CodeFence(fence_buf.join("\n")));
    }
    out
}

/// 剥离行尾 `^t_<8hex>` / `^e_<8hex>` 锚点（要求前导空白边界）。
pub fn strip_trailing_anchor(line: &str) -> (&str, Option<AnchorId>) {
    let t = line.trim_end();
    let b = t.as_bytes();
    let n = b.len();
    if n >= 11
        && b[n - 11] == b'^'
        && (b[n - 10] == b't' || b[n - 10] == b'e')
        && b[n - 9] == b'_'
        && b[n - 8..]
            .iter()
            .all(|&x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
    {
        let before = &t[..n - 11];
        if before.chars().next_back().is_none_or(char::is_whitespace) {
            return (before.trim_end(), Some(AnchorId(t[n - 11..].to_string())));
        }
    }
    (line, None)
}

fn extract_quick_pills(body: &str) -> (String, Option<String>, Option<String>) {
    let mut words = Vec::new();
    let mut est = None;
    let mut proj = None;
    for tok in body.split_whitespace() {
        if let Some(p) = tok.strip_prefix('+').or_else(|| tok.strip_prefix('＋')) {
            if !p.is_empty() {
                proj = Some(p.to_string());
                continue;
            }
        }
        if kejian_core::short_syntax::parse_duration(tok).is_some() {
            est = Some(tok.to_string());
            continue;
        }
        words.push(tok);
    }
    (words.join(" "), est, proj)
}

#[derive(Debug, Clone)]
pub struct GanttBarVm {
    pub task_id: Id,
    pub title: String,
    pub assignee: String,
    pub start_day: f32,
    pub duration_days: f32,
    pub preview_start_day: Option<f32>,
    pub critical: bool,
    pub pinned: bool,
    pub progress_pct: u8,
    pub deps: Vec<Id>,
}

#[derive(Debug, Clone)]
pub struct SchedDiagVm {
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct SchedChangeVm {
    pub task_id: Id,
    pub title: String,
    pub old_span: String,
    pub new_span: String,
}

#[derive(Debug, Clone)]
pub struct ScheduleVm {
    pub horizon_days: usize,
    pub bars: Vec<GanttBarVm>,
    pub diagnostics: Vec<SchedDiagVm>,
    pub preview_changes: Vec<SchedChangeVm>,
    pub unscheduled: Vec<(String, String)>,
    pub member_loads: Vec<(String, i32, i32)>, // (name, scheduled_min, capacity_min)
}

#[derive(Debug, Clone)]
pub struct ReportRowVm {
    pub key: String,
    pub cumulative_secs: i64,
    pub wall_clock_secs: i64,
    pub cost_cents: i64,
    pub entries: usize,
}

#[derive(Debug, Clone)]
pub struct AiMessageVm {
    pub id: Id,
    pub role: String, // "user" | "assistant" | "tool"
    pub content: String,
    pub timestamp: String,
}

#[derive(Debug, Clone)]
pub struct PendingActionVm {
    pub id: Id,
    pub tool_name: String,
    pub risk: RiskLevel,
    pub summary: String,
    pub diff_preview: String,
    pub args_json: Value,
    pub checked: bool,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct ProviderVm {
    pub id: Id,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key_hint: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct ToolAllowVm {
    pub name: String,
    pub description: String,
    pub risk: RiskLevel,
    pub auto_allowed: bool,
}

#[derive(Debug, Clone)]
pub struct ConflictHunkVm {
    pub base_lines: Vec<String>,
    pub local_lines: Vec<String>,
    pub remote_lines: Vec<String>,
    pub conflicted: bool,
}

#[derive(Debug, Clone)]
pub struct ConflictFieldVm {
    pub field: String,
    pub kind: String,
    pub base: String,
    pub local: String,
    pub remote: String,
    pub pick_remote: bool,
    pub hunks: Vec<ConflictHunkVm>,
}

#[derive(Debug, Clone)]
pub struct ConflictVm {
    pub id: Id,
    pub entity_type: String,
    pub entity_id: Id,
    pub title: String,
    pub status: String,
    pub fields: Vec<ConflictFieldVm>,
    pub merged_note_body: String,
    pub is_note: bool,
}

#[derive(Debug, Clone)]
pub struct SyncStatusVm {
    pub connected: bool,
    pub remote_url: String,
    pub device_id: String,
    pub last_sync_at: String,
    pub last_pulled_seq: i64,
    pub last_pushed_seq: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MemberVm {
    pub id: Id,
    pub name: String,
    pub email: String,
    pub role: String,
    pub rate_cents: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct ApiTokenVm {
    pub id: String,
    pub name: String,
    pub hint: String,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
}

/// `Esc` 守卫纯函数：任一弹窗打开（或刚在本帧由弹窗消费）时严禁顺带隐藏/关闭主窗。
pub fn should_escape_hide_window(modal_was_open: bool, modal_is_open: bool, esc_pressed: bool) -> bool {
    esc_pressed && !modal_was_open && !modal_is_open
}

/// 报表 12 分组键（与 `solidtime` / `kejian_core::aggregation` 对齐）。
pub const REPORT_GROUP_KEYS: &[(&str, &str)] = &[
    ("project", "项目"),
    ("task", "任务"),
    ("day", "按日"),
    ("week", "按周"),
    ("month", "按月"),
    ("year", "按年"),
    ("user", "成员"),
    ("client", "客户"),
    ("billable", "可计费"),
    ("description", "描述"),
    ("type", "类型"),
    ("tag", "标签"),
];

/// 中英文混排真实感演示数据（用于离屏 PNG 视觉回归测试与未连接 DB 时的首帧展示）。
pub struct WorkspaceSnapshot {
    pub orgs: Vec<OrgVm>,
    pub active_org_id: Id,
    pub user_name: String,
    pub projects: Vec<ProjectVm>,
    pub timeline_blocks: Vec<TimelineBlock>,
    pub timeline_color_prefs: TimelineColorPrefs,
    pub running_timers: Vec<RunningTimerVm>,
    pub tasks: Vec<TaskVm>,
    pub notes: Vec<NoteVm>,
    pub schedule: ScheduleVm,
    pub report_rows: Vec<ReportRowVm>,
    pub report_group_by: String,
    pub ai_messages: Vec<AiMessageVm>,
    pub ai_pending: Vec<PendingActionVm>,
    pub providers: Vec<ProviderVm>,
    pub tool_allows: Vec<ToolAllowVm>,
    pub conflicts: Vec<ConflictVm>,
    pub sync_status: SyncStatusVm,
    pub members: Vec<MemberVm>,
    pub api_tokens: Vec<ApiTokenVm>,
    pub today_cumulative_secs: i64,
    pub today_wall_clock_secs: i64,
    pub today_estimate_mins: i32,
    pub daily_capacity_mins: i32,
    pub note_ref_counts: BTreeMap<Id, usize>,
    pub gamification: GamificationProfileVm,
    pub habits: Vec<HabitVm>,
    pub rewards: Vec<RewardVm>,
}

impl WorkspaceSnapshot {
    /// 生产启动初始空白加载态（严禁在连接真实库前显示假演示数据）。
    pub fn empty() -> Self {
        Self {
            orgs: Vec::new(),
            active_org_id: Uuid::nil(),
            user_name: String::new(),
            projects: Vec::new(),
            timeline_blocks: Vec::new(),
            timeline_color_prefs: TimelineColorPrefs::default(),
            running_timers: Vec::new(),
            tasks: Vec::new(),
            notes: Vec::new(),
            schedule: ScheduleVm {
                horizon_days: 14,
                bars: Vec::new(),
                diagnostics: Vec::new(),
                preview_changes: Vec::new(),
                unscheduled: Vec::new(),
                member_loads: Vec::new(),
            },
            report_rows: Vec::new(),
            report_group_by: "project".into(),
            ai_messages: Vec::new(),
            ai_pending: Vec::new(),
            providers: Vec::new(),
            tool_allows: Vec::new(),
            conflicts: Vec::new(),
            sync_status: SyncStatusVm {
                connected: false,
                remote_url: String::new(),
                device_id: String::new(),
                last_sync_at: "正在连接本地库…".into(),
                last_pulled_seq: 0,
                last_pushed_seq: 0,
                last_error: None,
            },
            members: Vec::new(),
            api_tokens: Vec::new(),
            today_cumulative_secs: 0,
            today_wall_clock_secs: 0,
            today_estimate_mins: 0,
            daily_capacity_mins: 480,
            note_ref_counts: BTreeMap::new(),
            gamification: GamificationProfileVm::default(),
            habits: Vec::new(),
            rewards: Vec::new(),
        }
    }

    /// 构造逼真的中英文混排演示快照（零外部 IO，纯内存确定性 UUID）。
    pub fn demo() -> Self {
        let org1 = Uuid::from_u128(0x1001);
        let org2 = Uuid::from_u128(0x1002);
        let p_core = Uuid::from_u128(0x2001);
        let p_sync = Uuid::from_u128(0x2002);
        let p_docs = Uuid::from_u128(0x2003);

        let t1 = Uuid::from_u128(0x3001);
        let t2 = Uuid::from_u128(0x3002);
        let t3 = Uuid::from_u128(0x3003);
        let t4 = Uuid::from_u128(0x3004);
        let t5 = Uuid::from_u128(0x3005);
        let t6 = Uuid::from_u128(0x3006);

        let f_product = Uuid::from_u128(0x4f01);
        let f_arch = Uuid::from_u128(0x4f02);
        let f_handbook = Uuid::from_u128(0x4f03);
        let n1 = Uuid::from_u128(0x4001);
        let n2 = Uuid::from_u128(0x4002);
        let n3 = Uuid::from_u128(0x4003);

        let c1 = Uuid::from_u128(0x5001);
        let c2 = Uuid::from_u128(0x5002);

        let mut note_ref_counts = BTreeMap::new();
        note_ref_counts.insert(n1, 3);
        note_ref_counts.insert(n2, 1);

        let mut demo_color_prefs = TimelineColorPrefs::default();
        demo_color_prefs.set_tag_color("开发", 0x3B63D6);
        demo_color_prefs.set_tag_color("评审", 0x7C3AED);
        demo_color_prefs.set_tag_color("同步", 0x0D9488);
        demo_color_prefs.set_tag_color("会议", 0xE11D48);

        let demo_projects = vec![
            ProjectVm {
                id: p_core,
                name: "刻简工作台".into(),
                color: 0x3B63D6,
                is_billable: true,
                task_count: 3,
            },
            ProjectVm {
                id: p_sync,
                name: "双向同步引擎 v1".into(),
                color: 0x0D9488,
                is_billable: true,
                task_count: 2,
            },
            ProjectVm {
                id: p_docs,
                name: "知识库与文档".into(),
                color: 0x7C3AED,
                is_billable: false,
                task_count: 1,
            },
        ];

        let mut demo_blocks = {
            use chrono::Datelike;
            let today = chrono::Local::now().date_naive();
            let monday = today
                - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
            let day_d = |offset: i64| today + chrono::Duration::days(offset);
            let mon_offset = |idx: i64| monday + chrono::Duration::days(idx);
            let mut blocks = vec![
                TimelineBlock {
                    id: Uuid::from_u128(0x6001),
                    title: "晨会 · 迭代十四同步 #会议".into(),
                    project: "固定日程".into(),
                    project_id: None,
                    task_id: None,
                    tags: vec!["会议".into()],
                    kind: BlockKind::Fixed,
                    date: today,
                    day_idx: today.weekday().num_days_from_monday() as usize,
                    start_min: 9 * 60,
                    end_min: 9 * 60 + 30,
                    lane: 0,
                    lane_count: 1,
                    color: 0x64748B,
                    color_override: None,
                    running: false,
                    pinned: true,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6002),
                    title: "实现排班时间块自动装箱 #开发".into(),
                    project: "刻简工作台".into(),
                    project_id: Some(p_core),
                    task_id: Some(t3),
                    tags: vec!["开发".into()],
                    kind: BlockKind::Actual,
                    date: today,
                    day_idx: today.weekday().num_days_from_monday() as usize,
                    start_min: 9 * 60 + 45,
                    end_min: 11 * 60 + 30,
                    lane: 0,
                    lane_count: 2,
                    color: 0x3B63D6,
                    color_override: None,
                    running: false,
                    pinned: false,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6003),
                    title: "代码评审 · 合并请求 #42 三方合并 #评审 #同步".into(),
                    project: "双向同步引擎 v1".into(),
                    project_id: Some(p_sync),
                    task_id: Some(t4),
                    tags: vec!["评审".into(), "同步".into()],
                    kind: BlockKind::Actual,
                    date: today,
                    day_idx: today.weekday().num_days_from_monday() as usize,
                    start_min: 10 * 60 + 30,
                    end_min: 11 * 60 + 45,
                    lane: 1,
                    lane_count: 2,
                    color: 0x0D9488,
                    color_override: None,
                    running: false,
                    pinned: false,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6004),
                    title: "联调 CPUI 0.4.3 离屏截图 #开发".into(),
                    project: "刻简工作台".into(),
                    project_id: Some(p_core),
                    task_id: Some(t5),
                    tags: vec!["开发".into()],
                    kind: BlockKind::Actual,
                    date: today,
                    day_idx: today.weekday().num_days_from_monday() as usize,
                    start_min: 13 * 60 + 30,
                    end_min: 15 * 60 + 10,
                    lane: 0,
                    lane_count: 2,
                    color: 0x3B63D6,
                    color_override: None,
                    running: true,
                    pinned: false,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6005),
                    title: "撰写锚点设计笔记 #文档".into(),
                    project: "知识库与文档".into(),
                    project_id: Some(p_docs),
                    task_id: Some(t6),
                    tags: vec!["文档".into()],
                    kind: BlockKind::Actual,
                    date: today,
                    day_idx: today.weekday().num_days_from_monday() as usize,
                    start_min: 14 * 60,
                    end_min: 15 * 60 + 10,
                    lane: 1,
                    lane_count: 2,
                    color: 0x7C3AED,
                    color_override: None,
                    running: true,
                    pinned: false,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6006),
                    title: "自动排班冲突回归测试 #开发".into(),
                    project: "刻简工作台".into(),
                    project_id: Some(p_core),
                    task_id: Some(t3),
                    tags: vec!["开发".into()],
                    kind: BlockKind::Planned,
                    date: today,
                    day_idx: today.weekday().num_days_from_monday() as usize,
                    start_min: 15 * 60 + 30,
                    end_min: 17 * 60,
                    lane: 0,
                    lane_count: 1,
                    color: 0xD97706,
                    color_override: None,
                    running: false,
                    pinned: true,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6007),
                    title: "客户验收周会 #会议".into(),
                    project: "固定日程".into(),
                    project_id: None,
                    task_id: None,
                    tags: vec!["会议".into()],
                    kind: BlockKind::Fixed,
                    date: mon_offset(1),
                    day_idx: 1,
                    start_min: 10 * 60,
                    end_min: 11 * 60,
                    lane: 0,
                    lane_count: 1,
                    color: 0x64748B,
                    color_override: None,
                    running: false,
                    pinned: true,
                },
                TimelineBlock {
                    id: Uuid::from_u128(0x6008),
                    title: "笔记资源包校验 #文档".into(),
                    project: "知识库与文档".into(),
                    project_id: Some(p_docs),
                    task_id: Some(t6),
                    tags: vec!["文档".into()],
                    kind: BlockKind::Planned,
                    date: mon_offset(2),
                    day_idx: 2,
                    start_min: 13 * 60 + 30,
                    end_min: 16 * 60,
                    lane: 0,
                    lane_count: 1,
                    color: 0x7C3AED,
                    color_override: None,
                    running: false,
                    pinned: false,
                },
            ];
            let d_prev = day_d(-1);
            if d_prev >= monday {
                blocks.push(TimelineBlock {
                    id: Uuid::from_u128(0x6009),
                    title: "WAL 与每日热备验证 #同步".into(),
                    project: "双向同步引擎 v1".into(),
                    project_id: Some(p_sync),
                    task_id: Some(t4),
                    tags: vec!["同步".into()],
                    kind: BlockKind::Actual,
                    date: d_prev,
                    day_idx: d_prev.weekday().num_days_from_monday() as usize,
                    start_min: 10 * 60,
                    end_min: 12 * 60,
                    lane: 0,
                    lane_count: 1,
                    color: 0x0D9488,
                    color_override: None,
                    running: false,
                    pinned: false,
                });
            }
            let d_next = mon_offset(3);
            if d_next != today {
                blocks.push(TimelineBlock {
                    id: Uuid::from_u128(0x600a),
                    title: "设计评审与性能压测 #评审".into(),
                    project: "刻简工作台".into(),
                    project_id: Some(p_core),
                    task_id: Some(t5),
                    tags: vec!["评审".into()],
                    kind: BlockKind::Actual,
                    date: d_next,
                    day_idx: d_next.weekday().num_days_from_monday() as usize,
                    start_min: 14 * 60,
                    end_min: 16 * 60,
                    lane: 0,
                    lane_count: 1,
                    color: 0x3B63D6,
                    color_override: None,
                    running: false,
                    pinned: false,
                });
            }
            blocks
        };
        for b in &mut demo_blocks {
            let pcol = b
                .project_id
                .and_then(|pid| demo_projects.iter().find(|p| p.id == pid).map(|p| p.color));
            b.color =
                resolve_block_color(&demo_color_prefs, b.color_override, b.kind, &b.tags, pcol);
        }
        let timer_color = |id: Id, fallback: u32| -> u32 {
            demo_blocks
                .iter()
                .find(|b| b.id == id)
                .map(|b| b.color)
                .unwrap_or(fallback)
        };
        let demo_running = vec![
            RunningTimerVm {
                id: Uuid::from_u128(0x6004),
                title: "联调 CPUI 0.4.3 离屏截图".into(),
                project: "刻简工作台".into(),
                elapsed_secs: 6012,
                started_hhmm: "13:30".into(),
                color: timer_color(Uuid::from_u128(0x6004), 0x3B63D6),
            },
            RunningTimerVm {
                id: Uuid::from_u128(0x6005),
                title: "撰写锚点设计笔记".into(),
                project: "知识库与文档".into(),
                elapsed_secs: 4215,
                started_hhmm: "14:00".into(),
                color: timer_color(Uuid::from_u128(0x6005), 0x7C3AED),
            },
        ];

        Self {
            orgs: vec![
                OrgVm {
                    id: org1,
                    name: "星桥研发团队".into(),
                    currency: "CNY".into(),
                    currency_customized: false,
                    allow_multiple_running_timers: true,
                    allow_overlapping_entries: true,
                    default_daily_capacity_minutes: 480,
                    workday_start: "09:00".into(),
                    workday_end: "18:00".into(),
                },
                OrgVm {
                    id: org2,
                    name: "客户交付团队".into(),
                    currency: "USD".into(),
                    currency_customized: true,
                    allow_multiple_running_timers: false,
                    allow_overlapping_entries: false,
                    default_daily_capacity_minutes: 420,
                    workday_start: "09:30".into(),
                    workday_end: "17:30".into(),
                },
            ],
            active_org_id: org1,
            user_name: "林知远".into(),
            projects: demo_projects,
            timeline_blocks: demo_blocks,
            timeline_color_prefs: demo_color_prefs,
            running_timers: demo_running,
            tasks: vec![
                TaskVm {
                    id: t1,
                    title: "整理旧库导入映射表".into(),
                    project_id: None, // 收件箱
                    project_name: "收件箱".into(),
                    status: TaskStatus::Todo,
                    priority: 700,
                    estimate_minutes: 45,
                    spent_minutes: 0,
                    due_label: Some("今天".into()),
                    scheduled_label: None,
                    schedule_pinned: false,
                    overdue: false,
                    today: true,
                    tags: vec!["import".into(), "inbox".into()],
                    deps: vec![],
                    linked_notes: vec!["M6 发布与验收清单".into()],
                    recurrence_rule: Some("weekdays".into()),
                    recurrence_label: Some("工作日".into()),
                    difficulty: "normal".into(),
                },
                TaskVm {
                    id: t2,
                    title: "核对 Wayland Portal 桌面文件 APP_ID".into(),
                    project_id: None, // 收件箱
                    project_name: "收件箱".into(),
                    status: TaskStatus::Todo,
                    priority: 850,
                    estimate_minutes: 30,
                    spent_minutes: 0,
                    due_label: Some("昨天（逾期）".into()),
                    scheduled_label: None,
                    schedule_pinned: false,
                    overdue: true,
                    today: true,
                    tags: vec!["wayland".into()],
                    deps: vec![],
                    linked_notes: vec![],
                    recurrence_rule: None,
                    recurrence_label: None,
                    difficulty: "easy".into(),
                },
                TaskVm {
                    id: t3,
                    title: "完成 CPUI 两栏工作台与 8 视图打磨".into(),
                    project_id: Some(p_core),
                    project_name: "刻简工作台".into(),
                    status: TaskStatus::Doing,
                    priority: 900,
                    estimate_minutes: 180,
                    spent_minutes: 125,
                    due_label: Some("2026-12-28".into()),
                    scheduled_label: Some("12/26 13:30–16:30".into()),
                    schedule_pinned: true,
                    overdue: false,
                    today: true,
                    tags: vec!["cpui".into(), "ui".into()],
                    deps: vec!["排班时间块自动装箱".into()],
                    linked_notes: vec!["M6 发布与验收清单".into()],
                    recurrence_rule: None,
                    recurrence_label: None,
                    difficulty: "hard".into(),
                },
                TaskVm {
                    id: t4,
                    title: "补齐排班诊断提示透传".into(),
                    project_id: Some(p_core),
                    project_name: "刻简工作台".into(),
                    status: TaskStatus::Todo,
                    priority: 750,
                    estimate_minutes: 120,
                    spent_minutes: 15,
                    due_label: Some("2026-12-29".into()),
                    scheduled_label: Some("12/27 09:30–11:30".into()),
                    schedule_pinned: false,
                    overdue: false,
                    today: false,
                    tags: vec!["sched".into()],
                    deps: vec!["完成 CPUI 两栏工作台与 8 视图打磨".into()],
                    linked_notes: vec![],
                    recurrence_rule: None,
                    recurrence_label: None,
                    difficulty: "normal".into(),
                },
                TaskVm {
                    id: t5,
                    title: "压测离线双端同步冲突裁决链路".into(),
                    project_id: Some(p_sync),
                    project_name: "双向同步引擎 v1".into(),
                    status: TaskStatus::Todo,
                    priority: 820,
                    estimate_minutes: 150,
                    spent_minutes: 40,
                    due_label: Some("前天（逾期）".into()),
                    scheduled_label: Some("12/26 15:30–17:00".into()),
                    schedule_pinned: false,
                    overdue: true,
                    today: true,
                    tags: vec!["sync".into(), "test".into()],
                    deps: vec![],
                    linked_notes: vec!["同步协议 3-way 合并记录".into()],
                    recurrence_rule: Some("weekly:1,3,5".into()),
                    recurrence_label: Some("每周一·三·五".into()),
                    difficulty: "hard".into(),
                },
                TaskVm {
                    id: t6,
                    title: "校验导出包图片路径重写".into(),
                    project_id: Some(p_docs),
                    project_name: "知识库与文档".into(),
                    status: TaskStatus::Done,
                    priority: 500,
                    estimate_minutes: 60,
                    spent_minutes: 55,
                    due_label: Some("2026-12-25".into()),
                    scheduled_label: None,
                    schedule_pinned: false,
                    overdue: false,
                    today: false,
                    tags: vec!["notes".into()],
                    deps: vec![],
                    linked_notes: vec!["知识库补丁维护指南".into()],
                    recurrence_rule: None,
                    recurrence_label: None,
                    difficulty: "normal".into(),
                },
            ],
            notes: vec![
                NoteVm {
                    id: f_product,
                    title: "产品与发布".into(),
                    visibility: "org".into(),
                    body: String::new(),
                    project_id: Some(p_core),
                    project_name: Some("刻简工作台".into()),
                    task_id: None,
                    parent_note_id: None,
                    format: NoteFormat::Folder,
                    is_folder: true,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: false,
                    tags: vec![],
                    updated_label: "10 分钟前".into(),
                    outline: vec![],
                    backlinks: vec![],
                    revisions: std::sync::Arc::new(vec![]),
                },
                NoteVm {
                    id: f_arch,
                    title: "架构设计".into(),
                    visibility: "org".into(),
                    body: String::new(),
                    project_id: Some(p_sync),
                    project_name: Some("双向同步引擎 v1".into()),
                    task_id: None,
                    parent_note_id: Some(f_product),
                    format: NoteFormat::Folder,
                    is_folder: true,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: false,
                    tags: vec![],
                    updated_label: "1 小时前".into(),
                    outline: vec![],
                    backlinks: vec![],
                    revisions: std::sync::Arc::new(vec![]),
                },
                NoteVm {
                    id: f_handbook,
                    title: "工程手册".into(),
                    visibility: "private".into(),
                    body: String::new(),
                    project_id: Some(p_docs),
                    project_name: Some("知识库与文档".into()),
                    task_id: None,
                    parent_note_id: None,
                    format: NoteFormat::Folder,
                    is_folder: true,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: false,
                    tags: vec![],
                    updated_label: "昨天".into(),
                    outline: vec![],
                    backlinks: vec![],
                    revisions: std::sync::Arc::new(vec![]),
                },
                NoteVm {
                    id: n1,
                    title: "M6 发布与验收清单".into(),
                    visibility: "org".into(),
                    body: kejian_notes::engine::markdown_to_docxml("# M6 发布与验收清单\n\n支持 **加粗**、*斜体*、`行内代码` 与 [[双链示例]]，保存时自动同步 D13 任务与工时。\n\n- [x] 验证 ldd 零 webkit / gtk / soup 依赖 +kejian 15m ^t_4e5f6a7b\n- [ ] 导出 8 视图明暗 16 张离屏 PNG +kejian 30m ^t_9a1b2c3d\n- @time 09:00-10:30 联调编辑器渲染 ^e_1122aabb\n\n> 预览与所见即所得模式均隐藏行尾短锚点，代码块内的示例行不参与提取。\n\n| 验收项 | 状态 |\n| --- | --- |\n| CPUI 离屏截图 | 已就绪 |\n| 离线图片粘贴 | 联调中 |\n\n```rust\n// 代码块示例：- [ ] 不会被 D13 提取\nfn ready() -> bool { true }\n```", "M6 发布与验收清单"),
                    project_id: Some(p_core),
                    project_name: Some("刻简工作台".into()),
                    task_id: Some(t3),
                    parent_note_id: Some(f_product),
                    format: NoteFormat::Docxml,
                    is_folder: false,
                    pinned: true,
                    archived: false,
                    auto_extract_tasks: true,
                    tags: vec!["M6".into(), "release".into()],
                    updated_label: "10 分钟前".into(),
                    outline: vec![(1, "M6 发布与验收清单".into())],
                    backlinks: vec!["同步协议 3-way 合并记录".into()],
                    revisions: std::sync::Arc::new(vec![
                        NoteRevisionVm {
                            id: Uuid::from_u128(0x4101),
                            summary: "补齐 D13 锚点示例与 #nolink 说明".into(),
                            created_label: "今天 14:40".into(),
                            body: "# M6 桌面端验收要点\n- [ ] 导出 8 视图明暗 16 张离屏 PNG".into(),
                        },
                        NoteRevisionVm {
                            id: Uuid::from_u128(0x4102),
                            summary: "初始版本".into(),
                            created_label: "昨天 19:15".into(),
                            body: "# M6 验收草稿\n待补充...".into(),
                        },
                    ]),
                },
                NoteVm {
                    id: n2,
                    title: "同步协议 3-way 合并记录".into(),
                    visibility: "org".into(),
                    body: kejian_notes::engine::markdown_to_docxml("# 同步冲突裁决规范\n\n- 不同字段各自修改 → 自动合并（`Merged`）\n- 同一字段双边修改 → 持久化 `sync_conflicts` 等待人工裁决\n- 私密笔记（`private`）仅作者本人可拉取与裁决\n\n相关：[[M6 发布与验收清单]]", "同步协议 3-way 合并记录"),
                    project_id: Some(p_sync),
                    project_name: Some("双向同步引擎 v1".into()),
                    task_id: Some(t5),
                    parent_note_id: Some(f_arch),
                    format: NoteFormat::Docxml,
                    is_folder: false,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: true,
                    tags: vec!["sync".into(), "spec".into()],
                    updated_label: "1 小时前".into(),
                    outline: vec![(1, "同步冲突裁决规范".into())],
                    backlinks: vec!["M6 发布与验收清单".into()],
                    revisions: std::sync::Arc::new(vec![]),
                },
                NoteVm {
                    id: n3,
                    title: "知识库补丁维护指南".into(),
                    visibility: "private".into(),
                    body: kejian_notes::engine::markdown_to_docxml("# 上游快照与零冲突红线\n\n严禁在同一二进制内同时链接冲突的数据库库文件。\n所有补丁统一保留在补丁目录中。", "知识库补丁维护指南"),
                    project_id: Some(p_docs),
                    project_name: Some("知识库与文档".into()),
                    task_id: None,
                    parent_note_id: Some(f_handbook),
                    format: NoteFormat::Docxml,
                    is_folder: false,
                    pinned: false,
                    archived: false,
                    auto_extract_tasks: false,
                    tags: vec!["upstream".into()],
                    updated_label: "昨天".into(),
                    outline: vec![(1, "上游快照与零冲突红线".into())],
                    backlinks: vec!["M6 发布与验收清单".into()],
                    revisions: std::sync::Arc::new(vec![]),
                },
            ],
            schedule: ScheduleVm {
                horizon_days: 14,
                bars: vec![
                    GanttBarVm {
                        task_id: t3,
                        title: "CPUI 两栏工作台".into(),
                        assignee: "林知远".into(),
                        start_day: 0.0,
                        duration_days: 2.5,
                        preview_start_day: None,
                        critical: true,
                        pinned: true,
                        progress_pct: 69,
                        deps: vec![],
                    },
                    GanttBarVm {
                        task_id: t4,
                        title: "L001–L004 诊断透传".into(),
                        assignee: "林知远".into(),
                        start_day: 2.5,
                        duration_days: 1.8,
                        preview_start_day: Some(3.0),
                        critical: true,
                        pinned: false,
                        progress_pct: 12,
                        deps: vec![t3],
                    },
                    GanttBarVm {
                        task_id: t5,
                        title: "双端同步冲突压测".into(),
                        assignee: "陈启明".into(),
                        start_day: 1.0,
                        duration_days: 2.4,
                        preview_start_day: Some(1.5),
                        critical: false,
                        pinned: false,
                        progress_pct: 27,
                        deps: vec![],
                    },
                    GanttBarVm {
                        task_id: t1,
                        title: "旧库导入映射校验".into(),
                        assignee: "周安琪".into(),
                        start_day: 4.3,
                        duration_days: 1.5,
                        preview_start_day: Some(4.8),
                        critical: true,
                        pinned: false,
                        progress_pct: 0,
                        deps: vec![t4],
                    },
                ],
                diagnostics: vec![
                    SchedDiagVm {
                        code: "L001".into(),
                        severity: DiagnosticSeverity::Warning,
                        message: "成员「林知远」在 12/26 14:00–15:10 存在并行分配（135% 容量）".into(),
                    },
                    SchedDiagVm {
                        code: "L002".into(),
                        severity: DiagnosticSeverity::Info,
                        message: "已自动保护锁定任务「CPUI 两栏工作台」".into(),
                    },
                    SchedDiagVm {
                        code: "L003".into(),
                        severity: DiagnosticSeverity::Hint,
                        message: "关键路径共 3 个节点，总工期 5.8 工作日".into(),
                    },
                    SchedDiagVm {
                        code: "L004".into(),
                        severity: DiagnosticSeverity::Error,
                        message: "任务「双端同步冲突压测」当前预计晚于原截止日期 1 天".into(),
                    },
                ],
                preview_changes: vec![
                    SchedChangeVm {
                        task_id: t4,
                        title: "L001–L004 诊断透传".into(),
                        old_span: "12/27 09:30–11:30".into(),
                        new_span: "12/28 13:00–15:00".into(),
                    },
                    SchedChangeVm {
                        task_id: t5,
                        title: "双端同步冲突压测".into(),
                        old_span: "12/26 15:30–17:00".into(),
                        new_span: "12/27 09:00–11:30".into(),
                    },
                ],
                unscheduled: vec![("调研 iOS 原生通知角标".into(), "容量不足（超过 14 天视野）".into())],
                member_loads: vec![
                    ("林知远".into(), 540, 480),
                    ("陈启明".into(), 390, 480),
                    ("周安琪".into(), 270, 420),
                ],
            },
            report_rows: vec![
                ReportRowVm {
                    key: "刻简工作台".into(),
                    cumulative_secs: 68_400,
                    wall_clock_secs: 54_900,
                    cost_cents: 1_520_000,
                    entries: 18,
                },
                ReportRowVm {
                    key: "双向同步引擎 v1".into(),
                    cumulative_secs: 45_600,
                    wall_clock_secs: 38_700,
                    cost_cents: 1_012_000,
                    entries: 12,
                },
                ReportRowVm {
                    key: "知识库与文档".into(),
                    cumulative_secs: 21_600,
                    wall_clock_secs: 19_800,
                    cost_cents: 0,
                    entries: 7,
                },
                ReportRowVm {
                    key: "收件箱 / 未归属".into(),
                    cumulative_secs: 7_200,
                    wall_clock_secs: 6_900,
                    cost_cents: 140_000,
                    entries: 4,
                },
            ],
            report_group_by: "project".into(),
            ai_messages: vec![
                AiMessageVm {
                    id: Uuid::from_u128(0x7001),
                    role: "user".into(),
                    content: "帮我把今天的会议纪要拆成任务，顺便把「L001–L004 诊断透传」重新排到下周一上午。".into(),
                    timestamp: "14:32".into(),
                },
                AiMessageVm {
                    id: Uuid::from_u128(0x7002),
                    role: "tool".into(),
                    content: "已调用只读工具：查询任务列表 · 预览 14 天排班".into(),
                    timestamp: "14:32".into(),
                },
                AiMessageVm {
                    id: Uuid::from_u128(0x7003),
                    role: "assistant".into(),
                    content: "已为你生成 2 项待确认变更预览卡片：\n1. 新建任务「验证 Win/macOS 交叉编译 Icon 嵌入」（低风险写入，若加入白名单可免确认直写）；\n2. 应用排班变更（高风险写入，涉及 2 个任务时间移动，恒需人工勾选确认）。\n\n确认无误后请在右侧卡片或确认弹窗中点击「确认执行」。".into(),
                    timestamp: "14:33".into(),
                },
            ],
            ai_pending: vec![
                PendingActionVm {
                    id: Uuid::from_u128(0x7101),
                    tool_name: "create_task".into(),
                    risk: RiskLevel::WriteLow,
                    summary: "在「刻简工作台」新建任务：验证 Win/macOS 图标嵌入".into(),
                    diff_preview: "+ title: \"验证 Win/macOS 图标嵌入\"\n+ estimate: 45m\n+ priority: 600".into(),
                    args_json: serde_json::json!({
                        "title": "验证 Win/macOS 图标嵌入",
                        "project": "刻简工作台",
                        "estimate_minutes": 45
                    }),
                    checked: true,
                    status: "pending".into(),
                },
                PendingActionVm {
                    id: Uuid::from_u128(0x7102),
                    tool_name: "apply_schedule".into(),
                    risk: RiskLevel::WriteHigh,
                    summary: "应用排班预览（移动 2 个未锁定任务，保护 1 个锁定块）".into(),
                    diff_preview: "~ L001–L004 诊断透传: 12/27 09:30 -> 12/28 13:00\n~ 双端同步冲突压测: 12/26 15:30 -> 12/27 09:00".into(),
                    args_json: serde_json::json!({
                        "changes_count": 2,
                        "keep_pinned": true
                    }),
                    checked: true,
                    status: "pending".into(),
                },
            ],
            providers: vec![
                ProviderVm {
                    id: Uuid::from_u128(0x8001),
                    name: "云端兼容模型网关".into(),
                    base_url: "https://api.deepseek.com/v1".into(),
                    model: "deepseek-chat".into(),
                    api_key_hint: Some("sk-••••9f2a".into()),
                    enabled: true,
                },
                ProviderVm {
                    id: Uuid::from_u128(0x8002),
                    name: "本地离线模型".into(),
                    base_url: "http://127.0.0.1:11434/v1".into(),
                    model: "qwen2.5-coder:14b".into(),
                    api_key_hint: None,
                    enabled: false,
                },
            ],
            tool_allows: vec![
                ToolAllowVm {
                    name: "start_timer".into(),
                    description: "为任务或笔记启动计时器".into(),
                    risk: RiskLevel::WriteLow,
                    auto_allowed: true,
                },
                ToolAllowVm {
                    name: "create_task".into(),
                    description: "创建待办任务（收件箱或指定项目）".into(),
                    risk: RiskLevel::WriteLow,
                    auto_allowed: false,
                },
                ToolAllowVm {
                    name: "create_note".into(),
                    description: "新建笔记文档".into(),
                    risk: RiskLevel::WriteLow,
                    auto_allowed: true,
                },
                ToolAllowVm {
                    name: "apply_schedule".into(),
                    description: "应用自动排班计划变更".into(),
                    risk: RiskLevel::WriteHigh,
                    auto_allowed: false,
                },
                ToolAllowVm {
                    name: "resolve_conflict".into(),
                    description: "裁决同步冲突记录".into(),
                    risk: RiskLevel::WriteHigh,
                    auto_allowed: false,
                },
            ],
            conflicts: vec![
                ConflictVm {
                    id: c1,
                    entity_type: "note".into(),
                    entity_id: n1,
                    title: "笔记：M6 发布与验收清单".into(),
                    status: "open".into(),
                    is_note: true,
                    merged_note_body: "# M6 桌面端验收要点\n- [ ] 导出 8 视图明暗 16 张离屏 PNG ^t_9a1b2c3d\n- [x] 验证 ldd 零 webkit/gtk 依赖（双端已合并）\n- [ ] 完成 Linux Wayland 热键实测".into(),
                    fields: vec![
                        ConflictFieldVm {
                            field: "title".into(),
                            kind: "value".into(),
                            base: "M6 发布清单".into(),
                            local: "M6 发布与验收清单".into(),
                            remote: "M6 桌面端验收清单".into(),
                            pick_remote: false,
                            hunks: vec![],
                        },
                        ConflictFieldVm {
                            field: "body".into(),
                            kind: "text".into(),
                            base: "- [ ] 验证 ldd 零 webkit 依赖".into(),
                            local: "- [x] 验证 ldd 零 webkit/gtk/soup 依赖".into(),
                            remote: "- [ ] 验证 ldd 依赖与 Wayland 热键".into(),
                            pick_remote: false,
                            hunks: vec![ConflictHunkVm {
                                base_lines: vec!["- [ ] 验证 ldd 零 webkit 依赖".into()],
                                local_lines: vec!["- [x] 验证 ldd 零 webkit/gtk/soup 依赖".into()],
                                remote_lines: vec!["- [ ] 验证 ldd 依赖与 Wayland 热键".into()],
                                conflicted: true,
                            }],
                        },
                    ],
                },
                ConflictVm {
                    id: c2,
                    entity_type: "task".into(),
                    entity_id: t5,
                    title: "任务：压测离线双端同步冲突裁决链路".into(),
                    status: "open".into(),
                    is_note: false,
                    merged_note_body: String::new(),
                    fields: vec![
                        ConflictFieldVm {
                            field: "estimate_minutes".into(),
                            kind: "value".into(),
                            base: "120".into(),
                            local: "150".into(),
                            remote: "180".into(),
                            pick_remote: true,
                            hunks: vec![],
                        },
                        ConflictFieldVm {
                            field: "priority".into(),
                            kind: "value".into(),
                            base: "700".into(),
                            local: "820".into(),
                            remote: "900".into(),
                            pick_remote: false,
                            hunks: vec![],
                        },
                    ],
                },
            ],
            sync_status: SyncStatusVm {
                connected: true,
                remote_url: "https://sync.kejian.local:8787".into(),
                device_id: "linux-workstation-01".into(),
                last_sync_at: "2026-12-26 14:48:12".into(),
                last_pulled_seq: 1284,
                last_pushed_seq: 1281,
                last_error: None,
            },
            members: vec![
                MemberVm {
                    id: Uuid::from_u128(0x9001),
                    name: "林知远".into(),
                    email: "lin@kejian.local".into(),
                    role: "Owner".into(),
                    rate_cents: Some(25000),
                },
                MemberVm {
                    id: Uuid::from_u128(0x9002),
                    name: "陈启明".into(),
                    email: "chen@kejian.local".into(),
                    role: "Admin".into(),
                    rate_cents: Some(22000),
                },
                MemberVm {
                    id: Uuid::from_u128(0x9003),
                    name: "周安琪".into(),
                    email: "zhou@kejian.local".into(),
                    role: "Employee".into(),
                    rate_cents: Some(18000),
                },
            ],
            api_tokens: vec![
                ApiTokenVm {
                    id: "tok_mcp_8f12".into(),
                    name: "桌面端智能助手令牌".into(),
                    hint: "kj_demo_…8f12".into(),
                    scopes: vec!["read".into(), "create".into(), "update".into(), "delete".into()],
                    created_at: "2026-12-20 09:30".into(),
                    expires_at: "2027-12-20".into(),
                },
                ApiTokenVm {
                    id: "tok_cli_3d09".into(),
                    name: "自动化同步令牌".into(),
                    hint: "kj_demo_…3d09".into(),
                    scopes: vec!["read".into()],
                    created_at: "2026-12-12 14:15".into(),
                    expires_at: "2027-12-12".into(),
                },
            ],
            today_cumulative_secs: 21_480, // 5h 58m
            today_wall_clock_secs: 16_920, // 4h 42m
            today_estimate_mins: 540,      // 超出 480m 容量 -> 触发超载告警！
            daily_capacity_mins: 480,
            note_ref_counts,
            gamification: {
                let lv = 4;
                let rank = kejian_core::gamification::rank_for_level(lv);
                let seals = kejian_core::gamification::evaluate_seals(lv, 9, 625, 2, 18)
                    .into_iter()
                    .map(|s| SealBadgeVm {
                        code: s.code.into(),
                        name: s.name.into(),
                        glyph: s.glyph.into(),
                        condition: s.condition.into(),
                        unlocked: s.unlocked,
                    })
                    .collect();
                GamificationProfileVm {
                    enabled: true,
                    forgiving_mode: false,
                    level: lv,
                    rank_title: rank.title.into(),
                    rank_motto: rank.motto.into(),
                    rank_color: rank.color_hex,
                    xp: 92,
                    xp_next: kejian_core::gamification::xp_for_next_level(lv),
                    hp: 46,
                    max_hp: 50,
                    coins: 68,
                    total_focus_xp_minutes: 625,
                    streak_freeze_count: 1,
                    seals,
                }
            },
            habits: vec![
                HabitVm {
                    id: Uuid::from_u128(0xA001),
                    title: "晨读经史 20 分钟".into(),
                    kind: "positive".into(),
                    cadence_rule: "daily".into(),
                    cadence_label: "每日".into(),
                    difficulty: "normal".into(),
                    target_time: Some("07:30".into()),
                    streak: 9,
                    best_streak: 9,
                    positive_count: 14,
                    negative_count: 0,
                    due_today: true,
                    done_today: false,
                    week_dots: [1, 1, 1, 1, 1, 1, 0],
                },
                HabitVm {
                    id: Uuid::from_u128(0xA002),
                    title: "番茄深学 25 分钟".into(),
                    kind: "positive".into(),
                    cadence_rule: "weekdays".into(),
                    cadence_label: "工作日".into(),
                    difficulty: "hard".into(),
                    target_time: Some("09:30".into()),
                    streak: 5,
                    best_streak: 7,
                    positive_count: 11,
                    negative_count: 0,
                    due_today: true,
                    done_today: true,
                    week_dots: [1, 3, 1, 1, 1, 1, 1],
                },
                HabitVm {
                    id: Uuid::from_u128(0xA003),
                    title: "有氧 / 拉伸 20 分钟".into(),
                    kind: "both".into(),
                    cadence_rule: "daily".into(),
                    cadence_label: "每日".into(),
                    difficulty: "normal".into(),
                    target_time: Some("18:30".into()),
                    streak: 3,
                    best_streak: 5,
                    positive_count: 6,
                    negative_count: 1,
                    due_today: true,
                    done_today: false,
                    week_dots: [1, 1, 2, 1, 1, 1, 0],
                },
                HabitVm {
                    id: Uuid::from_u128(0xA004),
                    title: "熬夜刷屏过 23:30".into(),
                    kind: "negative".into(),
                    cadence_rule: "daily".into(),
                    cadence_label: "每日".into(),
                    difficulty: "easy".into(),
                    target_time: None,
                    streak: 0,
                    best_streak: 0,
                    positive_count: 0,
                    negative_count: 1,
                    due_today: false,
                    done_today: false,
                    week_dots: [0, 0, 2, 0, 0, 0, 0],
                },
            ],
            rewards: vec![
                RewardVm {
                    id: Uuid::from_u128(0xB001),
                    title: "茗茶小憩半时辰".into(),
                    description: "泡一壶好茶，安心放空或听曲 30 分钟".into(),
                    cost_coins: 20,
                    redeemed_count: 2,
                },
                RewardVm {
                    id: Uuid::from_u128(0xB002),
                    title: "周末影游一小时".into(),
                    description: "完成周课后的沉浸放松时光".into(),
                    cost_coins: 45,
                    redeemed_count: 0,
                },
                RewardVm {
                    id: Uuid::from_u128(0xB003),
                    title: "心仪好书 / 文房基金".into(),
                    description: "为持续精进添置一件趁手好物".into(),
                    cost_coins: 65,
                    redeemed_count: 0,
                },
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d13_preview_hides_anchors_and_skips_fences() {
        let md = "\
# 标题
- [ ] 完成文档 +kejian 30m ^t_0123abcd
- [x] 已完成 ^t_deadbeef
- @time 09:00-10:30 评审会 ^e_aabbccdd
- [ ] 正文foo^t_0123abcd
```rust
- [ ] 代码块里的假任务 ^t_99999999
- @time 11:00-12:00 假工时 ^e_88888888
```
";
        let lines = parse_note_preview_lines(md);
        assert!(matches!(lines[0], NotePreviewLine::Heading { level: 1, .. }));
        match &lines[1] {
            NotePreviewLine::Task {
                done,
                text,
                anchor,
                estimate,
                project,
                ..
            } => {
                assert!(!done);
                assert_eq!(text, "完成文档");
                assert_eq!(anchor.as_ref().map(|a| a.0.as_str()), Some("^t_0123abcd"));
                assert_eq!(estimate.as_deref(), Some("30m"));
                assert_eq!(project.as_deref(), Some("kejian"));
            }
            other => panic!("expected task line, got {other:?}"),
        }
        match &lines[2] {
            NotePreviewLine::Task { done, text, anchor, .. } => {
                assert!(*done);
                assert_eq!(text, "已完成");
                assert!(anchor.is_some());
            }
            other => panic!("expected done task, got {other:?}"),
        }
        match &lines[3] {
            NotePreviewLine::TimeEntry {
                span_label,
                text,
                anchor,
                ..
            } => {
                assert_eq!(span_label, "09:00-10:30");
                assert_eq!(text, "评审会");
                assert_eq!(anchor.as_ref().map(|a| a.0.as_str()), Some("^e_aabbccdd"));
            }
            other => panic!("expected time entry, got {other:?}"),
        }
        // 正文无前导空白的 ^t_ 不应被剥除
        match &lines[4] {
            NotePreviewLine::Task { text, anchor, .. } => {
                assert_eq!(text, "正文foo^t_0123abcd");
                assert!(anchor.is_none());
            }
            other => panic!("expected unanchored task, got {other:?}"),
        }
        // 围栏内保持 CodeFence 原样
        assert!(matches!(lines[5], NotePreviewLine::CodeFence(_)));
    }

    #[test]
    fn escape_guard_blocks_hide_when_any_modal_open() {
        assert!(!should_escape_hide_window(true, false, true));
        assert!(!should_escape_hide_window(false, true, true));
        assert!(!should_escape_hide_window(true, true, true));
        assert!(should_escape_hide_window(false, false, true));
        assert!(!should_escape_hide_window(false, false, false));
    }

    #[test]
    fn note_tree_rows_and_valid_move_targets_handle_nesting_and_search() {
        let snap = WorkspaceSnapshot::demo();
        let all_folders: HashSet<Id> = snap
            .notes
            .iter()
            .filter(|n| n.is_folder)
            .map(|n| n.id)
            .collect();
        let rows = build_note_tree_rows(&snap.notes, &all_folders, "");
        assert_eq!(rows.len(), 6);
        // 根目录文件夹 "产品与发布" 与 "工程手册" 在 depth 0
        assert!(rows[0].is_folder && rows[0].depth == 0);
        let f_product = rows[0].id;
        assert_eq!(rows[0].child_note_count, 2);
        // 展开时子节点在 depth >= 1
        assert!(rows.iter().any(|r| r.depth == 2));

        // 折叠 "产品与发布" 后应隐藏其子节点
        let mut collapsed = all_folders.clone();
        collapsed.remove(&f_product);
        let c_rows = build_note_tree_rows(&snap.notes, &collapsed, "");
        assert_eq!(c_rows.len(), 3); // 产品与发布, 工程手册, 知识库补丁维护指南

        // 搜索强制展开祖先链
        let s_rows = build_note_tree_rows(&snap.notes, &HashSet::new(), "3-way");
        assert_eq!(s_rows.len(), 3); // 产品与发布 -> 架构设计 -> 同步协议 3-way 合并记录

        // 移动候选排除自身及子孙（包含子文件夹与子文档），同时保留其他文件夹与普通笔记（支持思源子文档嵌套）
        let targets = valid_move_targets(&snap.notes, f_product);
        assert_eq!(targets[0], (String::new(), "根目录".to_string()));
        assert!(!targets.iter().any(|(id, _)| id == &f_product.to_string()));
        assert!(!targets.iter().any(|(_, label)| label.contains("架构设计")));
        assert!(targets.iter().any(|(_, label)| label == "📁 工程手册"));
        assert!(targets.iter().any(|(_, label)| label.starts_with("📄 ")));

        // 标签聚合统计
        let tags = collect_note_tags(&snap.notes);
        assert!(tags.iter().any(|(tg, cnt)| tg == "M6" && *cnt == 1));
        assert!(tags.iter().any(|(tg, cnt)| tg == "sync" && *cnt == 1));

        // 反向链接与未链接提及扫描
        let n1 = snap.notes.iter().find(|n| n.title == "M6 发布与验收清单").unwrap();
        let (bls, mentions) = find_backlinks_and_mentions(&snap.notes, n1);
        assert_eq!(bls.len(), 1);
        assert_eq!(bls[0].1, "同步协议 3-way 合并记录");
        assert!(mentions.is_empty());
    }

    #[test]
    fn task_filter_calendar_labels_and_report_markdown_work() {
        let snap = WorkspaceSnapshot::demo();
        let open_n = snap
            .tasks
            .iter()
            .filter(|tk| matches_task_filter(tk, TaskFilter::Open, ""))
            .count();
        let doing_n = snap
            .tasks
            .iter()
            .filter(|tk| matches_task_filter(tk, TaskFilter::Doing, ""))
            .count();
        let done_n = snap
            .tasks
            .iter()
            .filter(|tk| matches_task_filter(tk, TaskFilter::Done, ""))
            .count();
        let overdue_n = snap
            .tasks
            .iter()
            .filter(|tk| matches_task_filter(tk, TaskFilter::Overdue, ""))
            .count();
        assert_eq!(open_n + done_n, snap.tasks.len());
        assert_eq!(doing_n, 1);
        assert_eq!(done_n, 1);
        assert_eq!(overdue_n, 2);
        assert!(snap
            .tasks
            .iter()
            .any(|tk| matches_task_filter(tk, TaskFilter::All, "WAYLAND")));
        assert!(!snap
            .tasks
            .iter()
            .any(|tk| matches_task_filter(tk, TaskFilter::Done, "wayland")));

        let sun = chrono::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        assert_eq!(format_zh_date_badge(sun), "2026-12-27 周日");
        let wk = format_week_headers(sun);
        assert_eq!(wk[0], "周一 12/21");
        assert_eq!(wk[4], "周五 12/25");
        assert_eq!(wk[6], "周日 12/27");
        assert_eq!(format_gantt_day_label(sun, 0), "12/27 今");
        assert_eq!(format_gantt_day_label(sun, 1), "12/28 一");
        assert!(is_weekend_day(sun, 0));
        assert!(!is_weekend_day(sun, 1));
        assert!(is_weekend_day(sun, 6));

        let md = format_report_markdown(
            "project",
            "CNY",
            &[ReportRowVm {
                key: "核心 | 研发".into(),
                cumulative_secs: 7200,
                wall_clock_secs: 5400,
                cost_cents: 12000,
                entries: 3,
            }],
        );
        assert!(md.contains("按项目"));
        assert!(md.contains("核心 \\| 研发"));
        assert!(md.contains("2.00h"));
        assert!(md.contains("1.50h"));
        assert!(md.contains("¥120.00"));
        assert!(md.contains("**合计**"));
    }

    #[test]
    fn adaptive_layout_handles_all_four_tiers_and_dual_day_threshold() {
        let wide = AdaptiveLayout::compute(
            1440.0, 900.0, true, true, 212.0, 500.0, WorkbenchTimelineMode::Auto, true, true,
        );
        assert_eq!(wide.tier, LayoutTier::Wide);
        assert!(wide.show_left_inline && wide.show_right_inline);
        assert!(wide.workbench_dual_day);
        assert!(wide.show_org_in_topbar);
        assert_eq!(wide.kpi_cols, 4);

        let std_l = AdaptiveLayout::compute(
            1280.0, 800.0, true, true, 212.0, 368.0, WorkbenchTimelineMode::Auto, true, true,
        );
        assert_eq!(std_l.tier, LayoutTier::Standard);
        assert!(std_l.show_left_inline && std_l.show_right_inline);
        assert!(!std_l.workbench_dual_day);

        let compact = AdaptiveLayout::compute(
            960.0, 720.0, true, true, 212.0, 368.0, WorkbenchTimelineMode::DualDay, true, true,
        );
        assert_eq!(compact.tier, LayoutTier::Compact);
        assert!(!compact.show_left_inline && compact.show_right_inline);
        assert!(compact.compact_topbar_tabs);
        assert_eq!(compact.kpi_cols, 2);

        let narrow = AdaptiveLayout::compute(
            780.0, 620.0, true, true, 212.0, 368.0, WorkbenchTimelineMode::DualDay, true, true,
        );
        assert_eq!(narrow.tier, LayoutTier::Narrow);
        assert!(!narrow.show_left_inline && !narrow.show_right_inline);
        assert!(!narrow.show_brand_text);
        assert!(narrow.compact_timer_pill);
        assert_eq!(narrow.main_padding, 10.0);

        let forced_single = AdaptiveLayout::compute(
            1440.0, 900.0, true, true, 212.0, 520.0, WorkbenchTimelineMode::SingleDay, true, true,
        );
        assert!(!forced_single.workbench_dual_day);

        let clamped = AdaptiveLayout::compute(
            1040.0, 700.0, true, true, 300.0, 620.0, WorkbenchTimelineMode::Auto, true, true,
        );
        assert!(1040.0 - clamped.left_w - clamped.right_w >= 300.0);
    }

    #[test]
    fn workbench_classification_and_scope_filters() {
        let snap = WorkspaceSnapshot::demo();
        let doing = snap.tasks.iter().find(|t| t.status == TaskStatus::Doing).unwrap();
        assert_eq!(classify_task_kanban(doing), KanbanBucket::InProgress);
        assert_eq!(classify_task_msw(doing), MswBucket::Must);
        assert!(matches_workbench_scope(doing, WorkbenchScope::Today));

        let done = snap.tasks.iter().find(|t| t.status == TaskStatus::Done).unwrap();
        assert!(matches_workbench_scope(done, WorkbenchScope::Done));
        assert!(!matches_workbench_scope(done, WorkbenchScope::AllOpen));

        let inbox_cnt = snap
            .tasks
            .iter()
            .filter(|t| matches_workbench_scope(t, WorkbenchScope::Inbox))
            .count();
        assert!(inbox_cnt >= 1);

        // 有前置依赖且非逾期/进行中的任务在 MSW 模式下归入 Later（与看板 Waiting 一致）
        let mut blocked = done.clone();
        blocked.status = TaskStatus::Todo;
        blocked.overdue = false;
        blocked.priority = 400;
        blocked.deps = vec!["前置任务".into()];
        assert_eq!(classify_task_msw(&blocked), MswBucket::Later);
        assert_eq!(classify_task_kanban(&blocked), KanbanBucket::Waiting);
    }
}
