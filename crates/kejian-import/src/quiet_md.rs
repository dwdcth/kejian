//! Quiet.md library importer (`.md` + DocxXML `.xml` + optional `.quiet/history/` revisions).
//!
//! - Uses `entry.file_type()` and explicitly skips symlinks when scanning directories.
//! - Uses `zip_safe` when invoked via `run_import_bytes` (ZIP archives only).
//! - Parses DocxXML via `kejian_notes::fdl_core::docxml::parse` and Markdown frontmatter via
//!   `kejian_notes::fdl_core::markdown::front_matter`.
//! - Writes via `NotesService::upsert_imported_note` on real imports, and executes inside a
//!   rolled-back transaction on `dry_run`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, Utc};
use sea_orm::query::Condition;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set, TransactionTrait,
};
use serde_json::Value;
use kejian_core::{Id, KejianError, KejianResult};
use kejian_notes::entities::{note_revisions, notes};
use kejian_notes::fs_sync::{ImportedNote, NoteFrontMatter, slugify};
use kejian_notes::{NotesService, engine, fdl_core};
use uuid::Uuid;

use crate::contracts::{ImportKind, ImportOptions, ImportSummary};
use crate::util::deterministic_id;
use crate::zip_safe::{self, MAX_SINGLE_ENTRY_BYTES};

struct RawHistoryItem {
    /// Quiet.md snapshot filename (`<13-digit-ms>-<hex>.xml|md`).
    name: String,
    ms: u64,
    bytes: Vec<u8>,
}

struct ParsedQuietDoc {
    _rel_path: String,
    parent_dir: String,
    imported: ImportedNote,
    history: Vec<RawHistoryItem>,
    is_folder: bool,
    is_docxml: bool,
}

/// Import a Quiet.md library packed into a ZIP archive.
pub async fn import_bytes(
    db: &DatabaseConnection,
    bytes: &[u8],
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("Quiet.md ZIP 数据为空".into()));
    }
    let entries = zip_safe::read_zip_entries(bytes)?;
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for entry in entries {
        files.insert(entry.name, entry.bytes);
    }
    let mut summary = ImportSummary::new(ImportKind::QuietMd, opts.dry_run);
    let docs = build_docs_from_map(&files, opts.organization_id, &mut summary);
    persist_docs(db, docs, opts, &mut summary).await?;
    Ok(summary)
}

/// Import a Quiet.md library directory from disk (skipping symlinks).
pub async fn import_path(
    db: &DatabaseConnection,
    path: &Path,
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if path.is_symlink() {
        return Err(KejianError::BadRequest("Quiet.md 导入路径禁止符号链接".into()));
    }
    if path.is_file() {
        let bytes = read_bounded_file(path, MAX_SINGLE_ENTRY_BYTES)?;
        return import_bytes(db, &bytes, opts).await;
    }
    if !path.is_dir() {
        return Err(KejianError::BadRequest(format!(
            "Quiet.md 路径不存在或不是目录：{}",
            path.display()
        )));
    }

    let mut summary = ImportSummary::new(ImportKind::QuietMd, opts.dry_run);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    walk_library_dir(path, path, &mut files, &mut summary)?;
    let docs = build_docs_from_map(&files, opts.organization_id, &mut summary);
    persist_docs(db, docs, opts, &mut summary).await?;
    Ok(summary)
}

fn read_bounded_file(path: &Path, limit: u64) -> KejianResult<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(KejianError::BadRequest(format!(
            "文件 {} 超过大小上限（{limit} 字节）",
            path.display()
        )));
    }
    Ok(buf)
}

