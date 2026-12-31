//! Shared helpers: deterministic IDs, RAII temp file cleanup, SQLite URI formatting,
//! and transaction-safe entity upsert operations usable for both atomic commits and `dry_run`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use sea_orm::query::Condition;
use sea_orm::{ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set};
use kejian_core::entities::{
    clients, members, organizations, project_members, projects, tags, tasks, time_entries, users,
};
use kejian_core::{Id, KejianError, KejianResult};
use kejian_notes::fdl_core::hash::blob_sha;
use uuid::Uuid;

/// Derive a stable RFC 4122-shaped UUID from `(org, namespace, key)` using SHA-1.
pub fn deterministic_id(org: Id, namespace: &str, key: &str) -> Id {
    let input = format!("kejian-import:{org}:{namespace}:{key}");
    let hex = blob_sha(input.as_bytes());
    let mut bytes = [0u8; 16];
    for (idx, byte) in bytes.iter_mut().enumerate() {
        let off = idx * 2;
        *byte = u8::from_str_radix(&hex[off..off + 2], 16).unwrap_or(0);
    }
    // Mark as version 5 + RFC 4122 variant.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// RAII temporary file removed automatically on drop.
pub struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    pub fn write_unique(prefix: &str, ext: &str, bytes: &[u8]) -> KejianResult<Self> {
        use std::io::Write;
        let file_name = format!("{prefix}-{}.{ext}", Uuid::new_v4().simple());
        let path = std::env::temp_dir().join(file_name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        file.write_all(bytes)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Build a read-only SQLite URI (`sqlite:///abs/path?mode=ro`) with unsafe URI chars escaped.
pub fn sqlite_readonly_uri(path: &Path) -> KejianResult<String> {
    let canonical = std::fs::canonicalize(path).map_err(|e| {
        KejianError::BadRequest(format!("无法打开 SQLite 文件 {}：{e}", path.display()))
    })?;
    if !canonical.is_file() {
        return Err(KejianError::BadRequest(format!(
            "路径不是普通文件：{}",
            path.display()
        )));
    }
    let raw = canonical.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'%' => encoded.push_str("%25"),
            b'?' => encoded.push_str("%3F"),
            b'#' => encoded.push_str("%23"),
            b' ' => encoded.push_str("%20"),
            b if b >= 0x80 => {
                use std::fmt::Write;
                let _ = write!(&mut encoded, "%{b:02X}");
            }
            _ => encoded.push(byte as char),
        }
    }
    Ok(format!("sqlite://{encoded}?mode=ro"))
}

/// Outcome of a find-or-create import operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertStatus {
    /// Newly inserted row.
    Created,
    /// Already resolved earlier inside the same import batch cache.
    Cached,
    /// Matched an existing row already stored in the database before this batch.
    Existing,
}

/// External-to-internal ID mappings scoped to a single import batch.
#[derive(Default)]
pub struct ImportIdMap {
    pub client: HashMap<String, Uuid>,
    pub project: HashMap<String, Uuid>,
    pub task: HashMap<String, Uuid>,
    pub tag: HashMap<String, Uuid>,
    pub tag_by_id: HashMap<String, Uuid>,
    pub user: HashMap<String, (Uuid, Uuid)>,
    pub member: HashMap<String, (Uuid, Uuid)>,
}

pub async fn billable_rate_cascade<C: ConnectionTrait>(
    db: &C,
    organization_id: Uuid,
    member_id: Uuid,
    project_id: Option<Uuid>,
) -> KejianResult<Option<i32>> {
    if let Some(pid) = project_id {
        let pm_rate = project_members::Entity::find()
            .filter(
                Condition::all()
                    .add(project_members::Column::MemberId.eq(member_id))
                    .add(project_members::Column::ProjectId.eq(pid))
                    .add(project_members::Column::DeletedAt.is_null()),
            )
            .one(db)
            .await?
            .and_then(|pm| pm.billable_rate);
        if pm_rate.is_some() {
            return Ok(pm_rate);
        }
        let project_rate = projects::Entity::find_by_id(pid)
            .one(db)
            .await?
            .and_then(|p| p.billable_rate);
        if project_rate.is_some() {
            return Ok(project_rate);
        }
    }
    let member_rate = members::Entity::find_by_id(member_id)
        .one(db)
        .await?
        .and_then(|m| m.billable_rate);
    if member_rate.is_some() {
        return Ok(member_rate);
    }
    Ok(organizations::Entity::find_by_id(organization_id)
        .one(db)
        .await?
        .and_then(|o| o.billable_rate))
}

