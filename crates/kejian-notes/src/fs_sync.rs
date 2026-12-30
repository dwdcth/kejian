//! `.md` 目录导出/导入（SPEC D4：支持导出/导入本地 `.md` 目录）。
//!
//! - 导出：每笔记一个 `<slug>.md`（同名冲突追加 id 前 8 位），YAML
//!   frontmatter 保留 `sjgl_id`/`title`/`visibility`/`tags`/关联 id
//!   （project/task/time_entry/parent）/标记位；正文原样（锚点、附件相对
//!   路径都保留——导出不动 `body` 一个字节）。附件文件本身不复制（一期，
//!   见汇报已知限制）。
//! - 导入：递归扫描目录读 `*.md`（含子目录），frontmatter 用
//!   `fdl_core::markdown::front_matter` 拆分——我们生成的键解析回来，未知
//!   键跳过、缺省取保守默认（`visibility=private`）。
//! - 幂等：导出→导入→导出 内容逐字节一致（frontmatter 不含时间戳）。

use kejian_core::error::{KejianError, KejianResult};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::entities::notes;

/// frontmatter 的受限 YAML 子集（仅我们生成的扁平 `key: value` 与
/// `tags: [a, b]`；解析宽容：未知键/坏值跳过）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NoteFrontMatter {
    pub id: Option<Uuid>,
    pub title: Option<String>,
    /// `private` | `org`（缺省 `private`，保守）。
    pub visibility: String,
    pub tags: Vec<String>,
    pub project_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    pub time_entry_id: Option<Uuid>,
    pub parent_note_id: Option<Uuid>,
    pub pinned: bool,
    pub archived: bool,
    pub auto_extract_tasks: bool,
}

impl NoteFrontMatter {
    pub fn from_model(m: &notes::Model) -> Self {
        Self {
            id: Some(m.id),
            title: Some(m.title.clone()),
            visibility: m.visibility.clone(),
            tags: m.tags_list(),
            project_id: m.project_id,
            task_id: m.task_id,
            time_entry_id: m.time_entry_id,
            parent_note_id: m.parent_note_id,
            pinned: m.pinned,
            archived: m.archived,
            auto_extract_tasks: m.auto_extract_tasks,
        }
    }

    /// 键序固定（往返稳定）。
    pub fn to_yaml(&self) -> String {
        let id = self.id.map(|u| u.to_string()).unwrap_or_else(|| "null".into());
        let title = strip_newlines(&self.title.clone().unwrap_or_default());
        let visibility = strip_newlines(&self.visibility);
        let tags: Vec<String> = self.tags.iter().map(|t| sanitize_tag(t)).collect();
        let tags =
            if tags.is_empty() { "[]".to_string() } else { format!("[{}]", tags.join(", ")) };
        format!(
            "kejian_id: {id}\ntitle: {title}\nvisibility: {visibility}\ntags: {tags}\nproject_id: {}\ntask_id: {}\ntime_entry_id: {}\nparent_note_id: {}\npinned: {}\narchived: {}\nauto_extract_tasks: {}\n",
            opt_uuid(self.project_id),
            opt_uuid(self.task_id),
            opt_uuid(self.time_entry_id),
            opt_uuid(self.parent_note_id),
            self.pinned,
            self.archived,
            self.auto_extract_tasks,
        )
    }

    pub fn parse_yaml(yaml: &str) -> Self {
        let mut fm = Self { visibility: "private".into(), auto_extract_tasks: true, ..Self::default() };
        for line in yaml.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line == "---" {
                continue;
            }
            let Some((k, v)) = line.split_once(':') else { continue };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "kejian_id" | "sjgl_id" => fm.id = v.parse().ok(),
                "title" => fm.title = Some(v.to_string()),
                "visibility" => fm.visibility = v.to_string(),
                "tags" => fm.tags = parse_tags(v),
                "project_id" => fm.project_id = v.parse().ok(),
                "task_id" => fm.task_id = v.parse().ok(),
                "time_entry_id" => fm.time_entry_id = v.parse().ok(),
                "parent_note_id" => fm.parent_note_id = v.parse().ok(),
                "pinned" => fm.pinned = v == "true",
                "archived" => fm.archived = v == "true",
                "auto_extract_tasks" => fm.auto_extract_tasks = v != "false",
                _ => {}
            }
        }
        fm
    }
}

fn opt_uuid(v: Option<Uuid>) -> String {
    v.map(|u| u.to_string()).unwrap_or_else(|| "null".into())
}

fn strip_newlines(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

/// frontmatter tag 数组项：含 `,`/`[`/`]`/`:`/换行符 的 tag 会破坏受限子集，丢弃。
fn sanitize_tag(t: &str) -> String {
    if t.contains(',')
        || t.contains('[')
        || t.contains(']')
        || t.contains(':')
        || t.contains('\r')
        || t.contains('\n')
    {
        String::new()
    } else {
        t.to_string()
    }
}

fn parse_tags(v: &str) -> Vec<String> {
    let inner = v.trim().strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or("");
    inner.split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).collect()
}

/// 标题 → 文件名安全形式：空白与文件系统/D13 特殊字符转 `-`，控制符删，
/// 中文保留；空则 `untitled`；截 60 字符。
pub fn slugify(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_control() {
            continue;
        }
        if c.is_whitespace() || "/\\:*?\"<>|#^".contains(c) {
            out.push('-');
        } else {
            out.push(c);
        }
    }
    let s: String = out.trim_matches('-').to_string();
    if s.is_empty() { "untitled".to_string() } else { s.chars().take(60).collect() }
}