fn walk_library_dir(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| KejianError::BadRequest(format!("读取目录 {} 失败：{e}", dir.display())))?;
    for entry in entries {
        let entry = entry?;
        let ft = entry.file_type()?;
        // Strict symlink guard: never traverse or read symlinks.
        if ft.is_symlink() {
            summary
                .warnings
                .push(format!("已跳过符号链接：{}", entry.path().display()));
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");

        if ft.is_dir() {
            if name == ".assets" || name.ends_with(".assets") {
                continue;
            }
            if name.starts_with('.') && name != ".quiet" {
                continue;
            }
            // Only descend into .quiet/meta and .quiet/history for metadata & revisions.
            if rel == ".quiet" {
                for sub in ["meta", "history"] {
                    let sub_dir = path.join(sub);
                    if let Ok(meta) = std::fs::symlink_metadata(&sub_dir)
                        && !meta.file_type().is_symlink()
                        && meta.file_type().is_dir()
                    {
                        walk_library_dir(root, &sub_dir, files, summary)?;
                    }
                }
                continue;
            }
            walk_library_dir(root, &path, files, summary)?;
            continue;
        }

        if !ft.is_file() {
            continue;
        }

        let keep = if rel.starts_with(".quiet/meta/") {
            name.ends_with(".json")
        } else if rel.starts_with(".quiet/history/") {
            (name.ends_with(".md") || name.ends_with(".xml")) && parse_history_stamp(&name).is_some()
        } else {
            let lower = name.to_ascii_lowercase();
            lower.ends_with(".md") || lower.ends_with(".xml")
        };
        if !keep {
            continue;
        }

        match read_bounded_file(&path, MAX_SINGLE_ENTRY_BYTES) {
            Ok(bytes) => {
                files.insert(rel, bytes);
            }
            Err(err) => {
                summary.warnings.push(format!("跳过文件 {rel}：{err}"));
            }
        }
    }
    Ok(())
}

/// Extract relative-path -> Quiet.md doc id mapping from `.quiet/meta/**/*.json`.
fn parse_quiet_meta_ids(files: &BTreeMap<String, Vec<u8>>) -> HashMap<String, String> {
    let mut best: HashMap<String, (String, u64)> = HashMap::new();
    for (rel, bytes) in files {
        if !rel.starts_with(".quiet/meta/") || !rel.ends_with(".json") {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        let Some(items) = val.get("items").and_then(Value::as_object) else {
            continue;
        };
        for (doc_id, fields) in items {
            if doc_id == "_root" {
                continue;
            }
            let Some(path_entry) = fields.get("path").and_then(Value::as_array) else {
                continue;
            };
            let Some(path_str) = path_entry.first().and_then(Value::as_str) else {
                continue;
            };
            let stamp = path_entry.get(1).and_then(Value::as_u64).unwrap_or(0);
            let normalized = path_str.replace('\\', "/").trim_matches('/').to_string();
            if normalized.is_empty() {
                continue;
            }
            let replace = best.get(&normalized).is_none_or(|(_, old)| stamp >= *old);
            if replace {
                best.insert(normalized, (doc_id.clone(), stamp));
            }
        }
    }
    best.into_iter().map(|(k, (v, _))| (k, v)).collect()
}

fn parse_history_stamp(filename: &str) -> Option<u64> {
    filename.split_once('-')?.0.parse::<u64>().ok()
}

fn collect_history(
    files: &BTreeMap<String, Vec<u8>>,
    doc_id: &str,
) -> Vec<RawHistoryItem> {
    let prefix = format!(".quiet/history/{doc_id}/");
    let mut items = Vec::new();
    for (rel, bytes) in files {
        let Some(name) = rel.strip_prefix(&prefix) else {
            continue;
        };
        if name.contains('/') || !(name.ends_with(".md") || name.ends_with(".xml")) {
            continue;
        }
        if let Some(ms) = parse_history_stamp(name) {
            items.push(RawHistoryItem {
                name: name.to_string(),
                ms,
                bytes: bytes.clone(),
            });
        }
    }
    items.sort_by(|a, b| a.ms.cmp(&b.ms).then_with(|| a.name.cmp(&b.name)));
    items
}

fn parse_doc_content(
    rel_path: &str,
    text: &str,
    fallback_title: &str,
) -> Result<(NoteFrontMatter, String, String), String> {
    if rel_path.to_ascii_lowercase().ends_with(".xml") {
        let doc = fdl_core::docxml::parse(text).map_err(|e| format!("DocxXML 解析失败：{e}"))?;
        let doc_title = doc.title.plain_text().trim().to_string();
        let title = if doc_title.is_empty() {
            fallback_title.to_string()
        } else {
            doc_title
        };
        let body = engine::render_docxml(&doc);
        let mut meta = NoteFrontMatter {
            visibility: "private".into(),
            auto_extract_tasks: true,
            ..Default::default()
        };
        if let Some(props) = &doc.props {
            let parsed = NoteFrontMatter::parse_yaml(props);
            meta.id = parsed.id;
            meta.tags = parsed.tags;
            meta.pinned = parsed.pinned;
            meta.archived = parsed.archived;
            meta.project_id = parsed.project_id;
            meta.task_id = parsed.task_id;
            meta.time_entry_id = parsed.time_entry_id;
            meta.parent_note_id = parsed.parent_note_id;
            if !parsed.visibility.is_empty() {
                meta.visibility = parsed.visibility;
            }
            meta.auto_extract_tasks = parsed.auto_extract_tasks;
        }
        meta.title = Some(title.clone());
        Ok((meta, title, body))
    } else {
        let (front, body) = fdl_core::markdown::front_matter(text);
        let mut meta = NoteFrontMatter::parse_yaml(fdl_core::markdown::front_yaml(front));
        let title = meta
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| fallback_title.to_string());
        meta.title = Some(title.clone());
        Ok((meta, title, body.to_string()))
    }
}

