//! 变更日志：追加（单调 `sync_seq` 分配 + 广播）、游标拉取（可见性过滤 +
//! 分页）、墓碑载荷工具与 `sync_state` 游标维护。
//!
//! ## 单调 `sync_seq`
//! `change_log.seq` 是 SQLite `INTEGER PRIMARY KEY AUTOINCREMENT`（
//! PostgreSQL 侧 `BIGSERIAL`），写入在单写者事务里完成，因此分配严格
//! 单调且不重复。服务端每应用一条 push 就在同一事务中追加一行并拿到
//! 新 `seq`；事务提交后由引擎调用 [`SyncEventBus::publish`] 广播。
//!
//! ## 拉取可见性
//! `notes`（`EntityType::Note`）遵循 SPEC §5.1 的严格过滤：
//! `payload.visibility == "org"`，或 `"private"` 且 `payload.author_id`
//! 等于当前用户。过滤在应用层按 `payload_json` 内字段完成（方言无关，
//! 覆盖内存 SQLite / PostgreSQL）。墓碑最小载荷不携带正文；若其带有
//! `visibility`/`author_id` 则按同一规则过滤，缺失可见性信息的墓碑
//! （对端从未见过内容的实体）仍然传播删除标记（无内容泄露，删除幂等）。

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, TransactionTrait, Unchanged,
};
use serde_json::Value;
use kejian_core::{
    ChangeRecord, EntityType, Id, PullResponse, KejianError, KejianResult, SyncEvent, SyncOp, Ts,
};
use uuid::Uuid;

use crate::entities::{change_log, sync_state};
use crate::events::SyncEventBus;

/// 单次 pull 的最大 `limit`（防止一次拉爆内存；超出会被截断）。
pub const MAX_PULL_LIMIT: u64 = 1000;

/// 内部批量扫描窗口（可见性过滤在内存做的批量大小）。
const SCAN_BATCH: u64 = 128;

/// 待追加的一条变更（`append_change` / 引擎事务内追加的入参）。
#[derive(Debug, Clone)]
pub struct NewChange<'a> {
    pub organization_id: Id,
    pub entity_type: &'a str,
    pub entity_id: Id,
    pub op: SyncOp,
    /// 应用后的新版本号（服务端分配，`change_log.version` 列值）。
    pub version: i64,
    pub device_id: &'a str,
    pub actor_user_id: Option<Id>,
    /// 实体全量 JSON（墓碑为最小删除标记载荷）。
    pub payload: &'a Value,
}

/// `SyncOp` → 列字符串。
pub fn sync_op_to_str(op: SyncOp) -> &'static str {
    match op {
        SyncOp::Upsert => "upsert",
        SyncOp::Delete => "delete",
    }
}

/// 列字符串 → `SyncOp`。
pub fn sync_op_from_str(s: &str) -> KejianResult<SyncOp> {
    match s {
        "upsert" => Ok(SyncOp::Upsert),
        "delete" => Ok(SyncOp::Delete),
        other => Err(KejianError::Internal(format!(
            "change_log.op 非法值：{other}"
        ))),
    }
}

/// 构造墓碑最小载荷（`op = delete` 时写入 `change_log` 与 base 快照）。
///
/// 仅保留 `deleted=true` / `deleted_at`，并从 `prior` 尽力携带
/// `visibility` / `author_id` 两个字段，使笔记可见性过滤对墓碑同样生效。
pub fn make_tombstone(prior: Option<&Value>, now: Ts) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("deleted".to_owned(), Value::Bool(true));
    obj.insert("deleted_at".to_owned(), Value::String(now.to_rfc3339()));
    if let Some(p) = prior {
        for key in ["visibility", "author_id", "user_id", "member_id"] {
            if let Some(v) = p.get(key) {
                obj.insert(key.to_owned(), v.clone());
            }
        }
    }
    Value::Object(obj)
}