/// 单笔记导出为 Markdown 文本（frontmatter + 空行 + 正文；DocxXML 笔记自动派生干净 Markdown）。
pub fn export_note_md(m: &notes::Model) -> String {
    let fm = NoteFrontMatter::from_model(m);
    let md_body = crate::engine::doc_to_markdown(&m.body, &m.title, m.format_enum());
    format!("---\n{}---\n\n{}", fm.to_yaml(), md_body)
}

/// 导出文件名：`<slug>.md`；同目录冲突时 `<slug>-<id8>.md`。
fn note_filename(m: &notes::Model, used: &mut HashSet<String>) -> String {
    let base = slugify(&m.title);
    let id_string = m.id.to_string();
    let id8 = &id_string[..8];
    let mut name = format!("{base}.md");
    if used.contains(&name) {
        name = format!("{base}-{id8}.md");
    }
    let mut candidate = name.clone();
    let mut n = 2;
    while !used.insert(candidate.clone()) {
        candidate = format!("{base}-{id8}-{n}.md");
        n += 1;
    }
    candidate
}

/// 导出一批笔记到目录（覆盖同名旧文件）。返回写入数。
pub fn export_notes_to_dir(ms: &[notes::Model], dir: &Path) -> KejianResult<usize> {
    std::fs::create_dir_all(dir)?;
    let mut used: HashSet<String> = HashSet::new();
    for m in ms {
        let name = note_filename(m, &mut used);
        std::fs::write(dir.join(name), export_note_md(m))?;
    }
    Ok(ms.len())
}

/// 导入产物：解析好的一条笔记。
#[derive(Clone, Debug)]
pub struct ImportedNote {
    pub meta: NoteFrontMatter,
    pub title: String,
    pub body: String,
    pub file: PathBuf,
}

/// 递归扫描目录导入 `*.md`（子目录按笔记树平铺收集；`parent_note_id` 以
/// frontmatter 为准）。
pub fn import_notes_from_dir(dir: &Path) -> KejianResult<Vec<ImportedNote>> {
    let mut out = Vec::new();
    walk_md_files(dir, &mut out)?;
    // 稳定顺序：按文件路径排序（往返比较不受 read_dir 顺序影响）。
    out.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(out)
}

fn walk_md_files(dir: &Path, out: &mut Vec<ImportedNote>) -> KejianResult<()> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| KejianError::BadRequest(format!("读取目录 {} 失败：{e}", dir.display())))?;
    for entry in entries {
        let entry = entry?;
        // 不跟随符号链接（防目录环；也避免把外部目标误导入）。
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            walk_md_files(&path, out)?;
            continue;
        }
        if path.extension().is_none_or(|e| !e.eq_ignore_ascii_case("md")) {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        let (front, body) = fdl_core::markdown::front_matter(&text);
        let fm = NoteFrontMatter::parse_yaml(fdl_core::markdown::front_yaml(front));
        let title = fm
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "未命名笔记".into());
        out.push(ImportedNote { meta: fm, title, body: body.to_string(), file: path });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::entity::prelude::*;

    fn sample_model() -> notes::Model {
        notes::Model {
            id: Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap(),
            organization_id: Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap(),
            author_id: Uuid::parse_str("33333333-3333-3333-3333-333333333333").unwrap(),
            visibility: "org".into(),
            title: "项目 周报/12月".into(),
            slug: None,
            format: "markdown".into(),
            body: "# 周报\n\n- [ ] 任务一 ^t_aaaa0001\n\n[[别的笔记]]".into(),
            body_plain: "周报 任务一".into(),
            project_id: Some(Uuid::parse_str("44444444-4444-4444-4444-444444444444").unwrap()),
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            pinned: true,
            archived: false,
            tags: Json::Array(vec![Json::String("工作".into()), Json::String("周报".into())]),
            auto_extract_tasks: true,
            created_at: Some(Utc::now().naive_utc()),
            updated_at: Some(Utc::now().naive_utc()),
            sync_seq: 0,
            sync_version: 1,
            deleted_at: None,
            last_modified_by: None,
            last_device_id: None,
        }
    }

    #[test]
    fn frontmatter_roundtrip() {
        let m = sample_model();
        let md = export_note_md(&m);
        let (front, body) = fdl_core::markdown::front_matter(&md);
        let fm = NoteFrontMatter::parse_yaml(fdl_core::markdown::front_yaml(front));
        assert_eq!(fm.id, Some(m.id));
        assert_eq!(fm.title.as_deref(), Some("项目 周报/12月"));
        assert_eq!(fm.visibility, "org");
        assert_eq!(fm.tags, vec!["工作", "周报"]);
        assert_eq!(fm.project_id, m.project_id);
        assert!(fm.pinned && !fm.archived && fm.auto_extract_tasks);
        assert_eq!(body.trim_end(), m.body.trim_end());
    }

    #[test]
    fn slugify_replaces_dangerous_chars() {
        assert_eq!(slugify("a/b\\c:d*e?f\"g<h>i|j#k^l"), "a-b-c-d-e-f-g-h-i-j-k-l");
        assert_eq!(slugify("   "), "untitled");
        assert_eq!(slugify("读书 笔记"), "读书-笔记");
    }

    #[test]
    fn import_without_frontmatter_defaults_private() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("裸笔记.md"), "# 裸\n正文\n").unwrap();
        let imported = import_notes_from_dir(dir.path()).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].title, "裸笔记");
        assert_eq!(imported[0].meta.visibility, "private");
        assert!(imported[0].meta.auto_extract_tasks);
        assert!(imported[0].body.contains("正文"));
    }
}
