//! [`SjglBackend`] 统一门面（范式参考 `rumi-ocr/core/src/backend.rs`）。
//!
//! 持有 `DatabaseConnection`，向 `sjgl-server`（HTTP 薄适配）、`sjgl-ui`
//!（桌面）、`sjgl-ai`（工具执行）、`sjgl-cli` 暴露**领域服务方法**：组织/
//! 成员/项目/任务/工时/标签/报表 + 并行计时策略 + 依赖 DAG + 双口径聚合 +
//! change_log 写入。本 crate 不依赖 axum——HTTP 语义在 server crate 装配。

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, Set};
use sea_orm_migration::MigratorTrait;
use uuid::Uuid;

use crate::aggregation::{AggregatedEntry, DualAggregatedEntry};
use crate::db_enums::WeekdayEnum;
use crate::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use crate::entities::{organizations, task_dependencies, tasks, time_entries, users};
use crate::error::{SjglError, SjglResult};
use crate::repository::Repositories;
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

pub struct SjglBackend {
    db: DatabaseConnection,
    device_id: String,
}

impl SjglBackend {
    pub fn new(db: DatabaseConnection, device_id: &str) -> Self {
        SjglBackend {
            db,
            device_id: device_id.to_string(),
        }
    }

    /// 连接 + 迁移到最新（本地 SQLite / PostgreSQL 同一路径）。
    pub async fn connect(database_url: &str, device_id: &str) -> SjglResult<Self> {
        let mut opts = sea_orm::ConnectOptions::new(database_url.to_string());
        opts.max_connections(5).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await?;
        crate::migration::Migrator::up(&db, None).await?;
        Ok(SjglBackend::new(db, device_id))
    }

    /// 内存库（测试用）。
    pub async fn connect_memory() -> SjglResult<Self> {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1).sqlx_logging(false);
        let db = sea_orm::Database::connect(opts).await?;
        crate::migration::Migrator::up(&db, None).await?;
        Ok(SjglBackend::new(
            db,
            &format!("device-{}", Uuid::new_v4().simple()),
        ))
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

