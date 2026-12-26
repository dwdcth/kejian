//! `fdl_core` 封装层：Markdown / DocxXML 互转、diff 摘要、大纲、wiki 链接
//! 提取、纯文本生成，以及二期 `editor::Core` 适配器预留（D3）。
//!
//! sjgl 其余 crate 一律经 `sjgl_notes::engine`（或 `sjgl_notes::fdl_core`
//! 再导出）使用上游文档引擎，不直接依赖 upstream 快照——单一上游边界。

use fdl_core::model::{Block, BlockKind, Document};
use sjgl_core::error::{SjglError, SjglResult};

/// Markdown 文本 → 上游文档模型（`fdl_core::markdown::parse_file`）。
///
/// `base` 为笔记附件目录（相对图片解析基准），None 表示库内。
pub fn parse_markdown(text: &str, title: &str, base: Option<&std::path::Path>) -> Document {
    fdl_core::markdown::parse_file(text, title, base)
}

/// 文档模型 → Markdown 文本（仅文本模式：不落盘图片附件）。
///
/// `in_place: true` 对齐 upstream `write_file` 的笔记往返语义：notes.title
/// 是笔记元数据（文件在库中的标题），正文文本**不含** `# title` 头——
/// `parse_markdown(render_markdown(doc))` 因此严格幂等。（`Options::default()`
/// 是「导出为独立 .md 文件」模式，会加 `# title` 头，把 title 混进正文。）
pub fn render_markdown(doc: &Document) -> String {
    fdl_core::markdown::export(
        doc,
        &fdl_core::markdown::Options {
            in_place: true,
            ..Default::default()
        },
    )
    .text
}

/// DocxXML → 文档模型。解析失败映射 `BadRequest`（调用方给的 XML 不合法）。
pub fn parse_docxml(xml: &str) -> SjglResult<Document> {
    fdl_core::docxml::parse(xml).map_err(|e| SjglError::BadRequest(format!("DocxXML 解析失败：{e}")))
}

/// 文档模型 → DocxXML。
pub fn render_docxml(doc: &Document) -> String {
    fdl_core::docxml::serialize(doc)
}

/// Markdown ⇄ DocxXML 直接互转（经文档模型中转，供导入/格式迁移）。
pub fn markdown_to_docxml(text: &str, title: &str) -> String {
    render_docxml(&parse_markdown(text, title, None))
}

// ---------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Same,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub text: String,
}

/// 两版本正文的行级 diff 摘要（历史版本抽屉）。`markdown=true` 时按原文
/// 比较；DocxXML 笔记传 `false`（`fdl_core::diff` 会先转读者视角的纯文本）。
#[derive(Clone, Debug, Default)]
pub struct DocDiff {
    pub lines: Vec<DiffLine>,
    pub added: usize,
    pub removed: usize,
}

pub fn diff_documents(old_text: &str, new_text: &str, markdown: bool) -> DocDiff {
    let lines = fdl_core::diff::diff(old_text, new_text, markdown);
    let (added, removed) = fdl_core::diff::counts(&lines);
    DocDiff {
        lines: lines
            .into_iter()
            .map(|l| DiffLine {
                kind: match l.kind {
                    fdl_core::diff::Kind::Same => DiffKind::Same,
                    fdl_core::diff::Kind::Added => DiffKind::Added,
                    fdl_core::diff::Kind::Removed => DiffKind::Removed,
                },
                text: l.text,
            })
            .collect(),
        added,
        removed,
    }
}

// ---------------------------------------------------------------------------
// 大纲与 wiki 链接
// ---------------------------------------------------------------------------

/// 标题大纲的一个节点（扁平序 + 层级，右栏大纲树由前端按 level 组装）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineItem {
    /// 1–6。
    pub level: u8,
    /// 标题纯文本。
    pub text: String,
    /// 文档序（1-based）。
    pub seq: usize,
}

/// 标题大纲树（扁平列表，含嵌套容器与表格单元格内的标题）。
pub fn outline(doc: &Document) -> Vec<OutlineItem> {
    let mut out = Vec::new();
    fn walk(blocks: &[Block], out: &mut Vec<OutlineItem>) {
        for b in blocks {
            if let BlockKind::Heading { level, .. } = &b.kind {
                out.push(OutlineItem {
                    level: (*level).clamp(1, 6),
                    text: b.text.plain_text(),
                    seq: out.len() + 1,
                });
            }
            walk(&b.children, out);
            if let BlockKind::Table(t) = &b.kind {
                for cell in t.rows.iter().flatten() {
                    walk(&cell.blocks, out);
                }
            }
        }
    }
    walk(&doc.blocks, &mut out);
    out
}

