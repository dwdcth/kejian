//! push 协议内核：RBAC → 版本比对 → 应用 / 3-way 合并 / 冲突 / 拒绝。
//!
//! 每条 push 变更独立一个事务：
//!
//! 1. **RBAC**（调用方注入 `rbac: &dyn Fn(user_id, entity_type)`）：
//!    越权 → `Rejected(reason)`；非权限类错误（如 DB 故障）向上透传。
//! 2. **服务端当前态**（`load_server_state`）：取自 `sync_base_snapshots`
//!    与 `change_log` 最新行（二者同事务维护，取版本高者为准）。
//! 3. **裁决**：
//!    - 服务端无实体：`upsert` + base `version == 0` → 新建（Applied v1）；
//!      `delete` / 非零 base → `Rejected`；
//!    - 服务端是墓碑：一律 `Rejected`（`delete` → 墓碑已存在；`upsert` →
//!      需经冲突/裁决流恢复）；
//!    - **无分叉**（`change.version == 服务端当前版本`）→ 直接应用：
//!      `upsert` 全量覆盖，`delete` 生成墓碑（`payload.deleted = true`），
//!      新版本 = 当前 + 1，分配新 `sync_seq`，返回 `Applied`；
//!    - **分叉**（版本不等）：
//!      - `delete` vs 服务端修改 → 冲突（`conflict_fields = ["(delete)"]`），
//!        持久化 `sync_conflicts`，返回 `Conflict(payload)`；
//!      - `upsert` → 以 `change.version` 对应的历史载荷为 base 做字段级
//!        3-way（[`crate::merge::merge_payloads`]，文本字段含行级自动合并）。
//!        零冲突字段 → 应用合并结果，返回 `Merged`；否则持久化
//!        `sync_conflicts`，返回 `Conflict(payload)`（服务端当前态保持不变）。
//! 4. **应用**：同事务内 追加 `change_log`（分配单调 `seq`）→ 更新
//!    `sync_base_snapshots` → 调 [`EntityApplier`] 写业务表 → 提交 →
//!    提交后广播 [`SyncEvent`]。
//!
//! ## 墓碑恢复
//! 墓碑化实体收到 `upsert` 一律 `Rejected`（本内核不提供自动复活；桌面/
//! 服务端可在冲突裁决或显式恢复接口里以 `op = upsert` 写新版本）。

use std::future::Future;
use std::pin::Pin;

use chrono::Utc;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QueryOrder, TransactionTrait,
};
use serde_json::Value;
use kejian_core::{
    ChangeRecord, Id, PushOutcome, PushRequest, PushResult, KejianError, KejianResult, SyncEvent,
    SyncOp,
};

use crate::change_log::{
    self, insert_change_row, is_tombstone, make_tombstone, NewChange,
};
use crate::conflict;
use crate::entities::{self, change_log as change_log_entity, sync_base_snapshots};
use crate::events::SyncEventBus;
use crate::merge::{self, DELETE_FIELD};

/// 服务端对某实体的当前认知（快照/日志合并结果）。
#[derive(Debug, Clone, PartialEq)]
pub struct ServerState {
    pub payload: Value,
    pub version: i64,
    pub is_tombstone: bool,
}

/// 业务表物化回调的上下文（与 `change_log` 写入同事务）。
#[derive(Debug, Clone)]
pub struct ApplyContext<'a> {
    pub organization_id: Id,
    pub entity_type: &'a str,
    pub entity_id: Id,
    pub op: SyncOp,
    /// 裁决后的最终实体载荷（墓碑时为最小删除标记）。
    pub payload: &'a Value,
    /// 应用后的新 `sync_version`。
    pub new_version: i64,
    /// 本条变更分配的 `sync_seq`（业务表 `sync_seq` 列可直接落此值）。
    pub new_seq: i64,
    pub device_id: &'a str,
    pub actor_user_id: Option<Id>,
}