fn parent_dir_of(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

fn file_stem_of(rel: &str) -> String {
    let fname = rel.rsplit_once('/').map_or(rel, |(_, f)| f);
    Path::new(fname)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名笔记".into())
}

fn build_docs_from_map(
    files: &BTreeMap<String, Vec<u8>>,
    org: Id,
    summary: &mut ImportSummary,
) -> Vec<ParsedQuietDoc> {
    let meta_ids = parse_quiet_meta_ids(files);
    let mut note_docs = Vec::new();
    let mut folder_paths: HashSet<String> = HashSet::new();

    for (rel, bytes) in files {
        if rel.starts_with(".quiet/") {
            continue;
        }
        let lower = rel.to_ascii_lowercase();
        if !(lower.ends_with(".md") || lower.ends_with(".xml")) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            summary.warnings.push(format!("跳过非 UTF-8 文件：{rel}"));
            continue;
        };
        let fallback_title = file_stem_of(rel);
        let (mut meta, title, body) = match parse_doc_content(rel, text, &fallback_title) {
            Ok(parsed) => parsed,
            Err(err) => {
                summary.warnings.push(format!("解析 {rel} 失败：{err}"));
                continue;
            }
        };

        let quiet_id = meta_ids
            .get(rel.as_str())
            .cloned()
            .or_else(|| {
                let stem = rel.strip_suffix(".md").or_else(|| rel.strip_suffix(".xml"))?;
                meta_ids.get(stem).cloned()
            });
        let history = quiet_id
            .as_deref()
            .map(|id| collect_history(files, id))
            .unwrap_or_default();

        if meta.id.is_none() {
            meta.id = Some(deterministic_id(org, "quiet_md", rel));
        }

        let parent_dir = parent_dir_of(rel);
        let mut cur = parent_dir.as_str();
        while !cur.is_empty() {
            folder_paths.insert(cur.to_string());
            cur = cur.rsplit_once('/').map_or("", |(p, _)| p);
        }

        let is_docxml = rel.to_ascii_lowercase().ends_with(".xml");
        note_docs.push(ParsedQuietDoc {
            _rel_path: rel.clone(),
            parent_dir,
            imported: ImportedNote {
                meta,
                title,
                body,
                file: PathBuf::from(rel),
            },
            history,
            is_folder: false,
            is_docxml,
        });
    }

    // Create folder notes (sorted shallowest-first) for nested subdirectories.
    let mut sorted_folders: Vec<String> = folder_paths.into_iter().collect();
    sorted_folders.sort_by_key(|p| (p.matches('/').count(), p.clone()));
    let mut folder_ids: HashMap<String, Uuid> = HashMap::new();
    let mut out = Vec::with_capacity(sorted_folders.len() + note_docs.len());

    for folder in sorted_folders {
        let fid = deterministic_id(org, "quiet_md:folder", &folder);
        let parent_dir = parent_dir_of(&folder);
        let parent_id = if parent_dir.is_empty() {
            None
        } else {
            folder_ids.get(&parent_dir).copied()
        };
        let title = folder
            .rsplit_once('/')
            .map_or(folder.as_str(), |(_, name)| name)
            .to_string();
        folder_ids.insert(folder.clone(), fid);
        out.push(ParsedQuietDoc {
            _rel_path: folder.clone(),
            parent_dir,
            imported: ImportedNote {
                meta: NoteFrontMatter {
                    id: Some(fid),
                    title: Some(title.clone()),
                    visibility: "private".into(),
                    parent_note_id: parent_id,
                    auto_extract_tasks: false,
                    ..Default::default()
                },
                title,
                body: String::new(),
                file: PathBuf::from(&folder),
            },
            history: Vec::new(),
            is_folder: true,
            is_docxml: false,
        });
    }

    for mut doc in note_docs {
        if doc.imported.meta.parent_note_id.is_none() && !doc.parent_dir.is_empty() {
            doc.imported.meta.parent_note_id = folder_ids.get(&doc.parent_dir).copied();
        }
        out.push(doc);
    }

    out
}

