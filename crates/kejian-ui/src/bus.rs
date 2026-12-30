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

/// UI 线程 → 后台 Tokio worker 线程的异步指令。
pub enum WorkerCmd {
    ConnectAndLoad {
        database_url: String,
        active_org_id: Option<Id>,
    },
    SwitchOrg(Id),
    QuickCapture(String),
    StartTimer {
        title: String,
        project_id: Option<Id>,
        task_id: Option<Id>,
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
    },
    UpdateTimeEntry {
        entry_id: Id,
        title: Option<String>,
        project_id: Option<Option<Id>>,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<Option<chrono::DateTime<chrono::Utc>>>,
        color_override: Option<Option<u32>>,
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
    CreateNoteWithBody {
        title: String,
        body_md: String,
        project_id: Option<Id>,
        parent_note_id: Option<Id>,
        tags: Vec<String>,
    },
    SetReportGroupBy(String),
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
    SyncNow {
        remote_url: String,
        token: String,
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
    Shutdown,
}

/// 后台 Tokio worker 线程 → UI 线程的回传事件。
pub enum AppMsg {
    SnapshotLoaded(Box<WorkspaceSnapshot>),
    Toast { tone: ToastTone, text: String },
    ImportFinished(ImportSummary),
    ExportFinished { path: String, summary: String },
    SyncFinished { message: String, ok: bool },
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
    NoteImageSaved { url: String, caption: Option<String> },
    AiReply { text: String },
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