/// `[[目标]]`（含 `![[嵌入]]`）目标提取：跳过围栏代码块与行内 code span，
/// `[[目标|显示]]`/`[[目标#小节]]` 取目标部分，保序去重、跳过空目标。
pub fn wiki_links(md: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, line) in crate::fence::lines_outside_fences(md) {
        for target in links_in_line(line) {
            if !out.contains(&target) {
                out.push(target);
            }
        }
    }
    out
}

/// 一行内的 `[[…]]` 目标（跳过行内 code span；仅匹配 ASCII 标记，字节推进
/// 不会切断多字节字符）。
fn links_in_line(line: &str) -> Vec<String> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let mut n = 1;
            while i + n < b.len() && b[i + n] == b'`' {
                n += 1;
            }
            match find_backtick_run(&line[i + n..], n) {
                Some(rel) => i += n + rel + n, // 跳过整个 code span
                None => i += n,                // 未配对：按普通字符越过
            }
            continue;
        }
        if b[i] == b'[' && i + 1 < b.len() && b[i + 1] == b'[' {
            if let Some(rel) = line[i + 2..].find("]]") {
                let inner = &line[i + 2..i + 2 + rel];
                let target = inner
                    .split('|')
                    .next()
                    .unwrap_or(inner)
                    .split('#')
                    .next()
                    .unwrap_or(inner)
                    .trim()
                    .to_string();
                if !target.is_empty() && !target.contains("[[") {
                    out.push(target);
                }
                i += 2 + rel + 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `s` 中第一处恰好 `n` 个连续反引号的字节位置。
fn find_backtick_run(s: &str, n: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let mut run = 1;
            while i + run < b.len() && b[i + run] == b'`' {
                run += 1;
            }
            if run == n {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// 正文纯文本（`body_plain` 列的生成函数：剥 Markdown 语法、保留全文文字，
/// 供关键词与拼音检索）。
pub fn plain_text(md: &str, title: &str) -> String {
    parse_markdown(md, title, None).plain_text()
}

// ---------------------------------------------------------------------------
// 二期 editor::Core 适配器预留（D3）
// ---------------------------------------------------------------------------

/// 一期采用「Markdown 源码 + 实时预览」，`fdl_core::editor::Core` 的结构化
/// 编辑（CPUI 富文本画布）二期接入（SPEC D3）。预留适配器 trait：二期实现
/// 持有 `editor::Core::new(Document)` 并把画布操作翻译为编辑指令。
pub trait EditorCoreAdapter: Send + Sync {
    /// 引擎名（诊断用）。
    fn name(&self) -> &'static str {
        "fdl_core::editor::Core"
    }
    /// 应用一次结构化编辑，返回新文档。一期实现返回显式错误（非
    /// `todo!`/`unimplemented!`）。
    fn apply_edit(&self, doc: &Document, edit: &serde_json::Value) -> SjglResult<Document>;
}

/// 二期未接入的显式占位实现。
pub struct DeferredEditorCore;

/// 一期占位统一错误文案。
pub const DEFERRED_EDITOR_MSG: &str =
    "EditorCore 富文本编辑为二期（D3）：一期为 Markdown 源码 + 实时预览";

impl EditorCoreAdapter for DeferredEditorCore {
    fn apply_edit(&self, _doc: &Document, _edit: &serde_json::Value) -> SjglResult<Document> {
        Err(SjglError::Internal(DEFERRED_EDITOR_MSG.to_string()))
    }
}

/// 基于 `fdl_core::editor::core::Core` 的实时结构化编辑适配器。
///
/// 支持的 JSON `op` 指令：
/// - `insert_text`：`{ "op": "insert_text", "text": "...", "block_id"?: u64, "block_index"?: usize, "offset"?: usize }`
/// - `turn_into`：`{ "op": "turn_into", "kind": "paragraph"|"heading"|"h1"|"h2"|"h3"|"bullet"|"ordered"|"todo"|"quote"|"callout"|"code"|"divider", "level"?: 1..6, "lang"?: "...", "block_id"?: u64, "block_index"?: usize }`
/// - `toggle_todo`：`{ "op": "toggle_todo", "block_id"?: u64, "block_index"?: usize }`
/// - `toggle_mark`：`{ "op": "toggle_mark", "mark": "bold"|"italic"|"underline"|"strike"|"code", "start"?: usize, "end"?: usize, "block_id"?: u64, "block_index"?: usize }`
pub struct LiveEditorCore;

fn resolve_edit_block_id(
    core: &fdl_core::editor::core::Core,
    edit: &serde_json::Value,
) -> SjglResult<fdl_core::model::BlockId> {
    if let Some(raw_id) = edit.get("block_id").and_then(serde_json::Value::as_u64) {
        let id = fdl_core::model::BlockId(raw_id);
        return core
            .block(id)
            .map(|_| id)
            .ok_or_else(|| SjglError::NotFound(format!("未找到块：{raw_id}")));
    }
    if let Some(idx) = edit.get("block_index").and_then(serde_json::Value::as_u64) {
        return core
            .doc
            .blocks
            .get(idx as usize)
            .map(|b| b.id)
            .ok_or_else(|| SjglError::NotFound(format!("块索引越界：{idx}")));
    }
    Ok(core
        .units()
        .into_iter()
        .find(|u| u.text && u.id != fdl_core::editor::core::TITLE)
        .map(|u| u.id)
        .unwrap_or_else(|| core.doc.blocks[0].id))
}

impl EditorCoreAdapter for LiveEditorCore {
    fn apply_edit(&self, doc: &Document, edit: &serde_json::Value) -> SjglResult<Document> {
        use fdl_core::editor::core::{Core, Pos, Selection};
        use fdl_core::model::RichText;

        let op = edit
            .get("op")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| SjglError::BadRequest("缺少编辑指令 op 字段".to_string()))?;

        let mut core = Core::new(doc.clone());
        core.markdown = true;
        core.typing.md_shortcuts = true;
        if core.doc.blocks.is_empty() {
            core.doc.blocks.push(Block::text(""));
        }

        let target_id = resolve_edit_block_id(&core, edit)?;
        match op {
            "insert_text" => {
                let text = edit
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| SjglError::BadRequest("insert_text 缺少 text 字段".to_string()))?;
                let len = core.len_of(target_id);
                let raw_off = edit
                    .get("offset")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| (n as usize).min(len))
                    .unwrap_or(len);
                let offset = core
                    .text_of(target_id)
                    .map(|t| t.text.floor_char_boundary(raw_off))
                    .unwrap_or(0);
                core.sel = Selection::caret(Pos::new(target_id, offset));
                core.insert_text(text);
                if text.contains(' ') {
                    core.markdown_block_shortcut();
                }
                if text.chars().any(|c| matches!(c, '*' | '`' | '~' | '_' | ' ')) {
                    core.markdown_inline_shortcut();
                }
            }
            "turn_into" => {
                let kind_name = edit
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| SjglError::BadRequest("turn_into 缺少 kind 字段".to_string()))?;
                let kind = match kind_name {
                    "paragraph" | "text" => BlockKind::Text,
                    "heading" => {
                        let level = edit
                            .get("level")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(1)
                            .clamp(1, 6) as u8;
                        BlockKind::Heading { level, seq_auto: false }
                    }
                    "h1" => BlockKind::Heading { level: 1, seq_auto: false },
                    "h2" => BlockKind::Heading { level: 2, seq_auto: false },
                    "h3" => BlockKind::Heading { level: 3, seq_auto: false },
                    "bullet" => BlockKind::Bullet,
                    "ordered" => BlockKind::Ordered { seq: None },
                    "todo" => BlockKind::Todo { done: false },
                    "quote" => BlockKind::Quote,
                    "callout" => BlockKind::Callout {
                        emoji: "💡".into(),
                        bg: None,
                        border: None,
                        text_color: None,
                        md: Some("tip".into()),
                    },
                    "code" => {
                        let lang = edit
                            .get("lang")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        BlockKind::code(lang)
                    }
                    "divider" => {
                        core.sel = Selection::caret(Pos::new(target_id, core.len_of(target_id)));
                        let div_id = core.insert_block(Block::new(BlockKind::Divider, RichText::default()));
                        core.ensure_paragraph_after(div_id);
                        return Ok(core.doc);
                    }
                    other => {
                        return Err(SjglError::BadRequest(format!("未知的块类型：{other}")));
                    }
                };
                core.turn_into(&[target_id], kind);
            }
            "toggle_todo" => {
                core.toggle_todo(target_id);
            }
            "toggle_mark" => {
                let mark = edit
                    .get("mark")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| SjglError::BadRequest("toggle_mark 缺少 mark 字段".to_string()))?;
                let len = core.len_of(target_id);
                let raw_start = edit
                    .get("start")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| (n as usize).min(len))
                    .unwrap_or(0);
                let raw_end = edit
                    .get("end")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| (n as usize).min(len))
                    .unwrap_or(len);
                let (start, end) = match core.text_of(target_id) {
                    Some(t) => {
                        let s = t.text.floor_char_boundary(raw_start);
                        let e = t.text.floor_char_boundary(raw_end.max(s));
                        (s, e)
                    }
                    None => (0, 0),
                };
                core.sel = Selection {
                    anchor: Pos::new(target_id, start),
                    head: Pos::new(target_id, end),
                };
                match mark {
                    "bold" => core.toggle_mark(|m| m.bold, |m, v| m.bold = v),
                    "italic" => core.toggle_mark(|m| m.italic, |m, v| m.italic = v),
                    "underline" => core.toggle_mark(|m| m.underline, |m, v| m.underline = v),
                    "strike" => core.toggle_mark(|m| m.strike, |m, v| m.strike = v),
                    "code" => core.toggle_mark(|m| m.code, |m, v| m.code = v),
                    other => {
                        return Err(SjglError::BadRequest(format!("未知的行内样式：{other}")));
                    }
                }
            }
            other => {
                return Err(SjglError::BadRequest(format!("未知的编辑指令：{other}")));
            }
        }

        Ok(core.doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_roundtrip_and_plain() {
        let doc = parse_markdown("# 标题\n\n一段**加粗**文字\n", "文件名", None);
        let md = render_markdown(&doc);
        assert!(md.contains("加粗"));
        let plain = plain_text("# 标题\n\n一段**加粗**文字\n", "文件名");
        assert!(plain.contains("一段加粗文字") || plain.contains("加粗"));
    }

    #[test]
    fn docxml_roundtrip() {
        let doc = parse_markdown("# t\n\n正文\n", "t", None);
        let xml = markdown_to_docxml("# t\n\n正文\n", "t");
        let back = parse_docxml(&xml).unwrap();
        assert_eq!(back.blocks.len(), doc.blocks.len());
    }

    #[test]
    fn docxml_parse_error_is_bad_request() {
        assert!(parse_docxml("<not-xml").is_err());
    }

    #[test]
    fn diff_summary_counts() {
        let d = diff_documents("a\nb", "a\nc", true);
        assert_eq!(d.added, 1);
        assert_eq!(d.removed, 1);
        assert!(d.lines.iter().any(|l| l.kind == DiffKind::Same && l.text == "a"));
    }

    #[test]
    fn outline_levels() {
        let doc = parse_markdown("# 一\n## 二\n正文\n### 三\n", "t", None);
        let o = outline(&doc);
        let levels: Vec<u8> = o.iter().map(|x| x.level).collect();
        assert_eq!(levels, vec![1, 2, 3]);
        assert_eq!(o[0].text, "一");
        assert_eq!(o[2].seq, 3);
    }

    #[test]
    fn wiki_links_variants() {
        let md = "看 [[目标A]] 与 [[目标B|别名]] 和 [[目标C#小节]]\n![[嵌入D]]\n`[[code里的]]`\n```\n[[围栏里的]]\n```\n再提 [[目标A]]";
        let links = wiki_links(md);
        assert_eq!(links, vec!["目标A", "目标B", "目标C", "嵌入D"]);
    }

    #[test]
    fn deferred_editor_core_is_explicit_error() {
        let doc = parse_markdown("x", "t", None);
        let err = DeferredEditorCore.apply_edit(&doc, &serde_json::json!({})).unwrap_err();
        assert!(matches!(err, SjglError::Internal(m) if m.contains("二期")));
    }
}
