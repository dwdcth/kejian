//! SeaORM 实体（M1 填充；模块路径锚点保持 `kejian_core::entities` 不变）。
//!
//! 来源：`solidtime/rust/src/entities.rs` 全量迁入 + SPEC §4 扩展。
//! 约定：
//! - **同步列**（D2，org 内业务表统一）：`sync_seq`（i64，本地未推送为 0）、
//!   `sync_version`（i64，乐观并发版本）、`deleted_at`（墓碑软删）、
//!   `last_modified_by`、`last_device_id`；`updated_at` 沿用 solidtime 的
//!   `Option<NaiveDateTime>`（UTC 约定）。
//! - 基础设施表（users / oauth_* / password_reset_tokens / sessions / jobs /
//!   failed_jobs / audits / change_log / sync_* / sync_base_snapshots）不参与
//!   组织内增量同步，**不带**同步列（`change_log` 本身就是同步日志）。
//! - `"end"`/`"type"` 等 SQL 保留字列加显式 `column_name`。
//! - Laravel `timestamp` → `NaiveDateTime`（无 tz，UTC 约定）；SPEC §4 新增的
//!   排班/日程类时间列（`due_at`/`scheduled_*`/请假/固定日程起止）用
//!   `DateTimeUtc`（timestamptz，跨库一致）。
//! - `tasks.project_id` 可空：**收件箱语义**（`project_id IS NULL` 即收件箱，
//!   SPEC §4.2）。

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use uuid::Uuid;

// ===========================================================================
// solidtime 基础实体（全量迁入）
// ===========================================================================

