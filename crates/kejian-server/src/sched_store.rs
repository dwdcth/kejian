//! `kejian-sched` 的 SeaORM 适配器（[`ScheduleStore`] 实现）。

use std::collections::HashMap;

use chrono::{TimeZone, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    TransactionTrait,
};
use kejian_core::entities::{
    fixed_events, member_leaves, members, organizations, resource_calendars, task_dependencies,
    tasks, time_entries, users,
};
use kejian_core::{Id, KejianError, KejianResult, SyncOp};
use kejian_sched::{
    FixedEvent, LeaveInterval, MemberCapacity, SchedTask, ScheduleRequest, ScheduleStore, TaskDep,
    TaskScheduleChange, WorkCalendar, parse_dep_type,
};
use kejian_sync::{NewChange, SyncEventBus};
use std::sync::Arc;
use uuid::Uuid;

fn parse_hhmm_minutes(s: &str, fallback: u16) -> u16 {
    let Some((h, m)) = s.trim().split_once(':') else {
        return fallback;
    };
    match (h.parse::<u16>(), m.parse::<u16>()) {
        (Ok(hh), Ok(mm)) if hh <= 24 && mm < 60 => (hh * 60 + mm).min(24 * 60),
        _ => fallback,
    }
}

/// SeaORM 版 `ScheduleStore`。
pub struct DbScheduleStore {
    pub db: DatabaseConnection,
    pub bus: Arc<SyncEventBus>,
    pub device_id: String,
    pub actor_user_id: Option<Uuid>,
    pub timezone: String,
}

impl DbScheduleStore {
    pub fn new(
        db: DatabaseConnection,
        bus: Arc<SyncEventBus>,
        device_id: String,
        actor_user_id: Option<Uuid>,
        timezone: String,
    ) -> Self {
        Self {
            db,
            bus,
            device_id,
            actor_user_id,
            timezone,
        }
    }
}

