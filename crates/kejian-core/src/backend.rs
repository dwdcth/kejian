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
use crate::entities::{
    gamification_profiles, habit_logs, habits, organizations, projects, rewards, task_dependencies,
    tasks, time_entries, users,
};
use crate::error::{KejianError, KejianResult};
use crate::gamification::{
    self, GamifiedPlanDraft, HabitKind, TaskDifficulty,
};
use crate::recurrence::{self, RecurrenceRule};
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

/// 跨 00:00 过夜计时自动结转结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OvernightRolloverOutcome {
    /// 昨日跨 00:00 已自动切分并延续到今日的任务标题。
    pub rolled_over_titles: Vec<String>,
    /// 多日前遗忘未关、已截断至当日 24:00 的任务标题。
    pub capped_stale_titles: Vec<String>,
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
                s = s
                    .busy_timeout(std::time::Duration::from_millis(5000))
                    .pragma("temp_store", "MEMORY");
                if !is_memory {
                    s = s
                        .journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Wal)
                        .synchronous(sea_orm::sqlx::sqlite::SqliteSynchronous::Full)
                        .pragma("cache_size", "-64000")
                        .pragma("mmap_size", "268435456");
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
        opts.map_sqlx_sqlite_opts(|s| {
            s.busy_timeout(std::time::Duration::from_millis(5000))
                .pragma("temp_store", "MEMORY")
        });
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

    /// 确定性跨夜延续计时器 ID（UUID v5）：
    /// 多设备在各自本地库于零点独立结转同一条跨夜记录时产生相同 ID，便于同步合并去重。
    pub fn rollover_continuation_id(
        organization_id: Uuid,
        member_id: Uuid,
        origin_entry_id: Uuid,
        cutoff_utc: NaiveDateTime,
    ) -> Uuid {
        let name = format!(
            "kejian:rollover:{organization_id}:{member_id}:{origin_entry_id}:{}",
            cutoff_utc.and_utc().timestamp()
        );
        Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes())
    }

    /// 幂等且并发安全地结转跨本地 00:00 的运行中计时器：
    /// - 对昨日开始的运行中记录：将其 `end_` 结账至昨日 24:00（即今日 00:00 UTC），
    ///   并在同一事务中创建今日 00:00 起无缝延续的新运行中记录（使用确定性 UUID v5）；
    /// - 对更早（多日前）遗忘未关的运行中记录：仅截断至其开始当日 24:00，不伪造中间空天。
    /// 使用乐观 `sync_version` + `end IS NULL` 条件更新避免并发竞态双插延续记录。
    pub async fn rollover_overnight_timers(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
        tz: chrono::FixedOffset,
        now_utc: DateTime<Utc>,
    ) -> KejianResult<OvernightRolloverOutcome> {
        let running = self
            .repos()
            .running_entries_of_member(organization_id, member_id)
            .await?;
        if running.is_empty() {
            return Ok(OvernightRolloverOutcome::default());
        }
        let today_local = (now_utc.naive_utc() + tz).date();
        let now_naive = now_utc.naive_utc();
        let mut outcome = OvernightRolloverOutcome::default();

        let overdue: Vec<time_entries::Model> = running
            .into_iter()
            .filter(|e| (e.start + tz).date() < today_local)
            .collect();
        if overdue.is_empty() {
            return Ok(outcome);
        }

        let txn = self.db.begin().await?;
        for entry in overdue {
            let old_id = entry.id;
            let old_ver = entry.sync_version;
            let start_local_date = (entry.start + tz).date();
            let next_day = start_local_date + chrono::Duration::days(1);
            let cutoff_utc = next_day
                .and_hms_opt(0, 0, 0)
                .expect("00:00:00 valid")
                - tz;
            let title = if entry.description.trim().is_empty() {
                "计时任务".to_string()
            } else {
                entry.description.trim().to_string()
            };
            let proj_id = entry.project_id;
            let task_id = entry.task_id;
            let client_id = entry.client_id;
            let user_id = entry.user_id;
            let mem_id = entry.member_id;
            let org_id = entry.organization_id;
            let billable = entry.billable;
            let billable_rate = entry.billable_rate;
            let type_ = entry.type_.clone();
            let tags_json = entry.tags.clone();
            let desc = entry.description.clone();
            let color = entry.color.clone();
            let next_ver = old_ver + 1;

            // 原子条件更新：仅当记录仍处于未删除运行中且 sync_version 未被抢改时结账，防并发重复结转。
            let patch = time_entries::ActiveModel {
                end_: Set(Some(cutoff_utc)),
                updated_at: Set(Some(now_naive)),
                sync_seq: Set(0),
                sync_version: Set(next_ver),
                last_modified_by: Set(Some(user_id)),
                last_device_id: Set(Some(self.device_id.clone())),
                ..Default::default()
            };
            let upd = time_entries::Entity::update_many()
                .set(patch)
                .filter(
                    sea_orm::Condition::all()
                        .add(time_entries::Column::Id.eq(old_id))
                        .add(time_entries::Column::OrganizationId.eq(org_id))
                        .add(time_entries::Column::End.is_null())
                        .add(time_entries::Column::DeletedAt.is_null())
                        .add(time_entries::Column::SyncVersion.eq(old_ver)),
                )
                .exec(&txn)
                .await?;
            if upd.rows_affected == 0 {
                continue;
            }
            recalc_spent_time_on(&txn, proj_id, task_id).await?;

            if next_day == today_local {
                let cont_id = Self::rollover_continuation_id(org_id, mem_id, old_id, cutoff_utc);
                let exists = time_entries::Entity::find_by_id(cont_id)
                    .one(&txn)
                    .await?
                    .is_some();
                if !exists {
                    let new_am = time_entries::ActiveModel {
                        id: Set(cont_id),
                        description: Set(desc),
                        start: Set(cutoff_utc),
                        end_: Set(None),
                        billable_rate: Set(billable_rate),
                        billable: Set(billable),
                        type_: Set(type_),
                        tags: Set(tags_json),
                        user_id: Set(user_id),
                        member_id: Set(mem_id),
                        is_imported: Set(false),
                        still_active_email_sent_at: Set(None),
                        created_at: Set(Some(now_naive)),
                        updated_at: Set(Some(now_naive)),
                        organization_id: Set(org_id),
                        project_id: Set(proj_id),
                        client_id: Set(client_id),
                        task_id: Set(task_id),
                        color: Set(color),
                        sync_seq: Set(0),
                        sync_version: Set(1),
                        deleted_at: Set(None),
                        last_modified_by: Set(Some(user_id)),
                        last_device_id: Set(Some(self.device_id.clone())),
                    };
                    new_am.insert(&txn).await?;
                    outcome.rolled_over_titles.push(title);
                }
            } else {
                outcome.capped_stale_titles.push(title);
            }
        }
        txn.commit().await?;
        Ok(outcome)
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
        self.create_task_with_gamification(
            organization_id,
            name,
            project_id,
            estimated_time,
            estimate_minutes,
            status,
            priority,
            assignee_id,
            parent_id,
            None,
            None,
        )
        .await
    }

    /// 建任务（含重复规则与难度）。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_task_with_gamification(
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
        recurrence_rule: Option<&str>,
        difficulty: Option<&str>,
    ) -> KejianResult<tasks::Model> {
        let repos = self.repos();
        if name.trim().is_empty() {
            return Err(KejianError::BadRequest("task name is required".into()));
        }
        let norm_rule = recurrence::normalize_recurrence_rule(recurrence_rule)?;
        let norm_diff = TaskDifficulty::normalize(difficulty)?;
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
            recurrence_rule: Set(norm_rule),
            difficulty: Set(norm_diff),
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

    /// 按名称解析已有项目（精确大小写无关 → ≥2 字符唯一前缀匹配），若均未命中则自动新建。
    /// 返回 `(project, created)`。
    pub async fn resolve_or_create_project(
        &self,
        organization_id: Uuid,
        actor_user_id: Uuid,
        raw_name: &str,
    ) -> KejianResult<(projects::Model, bool)> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err(KejianError::BadRequest("project name is required".into()));
        }
        let all_projects = projects::Entity::find()
            .filter(projects::Column::OrganizationId.eq(organization_id))
            .filter(projects::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?;
        if let Some(exact) = all_projects
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            return Ok((exact.clone(), false));
        }
        if name.chars().count() >= 2 {
            let needle = name.to_lowercase();
            let prefix_hits: Vec<&projects::Model> = all_projects
                .iter()
                .filter(|p| p.name.to_lowercase().starts_with(&needle))
                .collect();
            if prefix_hits.len() == 1 {
                return Ok((prefix_hits[0].clone(), false));
            }
        }
        const PALETTE: &[&str] = &[
            "#3B63D6", "#0D9488", "#7C3AED", "#E11D48", "#D97706", "#0284C7", "#16A34A",
            "#4F46E5",
        ];
        let hash = name
            .bytes()
            .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
        let color = PALETTE[hash % PALETTE.len()].to_string();
        let now = Utc::now().naive_utc();
        let am = projects::ActiveModel {
            id: Set(Uuid::new_v4()),
            name: Set(name.to_string()),
            color: Set(color),
            billable_rate: Set(None),
            is_public: Set(true),
            client_id: Set(None),
            organization_id: Set(organization_id),
            is_billable: Set(false),
            estimated_time: Set(None),
            spent_time: Set(0),
            archived_at: Set(None),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(actor_user_id)),
            last_device_id: Set(Some(self.device_id.clone())),
        };
        let created = self.repos().project_insert(am).await?;
        Ok((created, true))
    }

    /// 由富快捷语法结果创建任务（一次性写入估时、已用时长、优先级、截止、计划开始与重复规则）。
    pub async fn create_task_from_quick_capture(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
        parsed: &crate::short_syntax::QuickParseResult,
        project_id: Option<Uuid>,
        tz: chrono::FixedOffset,
    ) -> KejianResult<tasks::Model> {
        let title = parsed.directive.title.trim();
        if title.is_empty() {
            return Err(KejianError::BadRequest("task name is required".into()));
        }
        let repos = self.repos();
        if let Some(pid) = project_id
            && !repos.project_exists(pid, organization_id, None).await?
        {
            return Err(KejianError::BadRequest("project not found in organization".into()));
        }
        let norm_rule = recurrence::normalize_recurrence_rule(parsed.recurrence_rule.as_deref())?;
        let now = Utc::now().naive_utc();
        let est = parsed.directive.estimate_minutes;
        let spent_secs = parsed
            .spent_minutes
            .map(|m| i64::from(m.max(0)) * 60)
            .unwrap_or(0);
        let priority = parsed.priority.unwrap_or(500);
        let due_at = parsed
            .directive
            .deadline
            .or_else(|| parsed.scheduled_at.is_none().then_some(parsed.directive.date).flatten())
            .and_then(|d| d.and_hms_opt(23, 59, 0))
            .map(|dt| chrono::TimeZone::from_utc_datetime(&Utc, &(dt - tz)));
        let scheduled_start = parsed.scheduled_at.or_else(|| {
            if parsed.directive.deadline.is_some()
                && let Some(d) = parsed.directive.date
            {
                d.and_hms_opt(9, 0, 0)
                    .map(|dt| chrono::TimeZone::from_utc_datetime(&Utc, &(dt - tz)))
            } else {
                None
            }
        });
        let scheduled_end = scheduled_start.map(|s| {
            s + chrono::Duration::minutes(i64::from(est.unwrap_or(30).clamp(15, 480)))
        });
        let mut active = tasks::ActiveModel {
            id: Set(Uuid::new_v4()),
            name: Set(title.to_string()),
            project_id: Set(project_id),
            organization_id: Set(organization_id),
            estimated_time: Set(est.map(|m| i64::from(m) * 60)),
            estimate_minutes: Set(est),
            spent_time: Set(spent_secs),
            priority: Set(priority),
            assignee_id: Set(Some(member_id)),
            parent_id: Set(None),
            due_at: Set(due_at),
            scheduled_start: Set(scheduled_start),
            scheduled_end: Set(scheduled_end),
            recurrence_rule: Set(norm_rule),
            difficulty: Set("normal".into()),
            status: Set(crate::enums::TaskStatus::Todo.as_str().to_string()),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        };
        active.set_status(crate::enums::TaskStatus::Todo);
        repos.task_insert(active).await
    }

    /// 更新任务的重复规则与难度（`recurrence_rule = Some(None)` 清空重复）。
    pub async fn update_task_recurrence_and_difficulty(
        &self,
        organization_id: Uuid,
        task_id: Uuid,
        recurrence_rule: Option<Option<&str>>,
        difficulty: Option<&str>,
    ) -> KejianResult<tasks::Model> {
        let task = self
            .repos()
            .task_find_in_org(task_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("task".into()))?;
        let next_ver = task.sync_version + 1;
        let mut active: tasks::ActiveModel = task.into();
        active = active.reset_all();
        if let Some(rr) = recurrence_rule {
            let norm = recurrence::normalize_recurrence_rule(rr)?;
            active.recurrence_rule = Set(norm);
        }
        if let Some(diff) = difficulty {
            let norm = TaskDifficulty::normalize(Some(diff))?;
            active.difficulty = Set(norm);
        }
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        use sea_orm::ActiveModelTrait;
        Ok(active.update(&self.db).await?)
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

    /// 完成任务并联动重复任务自动派生 + 国风修为/青蚨结算（同事务原子执行）。
    pub async fn complete_task_with_gamification(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        task_id: Uuid,
        status: crate::enums::TaskStatus,
    ) -> KejianResult<TaskCompletionOutcome> {
        use sea_orm::{ActiveModelTrait, QueryFilter};

        let task = self
            .repos()
            .task_find_in_org(task_id, organization_id)
            .await?
            .ok_or_else(|| KejianError::NotFound("task".into()))?;
        let was_done = task.status_enum() == crate::enums::TaskStatus::Done;
        let now_utc = Utc::now();
        let now = now_utc.naive_utc();
        let today = chrono::Local::now().date_naive();

        let txn = self.db.begin().await?;
        let saved_rule = task.recurrence_rule.clone();
        let saved_diff = TaskDifficulty::parse(&task.difficulty).unwrap_or(TaskDifficulty::Normal);
        let saved_name = task.name.clone();
        let saved_project_id = task.project_id;
        let saved_estimated_time = task.estimated_time;
        let saved_estimate_minutes = task.estimate_minutes;
        let saved_priority = task.priority;
        let saved_assignee_id = task.assignee_id;
        let saved_parent_id = task.parent_id;
        let saved_due_at = task.due_at;

        let next_ver = task.sync_version + 1;
        let mut active: tasks::ActiveModel = task.into();
        active = active.reset_all();
        active.set_status(status);
        active.updated_at = Set(Some(now));
        active.sync_seq = Set(0);
        active.sync_version = Set(next_ver);
        let updated = active.update(&txn).await?;

        let mut spawned_task = None;
        let mut delta_xp = 0;
        let mut delta_coins = 0;
        let mut leveled_up = 0;
        let mut new_level = None;

        if !was_done && status == crate::enums::TaskStatus::Done {
            // 1. 重复任务自动生成下一期实例（标题自动去重，绝不撞 unique 校验）
            if let Some(ref rule_str) = saved_rule
                && let Some(rule) = RecurrenceRule::parse(rule_str)
            {
                let anchor = saved_due_at.map(|d| d.date_naive()).unwrap_or(today);
                let next_date = rule.next_date(anchor, today);
                let base_name = strip_trailing_date_suffix(&saved_name);
                let next_name = unique_recurring_title(
                    &txn,
                    organization_id,
                    saved_project_id,
                    base_name,
                    next_date,
                )
                .await?;
                let next_due = saved_due_at
                    .map(|d| {
                        let t = d.time();
                        chrono::DateTime::<Utc>::from_naive_utc_and_offset(
                            next_date.and_time(t),
                            Utc,
                        )
                    })
                    .or_else(|| {
                        next_date
                            .and_hms_opt(10, 0, 0)
                            .map(|ndt| chrono::DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc))
                    });
                let next_active = tasks::ActiveModel {
                    id: Set(Uuid::new_v4()),
                    name: Set(next_name),
                    project_id: Set(saved_project_id),
                    organization_id: Set(organization_id),
                    estimated_time: Set(saved_estimated_time),
                    estimate_minutes: Set(saved_estimate_minutes),
                    remaining_minutes: Set(saved_estimate_minutes),
                    priority: Set(saved_priority),
                    assignee_id: Set(saved_assignee_id),
                    parent_id: Set(saved_parent_id),
                    due_at: Set(next_due),
                    recurrence_rule: Set(Some(rule.as_canonical())),
                    difficulty: Set(saved_diff.as_str().into()),
                    status: Set(crate::enums::TaskStatus::Todo.as_str().into()),
                    done_at: Set(None),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    sync_seq: Set(0),
                    sync_version: Set(1),
                    last_modified_by: Set(Some(user_id)),
                    last_device_id: Set(Some(self.device_id.clone())),
                    ..Default::default()
                };
                spawned_task = Some(next_active.insert(&txn).await?);
            }

            // 2. 国风修为 / 青蚨奖励（若档案启用）
            let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;
            if prof.enabled {
                let (xp_gain, coin_gain) = gamification::reward_for_task(saved_diff);
                let out = gamification::apply_xp_and_hp(
                    prof.level,
                    prof.xp,
                    prof.hp,
                    prof.max_hp,
                    prof.coins,
                    xp_gain,
                    0,
                    coin_gain,
                );
                let next_pv = prof.sync_version + 1;
                let mut pam: gamification_profiles::ActiveModel = prof.into();
                pam = pam.reset_all();
                pam.level = Set(out.level);
                pam.xp = Set(out.xp);
                pam.hp = Set(out.hp);
                pam.coins = Set(out.coins);
                pam.updated_at = Set(Some(now));
                pam.sync_seq = Set(0);
                pam.sync_version = Set(next_pv);
                pam.last_modified_by = Set(Some(user_id));
                pam.last_device_id = Set(Some(self.device_id.clone()));
                pam.update(&txn).await?;
                delta_xp = xp_gain;
                delta_coins = coin_gain;
                leveled_up = out.leveled_up;
                new_level = Some(out.level);
            }
        }

        // 确保未触发奖励时编译不报 unused QueryFilter
        let _ = tasks::Entity::find()
            .filter(tasks::Column::OrganizationId.eq(organization_id));
        txn.commit().await?;
        Ok(TaskCompletionOutcome {
            task: updated,
            spawned_task,
            delta_xp,
            delta_coins,
            leveled_up,
            new_level,
        })
    }

    // ——— 国风游戏化（M0006：功课 / 打卡 / 雅赏 / 修为档案 / AI 批量方案）———

    pub async fn get_or_create_gamification_profile(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
    ) -> KejianResult<gamification_profiles::Model> {
        let txn = self.db.begin().await?;
        let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;
        txn.commit().await?;
        Ok(prof)
    }

    pub async fn update_gamification_settings(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        enabled: Option<bool>,
        forgiving_mode: Option<bool>,
    ) -> KejianResult<gamification_profiles::Model> {
        use sea_orm::ActiveModelTrait;
        let txn = self.db.begin().await?;
        let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;
        let next_ver = prof.sync_version + 1;
        let mut am: gamification_profiles::ActiveModel = prof.into();
        am = am.reset_all();
        if let Some(en) = enabled {
            am.enabled = Set(en);
        }
        if let Some(fm) = forgiving_mode {
            am.forgiving_mode = Set(fm);
        }
        am.updated_at = Set(Some(Utc::now().naive_utc()));
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.last_modified_by = Set(Some(user_id));
        am.last_device_id = Set(Some(self.device_id.clone()));
        let saved = am.update(&txn).await?;
        txn.commit().await?;
        Ok(saved)
    }

    /// 停表或补录已完成工时条目时按累计专注每满 25 分钟发放修为与青蚨；
    /// 返回 `(delta_xp, delta_coins, leveled_up)`。
    pub async fn award_focus_for_entry(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        start: NaiveDateTime,
        end: NaiveDateTime,
    ) -> KejianResult<(i32, i32, i32)> {
        use sea_orm::ActiveModelTrait;
        // 单条工时最多按 12 小时（720 分钟）计入专注修为，防止忘记停表刷爆等级
        let mins = ((end - start).num_seconds().max(0) / 60).clamp(0, 720) as i32;
        if mins <= 0 {
            return Ok((0, 0, 0));
        }
        let txn = self.db.begin().await?;
        let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;
        if !prof.enabled {
            txn.commit().await?;
            return Ok((0, 0, 0));
        }
        let (xp_gain, coin_gain, new_total) =
            gamification::reward_for_focus_minutes(prof.total_focus_xp_minutes, mins);
        let out = gamification::apply_xp_and_hp(
            prof.level,
            prof.xp,
            prof.hp,
            prof.max_hp,
            prof.coins,
            xp_gain,
            0,
            coin_gain,
        );
        let next_ver = prof.sync_version + 1;
        let mut am: gamification_profiles::ActiveModel = prof.into();
        am = am.reset_all();
        am.total_focus_xp_minutes = Set(new_total);
        am.level = Set(out.level);
        am.xp = Set(out.xp);
        am.hp = Set(out.hp);
        am.coins = Set(out.coins);
        am.updated_at = Set(Some(Utc::now().naive_utc()));
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.last_modified_by = Set(Some(user_id));
        am.last_device_id = Set(Some(self.device_id.clone()));
        am.update(&txn).await?;
        txn.commit().await?;
        Ok((xp_gain, coin_gain, out.leveled_up))
    }

    pub async fn list_habits(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        include_archived: bool,
    ) -> KejianResult<Vec<habits::Model>> {
        use sea_orm::{QueryFilter, QueryOrder};
        let mut q = habits::Entity::find()
            .filter(habits::Column::OrganizationId.eq(organization_id))
            .filter(habits::Column::UserId.eq(user_id))
            .filter(habits::Column::DeletedAt.is_null());
        if !include_archived {
            q = q.filter(habits::Column::Archived.eq(false));
        }
        Ok(q.order_by_asc(habits::Column::CreatedAt).all(&self.db).await?)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_habit(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        project_id: Option<Uuid>,
        title: &str,
        kind: Option<&str>,
        cadence_rule: Option<&str>,
        difficulty: Option<&str>,
        target_time: Option<&str>,
        color: Option<&str>,
    ) -> KejianResult<habits::Model> {
        use sea_orm::ActiveModelTrait;
        let clean_title = title.trim();
        if clean_title.is_empty() {
            return Err(KejianError::BadRequest("habit title is required".into()));
        }
        let norm_kind = HabitKind::normalize(kind)?;
        let norm_cadence = normalize_cadence_rule(cadence_rule)?;
        let norm_diff = TaskDifficulty::normalize(difficulty)?;
        let norm_color = match color.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => Some(crate::timeline_colors::normalize_hex_color(c).ok_or_else(|| {
                KejianError::BadRequest("invalid habit color, expected #RRGGBB".into())
            })?),
            None => None,
        };
        if let Some(pid) = project_id
            && !self.repos().project_exists(pid, organization_id, None).await?
        {
            return Err(KejianError::BadRequest("project not found in organization".into()));
        }
        let now = Utc::now().naive_utc();
        let am = habits::ActiveModel {
            id: Set(Uuid::new_v4()),
            organization_id: Set(organization_id),
            user_id: Set(user_id),
            project_id: Set(project_id),
            title: Set(clean_title.to_string()),
            kind: Set(norm_kind),
            cadence_rule: Set(norm_cadence),
            difficulty: Set(norm_diff),
            target_time: Set(target_time.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)),
            color: Set(norm_color),
            streak: Set(0),
            best_streak: Set(0),
            positive_count: Set(0),
            negative_count: Set(0),
            archived: Set(false),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(user_id)),
            last_device_id: Set(Some(self.device_id.clone())),
        };
        Ok(am.insert(&self.db).await?)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_habit(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        habit_id: Uuid,
        title: Option<&str>,
        kind: Option<&str>,
        cadence_rule: Option<&str>,
        difficulty: Option<&str>,
        target_time: Option<Option<&str>>,
        color: Option<Option<&str>>,
        archived: Option<bool>,
    ) -> KejianResult<habits::Model> {
        use sea_orm::{ActiveModelTrait, QueryFilter};
        let habit = habits::Entity::find_by_id(habit_id)
            .filter(habits::Column::OrganizationId.eq(organization_id))
            .filter(habits::Column::UserId.eq(user_id))
            .filter(habits::Column::DeletedAt.is_null())
            .one(&self.db)
            .await?
            .ok_or_else(|| KejianError::NotFound("habit".into()))?;
        let next_ver = habit.sync_version + 1;
        let mut am: habits::ActiveModel = habit.into();
        am = am.reset_all();
        if let Some(t) = title {
            let ct = t.trim();
            if ct.is_empty() {
                return Err(KejianError::BadRequest("habit title cannot be empty".into()));
            }
            am.title = Set(ct.to_string());
        }
        if let Some(k) = kind {
            am.kind = Set(HabitKind::normalize(Some(k))?);
        }
        if let Some(c) = cadence_rule {
            am.cadence_rule = Set(normalize_cadence_rule(Some(c))?);
        }
        if let Some(d) = difficulty {
            am.difficulty = Set(TaskDifficulty::normalize(Some(d))?);
        }
        if let Some(tt) = target_time {
            am.target_time = Set(tt.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned));
        }
        if let Some(col) = color {
            let norm = match col.map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => Some(crate::timeline_colors::normalize_hex_color(s).ok_or_else(|| {
                    KejianError::BadRequest("invalid habit color, expected #RRGGBB".into())
                })?),
                None => None,
            };
            am.color = Set(norm);
        }
        if let Some(arch) = archived {
            am.archived = Set(arch);
        }
        am.updated_at = Set(Some(Utc::now().naive_utc()));
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.last_modified_by = Set(Some(user_id));
        am.last_device_id = Set(Some(self.device_id.clone()));
        Ok(am.update(&self.db).await?)
    }

    pub async fn delete_habit(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        habit_id: Uuid,
    ) -> KejianResult<()> {
        use sea_orm::{ActiveModelTrait, QueryFilter};
        let habit = habits::Entity::find_by_id(habit_id)
            .filter(habits::Column::OrganizationId.eq(organization_id))
            .filter(habits::Column::UserId.eq(user_id))
            .filter(habits::Column::DeletedAt.is_null())
            .one(&self.db)
            .await?
            .ok_or_else(|| KejianError::NotFound("habit".into()))?;
        let now = Utc::now().naive_utc();
        let next_ver = habit.sync_version + 1;
        let mut am: habits::ActiveModel = habit.into();
        am = am.reset_all();
        am.deleted_at = Set(Some(now));
        am.updated_at = Set(Some(now));
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.last_modified_by = Set(Some(user_id));
        am.last_device_id = Set(Some(self.device_id.clone()));
        am.update(&self.db).await?;
        Ok(())
    }

    /// 功课打卡（`pos` 正向加修为/青蚨，`neg` 失守按休沐护栏决定是否扣心力，`skip` 跳过保连击）。
    pub async fn checkin_habit(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        habit_id: Uuid,
        direction: &str,
        log_date: Option<NaiveDate>,
        note: Option<&str>,
    ) -> KejianResult<HabitCheckinOutcome> {
        use sea_orm::{ActiveModelTrait, QueryFilter};
        let dir = direction.trim().to_ascii_lowercase();
        if !matches!(dir.as_str(), "pos" | "neg" | "skip") {
            return Err(KejianError::BadRequest(
                "invalid direction (expected pos|neg|skip)".into(),
            ));
        }
        let date = log_date.unwrap_or_else(|| chrono::Local::now().date_naive());
        let date_str = date.format("%Y-%m-%d").to_string();
        let now = Utc::now().naive_utc();

        let txn = self.db.begin().await?;
        let habit = habits::Entity::find_by_id(habit_id)
            .filter(habits::Column::OrganizationId.eq(organization_id))
            .filter(habits::Column::UserId.eq(user_id))
            .filter(habits::Column::DeletedAt.is_null())
            .one(&txn)
            .await?
            .ok_or_else(|| KejianError::NotFound("habit".into()))?;
        let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;
        let diff = TaskDifficulty::parse(&habit.difficulty).unwrap_or(TaskDifficulty::Normal);

        let (dxp, dhp, dcoins) = if prof.enabled {
            gamification::delta_for_habit_checkin(diff, &dir, prof.forgiving_mode)
        } else {
            (0, 0, 0)
        };

        let log = habit_logs::ActiveModel {
            id: Set(Uuid::new_v4()),
            organization_id: Set(organization_id),
            habit_id: Set(habit.id),
            user_id: Set(user_id),
            log_date: Set(date_str.clone()),
            direction: Set(dir.clone()),
            delta_xp: Set(dxp),
            delta_hp: Set(dhp),
            delta_coins: Set(dcoins),
            note: Set(note.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(user_id)),
            last_device_id: Set(Some(self.device_id.clone())),
        }
        .insert(&txn)
        .await?;

        let mut pos_cnt = habit.positive_count;
        let mut neg_cnt = habit.negative_count;
        let mut streak = habit.streak;
        let mut best_streak = habit.best_streak;

        if dir == "pos" {
            pos_cnt += 1;
            // 同日仅推进一次连续天数，重复正向打卡仍可累积次数与奖励
            let prior_pos_today = habit_logs::Entity::find()
                .filter(habit_logs::Column::OrganizationId.eq(organization_id))
                .filter(habit_logs::Column::HabitId.eq(habit.id))
                .filter(habit_logs::Column::LogDate.eq(&date_str))
                .filter(habit_logs::Column::Direction.eq("pos"))
                .filter(habit_logs::Column::Id.ne(log.id))
                .filter(habit_logs::Column::DeletedAt.is_null())
                .all(&txn)
                .await?;
            if prior_pos_today.is_empty() {
                streak += 1;
                best_streak = best_streak.max(streak);
            }
        } else if dir == "neg" {
            neg_cnt += 1;
            if !prof.forgiving_mode && habit.kind == "both" {
                streak = 0;
            }
        }

        let next_hv = habit.sync_version + 1;
        let mut ham: habits::ActiveModel = habit.into();
        ham = ham.reset_all();
        ham.positive_count = Set(pos_cnt);
        ham.negative_count = Set(neg_cnt);
        ham.streak = Set(streak);
        ham.best_streak = Set(best_streak);
        ham.updated_at = Set(Some(now));
        ham.sync_seq = Set(0);
        ham.sync_version = Set(next_hv);
        ham.last_modified_by = Set(Some(user_id));
        ham.last_device_id = Set(Some(self.device_id.clone()));
        let saved_habit = ham.update(&txn).await?;

        let out = gamification::apply_xp_and_hp(
            prof.level,
            prof.xp,
            prof.hp,
            prof.max_hp,
            prof.coins,
            dxp,
            dhp,
            dcoins,
        );
        let next_pv = prof.sync_version + 1;
        let mut pam: gamification_profiles::ActiveModel = prof.into();
        pam = pam.reset_all();
        pam.level = Set(out.level);
        pam.xp = Set(out.xp);
        pam.hp = Set(out.hp);
        pam.coins = Set(out.coins);
        pam.updated_at = Set(Some(now));
        pam.sync_seq = Set(0);
        pam.sync_version = Set(next_pv);
        pam.last_modified_by = Set(Some(user_id));
        pam.last_device_id = Set(Some(self.device_id.clone()));
        let saved_prof = pam.update(&txn).await?;

        txn.commit().await?;
        Ok(HabitCheckinOutcome {
            habit: saved_habit,
            log,
            profile: saved_prof,
            leveled_up: out.leveled_up,
            hp_reset: out.hp_reset,
        })
    }

    pub async fn list_habit_logs_since(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        since_date: &str,
    ) -> KejianResult<Vec<habit_logs::Model>> {
        use sea_orm::{QueryFilter, QueryOrder};
        Ok(habit_logs::Entity::find()
            .filter(habit_logs::Column::OrganizationId.eq(organization_id))
            .filter(habit_logs::Column::UserId.eq(user_id))
            .filter(habit_logs::Column::LogDate.gte(since_date))
            .filter(habit_logs::Column::DeletedAt.is_null())
            .order_by_asc(habit_logs::Column::LogDate)
            .all(&self.db)
            .await?)
    }

    /// 幂等每日功课结算（最多回看 3 天，尊重 `forgiving_mode` 休沐模式与 `streak_freeze_count`）。
    pub async fn settle_missed_habits_if_needed(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        today: NaiveDate,
    ) -> KejianResult<SettledHabitsSummary> {
        use sea_orm::{ActiveModelTrait, QueryFilter};
        let today_str = today.format("%Y-%m-%d").to_string();
        let now = Utc::now().naive_utc();
        let txn = self.db.begin().await?;
        let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;

        if let Some(ref last_str) = prof.last_settled_date
            && last_str.as_str() >= today_str.as_str()
        {
            txn.commit().await?;
            return Ok(SettledHabitsSummary::default());
        }

        // 首次初始化只落水位线，绝不误扣心力
        let Some(last_date) = prof
            .last_settled_date
            .as_deref()
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        else {
            let next_pv = prof.sync_version + 1;
            let mut pam: gamification_profiles::ActiveModel = prof.into();
            pam = pam.reset_all();
            pam.last_settled_date = Set(Some(today_str));
            pam.updated_at = Set(Some(now));
            pam.sync_seq = Set(0);
            pam.sync_version = Set(next_pv);
            pam.update(&txn).await?;
            txn.commit().await?;
            return Ok(SettledHabitsSummary::default());
        };

        let start_date = last_date.max(today - chrono::Duration::days(3));
        let mut summary = SettledHabitsSummary::default();
        let all_habits = habits::Entity::find()
            .filter(habits::Column::OrganizationId.eq(organization_id))
            .filter(habits::Column::UserId.eq(user_id))
            .filter(habits::Column::Archived.eq(false))
            .filter(habits::Column::DeletedAt.is_null())
            .all(&txn)
            .await?;

        let start_str = start_date.format("%Y-%m-%d").to_string();
        let recent_logs = habit_logs::Entity::find()
            .filter(habit_logs::Column::OrganizationId.eq(organization_id))
            .filter(habit_logs::Column::UserId.eq(user_id))
            .filter(habit_logs::Column::LogDate.gte(&start_str))
            .filter(habit_logs::Column::DeletedAt.is_null())
            .all(&txn)
            .await?;

        let mut hp = prof.hp;
        let mut xp = prof.xp;
        let mut level = prof.level;
        let mut coins = prof.coins;
        let mut freeze = prof.streak_freeze_count;
        let mut reset_habits: std::collections::HashSet<Uuid> = std::collections::HashSet::new();

        let mut d = start_date;
        while d < today {
            let d_str = d.format("%Y-%m-%d").to_string();
            for h in &all_habits {
                if h.kind == "negative" || h.cadence_rule == "free" {
                    continue;
                }
                let created_date = h.created_at.map(|c| c.date());
                if let Some(cd) = created_date
                    && cd > d
                {
                    continue;
                }
                let due = RecurrenceRule::parse(&h.cadence_rule)
                    .map(|r| r.is_due_on(d))
                    .unwrap_or(true);
                if !due {
                    continue;
                }
                let done = recent_logs
                    .iter()
                    .any(|l| l.habit_id == h.id && l.log_date == d_str && matches!(l.direction.as_str(), "pos" | "skip"));
                if done {
                    continue;
                }
                summary.missed_count += 1;
                if prof.forgiving_mode || !prof.enabled {
                    summary.forgiven_count += 1;
                } else if freeze > 0 {
                    freeze -= 1;
                    summary.freezes_used += 1;
                } else {
                    let diff = TaskDifficulty::parse(&h.difficulty).unwrap_or(TaskDifficulty::Normal);
                    let (_, _, hp_pen) = diff.multiplier();
                    let out = gamification::apply_xp_and_hp(
                        level,
                        xp,
                        hp,
                        prof.max_hp,
                        coins,
                        0,
                        -hp_pen,
                        0,
                    );
                    level = out.level;
                    xp = out.xp;
                    hp = out.hp;
                    coins = out.coins;
                    summary.hp_lost += hp_pen;
                    if h.streak > 0 && reset_habits.insert(h.id) {
                        let next_hv = h.sync_version + 1;
                        let mut ham: habits::ActiveModel = h.clone().into();
                        ham = ham.reset_all();
                        ham.streak = Set(0);
                        ham.updated_at = Set(Some(now));
                        ham.sync_seq = Set(0);
                        ham.sync_version = Set(next_hv);
                        ham.update(&txn).await?;
                    }
                }
            }
            d += chrono::Duration::days(1);
        }

        let next_pv = prof.sync_version + 1;
        let mut pam: gamification_profiles::ActiveModel = prof.into();
        pam = pam.reset_all();
        pam.level = Set(level);
        pam.xp = Set(xp);
        pam.hp = Set(hp);
        pam.coins = Set(coins);
        pam.streak_freeze_count = Set(freeze);
        pam.last_settled_date = Set(Some(today_str));
        pam.updated_at = Set(Some(now));
        pam.sync_seq = Set(0);
        pam.sync_version = Set(next_pv);
        pam.update(&txn).await?;
        txn.commit().await?;
        Ok(summary)
    }

    pub async fn list_rewards(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        include_archived: bool,
    ) -> KejianResult<Vec<rewards::Model>> {
        use sea_orm::{QueryFilter, QueryOrder};
        let mut q = rewards::Entity::find()
            .filter(rewards::Column::OrganizationId.eq(organization_id))
            .filter(rewards::Column::UserId.eq(user_id))
            .filter(rewards::Column::DeletedAt.is_null());
        if !include_archived {
            q = q.filter(rewards::Column::Archived.eq(false));
        }
        Ok(q.order_by_asc(rewards::Column::CostCoins).all(&self.db).await?)
    }

    pub async fn create_reward(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        title: &str,
        description: Option<&str>,
        cost_coins: i32,
        color: Option<&str>,
    ) -> KejianResult<rewards::Model> {
        use sea_orm::ActiveModelTrait;
        let clean = title.trim();
        if clean.is_empty() {
            return Err(KejianError::BadRequest("reward title is required".into()));
        }
        let cost = cost_coins.clamp(1, 100_000);
        let norm_color = match color.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => Some(crate::timeline_colors::normalize_hex_color(c).ok_or_else(|| {
                KejianError::BadRequest("invalid reward color, expected #RRGGBB".into())
            })?),
            None => None,
        };
        let now = Utc::now().naive_utc();
        let am = rewards::ActiveModel {
            id: Set(Uuid::new_v4()),
            organization_id: Set(organization_id),
            user_id: Set(user_id),
            title: Set(clean.to_string()),
            description: Set(description.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)),
            cost_coins: Set(cost),
            redeemed_count: Set(0),
            color: Set(norm_color),
            archived: Set(false),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(Some(user_id)),
            last_device_id: Set(Some(self.device_id.clone())),
        };
        Ok(am.insert(&self.db).await?)
    }

    pub async fn delete_reward(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        reward_id: Uuid,
    ) -> KejianResult<()> {
        use sea_orm::{ActiveModelTrait, QueryFilter};
        let reward = rewards::Entity::find_by_id(reward_id)
            .filter(rewards::Column::OrganizationId.eq(organization_id))
            .filter(rewards::Column::UserId.eq(user_id))
            .filter(rewards::Column::DeletedAt.is_null())
            .one(&self.db)
            .await?
            .ok_or_else(|| KejianError::NotFound("reward".into()))?;
        let now = Utc::now().naive_utc();
        let next_ver = reward.sync_version + 1;
        let mut am: rewards::ActiveModel = reward.into();
        am = am.reset_all();
        am.deleted_at = Set(Some(now));
        am.updated_at = Set(Some(now));
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.last_modified_by = Set(Some(user_id));
        am.last_device_id = Set(Some(self.device_id.clone()));
        am.update(&self.db).await?;
        Ok(())
    }

    pub async fn redeem_reward(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        reward_id: Uuid,
    ) -> KejianResult<(rewards::Model, gamification_profiles::Model)> {
        use sea_orm::{ActiveModelTrait, QueryFilter};
        let now = Utc::now().naive_utc();
        let txn = self.db.begin().await?;
        let reward = rewards::Entity::find_by_id(reward_id)
            .filter(rewards::Column::OrganizationId.eq(organization_id))
            .filter(rewards::Column::UserId.eq(user_id))
            .filter(rewards::Column::DeletedAt.is_null())
            .one(&txn)
            .await?
            .ok_or_else(|| KejianError::NotFound("reward".into()))?;
        let prof = ensure_profile_on(&txn, organization_id, user_id, &self.device_id).await?;
        if prof.coins < reward.cost_coins {
            return Err(KejianError::BadRequest(format!(
                "青蚨不足：当前 {} 枚，需要 {} 枚",
                prof.coins, reward.cost_coins
            )));
        }
        let next_pv = prof.sync_version + 1;
        let mut pam: gamification_profiles::ActiveModel = prof.into();
        let remain = *pam.coins.as_ref() - reward.cost_coins;
        pam = pam.reset_all();
        pam.coins = Set(remain);
        pam.updated_at = Set(Some(now));
        pam.sync_seq = Set(0);
        pam.sync_version = Set(next_pv);
        pam.last_modified_by = Set(Some(user_id));
        pam.last_device_id = Set(Some(self.device_id.clone()));
        let saved_prof = pam.update(&txn).await?;

        let next_rv = reward.sync_version + 1;
        let next_cnt = reward.redeemed_count + 1;
        let mut ram: rewards::ActiveModel = reward.into();
        ram = ram.reset_all();
        ram.redeemed_count = Set(next_cnt);
        ram.updated_at = Set(Some(now));
        ram.sync_seq = Set(0);
        ram.sync_version = Set(next_rv);
        ram.last_modified_by = Set(Some(user_id));
        ram.last_device_id = Set(Some(self.device_id.clone()));
        let saved_reward = ram.update(&txn).await?;

        txn.commit().await?;
        Ok((saved_reward, saved_prof))
    }

    /// 原子落库 AI/离线生成的游戏化目标规划（重复任务 + 功课 + 雅赏）。
    pub async fn apply_gamified_plan(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        project_id: Option<Uuid>,
        draft: &GamifiedPlanDraft,
    ) -> KejianResult<AppliedPlanOutcome> {
        use sea_orm::ActiveModelTrait;
        if let Some(pid) = project_id
            && !self.repos().project_exists(pid, organization_id, None).await?
        {
            return Err(KejianError::BadRequest("project not found in organization".into()));
        }
        let now = Utc::now().naive_utc();
        let today = chrono::Local::now().date_naive();
        let txn = self.db.begin().await?;
        let mut out = AppliedPlanOutcome::default();

        for tk in &draft.tasks {
            if !tk.selected || tk.title.trim().is_empty() {
                continue;
            }
            let rule = recurrence::normalize_recurrence_rule(tk.recurrence_rule.as_deref())?;
            let diff = TaskDifficulty::normalize(Some(&tk.difficulty))?;
            let title = unique_recurring_title(&txn, organization_id, project_id, tk.title.trim(), today)
                .await?;
            let est = tk.estimate_minutes.clamp(5, 480);
            let due = today
                .and_hms_opt(10, 0, 0)
                .map(|ndt| chrono::DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
            tasks::ActiveModel {
                id: Set(Uuid::new_v4()),
                name: Set(title),
                project_id: Set(project_id),
                organization_id: Set(organization_id),
                estimated_time: Set(Some(i64::from(est) * 60)),
                estimate_minutes: Set(Some(est)),
                remaining_minutes: Set(Some(est)),
                priority: Set(500),
                due_at: Set(due),
                recurrence_rule: Set(rule),
                difficulty: Set(diff),
                status: Set(crate::enums::TaskStatus::Todo.as_str().into()),
                done_at: Set(None),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                last_modified_by: Set(Some(user_id)),
                last_device_id: Set(Some(self.device_id.clone())),
                ..Default::default()
            }
            .insert(&txn)
            .await?;
            out.tasks_created += 1;
        }

        for hb in &draft.habits {
            if !hb.selected || hb.title.trim().is_empty() {
                continue;
            }
            let kind = HabitKind::normalize(Some(&hb.kind))?;
            let cadence = normalize_cadence_rule(Some(&hb.cadence_rule))?;
            let diff = TaskDifficulty::normalize(Some(&hb.difficulty))?;
            habits::ActiveModel {
                id: Set(Uuid::new_v4()),
                organization_id: Set(organization_id),
                user_id: Set(user_id),
                project_id: Set(project_id),
                title: Set(hb.title.trim().to_string()),
                kind: Set(kind),
                cadence_rule: Set(cadence),
                difficulty: Set(diff),
                target_time: Set(None),
                color: Set(None),
                streak: Set(0),
                best_streak: Set(0),
                positive_count: Set(0),
                negative_count: Set(0),
                archived: Set(false),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(user_id)),
                last_device_id: Set(Some(self.device_id.clone())),
            }
            .insert(&txn)
            .await?;
            out.habits_created += 1;
        }

        for rw in &draft.rewards {
            if !rw.selected || rw.title.trim().is_empty() {
                continue;
            }
            rewards::ActiveModel {
                id: Set(Uuid::new_v4()),
                organization_id: Set(organization_id),
                user_id: Set(user_id),
                title: Set(rw.title.trim().to_string()),
                description: Set(if rw.description.trim().is_empty() {
                    None
                } else {
                    Some(rw.description.trim().to_string())
                }),
                cost_coins: Set(rw.cost_coins.clamp(1, 100_000)),
                redeemed_count: Set(0),
                color: Set(None),
                archived: Set(false),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(user_id)),
                last_device_id: Set(Some(self.device_id.clone())),
            }
            .insert(&txn)
            .await?;
            out.rewards_created += 1;
        }

        txn.commit().await?;
        Ok(out)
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

    /// 本地作用域设置键：用户是否已显式手动选择过币种（未手动选择时可随系统语言自动修正默认 `EUR`）。
    pub const ORG_CURRENCY_CUSTOMIZED_KEY: &str = "org.currency_customized";

    /// 更新工作空间默认币种，并记录是否由用户显式手动指定。
    pub async fn set_org_currency(
        &self,
        organization_id: Uuid,
        currency: &str,
        customized: bool,
    ) -> KejianResult<organizations::Model> {
        let code = currency.trim().to_ascii_uppercase();
        if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(KejianError::BadRequest(format!("无效币种代码：{currency}")));
        }
        let org = self.repos().find_organization(organization_id).await?;
        let mut active: organizations::ActiveModel = org.into();
        active = active.reset_all();
        active.currency = Set(code);
        active.currency_format = Set("symbol-before".into());
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        use sea_orm::ActiveModelTrait;
        let updated = active.update(&self.db).await?;
        self.repos()
            .upsert_setting(
                organization_id,
                "local",
                Self::ORG_CURRENCY_CUSTOMIZED_KEY,
                serde_json::json!(customized),
                None,
                Some(self.device_id()),
            )
            .await?;
        Ok(updated)
    }

    /// 单机免登录引导（D2：纯单机开箱即用）：注册本地用户（**直接置位
    /// `email_verified_at`**——本地无邮件验证流程，不置位则
    /// `authenticate_bearer` 会 403，审查项 #2）+ 其默认本地组织。
    /// 幂等：email 已存在时返回既有用户与其 personal 组织，并自动平滑修复旧版遗留的
    /// `'s Organization` 名称与未手动修改过的默认 `EUR` 币种。
    pub async fn bootstrap_local_user_with_locale(
        &self,
        name: &str,
        email: &str,
        password: &str,
        preferred_currency: Option<&str>,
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
        let mut org = orgs
            .iter()
            .find(|(_, o)| o.personal_team)
            .map(|(_, o)| o.clone())
            .or(first)
            .ok_or_else(|| KejianError::Internal("bootstrap: no organization".into()))?;

        if org.personal_team {
            let target_cur = preferred_currency
                .map(|c| c.trim().to_ascii_uppercase())
                .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_alphabetic()))
                .unwrap_or_else(|| crate::permissions::default_currency_for_env_locale().to_string());

            let stripped_name = org.name.strip_suffix("'s Organization").map(|prefix| {
                let trimmed = prefix.trim();
                if trimmed.is_empty() {
                    "个人空间".to_string()
                } else {
                    trimmed.to_string()
                }
            });

            let customized = crate::entities::settings::Entity::find()
                .filter(crate::entities::settings::Column::OrganizationId.eq(org.id))
                .filter(crate::entities::settings::Column::Scope.eq("local"))
                .filter(crate::entities::settings::Column::Key.eq(Self::ORG_CURRENCY_CUSTOMIZED_KEY))
                .filter(crate::entities::settings::Column::DeletedAt.is_null())
                .one(self.db())
                .await?
                .and_then(|s| s.value_json.as_bool())
                .unwrap_or(false);

            let needs_currency_fix = org.currency == "EUR" && target_cur != "EUR" && !customized;
            if stripped_name.is_some() || needs_currency_fix {
                let mut active: organizations::ActiveModel = org.clone().into();
                active = active.reset_all();
                if let Some(new_name) = stripped_name {
                    active.name = Set(new_name);
                }
                if needs_currency_fix {
                    active.currency = Set(target_cur);
                    active.currency_format = Set("symbol-before".into());
                }
                active.updated_at = Set(Some(Utc::now().naive_utc()));
                use sea_orm::ActiveModelTrait;
                org = active.update(&self.db).await?;
            }
        }
        Ok((user, org))
    }

    /// 单机免登录引导（使用环境变量语言推断默认币种）。
    pub async fn bootstrap_local_user(
        &self,
        name: &str,
        email: &str,
        password: &str,
    ) -> KejianResult<(users::Model, organizations::Model)> {
        self.bootstrap_local_user_with_locale(name, email, password, None)
            .await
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
    let rest = file_name.strip_prefix("kejian-")?;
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

/// 在 `<db_parent>/backups/kejian-YYYY-MM-DD.sqlite` 创建指定日期的原子热备份，并裁剪旧备份。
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
            } else if name.starts_with("kejian-") && name.contains(".sqlite.tmp.") {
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
        let tmp = TempDirGuard::new("kejian-wal");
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

        let cs_row = backend
            .db()
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA cache_size;",
            ))
            .await
            .expect("cache_size query")
            .expect("cache_size row");
        let cache_size: i64 = cs_row.try_get_by_index(0).expect("cache_size i64");
        assert_eq!(cache_size, -64000);

        let ts_row = backend
            .db()
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "PRAGMA temp_store;",
            ))
            .await
            .expect("temp_store query")
            .expect("temp_store row");
        let temp_store: i64 = ts_row.try_get_by_index(0).expect("temp_store i64");
        assert_eq!(temp_store, 2, "temp_store must be MEMORY (2)");
    }

    #[tokio::test]
    async fn daily_backup_creates_valid_snapshot_is_idempotent_and_prunes() {
        let tmp = TempDirGuard::new("kejian-backup");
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
            std::fs::write(backup_dir.join(format!("kejian-{d}.sqlite")), b"old").expect("seed old");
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

        // 仅保留最新 2 份：新创建的 kejian-12-04 与次新的 kejian-12-03
        assert!(backup_dir.join("kejian-2026-12-04.sqlite").exists());
        assert!(backup_dir.join("kejian-2026-12-03.sqlite").exists());
        assert!(!backup_dir.join("kejian-2026-12-02.sqlite").exists());
        assert!(!backup_dir.join("kejian-2026-12-01.sqlite").exists());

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

/// 完成任务后的联动结果（重复任务下一期 + 国风修为/青蚨结算）。
#[derive(Debug, Clone)]
pub struct TaskCompletionOutcome {
    pub task: tasks::Model,
    pub spawned_task: Option<tasks::Model>,
    pub delta_xp: i32,
    pub delta_coins: i32,
    pub leveled_up: i32,
    pub new_level: Option<i32>,
}

/// 功课打卡结果。
#[derive(Debug, Clone)]
pub struct HabitCheckinOutcome {
    pub habit: habits::Model,
    pub log: habit_logs::Model,
    pub profile: gamification_profiles::Model,
    pub leveled_up: i32,
    pub hp_reset: bool,
}

/// 每日功课漏打卡结算摘要。
#[derive(Debug, Clone, Default)]
pub struct SettledHabitsSummary {
    pub missed_count: i32,
    pub forgiven_count: i32,
    pub freezes_used: i32,
    pub hp_lost: i32,
}

/// AI/离线目标规划批量落库统计。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AppliedPlanOutcome {
    pub tasks_created: usize,
    pub habits_created: usize,
    pub rewards_created: usize,
}

