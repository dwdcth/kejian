//! `kejian-notes`：笔记引擎——封装 patched `fdl_core`（模型 / Markdown /
//! DocxXML / diff / 拼音搜索 / 双向链接），`notes`/`note_revisions` 服务、
//! sanitize HTML、`.md` 目录导入导出，以及 D13 的笔记内任务/工时提取与
//! 锚点双向联动。
//!
//! 模块地图：
//! - [`engine`]：上游文档引擎封装（parse/render/diff/outline/wiki_links/
//!   plain_text）+ 二期 `editor::Core` 适配器预留。
//! - [`directives`]：D13 纯逻辑核心（`parse_note_directives` /
//!   `sync_note_directives` / `update_note_line_from_entity` / `anchor_for`）。
//! - [`sanitize`]：Markdown → 白名单安全 HTML（XSS 红线）。
//! - [`entities`]：四表实体（`kejian_core::entities` 再导出）+ SQLite DDL。
//! - [`service`]：`NotesService`（CRUD/修订/恢复/链接/搜索/软删/D13 编排）。
//! - [`fs_sync`]：`.md` 目录导出/导入（YAML frontmatter 往返）。
//! - [`fence`]：围栏代码块感知的行遍历器（directives 与 wiki_links 共用）。

/// 上游文档引擎的再导出：kejian 其余 crate 一律经此处使用 fdl_core，
/// 不直接依赖 upstream 快照（单一上游边界，便于升级与审计）。
pub use fdl_core;

pub mod chart_adapters;
pub mod code_highlight;
pub mod database;
pub mod diagram_render;
pub mod directives;
pub mod engine;
pub mod entities;
pub mod fence;
pub mod fs_sync;
pub mod image_store;
pub mod math_render;
pub mod rich_editor;
pub mod sanitize;
pub mod service;
#[cfg(feature = "raster")]
pub mod svg_raster;

pub use code_highlight::{
    code_lang_display_label, detect_code_lang, highlight_code_spans, highlight_code_to_safe_html,
    is_auto_code_lang, is_explicit_plain_lang, resolve_code_lang_token,
    resolve_effective_code_lang, warm_up_syntax, CodeHighlightSpan, CodeLangOption,
    ResolvedCodeLang, CODE_LANG_OPTIONS,
};
pub use database::{
    default_notion_db, is_inline_db_tag, is_inline_toc_tag, parse_inline_db, serialize_inline_db,
    INLINE_DB_TAG, INLINE_TOC_TAG,
};
pub use diagram_render::{
    detect_diagram_kind, diagram_kind_label, diagram_kind_slug, render_diagram_svg, DiagramKind,
    RenderedDiagramSvg,
};
pub use math_render::{render_latex_svg, render_latex_unicode, RenderedMathSvg};
#[cfg(feature = "raster")]
pub use svg_raster::{
    rasterize_math_to_rgba, rasterize_svg_bytes_to_png, rasterize_svg_to_png,
    rasterize_svg_to_rgba, RasterizedBitmap, RasterizedMathBitmap,
};

pub use directives::{
    anchor_for, line_hash, parse_note_directives, sync_docxml_directives, sync_note_directives,
    update_note_line_from_entity, update_note_line_from_entity_tz, CoreSyntaxAdapter,
    DirectiveRefRow, EntitySink, SyncOutcome, Syntax,
};
pub use engine::{
    diff_documents, diff_note_bodies, doc_to_markdown, looks_like_docxml, markdown_to_docxml,
    outline, parse_docxml, parse_markdown, parse_note_document, plain_text, render_docxml,
    render_markdown, wiki_links, DeferredEditorCore, DiffKind, DiffLine, DocDiff,
    EditorCoreAdapter, LiveEditorCore, OutlineItem, DEFERRED_EDITOR_MSG,
};
pub use entities::SCHEMA_SQL;
pub use fs_sync::{
    export_note_md, export_notes_to_dir, import_notes_from_dir, slugify, ImportedNote,
    NoteFrontMatter,
};
pub use image_store::{
    find_inline_markdown_images, parse_inline_markdown_image_at, rewrite_note_image_url,
    InlineMarkdownImage,
};
pub use rich_editor::{GridContext, RichBlockKind, RichEditorSession, SlashCommand, SlashItem};
pub use sanitize::{
    assert_no_active_payload, document_to_safe_html, markdown_to_safe_html, note_to_safe_html,
};
pub use service::{create_schema, NewNote, NoteHeaderRow, NotesService, SearchHit};

#[cfg(test)]
mod tests {
    /// M0：上游边界连通性——Markdown 解析往返经本 crate 生效。
    #[test]
    fn markdown_roundtrip_through_the_boundary() {
        let doc = fdl_core::markdown::parse_file("# t\n\n正文\n", "t", None);
        assert!(fdl_core::markdown::export(&doc, &Default::default()).text.contains("正文"));
    }
}
