//! `NotesService`：notes/note_revisions/note_links/note_entity_refs 四表的
//! 读写服务（CRUD、修订与恢复、链接刷新、拼音+关键词搜索、D13 同步编排）。
//!
//! 约定：
//! - **软删过滤**：一切读写走 `deleted_at IS NULL`（恢复走 `restore_note`）；
//! - **D13**：`save_body` 在一个事务里完成「旧文存档 revision → 指令同步
//!   （纯逻辑 `directives::sync_note_directives`）→ refs upsert/软删 →
//!   正文与 body_plain 更新 → note_links 重建」；tasks/time_entries 的
//!   创建/更新经 [`directives::EntitySink`] 由调用方（backend/server 层，
//!   持有 kejian-core 实体仓库）注入，其自身连接的事务边界由实现方负责；
//! - 时间戳按实体契约存 `NaiveDateTime`（UTC 约定）。

use chrono::{NaiveDateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
};
use kejian_core::contracts::{AnchorId, Id};
use kejian_core::enums::{NoteFormat, NoteVisibility};
use kejian_core::error::{KejianError, KejianResult};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::directives::{self, DirectiveRefRow, EntitySink, SyncOutcome, Syntax};
use crate::engine::{self, DocDiff};
use crate::entities::{note_entity_refs, note_links, note_revisions, notes};

fn now_naive() -> NaiveDateTime {
    Utc::now().naive_utc()
}

/// 新建笔记入参。
pub struct NewNote {
    pub organization_id: Id,
    pub author_id: Id,
    pub visibility: NoteVisibility,
    pub title: String,
    pub format: NoteFormat,
    pub body: String,
    pub project_id: Option<Id>,
    pub task_id: Option<Id>,
    pub time_entry_id: Option<Id>,
    pub parent_note_id: Option<Id>,
    pub tags: Vec<String>,
    pub auto_extract_tasks: bool,
    pub device_id: Option<String>,
}

/// 搜索命中。
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub id: Id,
    pub title: String,
    /// 命中上下文摘要（或开头 80 字符）。
    pub snippet: String,
    /// 命中来自拼音匹配（关键词未直接命中时）。
    pub pinyin: bool,
}

/// 轻量笔记头行（不含 `body` / `body_plain`，供大库目录树与列表秒级加载）。
#[derive(Debug, Clone, FromQueryResult)]
pub struct NoteHeaderRow {
    pub id: Id,
    pub title: String,
    pub visibility: String,
    pub project_id: Option<Id>,
    pub task_id: Option<Id>,
    pub parent_note_id: Option<Id>,
    pub format: String,
    pub pinned: bool,
    pub archived: bool,
    pub auto_extract_tasks: bool,
    pub tags: serde_json::Value,
    pub updated_at: Option<NaiveDateTime>,
}

impl NoteHeaderRow {
    pub fn format_enum(&self) -> NoteFormat {
        match self.format.as_str() {
            "docxml" => NoteFormat::Docxml,
            "folder" => NoteFormat::Folder,
            _ => NoteFormat::Markdown,
        }
    }
}

pub struct NotesService {
    db: DatabaseConnection,
}

const PINYIN_BODY_SCAN_CAP: u64 = 500;

