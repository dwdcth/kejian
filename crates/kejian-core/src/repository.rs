//! Repository 层（`solidtime/rust/src/repository.rs` 迁入适配）。
//!
//! 适配点：
//! - 错误面 `ApiError` → [`crate::error::KejianError`]（映射见下方 helper：
//!   计时守卫 → `PolicyDenied`（key 保留 solidtime 原文），域规则 →
//!   `BadRequest`，未找到 → `NotFound`）；
//! - **墓碑软删**：所有 find/list/guard 查询追加 `deleted_at IS NULL`；
//! - `tasks.project_id` 可空（收件箱语义）：列表查询支持
//!   `project_id`/`inbox` 过滤，可见性过滤对收件箱任务放行；
//! - `organizations` 新建行带 SPEC §4.1 扩展列默认值；
//! - `delete_organization` 扩展清理 M0004 新表；
//! - 组织删除/成员转移等域语义与 solidtime 保持一致。

use argon2::{PasswordHasher, PasswordVerifier};
use chrono::{DateTime, NaiveDateTime, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::query::Condition;
use sea_orm::{
    ActiveModelTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
use uuid::Uuid;

use crate::db_enums::Role;
use crate::entities::{
    ai_messages, ai_pending_actions, ai_providers, ai_sessions, change_log, clients,
    fixed_events, member_leaves, members, note_entity_refs, note_links, note_revisions, notes,
    organization_invitations, organizations, project_members,
    projects, reports, resource_calendars, settings, sync_base_snapshots, sync_conflicts,
    sync_state, tags, task_dependencies, tasks, time_entries, users,
};
use crate::error::{KejianError, KejianResult};
use crate::requests::TimeEntryFilter;

fn naive(dt: DateTime<Utc>) -> NaiveDateTime {
    dt.naive_utc()
}

fn not_found(model: &str) -> KejianError {
    KejianError::NotFound(model.to_string())
}

/// solidtime 域规则错误 key（HTTP 400 语义）。
fn domain_key(key: &str) -> KejianError {
    KejianError::BadRequest(key.to_string())
}

/// `EntityStillInUse` 等价（key + 模型对）。
fn entity_still_in_use(model: &str, relation: &str) -> KejianError {
    KejianError::BadRequest(format!("entity_still_in_use:{model}:{relation}"))
}

pub struct Repositories<'a> {
    pub db: &'a DatabaseConnection,
}

/// 事务安全地重算项目与任务的累计已完成工时（秒）。
pub(crate) async fn recalc_spent_time_on<C: sea_orm::ConnectionTrait>(
    db: &C,
    project_id: Option<Uuid>,
    task_id: Option<Uuid>,
) -> KejianResult<()> {
    if let Some(pid) = project_id {
        let total: i64 = time_entries::Entity::find()
            .filter(time_entries::Column::ProjectId.eq(pid))
            .filter(time_entries::Column::End.is_not_null())
            .filter(time_entries::Column::DeletedAt.is_null())
            .all(db)
            .await?
            .iter()
            .map(|e| (e.end_.unwrap_or(e.start) - e.start).num_seconds().max(0))
            .sum();
        projects::Entity::update_many()
            .col_expr(projects::Column::SpentTime, total.into())
            .filter(projects::Column::Id.eq(pid))
            .exec(db)
            .await?;
    }
    if let Some(tid) = task_id {
        let total: i64 = time_entries::Entity::find()
            .filter(time_entries::Column::TaskId.eq(tid))
            .filter(time_entries::Column::End.is_not_null())
            .filter(time_entries::Column::DeletedAt.is_null())
            .all(db)
            .await?
            .iter()
            .map(|e| (e.end_.unwrap_or(e.start) - e.start).num_seconds().max(0))
            .sum();
        tasks::Entity::update_many()
            .col_expr(tasks::Column::SpentTime, total.into())
            .filter(tasks::Column::Id.eq(tid))
            .exec(db)
            .await?;
    }
    Ok(())
}

impl Repositories<'_> {
    // ——— shared lookups ———

    pub async fn find_member_in_org(
        &self,
        member_id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<members::Model>> {
        Ok(members::Entity::find()
            .filter(
                Condition::all()
                    .add(members::Column::Id.eq(member_id))
                    .add(members::Column::OrganizationId.eq(organization_id))
                    .add(members::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn membership_of_user(
        &self,
        user_id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<members::Model>> {
        Ok(members::Entity::find()
            .filter(
                Condition::all()
                    .add(members::Column::UserId.eq(user_id))
                    .add(members::Column::OrganizationId.eq(organization_id))
                    .add(members::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn find_organization(&self, id: Uuid) -> KejianResult<organizations::Model> {
        organizations::Entity::find()
            .filter(
                Condition::all()
                    .add(organizations::Column::Id.eq(id))
                    .add(organizations::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .ok_or_else(|| not_found("App\\Models\\Organization"))
    }

    /// project exists + belongs to org (+ visibleByEmployee constraint when
    /// a user id is given: is_public OR user is project member).
    pub async fn project_exists(
        &self,
        project_id: Uuid,
        organization_id: Uuid,
        visible_only_for_user: Option<Uuid>,
    ) -> KejianResult<bool> {
        let is_public = projects::Entity::find()
            .filter(
                Condition::all()
                    .add(projects::Column::Id.eq(project_id))
                    .add(projects::Column::OrganizationId.eq(organization_id))
                    .add(projects::Column::IsPublic.eq(true))
                    .add(projects::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .is_some();
        if is_public {
            return Ok(true);
        }
        let visible = project_members::Entity::find()
            .filter(
                Condition::all()
                    .add(project_members::Column::ProjectId.eq(project_id))
                    .add(
                        project_members::Column::UserId
                            .eq(visible_only_for_user.unwrap_or(Uuid::nil())),
                    )
                    .add(project_members::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .is_some();
        if visible_only_for_user.is_some() && visible {
            return Ok(true);
        }
        // 无可见性约束 → 组织内存在即可。
        if visible_only_for_user.is_none() {
            return Ok(projects::Entity::find()
                .filter(
                    Condition::all()
                        .add(projects::Column::Id.eq(project_id))
                        .add(projects::Column::OrganizationId.eq(organization_id))
                        .add(projects::Column::DeletedAt.is_null()),
                )
                .one(self.db)
                .await?
                .is_some());
        }
        Ok(false)
    }

    pub async fn task_exists_in_org(
        &self,
        task_id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<bool> {
        Ok(tasks::Entity::find()
            .filter(
                Condition::all()
                    .add(tasks::Column::Id.eq(task_id))
                    .add(tasks::Column::OrganizationId.eq(organization_id))
                    .add(tasks::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .is_some())
    }

    pub async fn task_exists_in_project(
        &self,
        task_id: Uuid,
        project_id: Uuid,
    ) -> KejianResult<bool> {
        Ok(tasks::Entity::find()
            .filter(
                Condition::all()
                    .add(tasks::Column::Id.eq(task_id))
                    .add(tasks::Column::ProjectId.eq(project_id))
                    .add(tasks::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .is_some())
    }

    pub async fn tags_exist_in_org(
        &self,
        tag_ids: &[Uuid],
        organization_id: Uuid,
    ) -> KejianResult<bool> {
        if tag_ids.is_empty() {
            return Ok(true);
        }
        let count = tags::Entity::find()
            .filter(
                Condition::all()
                    .add(tags::Column::Id.is_in(tag_ids.to_vec()))
                    .add(tags::Column::OrganizationId.eq(organization_id))
                    .add(tags::Column::DeletedAt.is_null()),
            )
            .count(self.db)
            .await?;
        Ok(count == tag_ids.len() as u64)
    }

    // ——— TimeEntryController::assertNoOverlap ———

    pub async fn overlap_exists(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
        start: DateTime<Utc>,
        end: Option<DateTime<Utc>>,
        exclude: Option<Uuid>,
    ) -> KejianResult<bool> {
        let mut branches = Condition::any().add(
            Condition::all()
                .add(time_entries::Column::End.gt(naive(start)))
                .add(time_entries::Column::Start.lt(naive(start))),
        );
        if let Some(end) = end {
            branches = branches
                .add(
                    Condition::all()
                        .add(time_entries::Column::Start.lt(naive(end)))
                        .add(time_entries::Column::End.gt(naive(end))),
                )
                // 新条目完全包住现存条目
                .add(
                    Condition::all()
                        .add(time_entries::Column::Start.gte(naive(start)))
                        .add(time_entries::Column::End.lte(naive(end))),
                );
        }
        let mut cond = Condition::all()
            .add(time_entries::Column::OrganizationId.eq(organization_id))
            .add(time_entries::Column::MemberId.eq(member_id))
            .add(time_entries::Column::DeletedAt.is_null())
            .add(branches);
        if let Some(exclude) = exclude {
            cond = cond.add(time_entries::Column::Id.ne(exclude));
        }
        Ok(time_entries::Entity::find()
            .filter(cond)
            .one(self.db)
            .await?
            .is_some())
    }

    /// PHP store(): still-running guard — 严格互斥模式下一成员只允许一个
    /// 运行中条目（`timer::TimerPolicy` 决定是否启用）。
    pub async fn member_has_running_entry(&self, member_id: Uuid) -> KejianResult<bool> {
        Ok(time_entries::Entity::find()
            .filter(
                Condition::all()
                    .add(time_entries::Column::MemberId.eq(member_id))
                    .add(time_entries::Column::End.is_null())
                    .add(time_entries::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .is_some())
    }

    /// 成员的运行中条目（并行模式可能有多个；并行计时胶囊/时间轴用）。
    pub async fn running_entries_of_member(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
    ) -> KejianResult<Vec<time_entries::Model>> {
        Ok(time_entries::Entity::find()
            .filter(
                Condition::all()
                    .add(time_entries::Column::OrganizationId.eq(organization_id))
                    .add(time_entries::Column::MemberId.eq(member_id))
                    .add(time_entries::Column::End.is_null())
                    .add(time_entries::Column::DeletedAt.is_null()),
            )
            .order_by_asc(time_entries::Column::Start)
            .all(self.db)
            .await?)
    }

    // ——— BillableRateService::getBillableRateForTimeEntry cascade ———
    //（project member → project → member → organization，先到先用）

    pub async fn billable_rate_cascade(
        &self,
        organization_id: Uuid,
        member_id: Uuid,
        project_id: Option<Uuid>,
    ) -> KejianResult<Option<i32>> {
        if let Some(project_id) = project_id {
            let pm_rate = project_members::Entity::find()
                .filter(
                    Condition::all()
                        .add(project_members::Column::MemberId.eq(member_id))
                        .add(project_members::Column::ProjectId.eq(project_id))
                        .add(project_members::Column::DeletedAt.is_null()),
                )
                .one(self.db)
                .await?
                .and_then(|pm| pm.billable_rate);
            if pm_rate.is_some() {
                return Ok(pm_rate);
            }
            let project_rate = projects::Entity::find_by_id(project_id)
                .filter(projects::Column::OrganizationId.eq(organization_id))
                .filter(projects::Column::DeletedAt.is_null())
                .one(self.db)
                .await?
                .and_then(|p| p.billable_rate);
            if project_rate.is_some() {
                return Ok(project_rate);
            }
        }
        let member_rate = members::Entity::find_by_id(member_id)
            .filter(members::Column::OrganizationId.eq(organization_id))
            .filter(members::Column::DeletedAt.is_null())
            .one(self.db)
            .await?
            .and_then(|m| m.billable_rate);
        if member_rate.is_some() {
            return Ok(member_rate);
        }
        Ok(organizations::Entity::find_by_id(organization_id)
            .one(self.db)
            .await?
            .and_then(|o| o.billable_rate))
    }

    // ——— index queries ———

    fn filter_condition(organization_id: Uuid, filter: &TimeEntryFilter) -> Condition {
        let mut cond = Condition::all()
            .add(time_entries::Column::OrganizationId.eq(organization_id))
            .add(time_entries::Column::DeletedAt.is_null());
        if let Some(v) = filter.member_id {
            cond = cond.add(time_entries::Column::MemberId.eq(v));
        }
        if !filter.member_ids.is_empty() {
            cond = cond.add(time_entries::Column::MemberId.is_in(filter.member_ids.clone()));
        }
        if let Some(v) = filter.start {
            cond = cond.add(time_entries::Column::Start.gte(naive(v)));
        }
        if let Some(v) = filter.end {
            cond = cond.add(time_entries::Column::Start.lt(naive(v)));
        }
        if let Some(v) = filter.active {
            if v {
                cond = cond.add(time_entries::Column::End.is_null());
            } else {
                cond = cond.add(time_entries::Column::End.is_not_null());
            }
        }
        if let Some(v) = filter.billable {
            cond = cond.add(time_entries::Column::Billable.eq(v));
        }
        if let Some(ref v) = filter.type_ {
            cond = cond.add(time_entries::Column::Type.eq(v.clone()));
        }
        cond
    }

    pub async fn list_time_entries(
        &self,
        organization_id: Uuid,
        filter: &TimeEntryFilter,
        limit: i64,
        offset: i64,
    ) -> KejianResult<Vec<time_entries::Model>> {
        Ok(time_entries::Entity::find()
            .filter(Self::filter_condition(organization_id, filter))
            .order_by_desc(time_entries::Column::Start)
            .order_by_asc(time_entries::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?)
    }

    pub async fn count_time_entries(
        &self,
        organization_id: Uuid,
        filter: &TimeEntryFilter,
    ) -> KejianResult<i64> {
        Ok(time_entries::Entity::find()
            .filter(Self::filter_condition(organization_id, filter))
            .count(self.db)
            .await? as i64)
    }

    // ——— store ———

    pub async fn insert_time_entry(
        &self,
        active: time_entries::ActiveModel,
    ) -> KejianResult<time_entries::Model> {
        Ok(active.insert(self.db).await?)
    }

    /// RecalculateSpentTimeFor{Project,Task} jobs, synchronously
    /// (self-hosted; PHP queues them). spent_time = SUM(seconds) of the
    /// finished entries only（PHP computed attribute 的 `whereNotNull('end')`），
    /// 两侧 SQL 方言一致地 Rust 侧计算。
    pub async fn recalc_spent_time(
        &self,
        project_id: Option<Uuid>,
        task_id: Option<Uuid>,
    ) -> KejianResult<()> {
        recalc_spent_time_on(self.db, project_id, task_id).await
    }

    /// Client id is denormalized from the project (ComputedAttributes
    /// client_id).
    pub async fn project_client_id(&self, project_id: Uuid) -> KejianResult<Option<Uuid>> {
        Ok(projects::Entity::find_by_id(project_id)
            .one(self.db)
            .await?
            .and_then(|p| p.client_id))
    }

    // ——— auth (token → user) ———

    pub async fn user_by_token(&self, token: &str) -> KejianResult<Option<users::Model>> {
        crate::auth::user_by_token(self.db, token).await
    }

    // ——— Tags ———

    pub async fn tag_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<tags::Model>> {
        Ok(tags::Entity::find()
            .filter(
                Condition::all()
                    .add(tags::Column::Id.eq(id))
                    .add(tags::Column::OrganizationId.eq(organization_id))
                    .add(tags::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn tag_name_exists(
        &self,
        name: &str,
        organization_id: Uuid,
        ignore_id: Option<Uuid>,
    ) -> KejianResult<bool> {
        let mut cond = Condition::all()
            .add(tags::Column::OrganizationId.eq(organization_id))
            .add(tags::Column::Name.eq(name))
            .add(tags::Column::DeletedAt.is_null());
        if let Some(id) = ignore_id {
            cond = cond.add(tags::Column::Id.ne(id));
        }
        Ok(tags::Entity::find().filter(cond).one(self.db).await?.is_some())
    }

    pub async fn tag_list_page(
        &self,
        organization_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<tags::Model>, i64)> {
        let rows = tags::Entity::find()
            .filter(tags::Column::OrganizationId.eq(organization_id))
            .filter(tags::Column::DeletedAt.is_null())
            .order_by_desc(tags::Column::CreatedAt)
            .order_by_asc(tags::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?;
        let total = tags::Entity::find()
            .filter(tags::Column::OrganizationId.eq(organization_id))
            .filter(tags::Column::DeletedAt.is_null())
            .count(self.db)
            .await? as i64;
        Ok((rows, total))
    }

    pub async fn tag_insert(&self, name: &str, organization_id: Uuid) -> KejianResult<tags::Model> {
        let now = Utc::now().naive_utc();
        let active = tags::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            name: sea_orm::Set(name.to_string()),
            organization_id: sea_orm::Set(organization_id),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        Ok(active.insert(self.db).await?)
    }

    pub async fn tag_update_name(&self, id: Uuid, name: &str) -> KejianResult<()> {
        let tag = tags::Entity::find_by_id(id)
            .one(self.db)
            .await?
            .ok_or_else(|| not_found("App\\Models\\Tag"))?;
        let mut active: tags::ActiveModel = tag.into();
        active.name = sea_orm::Set(name.to_string());
        active.updated_at = sea_orm::Set(Some(Utc::now().naive_utc()));
        active.update(self.db).await?;
        Ok(())
    }

    /// PHP destroy guard: tags referenced by any time entry (JSON contains).
    /// PG: tags @> to_jsonb(id); 可移植路径加载候选 JSON 数组在 Rust 侧判
    /// member（每个后端都正确）。
    pub async fn tag_in_use(&self, id: Uuid, organization_id: Uuid) -> KejianResult<bool> {
        let candidates = time_entries::Entity::find()
            .filter(time_entries::Column::OrganizationId.eq(organization_id))
            .filter(time_entries::Column::DeletedAt.is_null())
            .all(self.db)
            .await?;
        Ok(candidates.iter().any(|te| te.tags_uuids().contains(&id)))
    }

    pub async fn tag_delete(&self, id: Uuid) -> KejianResult<()> {
        tags::Entity::delete_by_id(id).exec(self.db).await?;
        Ok(())
    }

    // ——— Clients ———

    pub async fn client_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<clients::Model>> {
        Ok(clients::Entity::find()
            .filter(
                Condition::all()
                    .add(clients::Column::Id.eq(id))
                    .add(clients::Column::OrganizationId.eq(organization_id))
                    .add(clients::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn client_name_exists(
        &self,
        name: &str,
        organization_id: Uuid,
        ignore_id: Option<Uuid>,
    ) -> KejianResult<bool> {
        let mut cond = Condition::all()
            .add(clients::Column::OrganizationId.eq(organization_id))
            .add(clients::Column::Name.eq(name))
            .add(clients::Column::DeletedAt.is_null());
        if let Some(id) = ignore_id {
            cond = cond.add(clients::Column::Id.ne(id));
        }
        Ok(clients::Entity::find().filter(cond).one(self.db).await?.is_some())
    }

    /// PHP index: archived filter ('true' | 'false' | 'all') +
    /// visibleByEmployee for non-:all users（可见项目的 client——PHP whereHas:
    /// 没有任何项目的 client 不可见）。
    pub async fn client_list_page(
        &self,
        organization_id: Uuid,
        archived: &str,
        visible_only_for_user: Option<Uuid>,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<clients::Model>, i64)> {
        let mut cond = Condition::all()
            .add(clients::Column::OrganizationId.eq(organization_id))
            .add(clients::Column::DeletedAt.is_null());
        match archived {
            "true" => cond = cond.add(clients::Column::ArchivedAt.is_not_null()),
            "false" => cond = cond.add(clients::Column::ArchivedAt.is_null()),
            _ => {}
        }
        if let Some(user_id) = visible_only_for_user {
            let pms = project_members::Entity::find()
                .filter(project_members::Column::UserId.eq(user_id))
                .filter(project_members::Column::DeletedAt.is_null())
                .all(self.db)
                .await?;
            let project_ids: Vec<Uuid> = pms.into_iter().map(|pm| pm.project_id).collect();
            let visible_client_ids: Vec<Uuid> = if project_ids.is_empty() {
                vec![]
            } else {
                projects::Entity::find()
                    .filter(projects::Column::Id.is_in(project_ids))
                    .filter(projects::Column::DeletedAt.is_null())
                    .all(self.db)
                    .await?
                    .into_iter()
                    .filter_map(|p| p.client_id)
                    .collect()
            };
            if visible_client_ids.is_empty() {
                return Ok((vec![], 0));
            }
            cond = cond.add(clients::Column::Id.is_in(visible_client_ids));
        }
        let rows = clients::Entity::find()
            .filter(cond.clone())
            .order_by_desc(clients::Column::CreatedAt)
            .order_by_asc(clients::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?;
        let total = clients::Entity::find().filter(cond).count(self.db).await? as i64;
        Ok((rows, total))
    }

    pub async fn client_insert(
        &self,
        name: &str,
        organization_id: Uuid,
    ) -> KejianResult<clients::Model> {
        let now = Utc::now().naive_utc();
        let active = clients::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            name: sea_orm::Set(name.to_string()),
            organization_id: sea_orm::Set(organization_id),
            archived_at: sea_orm::Set(None),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        Ok(active.insert(self.db).await?)
    }

    /// PHP update: name + optional archived_at toggle。
    pub async fn client_update(
        &self,
        id: Uuid,
        name: &str,
        archived: Option<bool>,
    ) -> KejianResult<()> {
        let client = clients::Entity::find_by_id(id)
            .one(self.db)
            .await?
            .ok_or_else(|| not_found("App\\Models\\Client"))?;
        let now = Utc::now().naive_utc();
        let mut active: clients::ActiveModel = client.into();
        active.name = sea_orm::Set(name.to_string());
        if let Some(archived) = archived {
            active.archived_at = sea_orm::Set(if archived { Some(now) } else { None });
        }
        active.updated_at = sea_orm::Set(Some(now));
        active.update(self.db).await?;
        Ok(())
    }

    /// PHP destroy guard: projects referencing the client。
    pub async fn client_in_use(&self, id: Uuid) -> KejianResult<bool> {
        Ok(projects::Entity::find()
            .filter(projects::Column::ClientId.eq(id))
            .filter(projects::Column::DeletedAt.is_null())
            .one(self.db)
            .await?
            .is_some())
    }

    pub async fn client_delete(&self, id: Uuid) -> KejianResult<()> {
        clients::Entity::delete_by_id(id).exec(self.db).await?;
        Ok(())
    }
}

// ——— Projects ———

impl Repositories<'_> {
    pub async fn project_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<projects::Model>> {
        Ok(projects::Entity::find()
            .filter(
                Condition::all()
                    .add(projects::Column::Id.eq(id))
                    .add(projects::Column::OrganizationId.eq(organization_id))
                    .add(projects::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    /// PHP unique rule: name unique per (organization, client)。
    pub async fn project_name_exists(
        &self,
        name: &str,
        organization_id: Uuid,
        client_id: Option<Uuid>,
        ignore_id: Option<Uuid>,
    ) -> KejianResult<bool> {
        let mut cond = Condition::all()
            .add(projects::Column::OrganizationId.eq(organization_id))
            .add(projects::Column::Name.eq(name))
            .add(projects::Column::DeletedAt.is_null())
            // .eq(None) 会编译成 "client_id = NULL"（恒假）；唯一性约束把
            // null client 视作独立分组（IS NULL）。
            .add(match client_id {
                Some(cid) => Condition::all().add(projects::Column::ClientId.eq(cid)),
                None => Condition::all().add(projects::Column::ClientId.is_null()),
            });
        if let Some(id) = ignore_id {
            cond = cond.add(projects::Column::Id.ne(id));
        }
        Ok(projects::Entity::find().filter(cond).one(self.db).await?.is_some())
    }

    /// visibleByEmployee ids: public projects + memberships of the user。
    async fn visible_project_ids(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
    ) -> KejianResult<Vec<Uuid>> {
        let public = projects::Entity::find()
            .filter(projects::Column::OrganizationId.eq(organization_id))
            .filter(projects::Column::IsPublic.eq(true))
            .filter(projects::Column::DeletedAt.is_null())
            .all(self.db)
            .await?;
        let pms = project_members::Entity::find()
            .filter(project_members::Column::UserId.eq(user_id))
            .filter(project_members::Column::DeletedAt.is_null())
            .all(self.db)
            .await?;
        let mut ids: Vec<Uuid> = public.into_iter().map(|p| p.id).collect();
        let pm_ids: Vec<Uuid> = pms.into_iter().map(|pm| pm.project_id).collect();
        if !pm_ids.is_empty() {
            let org_pm_projects = projects::Entity::find()
                .filter(projects::Column::OrganizationId.eq(organization_id))
                .filter(projects::Column::Id.is_in(pm_ids))
                .filter(projects::Column::DeletedAt.is_null())
                .all(self.db)
                .await?;
            ids.extend(org_pm_projects.into_iter().map(|p| p.id));
        }
        ids.dedup();
        Ok(ids)
    }

    pub async fn project_list_page(
        &self,
        organization_id: Uuid,
        archived: &str,
        visible_only_for_user: Option<Uuid>,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<projects::Model>, i64)> {
        let mut cond = Condition::all()
            .add(projects::Column::OrganizationId.eq(organization_id))
            .add(projects::Column::DeletedAt.is_null());
        match archived {
            "true" => cond = cond.add(projects::Column::ArchivedAt.is_not_null()),
            "false" => cond = cond.add(projects::Column::ArchivedAt.is_null()),
            _ => {}
        }
        if let Some(user_id) = visible_only_for_user {
            let ids = self.visible_project_ids(organization_id, user_id).await?;
            if ids.is_empty() {
                return Ok((vec![], 0));
            }
            cond = cond.add(projects::Column::Id.is_in(ids));
        }
        let rows = projects::Entity::find()
            .filter(cond.clone())
            .order_by_desc(projects::Column::CreatedAt)
            .order_by_asc(projects::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?;
        let total = projects::Entity::find().filter(cond).count(self.db).await? as i64;
        Ok((rows, total))
    }

    pub async fn project_insert(
        &self,
        active: projects::ActiveModel,
    ) -> KejianResult<projects::Model> {
        Ok(active.insert(self.db).await?)
    }

    /// BillableRateService::updateTimeEntriesBillableRateForProject:
    /// 项目下计费条目中，成员没有项目专属费率的 → 设为项目费率。
    pub async fn update_time_entries_billable_rate_for_project(
        &self,
        project: &projects::Model,
    ) -> KejianResult<u64> {
        let pm_members: Vec<Uuid> = project_members::Entity::find()
            .filter(
                Condition::all()
                    .add(project_members::Column::ProjectId.eq(project.id))
                    .add(project_members::Column::BillableRate.is_not_null())
                    .add(project_members::Column::DeletedAt.is_null()),
            )
            .all(self.db)
            .await?
            .into_iter()
            .map(|pm| pm.member_id)
            .collect();
        let mut cond = Condition::all()
            .add(time_entries::Column::Billable.eq(true))
            .add(time_entries::Column::OrganizationId.eq(project.organization_id))
            .add(time_entries::Column::ProjectId.eq(project.id))
            .add(time_entries::Column::DeletedAt.is_null());
        if !pm_members.is_empty() {
            cond = cond.add(time_entries::Column::MemberId.is_not_in(pm_members));
        }
        let patch = time_entries::ActiveModel {
            billable_rate: sea_orm::Set(project.billable_rate),
            ..Default::default()
        };
        Ok(time_entries::Entity::update_many()
            .set(patch)
            .filter(cond)
            .exec(self.db)
            .await?
            .rows_affected)
    }

    pub async fn project_has_tasks(&self, project_id: Uuid) -> KejianResult<bool> {
        Ok(tasks::Entity::find()
            .filter(tasks::Column::ProjectId.eq(project_id))
            .filter(tasks::Column::DeletedAt.is_null())
            .one(self.db)
            .await?
            .is_some())
    }

    pub async fn project_has_time_entries(&self, project_id: Uuid) -> KejianResult<bool> {
        Ok(time_entries::Entity::find()
            .filter(time_entries::Column::ProjectId.eq(project_id))
            .filter(time_entries::Column::DeletedAt.is_null())
            .one(self.db)
            .await?
            .is_some())
    }

    /// 事务删除 project members 后软删 project（保留墓碑供离线同步传播）。
    pub async fn project_destroy(&self, project_id: Uuid) -> KejianResult<()> {
        let Some(proj) = projects::Entity::find_by_id(project_id)
            .filter(projects::Column::DeletedAt.is_null())
            .one(self.db)
            .await?
        else {
            return Ok(());
        };
        let now = Utc::now().naive_utc();
        let next_ver = proj.sync_version + 1;
        let txn = self.db.begin().await?;
        project_members::Entity::delete_many()
            .filter(project_members::Column::ProjectId.eq(project_id))
            .exec(&txn)
            .await?;
        let mut am: projects::ActiveModel = proj.into();
        am = am.reset_all();
        am.deleted_at = sea_orm::Set(Some(now));
        am.updated_at = sea_orm::Set(Some(now));
        am.sync_seq = sea_orm::Set(0);
        am.sync_version = sea_orm::Set(next_ver);
        am.update(&txn).await?;
        txn.commit().await?;
        Ok(())
    }

    // ——— Tasks ———

    pub async fn task_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<tasks::Model>> {
        Ok(tasks::Entity::find()
            .filter(
                Condition::all()
                    .add(tasks::Column::Id.eq(id))
                    .add(tasks::Column::OrganizationId.eq(organization_id))
                    .add(tasks::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    /// PHP unique rule: name unique per project（收件箱任务按
    /// `project_id IS NULL` 分组唯一）。
    pub async fn task_name_exists(
        &self,
        organization_id: Uuid,
        name: &str,
        project_id: Option<Uuid>,
        ignore_id: Option<Uuid>,
    ) -> KejianResult<bool> {
        let mut cond = Condition::all()
            .add(tasks::Column::OrganizationId.eq(organization_id))
            .add(tasks::Column::DeletedAt.is_null())
            .add(match project_id {
                Some(pid) => Condition::all().add(tasks::Column::ProjectId.eq(pid)),
                None => Condition::all().add(tasks::Column::ProjectId.is_null()),
            })
            .add(tasks::Column::Name.eq(name));
        if let Some(id) = ignore_id {
            cond = cond.add(tasks::Column::Id.ne(id));
        }
        Ok(tasks::Entity::find().filter(cond).one(self.db).await?.is_some())
    }

    /// 任务列表。`project_id`：`Some(pid)` 指定项目；`inbox=true` 只看收件箱
    ///（`project_id IS NULL`）；两者都空 = 全部。`done`：`"true"|"false"|"all"`
    ///（对 kejian 的 `status` 映射：done ⟺ status=done 或 done_at 非空）。
    #[allow(clippy::too_many_arguments)]
    pub async fn task_list_page(
        &self,
        organization_id: Uuid,
        project_id: Option<Uuid>,
        inbox: bool,
        done: &str,
        status: Option<&str>,
        visible_only_for_user: Option<Uuid>,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<tasks::Model>, i64)> {
        let mut cond = Condition::all()
            .add(tasks::Column::OrganizationId.eq(organization_id))
            .add(tasks::Column::DeletedAt.is_null());
        if inbox {
            cond = cond.add(tasks::Column::ProjectId.is_null());
        } else if let Some(project_id) = project_id {
            cond = cond.add(tasks::Column::ProjectId.eq(project_id));
        }
        match done {
            "true" => {
                cond = cond.add(
                    Condition::any()
                        .add(tasks::Column::DoneAt.is_not_null())
                        .add(tasks::Column::Status.eq("done")),
                );
            }
            "false" => {
                cond = cond.add(
                    Condition::all()
                        .add(tasks::Column::DoneAt.is_null())
                        .add(tasks::Column::Status.ne("done")),
                );
            }
            _ => {}
        }
        if let Some(s) = status {
            cond = cond.add(tasks::Column::Status.eq(s));
        }
        if let Some(user_id) = visible_only_for_user {
            let ids = self.visible_project_ids(organization_id, user_id).await?;
            // 收件箱任务（无项目）对组织成员可见（solidtime 的
            // "No project" 桶语义）。
            let mut visible = Condition::any().add(tasks::Column::ProjectId.is_null());
            if !ids.is_empty() {
                visible = visible.add(tasks::Column::ProjectId.is_in(ids));
            }
            cond = cond.add(visible);
        }
        let rows = tasks::Entity::find()
            .filter(cond.clone())
            .order_by_desc(tasks::Column::CreatedAt)
            .order_by_asc(tasks::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?;
        let total = tasks::Entity::find().filter(cond).count(self.db).await? as i64;
        Ok((rows, total))
    }

    pub async fn task_insert(&self, active: tasks::ActiveModel) -> KejianResult<tasks::Model> {
        Ok(active.insert(self.db).await?)
    }

    pub async fn task_has_time_entries(&self, task_id: Uuid) -> KejianResult<bool> {
        Ok(time_entries::Entity::find()
            .filter(time_entries::Column::TaskId.eq(task_id))
            .filter(time_entries::Column::DeletedAt.is_null())
            .one(self.db)
            .await?
            .is_some())
    }

    // ——— Organization update + memberships ———

    pub async fn organization_update(
        &self,
        organization: organizations::Model,
    ) -> KejianResult<organizations::Model> {
        let mut active: organizations::ActiveModel = organization.into();
        // Model→ActiveModel 得到 Unchanged 字段；update() 只持久化 Set 字段
        // —— reset 后整行写入。
        active = active.reset_all();
        active.updated_at = sea_orm::Set(Some(Utc::now().naive_utc()));
        Ok(active.update(self.db).await?)
    }

    /// memberships of the user with their organizations (PersonalMembership)。
    pub async fn memberships_of_user(
        &self,
        user_id: Uuid,
    ) -> KejianResult<Vec<(members::Model, organizations::Model)>> {
        let rows = members::Entity::find()
            .filter(members::Column::UserId.eq(user_id))
            .filter(members::Column::DeletedAt.is_null())
            .find_also_related(organizations::Entity)
            .all(self.db)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(m, o)| o.map(|o| (m, o)))
            .collect())
    }
}

// ——— time-entry update/destroy (TimeEntryController) ———

impl Repositories<'_> {
    pub async fn time_entry_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<time_entries::Model>> {
        Ok(time_entries::Entity::find()
            .filter(
                Condition::all()
                    .add(time_entries::Column::Id.eq(id))
                    .add(time_entries::Column::OrganizationId.eq(organization_id))
                    .add(time_entries::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn time_entry_update(
        &self,
        active: time_entries::ActiveModel,
    ) -> KejianResult<time_entries::Model> {
        Ok(active.update(self.db).await?)
    }

    /// 墓碑软删（D2：同步传播删除语义）。
    pub async fn time_entry_soft_delete(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<()> {
        let entry = self
            .time_entry_find_in_org(id, organization_id)
            .await?
            .ok_or_else(|| not_found("App\\Models\\TimeEntry"))?;
        let mut active: time_entries::ActiveModel = entry.into();
        active = active.reset_all();
        active.deleted_at = sea_orm::Set(Some(Utc::now().naive_utc()));
        active.updated_at = sea_orm::Set(Some(Utc::now().naive_utc()));
        active.sync_seq = sea_orm::Set(0);
        active.update(self.db).await?;
        Ok(())
    }

    pub async fn time_entry_delete(&self, id: Uuid) -> KejianResult<()> {
        time_entries::Entity::delete_by_id(id).exec(self.db).await?;
        Ok(())
    }
}

// ——— Members / Invitations / Organization create ———

impl Repositories<'_> {
    pub async fn member_list_page(
        &self,
        organization_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<(members::Model, Option<users::Model>)>, i64)> {
        let rows = members::Entity::find()
            .filter(members::Column::OrganizationId.eq(organization_id))
            .filter(members::Column::DeletedAt.is_null())
            .order_by_desc(members::Column::CreatedAt)
            .order_by_asc(members::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .find_also_related(users::Entity)
            .all(self.db)
            .await?;
        let total = members::Entity::find()
            .filter(members::Column::OrganizationId.eq(organization_id))
            .filter(members::Column::DeletedAt.is_null())
            .count(self.db)
            .await? as i64;
        Ok((rows, total))
    }

    pub async fn member_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<members::Model>> {
        self.find_member_in_org(id, organization_id).await
    }

    /// MemberService::changeRole guard chain（所有权转移由调用方处理）。
    pub fn change_role_guards(member: &members::Model, new_role: Role) -> KejianResult<()> {
        let old_role = member
            .role_enum()
            .ok_or_else(|| KejianError::BadRequest("stored member role is invalid".into()))?;
        if old_role == Role::Owner {
            return Err(domain_key("organization_needs_at_least_one_owner"));
        }
        if old_role == Role::Placeholder {
            return Err(domain_key("changing_role_of_placeholder_is_not_allowed"));
        }
        if new_role == Role::Placeholder {
            return Err(domain_key("changing_role_to_placeholder_is_not_allowed"));
        }
        Ok(())
    }

    /// MemberService::changeOwnership: org.user_id → new owner; old owners → admin。
    pub async fn change_ownership(
        &self,
        organization_id: Uuid,
        new_owner: &members::Model,
    ) -> KejianResult<()> {
        let now = Utc::now().naive_utc();
        if new_owner.organization_id != organization_id {
            return Err(KejianError::BadRequest(
                "Member is not part of the organization".into(),
            ));
        }
        let mut org_active: organizations::ActiveModel =
            self.find_organization(organization_id).await?.into();
        org_active.user_id = sea_orm::Set(new_owner.user_id);
        org_active.updated_at = sea_orm::Set(Some(now));
        org_active.update(self.db).await?;

        let mut new_owner_active: members::ActiveModel = new_owner.clone().into();
        new_owner_active.role = sea_orm::Set(Some("owner".into()));
        new_owner_active.updated_at = sea_orm::Set(Some(now));
        new_owner_active.update(self.db).await?;

        let old_owners = members::Entity::find()
            .filter(
                Condition::all()
                    .add(members::Column::OrganizationId.eq(organization_id))
                    .add(members::Column::Role.eq("owner"))
                    .add(members::Column::Id.ne(new_owner.id))
                    .add(members::Column::DeletedAt.is_null()),
            )
            .all(self.db)
            .await?;
        for old in old_owners {
            let mut active: members::ActiveModel = old.into();
            active.role = sea_orm::Set(Some("admin".into()));
            active.updated_at = sea_orm::Set(Some(now));
            active.update(self.db).await?;
        }
        Ok(())
    }

    /// BillableRateService::updateTimeEntriesBillableRateForMember:
    /// 成员在无项目费率/pm 费率项目上的计费条目 → 成员费率。
    pub async fn update_time_entries_billable_rate_for_member(
        &self,
        member: &members::Model,
    ) -> KejianResult<u64> {
        let projects_with_rate: Vec<Uuid> = projects::Entity::find()
            .filter(
                Condition::all()
                    .add(projects::Column::OrganizationId.eq(member.organization_id))
                    .add(projects::Column::BillableRate.is_not_null())
                    .add(projects::Column::DeletedAt.is_null()),
            )
            .all(self.db)
            .await?
            .into_iter()
            .map(|p| p.id)
            .collect();
        let projects_with_pm_rate: Vec<Uuid> = {
            // 只排除本组织项目上的 pm 费率（多租户边界：先取本组织项目）。
            let org_project_ids: Vec<Uuid> = projects::Entity::find()
                .select_only()
                .column(projects::Column::Id)
                .filter(projects::Column::OrganizationId.eq(member.organization_id))
                .filter(projects::Column::DeletedAt.is_null())
                .into_tuple::<Uuid>()
                .all(self.db)
                .await?;
            if org_project_ids.is_empty() {
                vec![]
            } else {
                project_members::Entity::find()
                    .filter(project_members::Column::BillableRate.is_not_null())
                    .filter(project_members::Column::ProjectId.is_in(org_project_ids))
                    .filter(project_members::Column::DeletedAt.is_null())
                    .all(self.db)
                    .await?
                    .into_iter()
                    .map(|pm| pm.project_id)
                    .collect()
            }
        };
        let mut excluded = projects_with_rate;
        excluded.extend(projects_with_pm_rate);

        let mut cond = Condition::all()
            .add(time_entries::Column::Billable.eq(true))
            .add(time_entries::Column::OrganizationId.eq(member.organization_id))
            .add(time_entries::Column::MemberId.eq(member.id))
            .add(time_entries::Column::DeletedAt.is_null());
        if !excluded.is_empty() {
            cond = cond.add(time_entries::Column::ProjectId.is_not_in(excluded));
        }
        let patch = time_entries::ActiveModel {
            billable_rate: sea_orm::Set(member.billable_rate),
            ..Default::default()
        };
        Ok(time_entries::Entity::update_many()
            .set(patch)
            .filter(cond)
            .exec(self.db)
            .await?
            .rows_affected)
    }

    /// MemberService::removeMember — with relations 时删除成员条目与项目
    /// 成员关系；否则做 in-use 守卫。
    pub async fn remove_member(
        &self,
        member: &members::Model,
        user: &users::Model,
        with_relations: bool,
    ) -> KejianResult<()> {
        if member.role_enum() == Some(Role::Owner) {
            return Err(domain_key("can_not_remove_owner_from_organization"));
        }
        let is_placeholder = user.is_placeholder;

        // current_team 指向该组织时清空。
        if !is_placeholder && user.current_team_id == Some(member.organization_id) {
            let mut user_active: users::ActiveModel = user.clone().into();
            user_active.current_team_id = sea_orm::Set(None);
            user_active.update(self.db).await?;
        }

        // 该用户在**本组织项目**上的成员关系（多租户边界）。
        let org_project_ids: Vec<Uuid> = projects::Entity::find()
            .select_only()
            .column(projects::Column::Id)
            .filter(projects::Column::OrganizationId.eq(member.organization_id))
            .filter(projects::Column::DeletedAt.is_null())
            .into_tuple::<Uuid>()
            .all(self.db)
            .await?;

        if with_relations {
            time_entries::Entity::delete_many()
                .filter(
                    Condition::all()
                        .add(time_entries::Column::OrganizationId.eq(member.organization_id))
                        .add(time_entries::Column::UserId.eq(member.user_id)),
                )
                .exec(self.db)
                .await?;
            if !org_project_ids.is_empty() {
                project_members::Entity::delete_many()
                    .filter(project_members::Column::UserId.eq(member.user_id))
                    .filter(project_members::Column::ProjectId.is_in(org_project_ids.clone()))
                    .exec(self.db)
                    .await?;
            }
        } else {
            let has_entries = time_entries::Entity::find()
                .filter(
                    Condition::all()
                        .add(time_entries::Column::OrganizationId.eq(member.organization_id))
                        .add(time_entries::Column::UserId.eq(member.user_id))
                        .add(time_entries::Column::DeletedAt.is_null()),
                )
                .one(self.db)
                .await?
                .is_some();
            if has_entries {
                return Err(entity_still_in_use("member", "time_entry"));
            }
            let is_pm = !org_project_ids.is_empty()
                && project_members::Entity::find()
                    .filter(project_members::Column::UserId.eq(member.user_id))
                    .filter(project_members::Column::ProjectId.is_in(org_project_ids))
                    .filter(project_members::Column::DeletedAt.is_null())
                    .one(self.db)
                    .await?
                    .is_some();
            if is_pm {
                return Err(entity_still_in_use("member", "project_member"));
            }
        }

        members::Entity::delete_by_id(member.id).exec(self.db).await?;

        if is_placeholder {
            users::Entity::delete_by_id(user.id).exec(self.db).await?;
        }
        Ok(())
    }

    // ——— Invitations ———

    pub async fn invitation_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<organization_invitations::Model>> {
        Ok(organization_invitations::Entity::find()
            .filter(
                Condition::all()
                    .add(organization_invitations::Column::Id.eq(id))
                    .add(
                        organization_invitations::Column::OrganizationId.eq(organization_id),
                    )
                    .add(organization_invitations::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn invitation_list_page(
        &self,
        organization_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<organization_invitations::Model>, i64)> {
        let rows = organization_invitations::Entity::find()
            .filter(organization_invitations::Column::OrganizationId.eq(organization_id))
            .filter(organization_invitations::Column::DeletedAt.is_null())
            .order_by_desc(organization_invitations::Column::CreatedAt)
            .order_by_asc(organization_invitations::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?;
        let total = organization_invitations::Entity::find()
            .filter(organization_invitations::Column::OrganizationId.eq(organization_id))
            .filter(organization_invitations::Column::DeletedAt.is_null())
            .count(self.db)
            .await? as i64;
        Ok((rows, total))
    }

    /// InvitationService::inviteUser guards + insert（邮件由调用方排队）。
    pub async fn invite_user(
        &self,
        organization_id: Uuid,
        email: &str,
        role: Role,
    ) -> KejianResult<organization_invitations::Model> {
        let email = email.to_lowercase();

        // 已有同邮箱的非 placeholder 成员？
        let existing = members::Entity::find()
            .filter(
                Condition::all()
                    .add(members::Column::OrganizationId.eq(organization_id))
                    .add(members::Column::Role.ne("placeholder"))
                    .add(members::Column::DeletedAt.is_null()),
            )
            .find_also_related(users::Entity)
            .all(self.db)
            .await?;
        if existing
            .iter()
            .any(|(_, u)| u.as_ref().map(|u| u.email == email).unwrap_or(false))
        {
            return Err(domain_key("user_is_already_member_of_organization"));
        }

        // 该邮箱已有待处理邀请？
        let has_invitation = organization_invitations::Entity::find()
            .filter(
                Condition::all()
                    .add(organization_invitations::Column::Email.eq(email.clone()))
                    .add(organization_invitations::Column::OrganizationId.eq(organization_id))
                    .add(organization_invitations::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?
            .is_some();
        if has_invitation {
            return Err(domain_key("invitation_for_the_email_already_exists"));
        }

        let now = Utc::now().naive_utc();
        let active = organization_invitations::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            email: sea_orm::Set(email),
            role: sea_orm::Set(Some(role.value().to_string())),
            organization_id: sea_orm::Set(organization_id),
            accepted_at: sea_orm::Set(None),
            updated_at: sea_orm::Set(Some(now)),
            created_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        Ok(active.insert(self.db).await?)
    }

    // ——— Organization create (OrganizationService) ———

    pub async fn create_organization(
        &self,
        name: &str,
        owner: &users::Model,
        personal: bool,
        currency: Option<&str>,
        defaults: &LocalizationDefaults,
    ) -> KejianResult<organizations::Model> {
        self.create_organization_with_id(Uuid::new_v4(), name, owner, personal, currency, defaults)
            .await
    }

    pub async fn create_organization_with_id(
        &self,
        id: Uuid,
        name: &str,
        owner: &users::Model,
        personal: bool,
        currency: Option<&str>,
        defaults: &LocalizationDefaults,
    ) -> KejianResult<organizations::Model> {
        let now = Utc::now().naive_utc();
        let org = organizations::ActiveModel {
            id: sea_orm::Set(id),
            user_id: sea_orm::Set(owner.id),
            name: sea_orm::Set(name.to_string()),
            personal_team: sea_orm::Set(personal),
            billable_rate: sea_orm::Set(None),
            currency: sea_orm::Set(currency.unwrap_or(&defaults.currency).to_string()),
            employees_can_see_billable_rates: sea_orm::Set(false),
            employees_can_manage_tasks: sea_orm::Set(false),
            prevent_overlapping_time_entries: sea_orm::Set(false),
            breaks_enabled: sea_orm::Set(false),
            number_format: sea_orm::Set(defaults.number_format.clone()),
            currency_format: sea_orm::Set(defaults.currency_format.clone()),
            date_format: sea_orm::Set(defaults.date_format.clone()),
            interval_format: sea_orm::Set(defaults.interval_format.clone()),
            time_format: sea_orm::Set(defaults.time_format.clone()),
            // SPEC §4.1 默认：并行计时 + Mon–Fri 480min 工作日。
            allow_overlapping_entries: sea_orm::Set(true),
            allow_multiple_running_timers: sea_orm::Set(true),
            default_daily_capacity_minutes: sea_orm::Set(480),
            workday_start: sea_orm::Set("09:00".into()),
            workday_end: sea_orm::Set("18:00".into()),
            workdays_mask: sea_orm::Set(31),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        }
        .insert(self.db)
        .await?;

        let member = members::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            organization_id: sea_orm::Set(org.id),
            user_id: sea_orm::Set(owner.id),
            role: sea_orm::Set(Some("owner".into())),
            billable_rate: sea_orm::Set(None),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        member.insert(self.db).await?;
        Ok(org)
    }

    /// UserService::switchCurrentOrganization。
    pub async fn switch_current_organization(
        &self,
        user: &users::Model,
        organization_id: Uuid,
    ) -> KejianResult<()> {
        let mut active: users::ActiveModel = user.clone().into();
        active.current_team_id = sea_orm::Set(Some(organization_id));
        active.updated_at = sea_orm::Set(Some(Utc::now().naive_utc()));
        active.update(self.db).await?;
        Ok(())
    }
}

/// 生成个人默认工作空间名称（不再拼接 `'s Organization`）。
pub fn default_personal_org_name(user_name: &str) -> String {
    let first = user_name.split(' ').next().unwrap_or("").trim();
    if first.is_empty() {
        "个人空间".into()
    } else {
        first.to_string()
    }
}

/// Localization defaults（config('app.localization')）。
#[derive(Clone, Debug)]
pub struct LocalizationDefaults {
    pub currency: String,
    pub number_format: String,
    pub currency_format: String,
    pub date_format: String,
    pub interval_format: String,
    pub time_format: String,
}

impl LocalizationDefaults {
    pub fn for_locale(locale: &str) -> Self {
        Self::with_currency(crate::permissions::currency_for_locale(locale))
    }

    pub fn with_currency(currency: &str) -> Self {
        let code = currency.trim().to_ascii_uppercase();
        let currency = if code.is_empty() {
            "CNY".into()
        } else {
            code
        };
        LocalizationDefaults {
            currency,
            number_format: "point-comma".into(),
            currency_format: "symbol-before".into(),
            date_format: "hyphen-separated-yyyy-mm-dd".into(),
            interval_format: "hours-minutes".into(),
            time_format: "24-hours".into(),
        }
    }
}

impl Default for LocalizationDefaults {
    fn default() -> Self {
        Self::with_currency(crate::permissions::default_currency_for_env_locale())
    }
}

// ——— Charts (DashboardService) ———

impl Repositories<'_> {
    /// weeklyProjectOverview: 本周每项目秒数 + 'No project' 桶（已删/外部
    /// 项目的条目计入该桶）。
    pub async fn weekly_project_overview(
        &self,
        user_id: Uuid,
        organization_id: Uuid,
        week_start_utc: NaiveDateTime,
        week_end_utc: NaiveDateTime,
    ) -> KejianResult<Vec<(Option<Uuid>, i64)>> {
        let entries = time_entries::Entity::find()
            .filter(
                Condition::all()
                    .add(time_entries::Column::UserId.eq(user_id))
                    .add(time_entries::Column::OrganizationId.eq(organization_id))
                    .add(time_entries::Column::Type.eq("work"))
                    .add(time_entries::Column::Start.gte(week_start_utc))
                    .add(time_entries::Column::Start.lt(week_end_utc))
                    .add(time_entries::Column::DeletedAt.is_null()),
            )
            .all(self.db)
            .await?;
        let mut buckets: std::collections::HashMap<Option<Uuid>, i64> = Default::default();
        for e in &entries {
            let end = e.end_.unwrap_or_else(|| Utc::now().naive_utc());
            let secs = (end - e.start).num_seconds().max(0);
            *buckets.entry(e.project_id).or_default() += secs;
        }
        let org_projects: Vec<Uuid> = projects::Entity::find()
            .filter(projects::Column::OrganizationId.eq(organization_id))
            .filter(projects::Column::DeletedAt.is_null())
            .all(self.db)
            .await?
            .into_iter()
            .map(|p| p.id)
            .collect();
        let mut folded: Vec<(Option<Uuid>, i64)> = vec![];
        let mut none_total = 0i64;
        for (pid, secs) in buckets.drain() {
            match pid {
                Some(id) if org_projects.contains(&id) => folded.push((Some(id), secs)),
                _ => none_total += secs,
            }
        }
        if none_total > 0 || folded.is_empty() {
            folded.push((None, none_total));
        }
        folded.sort_by_key(|(_, secs)| -secs);
        Ok(folded)
    }

    /// latestTeamActivity: 最近活跃的 4 名成员。
    pub async fn latest_team_activity(
        &self,
        organization_id: Uuid,
    ) -> KejianResult<Vec<(members::Model, users::Model, time_entries::Model)>> {
        let entries = time_entries::Entity::find()
            .filter(time_entries::Column::OrganizationId.eq(organization_id))
            .filter(time_entries::Column::DeletedAt.is_null())
            .order_by_desc(time_entries::Column::Start)
            .all(self.db)
            .await?;
        // distinct on (member_id) 保留第一条（最新 start）。
        let mut seen = std::collections::HashSet::new();
        let mut picked: Vec<time_entries::Model> = vec![];
        for e in entries {
            if seen.insert(e.member_id) {
                picked.push(e);
                if picked.len() >= 4 {
                    break;
                }
            }
        }
        let mut out = vec![];
        for e in picked {
            let Some(member) = members::Entity::find_by_id(e.member_id)
                .filter(members::Column::OrganizationId.eq(organization_id))
                .filter(members::Column::DeletedAt.is_null())
                .one(self.db)
                .await?
            else {
                continue;
            };
            let Some(user) = users::Entity::find_by_id(member.user_id).one(self.db).await? else {
                continue;
            };
            out.push((member, user, e));
        }
        Ok(out)
    }

    /// latestTasks: 用户最近有工时的 4 个任务。
    pub async fn latest_tasks(
        &self,
        user_id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Vec<(tasks::Model, Option<projects::Model>)>> {
        let entries = time_entries::Entity::find()
            .filter(
                Condition::all()
                    .add(time_entries::Column::UserId.eq(user_id))
                    .add(time_entries::Column::OrganizationId.eq(organization_id))
                    .add(time_entries::Column::TaskId.is_not_null())
                    .add(time_entries::Column::DeletedAt.is_null()),
            )
            .order_by_desc(time_entries::Column::Start)
            .all(self.db)
            .await?;
        let mut latest_per_task: std::collections::HashMap<Uuid, NaiveDateTime> =
            Default::default();
        for e in &entries {
            if let Some(task_id) = e.task_id {
                latest_per_task
                    .entry(task_id)
                    .and_modify(|d| {
                        if e.start > *d {
                            *d = e.start;
                        }
                    })
                    .or_insert(e.start);
            }
        }
        let mut ranked: Vec<(Uuid, NaiveDateTime)> = latest_per_task.into_iter().collect();
        ranked.sort_by_key(|(_, dt)| std::cmp::Reverse(*dt));
        let mut out = vec![];
        for (task_id, _) in ranked.into_iter().take(4) {
            let Some(task) = tasks::Entity::find_by_id(task_id)
                .filter(tasks::Column::OrganizationId.eq(organization_id))
                .filter(tasks::Column::DeletedAt.is_null())
                .one(self.db)
                .await?
            else {
                continue;
            };
            let project = match task.project_id {
                // 收件箱任务（无项目）→ project None 桶。
                None => None,
                Some(pid) => {
                    projects::Entity::find_by_id(pid)
                        .filter(projects::Column::OrganizationId.eq(organization_id))
                        .filter(projects::Column::DeletedAt.is_null())
                        .one(self.db)
                        .await?
                }
            };
            out.push((task, project));
        }
        Ok(out)
    }

    /// total-weekly-* 图表共用的周/用户条目查询。
    pub async fn week_user_entries(
        &self,
        user_id: Uuid,
        organization_id: Uuid,
        week_start_utc: NaiveDateTime,
        week_end_utc: NaiveDateTime,
        work_only: bool,
        billable_only: bool,
    ) -> KejianResult<Vec<time_entries::Model>> {
        let mut cond = Condition::all()
            .add(time_entries::Column::UserId.eq(user_id))
            .add(time_entries::Column::OrganizationId.eq(organization_id))
            .add(time_entries::Column::Start.gte(week_start_utc))
            .add(time_entries::Column::Start.lt(week_end_utc))
            .add(time_entries::Column::DeletedAt.is_null());
        if work_only {
            cond = cond.add(time_entries::Column::Type.eq("work"));
        }
        if billable_only {
            cond = cond.add(time_entries::Column::Billable.eq(true));
        }
        Ok(time_entries::Entity::find().filter(cond).all(self.db).await?)
    }
}

// ——— Project members + user org fixups ———

impl Repositories<'_> {
    /// BillableRateService::updateTimeEntriesBillableRateForProjectMember:
    /// (member, project) 的计费条目 → project-member 费率。
    pub async fn update_time_entries_billable_rate_for_project_member(
        &self,
        pm: &project_members::Model,
    ) -> KejianResult<u64> {
        let patch = time_entries::ActiveModel {
            billable_rate: sea_orm::Set(pm.billable_rate),
            ..Default::default()
        };
        let res = time_entries::Entity::update_many()
            .set(patch)
            .filter(
                Condition::all()
                    .add(time_entries::Column::Billable.eq(true))
                    .add(time_entries::Column::MemberId.eq(pm.member_id))
                    .add(time_entries::Column::ProjectId.eq(pm.project_id))
                    .add(time_entries::Column::DeletedAt.is_null()),
            )
            .exec(self.db)
            .await?;
        Ok(res.rows_affected)
    }

    /// UserService::makeSureUserHasCurrentOrganization — current_team_id 被
    /// 清空后指向剩余的第一个组织。
    pub async fn make_sure_user_has_current_organization(
        &self,
        user: &users::Model,
    ) -> KejianResult<()> {
        // 重读：前一步 fixup 可能已更新 current_team_id。
        let user = users::Entity::find_by_id(user.id)
            .one(self.db)
            .await?
            .unwrap_or_else(|| user.clone());
        if user.current_team_id.is_some() {
            return Ok(());
        }
        let Some(m) = members::Entity::find()
            .filter(members::Column::UserId.eq(user.id))
            .filter(members::Column::DeletedAt.is_null())
            .order_by_asc(members::Column::CreatedAt)
            .one(self.db)
            .await?
        else {
            return Ok(());
        };
        let mut active: users::ActiveModel = user.clone().into();
        active = active.reset_all();
        active.current_team_id = sea_orm::Set(Some(m.organization_id));
        active.updated_at = sea_orm::Set(Some(Utc::now().naive_utc()));
        active.update(self.db).await?;
        Ok(())
    }

    /// UserService::makeSureUserHasAtLeastOneOrganization — 一个组织都不剩
    /// 时创建个人组织并切换。
    pub async fn make_sure_user_has_at_least_one_organization(
        &self,
        user: &users::Model,
    ) -> KejianResult<()> {
        let count = members::Entity::find()
            .filter(members::Column::UserId.eq(user.id))
            .filter(members::Column::DeletedAt.is_null())
            .count(self.db)
            .await?;
        if count > 0 {
            return Ok(());
        }
        let name = default_personal_org_name(&user.name);
        let defaults = LocalizationDefaults::default();
        let org = self
            .create_organization(&name, user, true, None, &defaults)
            .await?;
        self.switch_current_organization(user, org.id).await?;
        Ok(())
    }
}

// ——— Placeholder 成员操作 + 组织删除 ———

impl Repositories<'_> {
    /// DeletionService::deleteOrganization — 删除组织及其全部实体
    ///（含 M0004 新表；change_log 保留供审计）。
    pub async fn delete_organization(&self, organization_id: Uuid) -> KejianResult<()> {
        organization_invitations::Entity::delete_many()
            .filter(organization_invitations::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        time_entries::Entity::delete_many()
            .filter(time_entries::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        tags::Entity::delete_many()
            .filter(tags::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        task_dependencies::Entity::delete_many()
            .filter(task_dependencies::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        note_entity_refs::Entity::delete_many()
            .filter(note_entity_refs::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        note_links::Entity::delete_many()
            .filter(note_links::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        note_revisions::Entity::delete_many()
            .filter(note_revisions::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        notes::Entity::delete_many()
            .filter(notes::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        fixed_events::Entity::delete_many()
            .filter(fixed_events::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        member_leaves::Entity::delete_many()
            .filter(member_leaves::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        resource_calendars::Entity::delete_many()
            .filter(resource_calendars::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        ai_messages::Entity::delete_many()
            .filter(ai_messages::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        ai_pending_actions::Entity::delete_many()
            .filter(ai_pending_actions::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        ai_sessions::Entity::delete_many()
            .filter(ai_sessions::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        ai_providers::Entity::delete_many()
            .filter(ai_providers::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        sync_base_snapshots::Entity::delete_many()
            .filter(sync_base_snapshots::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        sync_conflicts::Entity::delete_many()
            .filter(sync_conflicts::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        sync_state::Entity::delete_many()
            .filter(sync_state::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        settings::Entity::delete_many()
            .filter(settings::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        tasks::Entity::delete_many()
            .filter(tasks::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        let project_ids: Vec<Uuid> = projects::Entity::find()
            .select_only()
            .column(projects::Column::Id)
            .filter(projects::Column::OrganizationId.eq(organization_id))
            .into_tuple::<Uuid>()
            .all(self.db)
            .await?;
        if !project_ids.is_empty() {
            project_members::Entity::delete_many()
                .filter(project_members::Column::ProjectId.is_in(project_ids))
                .exec(self.db)
                .await?;
        }
        projects::Entity::delete_many()
            .filter(projects::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        clients::Entity::delete_many()
            .filter(clients::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        reports::Entity::delete_many()
            .filter(reports::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        members::Entity::delete_many()
            .filter(members::Column::OrganizationId.eq(organization_id))
            .exec(self.db)
            .await?;
        organizations::Entity::delete_by_id(organization_id)
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// MemberService::makeMemberToPlaceholder: 复制用户为 placeholder、
    /// 重指派实体、修复原用户的 current_team。
    pub async fn make_member_to_placeholder(
        &self,
        member: &members::Model,
        user: &users::Model,
        fixup_current_org: bool,
    ) -> KejianResult<users::Model> {
        let now = Utc::now().naive_utc();

        if user.current_team_id == Some(member.organization_id) {
            let mut ua: users::ActiveModel = user.clone().into();
            ua = ua.reset_all();
            ua.current_team_id = sea_orm::Set(None);
            ua.updated_at = sea_orm::Set(Some(now));
            ua.update(self.db).await?;
        }

        // 复制用户为绑定该组织的 placeholder。
        let placeholder = users::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            name: sea_orm::Set(user.name.clone()),
            email: sea_orm::Set(user.email.clone()),
            pending_email: sea_orm::Set(None),
            email_verified_at: sea_orm::Set(None),
            password: sea_orm::Set(None),
            two_factor_secret: sea_orm::Set(None),
            two_factor_recovery_codes: sea_orm::Set(None),
            two_factor_confirmed_at: sea_orm::Set(None),
            remember_token: sea_orm::Set(None),
            is_placeholder: sea_orm::Set(true),
            current_team_id: sea_orm::Set(Some(member.organization_id)),
            profile_photo_path: sea_orm::Set(None),
            timezone: sea_orm::Set(user.timezone.clone()),
            week_start: sea_orm::Set(user.week_start.clone()),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
        }
        .insert(self.db)
        .await?;

        // 成员重绑 placeholder 用户，角色 placeholder。
        let mut ma: members::ActiveModel = member.clone().into();
        ma = ma.reset_all();
        ma.user_id = sea_orm::Set(placeholder.id);
        ma.role = sea_orm::Set(Some("placeholder".into()));
        ma.updated_at = sea_orm::Set(Some(now));
        ma.update(self.db).await?;

        // 原用户的实体改指 placeholder 用户（仅 user_id —— member_id 不动，
        // PHP assignOrganizationEntitiesToDifferentUser）。
        time_entries::Entity::update_many()
            .set(time_entries::ActiveModel {
                user_id: sea_orm::Set(placeholder.id),
                ..Default::default()
            })
            .filter(
                Condition::all()
                    .add(time_entries::Column::OrganizationId.eq(member.organization_id))
                    .add(time_entries::Column::UserId.eq(user.id)),
            )
            .exec(self.db)
            .await?;
        let org_project_ids: Vec<Uuid> = projects::Entity::find()
            .select_only()
            .column(projects::Column::Id)
            .filter(projects::Column::OrganizationId.eq(member.organization_id))
            .into_tuple::<Uuid>()
            .all(self.db)
            .await?;
        if !org_project_ids.is_empty() {
            project_members::Entity::update_many()
                .set(project_members::ActiveModel {
                    user_id: sea_orm::Set(placeholder.id),
                    ..Default::default()
                })
                .filter(
                    Condition::all()
                        .add(project_members::Column::UserId.eq(user.id))
                        .add(project_members::Column::ProjectId.is_in(org_project_ids)),
                )
                .exec(self.db)
                .await?;
        }

        if fixup_current_org {
            let fresh = users::Entity::find_by_id(user.id)
                .one(self.db)
                .await?
                .unwrap_or_else(|| user.clone());
            self.make_sure_user_has_at_least_one_organization(&fresh)
                .await?;
            self.make_sure_user_has_current_organization(&fresh)
                .await?;
        }
        Ok(placeholder)
    }

    /// MemberService::mergeInto — placeholder 成员的实体改指目标成员，
    /// 删除 placeholder 成员与用户。
    pub async fn merge_member_into(
        &self,
        from: &members::Model,
        from_user: &users::Model,
        to: &members::Model,
    ) -> KejianResult<()> {
        let txn = self.db.begin().await?;
        time_entries::Entity::update_many()
            .set(time_entries::ActiveModel {
                user_id: sea_orm::Set(to.user_id),
                member_id: sea_orm::Set(to.id),
                ..Default::default()
            })
            .filter(
                Condition::all()
                    .add(time_entries::Column::MemberId.eq(from.id))
                    .add(time_entries::Column::OrganizationId.eq(from.organization_id)),
            )
            .exec(&txn)
            .await?;
        project_members::Entity::update_many()
            .set(project_members::ActiveModel {
                user_id: sea_orm::Set(to.user_id),
                member_id: sea_orm::Set(to.id),
                ..Default::default()
            })
            .filter(
                Condition::all()
                    .add(project_members::Column::MemberId.eq(from.id))
                    .add(project_members::Column::UserId.eq(from_user.id)),
            )
            .exec(&txn)
            .await?;
        members::Entity::delete_by_id(from.id).exec(&txn).await?;
        users::Entity::delete_by_id(from_user.id).exec(&txn).await?;
        txn.commit().await?;
        Ok(())
    }
}

// ——— Export (ExportService) ———

impl Repositories<'_> {
    pub async fn export_rows(&self, organization_id: Uuid) -> KejianResult<ExportData> {
        let orgs = organizations::Entity::find_by_id(organization_id)
            .one(self.db)
            .await?
            .ok_or_else(|| not_found("App\\Models\\Organization"))?;
        Ok(ExportData {
            organizations: orgs,
            invitations: organization_invitations::Entity::find()
                .filter(organization_invitations::Column::OrganizationId.eq(organization_id))
                .filter(organization_invitations::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
            time_entries: time_entries::Entity::find()
                .filter(time_entries::Column::OrganizationId.eq(organization_id))
                .filter(time_entries::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
            clients: clients::Entity::find()
                .filter(clients::Column::OrganizationId.eq(organization_id))
                .filter(clients::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
            projects: projects::Entity::find()
                .filter(projects::Column::OrganizationId.eq(organization_id))
                .filter(projects::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
            project_members: {
                // 只导出本组织项目的成员关系（多租户边界）。
                let org_project_ids: Vec<Uuid> = projects::Entity::find()
                    .select_only()
                    .column(projects::Column::Id)
                    .filter(projects::Column::OrganizationId.eq(organization_id))
                    .into_tuple::<Uuid>()
                    .all(self.db)
                    .await?;
                if org_project_ids.is_empty() {
                    vec![]
                } else {
                    project_members::Entity::find()
                        .filter(project_members::Column::ProjectId.is_in(org_project_ids))
                        .filter(project_members::Column::DeletedAt.is_null())
                        .all(self.db)
                        .await?
                }
            },
            members: members::Entity::find()
                .filter(members::Column::OrganizationId.eq(organization_id))
                .filter(members::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
            tasks: tasks::Entity::find()
                .filter(tasks::Column::OrganizationId.eq(organization_id))
                .filter(tasks::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
            tags: tags::Entity::find()
                .filter(tags::Column::OrganizationId.eq(organization_id))
                .filter(tags::Column::DeletedAt.is_null())
                .all(self.db)
                .await?,
        })
    }
}

pub struct ExportData {
    pub organizations: organizations::Model,
    pub invitations: Vec<organization_invitations::Model>,
    pub time_entries: Vec<time_entries::Model>,
    pub clients: Vec<clients::Model>,
    pub projects: Vec<projects::Model>,
    pub project_members: Vec<project_members::Model>,
    pub members: Vec<members::Model>,
    pub tasks: Vec<tasks::Model>,
    pub tags: Vec<tags::Model>,
}

// ——— Fortify: register + login ———

impl Repositories<'_> {
    /// CreateNewUser: 注册（argon2 哈希）、处理已接受邀请、无组织时兜底
    /// 个人组织。
    pub async fn register_user(
        &self,
        name: &str,
        email: &str,
        password: &str,
        timezone: &str,
        week_start: &str,
        verify_email: bool,
    ) -> KejianResult<users::Model> {
        let email = email.trim().to_lowercase();
        // 非 placeholder 用户中唯一（partial index 守卫）。
        let exists = users::Entity::find()
            .filter(
                Condition::all()
                    .add(users::Column::Email.eq(email.clone()))
                    .add(users::Column::IsPlaceholder.eq(false)),
            )
            .one(self.db)
            .await?
            .is_some();
        if exists {
            return Err(KejianError::BadRequest(
                "The email has already been taken.".into(),
            ));
        }

        let salt =
            argon2::password_hash::SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
        let argon = argon2::Argon2::default();
        let hash = argon
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| KejianError::BadRequest(format!("hash error: {e}")))?
            .to_string();
        let now = Utc::now().naive_utc();

        let user = users::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            name: sea_orm::Set(name.to_string()),
            email: sea_orm::Set(email.clone()),
            email_verified_at: sea_orm::Set(verify_email.then_some(now)),
            password: sea_orm::Set(Some(hash)),
            is_placeholder: sea_orm::Set(false),
            timezone: sea_orm::Set(timezone.to_string()),
            week_start: sea_orm::Set(week_start.to_string()),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        }
        .insert(self.db)
        .await?;

        // InvitationService::processAcceptedInvitations —— 已接受邀请转为
        // 成员关系。
        let accepted = organization_invitations::Entity::find()
            .filter(
                Condition::all()
                    .add(organization_invitations::Column::Email.eq(email.clone()))
                    .add(organization_invitations::Column::AcceptedAt.is_not_null())
                    .add(organization_invitations::Column::DeletedAt.is_null()),
            )
            .all(self.db)
            .await?;
        for invitation in accepted {
            let role = Role::from_value(invitation.role.as_deref().unwrap_or(""))
                .unwrap_or(Role::Employee);
            self.add_member(&user, invitation.organization_id, role).await?;
            organization_invitations::Entity::delete_by_id(invitation.id)
                .exec(self.db)
                .await?;
        }

        // 无组织 → 创建个人组织（UserService::createUser）。
        let memberships = members::Entity::find()
            .filter(members::Column::UserId.eq(user.id))
            .count(self.db)
            .await?;
        if memberships == 0 {
            let name = default_personal_org_name(&name);
            let defaults = LocalizationDefaults::default();
            let org = self
                .create_organization(&name, &user, true, None, &defaults)
                .await?;
            self.switch_current_organization(&user, org.id).await?;
        }

        // 重取：switch_current_organization 插入后更新了 current_team_id。
        let fresh = users::Entity::find_by_id(user.id).one(self.db).await?;
        Ok(fresh.unwrap_or(user))
    }

    /// MemberService::addMember（简化：无 placeholder 合并）。
    pub async fn add_member(
        &self,
        user: &users::Model,
        organization_id: Uuid,
        role: Role,
    ) -> KejianResult<members::Model> {
        let now = Utc::now().naive_utc();
        let member = members::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            organization_id: sea_orm::Set(organization_id),
            user_id: sea_orm::Set(user.id),
            role: sea_orm::Set(Some(role.value().to_string())),
            billable_rate: sea_orm::Set(None),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        Ok(member.insert(self.db).await?)
    }

    /// Fortify authenticateUsing: 非 placeholder 用户 + 密码校验。
    pub async fn login_user(
        &self,
        email: &str,
        password: &str,
    ) -> KejianResult<Option<users::Model>> {
        let user = users::Entity::find()
            .filter(
                Condition::all()
                    .add(users::Column::Email.eq(email.trim().to_lowercase()))
                    .add(users::Column::IsPlaceholder.eq(false)),
            )
            .one(self.db)
            .await?;
        let Some(user) = user else {
            return Ok(None);
        };
        let Some(hash) = &user.password else {
            return Ok(None);
        };
        let parsed = argon2::PasswordHash::new(hash)
            .map_err(|e| KejianError::BadRequest(format!("hash parse: {e}")))?;
        if argon2::Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
        {
            Ok(Some(user))
        } else {
            Ok(None)
        }
    }

    /// 为用户签发个人访问令牌（Passport 个人访问语义；统一委托 `oauth::Passport` 仅存哈希）。
    pub async fn issue_token(&self, user: &users::Model, name: &str) -> KejianResult<String> {
        let scopes = [
            "read".to_string(),
            "create".to_string(),
            "update".to_string(),
            "delete".to_string(),
        ];
        let issued = crate::oauth::Passport { db: self.db }
            .create_personal_access_token(user.id, name, &scopes)
            .await?;
        Ok(issued.access_token)
    }
}

// ——— Reports (ReportController) ———

impl Repositories<'_> {
    pub async fn report_find_in_org(
        &self,
        id: Uuid,
        organization_id: Uuid,
    ) -> KejianResult<Option<reports::Model>> {
        Ok(reports::Entity::find()
            .filter(
                Condition::all()
                    .add(reports::Column::Id.eq(id))
                    .add(reports::Column::OrganizationId.eq(organization_id))
                    .add(reports::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?)
    }

    pub async fn report_list_page(
        &self,
        organization_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> KejianResult<(Vec<reports::Model>, i64)> {
        let rows = reports::Entity::find()
            .filter(reports::Column::OrganizationId.eq(organization_id))
            .filter(reports::Column::DeletedAt.is_null())
            .order_by_desc(reports::Column::CreatedAt)
            .order_by_asc(reports::Column::Id)
            .offset(offset as u64)
            .limit(limit as u64)
            .all(self.db)
            .await?;
        let total = reports::Entity::find()
            .filter(reports::Column::OrganizationId.eq(organization_id))
            .filter(reports::Column::DeletedAt.is_null())
            .count(self.db)
            .await? as i64;
        Ok((rows, total))
    }

    /// PHP store: 校验 + 组装 properties JSON（id 列表的 uuid/NONE 检查；
    /// 时区遗留映射跳过——直接校验）。
    pub fn report_properties_from_body(
        body: &crate::requests::ReportPropertiesBody,
        user_week_start: &str,
        user_timezone: &str,
    ) -> KejianResult<serde_json::Value> {
        let uuids = |list: &Option<Vec<String>>, label: &str| -> KejianResult<Option<Vec<String>>> {
            list.as_ref()
                .map(|ids| {
                    ids.iter()
                        .map(|id| {
                            if id == crate::requests::NONE_SENTINEL
                                || Uuid::parse_str(id).is_ok()
                            {
                                Ok(id.clone())
                            } else {
                                Err(KejianError::BadRequest(format!(
                                    "{label} must be uuids or 'none'"
                                )))
                            }
                        })
                        .collect()
                })
                .transpose()
        };
        let member_ids = uuids(&body.member_ids, "member_ids")?;
        let client_ids = uuids(&body.client_ids, "client_ids")?;
        let project_ids = uuids(&body.project_ids, "project_ids")?;
        let tag_ids = uuids(&body.tag_ids, "tag_ids")?;
        let task_ids = uuids(&body.task_ids, "task_ids")?;
        for (label, dt) in [("start", &body.start), ("end", &body.end)] {
            if crate::requests::parse_utc_fixed(dt).is_none() {
                return Err(KejianError::BadRequest(format!(
                    "{label} has invalid format"
                )));
            }
        }
        if body.group.is_empty() || body.sub_group.is_empty() || body.history_group.is_empty() {
            return Err(KejianError::BadRequest(
                "group/sub_group/history_group are required".into(),
            ));
        }
        Ok(serde_json::json!({
            "group": body.group,
            "subGroup": body.sub_group,
            "historyGroup": body.history_group,
            "weekStart": body.week_start.clone().unwrap_or_else(|| user_week_start.to_string()),
            "timezone": body.timezone.clone().unwrap_or_else(|| user_timezone.to_string()),
            "start": body.start,
            "end": body.end,
            "active": body.active,
            "memberIds": member_ids,
            "billable": body.billable,
            "clientIds": client_ids,
            "projectIds": project_ids,
            "tagIds": tag_ids,
            "tagMatchType": body.tag_match_type,
            "taskIds": task_ids,
            "roundingType": body.rounding_type,
            "roundingMinutes": body.rounding_minutes,
            "timeEntryType": body.time_entry_type,
        }))
    }

    pub async fn report_insert(
        &self,
        organization_id: Uuid,
        name: &str,
        description: Option<&str>,
        is_public: bool,
        public_until: Option<NaiveDateTime>,
        properties: serde_json::Value,
    ) -> KejianResult<reports::Model> {
        let now = Utc::now().naive_utc();
        let share_secret = is_public.then(generate_share_secret);
        let active = reports::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            name: sea_orm::Set(name.to_string()),
            description: sea_orm::Set(description.map(String::from)),
            organization_id: sea_orm::Set(organization_id),
            is_public: sea_orm::Set(is_public),
            public_until: sea_orm::Set(public_until),
            share_secret: sea_orm::Set(share_secret),
            properties: sea_orm::Set(properties),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        Ok(active.insert(self.db).await?)
    }
}

fn generate_share_secret() -> String {
    use rand::Rng;
    const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..40)
        .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
        .collect()
}

// ——— Import (Generic CSV + Solidtime ZIP 的仓储原语；解析器在 kejian-import) ———

/// Import report counters (ReportDto)。
#[derive(Default, Clone, Copy, Debug, serde::Serialize)]
pub struct ImportReport {
    pub clients_created: i64,
    pub projects_created: i64,
    pub tasks_created: i64,
    pub time_entries_created: i64,
    pub tags_created: i64,
    pub users_created: i64,
}

impl ImportReport {
    pub fn to_array(&self) -> serde_json::Value {
        serde_json::json!({
            "clients": { "created": self.clients_created },
            "projects": { "created": self.projects_created },
            "tasks": { "created": self.tasks_created },
            "time_entries": { "created": self.time_entries_created },
            "tags": { "created": self.tags_created },
            "users": { "created": self.users_created },
        })
    }
}

#[derive(Default)]
pub struct ImporterIds {
    pub client: std::collections::HashMap<String, Uuid>,
    pub project: std::collections::HashMap<String, Uuid>,
    pub task: std::collections::HashMap<String, Uuid>,
    pub tag: std::collections::HashMap<String, Uuid>,
    pub user: std::collections::HashMap<String, (Uuid, Uuid)>, // user id + member id
    /// 导出成员 id → (new user id, new member id)
    pub member: std::collections::HashMap<String, (Uuid, Uuid)>,
}

impl Repositories<'_> {
    /// ImportDatabaseHelper semantics for tags: find-or-create by name。
    pub async fn import_tag(
        &self,
        ids: &mut ImporterIds,
        organization_id: Uuid,
        name: &str,
    ) -> KejianResult<(Uuid, bool)> {
        if let Some(id) = ids.tag.get(name) {
            return Ok((*id, false));
        }
        let existing = tags::Entity::find()
            .filter(
                Condition::all()
                    .add(tags::Column::OrganizationId.eq(organization_id))
                    .add(tags::Column::Name.eq(name))
                    .add(tags::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?;
        let (id, created) = match existing {
            Some(t) => (t.id, false),
            None => {
                let now = Utc::now().naive_utc();
                let t = tags::ActiveModel {
                    id: sea_orm::Set(Uuid::new_v4()),
                    name: sea_orm::Set(name.to_string()),
                    organization_id: sea_orm::Set(organization_id),
                    created_at: sea_orm::Set(Some(now)),
                    updated_at: sea_orm::Set(Some(now)),
                    ..Default::default()
                }
                .insert(self.db)
                .await?;
                (t.id, true)
            }
        };
        ids.tag.insert(name.to_string(), id);
        Ok((id, created))
    }

    pub async fn import_client(
        &self,
        ids: &mut ImporterIds,
        organization_id: Uuid,
        name: &str,
        external: Option<&str>,
        archived: bool,
    ) -> KejianResult<(Uuid, bool)> {
        if let Some(ext) = external
            && let Some(id) = ids.client.get(ext)
        {
            return Ok((*id, false));
        }
        let existing = clients::Entity::find()
            .filter(
                Condition::all()
                    .add(clients::Column::OrganizationId.eq(organization_id))
                    .add(clients::Column::Name.eq(name))
                    .add(clients::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?;
        let (id, created) = match existing {
            Some(c) => (c.id, false),
            None => {
                let now = Utc::now().naive_utc();
                let c = clients::ActiveModel {
                    id: sea_orm::Set(Uuid::new_v4()),
                    name: sea_orm::Set(name.to_string()),
                    organization_id: sea_orm::Set(organization_id),
                    archived_at: sea_orm::Set(archived.then_some(now)),
                    created_at: sea_orm::Set(Some(now)),
                    updated_at: sea_orm::Set(Some(now)),
                    ..Default::default()
                }
                .insert(self.db)
                .await?;
                (c.id, true)
            }
        };
        if let Some(ext) = external {
            ids.client.insert(ext.to_string(), id);
        }
        Ok((id, created))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn import_project(
        &self,
        ids: &mut ImporterIds,
        organization_id: Uuid,
        name: &str,
        client_id: Option<Uuid>,
        external: Option<&str>,
        color: &str,
        is_billable: bool,
        billable_rate: Option<i32>,
        is_public: bool,
        archived: bool,
    ) -> KejianResult<(Uuid, bool)> {
        if let Some(ext) = external
            && let Some(id) = ids.project.get(ext)
        {
            return Ok((*id, false));
        }
        let existing = projects::Entity::find()
            .filter(
                Condition::all()
                    .add(projects::Column::OrganizationId.eq(organization_id))
                    .add(projects::Column::Name.eq(name))
                    // `.eq(None)` 会编译成 "client_id = NULL"（恒假）→ 重复
                    // 导入无客户项目会重复建档；null 视作独立分组。
                    .add(match client_id {
                        Some(cid) => Condition::all().add(projects::Column::ClientId.eq(cid)),
                        None => Condition::all().add(projects::Column::ClientId.is_null()),
                    })
                    .add(projects::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?;
        let (id, created) = match existing {
            Some(p) => (p.id, false),
            None => {
                let now = Utc::now().naive_utc();
                let p = projects::ActiveModel {
                    id: sea_orm::Set(Uuid::new_v4()),
                    name: sea_orm::Set(name.to_string()),
                    color: sea_orm::Set(color.to_string()),
                    billable_rate: sea_orm::Set(billable_rate),
                    is_public: sea_orm::Set(is_public),
                    client_id: sea_orm::Set(client_id),
                    organization_id: sea_orm::Set(organization_id),
                    is_billable: sea_orm::Set(is_billable),
                    archived_at: sea_orm::Set(archived.then_some(now)),
                    created_at: sea_orm::Set(Some(now)),
                    updated_at: sea_orm::Set(Some(now)),
                    ..Default::default()
                }
                .insert(self.db)
                .await?;
                (p.id, true)
            }
        };
        if let Some(ext) = external {
            ids.project.insert(ext.to_string(), id);
        }
        Ok((id, created))
    }

    /// `project_id` 可空（收件箱保持，pagico3 导入器依赖）。
    #[allow(clippy::too_many_arguments)]
    pub async fn import_task(
        &self,
        ids: &mut ImporterIds,
        organization_id: Uuid,
        project_id: Option<Uuid>,
        name: &str,
        external: Option<&str>,
        done_at: Option<NaiveDateTime>,
    ) -> KejianResult<(Uuid, bool)> {
        if let Some(ext) = external
            && let Some(id) = ids.task.get(ext)
        {
            return Ok((*id, false));
        }
        let mut cond = Condition::all()
            .add(tasks::Column::OrganizationId.eq(organization_id))
            .add(tasks::Column::Name.eq(name));
        cond = cond.add(match project_id {
            Some(pid) => Condition::all().add(tasks::Column::ProjectId.eq(pid)),
            None => Condition::all().add(tasks::Column::ProjectId.is_null()),
        });
        cond = cond.add(tasks::Column::DeletedAt.is_null());
        let existing = tasks::Entity::find().filter(cond).one(self.db).await?;
        let (id, created) = match existing {
            Some(t) => (t.id, false),
            None => {
                let now = Utc::now().naive_utc();
                let status = if done_at.is_some() { "done" } else { "todo" };
                let t = tasks::ActiveModel {
                    id: sea_orm::Set(Uuid::new_v4()),
                    name: sea_orm::Set(name.to_string()),
                    project_id: sea_orm::Set(project_id),
                    organization_id: sea_orm::Set(organization_id),
                    done_at: sea_orm::Set(done_at),
                    status: sea_orm::Set(status.to_string()),
                    created_at: sea_orm::Set(Some(now)),
                    updated_at: sea_orm::Set(Some(now)),
                    ..Default::default()
                }
                .insert(self.db)
                .await?;
                (t.id, true)
            }
        };
        if let Some(ext) = external {
            ids.task.insert(ext.to_string(), id);
        }
        Ok((id, created))
    }

    /// Placeholder user + member（按 email）——PHP 校验规则：
    /// name required|max:255, timezone required。
    pub async fn import_user_member(
        &self,
        ids: &mut ImporterIds,
        organization_id: Uuid,
        email: &str,
        name: &str,
        external: Option<&str>,
        member_external: Option<&str>,
    ) -> KejianResult<((Uuid, Uuid), bool)> {
        if let Some(ext) = external
            && let Some(pair) = ids.user.get(ext)
        {
            return Ok((*pair, false));
        }
        let existing = users::Entity::find()
            .filter(users::Column::Email.eq(email.to_lowercase()))
            .one(self.db)
            .await?;
        let user_id = match existing.as_ref() {
            Some(u) => u.id,
            None => {
                let now = Utc::now().naive_utc();
                users::ActiveModel {
                    id: sea_orm::Set(Uuid::new_v4()),
                    name: sea_orm::Set(name.to_string()),
                    email: sea_orm::Set(email.to_lowercase()),
                    is_placeholder: sea_orm::Set(true),
                    timezone: sea_orm::Set("UTC".into()),
                    week_start: sea_orm::Set("monday".into()),
                    created_at: sea_orm::Set(Some(now)),
                    updated_at: sea_orm::Set(Some(now)),
                    ..Default::default()
                }
                .insert(self.db)
                .await?
                .id
            }
        };
        let now = Utc::now().naive_utc();
        // 复用 (user, org) 已有成员关系 —— CSV 里用户会重复出现。
        let existing_member = members::Entity::find()
            .filter(
                Condition::all()
                    .add(members::Column::UserId.eq(user_id))
                    .add(members::Column::OrganizationId.eq(organization_id))
                    .add(members::Column::DeletedAt.is_null()),
            )
            .one(self.db)
            .await?;
        let member_id = match existing_member {
            Some(m) => m.id,
            None => {
                members::ActiveModel {
                    id: sea_orm::Set(Uuid::new_v4()),
                    organization_id: sea_orm::Set(organization_id),
                    user_id: sea_orm::Set(user_id),
                    role: sea_orm::Set(Some("placeholder".into())),
                    created_at: sea_orm::Set(Some(now)),
                    updated_at: sea_orm::Set(Some(now)),
                    ..Default::default()
                }
                .insert(self.db)
                .await?
                .id
            }
        };
        let pair = (user_id, member_id);
        let created = existing.is_none();
        if let Some(ext) = external {
            ids.user.insert(ext.to_string(), pair);
        }
        if let Some(mext) = member_external {
            ids.member.insert(mext.to_string(), pair);
        }
        Ok((pair, created))
    }

    /// 插入导入的工时条目（含 billable_rate 级联）。
    #[allow(clippy::too_many_arguments)]
    pub async fn import_time_entry(
        &self,
        organization_id: Uuid,
        user_id: Uuid,
        member_id: Uuid,
        project_id: Option<Uuid>,
        client_id: Option<Uuid>,
        task_id: Option<Uuid>,
        description: &str,
        billable: bool,
        tags: Vec<Uuid>,
        start: NaiveDateTime,
        end: Option<NaiveDateTime>,
    ) -> KejianResult<Uuid> {
        let now = Utc::now().naive_utc();
        let rate = if billable {
            self.billable_rate_cascade(organization_id, member_id, project_id)
                .await?
        } else {
            None
        };
        let entry = time_entries::ActiveModel {
            id: sea_orm::Set(Uuid::new_v4()),
            description: sea_orm::Set(description.to_string()),
            start: sea_orm::Set(start),
            end_: sea_orm::Set(end),
            billable_rate: sea_orm::Set(rate),
            billable: sea_orm::Set(billable),
            type_: sea_orm::Set("work".into()),
            tags: sea_orm::Set(serde_json::to_value(tags).unwrap_or_default()),
            user_id: sea_orm::Set(user_id),
            member_id: sea_orm::Set(member_id),
            is_imported: sea_orm::Set(true),
            organization_id: sea_orm::Set(organization_id),
            project_id: sea_orm::Set(project_id),
            client_id: sea_orm::Set(client_id),
            task_id: sea_orm::Set(task_id),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            ..Default::default()
        };
        Ok(entry.insert(self.db).await?.id)
    }
}

// ——— Still-running reminder mail ———

impl Repositories<'_> {
    /// 找出运行超过 8h、未发过提醒、非 placeholder 用户的运行中条目，
    /// 排队提醒邮件并盖戳。
    pub async fn send_still_running_mails(&self) -> KejianResult<u64> {
        let threshold = (Utc::now() - chrono::Duration::hours(8)).naive_utc();
        let running = time_entries::Entity::find()
            .filter(time_entries::Column::End.is_null())
            .filter(time_entries::Column::Start.lt(threshold))
            .filter(time_entries::Column::StillActiveEmailSentAt.is_null())
            .filter(time_entries::Column::DeletedAt.is_null())
            .order_by_asc(time_entries::Column::CreatedAt)
            .all(self.db)
            .await?;

        let transport = crate::mail::MailTransport::from_env();
        let mut sent = 0u64;
        for entry in &running {
            let Some(user) = users::Entity::find_by_id(entry.user_id)
                .one(self.db)
                .await?
            else {
                continue;
            };
            if user.is_placeholder {
                continue;
            }
            transport
                .queue(crate::mail::QueuedMail {
                    to: user.email.clone(),
                    subject: crate::mail::subject_for("emails.time-entry-still-running")
                        .to_string(),
                    template: "emails.time-entry-still-running".into(),
                    view_data: serde_json::json!({
                        "timeEntryId": entry.id,
                        "userId": user.id,
                        "start": entry.start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                    }),
                    queued_at: Utc::now(),
                })
                .map_err(KejianError::BadRequest)?;
            sent += 1;

            // 盖 still_active_email_sent_at（PHP 非 dry-run 行为）。
            let mut active: time_entries::ActiveModel = entry.clone().into();
            active = active.reset_all();
            active.still_active_email_sent_at = sea_orm::Set(Some(Utc::now().naive_utc()));
            active.updated_at = sea_orm::Set(Some(Utc::now().naive_utc()));
            active.update(self.db).await?;
        }
        Ok(sent)
    }
}

// ——— 变更日志（change_log 写入原语；推送/拉取协议在 kejian-sync）———

impl Repositories<'_> {
    /// 追加一条变更日志（`change_log` 自增 seq）。本地写入 `sync_seq=0`，
    /// 推送成功后由 kejian-sync 回填。
    pub async fn append_change_log(
        &self,
        organization_id: Uuid,
        entity_type: &str,
        entity_id: Uuid,
        op: &str,
        version: i64,
        device_id: &str,
        actor_user_id: Option<Uuid>,
        payload_json: Option<serde_json::Value>,
    ) -> KejianResult<change_log::Model> {
        let active = change_log::ActiveModel {
            seq: sea_orm::ActiveValue::NotSet,
            organization_id: sea_orm::Set(organization_id),
            entity_type: sea_orm::Set(entity_type.to_string()),
            entity_id: sea_orm::Set(entity_id),
            op: sea_orm::Set(op.to_string()),
            version: sea_orm::Set(version),
            changed_at: sea_orm::Set(Utc::now()),
            device_id: sea_orm::Set(device_id.to_string()),
            actor_user_id: sea_orm::Set(actor_user_id),
            payload_json: sea_orm::Set(payload_json.unwrap_or(serde_json::Value::Null)),
        };
        Ok(active.insert(self.db).await?)
    }

    /// `seq > since` 的组织内变更（pull 增量；升序）。
    pub async fn changes_since(
        &self,
        organization_id: Uuid,
        since_seq: i64,
        limit: u64,
    ) -> KejianResult<Vec<change_log::Model>> {
        Ok(change_log::Entity::find()
            .filter(change_log::Column::OrganizationId.eq(organization_id))
            .filter(change_log::Column::Seq.gt(since_seq))
            .order_by_asc(change_log::Column::Seq)
            .limit(limit)
            .all(self.db)
            .await?)
    }

    /// 并发安全地写入或更新组织设置（兼容软删行复活；插入撞唯一约束时回退重查并更新）。
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_setting(
        &self,
        organization_id: Uuid,
        scope: &str,
        key: &str,
        value_json: serde_json::Value,
        actor_user_id: Option<Uuid>,
        device_id: Option<&str>,
    ) -> KejianResult<settings::Model> {
        let now = Utc::now().naive_utc();
        let existing = settings::Entity::find()
            .filter(settings::Column::OrganizationId.eq(organization_id))
            .filter(settings::Column::Scope.eq(scope))
            .filter(settings::Column::Key.eq(key))
            .one(self.db)
            .await?;
        if let Some(m) = existing {
            let next_ver = m.sync_version + 1;
            let mut am: settings::ActiveModel = m.into();
            am = am.reset_all();
            am.value_json = sea_orm::Set(value_json);
            am.updated_at = sea_orm::Set(Some(now));
            am.deleted_at = sea_orm::Set(None);
            am.sync_seq = sea_orm::Set(0);
            am.sync_version = sea_orm::Set(next_ver);
            am.last_modified_by = sea_orm::Set(actor_user_id);
            am.last_device_id = sea_orm::Set(device_id.map(str::to_string));
            return Ok(am.update(self.db).await?);
        }

        let sid = if scope == "synced" {
            crate::timeline_colors::synced_setting_id(organization_id, key)
        } else {
            Uuid::new_v4()
        };
        let insert_res = settings::ActiveModel {
            id: sea_orm::Set(sid),
            key: sea_orm::Set(key.to_string()),
            scope: sea_orm::Set(scope.to_string()),
            organization_id: sea_orm::Set(Some(organization_id)),
            value_json: sea_orm::Set(value_json.clone()),
            created_at: sea_orm::Set(Some(now)),
            updated_at: sea_orm::Set(Some(now)),
            sync_seq: sea_orm::Set(0),
            sync_version: sea_orm::Set(1),
            deleted_at: sea_orm::Set(None),
            last_modified_by: sea_orm::Set(actor_user_id),
            last_device_id: sea_orm::Set(device_id.map(str::to_string)),
        }
        .insert(self.db)
        .await;

        match insert_res {
            Ok(saved) => Ok(saved),
            Err(insert_err) => {
                // 并发插入命中唯一索引时重查一次并转为更新，避免竞态报 500。
                let retry = settings::Entity::find()
                    .filter(settings::Column::OrganizationId.eq(organization_id))
                    .filter(settings::Column::Scope.eq(scope))
                    .filter(settings::Column::Key.eq(key))
                    .one(self.db)
                    .await?;
                if let Some(m) = retry {
                    let next_ver = m.sync_version + 1;
                    let mut am: settings::ActiveModel = m.into();
                    am = am.reset_all();
                    am.value_json = sea_orm::Set(value_json);
                    am.updated_at = sea_orm::Set(Some(now));
                    am.deleted_at = sea_orm::Set(None);
                    am.sync_seq = sea_orm::Set(0);
                    am.sync_version = sea_orm::Set(next_ver);
                    am.last_modified_by = sea_orm::Set(actor_user_id);
                    am.last_device_id = sea_orm::Set(device_id.map(str::to_string));
                    Ok(am.update(self.db).await?)
                } else {
                    Err(insert_err.into())
                }
            }
        }
    }
}