fn normalize_cadence_rule(raw: Option<&str>) -> KejianResult<String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("daily".into()),
        Some(s) if s.eq_ignore_ascii_case("free") => Ok("free".into()),
        Some(s) => recurrence::normalize_recurrence_rule(Some(s))?
            .ok_or_else(|| KejianError::BadRequest("invalid cadence_rule".into())),
    }
}

fn strip_trailing_date_suffix(title: &str) -> &str {
    let t = title.trim();
    if let Some(open) = t.rfind(" (")
        && t.ends_with(')')
    {
        let inner = &t[open + 2..t.len() - 1];
        if inner.len() == 10 && NaiveDate::parse_from_str(inner, "%Y-%m-%d").is_ok() {
            return t[..open].trim_end();
        }
    }
    t
}

async fn unique_recurring_title<C: sea_orm::ConnectionTrait>(
    conn: &C,
    organization_id: Uuid,
    project_id: Option<Uuid>,
    base: &str,
    next_date: NaiveDate,
) -> KejianResult<String> {
    let candidate = format!("{base} ({})", next_date.format("%Y-%m-%d"));
    let check_name = |name: &str| {
        let mut q = tasks::Entity::find()
            .filter(tasks::Column::OrganizationId.eq(organization_id))
            .filter(tasks::Column::Name.eq(name))
            .filter(tasks::Column::DeletedAt.is_null());
        q = match project_id {
            Some(pid) => q.filter(tasks::Column::ProjectId.eq(pid)),
            None => q.filter(tasks::Column::ProjectId.is_null()),
        };
        q
    };
    if check_name(base).one(conn).await?.is_none() {
        return Ok(base.to_string());
    }
    if check_name(&candidate).one(conn).await?.is_none() {
        return Ok(candidate);
    }
    for n in 2..=99 {
        let numbered = format!("{candidate} #{n}");
        if check_name(&numbered).one(conn).await?.is_none() {
            return Ok(numbered);
        }
    }
    Ok(format!("{candidate} #{}", Uuid::new_v4().simple()))
}