fn format_fts5_phrase(raw: &str) -> String {
    let escaped = raw.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('%');
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

fn can_be_pinyin(q_lower: &str) -> bool {
    q_lower.bytes().any(|b| b.is_ascii_lowercase())
        && q_lower
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn split_search_query(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut text_terms: Vec<String> = Vec::new();
    let mut seen_lower: HashSet<String> = HashSet::new();
    for t in fdl_core::search::terms(raw) {
        let low = t.to_lowercase();
        if seen_lower.insert(low) {
            text_terms.push(t.to_string());
        }
    }
    let mut tag_terms: Vec<String> = Vec::new();
    let mut seen_tags: HashSet<String> = HashSet::new();
    for tok in raw.split_whitespace() {
        if let Some(tg) = fdl_core::search::tag_term(tok) {
            let low = tg.to_lowercase();
            if seen_tags.insert(low) {
                tag_terms.push(tg.to_string());
            }
        }
    }
    (text_terms, tag_terms)
}

fn parse_tags_json(val: &serde_json::Value) -> Vec<String> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn tags_match_all(tags: &[String], tag_terms: &[String]) -> bool {
    tag_terms.is_empty() || tag_terms.iter().all(|t| fdl_core::search::has_tag(tags, t))
}

#[derive(Debug, FromQueryResult)]
struct NoteIdTagsRow {
    id: Id,
    tags: serde_json::Value,
}

#[derive(Debug, FromQueryResult)]
struct SearchCandidateRow {
    id: Id,
    title: String,
    body_plain: String,
    tags: serde_json::Value,
}

#[derive(Debug, FromQueryResult)]
struct NoteMentionRow {
    id: Id,
    title: String,
    body_plain: String,
}

impl NotesService {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// 底层连接（上层包装事务 / RBAC 中间件用）。
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    // ------------------------------------------------------------------ 查询

    /// 按 org + id 取活跃（未软删）笔记。
    pub async fn get_note(&self, org: Id, id: Id) -> KejianResult<notes::Model> {
        Self::find_active_note(&self.db, org, id).await
    }

    /// org 内笔记列表（`visibility='org'` 或本人 `private`；默认排除已归档）。
    pub async fn list_notes(
        &self,
        org: Id,
        viewer: Id,
        include_archived: bool,
    ) -> KejianResult<Vec<notes::Model>> {
        let mut q = notes::Entity::find()
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                Condition::all()
                    .add(notes::Column::Visibility.eq("private"))
                    .add(notes::Column::AuthorId.eq(viewer)),
            ))
            .order_by_desc(notes::Column::Pinned)
            .order_by_desc(notes::Column::UpdatedAt);
        if !include_archived {
            q = q.filter(notes::Column::Archived.eq(false));
        }
        Ok(q.all(&self.db).await?)
    }

    /// 轻量投影列表（仅取 12 个元数据列，跳过 `body` / `body_plain` 大字段）。
    pub async fn list_note_headers(
        &self,
        org: Id,
        viewer: Id,
        include_archived: bool,
    ) -> KejianResult<Vec<NoteHeaderRow>> {
        let mut q = notes::Entity::find()
            .select_only()
            .column(notes::Column::Id)
            .column(notes::Column::Title)
            .column(notes::Column::Visibility)
            .column(notes::Column::ProjectId)
            .column(notes::Column::TaskId)
            .column(notes::Column::ParentNoteId)
            .column(notes::Column::Format)
            .column(notes::Column::Pinned)
            .column(notes::Column::Archived)
            .column(notes::Column::AutoExtractTasks)
            .column(notes::Column::Tags)
            .column(notes::Column::UpdatedAt)
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                Condition::all()
                    .add(notes::Column::Visibility.eq("private"))
                    .add(notes::Column::AuthorId.eq(viewer)),
            ))
            .order_by_desc(notes::Column::Pinned)
            .order_by_desc(notes::Column::UpdatedAt);
        if !include_archived {
            q = q.filter(notes::Column::Archived.eq(false));
        }
        Ok(q.into_model::<NoteHeaderRow>().all(&self.db).await?)
    }

    /// 在数据库端按标题/纯文本检索匹配笔记 ID（供前端异步全文搜索；
    /// 支持多词空格 AND、`#tag`/`tag:` 过滤、SQLite FTS5 `trigram` + 转义 `LIKE` 混合加速与 `bm25`/时间排序）。
    pub async fn search_note_ids_by_body(
        &self,
        org: Id,
        viewer: Id,
        query: &str,
        limit: u64,
    ) -> KejianResult<Vec<Id>> {
        let (text_terms, tag_terms) = split_search_query(query);
        if (text_terms.is_empty() && tag_terms.is_empty()) || limit == 0 {
            return Ok(Vec::new());
        }
        if text_terms.is_empty() {
            let rows: Vec<(Id, serde_json::Value)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Tags)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .filter(notes::Column::Archived.eq(false))
                .filter(notes::Column::Format.ne("folder"))
                .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                    Condition::all()
                        .add(notes::Column::Visibility.eq("private"))
                        .add(notes::Column::AuthorId.eq(viewer)),
                ))
                .order_by_desc(notes::Column::Pinned)
                .order_by_desc(notes::Column::UpdatedAt)
                .into_tuple()
                .all(&self.db)
                .await?;
            let mut ids = Vec::new();
            for (id, raw_tags) in rows {
                let tags = parse_tags_json(&raw_tags);
                if tags_match_all(&tags, &tag_terms) {
                    ids.push(id);
                    if ids.len() >= limit as usize {
                        break;
                    }
                }
            }
            return Ok(ids);
        }

        let sql_limit = if tag_terms.is_empty() {
            limit
        } else {
            limit.saturating_mul(8).clamp(200, 2000)
        };
        let rows = self
            .query_id_tags_by_terms(org, viewer, &text_terms, sql_limit)
            .await?;
        if tag_terms.is_empty() {
            return Ok(rows
                .into_iter()
                .take(limit as usize)
                .map(|r| r.id)
                .collect());
        }
        let mut ids = Vec::new();
        for row in rows {
            let tags = parse_tags_json(&row.tags);
            if tags_match_all(&tags, &tag_terms) {
                ids.push(row.id);
                if ids.len() >= limit as usize {
                    break;
                }
            }
        }
        Ok(ids)
    }

    async fn query_id_tags_by_terms(
        &self,
        org: Id,
        viewer: Id,
        terms: &[String],
        limit: u64,
    ) -> KejianResult<Vec<NoteIdTagsRow>> {
        let cap = limit.min(i64::MAX as u64) as i64;
        if self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
            let (fts_terms, like_terms): (Vec<&String>, Vec<&String>) =
                terms.iter().partition(|t| t.chars().count() >= 3);
            if !fts_terms.is_empty() {
                let fts_match = fts_terms
                    .iter()
                    .map(|t| format_fts5_phrase(t))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let mut sql = String::from(
                    "SELECT n.id AS id, n.tags AS tags FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid WHERE notes_fts MATCH ? AND n.organization_id = ? AND n.deleted_at IS NULL AND n.archived = 0 AND n.format != 'folder' AND (n.visibility = 'org' OR (n.visibility = 'private' AND n.author_id = ?))",
                );
                let mut values: Vec<sea_orm::Value> =
                    vec![fts_match.into(), org.into(), viewer.into()];
                for lt in &like_terms {
                    sql.push_str(r" AND (n.title LIKE ? ESCAPE '\' OR n.body_plain LIKE ? ESCAPE '\')");
                    let pat = escape_like_pattern(lt);
                    values.push(pat.clone().into());
                    values.push(pat.into());
                }
                sql.push_str(" ORDER BY bm25(notes_fts, 4.0, 1.0), n.pinned DESC, n.updated_at DESC LIMIT ?");
                values.push(cap.into());
                if let Ok(rows) = NoteIdTagsRow::find_by_statement(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Sqlite,
                    sql,
                    values,
                ))
                .all(&self.db)
                .await
                {
                    return Ok(rows);
                }
            }
            let mut sql = String::from(
                "SELECT n.id AS id, n.tags AS tags FROM notes n WHERE n.organization_id = ? AND n.deleted_at IS NULL AND n.archived = 0 AND n.format != 'folder' AND (n.visibility = 'org' OR (n.visibility = 'private' AND n.author_id = ?))",
            );
            let mut values: Vec<sea_orm::Value> = vec![org.into(), viewer.into()];
            for t in terms {
                sql.push_str(r" AND (n.title LIKE ? ESCAPE '\' OR n.body_plain LIKE ? ESCAPE '\')");
                let pat = escape_like_pattern(t);
                values.push(pat.clone().into());
                values.push(pat.into());
            }
            sql.push_str(" ORDER BY n.pinned DESC, n.updated_at DESC LIMIT ?");
            values.push(cap.into());
            return Ok(NoteIdTagsRow::find_by_statement(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Sqlite,
                sql,
                values,
            ))
            .all(&self.db)
            .await?);
        }

        let mut all_cond = Condition::all();
        for t in terms {
            all_cond = all_cond.add(
                Condition::any()
                    .add(notes::Column::Title.contains(t.as_str()))
                    .add(notes::Column::BodyPlain.contains(t.as_str())),
            );
        }
        let raw: Vec<(Id, serde_json::Value)> = notes::Entity::find()
            .select_only()
            .column(notes::Column::Id)
            .column(notes::Column::Tags)
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .filter(notes::Column::Archived.eq(false))
            .filter(notes::Column::Format.ne("folder"))
            .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                Condition::all()
                    .add(notes::Column::Visibility.eq("private"))
                    .add(notes::Column::AuthorId.eq(viewer)),
            ))
            .filter(all_cond)
            .order_by_desc(notes::Column::Pinned)
            .order_by_desc(notes::Column::UpdatedAt)
            .limit(limit)
            .into_tuple()
            .all(&self.db)
            .await?;
        Ok(raw
            .into_iter()
            .map(|(id, tags)| NoteIdTagsRow { id, tags })
            .collect())
    }

    async fn query_search_candidates(
        &self,
        org: Id,
        viewer: Id,
        terms: &[String],
        limit: u64,
    ) -> KejianResult<Vec<SearchCandidateRow>> {
        let cap = limit.min(i64::MAX as u64) as i64;
        if self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
            let (fts_terms, like_terms): (Vec<&String>, Vec<&String>) =
                terms.iter().partition(|t| t.chars().count() >= 3);
            if !fts_terms.is_empty() {
                let fts_match = fts_terms
                    .iter()
                    .map(|t| format_fts5_phrase(t))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let mut sql = String::from(
                    "SELECT n.id AS id, n.title AS title, n.body_plain AS body_plain, n.tags AS tags FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid WHERE notes_fts MATCH ? AND n.organization_id = ? AND n.deleted_at IS NULL AND n.archived = 0 AND (n.visibility = 'org' OR (n.visibility = 'private' AND n.author_id = ?))",
                );
                let mut values: Vec<sea_orm::Value> =
                    vec![fts_match.into(), org.into(), viewer.into()];
                for lt in &like_terms {
                    sql.push_str(r" AND (n.title LIKE ? ESCAPE '\' OR n.body_plain LIKE ? ESCAPE '\')");
                    let pat = escape_like_pattern(lt);
                    values.push(pat.clone().into());
                    values.push(pat.into());
                }
                sql.push_str(" ORDER BY bm25(notes_fts, 4.0, 1.0), n.pinned DESC, n.updated_at DESC LIMIT ?");
                values.push(cap.into());
                if let Ok(rows) = SearchCandidateRow::find_by_statement(
                    Statement::from_sql_and_values(sea_orm::DatabaseBackend::Sqlite, sql, values),
                )
                .all(&self.db)
                .await
                {
                    return Ok(rows);
                }
            }
            let mut sql = String::from(
                "SELECT n.id AS id, n.title AS title, n.body_plain AS body_plain, n.tags AS tags FROM notes n WHERE n.organization_id = ? AND n.deleted_at IS NULL AND n.archived = 0 AND (n.visibility = 'org' OR (n.visibility = 'private' AND n.author_id = ?))",
            );
            let mut values: Vec<sea_orm::Value> = vec![org.into(), viewer.into()];
            for t in terms {
                sql.push_str(r" AND (n.title LIKE ? ESCAPE '\' OR n.body_plain LIKE ? ESCAPE '\')");
                let pat = escape_like_pattern(t);
                values.push(pat.clone().into());
                values.push(pat.into());
            }
            sql.push_str(" ORDER BY n.pinned DESC, n.updated_at DESC LIMIT ?");
            values.push(cap.into());
            return Ok(SearchCandidateRow::find_by_statement(
                Statement::from_sql_and_values(sea_orm::DatabaseBackend::Sqlite, sql, values),
            )
            .all(&self.db)
            .await?);
        }

        let mut all_cond = Condition::all();
        for t in terms {
            all_cond = all_cond.add(
                Condition::any()
                    .add(notes::Column::Title.contains(t.as_str()))
                    .add(notes::Column::BodyPlain.contains(t.as_str())),
            );
        }
        let raw: Vec<(Id, String, String, serde_json::Value)> = notes::Entity::find()
            .select_only()
            .column(notes::Column::Id)
            .column(notes::Column::Title)
            .column(notes::Column::BodyPlain)
            .column(notes::Column::Tags)
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .filter(notes::Column::Archived.eq(false))
            .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                Condition::all()
                    .add(notes::Column::Visibility.eq("private"))
                    .add(notes::Column::AuthorId.eq(viewer)),
            ))
            .filter(all_cond)
            .order_by_desc(notes::Column::Pinned)
            .order_by_desc(notes::Column::UpdatedAt)
            .limit(limit)
            .into_tuple()
            .all(&self.db)
            .await?;
        Ok(raw
            .into_iter()
            .map(|(id, title, body_plain, tags)| SearchCandidateRow {
                id,
                title,
                body_plain,
                tags,
            })
            .collect())
    }

    async fn fetch_body_plains(&self, org: Id, ids: &[Id]) -> KejianResult<HashMap<Id, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(Id, String)> = notes::Entity::find()
            .select_only()
            .column(notes::Column::Id)
            .column(notes::Column::BodyPlain)
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .filter(notes::Column::Id.is_in(ids.iter().copied()))
            .into_tuple()
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().collect())
    }

    /// 在数据库端查询单篇笔记的反向链接与未链接提及（避免前端主线程扫描万篇全文）。
    pub async fn note_backlinks_and_mentions(
        &self,
        org: Id,
        viewer: Id,
        note_id: Id,
        note_title: &str,
        mention_limit: u64,
    ) -> KejianResult<(Vec<(Id, String, String)>, Vec<(Id, String, String)>)> {
        let title = note_title.trim();
        let terms = if title.is_empty() {
            Vec::new()
        } else {
            vec![title.to_lowercase()]
        };

        let mut link_cond = Condition::any().add(note_links::Column::TargetNoteId.eq(note_id));
        if !title.is_empty() {
            link_cond = link_cond.add(note_links::Column::TargetTitle.eq(title));
        }
        let link_source_ids: Vec<Id> = note_links::Entity::find()
            .select_only()
            .column(note_links::Column::SourceNoteId)
            .filter(note_links::Column::OrganizationId.eq(org))
            .filter(note_links::Column::DeletedAt.is_null())
            .filter(link_cond)
            .limit(100)
            .into_tuple()
            .all(&self.db)
            .await?;

        let mut bl_ids = Vec::new();
        let mut bl_set = HashSet::new();
        for sid in link_source_ids {
            if sid != note_id && bl_set.insert(sid) {
                bl_ids.push(sid);
            }
        }

        let mut backlinks = Vec::new();
        if !bl_ids.is_empty() {
            let rows: Vec<(Id, String, String)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Title)
                .column(notes::Column::BodyPlain)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .filter(notes::Column::Archived.eq(false))
                .filter(notes::Column::Format.ne("folder"))
                .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                    Condition::all()
                        .add(notes::Column::Visibility.eq("private"))
                        .add(notes::Column::AuthorId.eq(viewer)),
                ))
                .filter(notes::Column::Id.is_in(bl_ids))
                .into_tuple()
                .all(&self.db)
                .await?;
            for (id, t, plain) in rows {
                backlinks.push((id, t, snippet_of(&plain, &terms)));
            }
        }

        let mut mentions = Vec::new();
        if title.chars().count() >= 2 && mention_limit > 0 {
            let fetch_limit = mention_limit.saturating_add(10);
            let fts_rows = if self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite
                && title.chars().count() >= 3
            {
                let fts_match = format!("body_plain : {}", format_fts5_phrase(title));
                let sql = "SELECT n.id AS id, n.title AS title, n.body_plain AS body_plain FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid WHERE notes_fts MATCH ? AND n.organization_id = ? AND n.deleted_at IS NULL AND n.archived = 0 AND n.format != 'folder' AND n.id != ? AND (n.visibility = 'org' OR (n.visibility = 'private' AND n.author_id = ?)) LIMIT ?";
                NoteMentionRow::find_by_statement(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Sqlite,
                    sql,
                    vec![
                        fts_match.into(),
                        org.into(),
                        note_id.into(),
                        viewer.into(),
                        (fetch_limit.min(i64::MAX as u64) as i64).into(),
                    ],
                ))
                .all(&self.db)
                .await
                .ok()
                .map(|rows| {
                    rows.into_iter()
                        .map(|r| (r.id, r.title, r.body_plain))
                        .collect::<Vec<_>>()
                })
            } else {
                None
            };
            let rows: Vec<(Id, String, String)> = match fts_rows {
                Some(r) => r,
                None if self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite => {
                    let sql = r"SELECT n.id AS id, n.title AS title, n.body_plain AS body_plain FROM notes n WHERE n.organization_id = ? AND n.deleted_at IS NULL AND n.archived = 0 AND n.format != 'folder' AND n.id != ? AND (n.visibility = 'org' OR (n.visibility = 'private' AND n.author_id = ?)) AND n.body_plain LIKE ? ESCAPE '\' LIMIT ?";
                    NoteMentionRow::find_by_statement(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        sql,
                        vec![
                            org.into(),
                            note_id.into(),
                            viewer.into(),
                            escape_like_pattern(title).into(),
                            (fetch_limit.min(i64::MAX as u64) as i64).into(),
                        ],
                    ))
                    .all(&self.db)
                    .await?
                    .into_iter()
                    .map(|r| (r.id, r.title, r.body_plain))
                    .collect()
                }
                None => notes::Entity::find()
                    .select_only()
                    .column(notes::Column::Id)
                    .column(notes::Column::Title)
                    .column(notes::Column::BodyPlain)
                    .filter(notes::Column::OrganizationId.eq(org))
                    .filter(notes::Column::DeletedAt.is_null())
                    .filter(notes::Column::Archived.eq(false))
                    .filter(notes::Column::Format.ne("folder"))
                    .filter(notes::Column::Id.ne(note_id))
                    .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                        Condition::all()
                            .add(notes::Column::Visibility.eq("private"))
                            .add(notes::Column::AuthorId.eq(viewer)),
                    ))
                    .filter(notes::Column::BodyPlain.contains(title))
                    .limit(fetch_limit)
                    .into_tuple()
                    .all(&self.db)
                    .await?,
            };
            for (id, t, plain) in rows {
                if bl_set.contains(&id) {
                    continue;
                }
                mentions.push((id, t, snippet_of(&plain, &terms)));
                if mentions.len() >= mention_limit as usize {
                    break;
                }
            }
        }

        Ok((backlinks, mentions))
    }

    async fn find_active_note<C: ConnectionTrait>(db: &C, org: Id, id: Id) -> KejianResult<notes::Model> {
        notes::Entity::find_by_id(id)
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .ok_or_else(|| KejianError::NotFound(format!("note {id} 不存在或已删除")))
    }

    // ------------------------------------------------------------------ 写入

    pub async fn create_note(&self, input: NewNote) -> KejianResult<notes::Model> {
        let tx = self.db.begin().await?;
        let now = Some(now_naive());
        let id = Uuid::new_v4();
        let m = notes::ActiveModel {
            id: Set(id),
            organization_id: Set(input.organization_id),
            author_id: Set(input.author_id),
            visibility: Set(input.visibility.as_str().to_string()),
            title: Set(input.title.clone()),
            slug: Set(Some(crate::fs_sync::slugify(&input.title))),
            format: Set(input.format.as_str().to_string()),
            body: Set(input.body.clone()),
            body_plain: Set(engine::plain_text(&input.body, &input.title)),
            project_id: Set(input.project_id),
            task_id: Set(input.task_id),
            time_entry_id: Set(input.time_entry_id),
            parent_note_id: Set(input.parent_note_id),
            pinned: Set(false),
            archived: Set(false),
            tags: Set(serde_json::json!(input.tags)),
            auto_extract_tasks: Set(input.auto_extract_tasks),
            created_at: Set(now),
            updated_at: Set(now),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(None),
            last_device_id: Set(input.device_id),
        }
        .insert(&tx)
        .await?;
        Self::insert_revision(&tx, &m, input.author_id, m.body.clone(), "初始版本").await?;
        Self::refresh_note_links_tx(&tx, m.organization_id, m.id).await?;
        tx.commit().await?;
        Ok(m)
    }

    /// 保存正文（修订存档 + D13 指令同步 + 链接刷新，单事务覆盖自有四表）。
    ///
    /// `sink`：tasks/time_entries 实体回调（backend 注入）。返回更新后的
    /// 笔记与 D13 结果（`auto_extract_tasks=false` 时 outcome 全零、
    /// `new_body` 原样）。
    #[allow(clippy::too_many_arguments)]
    pub async fn save_body(
        &self,
        org: Id,
        note_id: Id,
        new_body: &str,
        summary: &str,
        author: Id,
        device: Option<&str>,
        syntax: &Syntax<'_>,
        sink: &mut dyn EntitySink,
    ) -> KejianResult<(notes::Model, SyncOutcome)> {
        let tx = self.db.begin().await?;
        let r = Self::save_body_tx(&tx, org, note_id, new_body, summary, author, device, syntax, sink).await?;
        tx.commit().await?;
        Ok(r)
    }

    /// `save_body` 的事务内版本（上层需要把 sink 的实体写入并入同一事务时，
    /// 自行 `begin` 后调用并传入 `&tx`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn save_body_tx<C: ConnectionTrait>(
        db: &C,
        org: Id,
        note_id: Id,
        new_body: &str,
        summary: &str,
        author: Id,
        device: Option<&str>,
        syntax: &Syntax<'_>,
        sink: &mut dyn EntitySink,
    ) -> KejianResult<(notes::Model, SyncOutcome)> {
        if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
            db.execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT 1 FROM notes WHERE id = $1 AND organization_id = $2 FOR UPDATE",
                vec![note_id.into(), org.into()],
            ))
            .await?;
        }
        let note = Self::find_active_note(db, org, note_id).await?;
        if note.body != new_body {
            let latest = note_revisions::Entity::find()
                .filter(note_revisions::Column::OrganizationId.eq(org))
                .filter(note_revisions::Column::NoteId.eq(note.id))
                .filter(note_revisions::Column::DeletedAt.is_null())
                .order_by_desc(note_revisions::Column::CreatedAt)
                .order_by_desc(note_revisions::Column::Id)
                .one(db)
                .await?;
            let should_insert = match latest {
                Some(ref rev)
                    if summary == "自动保存"
                        && rev.summary.as_deref() == Some("自动保存")
                        && rev.created_at.is_some_and(|c| {
                            let elapsed = now_naive().signed_duration_since(c).num_seconds();
                            (0..60).contains(&elapsed)
                        }) =>
                {
                    false
                }
                _ => true,
            };
            if should_insert {
                Self::insert_revision(db, &note, author, note.body.clone(), summary).await?;
            }
        }

        let input_is_xml = engine::looks_like_docxml(new_body);
        let (normalized_body, is_docxml) = if input_is_xml {
            let _ = engine::parse_docxml(new_body)?;
            (new_body.to_string(), true)
        } else if note.format_enum() == NoteFormat::Docxml {
            (engine::markdown_to_docxml(new_body, &note.title), true)
        } else {
            (new_body.to_string(), false)
        };

        let outcome = if note.auto_extract_tasks {
            let maybe_has_directives = directives::note_has_directives(&normalized_body, is_docxml, syntax);
            let has_active_ref = if maybe_has_directives {
                true
            } else {
                note_entity_refs::Entity::find()
                    .select_only()
                    .column(note_entity_refs::Column::Id)
                    .filter(note_entity_refs::Column::NoteId.eq(note_id))
                    .filter(note_entity_refs::Column::OrganizationId.eq(org))
                    .filter(note_entity_refs::Column::DeletedAt.is_null())
                    .into_tuple::<Id>()
                    .one(db)
                    .await?
                    .is_some()
            };
            if !maybe_has_directives && !has_active_ref {
                SyncOutcome {
                    new_body: normalized_body.clone(),
                    ..Default::default()
                }
            } else {
                let refs_snapshot = Self::load_ref_rows(db, org).await?;
                let o = if is_docxml {
                    directives::sync_docxml_directives(
                        note_id,
                        &normalized_body,
                        &refs_snapshot,
                        syntax,
                        sink,
                    )?
                } else {
                    directives::sync_note_directives(
                        note_id,
                        &normalized_body,
                        &refs_snapshot,
                        syntax,
                        sink,
                    )?
                };
                for row in &o.refs {
                    Self::persist_ref_row(db, org, row).await?;
                }
                for old in &refs_snapshot {
                    if old.active
                        && old.note_id == note_id
                        && !o.refs.iter().any(|k| k.anchor == old.anchor)
                    {
                        Self::soft_delete_ref(db, org, &old.anchor).await?;
                    }
                }
                o
            }
        } else {
            SyncOutcome { new_body: normalized_body.clone(), ..Default::default() }
        };

        let final_body = outcome.new_body.clone();
        let mut am: notes::ActiveModel = note.clone().into();
        if is_docxml {
            am.format = Set("docxml".to_string());
        }
        am.body = Set(final_body);
        am.body_plain = Set(engine::plain_text(&outcome.new_body, &note.title));
        am.updated_at = Set(Some(now_naive()));
        am.sync_seq = Set(0);
        am.sync_version = Set(note.sync_version + 1);
        am.last_modified_by = Set(Some(author));
        am.last_device_id = Set(device.map(str::to_string));
        let updated = am.update(db).await?;
        Self::refresh_note_links_tx(db, org, note_id).await?;
        Ok((updated, outcome))
    }

    /// 静默将笔记正文中的图片 URL（如已落盘的外链图）改写为本地 `/storage/local/...` 路径。
    ///
    /// - 仅改写图片引用，不触发 D13 任务提取、不破坏行尾锚点；
    /// - 300 秒内连续入库多张图片时合并为单条 `"外链图片本地入库"` 修订快照；
    /// - 更新 `body`、`body_plain` 与 `sync_version` 并置 `sync_seq = 0`，便于跨设备同步。
    pub async fn rewrite_image_url_in_note(
        &self,
        org: Id,
        note_id: Id,
        from_url: &str,
        to_url: &str,
        author: Id,
        device: Option<&str>,
    ) -> KejianResult<Option<String>> {
        let tx = self.db.begin().await?;
        if tx.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
            tx.execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT 1 FROM notes WHERE id = $1 AND organization_id = $2 FOR UPDATE",
                vec![note_id.into(), org.into()],
            ))
            .await?;
        }
        let note = Self::find_active_note(&tx, org, note_id).await?;
        let Some(new_body) = crate::image_store::rewrite_note_image_url(
            &note.body,
            note.format_enum(),
            from_url,
            to_url,
        ) else {
            return Ok(None);
        };
        let latest = note_revisions::Entity::find()
            .filter(note_revisions::Column::OrganizationId.eq(org))
            .filter(note_revisions::Column::NoteId.eq(note.id))
            .filter(note_revisions::Column::DeletedAt.is_null())
            .order_by_desc(note_revisions::Column::CreatedAt)
            .order_by_desc(note_revisions::Column::Id)
            .one(&tx)
            .await?;
        let should_insert = match latest {
            Some(ref rev)
                if rev.summary.as_deref() == Some("外链图片本地入库")
                    && rev.created_at.is_some_and(|c| {
                        let elapsed = now_naive().signed_duration_since(c).num_seconds();
                        (0..300).contains(&elapsed)
                    }) =>
            {
                false
            }
            _ => true,
        };
        if should_insert {
            Self::insert_revision(&tx, &note, author, note.body.clone(), "外链图片本地入库")
                .await?;
        }
        let mut am: notes::ActiveModel = note.clone().into();
        am.body = Set(new_body.clone());
        am.body_plain = Set(engine::plain_text(&new_body, &note.title));
        am.updated_at = Set(Some(now_naive()));
        am.sync_seq = Set(0);
        am.sync_version = Set(note.sync_version + 1);
        am.last_modified_by = Set(Some(author));
        am.last_device_id = Set(device.map(str::to_string));
        let updated = am.update(&tx).await?;
        tx.commit().await?;
        Ok(Some(updated.body))
    }

    /// 更新标题/标记位（不触发 D13；正文一律走 `save_body`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_meta(
        &self,
        org: Id,
        id: Id,
        title: Option<String>,
        pinned: Option<bool>,
        archived: Option<bool>,
        auto_extract_tasks: Option<bool>,
        tags: Option<Vec<String>>,
    ) -> KejianResult<notes::Model> {
        let tx = self.db.begin().await?;
        let note = Self::find_active_note(&tx, org, id).await?;
        let disabling_extract =
            auto_extract_tasks == Some(false) && note.auto_extract_tasks;
        let mut am: notes::ActiveModel = note.clone().into();
        if let Some(t) = title {
            am.title = Set(t.clone());
            am.slug = Set(Some(crate::fs_sync::slugify(&t)));
        }
        if let Some(p) = pinned {
            am.pinned = Set(p);
        }
        if let Some(a) = archived {
            am.archived = Set(a);
        }
        if let Some(a) = auto_extract_tasks {
            am.auto_extract_tasks = Set(a);
        }
        if let Some(t) = tags {
            am.tags = Set(serde_json::json!(t));
        }
        am.updated_at = Set(Some(now_naive()));
        am.sync_seq = Set(0);
        am.sync_version = Set(note.sync_version + 1);
        let saved = am.update(&tx).await?;
        if disabling_extract {
            Self::soft_delete_refs_for_note(&tx, org, id).await?;
        }
        tx.commit().await?;
        Ok(saved)
    }

    /// 移动笔记或文件夹到目标父节点（`None` 表示根目录）；拒绝自身或后代成环。
    pub async fn move_note(
        &self,
        org: Id,
        id: Id,
        parent_note_id: Option<Id>,
    ) -> KejianResult<notes::Model> {
        let note = Self::find_active_note(&self.db, org, id).await?;
        if let Some(pid) = parent_note_id {
            if pid == id {
                return Err(KejianError::BadRequest("不能将笔记或文件夹移动到自身下面".into()));
            }
            let mut cursor = Some(pid);
            let mut steps = 0usize;
            while let Some(cur_id) = cursor {
                if cur_id == id {
                    return Err(KejianError::BadRequest("不能将文件夹移动到其子级下面".into()));
                }
                if steps > 1024 {
                    return Err(KejianError::BadRequest("目录层级异常（存在环）".into()));
                }
                let anc = Self::find_active_note(&self.db, org, cur_id).await?;
                cursor = anc.parent_note_id;
                steps += 1;
            }
        }
        let mut am: notes::ActiveModel = note.clone().into();
        am.parent_note_id = Set(parent_note_id);
        am.updated_at = Set(Some(now_naive()));
        am.sync_seq = Set(0);
        am.sync_version = Set(note.sync_version + 1);
        Ok(am.update(&self.db).await?)
    }

    /// 软删笔记或文件夹；若存在活跃直接子节点，统一上移至被删节点的父级以避免孤儿悬空。
    pub async fn delete_note_or_folder(&self, org: Id, id: Id) -> KejianResult<()> {
        let tx = self.db.begin().await?;
        let note = Self::find_active_note(&tx, org, id).await?;
        let now = Some(now_naive());
        let children = notes::Entity::find()
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::ParentNoteId.eq(id))
            .filter(notes::Column::DeletedAt.is_null())
            .all(&tx)
            .await?;
        for child in children {
            let next_ver = child.sync_version + 1;
            let mut cam: notes::ActiveModel = child.into();
            cam.parent_note_id = Set(note.parent_note_id);
            cam.updated_at = Set(now);
            cam.sync_seq = Set(0);
            cam.sync_version = Set(next_ver);
            cam.update(&tx).await?;
        }
        let next_ver = note.sync_version + 1;
        let mut am: notes::ActiveModel = note.into();
        am.deleted_at = Set(now);
        am.updated_at = Set(now);
        am.sync_seq = Set(0);
        am.sync_version = Set(next_ver);
        am.update(&tx).await?;
        Self::soft_delete_refs_for_note(&tx, org, id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// 软删（墓碑）：列表/读取立即不可见，同步层可见。
    pub async fn soft_delete_note(&self, org: Id, id: Id) -> KejianResult<()> {
        let tx = self.db.begin().await?;
        let note = Self::find_active_note(&tx, org, id).await?;
        let now = Some(now_naive());
        let mut am: notes::ActiveModel = note.into();
        am.deleted_at = Set(now);
        am.updated_at = Set(now);
        am.sync_seq = Set(0);
        am.update(&tx).await?;
        Self::soft_delete_refs_for_note(&tx, org, id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// 恢复软删笔记，并复活未被其他活跃笔记占用的关联锚点。
    pub async fn restore_note(&self, org: Id, id: Id) -> KejianResult<notes::Model> {
        let tx = self.db.begin().await?;
        let note = notes::Entity::find_by_id(id)
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_not_null())
            .one(&tx)
            .await?
            .ok_or_else(|| KejianError::NotFound(format!("note {id} 无墓碑可恢复")))?;
        let now = Some(now_naive());
        let mut am: notes::ActiveModel = note.into();
        am.deleted_at = Set(None);
        am.updated_at = Set(now);
        am.sync_seq = Set(0);
        let saved = am.update(&tx).await?;
        Self::restore_refs_for_note(&tx, org, id).await?;
        tx.commit().await?;
        Ok(saved)
    }

    // ------------------------------------------------------------------ 修订

    async fn insert_revision<C: ConnectionTrait>(
        db: &C,
        note: &notes::Model,
        author: Id,
        body: String,
        summary: &str,
    ) -> KejianResult<()> {
        let now = Some(now_naive());
        note_revisions::ActiveModel {
            id: Set(Uuid::new_v4()),
            note_id: Set(note.id),
            organization_id: Set(note.organization_id),
            author_id: Set(author),
            body: Set(body),
            summary: Set(Some(summary.to_string())),
            created_at: Set(now),
            updated_at: Set(now),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(None),
            last_device_id: Set(None),
        }
        .insert(db)
        .await?;
        Ok(())
    }

    /// 历史版本列表（旧→新）。
    pub async fn list_revisions(&self, org: Id, note_id: Id) -> KejianResult<Vec<note_revisions::Model>> {
        Self::find_active_note(&self.db, org, note_id).await?;
        self.list_revisions_for_active_note(note_id).await
    }

    /// 已校验主笔记活跃后的轻量历史版本查询（跳过重复读取 `notes` 整行与大 `body`）。
    pub async fn list_revisions_for_active_note(
        &self,
        note_id: Id,
    ) -> KejianResult<Vec<note_revisions::Model>> {
        Ok(note_revisions::Entity::find()
            .filter(note_revisions::Column::NoteId.eq(note_id))
            .filter(note_revisions::Column::DeletedAt.is_null())
            .order_by_asc(note_revisions::Column::CreatedAt)
            .all(&self.db)
            .await?)
    }

    async fn find_revision(
        &self,
        org: Id,
        note_id: Id,
        revision_id: Id,
    ) -> KejianResult<note_revisions::Model> {
        note_revisions::Entity::find_by_id(revision_id)
            .filter(note_revisions::Column::OrganizationId.eq(org))
            .filter(note_revisions::Column::NoteId.eq(note_id))
            .filter(note_revisions::Column::DeletedAt.is_null())
            .one(&self.db)
            .await?
            .ok_or_else(|| KejianError::NotFound(format!("revision {revision_id} 不属于 note {note_id}")))
    }

    /// 两版本 diff 摘要（历史抽屉）。
    pub async fn revision_diff(
        &self,
        org: Id,
        note_id: Id,
        older: Id,
        newer: Id,
    ) -> KejianResult<DocDiff> {
        let a = self.find_revision(org, note_id, older).await?;
        let b = self.find_revision(org, note_id, newer).await?;
        let note = Self::find_active_note(&self.db, org, note_id).await?;
        Ok(engine::diff_note_bodies(&a.body, &b.body, note.format_enum()))
    }

    /// 恢复到历史版本：当前正文先存档（“恢复前快照”），再写入版本正文。
    /// 不触发 D13——下次 `save_body` 统一收敛锚点/实体绑定。
    pub async fn restore_revision(
        &self,
        org: Id,
        note_id: Id,
        revision_id: Id,
        author: Id,
    ) -> KejianResult<notes::Model> {
        let tx = self.db.begin().await?;
        let note = Self::find_active_note(&tx, org, note_id).await?;
        let rev = note_revisions::Entity::find_by_id(revision_id)
            .filter(note_revisions::Column::OrganizationId.eq(org))
            .filter(note_revisions::Column::NoteId.eq(note_id))
            .filter(note_revisions::Column::DeletedAt.is_null())
            .one(&tx)
            .await?
            .ok_or_else(|| KejianError::NotFound(format!("revision {revision_id}")))?;
        if note.body != rev.body {
            Self::insert_revision(&tx, &note, author, note.body.clone(), "恢复前快照").await?;
        }
        let mut am: notes::ActiveModel = note.clone().into();
        if note.format_enum() != NoteFormat::Folder {
            am.format = Set(if engine::looks_like_docxml(&rev.body) {
                "docxml"
            } else {
                "markdown"
            }
            .to_string());
        }
        am.body = Set(rev.body.clone());
        am.body_plain = Set(engine::plain_text(&rev.body, &note.title));
        am.updated_at = Set(Some(now_naive()));
        am.sync_version = Set(note.sync_version + 1);
        am.last_modified_by = Set(Some(author));
        let updated = am.update(&tx).await?;
        Self::refresh_note_links_tx(&tx, org, note_id).await?;
        tx.commit().await?;
        Ok(updated)
    }

    // ------------------------------------------------------------------ 链接

    /// 重建 `note_links`（`[[目标]]` 全文扫描；目标按 org 内活跃笔记标题解析，
    /// 解析不到保留悬空标题）。返回重建的链接数。
    pub async fn refresh_note_links(&self, org: Id, note_id: Id) -> KejianResult<usize> {
        let tx = self.db.begin().await?;
        let n = Self::refresh_note_links_tx(&tx, org, note_id).await?;
        tx.commit().await?;
        Ok(n)
    }

    pub async fn refresh_note_links_tx<C: ConnectionTrait>(
        db: &C,
        org: Id,
        note_id: Id,
    ) -> KejianResult<usize> {
        let note = Self::find_active_note(db, org, note_id).await?;
        let targets: Vec<String> = engine::wiki_links(&note.body)
            .into_iter()
            .filter(|t| t != &note.title) // 自环无信息量
            .collect();
        // 派生索引：整删重建（note_links 不承载独立业务状态）。
        note_links::Entity::delete_many()
            .filter(note_links::Column::OrganizationId.eq(org))
            .filter(note_links::Column::SourceNoteId.eq(note_id))
            .exec(db)
            .await?;
        if targets.is_empty() {
            return Ok(0);
        }
        let mut by_title: HashMap<String, Id> = HashMap::new();
        for chunk in targets.chunks(500) {
            let rows: Vec<(Id, String)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Title)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .filter(notes::Column::Title.is_in(chunk.iter().map(String::as_str)))
                .into_tuple()
                .all(db)
                .await?;
            for (id, title) in rows {
                by_title.insert(title, id);
            }
        }
        let now = Some(now_naive());
        let mut models: Vec<note_links::ActiveModel> = targets
            .into_iter()
            .map(|target| note_links::ActiveModel {
                id: Set(Uuid::new_v4()),
                organization_id: Set(org),
                source_note_id: Set(note_id),
                target_note_id: Set(by_title.get(&target).copied()),
                target_title: Set(Some(target)),
                created_at: Set(now),
                updated_at: Set(now),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(None),
                last_device_id: Set(None),
            })
            .collect();
        let count = models.len();
        while !models.is_empty() {
            let end = models.len().min(64);
            let batch: Vec<_> = models.drain(..end).collect();
            note_links::Entity::insert_many(batch).exec(db).await?;
        }
        Ok(count)
    }

    /// 批量重建多篇笔记的 `note_links`（避免导入阶段 N+1 全表加载 `notes`）。
    /// `entries` 为 `(note_id, title, body)`。
    pub async fn refresh_note_links_batch_tx<C: ConnectionTrait>(
        db: &C,
        org: Id,
        entries: &[(Id, &str, &str)],
    ) -> KejianResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut per_note: Vec<(Id, Vec<String>)> = Vec::new();
        let mut needed_titles: HashSet<String> = HashSet::new();
        for &(note_id, title, body) in entries {
            let targets: Vec<String> = engine::wiki_links(body)
                .into_iter()
                .filter(|t| t != title) // 自环无信息量
                .collect();
            if !targets.is_empty() {
                for t in &targets {
                    needed_titles.insert(t.clone());
                }
                per_note.push((note_id, targets));
            }
        }
        let all_source_ids: Vec<Id> = entries.iter().map(|(id, _, _)| *id).collect();
        for chunk in all_source_ids.chunks(500) {
            note_links::Entity::delete_many()
                .filter(note_links::Column::OrganizationId.eq(org))
                .filter(note_links::Column::SourceNoteId.is_in(chunk.iter().copied()))
                .exec(db)
                .await?;
        }
        if needed_titles.is_empty() {
            return Ok(0);
        }
        let mut by_title: HashMap<String, Id> = HashMap::new();
        if needed_titles.len() <= 2000 {
            let titles_vec: Vec<String> = needed_titles.into_iter().collect();
            for chunk in titles_vec.chunks(500) {
                let rows: Vec<(Id, String)> = notes::Entity::find()
                    .select_only()
                    .column(notes::Column::Id)
                    .column(notes::Column::Title)
                    .filter(notes::Column::OrganizationId.eq(org))
                    .filter(notes::Column::DeletedAt.is_null())
                    .filter(notes::Column::Title.is_in(chunk.iter().map(String::as_str)))
                    .into_tuple()
                    .all(db)
                    .await?;
                for (id, title) in rows {
                    by_title.insert(title, id);
                }
            }
        } else {
            let rows: Vec<(Id, String)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Title)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .into_tuple()
                .all(db)
                .await?;
            for (id, title) in rows {
                by_title.insert(title, id);
            }
        }
        let now = Some(now_naive());
        let mut models: Vec<note_links::ActiveModel> = Vec::new();
        for (note_id, targets) in per_note {
            for target in targets {
                models.push(note_links::ActiveModel {
                    id: Set(Uuid::new_v4()),
                    organization_id: Set(org),
                    source_note_id: Set(note_id),
                    target_note_id: Set(by_title.get(&target).copied()),
                    target_title: Set(Some(target)),
                    created_at: Set(now),
                    updated_at: Set(now),
                    sync_seq: Set(0),
                    sync_version: Set(1),
                    deleted_at: Set(None),
                    last_modified_by: Set(None),
                    last_device_id: Set(None),
                });
            }
        }
        let total = models.len();
        while !models.is_empty() {
            let end = models.len().min(64);
            let batch: Vec<_> = models.drain(..end).collect();
            note_links::Entity::insert_many(batch).exec(db).await?;
        }
        Ok(total)
    }

    /// 反向链接：指向 `note_id` 的活跃笔记（右栏反链面板）。
    pub async fn backlinks(&self, org: Id, note_id: Id) -> KejianResult<Vec<notes::Model>> {
        let links = note_links::Entity::find()
            .filter(note_links::Column::OrganizationId.eq(org))
            .filter(note_links::Column::TargetNoteId.eq(note_id))
            .filter(note_links::Column::DeletedAt.is_null())
            .all(&self.db)
            .await?;
        let mut out = Vec::new();
        for l in links {
            if let Some(m) = notes::Entity::find_by_id(l.source_note_id)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .one(&self.db)
                .await?
            {
                out.push(m);
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ D13 refs

    /// org 内全部锚点关联（含软删，软删行 `active=false`）——D13 同步的
    /// `refs_in_db` 输入。
    pub async fn load_ref_rows<C: ConnectionTrait>(db: &C, org: Id) -> KejianResult<Vec<DirectiveRefRow>> {
        let rows = note_entity_refs::Entity::find()
            .filter(note_entity_refs::Column::OrganizationId.eq(org))
            .all(db)
            .await?;
        Ok(rows
            .into_iter()
            .map(|m| DirectiveRefRow {
                note_id: m.note_id,
                anchor: AnchorId(m.anchor_id),
                entity_type: m.entity_type,
                entity_id: m.entity_id,
                line_hash: m.line_hash.unwrap_or_default(),
                active: m.deleted_at.is_none(),
            })
            .collect())
    }

    async fn persist_ref_row<C: ConnectionTrait>(
        db: &C,
        org: Id,
        row: &DirectiveRefRow,
    ) -> KejianResult<()> {
        let now = Some(now_naive());
        let existing = note_entity_refs::Entity::find()
            .filter(note_entity_refs::Column::OrganizationId.eq(org))
            .filter(note_entity_refs::Column::AnchorId.eq(row.anchor.0.clone()))
            .one(db)
            .await?;
        match existing {
            Some(m) => {
                let mut am: note_entity_refs::ActiveModel = m.into();
                am.note_id = Set(row.note_id);
                am.entity_type = Set(row.entity_type.clone());
                am.entity_id = Set(row.entity_id);
                am.line_hash = Set(Some(row.line_hash.clone()));
                am.updated_at = Set(now);
                am.deleted_at = Set(None); // 复活
                am.sync_seq = Set(0);
                am.update(db).await?;
            }
            None => {
                note_entity_refs::ActiveModel {
                    id: Set(kejian_core::note_entity_ref_id(org, &row.anchor.0)),
                    organization_id: Set(org),
                    note_id: Set(row.note_id),
                    anchor_id: Set(row.anchor.0.clone()),
                    entity_type: Set(row.entity_type.clone()),
                    entity_id: Set(row.entity_id),
                    line_hash: Set(Some(row.line_hash.clone())),
                    created_at: Set(now),
                    updated_at: Set(now),
                    deleted_at: Set(None),
                    sync_seq: Set(0),
                }
                .insert(db)
                .await?;
            }
        }
        Ok(())
    }

    async fn soft_delete_ref<C: ConnectionTrait>(db: &C, org: Id, anchor: &AnchorId) -> KejianResult<()> {
        use sea_orm::sea_query::Expr;
        let now = now_naive();
        note_entity_refs::Entity::update_many()
            .col_expr(
                note_entity_refs::Column::DeletedAt,
                Expr::value(Some(now)),
            )
            .col_expr(
                note_entity_refs::Column::UpdatedAt,
                Expr::value(Some(now)),
            )
            .col_expr(note_entity_refs::Column::SyncSeq, Expr::value(0i64))
            .filter(note_entity_refs::Column::OrganizationId.eq(org))
            .filter(note_entity_refs::Column::AnchorId.eq(anchor.0.clone()))
            .filter(note_entity_refs::Column::DeletedAt.is_null())
            .exec(db)
            .await?;
        Ok(())
    }

    async fn soft_delete_refs_for_note<C: ConnectionTrait>(
        db: &C,
        org: Id,
        note_id: Id,
    ) -> KejianResult<()> {
        use sea_orm::sea_query::Expr;
        let now = now_naive();
        note_entity_refs::Entity::update_many()
            .col_expr(
                note_entity_refs::Column::DeletedAt,
                Expr::value(Some(now)),
            )
            .col_expr(
                note_entity_refs::Column::UpdatedAt,
                Expr::value(Some(now)),
            )
            .col_expr(note_entity_refs::Column::SyncSeq, Expr::value(0i64))
            .filter(note_entity_refs::Column::OrganizationId.eq(org))
            .filter(note_entity_refs::Column::NoteId.eq(note_id))
            .filter(note_entity_refs::Column::DeletedAt.is_null())
            .exec(db)
            .await?;
        Ok(())
    }

    async fn restore_refs_for_note<C: ConnectionTrait>(
        db: &C,
        org: Id,
        note_id: Id,
    ) -> KejianResult<()> {
        let deleted = note_entity_refs::Entity::find()
            .filter(note_entity_refs::Column::OrganizationId.eq(org))
            .filter(note_entity_refs::Column::NoteId.eq(note_id))
            .filter(note_entity_refs::Column::DeletedAt.is_not_null())
            .all(db)
            .await?;
        let now = Some(now_naive());
        for row in deleted {
            let taken = note_entity_refs::Entity::find()
                .filter(note_entity_refs::Column::OrganizationId.eq(org))
                .filter(note_entity_refs::Column::AnchorId.eq(row.anchor_id.clone()))
                .filter(note_entity_refs::Column::NoteId.ne(note_id))
                .filter(note_entity_refs::Column::DeletedAt.is_null())
                .one(db)
                .await?
                .is_some();
            if !taken {
                let mut am: note_entity_refs::ActiveModel = row.into();
                am.deleted_at = Set(None);
                am.updated_at = Set(now);
                am.sync_seq = Set(0);
                am.update(db).await?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ 搜索

    /// 拼音 + 关键词搜索：分层零全表拉 `body` 执行（SQLite FTS5 `trigram` + 转义 `LIKE`
    /// 预筛 → 全库轻量标题拼音补足 → 最近 `PINYIN_BODY_SCAN_CAP` 篇正文拼音有界补足）。
    /// 多词 AND、`#tag`/`tag:` 与关键词取交集（AND）。可见性同 `list_notes`（org 公开 + 本人私享）。
    pub async fn search_notes(
        &self,
        org: Id,
        viewer: Id,
        q: &str,
        limit: u64,
    ) -> KejianResult<Vec<SearchHit>> {
        let (raw_terms, tag_terms) = split_search_query(q);
        if (raw_terms.is_empty() && tag_terms.is_empty()) || limit == 0 {
            return Ok(Vec::new());
        }
        let max_hits = limit as usize;
        let terms_lower: Vec<String> = raw_terms.iter().map(|t| t.to_lowercase()).collect();
        let term_can_py: Vec<bool> = terms_lower.iter().map(|t| can_be_pinyin(t)).collect();
        let compact_py: String = terms_lower.concat();
        let compact_py_ok = !compact_py.is_empty() && can_be_pinyin(&compact_py);

        let all_text_hit = |title: &str, plain: &str| -> bool {
            !terms_lower.is_empty()
                && terms_lower.iter().all(|t| {
                    fdl_core::search::find_ci(title, t).is_some()
                        || fdl_core::search::find_ci(plain, t).is_some()
                })
        };
        let all_mixed_hit = |title: &str, plain: &str| -> bool {
            if terms_lower.is_empty() {
                return false;
            }
            let per_term = terms_lower.iter().zip(term_can_py.iter()).all(|(t, &py)| {
                fdl_core::search::find_ci(title, t).is_some()
                    || fdl_core::search::find_ci(plain, t).is_some()
                    || (py
                        && (fdl_core::spell::matches(title, t)
                            || fdl_core::spell::matches(plain, t)))
            });
            per_term
                || (compact_py_ok
                    && (fdl_core::spell::matches(title, &compact_py)
                        || fdl_core::spell::matches(plain, &compact_py)))
        };

        // 1. 纯标签查询：只扫轻量 (id, title, tags)，最后批量取命中行的 body_plain 组装摘要
        if terms_lower.is_empty() {
            let rows: Vec<(Id, String, serde_json::Value)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Title)
                .column(notes::Column::Tags)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .filter(notes::Column::Archived.eq(false))
                .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                    Condition::all()
                        .add(notes::Column::Visibility.eq("private"))
                        .add(notes::Column::AuthorId.eq(viewer)),
                ))
                .order_by_desc(notes::Column::Pinned)
                .order_by_desc(notes::Column::UpdatedAt)
                .into_tuple()
                .all(&self.db)
                .await?;
            let mut matched: Vec<(Id, String)> = Vec::new();
            for (id, title, raw_tags) in rows {
                let tags = parse_tags_json(&raw_tags);
                if tags_match_all(&tags, &tag_terms) {
                    matched.push((id, title));
                    if matched.len() >= max_hits {
                        break;
                    }
                }
            }
            let ids: Vec<Id> = matched.iter().map(|(id, _)| *id).collect();
            let plains = self.fetch_body_plains(org, &ids).await?;
            return Ok(matched
                .into_iter()
                .map(|(id, title)| {
                    let plain = plains.get(&id).map(String::as_str).unwrap_or("");
                    SearchHit {
                        id,
                        title,
                        snippet: snippet_of(plain, &terms_lower),
                        pinyin: false,
                    }
                })
                .collect());
        }

        // 2. 含非拼音词项（中文、数字、符号或混排）：将非拼音词项直接下推 SQLite FTS5/LIKE 预筛选
        let non_py_terms: Vec<String> = raw_terms
            .iter()
            .zip(term_can_py.iter())
            .filter_map(|(t, &py)| (!py).then(|| t.clone()))
            .collect();
        if !non_py_terms.is_empty() {
            let all_non_py = non_py_terms.len() == raw_terms.len();
            let sql_limit = if all_non_py && tag_terms.is_empty() {
                limit
            } else {
                limit.saturating_mul(8).clamp(500, 2000)
            };
            let candidates = self
                .query_search_candidates(org, viewer, &non_py_terms, sql_limit)
                .await?;
            let mut hits = Vec::new();
            for row in candidates {
                if !tag_terms.is_empty() {
                    let tags = parse_tags_json(&row.tags);
                    if !tags_match_all(&tags, &tag_terms) {
                        continue;
                    }
                }
                let text_hit = all_text_hit(&row.title, &row.body_plain);
                let py_hit = !text_hit && !all_non_py && all_mixed_hit(&row.title, &row.body_plain);
                if text_hit || py_hit {
                    hits.push(SearchHit {
                        id: row.id,
                        title: row.title,
                        snippet: snippet_of(&row.body_plain, &terms_lower),
                        pinyin: py_hit,
                    });
                    if hits.len() >= max_hits {
                        break;
                    }
                }
            }
            return Ok(hits);
        }

        // 3. 纯 ASCII 可拼音查询：
        //    阶段 1：直搜标题+正文（FTS5/LIKE），标记 pinyin: false
        let mut hits = Vec::new();
        let mut seen_ids: HashSet<Id> = HashSet::new();
        let stage1_limit = if tag_terms.is_empty() {
            limit
        } else {
            limit.saturating_mul(8).clamp(200, 2000)
        };
        let direct_rows = self
            .query_search_candidates(org, viewer, &raw_terms, stage1_limit)
            .await?;
        for row in direct_rows {
            if !tag_terms.is_empty() {
                let tags = parse_tags_json(&row.tags);
                if !tags_match_all(&tags, &tag_terms) {
                    continue;
                }
            }
            if all_text_hit(&row.title, &row.body_plain) && seen_ids.insert(row.id) {
                hits.push(SearchHit {
                    id: row.id,
                    title: row.title,
                    snippet: snippet_of(&row.body_plain, &terms_lower),
                    pinyin: false,
                });
                if hits.len() >= max_hits {
                    return Ok(hits);
                }
            }
        }

        //    阶段 2：全库轻量标题拼音补足（绝不拉 body / body_plain）
        let need = max_hits.saturating_sub(hits.len());
        if need > 0 {
            let title_rows: Vec<(Id, String, serde_json::Value)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Title)
                .column(notes::Column::Tags)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .filter(notes::Column::Archived.eq(false))
                .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                    Condition::all()
                        .add(notes::Column::Visibility.eq("private"))
                        .add(notes::Column::AuthorId.eq(viewer)),
                ))
                .order_by_desc(notes::Column::Pinned)
                .order_by_desc(notes::Column::UpdatedAt)
                .into_tuple()
                .all(&self.db)
                .await?;
            let mut matched_titles: Vec<(Id, String)> = Vec::new();
            for (id, title, raw_tags) in title_rows {
                if seen_ids.contains(&id) {
                    continue;
                }
                if !tag_terms.is_empty() {
                    let tags = parse_tags_json(&raw_tags);
                    if !tags_match_all(&tags, &tag_terms) {
                        continue;
                    }
                }
                let per_term = terms_lower.iter().zip(term_can_py.iter()).all(|(t, &py)| {
                    fdl_core::search::find_ci(&title, t).is_some()
                        || (py && fdl_core::spell::matches(&title, t))
                });
                let hit = per_term || (compact_py_ok && fdl_core::spell::matches(&title, &compact_py));
                if hit && seen_ids.insert(id) {
                    matched_titles.push((id, title));
                    if matched_titles.len() >= need {
                        break;
                    }
                }
            }
            if !matched_titles.is_empty() {
                let ids: Vec<Id> = matched_titles.iter().map(|(id, _)| *id).collect();
                let plains = self.fetch_body_plains(org, &ids).await?;
                for (id, title) in matched_titles {
                    let plain = plains.get(&id).map(String::as_str).unwrap_or("");
                    hits.push(SearchHit {
                        id,
                        title,
                        snippet: snippet_of(plain, &terms_lower),
                        pinyin: true,
                    });
                }
            }
        }

        //    阶段 3：最近 PINYIN_BODY_SCAN_CAP 篇正文拼音有界补足
        if hits.len() < max_hits {
            let recent_rows: Vec<(Id, String, String, serde_json::Value)> = notes::Entity::find()
                .select_only()
                .column(notes::Column::Id)
                .column(notes::Column::Title)
                .column(notes::Column::BodyPlain)
                .column(notes::Column::Tags)
                .filter(notes::Column::OrganizationId.eq(org))
                .filter(notes::Column::DeletedAt.is_null())
                .filter(notes::Column::Archived.eq(false))
                .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                    Condition::all()
                        .add(notes::Column::Visibility.eq("private"))
                        .add(notes::Column::AuthorId.eq(viewer)),
                ))
                .order_by_desc(notes::Column::Pinned)
                .order_by_desc(notes::Column::UpdatedAt)
                .limit(PINYIN_BODY_SCAN_CAP)
                .into_tuple()
                .all(&self.db)
                .await?;
            for (id, title, plain, raw_tags) in recent_rows {
                if seen_ids.contains(&id) {
                    continue;
                }
                if !tag_terms.is_empty() {
                    let tags = parse_tags_json(&raw_tags);
                    if !tags_match_all(&tags, &tag_terms) {
                        continue;
                    }
                }
                if all_mixed_hit(&title, &plain) && seen_ids.insert(id) {
                    let text_hit = all_text_hit(&title, &plain);
                    hits.push(SearchHit {
                        id,
                        title,
                        snippet: snippet_of(&plain, &terms_lower),
                        pinyin: !text_hit,
                    });
                    if hits.len() >= max_hits {
                        break;
                    }
                }
            }
        }

        hits.truncate(max_hits);
        Ok(hits)
    }

    // ------------------------------------------------------------------ 导入

    /// `.md` 目录导入的单条 upsert（幂等：frontmatter 带 `kejian_id` 且库中
    /// 存在则更新，否则新建）。
    pub async fn upsert_imported_note(
        &self,
        imported: &crate::fs_sync::ImportedNote,
        org: Id,
        author: Id,
    ) -> KejianResult<notes::Model> {
        Self::upsert_imported_note_tx(&self.db, imported, org, author).await
    }

    pub async fn upsert_imported_note_tx<C: ConnectionTrait>(
        db: &C,
        imported: &crate::fs_sync::ImportedNote,
        org: Id,
        author: Id,
    ) -> KejianResult<notes::Model> {
        let existing = match imported.meta.id {
            Some(id) => {
                notes::Entity::find_by_id(id)
                    .filter(notes::Column::OrganizationId.eq(org))
                    .one(db)
                    .await?
            }
            None => None,
        };
        let now = Some(now_naive());
        match existing {
            Some(m) => {
                let mut am: notes::ActiveModel = m.clone().into();
                am.title = Set(imported.title.clone());
                let fmt = if engine::looks_like_docxml(&imported.body) {
                    "docxml"
                } else {
                    "markdown"
                };
                am.format = Set(fmt.to_string());
                am.body = Set(imported.body.clone());
                am.body_plain = Set(engine::plain_text(&imported.body, &imported.title));
                am.tags = Set(serde_json::json!(imported.meta.tags));
                am.pinned = Set(m.pinned || imported.meta.pinned);
                am.archived = Set(m.archived || imported.meta.archived);
                am.auto_extract_tasks = Set(imported.meta.auto_extract_tasks);
                am.project_id = Set(imported.meta.project_id.or(m.project_id));
                am.task_id = Set(imported.meta.task_id.or(m.task_id));
                am.time_entry_id = Set(imported.meta.time_entry_id.or(m.time_entry_id));
                am.parent_note_id = Set(imported.meta.parent_note_id.or(m.parent_note_id));
                am.updated_at = Set(now);
                am.sync_version = Set(m.sync_version + 1);
                am.deleted_at = Set(None); // 幂等重导入恢复软删
                let updated = am.update(db).await?;
                if m.body != updated.body {
                    Self::insert_revision(db, &updated, author, m.body.clone(), "导入覆盖前快照")
                        .await?;
                }
                Ok(updated)
            }
            None => {
                let id = imported.meta.id.unwrap_or_else(Uuid::new_v4);
                let fmt = if engine::looks_like_docxml(&imported.body) {
                    "docxml"
                } else {
                    "markdown"
                };
                let m = notes::ActiveModel {
                    id: Set(id),
                    organization_id: Set(org),
                    author_id: Set(author),
                    visibility: Set(imported.meta.visibility.clone()),
                    title: Set(imported.title.clone()),
                    slug: Set(Some(crate::fs_sync::slugify(&imported.title))),
                    format: Set(fmt.to_string()),
                    body: Set(imported.body.clone()),
                    body_plain: Set(engine::plain_text(&imported.body, &imported.title)),
                    project_id: Set(imported.meta.project_id),
                    task_id: Set(imported.meta.task_id),
                    time_entry_id: Set(imported.meta.time_entry_id),
                    parent_note_id: Set(imported.meta.parent_note_id),
                    pinned: Set(imported.meta.pinned),
                    archived: Set(imported.meta.archived),
                    tags: Set(serde_json::json!(imported.meta.tags)),
                    auto_extract_tasks: Set(imported.meta.auto_extract_tasks),
                    created_at: Set(now),
                    updated_at: Set(now),
                    sync_seq: Set(0),
                    sync_version: Set(1),
                    deleted_at: Set(None),
                    last_modified_by: Set(None),
                    last_device_id: Set(None),
                }
                .insert(db)
                .await?;
                Self::insert_revision(db, &m, author, m.body.clone(), "导入初始版本").await?;
                Ok(m)
            }
        }
    }
}

fn floor_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn snippet_of(plain: &str, terms: &[String]) -> String {
    for t in terms {
        if let Some(r) = fdl_core::search::find_ci(plain, t) {
            let start = floor_boundary(plain, r.start.saturating_sub(30));
            let end = ceil_boundary(plain, (r.end + 50).min(plain.len()));
            return format!("…{}…", &plain[start..end]);
        }
    }
    plain.chars().take(80).collect()
}

/// 供集成测试/上层初始化：在连接上建齐四表（SQLite）。
pub async fn create_schema(db: &DatabaseConnection) -> KejianResult<()> {
    for stmt in crate::entities::SCHEMA_SQL.split(';') {
        let s = stmt.trim();
        if s.is_empty() {
            continue;
        }
        db.execute(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            s.to_string(),
        ))
        .await?;
    }
    for stmt in crate::entities::PERF_AND_FTS5_STATEMENTS {
        db.execute_unprepared(stmt).await?;
    }
    Ok(())
}
