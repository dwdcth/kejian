//! 跨 crate 共享枚举（M0 冻结契约）。
//!
//! 与 SeaORM 实体列的字符串形态（`string_value`/`from_string`）保持一一对应；
//! 迁移与实体的列定义由 `entities` 模块按 SPEC §4 落地时使用同一批值。
//! **Wave 1 子代理不得修改本文件。**

use std::fmt;

/// 任务状态（`tasks.status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    Todo,
    Doing,
    Done,
    Dropped,
}

impl TaskStatus {
    pub const ALL: [TaskStatus; 4] = [Self::Todo, Self::Doing, Self::Done, Self::Dropped];
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Doing => "doing",
            Self::Done => "done",
            Self::Dropped => "dropped",
        }
    }
    /// 解析列值；命名 `parse` 而非 `from_str` 以避开 clippy `should_implement_trait`
    /// （如需 `?` 语法可后续包一层 `FromStr`）。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "todo" => Some(Self::Todo),
            "doing" => Some(Self::Doing),
            "done" => Some(Self::Done),
            "dropped" => Some(Self::Dropped),
            _ => None,
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 笔记可见性（`notes.visibility`）：`private` 仅作者；`org` 组织内可见。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoteVisibility {
    Private,
    Org,
}

impl NoteVisibility {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Org => "org",
        }
    }
}

/// 同步实体类型（`change_log.entity_type` / `sync_conflicts.entity_type`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntityType {
    Organization,
    Member,
    Role,
    Client,
    Project,
    Task,
    Tag,
    TimeEntry,
    TaskDependency,
    ResourceCalendar,
    MemberLeave,
    FixedEvent,
    Note,
    NoteRevision,
    NoteLink,
    NoteEntityRef,
    AiProvider,
    AiSession,
    AiMessage,
    AiPendingAction,
    Setting,
    Habit,
    HabitLog,
    Reward,
    GamificationProfile,
}

impl EntityType {
    /// 全部枚举变体的单一权威清单（用于注册表漂移检测）。
    pub const ALL: &'static [Self] = &[
        Self::Organization,
        Self::Member,
        Self::Role,
        Self::Client,
        Self::Project,
        Self::Task,
        Self::Tag,
        Self::TimeEntry,
        Self::TaskDependency,
        Self::ResourceCalendar,
        Self::MemberLeave,
        Self::FixedEvent,
        Self::Note,
        Self::NoteRevision,
        Self::NoteLink,
        Self::NoteEntityRef,
        Self::AiProvider,
        Self::AiSession,
        Self::AiMessage,
        Self::AiPendingAction,
        Self::Setting,
        Self::Habit,
        Self::HabitLog,
        Self::Reward,
        Self::GamificationProfile,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Organization => "organization",
            Self::Member => "member",
            Self::Role => "role",
            Self::Client => "client",
            Self::Project => "project",
            Self::Task => "task",
            Self::Tag => "tag",
            Self::TimeEntry => "time_entry",
            Self::TaskDependency => "task_dependency",
            Self::ResourceCalendar => "resource_calendar",
            Self::MemberLeave => "member_leave",
            Self::FixedEvent => "fixed_event",
            Self::Note => "note",
            Self::NoteRevision => "note_revision",
            Self::NoteLink => "note_link",
            Self::NoteEntityRef => "note_entity_ref",
            Self::AiProvider => "ai_provider",
            Self::AiSession => "ai_session",
            Self::AiMessage => "ai_message",
            Self::AiPendingAction => "ai_pending_action",
            Self::Setting => "setting",
            Self::Habit => "habit",
            Self::HabitLog => "habit_log",
            Self::Reward => "reward",
            Self::GamificationProfile => "gamification_profile",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "organization" => Some(Self::Organization),
            "member" => Some(Self::Member),
            "role" => Some(Self::Role),
            "client" => Some(Self::Client),
            "project" => Some(Self::Project),
            "task" => Some(Self::Task),
            "tag" => Some(Self::Tag),
            "time_entry" => Some(Self::TimeEntry),
            "task_dependency" => Some(Self::TaskDependency),
            "resource_calendar" => Some(Self::ResourceCalendar),
            "member_leave" => Some(Self::MemberLeave),
            "fixed_event" => Some(Self::FixedEvent),
            "note" => Some(Self::Note),
            "note_revision" => Some(Self::NoteRevision),
            "note_link" => Some(Self::NoteLink),
            "note_entity_ref" => Some(Self::NoteEntityRef),
            "ai_provider" => Some(Self::AiProvider),
            "ai_session" => Some(Self::AiSession),
            "ai_message" => Some(Self::AiMessage),
            "ai_pending_action" => Some(Self::AiPendingAction),
            "setting" => Some(Self::Setting),
            "habit" => Some(Self::Habit),
            "habit_log" => Some(Self::HabitLog),
            "reward" => Some(Self::Reward),
            "gamification_profile" => Some(Self::GamificationProfile),
            _ => None,
        }
    }

    /// 是否参与跨设备双向同步并具备业务表物化逻辑（详尽匹配，无通配符）。
    pub const fn is_synced(&self) -> bool {
        match self {
            Self::Client
            | Self::Project
            | Self::Task
            | Self::Tag
            | Self::TimeEntry
            | Self::TaskDependency
            | Self::ResourceCalendar
            | Self::MemberLeave
            | Self::FixedEvent
            | Self::Note
            | Self::NoteEntityRef
            | Self::AiProvider
            | Self::AiPendingAction
            | Self::Setting
            | Self::Habit
            | Self::HabitLog
            | Self::Reward
            | Self::GamificationProfile => true,
            Self::Organization
            | Self::Member
            | Self::Role
            | Self::NoteRevision
            | Self::NoteLink
            | Self::AiSession
            | Self::AiMessage => false,
        }
    }
}

/// 依赖类型（`task_dependencies.dep_type`，CPM 四型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepType {
    /// Finish-to-Start
    Fs,
    /// Start-to-Start
    Ss,
    /// Finish-to-Finish
    Ff,
    /// Start-to-Finish
    Sf,
}

impl DepType {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Fs => "FS",
            Self::Ss => "SS",
            Self::Ff => "FF",
            Self::Sf => "SF",
        }
    }
}

/// 冲突状态（`sync_conflicts.status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictStatus {
    Open,
    ResolvedLocal,
    ResolvedRemote,
    ResolvedMerged,
}

impl ConflictStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::ResolvedLocal => "resolved_local",
            Self::ResolvedRemote => "resolved_remote",
            Self::ResolvedMerged => "resolved_merged",
        }
    }
}

/// 笔记格式（`notes.format`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoteFormat {
    Markdown,
    Docxml,
    Folder,
}

impl NoteFormat {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Docxml => "docxml",
            Self::Folder => "folder",
        }
    }
}
