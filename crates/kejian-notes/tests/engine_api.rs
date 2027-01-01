//! 公开 API 冒烟：fdl_core 封装层（parse/render/diff/outline/wiki_links/
//! plain_text）、DocxXML 互转、二期 EditorCoreAdapter 的显式错误。

use kejian_core::error::KejianError;
use kejian_notes::engine::{
    diff_documents, markdown_to_docxml, outline, parse_docxml, parse_markdown, plain_text,
    render_docxml, render_markdown, wiki_links, DeferredEditorCore, DiffKind, EditorCoreAdapter,
    DEFERRED_EDITOR_MSG,
};

#[test]
fn markdown_parse_render_roundtrip() {
    let src = "# 标题\n\n一段**加粗**与 `代码`。\n\n- 列表一\n- 列表二\n";
    let doc = parse_markdown(src, "文件名", None);
    let md = render_markdown(&doc);
    assert!(md.contains("加粗"));
    assert!(md.contains("列表一"));
    // 再次解析渲染稳定（幂等）
    let md2 = render_markdown(&parse_markdown(&md, "文件名", None));
    assert_eq!(md, md2);
}

#[test]
fn docxml_roundtrip_and_error() {
    let doc = parse_markdown("# 标题\n\n正文段落\n", "t", None);
    let xml = render_docxml(&doc);
    assert!(!xml.is_empty());
    let back = parse_docxml(&xml).unwrap();
    assert_eq!(back.blocks.len(), doc.blocks.len());
    // 二次 DocxXML 往返文本稳定
    let round2 = parse_docxml(&render_docxml(&back)).unwrap();
    assert_eq!(round2.plain_text(), back.plain_text());

    // Markdown → DocxXML 直通
    let direct = markdown_to_docxml("# 标题\n\n正文段落\n", "t");
    assert!(parse_docxml(&direct).unwrap().plain_text().contains("正文段落"));

    // 非法 XML → BadRequest（不是 panic）
    assert!(matches!(parse_docxml("<broken"), Err(KejianError::BadRequest(_))));
}

#[test]
fn diff_documents_summary() {
    let old = "第一行\n第二行\n第三行";
    let new = "第一行\n第二行改\n新增一行\n第三行";
    let d = diff_documents(old, new, true);
    assert_eq!(d.removed, 1);
    assert_eq!(d.added, 2);
    assert!(d.lines.iter().any(|l| l.kind == DiffKind::Removed && l.text == "第二行"));
    assert!(d.lines.iter().any(|l| l.kind == DiffKind::Added && l.text == "新增一行"));
    assert!(d.lines.iter().any(|l| l.kind == DiffKind::Same && l.text == "第一行"));
    // 相同文本 → 零增删
    let same = diff_documents(old, old, true);
    assert_eq!((same.added, same.removed), (0, 0));

    // diff_note_bodies 对相同大文本直接 O(N) 短路返回空 Diff
    let big = "相同段落内容\n".repeat(20_000);
    let fast_same =
        kejian_notes::engine::diff_note_bodies(&big, &big, kejian_core::NoteFormat::Markdown);
    assert_eq!((fast_same.added, fast_same.removed), (0, 0));
    assert!(fast_same.lines.is_empty());
}

#[test]
fn outline_nested_headings() {
    let doc = parse_markdown("# 一级\n正文\n## 二级 A\n### 三级\n## 二级 B\n", "t", None);
    let items = outline(&doc);
    let pairs: Vec<(u8, &str)> = items.iter().map(|i| (i.level, i.text.as_str())).collect();
    assert_eq!(pairs, vec![(1, "一级"), (2, "二级 A"), (3, "三级"), (2, "二级 B")]);
    assert!(items.iter().map(|i| i.seq).collect::<Vec<_>>().windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn wiki_links_extraction() {
    let md = "[[A]] [[B|显示]] [[C#小节]] ![[嵌入图]]\n`[[行内代码]]`\n```\n[[围栏]]\n```\n[[A]]";
    assert_eq!(wiki_links(md), vec!["A", "B", "C", "嵌入图"]);
    assert!(wiki_links("没有链接").is_empty());
}

#[test]
fn plain_text_strips_markdown() {
    let plain = plain_text("# 标题\n\n**加粗** 与 [链接](https://e.com) 文本\n\n```rust\nfn x() {}\n```", "t");
    assert!(plain.contains("标题"));
    assert!(plain.contains("加粗"));
    assert!(plain.contains("链接"));
    assert!(!plain.contains("**"));
    assert!(!plain.contains("https://e.com"));

    // body_plain 会进 notes 表并由 service 在创建/保存时更新（见 service_db）
    let _ = plain;
}

#[test]
fn editor_core_adapter_is_deferred_explicit_error() {
    let doc = parse_markdown("正文", "t", None);
    let adapter: &dyn EditorCoreAdapter = &DeferredEditorCore;
    assert_eq!(adapter.name(), "fdl_core::editor::Core");
    let err = adapter.apply_edit(&doc, &serde_json::json!({"op": "insert"})).unwrap_err();
    match err {
        KejianError::Internal(msg) => {
            assert!(msg.contains("二期"), "{msg}");
            assert_eq!(msg, DEFERRED_EDITOR_MSG);
        }
        other => panic!("expected Internal, got {other:?}"),
    }
}
