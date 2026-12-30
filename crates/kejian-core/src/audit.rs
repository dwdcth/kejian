//! 审计服务（`solidtime/rust/src/audit.rs` 迁入，错误面换 `KejianResult`）。
//!
//! 行为来自 app/Models/Concerns/CustomAuditable.rs + owen-it/auditing：
//! 变更写审计行（old/new values、event、URL、IP、UA），`disabled` 时跳过
//!（PHP `disableAuditing()`，导入器路径使用）。

use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, DatabaseConnection, Set};
use uuid::Uuid;

use crate::entities::{audits, users};
use crate::error::KejianResult;

pub const AUDITABLE_TIME_ENTRY: &str = "time-entry";
pub const AUDITABLE_PROJECT: &str = "project";
pub const AUDITABLE_TASK: &str = "task";
pub const AUDITABLE_MEMBER: &str = "membership";
pub const AUDITABLE_ORGANIZATION: &str = "organization";

/// PHP morph map keys (AppServiceProvider::Relation::enforceMorphMap).
pub fn morph_key(model: &str) -> &'static str {
    // Accept both raw table names and already-morphed keys.
    const KEYS: &[(&str, &str)] = &[
        ("client", "client"),
        ("failed-job", "failed-job"),
        ("membership", "membership"),
        ("organization", "organization"),
        ("organization-invitation", "organization-invitation"),
        ("project", "project"),
        ("project-member", "project-member"),
        ("tag", "tag"),
        ("task", "task"),
        ("time-entry", "time-entry"),
        ("user", "user"),
    ];
    if let Some((_, key)) = KEYS.iter().find(|(k, _)| *k == model) {
        return key;
    }
    match model {
        "clients" => "client",
        "members" => "membership",
        "organizations" => "organization",
        "organization_invitations" => "organization-invitation",
        "project_members" => "project-member",
        "projects" => "project",
        "tags" => "tag",
        "tasks" => "task",
        "time_entries" => "time-entry",
        "users" => "user",
        _ => "unknown",
    }
}

pub struct AuditEntry<'a> {
    pub user: Option<&'a users::Model>,
    /// created | updated | deleted
    pub event: &'a str,
    pub auditable_table: &'a str,
    pub auditable_id: Uuid,
    pub old_values: Option<serde_json::Value>,
    pub new_values: Option<serde_json::Value>,
    pub url: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    /// PHP disableAuditing() equivalent — skip when set.
    pub disabled: bool,
}

/// 写一条审计行（CustomAuditable trait 行为）。`disabled` 时为 no-op
///（PHP 的 `disableAuditing()`，导入器使用）。
pub async fn record(db: &DatabaseConnection, entry: &AuditEntry<'_>) -> KejianResult<()> {
    if entry.disabled {
        return Ok(());
    }
    let now = chrono::Utc::now().naive_utc();
    let audit = audits::ActiveModel {
        id: ActiveValue::NotSet,
        user_type: Set(entry.user.map(|_| "user".to_string())),
        user_id: Set(entry.user.map(|u| u.id.to_string())),
        event: Set(entry.event.to_string()),
        auditable_type: Set(morph_key(entry.auditable_table).to_string()),
        auditable_id: Set(entry.auditable_id.to_string()),
        old_values: Set(entry.old_values.clone()),
        new_values: Set(entry.new_values.clone()),
        url: Set(entry.url.clone()),
        ip_address: Set(entry.ip_address.clone()),
        user_agent: Set(entry.user_agent.clone()),
        tags: Set(None),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
    };
    use sea_orm::ActiveModelTrait;
    audit.insert(db).await?;
    Ok(())
}

/// 某实体的审计轨迹（时间序）。
pub async fn audits_for(
    db: &DatabaseConnection,
    auditable_table: &str,
    auditable_id: Uuid,
) -> KejianResult<Vec<audits::Model>> {
    use sea_orm::{QueryFilter, QueryOrder};
    Ok(audits::Entity::find()
        .filter(audits::Column::AuditableType.eq(morph_key(auditable_table)))
        .filter(audits::Column::AuditableId.eq(auditable_id.to_string()))
        .order_by_asc(audits::Column::Id)
        .all(db)
        .await?)
}