/// 载荷是否为墓碑（软删标记）。
pub fn is_tombstone(payload: &Value) -> bool {
    payload
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `change_log` 模型行 → 公开契约 [`ChangeRecord`]。
pub fn model_to_record(m: change_log::Model) -> KejianResult<ChangeRecord> {
    Ok(ChangeRecord {
        seq: m.seq,
        organization_id: m.organization_id,
        entity_type: m.entity_type,
        entity_id: m.entity_id,
        op: sync_op_from_str(&m.op)?,
        version: m.version,
        changed_at: m.changed_at,
        device_id: m.device_id,
        actor_user_id: m.actor_user_id,
        payload_json: m.payload_json,
    })
}

/// 在既有事务/连接上追加一行变更日志（**不广播**；调用方在事务提交后
/// 自行 `publish`）。返回带有新分配 `seq` 的 [`ChangeRecord`]。
pub async fn insert_change_row<C>(db: &C, nc: NewChange<'_>) -> KejianResult<ChangeRecord>
where
    C: ConnectionTrait,
{
    let now = Utc::now();
    let am = change_log::ActiveModel {
        seq: sea_orm::NotSet,
        organization_id: Set(nc.organization_id),
        entity_type: Set(nc.entity_type.to_owned()),
        entity_id: Set(nc.entity_id),
        op: Set(sync_op_to_str(nc.op).to_owned()),
        version: Set(nc.version),
        changed_at: Set(now),
        device_id: Set(nc.device_id.to_owned()),
        actor_user_id: Set(nc.actor_user_id),
        payload_json: Set(nc.payload.clone()),
    };
    let inserted = change_log::Entity::insert(am).exec(db).await?;
    Ok(ChangeRecord {
        seq: inserted.last_insert_id,
        organization_id: nc.organization_id,
        entity_type: nc.entity_type.to_owned(),
        entity_id: nc.entity_id,
        op: nc.op,
        version: nc.version,
        changed_at: now,
        device_id: nc.device_id.to_owned(),
        actor_user_id: nc.actor_user_id,
        payload_json: nc.payload.clone(),
    })
}

/// 独立事务追加一条变更并广播 `SyncEvent`（`seq` 单调分配）。
///
/// 事务提交后才广播，保证订阅者看到的 `seq` 一定已落库。引擎内部因为
/// 还要同事务写快照/业务表，用的是 [`insert_change_row`] + 提交后手动广播。
pub async fn append_change(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    nc: NewChange<'_>,
) -> KejianResult<ChangeRecord> {
    let txn = db.begin().await?;
    let record = insert_change_row(&txn, nc).await?;
    txn.commit().await?;
    if let Some(bus) = bus {
        bus.publish(SyncEvent {
            organization_id: record.organization_id,
            seq: record.seq,
            entity_type: record.entity_type.clone(),
            entity_id: record.entity_id,
            op: record.op,
        });
    }
    Ok(record)
}

/// 可见性过滤：
/// - 过滤 REST 遗留的 `(op = upsert, payload_json = NULL)` 占位行（防止污染基线快照）；
/// - `note`：`visibility == "org"` 或 `"private"` 且 `author_id` 等于当前用户；
/// - `time_entry`：缺失 `time-entries:view:all` 时仅返回 `user_id == viewer` 的条目；
/// - 其余实体恒可见。
fn visible_to_user(
    rec: &ChangeRecord,
    user_id: Option<Id>,
    can_view_all_time_entries: bool,
) -> bool {
    if rec.version <= 0 || (rec.op == SyncOp::Upsert && rec.payload_json.is_null()) {
        return false;
    }
    if rec.entity_type == "time_entry" && !can_view_all_time_entries {
        let owner = rec
            .payload_json
            .get("user_id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok());
        return match (owner, user_id) {
            (Some(o), Some(u)) => o == u,
            (None, _) => is_tombstone(&rec.payload_json),
            _ => false,
        };
    }
    if matches!(
        rec.entity_type.as_str(),
        "habit" | "habit_log" | "reward" | "gamification_profile"
    ) {
        let owner = rec
            .payload_json
            .get("user_id")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok());
        return match (owner, user_id) {
            (Some(o), Some(u)) => o == u,
            (None, _) => is_tombstone(&rec.payload_json),
            _ => false,
        };
    }
    if rec.entity_type != EntityType::Note.as_str()
        && rec.entity_type != EntityType::NoteEntityRef.as_str()
    {
        return true;
    }
    let payload = &rec.payload_json;
    let visibility = payload.get("visibility").and_then(Value::as_str);
    let author = payload
        .get("author_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    match visibility {
        Some("org") => true,
        Some("private") => match (author, user_id) {
            (Some(a), Some(u)) => a == u,
            _ => false,
        },
        _ => {
            // 墓碑最小载荷或缺失可见性字段：仅当是 delete 标记时放行传播；
            // 非墓碑且无法判定可见性的笔记默认拒绝（严格过滤）。
            is_tombstone(payload)
        }
    }
}

/// 游标拉取（默认放行 `time_entry` 全组织视图，仅供单机回环/历史调用方使用；
/// HTTP 服务端必须调用 [`pull_changes_scoped`] 并传入真实 RBAC 标记）。
pub async fn pull_changes<C>(
    db: &C,
    org_id: Id,
    since_seq: i64,
    limit: u64,
    user_id: Option<Id>,
) -> KejianResult<PullResponse>
where
    C: ConnectionTrait,
{
    pull_changes_scoped(db, org_id, since_seq, limit, user_id, true).await
}

/// 带 RBAC 作用域的游标拉取：返回 `org` 下 `seq > since_seq` 的有序可见变更
/// （最多 `limit` 条），附 `next_seq` 与 `has_more`。
pub async fn pull_changes_scoped<C>(
    db: &C,
    org_id: Id,
    since_seq: i64,
    limit: u64,
    user_id: Option<Id>,
    can_view_all_time_entries: bool,
) -> KejianResult<PullResponse>
where
    C: ConnectionTrait,
{
    let limit = limit.clamp(1, MAX_PULL_LIMIT) as usize;
    let mut cursor = since_seq.max(0);
    let mut changes: Vec<ChangeRecord> = Vec::new();

    loop {
        let rows = change_log::Entity::find()
            .filter(change_log::Column::OrganizationId.eq(org_id))
            .filter(change_log::Column::Seq.gt(cursor))
            .order_by_asc(change_log::Column::Seq)
            .limit(SCAN_BATCH)
            .all(db)
            .await?;
        if rows.is_empty() {
            break;
        }
        let fetched = rows.len() as u64;
        for m in rows {
            cursor = m.seq;
            let rec = model_to_record(m)?;
            if visible_to_user(&rec, user_id, can_view_all_time_entries) {
                changes.push(rec);
            }
        }
        if changes.len() > limit {
            break;
        }
        if fetched < SCAN_BATCH {
            break;
        }
    }

    let has_more = changes.len() > limit;
    if has_more {
        changes.truncate(limit);
    }
    let next_seq = changes.last().map(|r| r.seq).unwrap_or(cursor);
    Ok(PullResponse {
        changes,
        next_seq,
        has_more,
    })
}

/// 写入/更新 `sync_state` 游标记录。
///
/// - `pulled` / `pushed` 为 `Some` 时更新对应游标（取较大值保持单调）；
/// - `error` 为 `Some` 记录最近错误，`None` 清空错误；
/// - `last_sync_at` 总是刷新为当前时间。
pub async fn upsert_sync_state<C>(
    db: &C,
    org_id: Id,
    device_id: &str,
    pulled: Option<i64>,
    pushed: Option<i64>,
    error: Option<&str>,
) -> KejianResult<sync_state::Model>
where
    C: ConnectionTrait,
{
    upsert_sync_state_full(db, org_id, device_id, None, pulled, pushed, error).await
}

/// 完整版 `sync_state` 更新：可同时写入 `remote_url`、`last_pulled_seq`、
/// `last_pushed_seq` 与 `last_error`。
pub async fn upsert_sync_state_full<C>(
    db: &C,
    org_id: Id,
    device_id: &str,
    remote_url: Option<&str>,
    pulled: Option<i64>,
    pushed: Option<i64>,
    error: Option<&str>,
) -> KejianResult<sync_state::Model>
where
    C: ConnectionTrait,
{
    let now: DateTime<Utc> = Utc::now();
    let error_str = error.map(str::to_owned);
    match sync_state::Entity::find_by_id(org_id).one(db).await? {
        Some(m) => {
            let new_pulled = pulled.map(|v| v.max(m.last_pulled_seq)).unwrap_or(m.last_pulled_seq);
            let new_pushed = pushed.map(|v| v.max(m.last_pushed_seq)).unwrap_or(m.last_pushed_seq);
            let remote_col = match remote_url {
                Some(url) => Set(Some(url.trim().to_owned())),
                None => Unchanged(m.remote_url),
            };
            let am = sync_state::ActiveModel {
                organization_id: Unchanged(m.organization_id),
                remote_url: remote_col,
                last_pulled_seq: Set(new_pulled),
                last_pushed_seq: Set(new_pushed),
                device_id: Set(device_id.to_owned()),
                last_sync_at: Set(Some(now)),
                last_error: Set(error_str),
            };
            Ok(sync_state::Entity::update(am).exec(db).await?)
        }
        None => {
            let am = sync_state::ActiveModel {
                organization_id: Set(org_id),
                remote_url: Set(remote_url.map(|u| u.trim().to_owned())),
                last_pulled_seq: Set(pulled.unwrap_or(0).max(0)),
                last_pushed_seq: Set(pushed.unwrap_or(0).max(0)),
                device_id: Set(device_id.to_owned()),
                last_sync_at: Set(Some(now)),
                last_error: Set(error_str),
            };
            sync_state::Entity::insert(am).exec(db).await?;
            // SQLite 无 RETURNING 主键（org PK），重新读回新行。
            Ok(sync_state::Entity::find_by_id(org_id)
                .one(db)
                .await?
                .expect("just inserted"))
        }
    }
}
