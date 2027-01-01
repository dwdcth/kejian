//! 跨线程消息总线（`UiBus`：`mpsc::Sender<AppMsg>` + `cpui::Waker`）。

use std::path::PathBuf;
use std::sync::mpsc;

use kejian_core::{Id, Resolution, TaskStatus};
use kejian_import::{ImportKind, ImportSummary};

use crate::state::WorkspaceSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    SolidtimeZip,
    Csv,
    MdDir,
    Proj,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Success,
    Warning,
    Danger,
}

/// 工作台快速添加任务栏提交参数（聚合快捷语法与工具栏覆盖项）。
#[derive(Debug, Clone)]
pub struct QuickTaskInput {
    pub title: String,
    pub project_id: Option<Id>,
    pub project_name_hint: Option<String>,
    pub scheduled_date: Option<chrono::NaiveDate>,
    pub scheduled_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deadline: Option<chrono::NaiveDate>,
    pub priority: Option<i32>,
    pub estimate_minutes: Option<i32>,
    pub spent_minutes: Option<i32>,
    pub recurrence_rule: Option<String>,
    pub note_body: Option<String>,
    pub add_to_top: bool,
    pub time_range: Option<kejian_core::TimeRange>,
    pub tags: Vec<String>,
}

/// UI 线程 → 后台 Tokio worker 线程的异步指令。
pub enum WorkerCmd {
    ConnectAndLoad {
        database_url: String,
        active_org_id: Option<Id>,
    },
    BackupAndResetDb {
        database_url: String,
    },
    CreateOrganization {
        name: String,
    },
    SwitchOrg(Id),
    QuickCapture(String),
    CreateTaskQuick(QuickTaskInput),
    StartTimer {
        title: String,
        project_id: Option<Id>,
        task_id: Option<Id>,
        project_name_hint: Option<String>,
        create_linked_task: bool,
    },
    StartDirectiveTimer {
        note_id: Id,
        anchor_id: Option<String>,
        title: String,
        project_id: Option<Id>,
    },
    StopTimer(Id),
    StopAllTimers,
    CreateTimeEntry {
        title: String,
        project_id: Option<Id>,
        task_id: Option<Id>,
        start: chrono::DateTime<chrono::Utc>,
        end: Option<chrono::DateTime<chrono::Utc>>,
        color_override: Option<u32>,
        project_name_hint: Option<String>,
        create_linked_task: bool,
    },
    UpdateTimeEntry {
        entry_id: Id,
        title: Option<String>,
        project_id: Option<Option<Id>>,
        task_id: Option<Option<Id>>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<Option<chrono::DateTime<chrono::Utc>>>,
        color_override: Option<Option<u32>>,
        project_name_hint: Option<String>,
        create_linked_task: bool,
    },
    ScheduleTask {
        task_id: Id,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
        pin: bool,
    },
    UnscheduleTask {
        task_id: Id,
    },
    PromoteTimeEntryToTask {
        entry_id: Id,
    },
    CreateProject {
        name: String,
    },
    DeleteTimeEntry(Id),
    SplitTimeEntry {
        entry_id: Id,
        split_at: chrono::DateTime<chrono::Utc>,
    },
    SaveTimelineColorPrefs(crate::state::TimelineColorPrefs),
    ClearAllTimeEntryColors,
    UpdateProjectColor {
        project_id: Id,
        color_hex: String,
    },
    CreateTask {
        title: String,
        project_id: Option<Id>,
        estimate_minutes: Option<i32>,
    },
    CreateTaskExtended {
        title: String,
        project_id: Option<Id>,
        estimate_minutes: Option<i32>,
        recurrence_rule: Option<String>,
        difficulty: Option<String>,
    },
    UpdateTaskMeta {
        task_id: Id,
        recurrence_rule: Option<Option<String>>,
        difficulty: Option<String>,
    },
    CreateHabit {
        title: String,
        kind: String,
        cadence_rule: String,
        difficulty: String,
    },
    CheckinHabit {
        habit_id: Id,
        direction: String,
    },
    DeleteHabit(Id),
    CreateReward {
        title: String,
        description: String,
        cost_coins: i32,
    },
    RedeemReward(Id),
    DeleteReward(Id),
    UpdateGamificationSettings {
        enabled: Option<bool>,
        forgiving_mode: Option<bool>,
    },
    ApplyGamifiedPlan {
        project_id: Option<Id>,
        plan: kejian_core::gamification::GamifiedPlanDraft,
    },
    SetTaskStatus {
        task_id: Id,
        status: TaskStatus,
    },
    RescheduleTaskTomorrow {
        task_id: Id,
    },
    ToggleTaskPin {
        task_id: Id,
    },
    SaveNote {
        note_id: Id,
        body: String,
        auto_extract: bool,
        save_token: u64,
        silent: bool,
    },
    WakeAfterMs(u64),
    SaveNoteImage {
        bytes: Vec<u8>,
        caption: Option<String>,
    },
    SetNoteAutoExtract {
        note_id: Id,
        enabled: bool,
    },
    CreateNote {
        title: String,
        project_id: Option<Id>,
        parent_note_id: Option<Id>,
        is_folder: bool,
    },
    CreateLinkedTaskNote {
        task_id: Id,
        title: String,
        project_id: Option<Id>,
        parent_note_id: Option<Id>,
    },
    CreateNoteWithBody {
        title: String,
        body_md: String,
        project_id: Option<Id>,
        parent_note_id: Option<Id>,
        tags: Vec<String>,
    },
    SetReportGroupBy(String),
    LoadNoteDetail {
        note_id: Id,
    },
    SearchNoteBodies {
        query: String,
        seq: u64,
    },
    RenameNote {
        note_id: Id,
        title: String,
    },
    DuplicateNote {
        note_id: Id,
    },
    MoveNote {
        note_id: Id,
        parent_note_id: Option<Id>,
    },
    DeleteNote {
        note_id: Id,
    },
    OpenOrCreateDailyNote {
        date_str: String,
    },
    AppendDailyNote {
        date_str: String,
        text: String,
    },
    UpdateNoteMeta {
        note_id: Id,
        pinned: Option<bool>,
        tags: Option<Vec<String>>,
        visibility: Option<String>,
    },
    RestoreNoteRevision {
        note_id: Id,
        revision_id: Id,
    },
    LinkMentionInNote {
        source_note_id: Id,
        target_title: String,
    },
    PreviewSchedule,
    ApplySchedule,
    PairRemote {
        remote_url: String,
        token: String,
    },
    PublishLocalOrgAndBind {
        remote_url: String,
        token: String,
        org_id: Id,
        sync_after: bool,
    },
    BindExistingRemoteOrg {
        remote_url: String,
        token: String,
        target_org_id: Id,
        sync_after: bool,
    },
    SyncNow {
        remote_url: String,
        token: String,
    },
    ProbeSyncStatus {
        remote_url: String,
        token: String,
        manual: bool,
    },
    RefreshSnapshot,
    ConfigureAutoSync {
        remote_url: String,
        token: String,
        interval_secs: u64,
    },
    ResolveConflict {
        conflict_id: Id,
        resolution: Resolution,
        remote_url: String,
        token: String,
    },
    RunImport {
        kind: ImportKind,
        path: PathBuf,
        dry_run: bool,
    },
    RunExport {
        kind: ExportKind,
        out_path: PathBuf,
    },
    UpdateTimerPolicy {
        allow_multiple: bool,
        allow_overlapping: bool,
    },
    UpdateOrgCurrency {
        /// `None` 表示跟随系统语言自动确定币种。
        currency: Option<String>,
    },
    CreateApiToken {
        name: String,
        scopes: Vec<String>,
    },
    RevokeApiToken {
        token_id: String,
    },
    SaveToolAllowlist {
        allowed_tools: Vec<String>,
    },
    SendAiMessage {
        prompt: String,
        auto_allow_tools: Vec<String>,
    },
    DecideAiActions {
        approved_ids: Vec<Id>,
        rejected_ids: Vec<Id>,
    },
    SaveProvider {
        name: String,
        base_url: String,
        model: String,
        api_key: Option<String>,
        enabled: bool,
    },
    RenderDiagram {
        key: u64,
        kind: kejian_notes::DiagramKind,
        source: String,
        dark: bool,
        max_w: f32,
        dpr: f32,
    },
    DecodeNoteImage {
        note_id: Option<Id>,
        url: String,
        remote_mode: crate::config::RemoteImageMode,
    },
    RewriteNoteImageUrl {
        note_id: Id,
        from_url: String,
        to_url: String,
    },
    ClearRemoteImageCache,
    Shutdown,
}