fn note_unchanged(
    existing: &notes::Model,
    imported: &ImportedNote,
    is_folder: bool,
    is_docxml: bool,
) -> bool {
    let want_fmt = if is_folder {
        "folder"
    } else if is_docxml {
        "docxml"
    } else {
        "markdown"
    };
    existing.deleted_at.is_none()
        && existing.format == want_fmt
        && existing.title == imported.title
        && existing.body == imported.body
        && existing.tags_list() == imported.meta.tags
        && existing.pinned == imported.meta.pinned
        && existing.archived == imported.meta.archived
        && existing.auto_extract_tasks == imported.meta.auto_extract_tasks
        && existing.project_id == imported.meta.project_id
        && existing.task_id == imported.meta.task_id
        && existing.time_entry_id == imported.meta.time_entry_id
        && existing.parent_note_id == imported.meta.parent_note_id
}

fn history_timestamp(ms: u64) -> NaiveDateTime {
    DateTime::from_timestamp_millis(ms as i64)
        .map(|dt| dt.naive_utc())
        .unwrap_or_else(|| Utc::now().naive_utc())
}

async fn insert_history_revisions<C: ConnectionTrait>(
    db: &C,
    org: Id,
    author: Id,
    note_id: Id,
    title: &str,
    history: &[RawHistoryItem],
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    if history.is_empty() {
        return Ok(());
    }
    let existing_summaries: HashSet<String> = note_revisions::Entity::find()
        .filter(
            Condition::all()
                .add(note_revisions::Column::OrganizationId.eq(org))
                .add(note_revisions::Column::NoteId.eq(note_id)),
        )
        .all(db)
        .await?
        .into_iter()
        .filter_map(|r| r.summary)
        .collect();

    for item in history {
        let rev_summary = format!("quiet-md history: {}", item.name);
        if existing_summaries.contains(&rev_summary) {
            summary.skipped_existing += 1;
            continue;
        }
        let Ok(raw_text) = std::str::from_utf8(&item.bytes) else {
            continue;
        };
        let body = match parse_doc_content(&item.name, raw_text, title) {
            Ok((_, _, b)) => b,
            Err(_) => continue,
        };
        let ts = Some(history_timestamp(item.ms));
        note_revisions::ActiveModel {
            id: Set(deterministic_id(
                org,
                "quiet_md:rev",
                &format!("{note_id}:{}", item.name),
            )),
            note_id: Set(note_id),
            organization_id: Set(org),
            author_id: Set(author),
            body: Set(body),
            summary: Set(Some(rev_summary)),
            created_at: Set(ts),
            updated_at: Set(ts),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(None),
            last_device_id: Set(None),
        }
        .insert(db)
        .await?;
        summary.note_revisions_created += 1;
    }
    Ok(())
}