/// 业务表物化回调（由 `kejian-server` / `kejian-ui` / 测试注入）。
///
/// 收到的是同步内核在**同一事务**里裁决后的最终态；实现方应把
/// `ctx.payload` 写入对应业务表（或软删墓碑），失败时返回 `Err` 使整个
/// 同步事务回滚（`change_log` 与快照不会留下幻影记录）。
///
/// 实现提示：`DatabaseTransaction` 是 `Clone`（共享同一底层事务），需要
/// 在回调内 `tokio::spawn` 或跨 `await` 持有时可先 `let txn = txn.clone();`。
pub trait EntityApplier: Send + Sync {
    fn apply<'a>(
        &'a self,
        txn: &'a DatabaseTransaction,
        ctx: ApplyContext<'a>,
    ) -> Pin<Box<dyn Future<Output = KejianResult<()>> + Send + 'a>>;
}

/// 读取服务端当前态（`sync_base_snapshots` 与 `change_log` 最新行合并，
/// 版本高者为准；实体类型与快照不一致视为内部错误）。
pub async fn load_server_state<C>(
    db: &C,
    organization_id: Id,
    entity_type: &str,
    entity_id: Id,
) -> KejianResult<Option<ServerState>>
where
    C: ConnectionTrait,
{
    let snap = sync_base_snapshots::Entity::find_by_id((organization_id, entity_id))
        .one(db)
        .await?;
    if let Some(s) = &snap {
        if s.entity_type != entity_type {
            return Err(KejianError::Internal(format!(
                "sync_base_snapshots.entity_type 不一致：entity_id={entity_id} 快照为 {}，请求为 {entity_type}",
                s.entity_type
            )));
        }
    }
    let last = change_log_entity::Entity::find()
        .filter(change_log_entity::Column::OrganizationId.eq(organization_id))
        .filter(change_log_entity::Column::EntityType.eq(entity_type))
        .filter(change_log_entity::Column::EntityId.eq(entity_id))
        .filter(change_log_entity::Column::Version.gt(0))
        .order_by_desc(change_log_entity::Column::Seq)
        .one(db)
        .await?;

    let (payload, version, last_is_delete) = match (snap, last) {
        (Some(s), Some(l)) => {
            let l_is_delete = l.op == "delete";
            if l.version >= s.sync_version {
                (l.payload_json, l.version, Some(l_is_delete))
            } else {
                (s.payload_json, s.sync_version, None)
            }
        }
        (Some(s), None) => (s.payload_json, s.sync_version, None),
        (None, Some(l)) => {
            let l_is_delete = l.op == "delete";
            (l.payload_json, l.version, Some(l_is_delete))
        }
        (None, None) => return Ok(None),
    };
    let tomb = is_tombstone(&payload) || last_is_delete == Some(true);
    Ok(Some(ServerState {
        payload,
        version,
        is_tombstone: tomb,
    }))
}

/// 按客户端 `base version` 取历史 base 载荷：优先 `change_log` 中
/// `version == base` 的最新一行；历史被裁剪时退回当前快照（仅当快照
/// 版本恰等于 `base`）。找不到返回 `None`（调用方保守按空对象处理，
/// 否则任何双侧差异都会成冲突）。
pub async fn load_base_payload<C>(
    db: &C,
    organization_id: Id,
    entity_type: &str,
    entity_id: Id,
    base_version: i64,
) -> KejianResult<Option<Value>>
where
    C: ConnectionTrait,
{
    if base_version <= 0 {
        return Ok(None);
    }
    let row = change_log_entity::Entity::find()
        .filter(change_log_entity::Column::OrganizationId.eq(organization_id))
        .filter(change_log_entity::Column::EntityType.eq(entity_type))
        .filter(change_log_entity::Column::EntityId.eq(entity_id))
        .filter(change_log_entity::Column::Version.eq(base_version))
        .order_by_desc(change_log_entity::Column::Seq)
        .one(db)
        .await?;
    if let Some(r) = row {
        return Ok(Some(r.payload_json));
    }
    let snap = sync_base_snapshots::Entity::find_by_id((organization_id, entity_id))
        .one(db)
        .await?;
    Ok(snap
        .filter(|s| s.sync_version == base_version && s.entity_type == entity_type)
        .map(|s| s.payload_json))
}

