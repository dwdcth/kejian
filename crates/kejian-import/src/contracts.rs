//! 跨 crate 冻结契约（Wave 2 定稿，供 `kejian-server`/`kejian-ui`/`kejian-cli` 调用）。

use serde::{Deserialize, Serialize};
use kejian_core::Id;

/// 支持的 13 种导入格式（10 个 solidtime 导入器 + pagico3 / quiet.md / SiYuan）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportKind {
    Solidtime,
    TogglTimeEntries,
    TogglDataImporter,
    ClockifyTimeEntries,
    ClockifyProjects,
    HarvestProjects,
    HarvestTimeEntries,
    HarvestClients,
    GenericProjects,
    GenericTimeEntries,
    Pagico3,
    QuietMd,
    Siyuan,
}

/// 导入器元数据（供 WebUI / CPUI 下拉框展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ImportDescriptor {
    pub kind: ImportKind,
    pub key: &'static str,
    pub name: &'static str,
    pub input_mode: &'static str, // "file" | "dir" | "file_or_dir"
    pub description: &'static str,
}

impl ImportKind {
    pub const fn key(&self) -> &'static str {
        match self {
            Self::Solidtime => "solidtime",
            Self::TogglTimeEntries => "toggl_time_entries",
            Self::TogglDataImporter => "toggl_data_importer",
            Self::ClockifyTimeEntries => "clockify_time_entries",
            Self::ClockifyProjects => "clockify_projects",
            Self::HarvestProjects => "harvest_projects",
            Self::HarvestTimeEntries => "harvest_time_entries",
            Self::HarvestClients => "harvest_clients",
            Self::GenericProjects => "generic_projects",
            Self::GenericTimeEntries => "generic_time_entries",
            Self::Pagico3 => "pagico3",
            Self::QuietMd => "quiet_md",
            Self::Siyuan => "siyuan",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "solidtime" => Some(Self::Solidtime),
            "toggl_time_entries" => Some(Self::TogglTimeEntries),
            "toggl_data_importer" => Some(Self::TogglDataImporter),
            "clockify_time_entries" => Some(Self::ClockifyTimeEntries),
            "clockify_projects" => Some(Self::ClockifyProjects),
            "harvest_projects" => Some(Self::HarvestProjects),
            "harvest_time_entries" => Some(Self::HarvestTimeEntries),
            "harvest_clients" => Some(Self::HarvestClients),
            "generic_projects" => Some(Self::GenericProjects),
            "generic_time_entries" => Some(Self::GenericTimeEntries),
            "pagico3" => Some(Self::Pagico3),
            "quiet_md" | "quiet.md" | "quiet-md" => Some(Self::QuietMd),
            "siyuan" => Some(Self::Siyuan),
            _ => None,
        }
    }

    pub const fn all() -> &'static [ImportDescriptor] {
        &[
            ImportDescriptor { kind: Self::Siyuan, key: "siyuan", name: "思源笔记数据包", input_mode: "file_or_dir", description: "思源工作空间 / data 目录（含笔记本、多维数据库与本地图片）、.sy.zip 导出包或 av/*.json" },
            ImportDescriptor { kind: Self::Solidtime, key: "solidtime", name: "Solidtime 归档包 (ZIP)", input_mode: "file", description: "Solidtime 完整导出 ZIP（9 个实体 CSV + 元数据）" },
            ImportDescriptor { kind: Self::TogglTimeEntries, key: "toggl_time_entries", name: "Toggl 工时明细 (CSV)", input_mode: "file", description: "Toggl 工时明细 CSV" },
            ImportDescriptor { kind: Self::TogglDataImporter, key: "toggl_data_importer", name: "Toggl 完整数据 (ZIP)", input_mode: "file", description: "Toggl 完整导出 JSON ZIP（客户/项目/任务/标签/成员）" },
            ImportDescriptor { kind: Self::ClockifyTimeEntries, key: "clockify_time_entries", name: "Clockify 工时明细 (CSV)", input_mode: "file", description: "Clockify 工时明细 CSV（自动解析 12 小时制）" },
            ImportDescriptor { kind: Self::ClockifyProjects, key: "clockify_projects", name: "Clockify 项目列表 (CSV)", input_mode: "file", description: "Clockify 项目导出 CSV" },
            ImportDescriptor { kind: Self::HarvestProjects, key: "harvest_projects", name: "Harvest 项目列表 (CSV)", input_mode: "file", description: "Harvest 项目导出 CSV" },
            ImportDescriptor { kind: Self::HarvestTimeEntries, key: "harvest_time_entries", name: "Harvest 工时明细 (CSV)", input_mode: "file", description: "Harvest 工时明细 CSV" },
            ImportDescriptor { kind: Self::HarvestClients, key: "harvest_clients", name: "Harvest 客户列表 (CSV)", input_mode: "file", description: "Harvest 客户导出 CSV" },
            ImportDescriptor { kind: Self::GenericProjects, key: "generic_projects", name: "通用项目列表 (CSV)", input_mode: "file", description: "通用项目 CSV" },
            ImportDescriptor { kind: Self::GenericTimeEntries, key: "generic_time_entries", name: "通用工时明细 (CSV)", input_mode: "file", description: "通用工时 CSV" },
            ImportDescriptor { kind: Self::Pagico3, key: "pagico3", name: "Pagico3 数据库 (SQLite)", input_mode: "file", description: "Pagico3 v3 SQLite（只读打开，含项目/收件箱任务/工时/依赖）" },
            ImportDescriptor { kind: Self::QuietMd, key: "quiet_md", name: "Quiet.md 本地笔记库", input_mode: "dir", description: "Quiet.md 本地笔记目录库" },
        ]
    }
}

/// 导入执行参数。
#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub organization_id: Id,
    pub actor_user_id: Id,
    pub dry_run: bool,
    pub storage: Option<kejian_core::storage::Storage>,
}

impl ImportOptions {
    pub fn new(organization_id: Id, actor_user_id: Id, dry_run: bool) -> Self {
        Self {
            organization_id,
            actor_user_id,
            dry_run,
            storage: None,
        }
    }

    pub fn with_storage(mut self, storage: kejian_core::storage::Storage) -> Self {
        self.storage = Some(storage);
        self
    }
}

/// 统一导入报告（兼容 solidtime 字段与新增扩展字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSummary {
    pub kind: String,
    pub dry_run: bool,
    pub clients_created: i64,
    pub projects_created: i64,
    pub tasks_created: i64,
    pub time_entries_created: i64,
    pub tags_created: i64,
    pub users_created: i64,
    pub dependencies_created: i64,
    pub notes_created: i64,
    pub note_revisions_created: i64,
    #[serde(default)]
    pub images_imported: i64,
    #[serde(default)]
    pub attachments_imported: i64,
    pub skipped_existing: i64,
    pub warnings: Vec<String>,
}

impl ImportSummary {
    pub fn new(kind: ImportKind, dry_run: bool) -> Self {
        Self {
            kind: kind.key().to_string(),
            dry_run,
            ..Default::default()
        }
    }
}
