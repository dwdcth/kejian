//! SiYuan notebook importer (`.sy` directory or exported ZIP guarded by [`crate::zip_safe`]).
//!
//! - Uses `kejian_notes::fdl_core::siyuan::markdown_text` for kramdown IAL / `#tag#` / embed SQL
//!   cleanup on Markdown content, paired with a full Lute AST JSON block-tree walker for `.sy`
//!   files.
//! - Converts block references `((block-id "anchor"))`, `NodeBlockRef`, and `block-ref`
//!   `NodeTextMark` nodes into `[[anchor]]` wiki-links.
//! - Preserves notebook/document hierarchy (`parent_note_id`) and document `ial` (`Properties`).
//! - Skips symlinks when walking directories, supports `dry_run` rollback and idempotent re-import.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::Utc;
use regex::Regex;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
    TransactionTrait,
};
use serde_json::Value;
use kejian_core::{Id, KejianError, KejianResult};
use kejian_notes::entities::notes;
use kejian_notes::fs_sync::{ImportedNote, NoteFrontMatter, slugify};
use kejian_notes::{NotesService, engine, fdl_core};
use uuid::Uuid;

use crate::contracts::{ImportKind, ImportOptions, ImportSummary};
use crate::util::deterministic_id;
use crate::zip_safe::{self, MAX_SINGLE_ENTRY_BYTES};

static SY_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\(\((?:(\d{14}-[a-z0-9]{7})(?:\s+(?:"([^"\n]*)"|'([^'\n]*)'))?|([A-Za-z0-9-]+)\s+(?:"([^"\n]*)"|'([^'\n]*)'))\)\)"#,
    )
    .unwrap()
});

struct RawSyDoc {
    rel_path: String,
    stem_path: String,
    doc_key: String,
    notebook_prefix: String,
    is_markdown: bool,
    json: Option<Value>,
    md_text: Option<String>,
    title: String,
}

struct PreparedNote {
    imported: ImportedNote,
    is_folder: bool,
}

/// Import a SiYuan export ZIP supplied as raw bytes (strictly guarded by `zip_safe`).
pub async fn import_bytes(
    db: &DatabaseConnection,
    bytes: &[u8],
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("SiYuan ZIP 数据为空".into()));
    }
    let entries = zip_safe::read_zip_entries(bytes)?;
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for entry in entries {
        files.insert(entry.name, entry.bytes);
    }
    let mut summary = ImportSummary::new(ImportKind::Siyuan, opts.dry_run);
    let prepared = build_notes_from_files(&files, opts.organization_id, &mut summary);
    persist_notes(db, prepared, opts, &mut summary).await?;
    Ok(summary)
}

/// Import a SiYuan notebook directory or `.sy.zip` file from disk (skipping symlinks).
pub async fn import_path(
    db: &DatabaseConnection,
    path: &Path,
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if path.is_symlink() {
        return Err(KejianError::BadRequest("SiYuan 导入路径禁止符号链接".into()));
    }
    if path.is_file() {
        let bytes = read_bounded_file(path, MAX_SINGLE_ENTRY_BYTES)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(ext.as_deref(), Some("sy" | "md")) {
            let mut summary = ImportSummary::new(ImportKind::Siyuan, opts.dry_run);
            let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            let key = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "note.md".to_string());
            files.insert(key, bytes);
            let prepared = build_notes_from_files(&files, opts.organization_id, &mut summary);
            persist_notes(db, prepared, opts, &mut summary).await?;
            return Ok(summary);
        }
        return import_bytes(db, &bytes, opts).await;
    }
    if !path.is_dir() {
        return Err(KejianError::BadRequest(format!(
            "SiYuan 路径不存在或不是目录：{}",
            path.display()
        )));
    }

    let mut summary = ImportSummary::new(ImportKind::Siyuan, opts.dry_run);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    walk_siyuan_dir(path, path, &mut files, &mut summary)?;
    let prepared = build_notes_from_files(&files, opts.organization_id, &mut summary);
    persist_notes(db, prepared, opts, &mut summary).await?;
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