pub async fn import_tag<C: ConnectionTrait>(
    db: &C,
    ids: &mut ImportIdMap,
    organization_id: Uuid,
    name: &str,
    external_id: Option<&str>,
) -> KejianResult<(Uuid, UpsertStatus)> {
    if let Some(id) = ids.tag.get(name) {
        if let Some(ext) = external_id
            && !ext.is_empty()
        {
            ids.tag_by_id.insert(ext.to_string(), *id);
        }
        return Ok((*id, UpsertStatus::Cached));
    }
    let existing = tags::Entity::find()
        .filter(
            Condition::all()
                .add(tags::Column::OrganizationId.eq(organization_id))
                .add(tags::Column::Name.eq(name))
                .add(tags::Column::DeletedAt.is_null()),
        )
        .one(db)
        .await?;
    let (id, status) = match existing {
        Some(t) => (t.id, UpsertStatus::Existing),
        None => {
            let now = chrono::Utc::now().naive_utc();
            let t = tags::ActiveModel {
                id: Set(Uuid::new_v4()),
                name: Set(name.to_string()),
                organization_id: Set(organization_id),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await?;
            (t.id, UpsertStatus::Created)
        }
    };
    ids.tag.insert(name.to_string(), id);
    if let Some(ext) = external_id
        && !ext.is_empty()
    {
        ids.tag_by_id.insert(ext.to_string(), id);
    }
    Ok((id, status))
}

pub async fn import_client<C: ConnectionTrait>(
    db: &C,
    ids: &mut ImportIdMap,
    organization_id: Uuid,
    name: &str,
    external: Option<&str>,
    archived: bool,
) -> KejianResult<(Uuid, UpsertStatus)> {
    if let Some(ext) = external
        && let Some(id) = ids.client.get(ext)
    {
        return Ok((*id, UpsertStatus::Cached));
    }
    let existing = clients::Entity::find()
        .filter(
            Condition::all()
                .add(clients::Column::OrganizationId.eq(organization_id))
                .add(clients::Column::Name.eq(name))
                .add(clients::Column::DeletedAt.is_null()),
        )
        .one(db)
        .await?;
    let (id, status) = match existing {
        Some(c) => (c.id, UpsertStatus::Existing),
        None => {
            let now = chrono::Utc::now().naive_utc();
            let c = clients::ActiveModel {
                id: Set(Uuid::new_v4()),
                name: Set(name.to_string()),
                organization_id: Set(organization_id),
                archived_at: Set(archived.then_some(now)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await?;
            (c.id, UpsertStatus::Created)
        }
    };
    if let Some(ext) = external {
        ids.client.insert(ext.to_string(), id);
    }
    Ok((id, status))
}

#[allow(clippy::too_many_arguments)]
pub async fn import_project<C: ConnectionTrait>(
    db: &C,
    ids: &mut ImportIdMap,
    organization_id: Uuid,
    name: &str,
    client_id: Option<Uuid>,
    external: Option<&str>,
    color: &str,
    is_billable: bool,
    billable_rate: Option<i32>,
    is_public: bool,
    archived: bool,
    estimated_time: Option<i64>,
    preferred_id: Option<Uuid>,
) -> KejianResult<(Uuid, UpsertStatus)> {
    if let Some(ext) = external
        && let Some(id) = ids.project.get(ext)
    {
        return Ok((*id, UpsertStatus::Cached));
    }
    let existing_by_id = match preferred_id {
        Some(pid) => {
            projects::Entity::find_by_id(pid)
                .filter(projects::Column::OrganizationId.eq(organization_id))
                .one(db)
                .await?
        }
        None => None,
    };
    let existing = match existing_by_id {
        Some(p) => Some(p),
        None => {
            projects::Entity::find()
                .filter(
                    Condition::all()
                        .add(projects::Column::OrganizationId.eq(organization_id))
                        .add(projects::Column::Name.eq(name))
                        .add(match client_id {
                            Some(cid) => Condition::all().add(projects::Column::ClientId.eq(cid)),
                            None => Condition::all().add(projects::Column::ClientId.is_null()),
                        })
                        .add(projects::Column::DeletedAt.is_null()),
                )
                .one(db)
                .await?
        }
    };
    let (id, status) = match existing {
        Some(p) if p.deleted_at.is_some() => {
            let now = chrono::Utc::now().naive_utc();
            let mut active: projects::ActiveModel = p.clone().into();
            active = active.reset_all();
            active.name = Set(name.to_string());
            active.color = Set(color.to_string());
            active.billable_rate = Set(billable_rate);
            active.is_public = Set(is_public);
            active.client_id = Set(client_id);
            active.is_billable = Set(is_billable);
            active.estimated_time = Set(estimated_time);
            active.archived_at = Set(archived.then_some(now));
            active.deleted_at = Set(None);
            active.updated_at = Set(Some(now));
            active.update(db).await?;
            (p.id, UpsertStatus::Created)
        }
        Some(p) => {
            if let Some(est) = estimated_time
                && p.estimated_time.is_none()
            {
                let mut active: projects::ActiveModel = p.clone().into();
                active = active.reset_all();
                active.estimated_time = Set(Some(est));
                active.update(db).await?;
            }
            (p.id, UpsertStatus::Existing)
        }
        None => {
            let now = chrono::Utc::now().naive_utc();
            let p = projects::ActiveModel {
                id: Set(preferred_id.unwrap_or_else(Uuid::new_v4)),
                name: Set(name.to_string()),
                color: Set(color.to_string()),
                billable_rate: Set(billable_rate),
                is_public: Set(is_public),
                client_id: Set(client_id),
                organization_id: Set(organization_id),
                is_billable: Set(is_billable),
                estimated_time: Set(estimated_time),
                archived_at: Set(archived.then_some(now)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await?;
            (p.id, UpsertStatus::Created)
        }
    };
    if let Some(ext) = external {
        ids.project.insert(ext.to_string(), id);
    }
    Ok((id, status))
}

#[allow(clippy::too_many_arguments)]
pub async fn import_task<C: ConnectionTrait>(
    db: &C,
    ids: &mut ImportIdMap,
    organization_id: Uuid,
    project_id: Option<Uuid>,
    name: &str,
    external: Option<&str>,
    done_at: Option<NaiveDateTime>,
    status_override: Option<&str>,
    due_at: Option<chrono::DateTime<chrono::Utc>>,
    estimate_minutes: Option<i32>,
    priority: i32,
    preferred_id: Option<Uuid>,
) -> KejianResult<(Uuid, UpsertStatus)> {
    if let Some(ext) = external
        && let Some(id) = ids.task.get(ext)
    {
        return Ok((*id, UpsertStatus::Cached));
    }
    let existing_by_id = match preferred_id {
        Some(tid) => {
            tasks::Entity::find_by_id(tid)
                .filter(tasks::Column::OrganizationId.eq(organization_id))
                .one(db)
                .await?
        }
        None => None,
    };
    let existing = match existing_by_id {
        Some(t) => Some(t),
        None => {
            let mut cond = Condition::all()
                .add(tasks::Column::OrganizationId.eq(organization_id))
                .add(tasks::Column::Name.eq(name))
                .add(tasks::Column::DeletedAt.is_null());
            cond = cond.add(match project_id {
                Some(pid) => Condition::all().add(tasks::Column::ProjectId.eq(pid)),
                None => Condition::all().add(tasks::Column::ProjectId.is_null()),
            });
            tasks::Entity::find().filter(cond).one(db).await?
        }
    };
    let (id, status) = match existing {
        Some(t) if t.deleted_at.is_some() => {
            let now = chrono::Utc::now().naive_utc();
            let task_status = status_override
                .unwrap_or(if done_at.is_some() { "done" } else { "todo" });
            let mut active: tasks::ActiveModel = t.clone().into();
            active = active.reset_all();
            active.name = Set(name.to_string());
            active.project_id = Set(project_id);
            active.done_at = Set(done_at);
            active.status = Set(task_status.to_string());
            active.due_at = Set(due_at);
            active.estimate_minutes = Set(estimate_minutes);
            active.estimated_time = Set(estimate_minutes.map(|m| i64::from(m) * 60));
            active.priority = Set(priority);
            active.deleted_at = Set(None);
            active.updated_at = Set(Some(now));
            active.update(db).await?;
            (t.id, UpsertStatus::Created)
        }
        Some(t) => (t.id, UpsertStatus::Existing),
        None => {
            let now = chrono::Utc::now().naive_utc();
            let task_status = status_override
                .unwrap_or(if done_at.is_some() { "done" } else { "todo" });
            let t = tasks::ActiveModel {
                id: Set(preferred_id.unwrap_or_else(Uuid::new_v4)),
                name: Set(name.to_string()),
                project_id: Set(project_id),
                organization_id: Set(organization_id),
                done_at: Set(done_at),
                status: Set(task_status.to_string()),
                due_at: Set(due_at),
                estimate_minutes: Set(estimate_minutes),
                estimated_time: Set(estimate_minutes.map(|m| i64::from(m) * 60)),
                priority: Set(priority),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await?;
            (t.id, UpsertStatus::Created)
        }
    };
    if let Some(ext) = external {
        ids.task.insert(ext.to_string(), id);
    }
    Ok((id, status))
}

pub async fn import_user_member<C: ConnectionTrait>(
    db: &C,
    ids: &mut ImportIdMap,
    organization_id: Uuid,
    email: &str,
    name: &str,
    external: Option<&str>,
    member_external: Option<&str>,
) -> KejianResult<((Uuid, Uuid), UpsertStatus)> {
    if let Some(ext) = external
        && let Some(pair) = ids.user.get(ext)
    {
        if let Some(mext) = member_external {
            ids.member.insert(mext.to_string(), *pair);
        }
        return Ok((*pair, UpsertStatus::Cached));
    }
    let trimmed_email = email.trim().to_lowercase();
    let normalized_email = if trimmed_email.is_empty() {
        let sid = deterministic_id(
            organization_id,
            "import:empty-email",
            &format!("{}:{}", external.unwrap_or(""), name.trim()),
        );
        format!("imported-{}@kejian.invalid", sid.simple())
    } else {
        trimmed_email
    };
    let existing_user = users::Entity::find()
        .filter(users::Column::Email.eq(&normalized_email))
        .one(db)
        .await?;
    // 跨组织防污染（A1-P1-5）：命中其他组织的真实用户时绝不将其拉入目标组织，
    // 改为在本组织内创建 deterministic 影子 placeholder 用户。
    let (target_user, user_created) = match existing_user {
        Some(u) => {
            let already_member = members::Entity::find()
                .filter(members::Column::UserId.eq(u.id))
                .filter(members::Column::OrganizationId.eq(organization_id))
                .one(db)
                .await?
                .is_some();
            if already_member || u.is_placeholder {
                let is_org_shadow = already_member
                    || u.email.ends_with("@kejian.invalid")
                    || u.email.ends_with("@solidtime-import.test");
                if already_member || is_org_shadow && u.email.ends_with("@kejian.invalid") {
                    (u, false)
                } else {
                    let shadow_id =
                        deterministic_id(organization_id, "import:shadow-email", &normalized_email);
                    let shadow_email = format!("imported-{}@kejian.invalid", shadow_id.simple());
                    match users::Entity::find()
                        .filter(users::Column::Email.eq(&shadow_email))
                        .one(db)
                        .await?
                    {
                        Some(su) => (su, false),
                        None => {
                            let now = chrono::Utc::now().naive_utc();
                            let su = users::ActiveModel {
                                id: Set(shadow_id),
                                name: Set(name.to_string()),
                                email: Set(shadow_email),
                                is_placeholder: Set(true),
                                timezone: Set("UTC".into()),
                                week_start: Set("monday".into()),
                                created_at: Set(Some(now)),
                                updated_at: Set(Some(now)),
                                ..Default::default()
                            }
                            .insert(db)
                            .await?;
                            (su, true)
                        }
                    }
                }
            } else {
                let shadow_id =
                    deterministic_id(organization_id, "import:shadow-email", &normalized_email);
                let shadow_email = format!("imported-{}@kejian.invalid", shadow_id.simple());
                match users::Entity::find()
                    .filter(users::Column::Email.eq(&shadow_email))
                    .one(db)
                    .await?
                {
                    Some(su) => (su, false),
                    None => {
                        let now = chrono::Utc::now().naive_utc();
                        let su = users::ActiveModel {
                            id: Set(shadow_id),
                            name: Set(name.to_string()),
                            email: Set(shadow_email),
                            is_placeholder: Set(true),
                            timezone: Set("UTC".into()),
                            week_start: Set("monday".into()),
                            created_at: Set(Some(now)),
                            updated_at: Set(Some(now)),
                            ..Default::default()
                        }
                        .insert(db)
                        .await?;
                        (su, true)
                    }
                }
            }
        }
        None => {
            let now = chrono::Utc::now().naive_utc();
            let u = users::ActiveModel {
                id: Set(Uuid::new_v4()),
                name: Set(name.to_string()),
                email: Set(normalized_email),
                is_placeholder: Set(true),
                timezone: Set("UTC".into()),
                week_start: Set("monday".into()),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await?;
            (u, true)
        }
    };
    let user_id = target_user.id;
    let existing_member = members::Entity::find()
        .filter(
            Condition::all()
                .add(members::Column::UserId.eq(user_id))
                .add(members::Column::OrganizationId.eq(organization_id)),
        )
        .one(db)
        .await?;
    let (member_id, member_created) = match existing_member {
        Some(m) if m.deleted_at.is_some() => {
            let mut am: members::ActiveModel = m.clone().into();
            am = am.reset_all();
            am.deleted_at = Set(None);
            am.updated_at = Set(Some(chrono::Utc::now().naive_utc()));
            am.update(db).await?;
            (m.id, true)
        }
        Some(m) => (m.id, false),
        None => {
            let now = chrono::Utc::now().naive_utc();
            let id = members::ActiveModel {
                id: Set(Uuid::new_v4()),
                organization_id: Set(organization_id),
                user_id: Set(user_id),
                role: Set(Some("placeholder".into())),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db)
            .await?
            .id;
            (id, true)
        }
    };
    let pair = (user_id, member_id);
    if let Some(ext) = external {
        ids.user.insert(ext.to_string(), pair);
    }
    if let Some(mext) = member_external {
        ids.member.insert(mext.to_string(), pair);
    }
    let status = if user_created || member_created {
        UpsertStatus::Created
    } else {
        UpsertStatus::Existing
    };
    Ok((pair, status))
}

#[allow(clippy::too_many_arguments)]
pub async fn import_time_entry<C: ConnectionTrait>(
    db: &C,
    organization_id: Uuid,
    user_id: Uuid,
    member_id: Uuid,
    project_id: Option<Uuid>,
    client_id: Option<Uuid>,
    task_id: Option<Uuid>,
    description: &str,
    billable: bool,
    billable_rate_override: Option<i32>,
    tags_list: Vec<Uuid>,
    start: NaiveDateTime,
    end: Option<NaiveDateTime>,
    entry_type: &str,
    preferred_id: Option<Uuid>,
) -> KejianResult<(Uuid, UpsertStatus)> {
    // Idempotency check by preferred deterministic/source ID first (reviving soft-deleted rows).
    if let Some(pid) = preferred_id
        && let Some(existing) = time_entries::Entity::find_by_id(pid)
            .filter(time_entries::Column::OrganizationId.eq(organization_id))
            .one(db)
            .await?
    {
        if existing.deleted_at.is_some() {
            let now = chrono::Utc::now().naive_utc();
            let is_break = entry_type == "break";
            let mut active: time_entries::ActiveModel = existing.clone().into();
            active = active.reset_all();
            active.description = Set(description.to_string());
            active.start = Set(start);
            active.end_ = Set(end);
            active.billable = Set(billable && !is_break);
            active.type_ = Set(entry_type.to_string());
            active.project_id = Set(project_id);
            active.client_id = Set(client_id);
            active.task_id = Set(task_id);
            active.tags = Set(serde_json::to_value(tags_list).unwrap_or_default());
            active.deleted_at = Set(None);
            active.updated_at = Set(Some(now));
            active.apply_saving_rules();
            active.update(db).await?;
            return Ok((existing.id, UpsertStatus::Created));
        }
        return Ok((existing.id, UpsertStatus::Existing));
    }

    // Secondary dedup check on exact logical tuple for re-imports without stable source IDs.
    let mut cond = Condition::all()
        .add(time_entries::Column::OrganizationId.eq(organization_id))
        .add(time_entries::Column::MemberId.eq(member_id))
        .add(time_entries::Column::Start.eq(start))
        .add(time_entries::Column::Description.eq(description))
        .add(time_entries::Column::Type.eq(entry_type))
        .add(time_entries::Column::DeletedAt.is_null());
    cond = cond.add(match end {
        Some(e) => Condition::all().add(time_entries::Column::End.eq(e)),
        None => Condition::all().add(time_entries::Column::End.is_null()),
    });
    cond = cond.add(match project_id {
        Some(p) => Condition::all().add(time_entries::Column::ProjectId.eq(p)),
        None => Condition::all().add(time_entries::Column::ProjectId.is_null()),
    });
    cond = cond.add(match task_id {
        Some(t) => Condition::all().add(time_entries::Column::TaskId.eq(t)),
        None => Condition::all().add(time_entries::Column::TaskId.is_null()),
    });
    if let Some(existing) = time_entries::Entity::find().filter(cond).one(db).await? {
        return Ok((existing.id, UpsertStatus::Existing));
    }

    let now = chrono::Utc::now().naive_utc();
    let is_break = entry_type == "break";
    let rate = if billable && !is_break {
        match billable_rate_override {
            Some(r) => Some(r),
            None => billable_rate_cascade(db, organization_id, member_id, project_id).await?,
        }
    } else {
        None
    };

    let mut active = time_entries::ActiveModel {
        id: Set(preferred_id.unwrap_or_else(Uuid::new_v4)),
        description: Set(description.to_string()),
        start: Set(start),
        end_: Set(end),
        billable_rate: Set(rate),
        billable: Set(billable && !is_break),
        type_: Set(entry_type.to_string()),
        tags: Set(serde_json::to_value(tags_list).unwrap_or_default()),
        user_id: Set(user_id),
        member_id: Set(member_id),
        is_imported: Set(true),
        organization_id: Set(organization_id),
        project_id: Set(project_id),
        client_id: Set(client_id),
        task_id: Set(task_id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    };
    active.apply_saving_rules();
    let inserted = active.insert(db).await?;
    Ok((inserted.id, UpsertStatus::Created))
}

/// Ensure a project_members association exists for `(project_id, member_id)`.
pub async fn import_project_member<C: ConnectionTrait>(
    db: &C,
    project_id: Uuid,
    user_id: Uuid,
    member_id: Uuid,
    billable_rate: Option<i32>,
) -> KejianResult<UpsertStatus> {
    let existing = project_members::Entity::find()
        .filter(
            Condition::all()
                .add(project_members::Column::ProjectId.eq(project_id))
                .add(project_members::Column::MemberId.eq(member_id))
                .add(project_members::Column::DeletedAt.is_null()),
        )
        .one(db)
        .await?;
    if existing.is_some() {
        return Ok(UpsertStatus::Existing);
    }
    let now = chrono::Utc::now().naive_utc();
    project_members::ActiveModel {
        id: Set(Uuid::new_v4()),
        billable_rate: Set(billable_rate),
        project_id: Set(project_id),
        user_id: Set(user_id),
        member_id: Set(member_id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(UpsertStatus::Created)
}

/// Resolve the active member row for `actor_user_id` inside `organization_id`.
pub async fn find_actor_member<C: ConnectionTrait>(
    db: &C,
    organization_id: Uuid,
    actor_user_id: Uuid,
) -> KejianResult<Option<members::Model>> {
    Ok(members::Entity::find()
        .filter(
            Condition::all()
                .add(members::Column::OrganizationId.eq(organization_id))
                .add(members::Column::UserId.eq(actor_user_id))
                .add(members::Column::DeletedAt.is_null()),
        )
        .one(db)
        .await?)
}

/// Resolve user's timezone for CSV local datetime parsing (defaults to UTC).
pub async fn user_timezone<C: ConnectionTrait>(db: &C, user_id: Uuid) -> KejianResult<String> {
    Ok(users::Entity::find_by_id(user_id)
        .one(db)
        .await?
        .map(|u| u.timezone)
        .filter(|tz| !tz.trim().is_empty())
        .unwrap_or_else(|| "UTC".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_readonly_uri_handles_chinese_path() {
        let root = std::env::temp_dir().join(format!("kejian-uri-test-{}", Uuid::new_v4()));
        let dir = root.join("中文目录");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("测试 笔记.db");
        {
            // 先创建真实 SQLite 文件并写入一条测试表
            let write_url = format!("sqlite://{}?mode=rwc", db_path.to_string_lossy());
            let wdb = sea_orm::Database::connect(&write_url)
                .await
                .expect("create sqlite db");
            wdb.execute_unprepared("CREATE TABLE sample (id INTEGER PRIMARY KEY, name TEXT);")
                .await
                .unwrap();
            wdb.close().await.unwrap();
        }

        let uri = sqlite_readonly_uri(&db_path).expect("build readonly uri");
        assert!(uri.contains("%E4%B8%AD"), "expected UTF-8 percent-encoding: {uri}");
        assert!(uri.contains("%20"), "expected space percent-encoding: {uri}");
        assert!(uri.ends_with("?mode=ro"), "expected mode=ro: {uri}");

        let rdb = sea_orm::Database::connect(&uri)
            .await
            .expect("open Chinese-path SQLite read-only");
        let rows = rdb
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT name FROM sqlite_master WHERE type='table' AND name='sample';".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        rdb.close().await.unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }
}