async fn ensure_profile_on<C: sea_orm::ConnectionTrait>(
    conn: &C,
    organization_id: Uuid,
    user_id: Uuid,
    device_id: &str,
) -> KejianResult<gamification_profiles::Model> {
    use sea_orm::ActiveModelTrait;
    if let Some(existing) = gamification_profiles::Entity::find()
        .filter(gamification_profiles::Column::OrganizationId.eq(organization_id))
        .filter(gamification_profiles::Column::UserId.eq(user_id))
        .one(conn)
        .await?
    {
        if existing.deleted_at.is_none() {
            return Ok(existing);
        }
        let next_ver = existing.sync_version + 1;
        let mut am: gamification_profiles::ActiveModel = existing.into();
        am = am.reset_all();
        am.deleted_at = Set(None);
        am.updated_at = Set(Some(Utc::now().naive_utc()));
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        return Ok(am.update(conn).await?);
    }
    let now = Utc::now().naive_utc();
    let am = gamification_profiles::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(organization_id),
        user_id: Set(user_id),
        enabled: Set(true),
        forgiving_mode: Set(false),
        level: Set(1),
        xp: Set(0),
        hp: Set(50),
        max_hp: Set(50),
        coins: Set(0),
        total_focus_xp_minutes: Set(0),
        streak_freeze_count: Set(1),
        last_settled_date: Set(None),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(user_id)),
        last_device_id: Set(Some(device_id.to_string())),
    };
    match am.insert(conn).await {
        Ok(model) => Ok(model),
        Err(insert_err) => {
            // 并发首次初始化撞 (org_id, user_id) 唯一键时安全重查返回已建档案
            gamification_profiles::Entity::find()
                .filter(gamification_profiles::Column::OrganizationId.eq(organization_id))
                .filter(gamification_profiles::Column::UserId.eq(user_id))
                .one(conn)
                .await?
                .ok_or_else(|| insert_err.into())
        }
    }
}