    pub async fn timer_policy(&self, organization_id: Uuid) -> SjglResult<TimerPolicy> {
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
    ) -> SjglResult<time_entries::Model> {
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
    ) -> SjglResult<time_entries::Model> {
        let entry = self
            .repos()
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| SjglError::NotFound("time entry".into()))?;
        if entry.end_.is_some() {
            return Err(SjglError::PolicyDenied(
                "time_entry_can_not_be_restarted".into(),
            ));
        }
        let end = end.unwrap_or_else(Utc::now);
        if end.naive_utc() < entry.start {
            return Err(SjglError::BadRequest("end must be after start".into()));
        }
        let mut active: time_entries::ActiveModel = entry.into();
        active = active.reset_all();
        active.end_ = Set(Some(end.naive_utc()));
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        let updated = self.repos().time_entry_update(active).await?;
        self.repos()
            .recalc_spent_time(updated.project_id, updated.task_id)
            .await?;
        self.log_entity_change(
            updated.organization_id,
            "time_entry",
            updated.id,
            "upsert",
            0,
            None,
        )
        .await?;
        Ok(updated)
    }

    /// 成员的运行中计时器（并行模式可多个）+ 时间轴 lane 归并。
    pub async fn running_timers_with_lanes(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
    ) -> SjglResult<(Vec<time_entries::Model>, std::collections::BTreeMap<Uuid, usize>)> {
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
    ) -> SjglResult<time_entries::Model> {
        let repos = self.repos();

        if let Some(end) = end
            && end < start
        {
            return Err(SjglError::BadRequest("end must be after start".into()));
        }

        // 归属校验。
        repos
            .find_member_in_org(member_id, organization_id)
            .await?
            .ok_or_else(|| SjglError::BadRequest("member not found in organization".into()))?;
        if let Some(project_id) = project_id
            && !repos.project_exists(project_id, organization_id, None).await?
        {
            return Err(SjglError::BadRequest("project not found in organization".into()));
        }
        if let Some(task_id) = task_id {
            let task = repos
                .task_find_in_org(task_id, organization_id)
                .await?
                .ok_or_else(|| SjglError::BadRequest("task not found in organization".into()))?;
            if let Some(project_id) = project_id
                && task.project_id != Some(project_id)
            {
                return Err(SjglError::BadRequest(
                    "task does not belong to the given project".into(),
                ));
            }
        }
        if !repos.tags_exist_in_org(&tags, organization_id).await? {
            return Err(SjglError::BadRequest("tags not found in organization".into()));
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
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        };
        active.apply_saving_rules();
        let entry = repos.insert_time_entry(active).await?;
        repos
            .recalc_spent_time(entry.project_id, entry.task_id)
            .await?;
        self.log_entity_change(organization_id, "time_entry", entry.id, "upsert", 0, None)
            .await?;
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
    ) -> SjglResult<time_entries::Model> {
        let repos = self.repos();
        let entry = repos
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| SjglError::NotFound("time entry".into()))?;

        // restart 守卫：完成条目不允许清空 end。
        if let Some(None) = end
            && entry.end_.is_some()
        {
            return Err(SjglError::PolicyDenied(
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
            return Err(SjglError::BadRequest("end must be after start".into()));
        }

        // type 变更合法性（solidtime：break 需组织开启 breaks_enabled）。
        let resulting_type = match type_.as_deref() {
            Some("break") => crate::db_enums::TimeEntryType::Break,
            Some("work") | None => crate::db_enums::TimeEntryType::Work,
            Some(_) => {
                return Err(SjglError::BadRequest("type is invalid".into()));
            }
        };
        if resulting_type == crate::db_enums::TimeEntryType::Break
            && entry.type_enum() != crate::db_enums::TimeEntryType::Break
        {
            let org = repos.find_organization(organization_id).await?;
            if !org.breaks_enabled {
                return Err(SjglError::BadRequest(
                    "Breaks are disabled for this organization.".into(),
                ));
            }
        }

        let new_member = member_id.unwrap_or(entry.member_id);
        if member_id.is_some() {
            repos
                .find_member_in_org(new_member, organization_id)
                .await?
                .ok_or_else(|| SjglError::BadRequest("member not found in organization".into()))?;
        }
        let new_project = match project_id {
            Some(Some(pid)) => {
                if !repos.project_exists(pid, organization_id, None).await? {
                    return Err(SjglError::BadRequest(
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
                        SjglError::BadRequest("task not found in organization".into())
                    })?;
                if let Some(pid) = new_project
                    && task.project_id != Some(pid)
                {
                    return Err(SjglError::BadRequest(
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
            return Err(SjglError::BadRequest("tags not found in organization".into()));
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
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        active.apply_saving_rules();
        let updated = repos.time_entry_update(active).await?;
        repos
            .recalc_spent_time(entry.project_id, entry.task_id)
            .await?;
        repos
            .recalc_spent_time(updated.project_id, updated.task_id)
            .await?;
        self.log_entity_change(organization_id, "time_entry", entry_id, "upsert", 0, None)
            .await?;
        Ok(updated)
    }

    /// 墓碑软删条目 + spent_time 重算。
    pub async fn delete_time_entry(
        &self,
        organization_id: Uuid,
        entry_id: Uuid,
    ) -> SjglResult<()> {
        let entry = self
            .repos()
            .time_entry_find_in_org(entry_id, organization_id)
            .await?
            .ok_or_else(|| SjglError::NotFound("time entry".into()))?;
        self.repos()
            .time_entry_soft_delete(entry_id, organization_id)
            .await?;
        self.repos()
            .recalc_spent_time(entry.project_id, entry.task_id)
            .await?;
        self.log_entity_change(organization_id, "time_entry", entry_id, "delete", 0, None)
            .await?;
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
    ) -> SjglResult<tasks::Model> {
        let repos = self.repos();
        if name.trim().is_empty() {
            return Err(SjglError::BadRequest("task name is required".into()));
        }
        if let Some(pid) = project_id
            && !repos.project_exists(pid, organization_id, None).await?
        {
            return Err(SjglError::BadRequest("project not found in organization".into()));
        }
        if repos
            .task_name_exists(organization_id, name, project_id, None)
            .await?
        {
            return Err(SjglError::BadRequest(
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
        self.log_entity_change(organization_id, "task", task.id, "upsert", 0, None)
            .await?;
        Ok(task)
    }

    /// 任务状态转移（`- [x]` ↔ `done` 的任务板/笔记联动入口）。
    pub async fn set_task_status(
        &self,
        organization_id: Uuid,
        task_id: Uuid,
        status: crate::enums::TaskStatus,
    ) -> SjglResult<tasks::Model> {
        let task = self
            .repos()
            .task_find_in_org(task_id, organization_id)
            .await?
            .ok_or_else(|| SjglError::NotFound("task".into()))?;
        let mut active: tasks::ActiveModel = task.into();
        active = active.reset_all();
        active.set_status(status);
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
        use sea_orm::ActiveModelTrait;
        let updated = active.update(&self.db).await?;
        self.log_entity_change(organization_id, "task", task_id, "upsert", 0, None)
            .await?;
        Ok(updated)
    }

    // ——— 依赖 DAG（写入前环检测）———

    /// 新增任务/项目依赖边：先全量读组织内存活边做环检测
    ///（`SjglError::DependencyCycle`），通过才落库。
    pub async fn add_dependency(
        &self,
        organization_id: Uuid,
        predecessor: crate::dag::NodeRef,
        successor: crate::dag::NodeRef,
        dep_type: crate::enums::DepType,
        lag_minutes: i32,
    ) -> SjglResult<task_dependencies::Model> {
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
            return Err(SjglError::BadRequest(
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
            ..Default::default()
        };
        let model = active.insert(&self.db).await?;
        self.log_entity_change(
            organization_id,
            "task_dependency",
            model.id,
            "upsert",
            0,
            None,
        )
        .await?;
        Ok(model)
    }

    /// 组织内存活依赖边（`sjgl-sched` 转 `utf8proj` 输入）。
    pub async fn list_dependencies(
        &self,
        organization_id: Uuid,
    ) -> SjglResult<Vec<task_dependencies::Model>> {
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
    ) -> SjglResult<()> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let model = task_dependencies::Entity::find_by_id(dependency_id)
            .filter(task_dependencies::Column::OrganizationId.eq(organization_id))
            .filter(task_dependencies::Column::DeletedAt.is_null())
            .one(&self.db)
            .await?
            .ok_or_else(|| SjglError::NotFound("task dependency".into()))?;
        let mut active: task_dependencies::ActiveModel = model.into();
        active = active.reset_all();
        active.deleted_at = Set(Some(Utc::now().naive_utc()));
        active.updated_at = Set(Some(Utc::now().naive_utc()));
        active.sync_seq = Set(0);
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
    ) -> SjglResult<AggregatedEntry> {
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
    ) -> SjglResult<DualAggregatedEntry> {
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
    ) -> SjglResult<organizations::Model> {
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
    ) -> SjglResult<(users::Model, organizations::Model)> {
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
            .ok_or_else(|| SjglError::Internal("bootstrap: no organization".into()))?;
        Ok((user, org))
    }

    // ——— change_log ———

    /// 写一条变更日志（领域方法统一走这里；`version` 由 sjgl-sync 的
    /// 乐观并发层接管后从 0 占位升级为实体版本）。
    async fn log_entity_change(
        &self,
        organization_id: Uuid,
        entity_type: &str,
        entity_id: Uuid,
        op: &str,
        version: i64,
        payload_json: Option<serde_json::Value>,
    ) -> SjglResult<()> {
        self.repos()
            .append_change_log(
                organization_id,
                entity_type,
                entity_id,
                op,
                version,
                &self.device_id,
                None,
                payload_json,
            )
            .await?;
        Ok(())
    }
}
