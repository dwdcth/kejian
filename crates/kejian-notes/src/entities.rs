//! notes 域 SeaORM 实体与 DDL。
//!
//! 四表实体定义在 [`kejian_core::entities`]（Wave 1 Subagent 1 按 SPEC §4.6
//! 落地，表名/列名即迁移契约），本模块将其再导出为
//! `kejian_notes::entities::{notes, note_revisions, note_links, note_entity_refs}`
//! 供本 crate 与上层使用——**单一实体定义，零漂移**。
//!
//! [`SCHEMA_SQL`] 是四表的 SQLite DDL 摘要（与实体列一一对应；M1 迁移
//! `M0003+` 与集成测试建表的共同参考；PostgreSQL 迁移由 `kejian-core` 生成
//! 等价形态）。

pub use kejian_core::entities::{note_entity_refs, note_links, note_revisions, notes};

/// 四表 SQLite DDL（`sea-orm(sqlx-sqlite)` 的 uuid/chrono/json 均映射 TEXT）。
///
/// - `notes.author_id` 非空（笔记必有作者）；
/// - `notes.tags` JSON 数组（`Vec<String>`）；
/// - `note_entity_refs.anchor_id` **组织内唯一**（D13 幂等关联键，软删行
///   也占位防撞）；
/// - 全部软删过滤（`deleted_at IS NULL`）由 `service` 层查询强制。
pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS notes (
  id TEXT PRIMARY KEY NOT NULL,
  organization_id TEXT NOT NULL,
  author_id TEXT NOT NULL,
  visibility TEXT NOT NULL DEFAULT 'org',
  title TEXT NOT NULL DEFAULT '',
  slug TEXT,
  format TEXT NOT NULL DEFAULT 'markdown',
  body TEXT NOT NULL DEFAULT '',
  body_plain TEXT NOT NULL DEFAULT '',
  project_id TEXT,
  task_id TEXT,
  time_entry_id TEXT,
  parent_note_id TEXT,
  pinned INTEGER NOT NULL DEFAULT 0,
  archived INTEGER NOT NULL DEFAULT 0,
  tags TEXT NOT NULL DEFAULT '[]',
  auto_extract_tasks INTEGER NOT NULL DEFAULT 1,
  created_at TEXT,
  updated_at TEXT,
  sync_seq INTEGER NOT NULL DEFAULT 0,
  sync_version INTEGER NOT NULL DEFAULT 1,
  deleted_at TEXT,
  last_modified_by TEXT,
  last_device_id TEXT
);
CREATE INDEX IF NOT EXISTS ix_notes_org ON notes (organization_id);
CREATE INDEX IF NOT EXISTS ix_notes_org_deleted ON notes (organization_id, deleted_at);

CREATE TABLE IF NOT EXISTS note_revisions (
  id TEXT PRIMARY KEY NOT NULL,
  note_id TEXT NOT NULL,
  organization_id TEXT NOT NULL,
  author_id TEXT NOT NULL,
  body TEXT NOT NULL DEFAULT '',
  summary TEXT,
  created_at TEXT,
  updated_at TEXT,
  sync_seq INTEGER NOT NULL DEFAULT 0,
  sync_version INTEGER NOT NULL DEFAULT 1,
  deleted_at TEXT,
  last_modified_by TEXT,
  last_device_id TEXT
);
CREATE INDEX IF NOT EXISTS ix_note_revisions_note ON note_revisions (note_id, created_at);

CREATE TABLE IF NOT EXISTS note_links (
  id TEXT PRIMARY KEY NOT NULL,
  organization_id TEXT NOT NULL,
  source_note_id TEXT NOT NULL,
  target_note_id TEXT,
  target_title TEXT,
  created_at TEXT,
  updated_at TEXT,
  sync_seq INTEGER NOT NULL DEFAULT 0,
  sync_version INTEGER NOT NULL DEFAULT 1,
  deleted_at TEXT,
  last_modified_by TEXT,
  last_device_id TEXT
);
CREATE INDEX IF NOT EXISTS ix_note_links_source ON note_links (source_note_id);
CREATE INDEX IF NOT EXISTS ix_note_links_target ON note_links (target_note_id);

CREATE TABLE IF NOT EXISTS note_entity_refs (
  id TEXT PRIMARY KEY NOT NULL,
  organization_id TEXT NOT NULL,
  note_id TEXT NOT NULL,
  anchor_id TEXT NOT NULL,
  entity_type TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  line_hash TEXT,
  created_at TEXT,
  updated_at TEXT,
  deleted_at TEXT,
  sync_seq INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS ux_note_entity_refs_org_anchor
  ON note_entity_refs (organization_id, anchor_id);
CREATE INDEX IF NOT EXISTS ix_note_entity_refs_note ON note_entity_refs (note_id, deleted_at);
"#;

/// 复合性能索引与 SQLite FTS5 `trigram` 虚拟表/触发器（独立语句执行，避免按 `;` 切分破坏触发器体）。
pub const PERF_AND_FTS5_STATEMENTS: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS notes_org_active_sort_index ON notes (organization_id, deleted_at, archived, pinned DESC, updated_at DESC)",
    "CREATE INDEX IF NOT EXISTS note_links_org_target_title_index ON note_links (organization_id, target_title)",
    "CREATE INDEX IF NOT EXISTS note_entity_refs_org_type_deleted_index ON note_entity_refs (organization_id, entity_type, deleted_at)",
    "CREATE INDEX IF NOT EXISTS note_revisions_org_note_created_index ON note_revisions (organization_id, note_id, deleted_at, created_at DESC)",
    "CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(title, body_plain, content='notes', content_rowid='rowid', tokenize='trigram')",
    "CREATE TRIGGER IF NOT EXISTS notes_fts_ai AFTER INSERT ON notes BEGIN INSERT INTO notes_fts(rowid, title, body_plain) VALUES (new.rowid, new.title, new.body_plain); END",
    "CREATE TRIGGER IF NOT EXISTS notes_fts_ad AFTER DELETE ON notes BEGIN INSERT INTO notes_fts(notes_fts, rowid, title, body_plain) VALUES ('delete', old.rowid, old.title, old.body_plain); END",
    "CREATE TRIGGER IF NOT EXISTS notes_fts_au AFTER UPDATE OF title, body_plain ON notes BEGIN INSERT INTO notes_fts(notes_fts, rowid, title, body_plain) VALUES ('delete', old.rowid, old.title, old.body_plain); INSERT INTO notes_fts(rowid, title, body_plain) VALUES (new.rowid, new.title, new.body_plain); END",
];

#[cfg(test)]
mod tests {
    #[test]
    fn schema_sql_is_nonempty_and_names_four_tables() {
        for t in ["notes", "note_revisions", "note_links", "note_entity_refs"] {
            assert!(super::SCHEMA_SQL.contains(&format!("CREATE TABLE IF NOT EXISTS {t} (")));
        }
        assert!(super::SCHEMA_SQL.contains("UNIQUE INDEX"));
    }
}
