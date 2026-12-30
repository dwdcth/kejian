//! 冲突内核：`sync_conflicts` 三方快照持久化、裁决落库、UI diff 结构。
//!
//! - [`record_conflict`]：持久化 base/local/remote 三方快照 + 冲突字段名。
//!   同一实体已有 `open` 冲突时原地覆盖（幂等），不产生重复冲突行。
//! - [`resolve_conflict`]：按 [`Resolution`]（keep_local / keep_remote /
//!   merge）计算最终载荷，**同一事务**内：写业务表（经
//!   [`EntityApplier`]）→ 追加 `change_log`（分配新 `sync_seq`）→ 更新
//!   base 快照 → 置冲突状态为 `resolved_*` → 提交 → 提交后广播事件。
//! - [`diff_for_ui`]：可 serde 序列化的并排 diff 结构（字段名 / base /
//!   local / remote 三列 + 文本字段的行级 hunks），供 HTMX WebUI 与桌面端渲染。

use chrono::Utc;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    TransactionTrait, Unchanged,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use kejian_core::{
    ChangeRecord, ConflictPayload, ConflictRecord, ConflictStatus, Id, Resolution, KejianError,
    KejianResult, SyncEvent, SyncOp,
};
use uuid::Uuid;

use crate::change_log::{insert_change_row, is_tombstone, NewChange};
use crate::engine::{ApplyContext, EntityApplier, load_server_state};
use crate::entities::{self, sync_conflicts};
use crate::events::SyncEventBus;
use crate::merge::{self, ROOT_FIELD, is_text_field, line_change_hunks, lines_of};

/// 冲突模型行 → 公开契约 [`ConflictPayload`]。
fn model_to_payload(m: &sync_conflicts::Model) -> ConflictPayload {
    ConflictPayload {
        id: m.id,
        organization_id: m.organization_id,
        entity_type: m.entity_type.clone(),
        entity_id: m.entity_id,
        base_json: m.base_json.clone(),
        local_json: m.local_json.clone(),
        remote_json: m.remote_json.clone(),
        conflict_fields: conflict_fields_of(m),
        status: m.status.clone(),
    }
}

fn conflict_fields_of(m: &sync_conflicts::Model) -> Vec<String> {
    m.conflict_fields_json
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// 按 id 读取冲突行。
pub async fn load_conflict<C>(db: &C, conflict_id: Id) -> KejianResult<sync_conflicts::Model>
where
    C: ConnectionTrait,
{
    sync_conflicts::Entity::find_by_id(conflict_id)
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound(format!("sync_conflicts {conflict_id}")))
}

/// 持久化一条冲突（独立事务）。已存在同实体的 `open` 冲突时原地覆盖。
///
/// 返回带有持久化 `id` 与 `status = "open"` 的 [`ConflictRecord`]。
#[allow(clippy::too_many_arguments)]
pub async fn record_conflict(
    db: &DatabaseConnection,
    organization_id: Id,
    entity_type: &str,
    entity_id: Id,
    base: Option<&Value>,
    local: &Value,
    remote: &Value,
    conflict_fields: Vec<String>,
) -> KejianResult<ConflictRecord> {
    let txn = db.begin().await?;
    let payload = record_conflict_in_txn(
        &txn,
        organization_id,
        entity_type,
        entity_id,
        base,
        local,
        remote,
        conflict_fields,
    )
    .await?;
    txn.commit().await?;
    Ok(payload)
}