fn walk_siyuan_dir(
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
            if name == "assets" || name == "storage" || name == "history" || name == "temp" {
                continue;
            }
            if name == ".siyuan" {
                let conf = path.join("conf.json");
                if let Ok(meta) = std::fs::symlink_metadata(&conf)
                    && !meta.file_type().is_symlink()
                    && meta.file_type().is_file()
                    && let Ok(bytes) = read_bounded_file(&conf, MAX_SINGLE_ENTRY_BYTES)
                {
                    files.insert(format!("{rel}/conf.json"), bytes);
                }
                continue;
            }
            if name.starts_with('.') {
                continue;
            }
            walk_siyuan_dir(root, &path, files, summary)?;
            continue;
        }

        if !ft.is_file() {
            continue;
        }

        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".sy") || lower.ends_with(".md") {
            match read_bounded_file(&path, MAX_SINGLE_ENTRY_BYTES) {
                Ok(bytes) => {
                    files.insert(rel, bytes);
                }
                Err(err) => {
                    summary.warnings.push(format!("跳过文件 {rel}：{err}"));
                }
            }
        }
    }
    Ok(())
}

fn is_siyuan_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 22
        && b[14] == b'-'
        && b[..14].iter().all(u8::is_ascii_digit)
        && b[15..]
            .iter()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
}

fn node_type(n: &Value) -> &str {
    n["Type"].as_str().unwrap_or_default()
}

fn node_str<'a>(n: &'a Value, key: &str) -> &'a str {
    n[key].as_str().unwrap_or_default()
}

fn node_prop<'a>(n: &'a Value, key: &str) -> &'a str {
    n["Properties"][key].as_str().unwrap_or_default()
}

fn node_children(n: &Value) -> &[Value] {
    n["Children"].as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn node_child<'a>(n: &'a Value, ty: &str) -> Option<&'a Value> {
    node_children(n).iter().find(|k| node_type(k) == ty)
}

fn is_syntax_node(ty: &str) -> bool {
    ty.contains("Marker")
        || ty.contains("IAL")
        || matches!(
            ty,
            "NodeOpenBrace"
                | "NodeCloseBrace"
                | "NodeOpenBracket"
                | "NodeCloseBracket"
                | "NodeOpenParen"
                | "NodeCloseParen"
                | "NodeBang"
                | "NodeLess"
                | "NodeGreater"
        )
}

/// Minimal dependency-free standard base64 decoder (for SiYuan `CodeBlockInfo`).
fn decode_base64(input: &str) -> Option<String> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Some(String::new());
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let mut iter = cleaned.chunks_exact(4);
    for chunk in &mut iter {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    if !iter.remainder().is_empty() {
        return None;
    }
    String::from_utf8(out).ok()
}

/// Extract SiYuan notebook names from `<prefix>/.siyuan/conf.json`.
fn parse_notebook_names(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for (rel, bytes) in files {
        let prefix = if rel == ".siyuan/conf.json" {
            String::new()
        } else if let Some(p) = rel.strip_suffix("/.siyuan/conf.json") {
            p.to_string()
        } else {
            continue;
        };
        if let Ok(val) = serde_json::from_slice::<Value>(bytes)
            && let Some(name) = val["name"].as_str().map(str::trim).filter(|s| !s.is_empty())
        {
            names.insert(prefix, name.to_string());
        }
    }
    names
}

fn stem_without_ext(rel: &str) -> String {
    rel.strip_suffix(".sy")
        .or_else(|| rel.strip_suffix(".SY"))
        .or_else(|| rel.strip_suffix(".md"))
        .or_else(|| rel.strip_suffix(".MD"))
        .unwrap_or(rel)
        .to_string()
}

fn file_stem_name(rel: &str) -> String {
    let fname = rel.rsplit_once('/').map_or(rel, |(_, f)| f);
    Path::new(fname)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名文档".into())
}