#[cfg(test)]
mod gamification_backend_tests {
    use super::*;
    use crate::enums::TaskStatus;

    #[tokio::test]
    async fn recurring_task_spawns_next_and_awards_xp_coins() {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (user, org) = backend
            .bootstrap_local_user("Rec", "rec@example.com", "pw123456")
            .await
            .unwrap();
        let task = backend
            .create_task_with_gamification(
                org.id,
                "每日写周报",
                None,
                None,
                Some(30),
                TaskStatus::Todo,
                500,
                None,
                None,
                Some("daily"),
                Some("hard"),
            )
            .await
            .unwrap();
        let out = backend
            .complete_task_with_gamification(org.id, user.id, task.id, TaskStatus::Done)
            .await
            .unwrap();
        assert_eq!(out.task.status_enum(), TaskStatus::Done);
        assert_eq!(out.delta_xp, 24);
        assert_eq!(out.delta_coins, 10);
        let spawned = out.spawned_task.expect("recurring task must spawn next");
        assert!(spawned.name.starts_with("每日写周报"));
        assert_eq!(spawned.recurrence_rule.as_deref(), Some("daily"));
        assert_eq!(spawned.difficulty, "hard");
        assert_eq!(spawned.status_enum(), TaskStatus::Todo);
    }

    #[tokio::test]
    async fn habits_forgiving_settlement_rewards_and_plan_apply() {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (user, org) = backend
            .bootstrap_local_user("Gam", "gam@example.com", "pw123456")
            .await
            .unwrap();

        let h = backend
            .create_habit(
                org.id,
                user.id,
                None,
                "晨读",
                Some("positive"),
                Some("daily"),
                Some("normal"),
                Some("07:30"),
                None,
            )
            .await
            .unwrap();
        let ck = backend
            .checkin_habit(org.id, user.id, h.id, "pos", None, None)
            .await
            .unwrap();
        assert_eq!(ck.habit.streak, 1);
        assert_eq!(ck.profile.xp, 14);
        assert_eq!(ck.profile.coins, 5);

        let rw = backend
            .create_reward(org.id, user.id, "清茶一杯", Some("休憩"), 5, None)
            .await
            .unwrap();
        let (rw_after, prof_after) = backend.redeem_reward(org.id, user.id, rw.id).await.unwrap();
        assert_eq!(rw_after.redeemed_count, 1);
        assert_eq!(prof_after.coins, 0);
        assert!(backend.redeem_reward(org.id, user.id, rw.id).await.is_err());

        // 专注 30 分钟奖励一次 25m 阈值（15 XP / 6 青蚨）
        let t0 = chrono::Utc::now().naive_utc();
        let (fxp, fcoins, _) = backend
            .award_focus_for_entry(org.id, user.id, t0, t0 + chrono::Duration::minutes(30))
            .await
            .unwrap();
        assert_eq!((fxp, fcoins), (15, 6));

        // 休沐模式下漏打卡不扣心力
        backend
            .update_gamification_settings(org.id, user.id, Some(true), Some(true))
            .await
            .unwrap();
        let yesterday = chrono::Local::now().date_naive() - chrono::Duration::days(1);
        let prof = backend
            .get_or_create_gamification_profile(org.id, user.id)
            .await
            .unwrap();
        let mut pam: gamification_profiles::ActiveModel = prof.into();
        pam = pam.reset_all();
        pam.last_settled_date = Set(Some(yesterday.format("%Y-%m-%d").to_string()));
        use sea_orm::ActiveModelTrait;
        pam.update(backend.db()).await.unwrap();
        let settled = backend
            .settle_missed_habits_if_needed(org.id, user.id, chrono::Local::now().date_naive())
            .await
            .unwrap();
        assert_eq!(settled.hp_lost, 0);

        // AI 离线方案原子落库
        let draft = gamification::generate_local_gamified_plan("学习 Rust 异步");
        let applied = backend
            .apply_gamified_plan(org.id, user.id, None, &draft)
            .await
            .unwrap();
        assert!(applied.tasks_created >= 1);
        assert!(applied.habits_created >= 2);
        assert!(applied.rewards_created >= 1);
    }
}