/// 单篇笔记元数据增量补丁（用于改名/置顶/移动/标签/自动提取开关，避免全量重载万篇笔记）。
pub struct NoteHeaderPatch {
    pub id: Id,
    pub title: String,
    pub parent_note_id: Option<Id>,
    pub pinned: bool,
    pub archived: bool,
    pub visibility: String,
    pub tags: Vec<String>,
    pub auto_extract_tasks: bool,
    pub updated_label: String,
}

/// 后台 Tokio worker 线程 → UI 线程的回传事件。
pub enum AppMsg {
    SnapshotLoaded(Box<WorkspaceSnapshot>),
    ConnectFailed { db_path: String, error: String },
    Toast { tone: ToastTone, text: String },
    ImportFinished(ImportSummary),
    ExportFinished { path: String, summary: String },
    SyncFinished { message: String, ok: bool },
    SyncProgress(Box<crate::state::SyncProgressVm>),
    SyncBindChoiceRequired(Box<crate::state::SyncBindChoiceVm>),
    RemoteBound { org_id: Id },
    ConflictResolved(Id),
    NoteSaved {
        note_id: Id,
        new_body: String,
        created_count: usize,
        save_token: u64,
        silent: bool,
    },
    NoteSaveFailed {
        note_id: Id,
        save_token: u64,
        error: String,
    },
    NoteCreated { note_id: Id, is_folder: bool },
    NoteHeaderPatched(Box<NoteHeaderPatch>),
    NoteDetailLoaded {
        note_id: Id,
        title: String,
        body: String,
        format: kejian_core::NoteFormat,
        revisions: Vec<crate::state::NoteRevisionVm>,
        backlinks: Vec<(Id, String, String)>,
        mentions: Vec<(Id, String, String)>,
    },
    NoteBacklinksLoaded {
        note_id: Id,
        backlinks: Vec<(Id, String, String)>,
        mentions: Vec<(Id, String, String)>,
    },
    NoteSearchHits {
        seq: u64,
        query: String,
        ids: Vec<Id>,
    },
    NoteImageSaved { url: String, caption: Option<String> },
    DiagramRendered {
        key: u64,
        result: Result<(kejian_notes::RasterizedBitmap, bool), String>,
    },
    NoteImageDecoded {
        note_id: Option<Id>,
        url: String,
        persisted_local_url: Option<String>,
        decoded: Option<(u32, u32, Vec<u8>)>,
    },
    AiReply { text: String },
    ApiTokenIssued {
        name: String,
        access_token: String,
        expires_at: String,
    },
    Error(String),
}

/// 可 Clone / Send 的轻量消息桥（持有 `Sender` + `cpui::Waker`）。
#[derive(Clone)]
pub struct UiBus {
    tx: mpsc::Sender<AppMsg>,
    waker: cpui::Waker,
}

impl UiBus {
    pub fn new(tx: mpsc::Sender<AppMsg>, waker: cpui::Waker) -> Self {
        Self { tx, waker }
    }

    pub fn send(&self, msg: AppMsg) {
        if self.tx.send(msg).is_ok() {
            self.waker.wake();
        }
    }

    pub fn toast(&self, tone: ToastTone, text: impl Into<String>) {
        self.send(AppMsg::Toast {
            tone,
            text: text.into(),
        });
    }

    pub fn wake(&self) {
        self.waker.wake();
    }
}