fn build_notes_from_files(
    files: &BTreeMap<String, Vec<u8>>,
    org: Id,
    summary: &mut ImportSummary,
) -> Vec<PreparedNote> {
    let notebooks = parse_notebook_names(files);
    let mut raw_docs: Vec<RawSyDoc> = Vec::new();
    let mut id_titles: HashMap<String, String> = HashMap::new();

    for (rel, bytes) in files {
        if rel.contains("/.siyuan/") || rel.starts_with(".siyuan/") {
            continue;
        }
        let lower = rel.to_ascii_lowercase();
        let is_sy = lower.ends_with(".sy");
        let is_md = lower.ends_with(".md");
        if !is_sy && !is_md {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            summary.warnings.push(format!("跳过非 UTF-8 文件：{rel}"));
            continue;
        };

        let stem_path = stem_without_ext(rel);
        let stem_name = file_stem_name(rel);
        let nb_prefix = notebooks
            .keys()
            .filter(|p| p.is_empty() || rel.starts_with(&format!("{p}/")))
            .max_by_key(|p| p.len())
            .cloned()
            .unwrap_or_default();

        if is_sy {
            let Ok(json) = serde_json::from_str::<Value>(text) else {
                summary.warnings.push(format!("解析 SiYuan .sy JSON 失败：{rel}"));
                continue;
            };
            if node_type(&json) != "NodeDocument" {
                summary
                    .warnings
                    .push(format!("跳过非 NodeDocument 的 .sy 文件：{rel}"));
                continue;
            }
            let sy_id = if is_siyuan_id(&stem_name) {
                stem_name.clone()
            } else {
                let raw_id = node_str(&json, "ID");
                if !raw_id.is_empty() {
                    raw_id.to_string()
                } else {
                    stem_path.clone()
                }
            };
            let title = Some(node_prop(&json, "title").trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| stem_name.clone());
            id_titles.insert(sy_id.clone(), title.clone());
            // Also index root document ID if distinct from filename stem.
            let root_id = node_str(&json, "ID");
            if !root_id.is_empty() {
                id_titles.entry(root_id.to_string()).or_insert_with(|| title.clone());
            }
            // Index heading text by block id for nicer wiki-link fallbacks.
            index_block_titles(&json, &title, &mut id_titles);

            raw_docs.push(RawSyDoc {
                rel_path: rel.clone(),
                stem_path,
                doc_key: sy_id,
                notebook_prefix: nb_prefix,
                is_markdown: false,
                json: Some(json),
                md_text: None,
                title,
            });
        } else {
            let doc_key = if is_siyuan_id(&stem_name) {
                stem_name.clone()
            } else {
                stem_path.clone()
            };
            let title = stem_name;
            id_titles.insert(doc_key.clone(), title.clone());
            raw_docs.push(RawSyDoc {
                rel_path: rel.clone(),
                stem_path,
                doc_key,
                notebook_prefix: nb_prefix,
                is_markdown: true,
                json: None,
                md_text: Some(text.to_string()),
                title,
            });
        }
    }

    // Sort shallower documents before their nested child docs.
    raw_docs.sort_by_key(|d| (d.stem_path.matches('/').count(), d.rel_path.clone()));

    let mut stem_to_uuid: HashMap<String, Uuid> = HashMap::new();
    for doc in &raw_docs {
        let uuid = deterministic_id(org, "siyuan", &doc.doc_key);
        stem_to_uuid.insert(doc.stem_path.clone(), uuid);
    }

    // Create notebook folder notes when notebook metadata names a subfolder.
    let mut folder_ids: HashMap<String, Uuid> = HashMap::new();
    let mut prepared = Vec::new();
    for (prefix, nb_name) in &notebooks {
        let has_docs = raw_docs.iter().any(|d| &d.notebook_prefix == prefix);
        if !has_docs {
            continue;
        }
        let key = if prefix.is_empty() {
            format!("nb:{nb_name}")
        } else {
            format!("nb:{prefix}")
        };
        let fid = deterministic_id(org, "siyuan:notebook", &key);
        folder_ids.insert(prefix.clone(), fid);
        prepared.push(PreparedNote {
            imported: ImportedNote {
                meta: NoteFrontMatter {
                    id: Some(fid),
                    title: Some(nb_name.clone()),
                    visibility: "private".into(),
                    auto_extract_tasks: false,
                    ..Default::default()
                },
                title: nb_name.clone(),
                body: String::new(),
                file: PathBuf::from(prefix),
            },
            is_folder: true,
        });
    }

    for doc in raw_docs {
        let note_id = stem_to_uuid[&doc.stem_path];
        let parent_dir = doc
            .stem_path
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        let parent_note_id = stem_to_uuid
            .get(&parent_dir)
            .copied()
            .or_else(|| folder_ids.get(&doc.notebook_prefix).copied());

        let (body, tags) = if doc.is_markdown {
            let raw = doc.md_text.as_deref().unwrap_or("");
            let converted = convert_markdown_refs_and_ial(raw, &id_titles);
            (converted, Vec::new())
        } else if let Some(ref tree) = doc.json {
            let (mut body, tags, extra_attrs) = render_sy_document(tree, &id_titles);
            if !extra_attrs.is_empty() {
                if !body.is_empty() && !body.ends_with("\n\n") {
                    if !body.ends_with('\n') {
                        body.push('\n');
                    }
                    body.push('\n');
                }
                body.push_str("## 属性\n\n| 属性 | 值 |\n| --- | --- |\n");
                for (k, v) in extra_attrs {
                    let safe_v = v.replace('|', "\\|").replace('\n', " ");
                    body.push_str(&format!("| {k} | {safe_v} |\n"));
                }
            }
            (body, tags)
        } else {
            (String::new(), Vec::new())
        };

        prepared.push(PreparedNote {
            imported: ImportedNote {
                meta: NoteFrontMatter {
                    id: Some(note_id),
                    title: Some(doc.title.clone()),
                    visibility: "private".into(),
                    tags,
                    parent_note_id,
                    auto_extract_tasks: true,
                    ..Default::default()
                },
                title: doc.title,
                body,
                file: PathBuf::from(&doc.rel_path),
            },
            is_folder: false,
        });
    }

    prepared
}