/// 事务内版本（引擎 push 在自身事务中调用，保证冲突行与变更同生共死）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_conflict_in_txn<C>(
    db: &C,
    organization_id: Id,
    entity_type: &str,
    entity_id: Id,
    base: Option<&Value>,
    local: &Value,
    remote: &Value,
    conflict_fields: Vec<String>,
) -> KejianResult<ConflictPayload>
where
    C: ConnectionTrait,
{
    let fields_json = Value::Array(
        conflict_fields
            .iter()
            .cloned()
            .map(Value::String)
            .collect(),
    );
    let status = ConflictStatus::Open.as_str().to_owned();
    let now = Utc::now().naive_utc();

    let existing = sync_conflicts::Entity::find()
        .filter(sync_conflicts::Column::OrganizationId.eq(organization_id))
        .filter(sync_conflicts::Column::EntityType.eq(entity_type))
        .filter(sync_conflicts::Column::EntityId.eq(entity_id))
        .filter(sync_conflicts::Column::Status.eq(ConflictStatus::Open.as_str()))
        .one(db)
        .await?;

    if let Some(m) = existing {
        let am = sync_conflicts::ActiveModel {
            id: Unchanged(m.id),
            organization_id: Unchanged(m.organization_id),
            entity_type: Unchanged(m.entity_type),
            entity_id: Unchanged(m.entity_id),
            base_json: Set(base.cloned()),
            local_json: Set(local.clone()),
            remote_json: Set(remote.clone()),
            conflict_fields_json: Set(fields_json),
            status: Set(status),
            resolved_by: Set(None),
            resolved_at: Set(None),
            created_at: Unchanged(m.created_at),
        };
        let updated = sync_conflicts::Entity::update(am).exec(db).await?;
        return Ok(model_to_payload(&updated));
    }

    let id = Uuid::new_v4();
    let am = sync_conflicts::ActiveModel {
        id: Set(id),
        organization_id: Set(organization_id),
        entity_type: Set(entity_type.to_owned()),
        entity_id: Set(entity_id),
        base_json: Set(base.cloned()),
        local_json: Set(local.clone()),
        remote_json: Set(remote.clone()),
        conflict_fields_json: Set(fields_json),
        status: Set(status.clone()),
        resolved_by: Set(None),
        resolved_at: Set(None),
        created_at: Set(Some(now)),
    };
    sync_conflicts::Entity::insert(am).exec(db).await?;
    Ok(ConflictPayload {
        id,
        organization_id,
        entity_type: entity_type.to_owned(),
        entity_id,
        base_json: base.cloned(),
        local_json: local.clone(),
        remote_json: remote.clone(),
        conflict_fields,
        status,
    })
}

/// 将服务端下发的 [`ConflictPayload`] 按**原始服务端 `id`** 写入/更新本地 `sync_conflicts` 表，
/// 确保桌面端发起远端裁决时携带准确的 `conflict_id`。
pub async fn upsert_remote_conflict<C>(db: &C, cp: &ConflictPayload) -> KejianResult<()>
where
    C: ConnectionTrait,
{
    let fields_json = Value::Array(
        cp.conflict_fields
            .iter()
            .cloned()
            .map(Value::String)
            .collect(),
    );
    let status = if cp.status.is_empty() {
        ConflictStatus::Open.as_str().to_owned()
    } else {
        cp.status.clone()
    };
    let now = Utc::now().naive_utc();
    if let Some(m) = sync_conflicts::Entity::find_by_id(cp.id).one(db).await? {
        let am = sync_conflicts::ActiveModel {
            id: Unchanged(m.id),
            organization_id: Set(cp.organization_id),
            entity_type: Set(cp.entity_type.clone()),
            entity_id: Set(cp.entity_id),
            base_json: Set(cp.base_json.clone()),
            local_json: Set(cp.local_json.clone()),
            remote_json: Set(cp.remote_json.clone()),
            conflict_fields_json: Set(fields_json),
            status: Set(status),
            resolved_by: Set(None),
            resolved_at: Set(None),
            created_at: Unchanged(m.created_at),
        };
        sync_conflicts::Entity::update(am).exec(db).await?;
    } else {
        let am = sync_conflicts::ActiveModel {
            id: Set(cp.id),
            organization_id: Set(cp.organization_id),
            entity_type: Set(cp.entity_type.clone()),
            entity_id: Set(cp.entity_id),
            base_json: Set(cp.base_json.clone()),
            local_json: Set(cp.local_json.clone()),
            remote_json: Set(cp.remote_json.clone()),
            conflict_fields_json: Set(fields_json),
            status: Set(status),
            resolved_by: Set(None),
            resolved_at: Set(None),
            created_at: Set(Some(now)),
        };
        sync_conflicts::Entity::insert(am).exec(db).await?;
    }
    Ok(())
}

