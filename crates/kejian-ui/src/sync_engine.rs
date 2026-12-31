//! 桌面端双向增量同步引擎（供 `worker.rs` 与真实 TCP 端到端集成测试共享）。
//!
//! 职责：
//! 1. [`pair_with_remote`]：调用 `GET /api/v1/auth/me` 将远端账号/组织/成员以原始 UUID 同步至本地库；
//! 2. [`sync_once`]：收集 `sync_seq = 0` 的脏实体 → `push` → 回写 `Applied/Merged/Conflict` →
//!    对齐远端 `open` 冲突列表 → 按 `has_more` 循环分页 `pull` 并通过 [`CoreEntityApplier::client`]
//!    真实物化到本地业务表 → 完整更新 `sync_state`（含 `remote_url`、`last_pushed_seq`、`last_pulled_seq`、`last_error`）；
//! 3. [`resolve_conflict_remote_or_local`]：在线时优先提交远端权威裁决再物化到本地业务表；离线时走本地 scoped 裁决。

use std::collections::HashSet;

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    TransactionTrait,
};
use kejian_core::entities::{
    ai_providers, gamification_profiles, habit_logs, habits, members, note_entity_refs, notes,
    organizations, projects, rewards, settings, sync_state, task_dependencies, tasks, time_entries,
    users,
};
use kejian_core::{
    ChangeRecord, Id, PushRequest, PushResult, Resolution, KejianError, KejianResult, SyncOp,
};
use kejian_sync::applier::{
    ai_provider_payload, gamification_profile_payload, habit_log_payload, habit_payload,
    note_entity_ref_payload, note_payload, project_payload, reward_payload, setting_payload,
    task_dependency_payload, task_payload, time_entry_payload, CoreEntityApplier,
};
use kejian_sync::change_log::{insert_change_row, upsert_sync_state_full, NewChange};
use kejian_sync::client::{
    apply_pulled_with_applier, stage_local_edit, HttpRequest, HttpResponse, HttpSyncClient,
    HttpTransport, SyncClient,
};
use kejian_sync::conflict::{
    mark_local_conflict_resolved, reconcile_local_open_conflicts, resolve_conflict_scoped,
    upsert_remote_conflict,
};
use kejian_sync::engine::{ApplyContext, EntityApplier};
use kejian_sync::entities::{load_snapshot, upsert_snapshot};

const MAX_SYNC_HTTP_BYTES: usize = 16 * 1024 * 1024;
const MAX_NOTE_IMAGE_HTTP_BYTES: usize = 10 * 1024 * 1024;
const MAX_PULL_PAGES: usize = 100;

/// 远端配对结果。
#[derive(Debug, Clone)]
pub struct PairResult {
    pub user_id: Id,
    pub org_id: Id,
    pub member_id: Id,
    pub org_name: String,
    pub user_name: String,
}

/// 单轮双向同步摘要。
#[derive(Debug, Clone, Default)]
pub struct SyncOutcomeSummary {
    pub pushed: usize,
    pub merged: usize,
    pub conflicts: usize,
    pub rejected: usize,
    pub pulled: usize,
    pub images_uploaded: usize,
    pub images_downloaded: usize,
    pub next_seq: i64,
    pub bound_org_id: Id,
}

fn build_raw_http_client() -> KejianResult<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| KejianError::Internal(format!("构造同步 HTTP 客户端失败：{e}")))
}

async fn upload_note_images(
    client: &reqwest::Client,
    remote_url: &str,
    token: &str,
    org_id: Id,
    dirty_changes: &[ChangeRecord],
    storage: &kejian_core::storage::Storage,
) -> KejianResult<usize> {
    let mut seen = HashSet::new();
    let mut uploaded = 0usize;
    for ch in dirty_changes {
        if ch.entity_type != "note" || ch.op != SyncOp::Upsert {
            continue;
        }
        let Some(body) = ch.payload_json.get("body").and_then(|v| v.as_str()) else {
            continue;
        };
        for filename in kejian_notes::image_store::extract_note_image_filenames(body, org_id) {
            if !seen.insert(filename.clone()) {
                continue;
            }
            let rel = format!("{org_id}/notes/{filename}");
            if !storage.exists("local", &rel) {
                tracing::warn!(%filename, "referenced local note image missing during sync push");
                continue;
            }
            let bytes = storage
                .get("local", &rel)
                .map_err(KejianError::Internal)?;
            let url = format!("{remote_url}/api/v1/organizations/{org_id}/notes/images/{filename}");
            let mut req = client.put(&url).body(bytes);
            if !token.is_empty() {
                req = req.bearer_auth(token);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| KejianError::Internal(format!("上传笔记图片失败（{filename}）：{e}")))?;
            if !resp.status().is_success() {
                return Err(KejianError::Internal(format!(
                    "上传笔记图片失败（{filename}）：HTTP {}",
                    resp.status().as_u16()
                )));
            }
            uploaded += 1;
        }
    }
    Ok(uploaded)
}