fn index_block_titles(node: &Value, doc_title: &str, out: &mut HashMap<String, String>) {
    let id = node_str(node, "ID");
    if !id.is_empty() {
        let label = match node_type(node) {
            "NodeHeading" => {
                let h = extract_plain(node).trim().to_string();
                if h.is_empty() {
                    doc_title.to_string()
                } else {
                    h
                }
            }
            _ => doc_title.to_string(),
        };
        out.entry(id.to_string()).or_insert(label);
    }
    for child in node_children(node) {
        index_block_titles(child, doc_title, out);
    }
}

/// Convert `((block-id "anchor"))` -> `[[anchor]]` outside code fences/spans, then run
/// `fdl_core::siyuan::markdown_text` to strip kramdown IAL and normalize `#tag#` & embeds.
pub fn convert_markdown_refs_and_ial(text: &str, id_titles: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<String> = None;

    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let trimmed = body.trim_start();
        if let Some(ref f) = fence {
            let marker = f.chars().next().unwrap_or('`');
            if trimmed.starts_with(f.as_str())
                && trimmed.trim_start_matches(marker).trim().is_empty()
            {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let ch = trimmed.chars().next().unwrap_or('`');
            fence = Some(trimmed.chars().take_while(|&c| c == ch).collect());
            out.push_str(line);
            continue;
        }
        let rewritten = rewrite_outside_code_spans(body, |segment| {
            SY_REF_RE
                .replace_all(segment, |caps: &regex::Captures| {
                    let target_id = caps
                        .get(1)
                        .or_else(|| caps.get(4))
                        .map_or("", |m| m.as_str());
                    let anchor = caps
                        .get(2)
                        .or_else(|| caps.get(3))
                        .or_else(|| caps.get(5))
                        .or_else(|| caps.get(6))
                        .map(|m| m.as_str())
                        .filter(|s| !s.is_empty());
                    let label = anchor
                        .or_else(|| id_titles.get(target_id).map(String::as_str))
                        .unwrap_or(target_id);
                    format!("[[{label}]]")
                })
                .into_owned()
        });
        out.push_str(&rewritten);
        out.push_str(&line[body.len()..]);
    }

    fdl_core::siyuan::markdown_text(&out).unwrap_or(out)
}