/// 按远端 `open` 冲突列表对齐本地 `sync_conflicts`：
/// - 远端仍开放的冲突全部 upsert（保留服务端 ID）；
/// - 本地仍为 `open` 但远端已关闭的冲突标记为 `resolved_remote`。
pub async fn reconcile_local_open_conflicts<C>(
    db: &C,
    org_id: Id,
    remote_open: &[ConflictPayload],
) -> KejianResult<()>
where
    C: ConnectionTrait,
{
    let remote_ids: std::collections::HashSet<Id> = remote_open.iter().map(|c| c.id).collect();
    for cp in remote_open {
        if cp.organization_id != org_id {
            return Err(KejianError::Forbidden(format!(
                "remote conflict {} organization_id mismatch: expected {org_id}, got {}",
                cp.id, cp.organization_id
            )));
        }
        upsert_remote_conflict(db, cp).await?;
    }
    let local_open = sync_conflicts::Entity::find()
        .filter(sync_conflicts::Column::OrganizationId.eq(org_id))
        .filter(sync_conflicts::Column::Status.eq(ConflictStatus::Open.as_str()))
        .all(db)
        .await?;
    let now = Utc::now();
    for m in local_open {
        if !remote_ids.contains(&m.id) {
            let am = sync_conflicts::ActiveModel {
                id: Unchanged(m.id),
                status: Set(ConflictStatus::ResolvedRemote.as_str().to_owned()),
                resolved_at: Set(Some(now)),
                ..Default::default()
            };
            sync_conflicts::Entity::update(am).exec(db).await?;
        }
    }
    Ok(())
}

/// 远端裁决成功后，同步把本地冲突记录标记为已裁决。
pub async fn mark_local_conflict_resolved<C>(
    db: &C,
    conflict_id: Id,
    resolution: &Resolution,
    resolved_by: Option<Id>,
) -> KejianResult<()>
where
    C: ConnectionTrait,
{
    if let Some(m) = sync_conflicts::Entity::find_by_id(conflict_id).one(db).await? {
        let status = match resolution {
            Resolution::KeepLocal => ConflictStatus::ResolvedLocal,
            Resolution::KeepRemote => ConflictStatus::ResolvedRemote,
            Resolution::Merge { .. } => ConflictStatus::ResolvedMerged,
        };
        let am = sync_conflicts::ActiveModel {
            id: Unchanged(m.id),
            status: Set(status.as_str().to_owned()),
            resolved_by: Set(resolved_by),
            resolved_at: Set(Some(Utc::now())),
            ..Default::default()
        };
        sync_conflicts::Entity::update(am).exec(db).await?;
    }
    Ok(())
}

/// 按裁决生成最终载荷、落目标表并推进同步状态（同一事务）。
///
/// 步骤：
/// 1. 读取冲突行，必须为 `open`（否则 `BadRequest`）；
/// 2. 按 `resolution` 计算最终载荷：
///    - `KeepLocal` → `local_json`；`KeepRemote` → `remote_json`；
///    - `Merge { fields, note_body }` → 在 `merge_payloads(base, local,
///      remote)` 的自动合并结果上覆盖 `fields`（字段级勾选），并可再用
///      `note_body` 覆盖笔记正文 `body`；
/// 3. 同事务：调 [`EntityApplier`]（若提供）→ 追加 `change_log`（新
///    `sync_seq`）→ 更新 base 快照 → 冲突行置 `resolved_local` /
///    `resolved_remote` / `resolved_merged` 并记录 `resolved_by` /
///    `resolved_at`；
/// 4. 提交后广播 `SyncEvent`，返回新 `change_log` 记录。
///
/// 最终载荷若为墓碑（`deleted = true`），`change_log.op` 记为 `delete`。
#[allow(clippy::too_many_arguments)]
/// 裁决冲突（**无组织作用域的底层入口**，仅供库内/单机调用；服务端
/// HTTP 层必须走 [`resolve_conflict_scoped`] 做组织越权校验）。
pub async fn resolve_conflict(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    conflict_id: Id,
    resolution: Resolution,
    resolved_by: Option<Id>,
    device_id: &str,
    applier: Option<&dyn EntityApplier>,
) -> KejianResult<ChangeRecord> {
    resolve_conflict_inner(db, bus, conflict_id, None, resolution, resolved_by, device_id, applier)
        .await
}

