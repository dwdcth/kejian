//! JSON 资源构造（solidtime `requests.rs` 内的 `*_json` 系列迁出，命名对齐
//! `solidtime/rust/src/resources.rs` 的职责：实体 → API JSON）。

use chrono::NaiveDateTime;

use crate::entities::{
    clients, members, organization_invitations, organizations, projects, reports, tags, tasks,
    time_entries, users,
};

fn fmt_dt(dt: Option<&NaiveDateTime>) -> Option<String> {
    dt.map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

// ——— TimeEntry ———

pub fn time_entry_json(entry: &time_entries::Model) -> serde_json::Value {
    serde_json::json!({
        "id": entry.id,
        "start": fmt_dt(Some(&entry.start)),
        "end": fmt_dt(entry.end_.as_ref()),
        "duration": entry.get_duration_seconds(),
        "description": entry.description,
        "task_id": entry.task_id,
        "project_id": entry.project_id,
        "color": entry.color,
        "organization_id": entry.organization_id,
        "user_id": entry.user_id,
        "tags": entry.tags_uuids(),
        "billable": entry.billable,
        "type": entry.type_enum().value(),
        "deleted_at": fmt_dt(entry.deleted_at.as_ref()),
        "sync_seq": entry.sync_seq,
        "sync_version": entry.sync_version,
    })
}

// ——— Tag ———

pub fn tag_json(tag: &tags::Model) -> serde_json::Value {
    serde_json::json!({
        "id": tag.id,
        "name": tag.name,
        "created_at": fmt_dt(tag.created_at.as_ref()),
        "updated_at": fmt_dt(tag.updated_at.as_ref()),
    })
}

// ——— Client ———

pub fn client_json(client: &clients::Model) -> serde_json::Value {
    serde_json::json!({
        "id": client.id,
        "name": client.name,
        "is_archived": client.is_archived(),
        "created_at": fmt_dt(client.created_at.as_ref()),
        "updated_at": fmt_dt(client.updated_at.as_ref()),
    })
}

// ——— Project ———

pub fn project_json(project: &projects::Model, show_billable_rate: bool) -> serde_json::Value {
    serde_json::json!({
        "id": project.id,
        "name": project.name,
        "color": project.color,
        "client_id": project.client_id,
        "is_archived": project.archived_at.is_some(),
        "billable_rate": if show_billable_rate { serde_json::json!(project.billable_rate) } else { serde_json::Value::Null },
        "is_billable": project.is_billable,
        "estimated_time": project.estimated_time,
        "spent_time": project.spent_time,
        "is_public": project.is_public,
    })
}

// ——— Task（含 kejian 扩展字段）———

pub fn task_json(task: &tasks::Model) -> serde_json::Value {
    serde_json::json!({
        "id": task.id,
        "name": task.name,
        "project_id": task.project_id,
        "is_inbox": task.is_inbox(),
        "is_done": task.done_at.is_some(),
        "status": task.status_enum().as_str(),
        "done_at": fmt_dt(task.done_at.as_ref()),
        "estimated_time": task.estimated_time,
        "spent_time": task.spent_time,
        "due_at": task.due_at.map(|d| d.to_rfc3339()),
        "scheduled_start": task.scheduled_start.map(|d| d.to_rfc3339()),
        "scheduled_end": task.scheduled_end.map(|d| d.to_rfc3339()),
        "schedule_pinned": task.schedule_pinned,
        "estimate_minutes": task.estimate_minutes,
        "remaining_minutes": task.remaining_minutes,
        "priority": task.priority,
        "assignee_id": task.assignee_id,
        "parent_id": task.parent_id,
        "order_key": task.order_key,
        "recurrence_rule": task.recurrence_rule,
        "difficulty": task.difficulty,
        "created_at": fmt_dt(task.created_at.as_ref()),
        "updated_at": fmt_dt(task.updated_at.as_ref()),
    })
}

// ——— Organization（含 kejian 策略/日历字段）———

pub fn organization_json(
    organization: &organizations::Model,
    show_billable_rate: bool,
) -> serde_json::Value {
    serde_json::json!({
        "id": organization.id,
        "name": organization.name,
        "is_personal": organization.personal_team,
        "billable_rate": if show_billable_rate { serde_json::json!(organization.billable_rate) } else { serde_json::Value::Null },
        "employees_can_see_billable_rates": organization.employees_can_see_billable_rates,
        "employees_can_manage_tasks": organization.employees_can_manage_tasks,
        "prevent_overlapping_time_entries": organization.prevent_overlapping_time_entries,
        "breaks_enabled": organization.breaks_enabled,
        "currency": organization.currency,
        "currency_symbol": crate::permissions::currency_symbol(&organization.currency),
        "number_format": organization.number_format,
        "currency_format": organization.currency_format,
        "date_format": organization.date_format,
        "interval_format": organization.interval_format,
        "time_format": organization.time_format,
        "allow_overlapping_entries": organization.allow_overlapping_entries,
        "allow_multiple_running_timers": organization.allow_multiple_running_timers,
        "default_daily_capacity_minutes": organization.default_daily_capacity_minutes,
        "workday_start": organization.workday_start,
        "workday_end": organization.workday_end,
        "workdays_mask": organization.workdays_mask,
    })
}

// ——— User / Member / Invitation ———

/// 头像 initials 参数（"Full Flow" → "F+F"）。
pub fn user_initials_param(name: &str) -> String {
    name.split(' ')
        .filter_map(|s| s.chars().next().map(String::from))
        .collect::<Vec<String>>()
        .join("+")
}

/// 本地 SVG 头像（PORT NOTE：ui-avatars.com 离线不可达，solidtime 同款处理）。
pub fn avatar_url(name: &str) -> String {
    let mut encoded = String::new();
    for b in user_initials_param(name).bytes() {
        if b.is_ascii_alphanumeric() || b == b'+' {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("/avatar?name={encoded}&color=7F9CF5&background=EBF4FF")
}

pub fn user_json(user: &users::Model) -> serde_json::Value {
    serde_json::json!({
        "id": user.id,
        "name": user.name,
        "email": user.email,
        "pending_email": user.pending_email,
        // 上传头像（public 磁盘，/storage/{path}）优先；否则本地 SVG 头像。
        "profile_photo_url": match &user.profile_photo_path {
            Some(path) => format!("/storage/{path}"),
            None => avatar_url(&user.name),
        },
        "timezone": user.timezone,
        "week_start": user.week_start,
    })
}

pub fn membership_json(
    member: &members::Model,
    organization: &organizations::Model,
) -> serde_json::Value {
    serde_json::json!({
        "id": member.id,
        "organization": {
            "id": organization.id,
            "name": organization.name,
            "currency": organization.currency,
        },
        "role": member.role,
    })
}

/// PHP MemberResource（member + 伴随 user）。
pub fn member_json(member: &members::Model, user: &users::Model) -> serde_json::Value {
    serde_json::json!({
        "id": member.id,
        "user_id": user.id,
        "name": user.name,
        "email": user.email,
        "role": member.role,
        "is_placeholder": user.is_placeholder,
        "billable_rate": member.billable_rate,
    })
}

pub fn invitation_json(invitation: &organization_invitations::Model) -> serde_json::Value {
    serde_json::json!({
        "id": invitation.id,
        "email": invitation.email,
        "role": invitation.role,
    })
}

// ——— Report ———

/// 存储的 properties JSON（ReportPropertiesDto 形态，DB cast）。键名与
/// `repository::report_properties_from_body` 写入侧一致（camelCase，PHP
/// DTO 序列化形态）。
pub fn report_properties_json(p: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "group": p["group"],
        "sub_group": p["subGroup"],
        "history_group": p["historyGroup"],
        "week_start": p["weekStart"],
        "timezone": p["timezone"],
        "start": p["start"],
        "end": p["end"],
        "active": p["active"],
        "member_ids": p["memberIds"],
        "billable": p["billable"],
        "client_ids": p["clientIds"],
        "project_ids": p["projectIds"],
        "tag_ids": p["tagIds"],
        "tag_match_type": p["tagMatchType"],
        "task_ids": p["taskIds"],
        "rounding_type": p["roundingType"],
        "rounding_minutes": p["roundingMinutes"],
        "time_entry_type": p["timeEntryType"],
    })
}

pub fn report_json(report: &reports::Model, shared_report_url: &str) -> serde_json::Value {
    serde_json::json!({
        "id": report.id,
        "name": report.name,
        "description": report.description,
        "is_public": report.is_public,
        "public_until": fmt_dt(report.public_until.as_ref()),
        "shareable_link": report.shareable_link(shared_report_url),
        "created_at": fmt_dt(report.created_at.as_ref()),
        "updated_at": fmt_dt(report.updated_at.as_ref()),
    })
}

pub fn detailed_report_json(report: &reports::Model, shared_report_url: &str) -> serde_json::Value {
    let mut json = report_json(report, shared_report_url);
    json["properties"] = report_properties_json(&report.properties);
    json
}

// ——— Habits / Rewards / Gamification (M0006) ———

pub fn habit_json(h: &crate::entities::habits::Model) -> serde_json::Value {
    serde_json::json!({
        "id": h.id,
        "organization_id": h.organization_id,
        "user_id": h.user_id,
        "project_id": h.project_id,
        "title": h.title,
        "kind": h.kind,
        "cadence_rule": h.cadence_rule,
        "cadence_label": crate::recurrence::format_recurrence_label(Some(&h.cadence_rule)),
        "difficulty": h.difficulty,
        "target_time": h.target_time,
        "color": h.color,
        "streak": h.streak,
        "best_streak": h.best_streak,
        "positive_count": h.positive_count,
        "negative_count": h.negative_count,
        "archived": h.archived,
        "created_at": fmt_dt(h.created_at.as_ref()),
        "updated_at": fmt_dt(h.updated_at.as_ref()),
    })
}

pub fn habit_log_json(l: &crate::entities::habit_logs::Model) -> serde_json::Value {
    serde_json::json!({
        "id": l.id,
        "habit_id": l.habit_id,
        "user_id": l.user_id,
        "log_date": l.log_date,
        "direction": l.direction,
        "delta_xp": l.delta_xp,
        "delta_hp": l.delta_hp,
        "delta_coins": l.delta_coins,
        "note": l.note,
        "created_at": fmt_dt(l.created_at.as_ref()),
    })
}

pub fn reward_json(r: &crate::entities::rewards::Model) -> serde_json::Value {
    serde_json::json!({
        "id": r.id,
        "organization_id": r.organization_id,
        "user_id": r.user_id,
        "title": r.title,
        "description": r.description,
        "cost_coins": r.cost_coins,
        "redeemed_count": r.redeemed_count,
        "color": r.color,
        "archived": r.archived,
        "created_at": fmt_dt(r.created_at.as_ref()),
        "updated_at": fmt_dt(r.updated_at.as_ref()),
    })
}

pub fn gamification_profile_json(
    p: &crate::entities::gamification_profiles::Model,
) -> serde_json::Value {
    let rank = crate::gamification::rank_for_level(p.level);
    serde_json::json!({
        "id": p.id,
        "organization_id": p.organization_id,
        "user_id": p.user_id,
        "enabled": p.enabled,
        "forgiving_mode": p.forgiving_mode,
        "level": p.level,
        "rank_title": rank.title,
        "rank_motto": rank.motto,
        "xp": p.xp,
        "xp_next": crate::gamification::xp_for_next_level(p.level),
        "hp": p.hp,
        "max_hp": p.max_hp,
        "coins": p.coins,
        "total_focus_xp_minutes": p.total_focus_xp_minutes,
        "streak_freeze_count": p.streak_freeze_count,
        "last_settled_date": p.last_settled_date,
    })
}