async fn download_missing_note_images(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    remote_url: &str,
    token: &str,
    org_id: Id,
    user_id: Id,
    storage: &kejian_core::storage::Storage,
) -> KejianResult<usize> {
    let local_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_id))
        .filter(notes::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut seen = HashSet::new();
    let mut downloaded = 0usize;
    for n in local_notes {
        if n.format == "folder" || (n.visibility == "private" && n.author_id != user_id) {
            continue;
        }
        for filename in kejian_notes::image_store::extract_note_image_filenames(&n.body, org_id) {
            if !seen.insert(filename.clone()) {
                continue;
            }
            let rel = format!("{org_id}/notes/{filename}");
            if storage.exists("local", &rel) {
                continue;
            }
            let url = format!("{remote_url}/api/v1/organizations/{org_id}/notes/images/{filename}");
            let mut req = client.get(&url);
            if !token.is_empty() {
                req = req.bearer_auth(token);
            }
            let mut resp = req
                .send()
                .await
                .map_err(|e| KejianError::Internal(format!("下载笔记图片失败（{filename}）：{e}")))?;
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                tracing::warn!(%filename, "referenced remote note image not found during sync pull");
                continue;
            }
            if !status.is_success() {
                return Err(KejianError::Internal(format!(
                    "下载笔记图片失败（{filename}）：HTTP {}",
                    status.as_u16()
                )));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| KejianError::Internal(format!("读取笔记图片失败（{filename}）：{e}")))?
            {
                if bytes.len().saturating_add(chunk.len()) > MAX_NOTE_IMAGE_HTTP_BYTES {
                    return Err(KejianError::Internal(format!(
                        "同步笔记图片超过 10 MiB 上限：{filename}"
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            kejian_notes::image_store::save_note_image_with_name(storage, org_id, &filename, &bytes)?;
            downloaded += 1;
        }
    }
    Ok(downloaded)
}

/// 构造基于 `reqwest` 的同步 HTTP 传输层（禁止自动重定向 + 16 MiB 响应体上限）。
pub fn build_http_transport() -> KejianResult<Box<HttpTransport<'static>>> {
    let client_http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| KejianError::Internal(format!("构造同步 HTTP 客户端失败：{e}")))?;

    Ok(Box::new(move |req: HttpRequest| {
        let c = client_http.clone();
        Box::pin(async move {
            let mut builder = if req.method == "POST" {
                c.post(&req.url).body(req.body)
            } else {
                c.get(&req.url)
            };
            for (k, v) in req.headers {
                builder = builder.header(k, v);
            }
            let mut resp = builder
                .send()
                .await
                .map_err(|e| KejianError::Internal(format!("HTTP 同步失败：{e}")))?;
            let status = resp.status().as_u16();
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| KejianError::Internal(format!("读取响应失败：{e}")))?
            {
                if body.len().saturating_add(chunk.len()) > MAX_SYNC_HTTP_BYTES {
                    return Err(KejianError::Internal("同步响应体超过 16 MiB 上限".into()));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(HttpResponse { status, body })
        })
    }))
}

/// 配对远端账号与组织：拉取 `/api/v1/auth/me` 并将用户/组织/成员以原始 UUID 写入本地 SQLite。
pub async fn pair_with_remote(
    db: &DatabaseConnection,
    device_id: &str,
    remote_url: &str,
    token: &str,
    preferred_org_id: Option<Id>,
) -> KejianResult<PairResult> {
    let remote_url = remote_url.trim().trim_end_matches('/');
    if remote_url.is_empty() {
        return Err(KejianError::BadRequest("请先填写远端同步服务地址".into()));
    }
    if token.trim().is_empty() {
        return Err(KejianError::BadRequest("请先填写访问令牌".into()));
    }

    let transport = build_http_transport()?;
    let sync = HttpSyncClient::new(remote_url, token.trim(), transport.as_ref());
    let me = sync.fetch_me().await?;
    if me.organizations.is_empty() {
        return Err(KejianError::BadRequest("远端账号未加入任何组织".into()));
    }

    let now = Utc::now().naive_utc();
    let email_lower = me.user.email.to_lowercase();

    // 避免与本地默认引导用户（如 local@kejian.local）撞 email 唯一索引
    let colliding = users::Entity::find()
        .filter(users::Column::Email.eq(&email_lower))
        .filter(users::Column::IsPlaceholder.eq(false))
        .all(db)
        .await?;
    for old in colliding {
        if old.id != me.user.id {
            let mut am: users::ActiveModel = old.into();
            am = am.reset_all();
            let old_id = *am.id.as_ref();
            am.email = Set(format!("local-{}@kejian.local", old_id.simple()));
            am.updated_at = Set(Some(now));
            am.update(db).await?;
        }
    }

    let chosen = preferred_org_id
        .and_then(|oid| me.organizations.iter().find(|m| m.organization.id == oid))
        .or_else(|| {
            me.current_organization_id
                .and_then(|oid| me.organizations.iter().find(|m| m.organization.id == oid))
        })
        .unwrap_or(&me.organizations[0]);

    // 1. Upsert remote user
    if let Some(existing) = users::Entity::find_by_id(me.user.id).one(db).await? {
        let mut am: users::ActiveModel = existing.into();
        am = am.reset_all();
        am.name = Set(me.user.name.clone());
        am.email = Set(email_lower);
        am.current_team_id = Set(Some(chosen.organization.id));
        am.email_verified_at = Set(Some(now));
        am.is_placeholder = Set(false);
        am.updated_at = Set(Some(now));
        am.update(db).await?;
    } else {
        users::ActiveModel {
            id: Set(me.user.id),
            name: Set(me.user.name.clone()),
            email: Set(email_lower),
            email_verified_at: Set(Some(now)),
            is_placeholder: Set(false),
            current_team_id: Set(Some(chosen.organization.id)),
            timezone: Set(me.user.timezone.clone().unwrap_or_else(|| "UTC".into())),
            week_start: Set(me.user.week_start.clone().unwrap_or_else(|| "monday".into())),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db)
        .await?;
    }

    // 2. Upsert remote organizations & memberships
    for ms in &me.organizations {
        let org = &ms.organization;
        if let Some(existing_org) = organizations::Entity::find_by_id(org.id).one(db).await? {
            let mut am: organizations::ActiveModel = existing_org.into();
            am = am.reset_all();
            am.name = Set(org.name.clone());
            if let Some(ref cur) = org.currency {
                am.currency = Set(cur.clone());
            }
            am.deleted_at = Set(None);
            am.updated_at = Set(Some(now));
            am.update(db).await?;
        } else {
            organizations::ActiveModel {
                id: Set(org.id),
                user_id: Set(me.user.id),
                name: Set(org.name.clone()),
                personal_team: Set(false),
                currency: Set(org.currency.clone().unwrap_or_else(|| "CNY".into())),
                employees_can_see_billable_rates: Set(true),
                employees_can_manage_tasks: Set(true),
                prevent_overlapping_time_entries: Set(false),
                breaks_enabled: Set(false),
                number_format: Set("1,000.00".into()),
                currency_format: Set("symbol_first".into()),
                date_format: Set("YYYY-MM-DD".into()),
                interval_format: Set("h:mm".into()),
                time_format: Set("24h".into()),
                allow_overlapping_entries: Set(true),
                allow_multiple_running_timers: Set(true),
                default_daily_capacity_minutes: Set(480),
                workday_start: Set("09:00".into()),
                workday_end: Set("18:00".into()),
                workdays_mask: Set(31),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(me.user.id)),
                last_device_id: Set(Some(device_id.to_owned())),
                ..Default::default()
            }
            .insert(db)
            .await?;
        }

        if let Some(existing_m) = members::Entity::find_by_id(ms.id).one(db).await? {
            let mut am: members::ActiveModel = existing_m.into();
            am = am.reset_all();
            am.organization_id = Set(org.id);
            am.user_id = Set(me.user.id);
            am.role = Set(ms.role.clone());
            am.deleted_at = Set(None);
            am.updated_at = Set(Some(now));
            am.update(db).await?;
        } else {
            members::ActiveModel {
                id: Set(ms.id),
                organization_id: Set(org.id),
                user_id: Set(me.user.id),
                role: Set(ms.role.clone().or_else(|| Some("employee".into()))),
                billable_rate: Set(None),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(me.user.id)),
                last_device_id: Set(Some(device_id.to_owned())),
            }
            .insert(db)
            .await?;
        }
    }

    upsert_sync_state_full(db, chosen.organization.id, device_id, Some(remote_url), None, None, None)
        .await?;

    Ok(PairResult {
        user_id: me.user.id,
        org_id: chosen.organization.id,
        member_id: chosen.id,
        org_name: chosen.organization.name.clone(),
        user_name: me.user.name,
    })
}

/// 执行一轮完整双向增量同步（默认使用进程级 `Storage::default()`）。
pub async fn sync_once(
    db: &DatabaseConnection,
    device_id: &str,
    org_id: Id,
    user_id: Id,
    remote_url: &str,
    token: &str,
    pull_limit: u64,
) -> KejianResult<SyncOutcomeSummary> {
    let storage = kejian_core::storage::Storage::default();
    sync_once_with_storage(
        db,
        device_id,
        org_id,
        user_id,
        remote_url,
        token,
        pull_limit,
        &storage,
    )
    .await
}

/// 执行一轮完整双向增量同步（含笔记图片双向同步；失败时会将错误信息写入 `sync_state.last_error`）。
#[allow(clippy::too_many_arguments)]
pub async fn sync_once_with_storage(
    db: &DatabaseConnection,
    device_id: &str,
    org_id: Id,
    user_id: Id,
    remote_url: &str,
    token: &str,
    pull_limit: u64,
    storage: &kejian_core::storage::Storage,
) -> KejianResult<SyncOutcomeSummary> {
    let remote_url = remote_url.trim().trim_end_matches('/');
    match sync_once_inner(
        db,
        device_id,
        org_id,
        user_id,
        remote_url,
        token.trim(),
        pull_limit,
        storage,
    )
    .await
    {
        Ok(summary) => Ok(summary),
        Err(e) => {
            let msg = e.to_string();
            if let Err(err) = upsert_sync_state_full(
                db,
                org_id,
                device_id,
                Some(remote_url),
                None,
                None,
                Some(&msg),
            )
            .await
            {
                tracing::warn!(error = %err, "failed to persist sync error state");
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_once_inner(
    db: &DatabaseConnection,
    device_id: &str,
    org_id: Id,
    user_id: Id,
    remote_url: &str,
    token: &str,
    pull_limit: u64,
    storage: &kejian_core::storage::Storage,
) -> KejianResult<SyncOutcomeSummary> {
    if remote_url.is_empty() {
        return Err(KejianError::BadRequest("请先填写远端同步服务地址".into()));
    }
    let raw_http = build_raw_http_client()?;
    let transport = build_http_transport()?;
    let sync = HttpSyncClient::new(remote_url, token, transport.as_ref());

    let mut cursor = sync_state::Entity::find_by_id(org_id)
        .one(db)
        .await?
        .map(|s| s.last_pulled_seq)
        .unwrap_or(0);

    let dirty_changes = collect_dirty_changes(db, org_id, user_id, device_id).await?;
    let mut pushed = 0usize;
    let mut merged = 0usize;
    let mut conflicts = 0usize;
    let mut rejected = 0usize;
    let mut first_reject_reason: Option<String> = None;
    let mut max_pushed_seq = 0i64;
    let mut conflicted_entities: HashSet<Id> = HashSet::new();

    // 推送笔记正文前先上传引用的本地图片，保证远端拉取端即可立即加载
    let images_uploaded = if !dirty_changes.is_empty() {
        upload_note_images(&raw_http, remote_url, token, org_id, &dirty_changes, storage).await?
    } else {
        0
    };

    if !dirty_changes.is_empty() {
        let push_req = PushRequest {
            device_id: device_id.to_string(),
            organization_id: org_id,
            changes: dirty_changes.clone(),
        };
        let outcomes = sync.push(push_req).await?;
        if outcomes.len() != dirty_changes.len() {
            return Err(KejianError::Internal(format!(
                "remote push returned {} outcomes for {} changes",
                outcomes.len(),
                dirty_changes.len()
            )));
        }
        for (ch, out) in dirty_changes.iter().zip(outcomes.iter()) {
            match &out.result {
                PushResult::Applied => {
                    let seq = out.applied_seq.ok_or_else(|| {
                        KejianError::Internal(format!(
                            "remote push returned Applied without applied_seq for {}:{}",
                            ch.entity_type, ch.entity_id
                        ))
                    })?;
                    let ver = out.new_version.unwrap_or(ch.version + 1);
                    mark_entity_synced(db, &ch.entity_type, ch.entity_id, seq, ver).await?;
                    upsert_snapshot(
                        db,
                        org_id,
                        &ch.entity_type,
                        ch.entity_id,
                        &ch.payload_json,
                        ver,
                    )
                    .await?;
                    max_pushed_seq = max_pushed_seq.max(seq);
                    pushed += 1;
                }
                PushResult::Merged => {
                    let seq = out.applied_seq.ok_or_else(|| {
                        KejianError::Internal(format!(
                            "remote push returned Merged without applied_seq for {}:{}",
                            ch.entity_type, ch.entity_id
                        ))
                    })?;
                    let ver = out.new_version.unwrap_or(ch.version + 1);
                    // 注意：此处不以推送前的本地载荷覆盖快照，交由随后的 pull 写入服务端合并结果。
                    mark_entity_synced(db, &ch.entity_type, ch.entity_id, seq, ver).await?;
                    max_pushed_seq = max_pushed_seq.max(seq);
                    merged += 1;
                }
                PushResult::Conflict(cp) => {
                    upsert_remote_conflict(db, cp).await?;
                    conflicted_entities.insert(cp.entity_id);
                    conflicts += 1;
                }
                PushResult::Rejected(reason) => {
                    // 保护未成功推送的本地实体，避免同轮 pull 以 LWW 静默覆盖用户编辑。
                    conflicted_entities.insert(ch.entity_id);
                    rejected += 1;
                    if first_reject_reason.is_none() {
                        first_reject_reason = Some(reason.clone());
                    }
                    tracing::warn!(
                        entity_type = %ch.entity_type,
                        entity_id = %ch.entity_id,
                        %reason,
                        "sync push rejected"
                    );
                }
            }
        }
    }

    // 拉取并对齐远端全部 open 冲突，确保冲突队列完整且保留服务端 ID
    let remote_open = sync.list_open_conflicts(org_id).await?;
    for cp in &remote_open {
        conflicted_entities.insert(cp.entity_id);
    }
    reconcile_local_open_conflicts(db, org_id, &remote_open).await?;

    // 按 has_more 循环分页拉取并真实物化到本地业务表
    let applier = CoreEntityApplier::client();
    let effective_limit = pull_limit.max(1);
    let mut total_pulled = 0usize;
    for _ in 0..MAX_PULL_PAGES {
        let pulled = sync
            .pull(org_id, cursor, effective_limit, Some(user_id))
            .await?;
        let batch_len = pulled.changes.len();
        let next_seq = pulled.next_seq;
        apply_pulled_with_applier(
            db,
            org_id,
            &pulled,
            true,
            device_id,
            Some(&applier),
            &conflicted_entities,
        )
        .await?;
        total_pulled += batch_len;
        if next_seq > cursor {
            cursor = next_seq;
        }
        if !pulled.has_more || batch_len == 0 {
            break;
        }
    }

    // 拉取完成后补齐本地缺失的远端笔记图片
    let images_downloaded =
        download_missing_note_images(db, &raw_http, remote_url, token, org_id, user_id, storage)
            .await?;

    let pushed_opt = (max_pushed_seq > 0).then_some(max_pushed_seq);
    let reject_err = (rejected > 0).then(|| {
        format!(
            "有 {rejected} 条本地变更被远端拒绝：{}",
            first_reject_reason.as_deref().unwrap_or("未知原因")
        )
    });
    upsert_sync_state_full(
        db,
        org_id,
        device_id,
        Some(remote_url),
        Some(cursor),
        pushed_opt,
        reject_err.as_deref(),
    )
    .await?;

    Ok(SyncOutcomeSummary {
        pushed,
        merged,
        conflicts,
        rejected,
        pulled: total_pulled,
        images_uploaded,
        images_downloaded,
        next_seq: cursor,
        bound_org_id: org_id,
    })
}

/// 裁决冲突：在线时先提交至远端权威裁决再物化到本地业务表，离线时走本地 scoped 裁决。
#[allow(clippy::too_many_arguments)]
pub async fn resolve_conflict_remote_or_local(
    db: &DatabaseConnection,
    device_id: &str,
    org_id: Id,
    user_id: Id,
    conflict_id: Id,
    resolution: Resolution,
    remote_url: Option<&str>,
    token: Option<&str>,
) -> KejianResult<ChangeRecord> {
    let applier = CoreEntityApplier::client();
    let url = remote_url.map(str::trim).filter(|s| !s.is_empty());
    let tok = token.map(str::trim).filter(|s| !s.is_empty());

    if let (Some(remote_url), Some(token)) = (url, tok) {
        let remote_url = remote_url.trim_end_matches('/');
        let transport = build_http_transport()?;
        let sync = HttpSyncClient::new(remote_url, token, transport.as_ref());
        let rec = sync
            .resolve_remote_conflict(org_id, conflict_id, &resolution)
            .await?;

        let txn = db.begin().await?;
        upsert_snapshot(
            &txn,
            org_id,
            &rec.entity_type,
            rec.entity_id,
            &rec.payload_json,
            rec.version,
        )
        .await?;
        applier
            .apply(
                &txn,
                ApplyContext {
                    organization_id: org_id,
                    entity_type: &rec.entity_type,
                    entity_id: rec.entity_id,
                    op: rec.op,
                    payload: &rec.payload_json,
                    new_version: rec.version,
                    new_seq: rec.seq,
                    device_id: &rec.device_id,
                    actor_user_id: rec.actor_user_id,
                },
            )
            .await?;
        let _ = insert_change_row(
            &txn,
            NewChange {
                organization_id: org_id,
                entity_type: &rec.entity_type,
                entity_id: rec.entity_id,
                op: rec.op,
                version: rec.version,
                device_id,
                actor_user_id: rec.actor_user_id,
                payload: &rec.payload_json,
            },
        )
        .await?;
        mark_local_conflict_resolved(&txn, conflict_id, &resolution, Some(user_id)).await?;
        txn.commit().await?;

        upsert_sync_state_full(
            db,
            org_id,
            device_id,
            Some(remote_url),
            None,
            Some(rec.seq),
            None,
        )
        .await?;
        return Ok(rec);
    }

    resolve_conflict_scoped(
        db,
        None,
        conflict_id,
        org_id,
        resolution,
        Some(user_id),
        device_id,
        Some(&applier),
    )
    .await
}

pub(crate) async fn collect_dirty_changes(
    db: &DatabaseConnection,
    org_id: Id,
    actor_user_id: Id,
    device_id: &str,
) -> KejianResult<Vec<ChangeRecord>> {
    let mut changes = Vec::new();
    let now = Utc::now();

    // 1. projects
    let dirty_projects = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(org_id))
        .filter(projects::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for p in dirty_projects {
        let base_ver = load_snapshot(db, org_id, p.id)
            .await?
            .map(|s| s.sync_version)
            .unwrap_or(0);
        if p.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = p.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339() }),
            )
        } else {
            let v = project_payload(&p);
            stage_local_edit(db, org_id, "project", p.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "project".into(),
            entity_id: p.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 2. tasks
    let dirty_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for t in dirty_tasks {
        let base_ver = load_snapshot(db, org_id, t.id)
            .await?
            .map(|s| s.sync_version)
            .unwrap_or(0);
        if t.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = t.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339() }),
            )
        } else {
            let v = task_payload(&t);
            stage_local_edit(db, org_id, "task", t.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "task".into(),
            entity_id: t.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 3. time_entries
    let dirty_entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org_id))
        .filter(time_entries::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for e in dirty_entries {
        let base_ver = load_snapshot(db, org_id, e.id)
            .await?
            .map(|s| s.sync_version)
            .unwrap_or(0);
        if e.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = e.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({
                    "deleted": true,
                    "deleted_at": del.and_utc().to_rfc3339(),
                    "user_id": e.user_id,
                    "member_id": e.member_id,
                }),
            )
        } else {
            let v = time_entry_payload(&e);
            stage_local_edit(db, org_id, "time_entry", e.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "time_entry".into(),
            entity_id: e.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 4. notes (private notes only pushed by their author)
    let dirty_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_id))
        .filter(notes::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for n in dirty_notes {
        if n.visibility == "private" && n.author_id != actor_user_id {
            continue;
        }
        let base_ver = load_snapshot(db, org_id, n.id)
            .await?
            .map(|s| s.sync_version)
            .unwrap_or(0);
        if n.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = n.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({
                    "deleted": true,
                    "deleted_at": del.and_utc().to_rfc3339(),
                    "visibility": n.visibility,
                    "author_id": n.author_id,
                }),
            )
        } else {
            let v = note_payload(&n);
            stage_local_edit(db, org_id, "note", n.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "note".into(),
            entity_id: n.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 5. settings (scope = "synced")
    let dirty_settings = settings::Entity::find()
        .filter(settings::Column::OrganizationId.eq(org_id))
        .filter(settings::Column::Scope.eq("synced"))
        .filter(settings::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for s in dirty_settings {
        let base_ver = load_snapshot(db, org_id, s.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if s.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = s.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({
                    "deleted": true,
                    "deleted_at": del.and_utc().to_rfc3339(),
                    "key": s.key,
                    "scope": s.scope,
                }),
            )
        } else {
            let v = setting_payload(&s);
            stage_local_edit(db, org_id, "setting", s.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "setting".into(),
            entity_id: s.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 6. note_entity_refs（D13 跨设备锚点同步，跳过他人 private 笔记）
    let dirty_refs = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
        .filter(note_entity_refs::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for r in dirty_refs {
        let parent = notes::Entity::find_by_id(r.note_id)
            .filter(notes::Column::OrganizationId.eq(org_id))
            .one(db)
            .await?;
        let (vis, author) = parent
            .as_ref()
            .map(|n| (n.visibility.as_str(), Some(n.author_id)))
            .unwrap_or(("org", Some(actor_user_id)));
        if vis == "private" && author != Some(actor_user_id) {
            continue;
        }
        let base_ver = load_snapshot(db, org_id, r.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if r.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = r.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({
                    "deleted": true,
                    "deleted_at": del.and_utc().to_rfc3339(),
                    "anchor_id": r.anchor_id,
                    "visibility": vis,
                    "author_id": author,
                }),
            )
        } else {
            let v = note_entity_ref_payload(&r, Some(vis), author);
            stage_local_edit(db, org_id, "note_entity_ref", r.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "note_entity_ref".into(),
            entity_id: r.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 7. task_dependencies
    let dirty_deps = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org_id))
        .filter(task_dependencies::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for d in dirty_deps {
        let base_ver = load_snapshot(db, org_id, d.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if d.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = d.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339() }),
            )
        } else {
            let v = task_dependency_payload(&d);
            stage_local_edit(db, org_id, "task_dependency", d.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "task_dependency".into(),
            entity_id: d.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 8. ai_providers（仅组织级，严禁包含密钥密文）
    let dirty_providers = ai_providers::Entity::find()
        .filter(ai_providers::Column::OrganizationId.eq(org_id))
        .filter(ai_providers::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for p in dirty_providers {
        let base_ver = load_snapshot(db, org_id, p.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if p.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = p.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339() }),
            )
        } else {
            let v = ai_provider_payload(&p);
            stage_local_edit(db, org_id, "ai_provider", p.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "ai_provider".into(),
            entity_id: p.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 9. habits (per-user private)
    let dirty_habits = habits::Entity::find()
        .filter(habits::Column::OrganizationId.eq(org_id))
        .filter(habits::Column::UserId.eq(actor_user_id))
        .filter(habits::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for h in dirty_habits {
        let base_ver = load_snapshot(db, org_id, h.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if h.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = h.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339(), "user_id": h.user_id }),
            )
        } else {
            let v = habit_payload(&h);
            stage_local_edit(db, org_id, "habit", h.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "habit".into(),
            entity_id: h.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 10. habit_logs (per-user private)
    let dirty_logs = habit_logs::Entity::find()
        .filter(habit_logs::Column::OrganizationId.eq(org_id))
        .filter(habit_logs::Column::UserId.eq(actor_user_id))
        .filter(habit_logs::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for l in dirty_logs {
        let base_ver = load_snapshot(db, org_id, l.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if l.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = l.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339(), "user_id": l.user_id }),
            )
        } else {
            let v = habit_log_payload(&l);
            stage_local_edit(db, org_id, "habit_log", l.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "habit_log".into(),
            entity_id: l.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 11. rewards (per-user private)
    let dirty_rewards = rewards::Entity::find()
        .filter(rewards::Column::OrganizationId.eq(org_id))
        .filter(rewards::Column::UserId.eq(actor_user_id))
        .filter(rewards::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for r in dirty_rewards {
        let base_ver = load_snapshot(db, org_id, r.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if r.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = r.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339(), "user_id": r.user_id }),
            )
        } else {
            let v = reward_payload(&r);
            stage_local_edit(db, org_id, "reward", r.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "reward".into(),
            entity_id: r.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    // 12. gamification_profiles (per-user private)
    let dirty_profiles = gamification_profiles::Entity::find()
        .filter(gamification_profiles::Column::OrganizationId.eq(org_id))
        .filter(gamification_profiles::Column::UserId.eq(actor_user_id))
        .filter(gamification_profiles::Column::SyncSeq.eq(0))
        .all(db)
        .await?;
    for gp in dirty_profiles {
        let base_ver = load_snapshot(db, org_id, gp.id)
            .await?
            .map(|snap| snap.sync_version)
            .unwrap_or(0);
        if gp.deleted_at.is_some() && base_ver == 0 {
            continue;
        }
        let (op, payload) = if let Some(del) = gp.deleted_at {
            (
                SyncOp::Delete,
                serde_json::json!({ "deleted": true, "deleted_at": del.and_utc().to_rfc3339(), "user_id": gp.user_id }),
            )
        } else {
            let v = gamification_profile_payload(&gp);
            stage_local_edit(db, org_id, "gamification_profile", gp.id, &v).await?;
            (SyncOp::Upsert, v)
        };
        changes.push(ChangeRecord {
            seq: 0,
            organization_id: org_id,
            entity_type: "gamification_profile".into(),
            entity_id: gp.id,
            op,
            version: base_ver,
            changed_at: now,
            device_id: device_id.into(),
            actor_user_id: Some(actor_user_id),
            payload_json: payload,
        });
    }

    Ok(changes)
}

async fn mark_entity_synced(
    db: &DatabaseConnection,
    entity_type: &str,
    entity_id: Id,
    new_seq: i64,
    new_version: i64,
) -> KejianResult<()> {
    match entity_type {
        "project" => {
            if let Some(m) = projects::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: projects::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "task" => {
            if let Some(m) = tasks::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: tasks::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "time_entry" => {
            if let Some(m) = time_entries::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: time_entries::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "note" => {
            if let Some(m) = notes::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: notes::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "setting" => {
            if let Some(m) = settings::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: settings::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "note_entity_ref" => {
            if let Some(m) = note_entity_refs::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: note_entity_refs::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.update(db).await?;
            }
        }
        "task_dependency" => {
            if let Some(m) = task_dependencies::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: task_dependencies::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "ai_provider" => {
            if let Some(m) = ai_providers::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: ai_providers::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "habit" => {
            if let Some(m) = habits::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: habits::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "habit_log" => {
            if let Some(m) = habit_logs::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: habit_logs::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "reward" => {
            if let Some(m) = rewards::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: rewards::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        "gamification_profile" => {
            if let Some(m) = gamification_profiles::Entity::find_by_id(entity_id).one(db).await? {
                let mut am: gamification_profiles::ActiveModel = m.into();
                am = am.reset_all();
                am.sync_seq = Set(new_seq);
                am.sync_version = Set(new_version);
                am.update(db).await?;
            }
        }
        _ => {}
    }
    Ok(())
}