/// 带组织作用域的裁决入口（HTTP handler 一律用这个）：冲突必须属于
/// `expected_org_id`，否则 `NotFound`（防跨组织越权裁决，审查 #12 P0）。
#[allow(clippy::too_many_arguments)]
pub async fn resolve_conflict_scoped(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    conflict_id: Id,
    expected_org_id: Id,
    resolution: Resolution,
    resolved_by: Option<Id>,
    device_id: &str,
    applier: Option<&dyn EntityApplier>,
) -> KejianResult<ChangeRecord> {
    resolve_conflict_inner(
        db,
        bus,
        conflict_id,
        Some(expected_org_id),
        resolution,
        resolved_by,
        device_id,
        applier,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_conflict_inner(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    conflict_id: Id,
    expected_org_id: Option<Id>,
    resolution: Resolution,
    resolved_by: Option<Id>,
    device_id: &str,
    applier: Option<&dyn EntityApplier>,
) -> KejianResult<ChangeRecord> {
    let txn = db.begin().await?;
    let m = load_conflict(&txn, conflict_id).await?;
    // 组织作用域校验（审查 #12 P0）：跨组织裁决 → NotFound（不泄露存在性）。
    if let Some(expected) = expected_org_id
        && m.organization_id != expected
    {
        let _ = txn.rollback().await;
        return Err(KejianError::NotFound(format!("冲突 {conflict_id}")));
    }
    if m.status != ConflictStatus::Open.as_str() {
        return Err(KejianError::BadRequest(format!(
            "冲突 {conflict_id} 已裁决（status={}），不可重复裁决",
            m.status
        )));
    }

    // 私密笔记归属校验（审查 #12 P0）：任一方快照为 private 笔记时，仅
    // 作者可裁决（裁决=以某一方或合并结果覆写实体）。
    if m.entity_type == "note" {
        let private_author = [Some(&m.local_json), Some(&m.remote_json), m.base_json.as_ref()]
            .into_iter()
            .flatten()
            .find(|p| {
                p.get("visibility").and_then(|v| v.as_str()) == Some("private")
            })
            .and_then(|p| p.get("author_id").and_then(|v| v.as_str()))
            .and_then(|a| Uuid::parse_str(a).ok());
        if let Some(author) = private_author
            && resolved_by != Some(author)
        {
            let _ = txn.rollback().await;
            return Err(KejianError::Forbidden(
                "私密笔记的冲突仅作者可裁决".into(),
            ));
        }
    }

    // 不可变标识字段（审查 #12 P0）：`Merge` 的字段覆盖黑名单——客户端
    // 不得借裁决篡改 id/organization_id/author_id 等身份与同步元数据。
    const IMMUTABLE: [&str; 8] = [
        "id",
        "organization_id",
        "author_id",
        "created_at",
        "sync_seq",
        "sync_version",
        "deleted_at",
        "last_modified_by",
    ];

    let base = m
        .base_json
        .clone()
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    let local_json = m.local_json.clone();
    let remote_json = m.remote_json.clone();

    let (final_payload, new_status) = match resolution {
        Resolution::KeepLocal => (local_json, ConflictStatus::ResolvedLocal),
        Resolution::KeepRemote => (remote_json, ConflictStatus::ResolvedRemote),
        Resolution::Merge { fields, note_body } => {
            if conflict_fields_of(&m).iter().any(|f| f == merge::DELETE_FIELD) {
                let _ = txn.rollback().await;
                return Err(KejianError::BadRequest(
                    "删除冲突不支持字段合并，请选择保留本地或采用远端".into(),
                ));
            }
            let (mut merged, _remaining) =
                merge::merge_payloads(&base, &local_json, &remote_json);
            if let Some(obj) = merged.as_object_mut() {
                for (k, v) in fields {
                    if IMMUTABLE.contains(&k.as_str()) {
                        continue; // 跳过不可变键覆盖（不改写、不报错，静默丢弃）
                    }
                    obj.insert(k, v);
                }
                if let Some(body) = note_body {
                    obj.insert("body".to_owned(), Value::String(body));
                }
            }
            (merged, ConflictStatus::ResolvedMerged)
        }
    };

    // 服务端当前版本（裁决前可能已被其它 push 推进）→ 新版本 = 当前 + 1
    let current = load_server_state(&txn, m.organization_id, &m.entity_type, m.entity_id).await?;
    let prev_version = current.as_ref().map(|s| s.version).unwrap_or(0);
    let new_version = prev_version + 1;
    let op = if is_tombstone(&final_payload) {
        SyncOp::Delete
    } else {
        SyncOp::Upsert
    };

    let record = insert_change_row(
        &txn,
        NewChange {
            organization_id: m.organization_id,
            entity_type: &m.entity_type,
            entity_id: m.entity_id,
            op,
            version: new_version,
            device_id,
            actor_user_id: resolved_by,
            payload: &final_payload,
        },
    )
    .await?;

    entities::upsert_snapshot(
        &txn,
        m.organization_id,
        &m.entity_type,
        m.entity_id,
        &final_payload,
        new_version,
    )
    .await?;

    if let Some(ap) = applier {
        ap.apply(
            &txn,
            ApplyContext {
                organization_id: m.organization_id,
                entity_type: &m.entity_type,
                entity_id: m.entity_id,
                op,
                payload: &final_payload,
                new_version,
                new_seq: record.seq,
                device_id,
                actor_user_id: resolved_by,
            },
        )
        .await?;
    }

    let am = sync_conflicts::ActiveModel {
        id: Unchanged(m.id),
        status: Set(new_status.as_str().to_owned()),
        resolved_by: Set(resolved_by),
        resolved_at: Set(Some(Utc::now())),
        ..Default::default()
    };
    sync_conflicts::Entity::update(am).exec(&txn).await?;

    txn.commit().await?;
    if let Some(b) = bus {
        b.publish(SyncEvent {
            organization_id: m.organization_id,
            seq: record.seq,
            entity_type: m.entity_type.clone(),
            entity_id: m.entity_id,
            op,
        });
    }
    Ok(record)
}

// ------------------------------------------------------------- UI diff 结构

/// 文本字段的行级 hunk（供 diff 面板渲染）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiTextHunk {
    pub base_lines: Vec<String>,
    pub local_lines: Vec<String>,
    pub remote_lines: Vec<String>,
    /// 双侧同一行块改成不同内容（需要人工裁决）。
    pub conflicted: bool,
}

/// 单字段并排 diff（字段名 / base / local / remote 三列）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiFieldDiff {
    pub field: String,
    /// `"text"`（含行级 hunks）或 `"value"`（标量/对象整体对比）。
    pub kind: String,
    pub base: Value,
    pub local: Value,
    pub remote: Value,
    /// 仅 `kind == "text"` 且三方均为字符串时提供。
    pub text_hunks: Option<Vec<UiTextHunk>>,
}