impl ScheduleStore for DbScheduleStore {
    async fn load_request(&self, org_id: Id) -> KejianResult<ScheduleRequest> {
        let org = organizations::Entity::find_by_id(org_id)
            .one(&self.db)
            .await?
            .ok_or_else(|| KejianError::NotFound("organization".into()))?;
        let now_utc = Utc::now();
        let now_naive = now_utc.naive_utc();
        let tz: chrono_tz::Tz = self.timezone.parse().unwrap_or(chrono_tz::UTC);
        let now_local = now_utc.with_timezone(&tz).naive_local();

        let calendar = WorkCalendar {
            workdays_mask: (org.workdays_mask.clamp(0, 127)) as u8,
            workday_start: parse_hhmm_minutes(&org.workday_start, 9 * 60),
            workday_end: parse_hhmm_minutes(&org.workday_end, 18 * 60),
        };

        let member_rows = members::Entity::find()
            .filter(members::Column::OrganizationId.eq(org_id))
            .filter(members::Column::DeletedAt.is_null())
            .find_also_related(users::Entity)
            .all(&self.db)
            .await?;
        let cal_rows = resource_calendars::Entity::find()
            .filter(resource_calendars::Column::OrganizationId.eq(org_id))
            .filter(resource_calendars::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?;

        let cap_by_member: HashMap<Uuid, i32> = cal_rows
            .iter()
            .filter_map(|c| {
                let mid = c.member_id?;
                let span = (parse_hhmm_minutes(&c.shift_end, 18 * 60) as i32
                    - parse_hhmm_minutes(&c.shift_start, 9 * 60) as i32)
                    .max(60);
                let cap = span * c.capacity_percent.clamp(1, 100) / 100;
                Some((mid, cap))
            })
            .collect();

        let members_cap: Vec<MemberCapacity> = member_rows
            .into_iter()
            .map(|(m, u)| MemberCapacity {
                member_id: m.id,
                name: u.map(|u| u.name).unwrap_or_else(|| "Member".into()),
                daily_capacity_minutes: cap_by_member
                    .get(&m.id)
                    .copied()
                    .unwrap_or(org.default_daily_capacity_minutes.max(60)),
            })
            .collect();

        let leaves: Vec<LeaveInterval> = member_leaves::Entity::find()
            .filter(member_leaves::Column::OrganizationId.eq(org_id))
            .filter(member_leaves::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?
            .into_iter()
            .map(|l| LeaveInterval {
                member_id: l.member_id,
                start: l.start.with_timezone(&tz).naive_local(),
                end: l.end.with_timezone(&tz).naive_local(),
                reason: l.reason,
            })
            .collect();

        let fixed: Vec<FixedEvent> = fixed_events::Entity::find()
            .filter(fixed_events::Column::OrganizationId.eq(org_id))
            .filter(fixed_events::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?
            .into_iter()
            .map(|f| FixedEvent {
                member_id: f.member_id,
                title: f.title,
                start: f.start.with_timezone(&tz).naive_local(),
                end: f.end.with_timezone(&tz).naive_local(),
            })
            .collect();

        let dep_rows = task_dependencies::Entity::find()
            .filter(task_dependencies::Column::OrganizationId.eq(org_id))
            .filter(task_dependencies::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?;
        let mut deps_by_succ: HashMap<Uuid, Vec<TaskDep>> = HashMap::new();
        for d in dep_rows {
            if d.predecessor_type == "task" && d.successor_type == "task" {
                let dep_type = parse_dep_type(&d.dep_type).unwrap_or(kejian_core::DepType::Fs);
                deps_by_succ.entry(d.successor_id).or_default().push(TaskDep {
                    predecessor_id: d.predecessor_id,
                    dep_type,
                    lag_minutes: d.lag_minutes,
                });
            }
        }

        // 统计每个任务的实际已记工时（分钟）
        let entries = time_entries::Entity::find()
            .filter(time_entries::Column::OrganizationId.eq(org_id))
            .filter(time_entries::Column::DeletedAt.is_null())
            .filter(time_entries::Column::TaskId.is_not_null())
            .all(&self.db)
            .await?;
        let mut spent_by_task: HashMap<Uuid, i64> = HashMap::new();
        for e in entries {
            if let Some(tid) = e.task_id {
                let end = e.end_.unwrap_or(now_naive);
                let secs = (end - e.start).num_seconds().max(0);
                *spent_by_task.entry(tid).or_default() += secs;
            }
        }

        let task_rows = tasks::Entity::find()
            .filter(tasks::Column::OrganizationId.eq(org_id))
            .filter(tasks::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?;

        let sched_tasks: Vec<SchedTask> = task_rows
            .into_iter()
            .filter(|t| {
                !matches!(
                    t.status_enum(),
                    kejian_core::TaskStatus::Done | kejian_core::TaskStatus::Dropped
                )
            })
            .map(|t| {
                let est = t
                    .estimate_minutes
                    .or_else(|| t.estimated_time.map(|s| (s / 60) as i32));
                let spent_min = (spent_by_task.get(&t.id).copied().unwrap_or(t.spent_time) / 60) as i32;
                let status = t.status_enum();
                SchedTask {
                    task_id: t.id,
                    title: t.name,
                    status,
                    estimate_minutes: est,
                    duration_minutes: est,
                    minutes_spent: spent_min,
                    priority: t.priority,
                    deadline: t.due_at.map(|d| d.with_timezone(&tz).date_naive()),
                    assignee: t.assignee_id,
                    deps: deps_by_succ.remove(&t.id).unwrap_or_default(),
                    schedule_pinned: t.schedule_pinned,
                    scheduled_start: t.scheduled_start.map(|d| d.with_timezone(&tz).naive_local()),
                    scheduled_end: t.scheduled_end.map(|d| d.with_timezone(&tz).naive_local()),
                }
            })
            .collect();

        Ok(ScheduleRequest {
            org_id,
            org_name: org.name,
            timezone: self.timezone.clone(),
            calendar,
            members: members_cap,
            leaves,
            fixed_events: fixed,
            tasks: sched_tasks,
            schedule_from: now_local.date(),
            now: now_local,
            horizon_days: 60,
        })
    }

    async fn apply_changes(&mut self, org_id: Id, changes: &[TaskScheduleChange]) -> KejianResult<()> {
        let tz: chrono_tz::Tz = self.timezone.parse().unwrap_or(chrono_tz::UTC);
        let txn = self.db.begin().await?;
        let now = Utc::now().naive_utc();
        for ch in changes {
            let Some(task) = tasks::Entity::find_by_id(ch.task_id)
                .filter(tasks::Column::OrganizationId.eq(org_id))
                .filter(tasks::Column::DeletedAt.is_null())
                .one(&txn)
                .await?
            else {
                continue;
            };
            if task.schedule_pinned {
                let _ = txn.rollback().await;
                return Err(KejianError::PolicyDenied(format!(
                    "task {} is pinned",
                    ch.task_id
                )));
            }
            let start_utc = ch.new_start.map(|ns| {
                tz.from_local_datetime(&ns)
                    .earliest()
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|| Utc.from_utc_datetime(&ns))
            });
            let end_utc = ch.new_end.map(|ne| {
                tz.from_local_datetime(&ne)
                    .earliest()
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|| Utc.from_utc_datetime(&ne))
            });
            let mut am: tasks::ActiveModel = task.into();
            am = am.reset_all();
            am.scheduled_start = Set(start_utc);
            am.scheduled_end = Set(end_utc);
            if ch.assignee.is_some() {
                am.assignee_id = Set(ch.assignee);
            }
            am.updated_at = Set(Some(now));
            am.update(&txn).await?;
        }
        txn.commit().await?;
        Ok(())
    }

    async fn append_change_log(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
        summary: &str,
    ) -> KejianResult<()> {
        let payload = serde_json::json!({
            "summary": summary,
            "changes": changes,
        });
        let _ = kejian_sync::change_log::append_change(
            &self.db,
            Some(&self.bus),
            NewChange {
                organization_id: org_id,
                entity_type: "task",
                entity_id: org_id,
                op: SyncOp::Upsert,
                version: 1,
                device_id: &self.device_id,
                actor_user_id: self.actor_user_id,
                payload: &payload,
            },
        )
        .await?;
        Ok(())
    }
}
