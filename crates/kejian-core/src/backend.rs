//! [`KejianBackend`] 统一门面（范式参考 `rumi-ocr/core/src/backend.rs`）。
//!
//! 持有 `DatabaseConnection`，向 `kejian-server`（HTTP 薄适配）、`kejian-ui`
//!（桌面）、`kejian-ai`（工具执行）、`kejian-cli` 暴露**领域服务方法**：组织/
//! 成员/项目/任务/工时/标签/报表 + 并行计时策略 + 依赖 DAG + 双口径聚合 +
//! change_log 写入。本 crate 不依赖 axum——HTTP 语义在 server crate 装配。

use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseBackend, DatabaseConnection, Set, Statement, TransactionTrait};
use sea_orm_migration::MigratorTrait;
use uuid::Uuid;

use crate::aggregation::{AggregatedEntry, DualAggregatedEntry};
use crate::db_enums::WeekdayEnum;
use crate::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use crate::entities::{organizations, task_dependencies, tasks, time_entries, users};
use crate::error::{KejianError, KejianResult};
use crate::repository::{Repositories, recalc_spent_time_on};
use crate::requests::TimeEntryFilter;
use crate::timer::{TimerPolicy, assign_lanes};

/// SQLite 前缀序号查询红线（AGENTS.md §5，pagico3 事故）：
/// `LIKE 'A-%'` 中 `-` 是字面字符，前缀序号匹配必须用
/// `GLOB prefix || '[0-9]*'`。调用方：
/// ```text
/// Statement::from_string(Sqlite, format!(
///     "SELECT * FROM t WHERE k GLOB '{}'", sqlite_glob_prefix("A-")
/// ))
/// ```
pub fn sqlite_glob_prefix(prefix: &str) -> String {
    // prefix 由调用方保证不含 GLOB 元字符（* ? [ ]）。
    format!("{prefix}[0-9]*")
}

pub struct KejianBackend {
    db: DatabaseConnection,
    device_id: String,
}

impl KejianBackend {
    pub fn new(db: DatabaseConnection, device_id: &str) -> Self {
        KejianBackend {
            db,
            device_id: device_id.to_string(),
        }
    }

