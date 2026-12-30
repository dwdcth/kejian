//! 同步子系统的四张自有表实体（SPEC §4.7 / §4.8）。
//!
//! 表名与列名是跨 crate 契约（`kejian-core::migration` 的 Subagent 1 侧需按
//! 本文件对齐；冲突时以本定义为准）：
//!
//! - `change_log`：服务端与本地共用的变更日志（`seq` 为服务端单调序号）。
//! - `sync_state`：每组织的推/拉游标与最近同步状态。
//! - `sync_conflicts`：3-way 冲突三方快照 + 冲突字段清单 + 裁决状态。
//! - `sync_base_snapshots`：最近一次与服务端达成一致的实体快照
//!   （3-way 合并的 base 之一；`change_log` 按 `version` 索引历史 base）。
//!
//! 业务实体表（notes/tasks/…）**不在**本模块——它们由 `kejian-core::entities`
//! 提供，本 crate 经 [`crate::engine::EntityApplier`] 回调写入，避免与
//! 并行开发业务实体的子任务产生编译耦合。
//!
//! ## SQLite DDL
//! [`SQLITE_DDL`] 提供建表 + 索引语句（幂等），[`ensure_sqlite_schema`]
//! 在内存库 / 桌面单机库上直接执行，集成测试也用它铺底。

use chrono::Utc;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, Set, Statement, Unchanged,
};
use serde_json::Value;
use kejian_core::{Id, KejianResult};

// ---------------------------------------------------------------- change_log

/// 变更日志（服务端与本地同构）：一行 = 一条已确认变更。
// —— 实体单一真相源（合并项：与本 crate 并行实现的 kejian-core 实体已
// 对齐为同一语义：change_log.payload_json 非空、sync_state 以
// organization_id 为主键、sync_base_snapshots 复合主键 + payload_json/
// sync_version/captured_at）——直接再导出，零重复定义、零 schema 漂移。
pub use kejian_core::entities::{change_log, sync_base_snapshots, sync_conflicts, sync_state};

pub const SQLITE_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS change_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    organization_id TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    op TEXT NOT NULL,
    version INTEGER NOT NULL,
    changed_at TEXT NOT NULL,
    device_id TEXT NOT NULL,
    actor_user_id TEXT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_change_log_org_seq ON change_log (organization_id, seq);
CREATE INDEX IF NOT EXISTS idx_change_log_org_entity ON change_log (organization_id, entity_type, entity_id, version);

CREATE TABLE IF NOT EXISTS sync_state (
    organization_id TEXT NOT NULL PRIMARY KEY,
    remote_url TEXT NULL,
    last_pulled_seq INTEGER NOT NULL DEFAULT 0,
    last_pushed_seq INTEGER NOT NULL DEFAULT 0,
    device_id TEXT NOT NULL,
    last_sync_at TEXT NULL,
    last_error TEXT NULL
);

CREATE TABLE IF NOT EXISTS sync_conflicts (
    id TEXT NOT NULL PRIMARY KEY,
    organization_id TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    base_json TEXT NULL,
    local_json TEXT NOT NULL,
    remote_json TEXT NOT NULL,
    conflict_fields_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open',
    resolved_by TEXT NULL,
    resolved_at TEXT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sync_conflicts_lookup ON sync_conflicts (organization_id, entity_type, entity_id, status);

CREATE TABLE IF NOT EXISTS sync_base_snapshots (
    organization_id TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    sync_version INTEGER NOT NULL DEFAULT 0,
    captured_at TEXT NOT NULL,
    PRIMARY KEY (organization_id, entity_id)
);
"#;

/// 在给定连接上执行 [`SQLITE_DDL`]（幂等；桌面单机库与测试铺底用）。
pub async fn ensure_sqlite_schema(db: &DatabaseConnection) -> KejianResult<()> {
    for stmt in SQLITE_DDL.split(';') {
        let stmt = stmt.trim();
        if stmt.is_empty() {
            continue;
        }
        db.execute(Statement::from_string(DbBackend::Sqlite, stmt.to_owned()))
            .await?;
    }
    Ok(())
}

// ----------------------------------------------------------- 快照读写助手

/// 读取某实体的 base 快照（组织 + 实体 id 复合主键）。
pub async fn load_snapshot<C>(db: &C, org: Id, entity_id: Id) -> KejianResult<Option<sync_base_snapshots::Model>>
where
    C: ConnectionTrait,
{
    Ok(sync_base_snapshots::Entity::find_by_id((org, entity_id))
        .one(db)
        .await?)
}

/// 写入（插入或覆盖）某实体的 base 快照。
pub async fn upsert_snapshot<C>(
    db: &C,
    org: Id,
    entity_type: &str,
    entity_id: Id,
    payload: &Value,
    sync_version: i64,
) -> KejianResult<()>
where
    C: ConnectionTrait,
{
    match load_snapshot(db, org, entity_id).await? {
        Some(m) => {
            let am = sync_base_snapshots::ActiveModel {
                organization_id: Unchanged(m.organization_id),
                entity_id: Unchanged(m.entity_id),
                entity_type: Set(m.entity_type),
                payload_json: Set(payload.clone()),
                sync_version: Set(sync_version),
                captured_at: Set(Utc::now()),
            };
            sync_base_snapshots::Entity::update(am).exec(db).await?;
        }
        None => {
            let am = sync_base_snapshots::ActiveModel {
                organization_id: Set(org),
                entity_id: Set(entity_id),
                entity_type: Set(entity_type.to_owned()),
                payload_json: Set(payload.clone()),
                sync_version: Set(sync_version),
                captured_at: Set(Utc::now()),
            };
            sync_base_snapshots::Entity::insert(am).exec(db).await?;
        }
    }
    Ok(())
}