async fn persist_docs(
    db: &DatabaseConnection,
    docs: Vec<ParsedQuietDoc>,
    opts: &ImportOptions,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let org = opts.organization_id;
    let author = opts.actor_user_id;

    if opts.dry_run {
        let tx = db.begin().await?;
        for doc in &docs {
            let note_id = doc.imported.meta.id.unwrap_or_else(Uuid::new_v4);
            let existing = notes::Entity::find_by_id(note_id)
                .filter(notes::Column::OrganizationId.eq(org))
                .one(&tx)
                .await?;
            match existing {
                Some(ref m) if m.deleted_at.is_some() => {
                    summary.skipped_existing += 1;
                    continue;
                }
                Some(ref m) if note_unchanged(m, &doc.imported, doc.is_folder, doc.is_docxml) => {
                    summary.skipped_existing += 1;
                }
                Some(m) => {
                    let want_fmt = if doc.is_folder {
                        "folder"
                    } else if doc.is_docxml {
                        "docxml"
                    } else {
                        "markdown"
                    };
                    let mut am: notes::ActiveModel = m.clone().into();
                    am.title = Set(doc.imported.title.clone());
                    am.format = Set(want_fmt.into());
                    am.body = Set(doc.imported.body.clone());
                    am.body_plain =
                        Set(engine::plain_text(&doc.imported.body, &doc.imported.title));
                    am.parent_note_id = Set(doc.imported.meta.parent_note_id);
                    am.deleted_at = Set(None);
                    am.update(&tx).await?;
                    if m.body != doc.imported.body {
                        summary.note_revisions_created += 1;
                    }
                }
                None => {
                    let now = Some(Utc::now().naive_utc());
                    let want_fmt = if doc.is_folder {
                        "folder"
                    } else if doc.is_docxml {
                        "docxml"
                    } else {
                        "markdown"
                    };
                    notes::ActiveModel {
                        id: Set(note_id),
                        organization_id: Set(org),
                        author_id: Set(author),
                        visibility: Set(doc.imported.meta.visibility.clone()),
                        title: Set(doc.imported.title.clone()),
                        slug: Set(Some(slugify(&doc.imported.title))),
                        format: Set(want_fmt.into()),
                        body: Set(doc.imported.body.clone()),
                        body_plain: Set(engine::plain_text(
                            &doc.imported.body,
                            &doc.imported.title,
                        )),
                        project_id: Set(doc.imported.meta.project_id),
                        task_id: Set(doc.imported.meta.task_id),
                        time_entry_id: Set(doc.imported.meta.time_entry_id),
                        parent_note_id: Set(doc.imported.meta.parent_note_id),
                        pinned: Set(doc.imported.meta.pinned),
                        archived: Set(doc.imported.meta.archived),
                        tags: Set(serde_json::json!(doc.imported.meta.tags)),
                        auto_extract_tasks: Set(doc.imported.meta.auto_extract_tasks),
                        created_at: Set(now),
                        updated_at: Set(now),
                        sync_seq: Set(0),
                        sync_version: Set(1),
                        deleted_at: Set(None),
                        last_modified_by: Set(None),
                        last_device_id: Set(None),
                    }
                    .insert(&tx)
                    .await?;
                    summary.notes_created += 1;
                    summary.note_revisions_created += 1;
                }
            }
            if !doc.is_folder {
                insert_history_revisions(
                    &tx,
                    org,
                    author,
                    note_id,
                    &doc.imported.title,
                    &doc.history,
                    summary,
                )
                .await?;
            }
        }
        tx.rollback().await?;
        return Ok(());
    }

    let tx = db.begin().await?;
    let mut touched: Vec<(Id, &str, &str)> = Vec::new();
    let mut any_changed = false;
    let mut seen_ids = std::collections::HashSet::new();
    for doc in &docs {
        let note_id = doc.imported.meta.id.unwrap_or_else(Uuid::new_v4);
        if !seen_ids.insert(note_id) {
            continue;
        }
        let existing = notes::Entity::find_by_id(note_id)
            .filter(notes::Column::OrganizationId.eq(org))
            .one(&tx)
            .await?;

        let want_fmt = if doc.is_folder {
            "folder"
        } else if doc.is_docxml {
            "docxml"
        } else {
            "markdown"
        };
        let saved_id = match existing {
            Some(ref m) if m.deleted_at.is_some() => {
                summary.skipped_existing += 1;
                continue;
            }
            Some(ref m) if note_unchanged(m, &doc.imported, doc.is_folder, doc.is_docxml) => {
                summary.skipped_existing += 1;
                m.id
            }
            Some(m) => {
                any_changed = true;
                let body_changed = m.body != doc.imported.body;
                let updated =
                    NotesService::upsert_imported_note_tx(&tx, &doc.imported, org, author).await?;
                if updated.parent_note_id != doc.imported.meta.parent_note_id
                    || updated.format != want_fmt
                {
                    let mut am: notes::ActiveModel = updated.into();
                    am.parent_note_id = Set(doc.imported.meta.parent_note_id);
                    am.format = Set(want_fmt.into());
                    am.update(&tx).await?;
                }
                if body_changed {
                    summary.note_revisions_created += 1;
                }
                note_id
            }
            None => {
                any_changed = true;
                let created =
                    NotesService::upsert_imported_note_tx(&tx, &doc.imported, org, author).await?;
                if created.format != want_fmt {
                    let mut am: notes::ActiveModel = created.clone().into();
                    am.format = Set(want_fmt.into());
                    am.update(&tx).await?;
                }
                summary.notes_created += 1;
                summary.note_revisions_created += 1;
                created.id
            }
        };

        if !doc.is_folder {
            insert_history_revisions(
                &tx,
                org,
                author,
                saved_id,
                &doc.imported.title,
                &doc.history,
                summary,
            )
            .await?;
            touched.push((
                saved_id,
                doc.imported.title.as_str(),
                doc.imported.body.as_str(),
            ));
        }
    }

    // Refresh [[wiki-links]] inside the same transaction so partial failure rolls back cleanly.
    if any_changed && !touched.is_empty() {
        let _ = NotesService::refresh_note_links_batch_tx(&tx, org, &touched).await?;
    }
    tx.commit().await?;

    Ok(())
}
