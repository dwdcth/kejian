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
    QueryFilter, QueryOrder, Set, Statement, TransactionTrait,
};
use kejian_core::contracts::{AnchorId, Id};
use kejian_core::enums::{NoteFormat, NoteVisibility};
use kejian_core::error::{KejianError, KejianResult};
use std::collections::HashMap;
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

pub struct NotesService {
    db: DatabaseConnection,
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
        let targets = engine::wiki_links(&note.body);
        let all = notes::Entity::find()
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .all(db)
            .await?;
        let by_title: HashMap<&str, Id> = all.iter().map(|n| (n.title.as_str(), n.id)).collect();
        // 派生索引：整删重建（note_links 不承载独立业务状态）。
        note_links::Entity::delete_many()
            .filter(note_links::Column::OrganizationId.eq(org))
            .filter(note_links::Column::SourceNoteId.eq(note_id))
            .exec(db)
            .await?;
        let now = Some(now_naive());
        let mut count = 0;
        for target in targets {
            if target == note.title {
                continue; // 自环无信息量
            }
            note_links::ActiveModel {
                id: Set(Uuid::new_v4()),
                organization_id: Set(org),
                source_note_id: Set(note_id),
                target_note_id: Set(by_title.get(target.as_str()).copied()),
                target_title: Set(Some(target)),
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
            count += 1;
        }
        Ok(count)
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

    /// 拼音 + 关键词搜索：标题/正文纯文本命中（多词 AND、大小写不敏感）、
    /// `#tag`/`tag:` 命中 tags、拼音首字母/全拼命中标题或正文。可见性同
    /// `list_notes`（org 公开 + 本人私享）。
    pub async fn search_notes(
        &self,
        org: Id,
        viewer: Id,
        q: &str,
        limit: u64,
    ) -> KejianResult<Vec<SearchHit>> {
        let rows = notes::Entity::find()
            .filter(notes::Column::OrganizationId.eq(org))
            .filter(notes::Column::DeletedAt.is_null())
            .filter(notes::Column::Archived.eq(false))
            .filter(Condition::any().add(notes::Column::Visibility.eq("org")).add(
                Condition::all()
                    .add(notes::Column::Visibility.eq("private"))
                    .add(notes::Column::AuthorId.eq(viewer)),
            ))
            .all(&self.db)
            .await?;
        let terms: Vec<String> =
            fdl_core::search::terms(q).iter().map(|t| t.to_lowercase()).collect();
        let tag_terms: Vec<String> = q
            .split_whitespace()
            .filter_map(fdl_core::search::tag_term)
            .map(str::to_string)
            .collect();
        let py_q: String =
            q.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase();
        let mut hits = Vec::new();
        for n in rows {
            let tags = n.tags_list();
            let tag_hit =
                !tag_terms.is_empty() && tag_terms.iter().all(|t| fdl_core::search::has_tag(&tags, t));
            let text_hit = !terms.is_empty()
                && terms.iter().all(|t| {
                    fdl_core::search::find_ci(&n.title, t).is_some()
                        || fdl_core::search::find_ci(&n.body_plain, t).is_some()
                });
            let py = !py_q.is_empty()
                && (fdl_core::spell::matches(&n.title, &py_q)
                    || fdl_core::spell::matches(&n.body_plain, &py_q));
            if tag_hit || text_hit || py {
                hits.push(SearchHit {
                    id: n.id,
                    title: n.title.clone(),
                    snippet: snippet_of(&n.body_plain, &terms),
                    pinyin: py && !text_hit,
                });
            }
        }
        hits.truncate(limit as usize);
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
                let m = notes::ActiveModel {
                    id: Set(id),
                    organization_id: Set(org),
                    author_id: Set(author),
                    visibility: Set(imported.meta.visibility.clone()),
                    title: Set(imported.title.clone()),
                    slug: Set(Some(crate::fs_sync::slugify(&imported.title))),
                    format: Set("markdown".to_string()),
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
    Ok(())
}