fn rewrite_outside_code_spans(line: &str, f: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find('`') {
        out.push_str(&f(&rest[..i]));
        let ticks = rest[i..].chars().take_while(|&c| c == '`').count();
        let after = &rest[i + ticks..];
        let closer = "`".repeat(ticks);
        match after.find(&closer) {
            Some(j) => {
                out.push_str(&rest[i..i + ticks + j + ticks]);
                rest = &after[j + ticks..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(&f(rest));
    out
}

fn extract_plain(node: &Value) -> String {
    let mut out = String::new();
    fn walk(n: &Value, out: &mut String) {
        match node_type(n) {
            "NodeTextMark" => {
                let types = node_str(n, "TextMarkType");
                if types.split_whitespace().any(|t| t == "inline-math") {
                    out.push_str(node_str(n, "TextMarkInlineMathContent"));
                } else {
                    out.push_str(node_str(n, "TextMarkTextContent"));
                }
            }
            "NodeBr" | "NodeHardBreak" => out.push('\n'),
            ty if is_syntax_node(ty) => {}
            _ => {
                if node_children(n).is_empty() {
                    out.push_str(node_str(n, "Data"));
                } else {
                    for child in node_children(n) {
                        walk(child, out);
                    }
                }
            }
        }
    }
    walk(node, &mut out);
    out.replace('\u{200b}', "")
}

/// Render a `NodeDocument` Lute JSON tree into `(markdown_body, tags, extra_ial_attributes)`.
fn render_sy_document(
    doc: &Value,
    id_titles: &HashMap<String, String>,
) -> (String, Vec<String>, Vec<(String, String)>) {
    let mut tags = Vec::new();
    let mut extra_attrs = Vec::new();

    if let Some(props) = doc["Properties"].as_object() {
        let mut keys: Vec<&String> = props.keys().collect();
        keys.sort();
        for key in keys {
            let Some(val) = props[key].as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            match key.as_str() {
                "id" | "title" | "updated" | "created" | "scroll" | "fold" | "icon"
                | "title-img" | "type" => {}
                "tags" => {
                    for tag in val.split(',') {
                        let t = tag.trim().trim_matches('#').trim();
                        if !t.is_empty() && !tags.iter().any(|x| x == t) {
                            tags.push(t.to_string());
                        }
                    }
                }
                k if k.starts_with("custom-sy-")
                    || k.starts_with("custom-riff-")
                    || k.starts_with("custom-dailynote-")
                    || k == "custom-avs" => {}
                k => {
                    extra_attrs.push((k.to_string(), val.to_string()));
                }
            }
        }
    }

    let mut blocks = Vec::new();
    render_blocks(node_children(doc), id_titles, 0, &mut blocks);
    let body = blocks.join("\n\n").trim_end().to_string();
    (body, tags, extra_attrs)
}

fn render_blocks(
    nodes: &[Value],
    id_titles: &HashMap<String, String>,
    list_depth: usize,
    out: &mut Vec<String>,
) {
    for node in nodes {
        match node_type(node) {
            "NodeHeading" => {
                let level = node["HeadingLevel"].as_u64().unwrap_or(1).clamp(1, 6) as usize;
                let text = render_inlines(node_children(node), id_titles);
                let rewritten = convert_markdown_refs_and_ial(&text, id_titles);
                let hashes = "#".repeat(level);
                out.push(format!("{hashes} {}", rewritten.trim()));
            }
            "NodeParagraph" => {
                let text = render_inlines(node_children(node), id_titles);
                let rewritten = convert_markdown_refs_and_ial(&text, id_titles);
                let trimmed = rewritten.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            "NodeList" => {
                let md = render_list(node, id_titles, list_depth);
                if !md.is_empty() {
                    out.push(md);
                }
            }
            "NodeBlockquote" => {
                let mut inner = Vec::new();
                render_blocks(node_children(node), id_titles, 0, &mut inner);
                let quoted = inner
                    .join("\n\n")
                    .lines()
                    .map(|l| {
                        if l.is_empty() {
                            ">".to_string()
                        } else {
                            format!("> {l}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !quoted.is_empty() {
                    out.push(quoted);
                }
            }
            "NodeCallout" => {
                let callout_type = node_str(node, "CalloutType");
                let callout_title = node_str(node, "CalloutTitle").trim();
                let mut inner = Vec::new();
                render_blocks(node_children(node), id_titles, 0, &mut inner);
                let header = if !callout_title.is_empty() {
                    format!("> [!{}] {callout_title}", callout_type.to_ascii_uppercase())
                } else if !callout_type.is_empty() {
                    format!("> [!{}]", callout_type.to_ascii_uppercase())
                } else {
                    "> [!NOTE]".to_string()
                };
                let mut lines = vec![header];
                for line in inner.join("\n\n").lines() {
                    lines.push(if line.is_empty() {
                        ">".into()
                    } else {
                        format!("> {line}")
                    });
                }
                out.push(lines.join("\n"));
            }
            "NodeCodeBlock" => {
                let raw_info = Some(node_str(node, "CodeBlockInfo"))
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        node_child(node, "NodeCodeBlockFenceInfoMarker")
                            .map(|m| node_str(m, "CodeBlockInfo"))
                    })
                    .unwrap_or_default();
                let decoded_info = decode_base64(raw_info).unwrap_or_else(|| raw_info.to_string());
                let lang = decoded_info.split_whitespace().next().unwrap_or("");
                let code = node_child(node, "NodeCodeBlockCode")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default()
                    .trim_end_matches('\n');
                out.push(format!("```{lang}\n{code}\n```"));
            }
            "NodeMathBlock" => {
                let math = node_child(node, "NodeMathBlockContent")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default()
                    .trim();
                out.push(format!("$$\n{math}\n$$"));
            }
            "NodeTable" => {
                let md = render_table(node, id_titles);
                if !md.is_empty() {
                    out.push(md);
                }
            }
            "NodeThematicBreak" => {
                out.push("---".to_string());
            }
            "NodeSuperBlock" => {
                let inner: Vec<Value> = node_children(node)
                    .iter()
                    .filter(|k| !is_syntax_node(node_type(k)))
                    .cloned()
                    .collect();
                render_blocks(&inner, id_titles, list_depth, out);
            }
            "NodeBlockQueryEmbed" => {
                let script = node_child(node, "NodeBlockQueryEmbedScript")
                    .map(|s| node_str(s, "Data"))
                    .unwrap_or_else(|| node_str(node, "Data"))
                    .trim();
                if !script.is_empty() {
                    out.push(format!("```sql\n{script}\n```"));
                }
            }
            "NodeHTMLBlock" | "NodeYamlFrontMatter" => {
                let raw = node_str(node, "Data").trim();
                if !raw.is_empty() {
                    out.push(raw.to_string());
                }
            }
            ty if is_syntax_node(ty) => {}
            _ => {
                if !node_children(node).is_empty() {
                    render_blocks(node_children(node), id_titles, list_depth, out);
                } else {
                    let data = node_str(node, "Data").trim();
                    if !data.is_empty() {
                        out.push(convert_markdown_refs_and_ial(data, id_titles));
                    }
                }
            }
        }
    }
}

fn render_list(list: &Value, id_titles: &HashMap<String, String>, depth: usize) -> String {
    let start = list["ListData"]["Start"].as_u64().unwrap_or(1);
    let mut lines = Vec::new();
    let indent = "  ".repeat(depth);
    let mut ord_idx = start;

    for item in node_children(list) {
        if node_type(item) != "NodeListItem" {
            continue;
        }
        let typ = item["ListData"]["Typ"]
            .as_i64()
            .or_else(|| list["ListData"]["Typ"].as_i64())
            .unwrap_or(0);
        let prefix = match typ {
            1 => {
                let p = format!("{ord_idx}. ");
                ord_idx += 1;
                p
            }
            3 => {
                let done = node_children(item).iter().any(|k| {
                    node_type(k) == "NodeTaskListItemMarker"
                        && k["TaskListItemChecked"].as_bool() == Some(true)
                });
                if done { "- [x] " } else { "- [ ] " }.to_string()
            }
            _ => "- ".to_string(),
        };

        let body_nodes: Vec<&Value> = node_children(item)
            .iter()
            .filter(|k| !is_syntax_node(node_type(k)))
            .collect();
        if let Some(first) = body_nodes.first() {
            let first_text = if node_type(first) == "NodeParagraph" {
                let t = render_inlines(node_children(first), id_titles);
                convert_markdown_refs_and_ial(&t, id_titles)
            } else {
                String::new()
            };
            let rest_start = usize::from(node_type(first) == "NodeParagraph");
            if !first_text.is_empty() || rest_start == 1 {
                lines.push(format!("{indent}{prefix}{}", first_text.trim()));
            }
            for child in &body_nodes[rest_start..] {
                if node_type(child) == "NodeList" {
                    let sub = render_list(child, id_titles, depth + 1);
                    if !sub.is_empty() {
                        lines.push(sub);
                    }
                } else {
                    let mut sub_blocks = Vec::new();
                    render_blocks(std::slice::from_ref(*child), id_titles, depth + 1, &mut sub_blocks);
                    for block in sub_blocks {
                        for l in block.lines() {
                            lines.push(format!("{indent}  {l}"));
                        }
                    }
                }
            }
        }
    }
    lines.join("\n")
}

fn render_table(table: &Value, id_titles: &HashMap<String, String>) -> String {
    let mut header_rows: Vec<Vec<String>> = Vec::new();
    let mut body_rows: Vec<Vec<String>> = Vec::new();

    let extract_row = |row: &Value| -> Vec<String> {
        node_children(row)
            .iter()
            .filter(|c| node_type(c) == "NodeTableCell")
            .map(|cell| {
                let t = render_inlines(node_children(cell), id_titles);
                convert_markdown_refs_and_ial(&t, id_titles)
                    .trim()
                    .replace('|', "\\|")
                    .replace('\n', " ")
            })
            .collect()
    };

    for child in node_children(table) {
        match node_type(child) {
            "NodeTableHead" => {
                for r in node_children(child) {
                    if node_type(r) == "NodeTableRow" {
                        header_rows.push(extract_row(r));
                    }
                }
            }
            "NodeTableRow" => {
                body_rows.push(extract_row(child));
            }
            _ => {}
        }
    }

    let mut all_rows = Vec::new();
    if let Some(first_hdr) = header_rows.first() {
        all_rows.push(first_hdr.clone());
        all_rows.extend(header_rows.into_iter().skip(1));
        all_rows.extend(body_rows);
    } else if !body_rows.is_empty() {
        all_rows = body_rows;
    } else {
        return String::new();
    }

    let cols = all_rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let fmt_row = |row: &[String]| -> String {
        let mut padded = Vec::with_capacity(cols);
        for i in 0..cols {
            padded.push(row.get(i).map(String::as_str).unwrap_or(""));
        }
        format!("| {} |", padded.join(" | "))
    };
    let sep = format!("| {} |", vec!["---"; cols].join(" | "));
    let mut lines = vec![fmt_row(&all_rows[0]), sep];
    for row in &all_rows[1..] {
        lines.push(fmt_row(row));
    }
    lines.join("\n")
}

fn render_inlines(nodes: &[Value], id_titles: &HashMap<String, String>) -> String {
    let mut out = String::new();
    for node in nodes {
        match node_type(node) {
            "NodeText" => {
                out.push_str(&node_str(node, "Data").replace('\u{200b}', ""));
            }
            "NodeTextMark" => {
                out.push_str(&render_text_mark(node, id_titles));
            }
            "NodeStrong" => {
                out.push_str(&format!(
                    "**{}**",
                    render_inlines(node_children(node), id_titles)
                ));
            }
            "NodeEmphasis" => {
                out.push_str(&format!(
                    "*{}*",
                    render_inlines(node_children(node), id_titles)
                ));
            }
            "NodeStrikethrough" => {
                out.push_str(&format!(
                    "~~{}~~",
                    render_inlines(node_children(node), id_titles)
                ));
            }
            "NodeCodeSpan" => {
                let code = node_child(node, "NodeCodeSpanContent")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                out.push_str(&format!("`{code}`"));
            }
            "NodeInlineMath" => {
                let math = node_child(node, "NodeInlineMathContent")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                out.push_str(&format!("${math}$"));
            }
            "NodeTag" => {
                out.push_str(&format!("#{}", extract_plain(node)));
            }
            "NodeLink" => {
                let href = node_child(node, "NodeLinkDest")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let label = node_child(node, "NodeLinkText")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or(href);
                out.push_str(&format!("[{label}]({href})"));
            }
            "NodeImage" => {
                let dest = node_child(node, "NodeLinkDest")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let alt = node_child(node, "NodeLinkText")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                out.push_str(&format!("![{alt}]({dest})"));
            }
            "NodeBlockRef" => {
                let ref_id = node_child(node, "NodeBlockRefID")
                    .map(|c| node_str(c, "Data"))
                    .unwrap_or_default();
                let anchor = node_child(node, "NodeBlockRefText")
                    .or_else(|| node_child(node, "NodeBlockRefDynText"))
                    .map(extract_plain)
                    .filter(|s| !s.is_empty());
                let target = anchor
                    .or_else(|| id_titles.get(ref_id).cloned())
                    .unwrap_or_else(|| ref_id.to_string());
                out.push_str(&format!("[[{target}]]"));
            }
            "NodeSoftBreak" | "NodeHardBreak" | "NodeBr" => {
                out.push('\n');
            }
            ty if is_syntax_node(ty) => {}
            _ => {
                if node_children(node).is_empty() {
                    out.push_str(&node_str(node, "Data").replace('\u{200b}', ""));
                } else {
                    out.push_str(&render_inlines(node_children(node), id_titles));
                }
            }
        }
    }
    out
}

fn render_text_mark(node: &Value, id_titles: &HashMap<String, String>) -> String {
    let types: Vec<&str> = node_str(node, "TextMarkType").split_whitespace().collect();
    let has = |t: &str| types.contains(&t);
    let raw_text = node_str(node, "TextMarkTextContent").replace('\u{200b}', "");

    if has("inline-math") {
        let math = node_str(node, "TextMarkInlineMathContent").trim();
        return format!("${math}$");
    }
    if has("block-ref") {
        let ref_id = node_str(node, "TextMarkBlockRefID");
        let label = if !raw_text.is_empty() {
            raw_text.as_str()
        } else {
            id_titles
                .get(ref_id)
                .map(String::as_str)
                .unwrap_or(ref_id)
        };
        return format!("[[{label}]]");
    }
    if has("a") {
        let href = node_str(node, "TextMarkAHref");
        let label = if raw_text.is_empty() { href } else { &raw_text };
        return format!("[{label}]({href})");
    }

    let mut text = if has("tag") {
        format!("#{raw_text}")
    } else {
        raw_text
    };
    if has("code") || has("kbd") {
        text = format!("`{text}`");
    }
    if has("strong") {
        text = format!("**{text}**");
    }
    if has("em") {
        text = format!("*{text}*");
    }
    if has("s") {
        text = format!("~~{text}~~");
    }
    text
}

fn note_unchanged(existing: &notes::Model, imported: &ImportedNote, is_folder: bool) -> bool {
    let want_fmt = if is_folder { "folder" } else { "markdown" };
    existing.deleted_at.is_none()
        && existing.format == want_fmt
        && existing.title == imported.title
        && existing.body == imported.body
        && existing.tags_list() == imported.meta.tags
        && existing.parent_note_id == imported.meta.parent_note_id
}

async fn persist_notes(
    db: &DatabaseConnection,
    docs: Vec<PreparedNote>,
    opts: &ImportOptions,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let org = opts.organization_id;
    let author = opts.actor_user_id;

    if opts.dry_run {
        let tx = db.begin().await?;
        let mut seen_ids = HashSet::new();
        for doc in &docs {
            let note_id = doc.imported.meta.id.unwrap_or_else(Uuid::new_v4);
            if !seen_ids.insert(note_id) {
                continue;
            }
            let existing = notes::Entity::find_by_id(note_id)
                .filter(notes::Column::OrganizationId.eq(org))
                .one(&tx)
                .await?;
            match existing {
                Some(ref m) if note_unchanged(m, &doc.imported, doc.is_folder) => {
                    summary.skipped_existing += 1;
                }
                Some(m) => {
                    let want_fmt = if doc.is_folder { "folder" } else { "markdown" };
                    let mut am: notes::ActiveModel = m.clone().into();
                    am.title = Set(doc.imported.title.clone());
                    am.format = Set(want_fmt.into());
                    am.body = Set(doc.imported.body.clone());
                    am.body_plain =
                        Set(engine::plain_text(&doc.imported.body, &doc.imported.title));
                    am.tags = Set(serde_json::json!(doc.imported.meta.tags));
                    am.parent_note_id = Set(doc.imported.meta.parent_note_id);
                    am.deleted_at = Set(None);
                    am.update(&tx).await?;
                    if m.body != doc.imported.body {
                        summary.note_revisions_created += 1;
                    }
                }
                None => {
                    let now = Some(Utc::now().naive_utc());
                    let want_fmt = if doc.is_folder { "folder" } else { "markdown" };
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
                        project_id: Set(None),
                        task_id: Set(None),
                        time_entry_id: Set(None),
                        parent_note_id: Set(doc.imported.meta.parent_note_id),
                        pinned: Set(false),
                        archived: Set(false),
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
        }
        tx.rollback().await?;
        return Ok(());
    }

    let tx = db.begin().await?;
    let mut touched_ids = Vec::new();
    let mut seen_ids = HashSet::new();

    for doc in &docs {
        let note_id = doc.imported.meta.id.unwrap_or_else(Uuid::new_v4);
        if !seen_ids.insert(note_id) {
            continue;
        }
        let existing = notes::Entity::find_by_id(note_id)
            .filter(notes::Column::OrganizationId.eq(org))
            .one(&tx)
            .await?;

        let saved_id = match existing {
            Some(ref m) if note_unchanged(m, &doc.imported, doc.is_folder) => {
                summary.skipped_existing += 1;
                m.id
            }
            Some(m) => {
                let want_fmt = if doc.is_folder { "folder" } else { "markdown" };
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
                let created =
                    NotesService::upsert_imported_note_tx(&tx, &doc.imported, org, author).await?;
                if doc.is_folder && created.format != "folder" {
                    let mut am: notes::ActiveModel = created.clone().into();
                    am.format = Set("folder".into());
                    am.update(&tx).await?;
                }
                summary.notes_created += 1;
                summary.note_revisions_created += 1;
                created.id
            }
        };
        if !doc.is_folder {
            touched_ids.push(saved_id);
        }
    }

    for id in touched_ids {
        let _ = NotesService::refresh_note_links_tx(&tx, org, id).await?;
    }
    tx.commit().await?;

    Ok(())
}