    /// 连接 + 迁移到最新（本地 SQLite / PostgreSQL 同一路径）。
    ///
    /// 对文件型 SQLite 通过 `map_sqlx_sqlite_opts` 为连接池内的**每条连接**启用：
    /// `journal_mode = WAL`、`synchronous = FULL`、`busy_timeout = 5000ms`；
    /// 对内存型 SQLite 仅启用 `busy_timeout = 5000ms`。
    pub async fn connect(database_url: &str, device_id: &str) -> KejianResult<Self> {
        let mut opts = sea_orm::ConnectOptions::new(database_url.to_string());
        opts.max_connections(5).sqlx_logging(false);
        let is_sqlite = database_url.starts_with("sqlite:");
        let is_memory = is_sqlite
            && (database_url == "sqlite::memory:"
                || database_url.starts_with("sqlite::memory:?")
                || database_url.contains("mode=memory"));
        if is_sqlite {
            opts.map_sqlx_sqlite_opts(move |mut s| {
                s = s.busy_timeout(std::time::Duration::from_millis(5000));
                if !is_memory {
                    s = s
                        .journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Wal)
                        .synchronous(sea_orm::sqlx::sqlite::SqliteSynchronous::Full);
                }
                s
            });
        }
        let db = sea_orm::Database::connect(opts).await?;
        crate::migration::Migrator::up(&db, None).await?;
        Ok(KejianBackend::new(db, device_id))
    }

    /// 内存库（测试用）。
    pub async fn connect_memory() -> KejianResult<Self> {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        opts.map_sqlx_sqlite_opts(|s| s.busy_timeout(std::time::Duration::from_millis(5000)));
        let db = sea_orm::Database::connect(opts).await?;
        crate::migration::Migrator::up(&db, None).await?;
        Ok(KejianBackend::new(
            db,
            &format!("device-{}", Uuid::new_v4().simple()),
        ))
    }

    /// 执行按日滚动 SQLite 热备份（基于 `VACUUM INTO` + 原子重命名），保留最近 `keep_days` 天。
    pub async fn backup_daily_sqlite(
        &self,
        db_path: &Path,
        keep_days: usize,
    ) -> KejianResult<Option<PathBuf>> {
        backup_daily_sqlite(&self.db, db_path, keep_days).await
    }

    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// 仓储门面（只读借用）。
    pub fn repos(&self) -> Repositories<'_> {
        Repositories { db: &self.db }
    }

    // ——— 并行计时策略（D9）———

    pub async fn timer_policy(&self, organization_id: Uuid) -> KejianResult<TimerPolicy> {
        let org = self.repos().find_organization(organization_id).await?;
        Ok(TimerPolicy::from_org(&org))
    }

    /// 启动计时器（`end = NULL`）。严格互斥组织保留 solidtime
    /// `still-running`/重叠守卫；并行组织放行（时间轴分 lane 展示）。
    #[allow(clippy::too_many_arguments)]
    pub async fn start_timer(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        member_id: Uuid,
        project_id: Option<Uuid>,
        task_id: Option<Uuid>,
        description: &str,
        start: DateTime<Utc>,
        tags: Vec<Uuid>,
    ) -> KejianResult<time_entries::Model> {
        self.create_time_entry(
            organization_id,
            user_id,
            member_id,
            project_id,
            task_id,
            description,
            true,
            tags,
            start,
            None,
        )
        .await
    }

    /// 停表：给运行中条目落 `end`。已停的条目报错（禁止隐式重启语义）。
    pub async fn stop_timer(
        &self,
        organization_id: Uuid,
        entry_id: Uuid,
        end: Option<DateTime<Utc>>,
    ) -> KejianResult<time_entries::Model> {
        let entry = self
            .repos()
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
        if entry.end_.is_some() {
            return Err(KejianError::PolicyDenied(
                "time_entry_can_not_be_restarted".into(),
            ));
        }
        let end = end.unwrap_or_else(Utc::now);
        if end.naive_utc() < entry.start {
            return Err(KejianError::BadRequest("end must be after start".into()));
        }
        let next_ver = entry.sync_version + 1;
        let mut active: time_entries::ActiveModel = entry.into();
        active = active.reset_all();
        active.end_ = Set(Some(end.naive_utc()));
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        let txn = self.db.begin().await?;
        let updated = active.update(&txn).await?;
        recalc_spent_time_on(&txn, updated.project_id, updated.task_id).await?;
        txn.commit().await?;
        Ok(updated)
    }

    /// 成员的运行中计时器（并行模式可多个）+ 时间轴 lane 归并。
    pub async fn running_timers_with_lanes(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
    ) -> KejianResult<(Vec<time_entries::Model>, std::collections::BTreeMap<Uuid, usize>)> {
        let running = self
            .repos()
            .running_entries_of_member(organization_id, member_id)
            .await?;
        let now = Utc::now().naive_utc();
        let intervals: Vec<(Uuid, NaiveDateTime, NaiveDateTime)> = running
            .iter()
            .map(|e| {
                let (s, en) = e.interval_at(now);
                (e.id, s, en)
            })
            .collect();
        let lanes = assign_lanes(&intervals);
        Ok((running, lanes))
    }

    /// 新建工时条目（solidtime TimeEntryController::store 守卫链的领域化）：
    /// 成员/项目/任务/标签归属校验 → still-running/重叠守卫（按组织策略）→
    /// 费率级联 → break 规则 → 落库 → spent_time 重算 → change_log。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_time_entry(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        member_id: Uuid,
        project_id: Option<Uuid>,
        task_id: Option<Uuid>,
        description: &str,
        billable: bool,
        tags: Vec<Uuid>,
        start: DateTime<Utc>,
        end: Option<DateTime<Utc>>,
    ) -> KejianResult<time_entries::Model> {
        self.create_time_entry_with_color(
            organization_id,
            user_id,
            member_id,
            project_id,
            task_id,
            description,
            billable,
            tags,
            start,
            end,
            None,
        )
        .await
    }

    /// 新建工时条目（支持原子写入可空 `color`，格式规范化为 `#RRGGBB`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_time_entry_with_color(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        member_id: Uuid,
        project_id: Option<Uuid>,
        task_id: Option<Uuid>,
        description: &str,
        billable: bool,
        tags: Vec<Uuid>,
        start: DateTime<Utc>,
        end: Option<DateTime<Utc>>,
        color: Option<&str>,
    ) -> KejianResult<time_entries::Model> {
        let repos = self.repos();

        let normalized_color = match color.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(
                crate::timeline_colors::normalize_hex_color(raw).ok_or_else(|| {
                    KejianError::BadRequest("invalid color format, expected #RRGGBB".into())
                })?,
            ),
            None => None,
        };

        if let Some(end) = end
            && end < start
        {
            return Err(KejianError::BadRequest("end must be after start".into()));
        }

        // 归属校验。
        repos
            .find_member_in_org(member_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::BadRequest("member not found in organization".into()))?;
        if let Some(project_id) = project_id
            && !repos.project_exists(project_id, organization_id, None).await?
        {
            return Err(KejianError::BadRequest("project not found in organization".into()));
        }
        if let Some(task_id) = task_id {
            let task = repos
                .task_find_in_org(task_id, organization_id)
                .await?
                .ok_or_else(|| KejianError::BadRequest("task not found in organization".into()))?;
            if let Some(project_id) = project_id
                && task.project_id != Some(project_id)
            {
                return Err(KejianError::BadRequest(
                    "task does not belong to the given project".into(),
                ));
            }
        }
        if !repos.tags_exist_in_org(&tags, organization_id).await? {
            return Err(KejianError::BadRequest("tags not found in organization".into()));
        }

        // 计时策略守卫（严格互斥组织 = solidtime 语义：still-running 只对
        // 无 end 的新条目生效；重叠守卫按组织开关）。
        let policy = self.timer_policy(organization_id).await?;
        let has_running = if end.is_none() {
            repos.member_has_running_entry(member_id).await?
        } else {
            false
        };
        let overlap = repos
            .overlap_exists(organization_id, member_id, start, end, None)
            .await?;
        policy.check_start(has_running, overlap)?;

        let rate = if billable {
            repos
                .billable_rate_cascade(organization_id, member_id, project_id)
                .await?
        } else {
            None
        };
        let client_id = match project_id {
            Some(pid) => repos.project_client_id(pid).await?,
            None => None,
        };

        let now = Utc::now().naive_utc();
        let mut active = time_entries::ActiveModel {
            id: Set(Uuid::new_v4()),
            description: Set(description.to_string()),
            start: Set(start.naive_utc()),
            end_: Set(end.map(|e| e.naive_utc())),
            billable_rate: Set(rate),
            billable: Set(billable),
            type_: Set("work".into()),
            tags: Set(serde_json::to_value(tags).unwrap_or_default()),
            user_id: Set(user_id),
            member_id: Set(member_id),
            is_imported: Set(false),
            organization_id: Set(organization_id),
            project_id: Set(project_id),
            client_id: Set(client_id),
            task_id: Set(task_id),
            color: Set(normalized_color),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            ..Default::default()
        };
        active.apply_saving_rules();
        let txn = self.db.begin().await?;
        let entry = active.insert(&txn).await?;
        recalc_spent_time_on(&txn, entry.project_id, entry.task_id).await?;
        txn.commit().await?;
        Ok(entry)
    }

    /// 更新工时条目（solidtime PUT 守卫链）：`end` 显式置 null =
    /// `time_entry_can_not_be_restarted`；区间变更按策略查重叠（排除自身）。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_time_entry(
        &self,
        organization_id: Uuid,
        entry_id: Uuid,
        member_id: Option<Uuid>,
        project_id: Option<Option<Uuid>>,
        task_id: Option<Option<Uuid>>,
        start: Option<DateTime<Utc>>,
        end: Option<Option<DateTime<Utc>>>,
        billable: Option<bool>,
        type_: Option<String>,
        description: Option<String>,
        tags: Option<Vec<Uuid>>,
    ) -> KejianResult<time_entries::Model> {
        self.update_time_entry_with_color(
            organization_id,
            entry_id,
            member_id,
            project_id,
            task_id,
            start,
            end,
            billable,
            type_,
            description,
            tags,
            None,
        )
        .await
    }

    /// 更新工时条目（含单次原子更新可空 `color`：`None` 不修改，`Some(None)` 或空串清零为 `NULL`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_time_entry_with_color(
        &self,
        organization_id: Uuid,
        entry_id: Uuid,
        member_id: Option<Uuid>,
        project_id: Option<Option<Uuid>>,
        task_id: Option<Option<Uuid>>,
        start: Option<DateTime<Utc>>,
        end: Option<Option<DateTime<Utc>>>,
        billable: Option<bool>,
        type_: Option<String>,
        description: Option<String>,
        tags: Option<Vec<Uuid>>,
        color: Option<Option<&str>>,
    ) -> KejianResult<time_entries::Model> {
        let color_patch: Option<Option<String>> = match color {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Some(None)
                } else {
                    Some(Some(
                        crate::timeline_colors::normalize_hex_color(trimmed).ok_or_else(|| {
                            KejianError::BadRequest(
                                "invalid color format, expected #RRGGBB".into(),
                            )
                        })?,
                    ))
                }
            }
        };
        let repos = self.repos();
        let entry = repos
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("time entry".into()))?;

        // restart 守卫：完成条目不允许清空 end。
        if let Some(None) = end
            && entry.end_.is_some()
        {
            return Err(KejianError::PolicyDenied(
                "time_entry_can_not_be_restarted".into(),
            ));
        }

        let new_start = start.map(|s| s.naive_utc()).unwrap_or(entry.start);
        let new_end = match end {
            Some(Some(e)) => Some(e.naive_utc()),
            Some(None) => None,
            None => entry.end_,
        };
        if let Some(e) = new_end
            && e < new_start
        {
            return Err(KejianError::BadRequest("end must be after start".into()));
        }

        // type 变更合法性（solidtime：break 需组织开启 breaks_enabled）。
        let resulting_type = match type_.as_deref() {
            Some("break") => crate::db_enums::TimeEntryType::Break,
            Some("work") | None => crate::db_enums::TimeEntryType::Work,
            Some(_) => {
                return Err(KejianError::BadRequest("type is invalid".into()));
            }
        };
        if resulting_type == crate::db_enums::TimeEntryType::Break
            && entry.type_enum() != crate::db_enums::TimeEntryType::Break
        {
            let org = repos.find_organization(organization_id).await?;
            if !org.breaks_enabled {
                return Err(KejianError::BadRequest(
                    "Breaks are disabled for this organization.".into(),
                ));
            }
        }

        let new_member = member_id.unwrap_or(entry.member_id);
        if member_id.is_some() {
            repos
                .find_member_in_org(new_member, organization_id)
                .await?
                .ok_or_else(|| KejianError::BadRequest("member not found in organization".into()))?;
        }
        let new_project = match project_id {
            Some(Some(pid)) => {
                if !repos.project_exists(pid, organization_id, None).await? {
                    return Err(KejianError::BadRequest(
                        "project not found in organization".into(),
                    ));
                }
                Some(pid)
            }
            Some(None) => None,
            None => entry.project_id,
        };
        let new_task = match task_id {
            Some(Some(tid)) => {
                let task = repos
                    .task_find_in_org(tid, organization_id)
                    .await?
                    .ok_or_else(|| {
                        KejianError::BadRequest("task not found in organization".into())
                    })?;
                if let Some(pid) = new_project
                    && task.project_id != Some(pid)
                {
                    return Err(KejianError::BadRequest(
                        "task does not belong to the given project".into(),
                    ));
                }
                Some(tid)
            }
            Some(None) => None,
            None => entry.task_id,
        };
        if let Some(ref tags) = tags
            && !repos.tags_exist_in_org(tags, organization_id).await?
        {
            return Err(KejianError::BadRequest("tags not found in organization".into()));
        }

        // 区间/成员变更 → 按策略查重叠（排除自身）。
        let interval_changed = new_start != entry.start || new_end != entry.end_;
        if interval_changed || member_id.is_some() {
            let policy = self.timer_policy(organization_id).await?;
            let start_utc = chrono::Utc.from_utc_datetime(&new_start);
            let end_utc = new_end.map(|e| chrono::Utc.from_utc_datetime(&e));
            let overlap = repos
                .overlap_exists(organization_id, new_member, start_utc, end_utc, Some(entry_id))
                .await?;
            policy.check_move(overlap)?;
        }

        let new_billable = billable.unwrap_or(entry.billable);
        let rate_inputs_changed =
            billable.is_some() || project_id.is_some() || member_id.is_some();
        let new_rate = if rate_inputs_changed {
            if new_billable {
                repos
                    .billable_rate_cascade(organization_id, new_member, new_project)
                    .await?
            } else {
                None
            }
        } else {
            entry.billable_rate
        };
        let new_client = if project_id.is_some() {
            match new_project {
                Some(pid) => repos.project_client_id(pid).await?,
                None => None,
            }
        } else {
            entry.client_id
        };

        let mut active: time_entries::ActiveModel = entry.clone().into();
        active = active.reset_all();
        if member_id.is_some() {
            active.member_id = Set(new_member);
        }
        if project_id.is_some() {
            active.project_id = Set(new_project);
            active.client_id = Set(new_client);
        }
        if task_id.is_some() {
            active.task_id = Set(new_task);
        }
        if start.is_some() {
            active.start = Set(new_start);
        }
        if end.is_some() {
            active.end_ = Set(new_end);
        }
        if let Some(b) = billable {
            active.billable = Set(b);
            active.billable_rate = Set(new_rate);
        }
        if project_id.is_some() || member_id.is_some() {
            active.billable_rate = Set(new_rate);
        }
        if let Some(ref t) = type_ {
            active.type_ = Set(t.clone());
        }
        if let Some(ref d) = description {
            active.description = Set(d.clone());
        }
        if let Some(ref tags) = tags {
            active.tags = Set(serde_json::to_value(tags.clone()).unwrap_or_default());
        }
        if let Some(c_val) = color_patch {
            active.color = Set(c_val);
        }
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.sync_version = Set(entry.sync_version + 1);
        active.apply_saving_rules();
        let txn = self.db.begin().await?;
        let updated = active.update(&txn).await?;
        recalc_spent_time_on(&txn, entry.project_id, entry.task_id).await?;
        recalc_spent_time_on(&txn, updated.project_id, updated.task_id).await?;
        txn.commit().await?;
        Ok(updated)
    }

    /// 原子批量更新多条工时条目（所有校验均在开启事务前完成，单事务落库并去重重算工时）。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_time_entries_multiple_with_color(
        &self,
        organization_id: Uuid,
        entry_ids: &[Uuid],
        member_id: Option<Uuid>,
        project_id: Option<Option<Uuid>>,
        task_id: Option<Option<Uuid>>,
        billable: Option<bool>,
        type_: Option<String>,
        description: Option<String>,
        tags: Option<Vec<Uuid>>,
        color: Option<Option<&str>>,
    ) -> KejianResult<Vec<time_entries::Model>> {
        let color_patch: Option<Option<String>> = match color {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Some(None)
                } else {
                    Some(Some(
                        crate::timeline_colors::normalize_hex_color(trimmed).ok_or_else(|| {
                            KejianError::BadRequest(
                                "invalid color format, expected #RRGGBB".into(),
                            )
                        })?,
                    ))
                }
            }
        };

        let resulting_type = match type_.as_deref() {
            Some("break") => Some(crate::db_enums::TimeEntryType::Break),
            Some("work") => Some(crate::db_enums::TimeEntryType::Work),
            None => None,
            Some(_) => return Err(KejianError::BadRequest("type is invalid".into())),
        };

        let repos = self.repos();
        if resulting_type == Some(crate::db_enums::TimeEntryType::Break) {
            let org = repos.find_organization(organization_id).await?;
            if !org.breaks_enabled {
                return Err(KejianError::BadRequest(
                    "Breaks are disabled for this organization.".into(),
                ));
            }
        }
        if let Some(mid) = member_id
            && repos.find_member_in_org(mid, organization_id).await?.is_none()
        {
            return Err(KejianError::BadRequest("member not found in organization".into()));
        }
        if let Some(Some(pid)) = project_id
            && !repos.project_exists(pid, organization_id, None).await?
        {
            return Err(KejianError::BadRequest("project not found in organization".into()));
        }
        let target_task = match task_id {
            Some(Some(tid)) => Some(
                repos
                    .task_find_in_org(tid, organization_id)
                    .await?
                    .ok_or_else(|| KejianError::BadRequest("task not found in organization".into()))?,
            ),
            _ => None,
        };
        if let Some(ref tags) = tags
            && !repos.tags_exist_in_org(tags, organization_id).await?
        {
            return Err(KejianError::BadRequest("tags not found in organization".into()));
        }
        let fixed_client = if let Some(Some(pid)) = project_id {
            Some(repos.project_client_id(pid).await?)
        } else if matches!(project_id, Some(None)) {
            Some(None)
        } else {
            None
        };

        // 事务前预加载并完成全部关联校验（防 SQLite max_connections(1) 死锁）。
        struct PreparedEntry {
            entry: time_entries::Model,
            new_member: Uuid,
            new_project: Option<Uuid>,
            new_task: Option<Uuid>,
            new_client: Option<Uuid>,
            new_rate: Option<i32>,
        }
        let mut prepared = Vec::with_capacity(entry_ids.len());
        let policy = if member_id.is_some() {
            Some(self.timer_policy(organization_id).await?)
        } else {
            None
        };
        for &entry_id in entry_ids {
            let entry = repos
                .time_entry_find_in_org(entry_id, organization_id)
                .await?
                .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
            let new_member = member_id.unwrap_or(entry.member_id);
            let new_project = match project_id {
                Some(p) => p,
                None => entry.project_id,
            };
            let new_task = match task_id {
                Some(t) => t,
                None => entry.task_id,
            };
            if let Some(ref t) = target_task
                && let Some(pid) = new_project
                && t.project_id != Some(pid)
            {
                return Err(KejianError::BadRequest(
                    "task does not belong to the given project".into(),
                ));
            }
            if let Some(ref pol) = policy {
                let start_utc = chrono::Utc.from_utc_datetime(&entry.start);
                let end_utc = entry.end_.map(|e| chrono::Utc.from_utc_datetime(&e));
                let overlap = repos
                    .overlap_exists(organization_id, new_member, start_utc, end_utc, Some(entry_id))
                    .await?;
                pol.check_move(overlap)?;
            }
            let new_billable = billable.unwrap_or(entry.billable);
            let rate_inputs_changed =
                billable.is_some() || project_id.is_some() || member_id.is_some();
            let new_rate = if rate_inputs_changed {
                if new_billable {
                    repos
                        .billable_rate_cascade(organization_id, new_member, new_project)
                        .await?
                } else {
                    None
                }
            } else {
                entry.billable_rate
            };
            let new_client = fixed_client.unwrap_or(entry.client_id);
            prepared.push(PreparedEntry {
                entry,
                new_member,
                new_project,
                new_task,
                new_client,
                new_rate,
            });
        }

        let now = Utc::now().naive_utc();
        let tags_json = tags
            .as_ref()
            .map(|ts| serde_json::to_value(ts.clone()).unwrap_or_default());
        let mut affected_projects = std::collections::BTreeSet::new();
        let mut affected_tasks = std::collections::BTreeSet::new();
        let mut updated_rows = Vec::with_capacity(prepared.len());

        let txn = self.db.begin().await?;
        for item in prepared {
            if let Some(pid) = item.entry.project_id {
                affected_projects.insert(pid);
            }
            if let Some(tid) = item.entry.task_id {
                affected_tasks.insert(tid);
            }
            if let Some(pid) = item.new_project {
                affected_projects.insert(pid);
            }
            if let Some(tid) = item.new_task {
                affected_tasks.insert(tid);
            }
            let next_ver = item.entry.sync_version + 1;
            let mut active: time_entries::ActiveModel = item.entry.into();
            active = active.reset_all();
            if member_id.is_some() {
                active.member_id = Set(item.new_member);
            }
            if project_id.is_some() {
                active.project_id = Set(item.new_project);
                active.client_id = Set(item.new_client);
            }
            if task_id.is_some() {
                active.task_id = Set(item.new_task);
            }
            if let Some(b) = billable {
                active.billable = Set(b);
                active.billable_rate = Set(item.new_rate);
            }
            if project_id.is_some() || member_id.is_some() {
                active.billable_rate = Set(item.new_rate);
            }
            if let Some(ref t) = type_ {
                active.type_ = Set(t.clone());
            }
            if let Some(ref d) = description {
                active.description = Set(d.clone());
            }
            if let Some(ref tj) = tags_json {
                active.tags = Set(tj.clone());
            }
            if let Some(ref c_val) = color_patch {
                active.color = Set(c_val.clone());
            }
            active.updated_at = Set(Some(now));
            active.sync_seq = Set(0);
            active.sync_version = Set(next_ver);
            active.apply_saving_rules();
            updated_rows.push(active.update(&txn).await?);
        }
        for pid in affected_projects {
            recalc_spent_time_on(&txn, Some(pid), None).await?;
        }
        for tid in affected_tasks {
            recalc_spent_time_on(&txn, None, Some(tid)).await?;
        }
        txn.commit().await?;
        Ok(updated_rows)
    }

    /// 更新或清除单条工时条目的独立显示颜色（`None` 或空串清空为 `NULL`）。
    pub async fn set_time_entry_color(
        &self,
        organization_id: Uuid,
        entry_id: Uuid,
        color: Option<&str>,
    ) -> KejianResult<time_entries::Model> {
        let normalized_color = match color.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(
                crate::timeline_colors::normalize_hex_color(raw).ok_or_else(|| {
                    KejianError::BadRequest("invalid color format, expected #RRGGBB".into())
                })?,
            ),
            None => None,
        };
        let repos = self.repos();
        let entry = repos
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
        let next_ver = entry.sync_version + 1;
        let mut active: time_entries::ActiveModel = entry.into();
        active = active.reset_all();
        active.color = Set(normalized_color);
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        let updated = repos.time_entry_update(active).await?;
        Ok(updated)
    }

    /// 清空组织内（可选限定成员）全部未删除工时条目的独立颜色覆盖。
    pub async fn clear_all_time_entry_colors(
        &self,
        organization_id: Uuid,
        member_id: Option<Uuid>,
    ) -> KejianResult<u64> {
        let mut q = time_entries::Entity::find()
            .filter(time_entries::Column::OrganizationId.eq(organization_id))
            .filter(time_entries::Column::DeletedAt.is_null())
            .filter(time_entries::Column::Color.is_not_null());
        if let Some(mid) = member_id {
            q = q.filter(time_entries::Column::MemberId.eq(mid));
        }
        let rows = q.all(&self.db).await?;
        let now = Utc::now().naive_utc();
        let txn = self.db.begin().await?;
        let mut cleared = 0u64;
        for row in rows {
            let next_ver = row.sync_version + 1;
            let mut active: time_entries::ActiveModel = row.into();
            active = active.reset_all();
            active.color = Set(None);
            active.updated_at = Set(Some(now));
            active.sync_seq = Set(0);
            active.sync_version = Set(next_ver);
            active.update(&txn).await?;
            cleared += 1;
        }
        txn.commit().await?;
        Ok(cleared)
    }

    /// 墓碑软删条目 + spent_time 重算。
    pub async fn delete_time_entry(
        &self,
        organization_id: Uuid,
        entry_id: Uuid,
    ) -> KejianResult<()> {
        let entry = self
            .repos()
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("time entry".into()))?;
        let old_project_id = entry.project_id;
        let old_task_id = entry.task_id;
        let next_ver = entry.sync_version + 1;
        let now = Utc::now().naive_utc();
        let mut active: time_entries::ActiveModel = entry.into();
        active = active.reset_all();
        active.deleted_at = Set(Some(now));
        active.updated_at = Set(Some(now));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        let txn = self.db.begin().await?;
        active.update(&txn).await?;
        recalc_spent_time_on(&txn, old_project_id, old_task_id).await?;
        txn.commit().await?;
        Ok(())
    }

    // ——— 任务 ———

    /// 建任务（`project_id = None` = 收件箱）。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_task(
        &self,
        organization_id: Uuid,
        name: &str,
        project_id: Option<Uuid>,
        estimated_time: Option<i64>,
        estimate_minutes: Option<i32>,
        status: crate::enums::TaskStatus,
        priority: i32,
        assignee_id: Option<Uuid>,
        parent_id: Option<Uuid>,
    ) -> KejianResult<tasks::Model> {
        let repos = self.repos();
        if name.trim().is_empty() {
            return Err(KejianError::BadRequest("task name is required".into()));
        }
        if let Some(pid) = project_id
            && !repos.project_exists(pid, organization_id, None).await?
        {
            return Err(KejianError::BadRequest("project not found in organization".into()));
        }
        if repos
            .task_name_exists(organization_id, name, project_id, None)
            .await?
        {
            return Err(KejianError::BadRequest(
                "The name has already been taken.".into(),
            ));
        }
        let now = Utc::now().naive_utc();
        let mut active = tasks::ActiveModel {
            id: Set(Uuid::new_v4()),
            name: Set(name.to_string()),
            project_id: Set(project_id),
            organization_id: Set(organization_id),
            estimated_time: Set(estimated_time),
            estimate_minutes: Set(estimate_minutes),
            priority: Set(priority),
            assignee_id: Set(assignee_id),
            parent_id: Set(parent_id),
            status: Set(status.as_str().to_string()),
            done_at: Set(matches!(status, crate::enums::TaskStatus::Done).then_some(now)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        };
        active.set_status(status);
        let task = repos.task_insert(active).await?;
        Ok(task)
    }

    /// 任务状态转移（`- [x]` ↔ `done` 的任务板/笔记联动入口）。
    pub async fn set_task_status(
        &self,
        organization_id: Uuid,
        task_id: Uuid,
        status: crate::enums::TaskStatus,
    ) -> KejianResult<tasks::Model> {
        let task = self
            .repos()
            .task_find_in_org(task_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("task".into()))?;
        let next_ver = task.sync_version + 1;
        let mut active: tasks::ActiveModel = task.into();
        active = active.reset_all();
        active.set_status(status);
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        use sea_orm::ActiveModelTrait;
        let updated = active.update(&self.db).await?;
        Ok(updated)
    }

    // ——— 依赖 DAG（写入前环检测）———

    /// 新增任务/项目依赖边：先全量读组织内存活边做环检测
    ///（`KejianError::DependencyCycle`），通过才落库。
    pub async fn add_dependency(
        &self,
        organization_id: Uuid,
        predecessor: crate::dag::NodeRef,
        successor: crate::dag::NodeRef,
        dep_type: crate::enums::DepType,
        lag_minutes: i32,
    ) -> KejianResult<task_dependencies::Model> {
        use sea_orm::QueryFilter;
        let existing_models = task_dependencies::Entity::find()
            .filter(task_dependencies::Column::OrganizationId.eq(organization_id))
            .filter(task_dependencies::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?;
        let existing: Vec<crate::dag::Edge> = existing_models
            .iter()
            .map(|m| crate::dag::Edge::new(m.predecessor_node(), m.successor_node()))
            .collect();
        let candidate = crate::dag::Edge::new(predecessor.clone(), successor.clone());
        crate::dag::ensure_acyclic(&existing, &candidate)?;
        // 重复边守卫。
        if existing
            .iter()
            .any(|e| e.predecessor == predecessor && e.successor == successor)
        {
            return Err(KejianError::BadRequest(
                "dependency already exists".into(),
            ));
        }

        let now = Utc::now().naive_utc();
        let active = task_dependencies::ActiveModel {
            id: Set(Uuid::new_v4()),
            organization_id: Set(organization_id),
            predecessor_type: Set(predecessor.entity_type.clone()),
            predecessor_id: Set(predecessor.id),
            successor_type: Set(successor.entity_type.clone()),
            successor_id: Set(successor.id),
            dep_type: Set(dep_type.as_str().to_string()),
            lag_minutes: Set(lag_minutes),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            ..Default::default()
        };
        let model = active.insert(&self.db).await?;
        Ok(model)
    }

    /// 组织内存活依赖边（`kejian-sched` 转 `utf8proj` 输入）。
    pub async fn list_dependencies(
        &self,
        organization_id: Uuid,
    ) -> KejianResult<Vec<task_dependencies::Model>> {
        use sea_orm::QueryFilter;
        Ok(task_dependencies::Entity::find()
            .filter(task_dependencies::Column::OrganizationId.eq(organization_id))
            .filter(task_dependencies::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?)
    }

    pub async fn remove_dependency(
        &self,
        organization_id: Uuid,
        dependency_id: Uuid,
    ) -> KejianResult<()> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let model = task_dependencies::Entity::find_by_id(dependency_id)
            .filter(task_dependencies::Column::OrganizationId.eq(organization_id))
            .filter(task_dependencies::Column::DeletedAt.is_null())
            .one(&self.db)
            .await?
            .ok_or_else(|| KejianError::NotFound("task dependency".into()))?;
        let next_ver = model.sync_version + 1;
        let mut active: task_dependencies::ActiveModel = model.into();
        active = active.reset_all();
        active.deleted_at = Set(Some(Utc::now().naive_utc()));
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        use sea_orm::ActiveModelTrait;
        active.update(&self.db).await?;
        Ok(())
    }

    // ——— 聚合报表 ———

    /// 任务累计口径聚合（solidtime 语义）。
    #[allow(clippy::too_many_arguments)]
    pub async fn aggregate(
        &self,
        organization_id: Uuid,
        filter: &TimeEntryFilter,
        group1: Option<AggType>,
        group2: Option<AggType>,
        timezone: &str,
        week_start: WeekdayEnum,
        fill_gaps: bool,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
        show_billable_rate: bool,
    ) -> KejianResult<AggregatedEntry> {
        let entries = self
            .repos()
            .list_time_entries(organization_id, filter, i64::MAX, 0)
            .await?;
        let (start, end) = range.unzip();
        Ok(crate::aggregation::get_aggregated_time_entries(
            &entries,
            Utc::now(),
            group1,
            group2,
            timezone,
            week_start,
            fill_gaps,
            start,
            end,
            show_billable_rate,
        ))
    }

    /// 双口径聚合（D9：任务累计 + 去重墙钟同时输出）。
    pub async fn aggregate_dual(
        &self,
        organization_id: Uuid,
        filter: &TimeEntryFilter,
        group1: Option<AggType>,
        group2: Option<AggType>,
        timezone: &str,
        week_start: WeekdayEnum,
        show_billable_rate: bool,
    ) -> KejianResult<DualAggregatedEntry> {
        let entries = self
            .repos()
            .list_time_entries(organization_id, filter, i64::MAX, 0)
            .await?;
        Ok(crate::aggregation::get_dual_aggregated_time_entries(
            &entries,
            Utc::now(),
            group1,
            group2,
            timezone,
            week_start,
            show_billable_rate,
        ))
    }

    // ——— 组织策略 ———

    /// 更新组织计时策略（严格互斥 ↔ 默认并行）。遗留列
    /// `prevent_overlapping_time_entries` 随 `allow_overlapping_entries`
    /// 取反联动，保证两个入口一致。
    pub async fn set_timer_policy(
        &self,
        organization_id: Uuid,
        allow_multiple_running_timers: bool,
        allow_overlapping_entries: bool,
    ) -> KejianResult<organizations::Model> {
        let org = self.repos().find_organization(organization_id).await?;
        let mut active: organizations::ActiveModel = org.into();
        active = active.reset_all();
        active.allow_multiple_running_timers = Set(allow_multiple_running_timers);
        active.allow_overlapping_entries = Set(allow_overlapping_entries);
        active.prevent_overlapping_time_entries = Set(!allow_overlapping_entries);
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        use sea_orm::ActiveModelTrait;
        let updated = active.update(&self.db).await?;
        Ok(updated)
    }

    /// 单机免登录引导（D2：纯单机开箱即用）：注册本地用户（**直接置位
    /// `email_verified_at`**——本地无邮件验证流程，不置位则
    /// `authenticate_bearer` 会 403，审查项 #2）+ 其默认本地组织。
    /// 幂等：email 已存在时返回既有用户与其 personal 组织。
    pub async fn bootstrap_local_user(
        &self,
        name: &str,
        email: &str,
        password: &str,
    ) -> KejianResult<(users::Model, organizations::Model)> {
        // register_user 对已占用 email 报 BadRequest；先查再建，幂等。
        let existing = users::Entity::find()
            .filter(sea_orm::Condition::all().add(users::Column::Email.eq(email.to_lowercase())))
            .filter(users::Column::IsPlaceholder.eq(false))
            .one(self.db())
            .await?;
        let user = match existing {
            Some(u) => u,
            None => {
                self.repos()
                    .register_user(name, email, password, "UTC", "monday", true)
                    .await?
            }
        };
        // personal 组织存在性由仓储守卫（无则补建并设 current_team_id）。
        self.repos()
            .make_sure_user_has_at_least_one_organization(&user)
            .await?;
        let orgs = self.repos().memberships_of_user(user.id).await?;
        let first = orgs.first().map(|(_, o)| o.clone());
        let org = orgs
            .iter()
            .find(|(_, o)| o.personal_team)
            .map(|(_, o)| o.clone())
            .or(first)
            .ok_or_else(|| KejianError::Internal("bootstrap: no organization".into()))?;
        Ok((user, org))
    }
}

/// 从 `sqlite://...` 连接串提取本地数据库文件路径；内存库或非 SQLite 返回 `None`。
pub fn sqlite_path_from_url(database_url: &str) -> Option<PathBuf> {
    if database_url.contains("mode=memory") {
        return None;
    }
    let rest = database_url.strip_prefix("sqlite://")?;
    let path_part = rest.split('?').next().unwrap_or(rest);
    if path_part.is_empty() || path_part == ":memory:" {
        return None;
    }
    Some(PathBuf::from(path_part))
}

fn parse_daily_backup_date(file_name: &str) -> Option<NaiveDate> {
    let rest = file_name
        .strip_prefix("kejian-")
        .or_else(|| file_name.strip_prefix("sjgl-"))?;
    let inner = rest.strip_suffix(".sqlite")?;
    if inner.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(inner, "%Y-%m-%d").ok()
}

/// 使用当前本地日期在 `<db_parent>/backups/kejian-YYYY-MM-DD.sqlite` 创建每日滚动热备份。
pub async fn backup_daily_sqlite(
    db: &DatabaseConnection,
    db_path: &Path,
    keep_days: usize,
) -> KejianResult<Option<PathBuf>> {
    backup_daily_sqlite_for_date(db, db_path, chrono::Local::now().date_naive(), keep_days).await
}

/// 在 `<db_parent>/backups/kejian-YYYY-MM-DD.sqlite` 创建指定日期的原子热备份，并裁剪旧备份（兼容旧版 `sjgl-` 前缀）。
///
/// 当日快照已存在时幂等返回 `Ok(None)`，仍会执行过期备份与遗留临时文件清理。
pub async fn backup_daily_sqlite_for_date(
    db: &DatabaseConnection,
    db_path: &Path,
    date: NaiveDate,
    keep_days: usize,
) -> KejianResult<Option<PathBuf>> {
    if db.get_database_backend() != DatabaseBackend::Sqlite {
        return Ok(None);
    }
    let backup_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("backups");
    std::fs::create_dir_all(&backup_dir)
        .map_err(|e| KejianError::Internal(format!("创建备份目录失败：{e}")))?;

    let fname = format!("kejian-{}.sqlite", date.format("%Y-%m-%d"));
    let target = backup_dir.join(&fname);
    let mut created = None;

    if !target.exists() {
        let tmp = backup_dir.join(format!("{fname}.tmp.{}", Uuid::new_v4().simple()));
        let tmp_str = tmp
            .to_str()
            .ok_or_else(|| KejianError::Internal("备份路径包含非 UTF-8 字符".into()))?;
        let escaped = tmp_str.replace('\'', "''");
        let sql = format!("VACUUM INTO '{escaped}'");
        if let Err(e) = db
            .execute(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        let meta = match std::fs::metadata(&tmp) {
            Ok(m) if m.len() > 0 => m,
            Ok(_) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(KejianError::Internal("生成的 SQLite 备份文件为空".into()));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(KejianError::Internal(format!("校验备份文件失败：{e}")));
            }
        };
        let _ = meta;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &target).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            KejianError::Internal(format!("原子落盘备份文件失败：{e}"))
        })?;
        created = Some(target);
    }

    // 清理超期按日备份与超过 1 小时的遗留临时文件
    let keep = keep_days.max(1);
    if let Ok(entries) = std::fs::read_dir(&backup_dir) {
        let mut dailies: Vec<(NaiveDate, String, PathBuf)> = Vec::new();
        let now = std::time::SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(d) = parse_daily_backup_date(name) {
                dailies.push((d, name.to_string(), path));
            } else if (name.starts_with("kejian-") || name.starts_with("sjgl-"))
                && name.contains(".sqlite.tmp.")
            {
                let is_stale = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mt| now.duration_since(mt).ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(3600));
                if is_stale {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        dailies.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, _, old_path) in dailies.into_iter().skip(keep) {
            let _ = std::fs::remove_file(old_path);
        }
    }

    Ok(created)
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn file_sqlite_enables_wal_full_sync_and_busy_timeout() {
        let tmp = TempDirGuard::new("sjgl-wal");
        let db_path = tmp.0.join("test.sqlite");
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        assert_eq!(sqlite_path_from_url(&url), Some(db_path.clone()));
        assert_eq!(sqlite_path_from_url("sqlite::memory:"), None);
        assert_eq!(sqlite_path_from_url("sqlite://foo.db?mode=memory"), None);

        let backend = KejianBackend::connect(&url, "dev-wal").await.expect("connect");

        let jm_row = backend
            .db()
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA journal_mode;",
            ))
            .await
            .expect("journal_mode query")
            .expect("journal_mode row");
        let jm: String = jm_row.try_get_by_index(0).expect("journal_mode str");
        assert_eq!(jm.to_lowercase(), "wal");

        let sync_row = backend
            .db()
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA synchronous;",
            ))
            .await
            .expect("synchronous query")
            .expect("synchronous row");
        let sync_mode: i64 = sync_row.try_get_by_index(0).expect("synchronous i64");
        assert_eq!(sync_mode, 2, "synchronous must be FULL (2)");

        let bt_row = backend
            .db()
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA busy_timeout;",
            ))
            .await
            .expect("busy_timeout query")
            .expect("busy_timeout row");
        let busy_ms: i64 = bt_row.try_get_by_index(0).expect("busy_timeout i64");
        assert_eq!(busy_ms, 5000);
    }

    #[tokio::test]
    async fn daily_backup_creates_valid_snapshot_is_idempotent_and_prunes() {
        let tmp = TempDirGuard::new("sjgl-backup");
        let db_path = tmp.0.join("kejian.sqlite");
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let backend = KejianBackend::connect(&url, "dev-bak").await.expect("connect");
        let (_user, org) = backend
            .bootstrap_local_user("BakUser", "bak@example.com", "secret-pass")
            .await
            .expect("bootstrap");

        let backup_dir = tmp.0.join("backups");
        std::fs::create_dir_all(&backup_dir).expect("backup dir");
        // 预置 3 份更早的按日备份
        for d in ["2026-12-01", "2026-12-02", "2026-12-03"] {
            std::fs::write(backup_dir.join(format!("sjgl-{d}.sqlite")), b"old").expect("seed old");
        }

        let today = NaiveDate::from_ymd_opt(2026, 12, 4).expect("valid date");
        let created = backup_daily_sqlite_for_date(backend.db(), &db_path, today, 2)
            .await
            .expect("backup create");
        let expected = backup_dir.join("kejian-2026-12-04.sqlite");
        assert_eq!(created, Some(expected.clone()));
        assert!(expected.exists());

        // 同日再次调用幂等返回 None
        let second = backup_daily_sqlite_for_date(backend.db(), &db_path, today, 2)
            .await
            .expect("backup idempotent");
        assert_eq!(second, None);

        // 仅保留最新 2 份：新创建的 kejian-12-04 与兼容旧前缀的 sjgl-12-03
        assert!(backup_dir.join("kejian-2026-12-04.sqlite").exists());
        assert!(backup_dir.join("sjgl-2026-12-03.sqlite").exists());
        assert!(!backup_dir.join("sjgl-2026-12-02.sqlite").exists());
        assert!(!backup_dir.join("sjgl-2026-12-01.sqlite").exists());

        // 验证备份快照完整性及业务数据可读取（只读打开，不触发迁移或 WAL 写入）
        let bak_url = format!("sqlite://{}?mode=ro", expected.display());
        let mut bak_opts = sea_orm::ConnectOptions::new(bak_url);
        bak_opts.max_connections(1).sqlx_logging(false);
        let bak_db = sea_orm::Database::connect(bak_opts)
            .await
            .expect("open backup");
        let ic_row = bak_db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA integrity_check;",
            ))
            .await
            .expect("integrity query")
            .expect("integrity row");
        let ic: String = ic_row.try_get_by_index(0).expect("integrity str");
        assert_eq!(ic.to_lowercase(), "ok");
        let loaded_org = organizations::Entity::find_by_id(org.id)
            .one(&bak_db)
            .await
            .expect("query org in backup");
        assert!(loaded_org.is_some());
    }
}