fn rejected(reason: impl Into<String>) -> PushOutcome {
    PushOutcome {
        applied_seq: None,
        new_version: None,
        result: PushResult::Rejected(reason.into()),
    }
}

/// 处理一次 push 请求：按序逐条处理 `req.changes`，返回等长有序的
/// [`PushOutcome`]。
///
/// **偏离任务书签名的说明**：在 `(db, req, rbac)` 基础上追加了
/// `bus`（提交后广播事件，可空）与 `applier`（业务表物化回调，可空）——
/// 同步内核自身只维护四张同步表，业务表写入经回调注入。返回
/// `KejianResult<Vec<PushOutcome>>`：数据库/内部错误整体上抛，业务裁决
/// （应用/合并/冲突/拒绝）全部编码在逐条 outcome 里。
pub async fn push_changes(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    req: &PushRequest,
    rbac: &(dyn Fn(Id, &str) -> KejianResult<()> + Send + Sync),
    applier: Option<&dyn EntityApplier>,
) -> KejianResult<Vec<PushOutcome>> {
    let mut outcomes = Vec::with_capacity(req.changes.len());
    for change in &req.changes {
        let outcome = process_one(db, bus, req, change, rbac, applier).await?;
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

async fn process_one(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    req: &PushRequest,
    change: &ChangeRecord,
    rbac: &(dyn Fn(Id, &str) -> KejianResult<()> + Send + Sync),
    applier: Option<&dyn EntityApplier>,
) -> KejianResult<PushOutcome> {
    if change.organization_id != req.organization_id {
        return Ok(rejected("organization_id 与 PushRequest 不一致"));
    }

    // 回退：单条 change 未带 device_id 时用请求级 device_id
    let mut effective = change.clone();
    if effective.device_id.is_empty() {
        effective.device_id = req.device_id.clone();
    }
    let change = &effective;

    let entity_type = change.entity_type.as_str();
    let Some(actor) = change.actor_user_id else {
        return Ok(rejected("缺少 actor_user_id，无法进行 RBAC 校验"));
    };
    match rbac(actor, entity_type) {
        Ok(()) => {}
        Err(KejianError::Forbidden(msg)) => return Ok(rejected(format!("越权：{msg}"))),
        Err(KejianError::Unauthorized) => return Ok(rejected("未认证：RBAC 拒绝")),
        Err(KejianError::NotFound(msg)) => return Ok(rejected(format!("权限对象不存在：{msg}"))),
        Err(other) => return Err(other),
    }

    let txn = db.begin().await?;
    // PostgreSQL 并发推送同一实体（含首次插入）使用事务级咨询锁串行化，防止丢更新；
    // SQLite 单写者事务已天然串行化。
    if txn.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        let org_key = i64::from_le_bytes(req.organization_id.as_bytes()[..8].try_into().unwrap_or([0; 8]));
        let ent_key = i64::from_le_bytes(change.entity_id.as_bytes()[..8].try_into().unwrap_or([0; 8]));
        txn.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock($1, $2)",
            vec![org_key.into(), ent_key.into()],
        ))
        .await?;
    }
    let state = load_server_state(&txn, req.organization_id, entity_type, change.entity_id).await?;

    // 工时条目归属校验（P0-3）：own 级成员仅能增改删本人条目，否则要求 :all 权限。
    if entity_type == "time_entry" {
        match &state {
            Some(server) => {
                let owner = server
                    .payload
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .and_then(|a| uuid::Uuid::parse_str(a).ok());
                if owner != Some(actor) {
                    let all_perm = match change.op {
                        SyncOp::Delete => "time_entry:delete:all",
                        SyncOp::Upsert => "time_entry:update:all",
                    };
                    if rbac(actor, all_perm).is_err() {
                        let _ = txn.rollback().await;
                        return Ok(rejected("无权修改他人时间条目"));
                    }
                }
            }
            None => {
                if change.op == SyncOp::Upsert
                    && let Some(uid_str) = change.payload_json.get("user_id").and_then(|v| v.as_str())
                    && uuid::Uuid::parse_str(uid_str).ok() != Some(actor)
                    && rbac(actor, "time_entry:create:all").is_err()
                {
                    let _ = txn.rollback().await;
                    return Ok(rejected("无权为他人创建时间条目"));
                }
            }
        }
    }

    // 私密笔记归属校验（审查 P0：pull 侧有 `visible_to_user`，push 侧原来
    // 只靠 org 级 RBAC——同 org 成员猜中 entity_id 即可覆盖/墓碑删他人
    // private 笔记）。规则：
    // - 既有（含墓碑）：以**服务端 prior** 的 `visibility`/`author_id` 为准，
    //   private 时仅作者可改/可删——不信任 push 载荷里被抹掉的字段；
    // - 新建：payload 声明 `visibility == "private"` 时 `author_id` 必须
    //   等于 actor（缺失视为越权，宁拒不漏）。
    if entity_type == "note" || entity_type == "note_entity_ref" {
        match &state {
            Some(server) => {
                let author = server
                    .payload
                    .get("author_id")
                    .and_then(|v| v.as_str())
                    .and_then(|a| uuid::Uuid::parse_str(a).ok());
                let is_private = server
                    .payload
                    .get("visibility")
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| v == "private");
                if is_private && author != Some(actor) {
                    let _ = txn.rollback().await;
                    return Ok(rejected("无权修改他人私密笔记"));
                }
            }
            None => {
                if change.op == SyncOp::Upsert {
                    let payload = &change.payload_json;
                    let is_private = payload
                        .get("visibility")
                        .and_then(|v| v.as_str())
                        .is_some_and(|v| v == "private");
                    let author_is_actor = payload
                        .get("author_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|a| a == actor.to_string());
                    if is_private && !author_is_actor {
                        let _ = txn.rollback().await;
                        return Ok(rejected("新建 private 笔记的 author_id 必须是操作者"));
                    }
                }
            }
        }
    }

    let Some(state) = state else {
        // ---- 服务端不存在该实体 ----
        if change.op == SyncOp::Delete {
            let _ = txn.rollback().await;
            return Ok(rejected("服务端不存在该实体，无可删除的墓碑"));
        }
        if change.version != 0 {
            let _ = txn.rollback().await;
            return Ok(rejected(format!(
                "服务端不存在该实体，但 push 携带非零 base version={}",
                change.version
            )));
        }
        return apply_and_finish(
            txn,
            bus,
            req.organization_id,
            change,
            change.payload_json.clone(),
            SyncOp::Upsert,
            0,
            PushResult::Applied,
            applier,
        )
        .await;
    };

    // ---- 服务端已是墓碑 ----
    if state.is_tombstone {
        let _ = txn.rollback().await;
        return Ok(match change.op {
            SyncOp::Delete => rejected("墓碑已存在（该实体在服务端已删除）"),
            SyncOp::Upsert => rejected("实体在服务端已墓碑化，恢复需走裁决/显式恢复流程"),
        });
    }

    // ---- 无分叉：直接应用 ----
    if change.version == state.version {
        let (payload, op) = match change.op {
            SyncOp::Delete => (
                make_tombstone(Some(&state.payload), Utc::now()),
                SyncOp::Delete,
            ),
            SyncOp::Upsert => (change.payload_json.clone(), SyncOp::Upsert),
        };
        return apply_and_finish(
            txn,
            bus,
            req.organization_id,
            change,
            payload,
            op,
            state.version,
            PushResult::Applied,
            applier,
        )
        .await;
    }

    // ---- 版本分叉：3-way 合并 / 冲突 ----
    let base_opt = load_base_payload(
        &txn,
        req.organization_id,
        entity_type,
        change.entity_id,
        change.version,
    )
    .await?;
    let base = base_opt
        .clone()
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));

    if change.op == SyncOp::Delete {
        // 删除 vs 服务端修改：无字段级调和语义，直接持久化冲突（两方数据都保留）
        let tomb = make_tombstone(Some(&state.payload), Utc::now());
        let payload = conflict::record_conflict_in_txn(
            &txn,
            req.organization_id,
            entity_type,
            change.entity_id,
            base_opt.as_ref(),
            &tomb,
            &state.payload,
            vec![DELETE_FIELD.to_owned()],
        )
        .await?;
        txn.commit().await?;
        return Ok(PushOutcome {
            applied_seq: None,
            new_version: None,
            result: PushResult::Conflict(payload),
        });
    }

    let (merged, conflicts) = merge::merge_payloads(&base, &change.payload_json, &state.payload);
    if conflicts.is_empty() {
        let op = if change_log::is_tombstone(&merged) {
            SyncOp::Delete
        } else {
            SyncOp::Upsert
        };
        return apply_and_finish(
            txn,
            bus,
            req.organization_id,
            change,
            merged,
            op,
            state.version,
            PushResult::Merged,
            applier,
        )
        .await;
    }

    let payload = conflict::record_conflict_in_txn(
        &txn,
        req.organization_id,
        entity_type,
        change.entity_id,
        base_opt.as_ref(),
        &change.payload_json,
        &state.payload,
        conflicts,
    )
    .await?;
    txn.commit().await?;
    Ok(PushOutcome {
        applied_seq: None,
        new_version: None,
        result: PushResult::Conflict(payload),
    })
}