pub mod users {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "users")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub name: String,
        pub email: String,
        pub pending_email: Option<String>,
        pub email_verified_at: Option<NaiveDateTime>,
        pub password: Option<String>,
        pub two_factor_secret: Option<String>,
        pub two_factor_recovery_codes: Option<String>,
        pub two_factor_confirmed_at: Option<NaiveDateTime>,
        pub remember_token: Option<String>,
        pub is_placeholder: bool,
        pub current_team_id: Option<Uuid>,
        pub profile_photo_path: Option<String>,
        pub timezone: String,
        pub week_start: String,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod password_reset_tokens {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "password_reset_tokens")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub email: String,
        pub token: String,
        pub created_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod oauth_clients {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "oauth_clients")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub owner_id: Option<Uuid>,
        pub owner_type: Option<String>,
        pub name: String,
        pub secret: Option<String>,
        pub provider: Option<String>,
        pub grant_types: String,
        pub redirect_uris: String,
        pub revoked: bool,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod oauth_access_tokens {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "oauth_access_tokens")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub token_hash: Option<String>,
        pub token_hint: Option<String>,
        pub user_id: Option<Uuid>,
        pub client_id: Uuid,
        pub name: Option<String>,
        pub scopes: Option<String>,
        pub revoked: bool,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub expires_at: Option<NaiveDateTime>,
        pub reminder_sent_at: Option<NaiveDateTime>,
        pub expired_info_sent_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod oauth_auth_codes {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "oauth_auth_codes")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub user_id: Uuid,
        pub client_id: Uuid,
        pub scopes: Option<String>,
        pub revoked: bool,
        pub expires_at: Option<NaiveDateTime>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod oauth_refresh_tokens {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "oauth_refresh_tokens")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub access_token_id: String,
        pub revoked: bool,
        pub expires_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod organizations {
    use super::*;

    /// 组织 + solidtime 原字段 + SPEC §4.1 扩展（并行计时策略 / 工作日历默认）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "organizations")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub user_id: Uuid,
        pub name: String,
        pub personal_team: bool,
        pub billable_rate: Option<i32>,
        pub currency: String,
        pub employees_can_see_billable_rates: bool,
        pub employees_can_manage_tasks: bool,
        pub prevent_overlapping_time_entries: bool,
        pub breaks_enabled: bool,
        pub number_format: String,
        pub currency_format: String,
        pub date_format: String,
        pub interval_format: String,
        pub time_format: String,
        // —— SPEC §4.1 扩展（D9 并行计时策略 + 排班默认）——
        /// 是否允许时间块交叉（默认 `true`；与 solidtime 遗留列
        /// `prevent_overlapping_time_entries` 的合取见 `timer::TimerPolicy`）。
        pub allow_overlapping_entries: bool,
        /// 是否允许同一成员多并行计时器（默认 `true`；`false` = solidtime
        /// 严格互斥 `still-running` 守卫生效）。
        pub allow_multiple_running_timers: bool,
        /// 成员默认日容量（分钟），默认 480。
        pub default_daily_capacity_minutes: i32,
        /// 工作日班次开始（"HH:MM"），默认 "09:00"。
        pub workday_start: String,
        /// 工作日班次结束（"HH:MM"），默认 "18:00"。
        pub workday_end: String,
        /// 工作日位掩码：bit0=周一 … bit6=周日；默认 Mon–Fri = 0b0011111 = 31。
        pub workdays_mask: i32,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        /// 周一是否为工作日（bit0）。
        pub fn workday_enabled(&self, weekday_from_monday: u32) -> bool {
            (self.workdays_mask >> (weekday_from_monday % 7)) & 1 == 1
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod members {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "members")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub user_id: Uuid,
        pub role: Option<String>,
        pub billable_rate: Option<i32>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        pub fn role_enum(&self) -> Option<crate::db_enums::Role> {
            self.role.as_deref().and_then(crate::db_enums::Role::from_value)
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::organizations::Entity",
            from = "Column::OrganizationId",
            to = "super::organizations::Column::Id"
        )]
        Organization,
        #[sea_orm(
            belongs_to = "super::users::Entity",
            from = "Column::UserId",
            to = "super::users::Column::Id"
        )]
        User,
    }

    impl Related<super::organizations::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Organization.def()
        }
    }

    impl Related<super::users::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::User.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod clients {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "clients")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub name: String,
        pub organization_id: Uuid,
        pub archived_at: Option<NaiveDateTime>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        /// Accessor isArchived: archived ⟺ archived_at is set.
        pub fn is_archived(&self) -> bool {
            self.archived_at.is_some()
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod tags {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "tags")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub name: String,
        pub organization_id: Uuid,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod projects {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "projects")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub name: String,
        pub color: String,
        pub billable_rate: Option<i32>,
        pub is_public: bool,
        pub client_id: Option<Uuid>,
        pub organization_id: Uuid,
        pub is_billable: bool,
        pub estimated_time: Option<i64>,
        pub spent_time: i64,
        pub archived_at: Option<NaiveDateTime>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod tasks {
    use super::*;

    /// 任务 = solidtime 原字段 + SPEC §4.2 扩展（pagico3/排班融合字段）。
    ///
    /// `project_id IS NULL` = **收件箱**。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "tasks")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub name: String,
        /// 可空 = 收件箱（SPEC §4.2；对 solidtime 的唯一非兼容扩展，
        /// kejian 全新建库无存量迁移负担）。
        pub project_id: Option<Uuid>,
        pub organization_id: Uuid,
        pub done_at: Option<NaiveDateTime>,
        pub estimated_time: Option<i64>,
        pub spent_time: i64,
        // —— SPEC §4.2 扩展 ——
        /// `todo|doing|done|dropped`（`enums::TaskStatus`）。
        pub status: String,
        /// 硬截止。
        pub due_at: Option<DateTimeUtc>,
        /// 计划块起止（排班器写入；手动拖拽后 `schedule_pinned` 保护）。
        pub scheduled_start: Option<DateTimeUtc>,
        pub scheduled_end: Option<DateTimeUtc>,
        pub schedule_pinned: bool,
        pub estimate_minutes: Option<i32>,
        /// 剩余估时（可基于关联 `time_entries` 自动扣减）。
        pub remaining_minutes: Option<i32>,
        /// 求解器竞争消解用优先级（大者优先，默认 0）。
        pub priority: i32,
        /// 负责成员（members.id），支持多成员排班。
        pub assignee_id: Option<Uuid>,
        /// 父任务（子任务层级）。
        pub parent_id: Option<Uuid>,
        /// 拖拽排序键（分数字符串）。
        pub order_key: Option<String>,
        /// 重复规则（M0006：`daily|weekdays|weekly:1,3,5|monthly:15|interval:3d|after_done:7d`）。
        pub recurrence_rule: Option<String>,
        /// 任务难度（M0006：`trivial|easy|normal|hard`）。
        pub difficulty: String,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        pub fn status_enum(&self) -> crate::enums::TaskStatus {
            crate::enums::TaskStatus::parse(&self.status)
                .unwrap_or(crate::enums::TaskStatus::Todo)
        }

        /// 收件箱判定。
        pub fn is_inbox(&self) -> bool {
            self.project_id.is_none()
        }
    }

    impl ActiveModel {
        /// 任务状态转移（`enums::TaskStatus` ↔ 列字符串）。`done` 落位时同步
        /// 打 `done_at`，离开 `done` 清空（solidtime done_at 语义）。
        pub fn set_status(&mut self, status: crate::enums::TaskStatus) {
            use sea_orm::Set;
            self.status = Set(status.as_str().to_string());
            let now = chrono::Utc::now().naive_utc();
            self.done_at = Set(matches!(status, crate::enums::TaskStatus::Done).then_some(now));
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod project_members {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "project_members")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub billable_rate: Option<i32>,
        pub project_id: Uuid,
        pub user_id: Uuid,
        pub member_id: Uuid,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod organization_invitations {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "organization_invitations")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub email: String,
        pub role: Option<String>,
        pub organization_id: Uuid,
        pub accepted_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub created_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod time_entries {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "time_entries")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub description: String,
        pub start: NaiveDateTime,
        #[sea_orm(column_name = "end", enum_name = "End")]
        pub end_: Option<NaiveDateTime>,
        pub billable_rate: Option<i32>,
        pub billable: bool,
        #[sea_orm(column_name = "type", enum_name = "Type")]
        pub type_: String,
        #[sea_orm(column_type = "Json")]
        pub tags: Json,
        pub user_id: Uuid,
        pub member_id: Uuid,
        pub is_imported: bool,
        pub still_active_email_sent_at: Option<NaiveDateTime>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub organization_id: Uuid,
        pub project_id: Option<Uuid>,
        pub client_id: Option<Uuid>,
        pub task_id: Option<Uuid>,
        pub color: Option<String>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        pub fn tags_uuids(&self) -> Vec<Uuid> {
            serde_json::from_value(self.tags.clone()).unwrap_or_default()
        }

        pub fn type_enum(&self) -> crate::db_enums::TimeEntryType {
            crate::db_enums::TimeEntryType::from_value(&self.type_)
                .unwrap_or(crate::db_enums::TimeEntryType::Work)
        }

        /// PHP getDuration(): null while the timer is still running.
        pub fn get_duration_seconds(&self) -> Option<i64> {
            self.end_.map(|end| (end - self.start).num_seconds())
        }

        /// 时间轴 lane 归并用的区间（运行中条目以 `now` 截断）。
        pub fn interval_at(&self, now: NaiveDateTime) -> (NaiveDateTime, NaiveDateTime) {
            let end = self.end_.unwrap_or(now);
            if end < self.start {
                (end, self.start)
            } else {
                (self.start, end)
            }
        }
    }

    impl ActiveModel {
        /// `static::saving` hook from TimeEntry::booted(): break entries may
        /// never be billable, have tags or belong to a project/task.
        pub fn apply_saving_rules(&mut self) {
            if let sea_orm::ActiveValue::Set(ref t) = self.type_
                && t == crate::db_enums::TimeEntryType::Break.value()
            {
                self.billable = sea_orm::ActiveValue::Set(false);
                self.billable_rate = sea_orm::ActiveValue::Set(None);
                self.project_id = sea_orm::ActiveValue::Set(None);
                self.task_id = sea_orm::ActiveValue::Set(None);
                self.client_id = sea_orm::ActiveValue::Set(None);
                self.tags = sea_orm::ActiveValue::Set(Json::Array(vec![]));
            }
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod reports {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "reports")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub name: String,
        pub description: Option<String>,
        pub organization_id: Uuid,
        pub is_public: bool,
        pub public_until: Option<NaiveDateTime>,
        pub share_secret: Option<String>,
        #[sea_orm(column_type = "Json")]
        pub properties: Json,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        /// PHP getShareableLink(): only when public.
        pub fn shareable_link(&self, shared_report_url: &str) -> Option<String> {
            if self.is_public {
                self.share_secret
                    .as_ref()
                    .map(|secret| format!("{}#{}", shared_report_url, secret))
            } else {
                None
            }
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod audits {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "audits")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub user_type: Option<String>,
        pub user_id: Option<String>,
        pub event: String,
        pub auditable_type: String,
        pub auditable_id: String,
        pub old_values: Option<Json>,
        pub new_values: Option<Json>,
        pub url: Option<String>,
        pub ip_address: Option<String>,
        pub user_agent: Option<String>,
        pub tags: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod sessions {
    use super::*;

    /// Laravel 风格 web 会话表（M0002 语义保留；`kejian-server` 可选用，
    /// 桌面端不消费）。infra 表，无同步列。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "sessions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub user_id: Option<Uuid>,
        pub ip_address: Option<String>,
        pub user_agent: Option<String>,
        pub payload: String,
        pub last_activity: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

// ===========================================================================
// SPEC §4 新表：依赖 / 日历 / 请假 / 固定日程 / 笔记 / 同步 / AI / 设置
// ===========================================================================

pub mod task_dependencies {
    use super::*;

    /// 任务/项目依赖 DAG 边（SPEC §4.3）。写入前必须过 `dag::ensure_acyclic`
    /// 环检测；节点类型 `task`|`project`，依赖四型 `FS|SS|FF|SF`。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "task_dependencies")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        /// `"task" | "project"`。
        pub predecessor_type: String,
        pub predecessor_id: Uuid,
        /// `"task" | "project"`。
        pub successor_type: String,
        pub successor_id: Uuid,
        /// `"FS" | "SS" | "FF" | "SF"`（`enums::DepType`）。
        pub dep_type: String,
        /// 滞后分钟数（可为负）。
        pub lag_minutes: i32,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        pub fn dep_type_enum(&self) -> crate::enums::DepType {
            match self.dep_type.as_str() {
                "SS" => crate::enums::DepType::Ss,
                "FF" => crate::enums::DepType::Ff,
                "SF" => crate::enums::DepType::Sf,
                _ => crate::enums::DepType::Fs,
            }
        }

        /// DAG 节点引用（predecessor / successor 侧）。
        pub fn predecessor_node(&self) -> crate::dag::NodeRef {
            crate::dag::NodeRef::new(&self.predecessor_type, self.predecessor_id)
        }

        pub fn successor_node(&self) -> crate::dag::NodeRef {
            crate::dag::NodeRef::new(&self.successor_type, self.successor_id)
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod resource_calendars {
    use super::*;

    /// 成员（或组织默认）资源日历：工作日掩码 + 班次 + 容量百分比
    /// （SPEC §4.4；喂给 utf8proj 与 Slot Packer）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "resource_calendars")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        /// `None` = 组织默认日历；成员专属日历覆盖默认。
        pub member_id: Option<Uuid>,
        pub name: String,
        pub timezone: String,
        /// bit0=周一 … bit6=周日（默认 31 = Mon–Fri）。
        pub workdays_mask: i32,
        /// "HH:MM"。
        pub shift_start: String,
        /// "HH:MM"。
        pub shift_end: String,
        /// 可用容量百分比（1..=100，默认 100）。
        pub capacity_percent: i32,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod member_leaves {
    use super::*;

    /// 成员请假区间（SPEC §4.4）：排班器与装箱器避让。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "member_leaves")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub member_id: Uuid,
        pub start: DateTimeUtc,
        pub end: DateTimeUtc,
        pub reason: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod fixed_events {
    use super::*;

    /// 固定日程/会议块（SPEC §4.5）：阻塞时间轴空闲槽位。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "fixed_events")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        /// `None` = 全组织事件；否则仅该成员时间轴被阻塞。
        pub member_id: Option<Uuid>,
        pub title: String,
        pub start: DateTimeUtc,
        pub end: DateTimeUtc,
        /// 类别（会议/外出/专注…，自由字符串）。
        pub category: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod notes {
    use super::*;

    /// 笔记主存（SPEC §4.6 / D4 / D13）。与任务/工时共用同步与 RBAC。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "notes")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub author_id: Uuid,
        /// `private | org`（`enums::NoteVisibility`）。
        pub visibility: String,
        pub title: String,
        pub slug: Option<String>,
        /// `markdown | docxml | folder`（`enums::NoteFormat`）。
        pub format: String,
        #[sea_orm(column_type = "Text")]
        pub body: String,
        /// 全文/拼音检索用纯文本（正文剥离 Markdown 标记）。
        #[sea_orm(column_type = "Text")]
        pub body_plain: String,
        pub project_id: Option<Uuid>,
        pub task_id: Option<Uuid>,
        pub time_entry_id: Option<Uuid>,
        pub parent_note_id: Option<Uuid>,
        pub pinned: bool,
        pub archived: bool,
        #[sea_orm(column_type = "Json")]
        pub tags: Json,
        /// D13：保存时是否自动提取 `- [ ]` / `- @time` 行（默认 `true`）。
        pub auto_extract_tasks: bool,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        pub fn visibility_enum(&self) -> crate::enums::NoteVisibility {
            match self.visibility.as_str() {
                "org" => crate::enums::NoteVisibility::Org,
                _ => crate::enums::NoteVisibility::Private,
            }
        }

        pub fn format_enum(&self) -> crate::enums::NoteFormat {
            match self.format.as_str() {
                "docxml" => crate::enums::NoteFormat::Docxml,
                "folder" => crate::enums::NoteFormat::Folder,
                _ => crate::enums::NoteFormat::Markdown,
            }
        }

        pub fn tags_list(&self) -> Vec<String> {
            serde_json::from_value(self.tags.clone()).unwrap_or_default()
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod note_revisions {
    use super::*;

    /// 笔记历史版本（SPEC §4.6）：只追加，供历史预览与恢复。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "note_revisions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub note_id: Uuid,
        pub organization_id: Uuid,
        pub author_id: Uuid,
        #[sea_orm(column_type = "Text")]
        pub body: String,
        pub summary: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod note_links {
    use super::*;

    /// `[[双向链接]]` 索引（SPEC §4.6）：由链接解析器刷新，供反向链接面板。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "note_links")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub source_note_id: Uuid,
        /// 目标笔记已解析（存在）时非空。
        pub target_note_id: Option<Uuid>,
        /// 链接原文标题（目标不存在时仍保留，悬空链接）。
        pub target_title: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod note_entity_refs {
    use super::*;

    /// D13：笔记行 ↔ 实体的幂等关联。`anchor_id`（`^t_<8hex>` / `^e_<8hex>`）
    /// **组织内唯一**；删行仅软删解绑，不物理删历史任务/工时。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "note_entity_refs")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub note_id: Uuid,
        /// `^t_<8hex>`（任务）或 `^e_<8hex>`（工时）。
        pub anchor_id: String,
        /// `task | time_entry`。
        pub entity_type: String,
        pub entity_id: Uuid,
        /// 行内容指纹（快速判断行文本是否变化）。
        pub line_hash: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub deleted_at: Option<NaiveDateTime>,
        pub sync_seq: i64,
    }

    impl Model {
        pub fn anchor(&self) -> crate::contracts::AnchorId {
            crate::contracts::AnchorId(self.anchor_id.clone())
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod change_log {
    use super::*;

    /// 变更日志（SPEC §4.7）：服务端与本地共用；`seq` 单调递增，
    /// push/pull 按 `(organization_id, seq)` 增量传输。本表即同步日志，
    /// 不带同步列。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "change_log")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = true)]
        pub seq: i64,
        pub organization_id: Uuid,
        /// `enums::EntityType::as_str()`。
        pub entity_type: String,
        pub entity_id: Uuid,
        /// `upsert | delete`（`contracts::SyncOp`）。
        pub op: String,
        /// 应用后实体的 `sync_version`。
        pub version: i64,
        pub changed_at: DateTimeUtc,
        pub device_id: String,
        pub actor_user_id: Option<Uuid>,
        /// 实体全量 JSON（墓碑删除也是 JSON 对象 `{"deleted": true}`，非 SQL NULL
        /// ——与 kejian-sync 内核语义一致）。
        #[sea_orm(column_type = "Json")]
        pub payload_json: Json,
    }

    impl Model {
        pub fn record(&self) -> crate::contracts::ChangeRecord {
            crate::contracts::ChangeRecord {
                seq: self.seq,
                organization_id: self.organization_id,
                entity_type: self.entity_type.clone(),
                entity_id: self.entity_id,
                op: match self.op.as_str() {
                    "delete" => crate::contracts::SyncOp::Delete,
                    _ => crate::contracts::SyncOp::Upsert,
                },
                version: self.version,
                changed_at: self.changed_at,
                device_id: self.device_id.clone(),
                actor_user_id: self.actor_user_id,
                payload_json: self.payload_json.clone(),
            }
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod sync_state {
    use super::*;

    /// 同步游标（SPEC §4.8）：每组织一行（本地视角——本库对每个绑定的
    /// 远端组织记录 pull/push 游标；主键即 `organization_id`）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "sync_state")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub organization_id: Uuid,
        pub remote_url: Option<String>,
        pub last_pulled_seq: i64,
        pub last_pushed_seq: i64,
        #[sea_orm(column_type = "Text")]
        pub device_id: String,
        pub last_sync_at: Option<DateTimeUtc>,
        pub last_error: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod sync_conflicts {
    use super::*;

    /// 冲突三方快照（SPEC §4.8 / D2）：base/local/remote + 同字段双边修改
    /// 清单；裁决状态机 `open → resolved_local|resolved_remote|resolved_merged`。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "sync_conflicts")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub entity_type: String,
        pub entity_id: Uuid,
        #[sea_orm(column_type = "Json", nullable)]
        pub base_json: Option<Json>,
        #[sea_orm(column_type = "Json")]
        pub local_json: Json,
        #[sea_orm(column_type = "Json")]
        pub remote_json: Json,
        #[sea_orm(column_type = "Json")]
        pub conflict_fields_json: Json,
        /// `open | resolved_local | resolved_remote | resolved_merged`
        /// （`enums::ConflictStatus`）。
        pub status: String,
        pub resolved_by: Option<Uuid>,
        pub resolved_at: Option<DateTimeUtc>,
        /// 冲突记录创建时刻（SPEC §4.8；kejian-sync 的 SQLITE_DDL 为
        /// NOT NULL，实体用 Option 让两套 DDL 都能落）。
        pub created_at: Option<NaiveDateTime>,
    }

    impl Model {
        pub fn status_enum(&self) -> crate::enums::ConflictStatus {
            match self.status.as_str() {
                "resolved_local" => crate::enums::ConflictStatus::ResolvedLocal,
                "resolved_remote" => crate::enums::ConflictStatus::ResolvedRemote,
                "resolved_merged" => crate::enums::ConflictStatus::ResolvedMerged,
                _ => crate::enums::ConflictStatus::Open,
            }
        }

        pub fn conflict_fields(&self) -> Vec<String> {
            serde_json::from_value(self.conflict_fields_json.clone()).unwrap_or_default()
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod sync_base_snapshots {
    use super::*;

    /// 最近一次与服务端达成一致的实体快照（SPEC §4.8）：字段级 3-way
    /// 合并的 base 输入。复合主键 `(organization_id, entity_id)`；
    /// `entity_type` 与实际不符由 `kejian_sync::engine::load_server_state`
    /// 防御性校验。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "sync_base_snapshots")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub organization_id: Uuid,
        #[sea_orm(primary_key, auto_increment = false)]
        pub entity_id: Uuid,
        #[sea_orm(column_type = "Text")]
        pub entity_type: String,
        #[sea_orm(column_type = "Json")]
        pub payload_json: Json,
        pub sync_version: i64,
        pub captured_at: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod ai_providers {
    use super::*;

    /// OpenAI-compatible 提供商配置（SPEC §4.9）。API key 加密存储、
    /// 回显只给 hint，不回传明文。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "ai_providers")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        /// `None` = 个人本地配置（不入组织同步）。
        pub organization_id: Option<Uuid>,
        pub name: String,
        pub base_url: String,
        pub model: String,
        /// 加密后的 API key（本地密钥包裹）。
        pub api_key_encrypted: Option<String>,
        /// 脱敏回显（如 `sk-…ab12`）。
        pub api_key_hint: Option<String>,
        pub enabled: bool,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod ai_sessions {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "ai_sessions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub user_id: Uuid,
        pub title: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod ai_messages {
    use super::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "ai_messages")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub session_id: Uuid,
        /// `user | assistant | tool | system`。
        pub role: String,
        #[sea_orm(column_type = "Text")]
        pub content: String,
        /// tool-call 原始 JSON（assistant 发起 / tool 结果）。
        #[sea_orm(column_type = "Json", nullable)]
        pub tool_calls_json: Option<Json>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod ai_pending_actions {
    use super::*;

    /// 待人工确认的写操作预览卡片（SPEC §4.9 / D8）。
    /// `status: pending | applied | rejected | expired`。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "ai_pending_actions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub session_id: Uuid,
        pub tool_name: String,
        #[sea_orm(column_type = "Json")]
        pub args_json: Json,
        /// 人类可读变更预览 diff。
        #[sea_orm(column_type = "Json")]
        pub preview_diff_json: Json,
        /// `pending | applied | rejected | expired`。
        pub status: String,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列 ——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    impl Model {
        pub fn pending_action(&self) -> crate::contracts::PendingAction {
            crate::contracts::PendingAction {
                id: self.id,
                organization_id: self.organization_id,
                session_id: self.session_id,
                tool_name: self.tool_name.clone(),
                args_json: self.args_json.clone(),
                preview_json: self.preview_diff_json.clone(),
                status: self.status.clone(),
            }
        }
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod settings {
    use super::*;

    /// 两层设置（SPEC §4.10）：`local`（不同步：主题/窗口/热键/同步 URL/Token/
    /// 端口）与 `synced`（随组织同步：默认容量/工作时段/快速语法开关/AI 免确认
    /// 策略默认值）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "settings")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub key: String,
        /// `local | synced`。
        pub scope: String,
        pub organization_id: Option<Uuid>,
        #[sea_orm(column_type = "Json")]
        pub value_json: Json,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        // —— 同步列（scope=local 的行永不被推送）——
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod habits {
    use super::*;

    /// 功课/习惯（M0006，国风 Habitica 化）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "habits")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub user_id: Uuid,
        pub project_id: Option<Uuid>,
        pub title: String,
        /// `positive | negative | both`。
        pub kind: String,
        /// `daily | weekdays | weekly:1,3,5 | monthly:1 | interval:2d | free`。
        pub cadence_rule: String,
        /// `trivial | easy | normal | hard`。
        pub difficulty: String,
        pub target_time: Option<String>,
        pub color: Option<String>,
        pub streak: i32,
        pub best_streak: i32,
        pub positive_count: i32,
        pub negative_count: i32,
        pub archived: bool,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod habit_logs {
    use super::*;

    /// 功课每日打卡流水（M0006）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "habit_logs")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub habit_id: Uuid,
        pub user_id: Uuid,
        /// `"YYYY-MM-DD"` 本地自然日。
        pub log_date: String,
        /// `pos | neg | skip`。
        pub direction: String,
        pub delta_xp: i32,
        pub delta_hp: i32,
        pub delta_coins: i32,
        pub note: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod rewards {
    use super::*;

    /// 雅赏阁自定义奖励（M0006）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rewards")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub user_id: Uuid,
        pub title: String,
        pub description: Option<String>,
        pub cost_coins: i32,
        pub redeemed_count: i32,
        pub color: Option<String>,
        pub archived: bool,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod gamification_profiles {
    use super::*;

    /// 用户级国风修为档案（M0006，按 `(organization_id, user_id)` 唯一）。
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "gamification_profiles")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: Uuid,
        pub organization_id: Uuid,
        pub user_id: Uuid,
        pub enabled: bool,
        pub forgiving_mode: bool,
        pub level: i32,
        pub xp: i32,
        pub hp: i32,
        pub max_hp: i32,
        pub coins: i32,
        pub total_focus_xp_minutes: i32,
        pub streak_freeze_count: i32,
        pub last_settled_date: Option<String>,
        pub created_at: Option<NaiveDateTime>,
        pub updated_at: Option<NaiveDateTime>,
        pub sync_seq: i64,
        pub sync_version: i64,
        pub deleted_at: Option<NaiveDateTime>,
        pub last_modified_by: Option<Uuid>,
        pub last_device_id: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