/// 一条冲突的完整 UI diff 载荷（serde 序列化后直供 WebUI/桌面渲染）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictDiffUi {
    pub conflict_id: Id,
    pub organization_id: Id,
    pub entity_type: String,
    pub entity_id: Id,
    pub status: String,
    pub conflict_fields: Vec<String>,
    pub fields: Vec<UiFieldDiff>,
}

/// 生成并排 diff 结构：列出三方不完全一致的叶子字段（对象递归下钻，
/// 以 `a.b` 命名）；文本字段附加行级 hunks（`line_change_hunks`：仅含
/// 实际发生改动的行块，`conflicted` 标注双边同块不同值）。
pub async fn diff_for_ui<C>(db: &C, conflict_id: Id) -> KejianResult<ConflictDiffUi>
where
    C: ConnectionTrait,
{
    let m = load_conflict(db, conflict_id).await?;
    let null = Value::Null;
    let base = m.base_json.clone().unwrap_or_else(|| Value::Object(Default::default()));
    let local = m.local_json.clone();
    let remote = m.remote_json.clone();

    let mut paths: Vec<String> = Vec::new();
    collect_diff_paths(&base, &local, &remote, String::new(), &mut paths);

    let mut fields: Vec<UiFieldDiff> = Vec::with_capacity(paths.len());
    for path in paths {
        let bv = field_at(&base, &path).cloned().unwrap_or(null.clone());
        let lv = field_at(&local, &path).cloned().unwrap_or(null.clone());
        let rv = field_at(&remote, &path).cloned().unwrap_or(null.clone());
        let leaf_key = path.rsplit('.').next().unwrap_or(path.as_str());
        let is_text = is_text_field(leaf_key, &bv, &lv, &rv);
        let text_hunks = if is_text {
            match (bv.as_str(), lv.as_str(), rv.as_str()) {
                (Some(b), Some(l), Some(r)) => {
                    let (bl, ll, rl) = (lines_of(b), lines_of(l), lines_of(r));
                    let hunks = line_change_hunks(&bl, &ll, &rl);
                    Some(
                        hunks
                            .into_iter()
                            .map(|h| UiTextHunk {
                                base_lines: h.base,
                                local_lines: h.local,
                                remote_lines: h.remote,
                                conflicted: h.conflicted,
                            })
                            .collect(),
                    )
                }
                _ => None,
            }
        } else {
            None
        };
        fields.push(UiFieldDiff {
            field: path,
            kind: if is_text { "text" } else { "value" }.to_owned(),
            base: bv,
            local: lv,
            remote: rv,
            text_hunks,
        });
    }

    let conflict_fields = conflict_fields_of(&m);
    if conflict_fields.iter().any(|f| f == merge::DELETE_FIELD) {
        fields.insert(
            0,
            UiFieldDiff {
                field: merge::DELETE_FIELD.to_owned(),
                kind: "delete".to_owned(),
                base,
                local,
                remote,
                text_hunks: None,
            },
        );
    }

    Ok(ConflictDiffUi {
        conflict_id: m.id,
        organization_id: m.organization_id,
        entity_type: m.entity_type.clone(),
        entity_id: m.entity_id,
        status: m.status.clone(),
        conflict_fields,
        fields,
    })
}

fn field_at<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    if path == ROOT_FIELD {
        return Some(v);
    }
    path.split('.').try_fold(v, |acc, key| acc.get(key))
}

/// 收集三方不完全一致的叶子路径（三方皆对象时递归下钻）。
fn collect_diff_paths(
    base: &Value,
    local: &Value,
    remote: &Value,
    path: String,
    out: &mut Vec<String>,
) {
    let null = Value::Null;
    if let (Some(b), Some(l), Some(r)) =
        (base.as_object(), local.as_object(), remote.as_object())
    {
        let mut keys: Vec<&String> = Vec::new();
        for src in [Some(b), Some(l), Some(r)].into_iter().flatten() {
            for k in src.keys() {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        for k in keys {
            let child = if path.is_empty() {
                k.clone()
            } else {
                format!("{path}.{k}")
            };
            let bv = b.get(k).unwrap_or(&null);
            let lv = l.get(k).unwrap_or(&null);
            let rv = r.get(k).unwrap_or(&null);
            collect_diff_paths(bv, lv, rv, child, out);
        }
    } else if !(base == local && local == remote) {
        out.push(if path.is_empty() {
            ROOT_FIELD.to_owned()
        } else {
            path
        });
    }
}