/// 同事务落库一条已裁决变更：`change_log`（分配 seq）→ base 快照 →
/// 业务表回调 → 提交 → 提交后广播。
#[allow(clippy::too_many_arguments)]
async fn apply_and_finish(
    txn: DatabaseTransaction,
    bus: Option<&SyncEventBus>,
    organization_id: Id,
    change: &ChangeRecord,
    payload: Value,
    op: SyncOp,
    prev_version: i64,
    result: PushResult,
    applier: Option<&dyn EntityApplier>,
) -> KejianResult<PushOutcome> {
    let new_version = prev_version + 1;
    let entity_type = change.entity_type.as_str();
    let record = insert_change_row(
        &txn,
        NewChange {
            organization_id,
            entity_type,
            entity_id: change.entity_id,
            op,
            version: new_version,
            device_id: change.device_id.as_str(),
            actor_user_id: change.actor_user_id,
            payload: &payload,
        },
    )
    .await?;
    entities::upsert_snapshot(
        &txn,
        organization_id,
        entity_type,
        change.entity_id,
        &payload,
        new_version,
    )
    .await?;
    if let Some(ap) = applier {
        ap.apply(
            &txn,
            ApplyContext {
                organization_id,
                entity_type,
                entity_id: change.entity_id,
                op,
                payload: &payload,
                new_version,
                new_seq: record.seq,
                device_id: change.device_id.as_str(),
                actor_user_id: change.actor_user_id,
            },
        )
        .await?;
    }
    txn.commit().await?;
    if let Some(b) = bus {
        b.publish(SyncEvent {
            organization_id,
            seq: record.seq,
            entity_type: change.entity_type.clone(),
            entity_id: change.entity_id,
            op,
        });
    }
    Ok(PushOutcome {
        applied_seq: Some(record.seq),
        new_version: Some(new_version),
        result,
    })
}
