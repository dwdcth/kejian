use kejian_core::storage::{Storage, StorageDisk};
use kejian_core::{Id, KejianError};
use kejian_notes::fdl_core::editor::core::{Pos, Selection};
use kejian_notes::fdl_core::model::BlockKind;
use kejian_notes::image_store::{
    detect_image_ext, save_note_image, storage_rel_from_url, MAX_NOTE_IMAGE_BYTES,
};
use kejian_notes::rich_editor::slash_items;
use kejian_notes::{
    parse_markdown, render_markdown, EditorCoreAdapter, LiveEditorCore, RichBlockKind,
    RichEditorSession, SlashCommand,
};

fn test_storage() -> (Storage, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let storage = Storage {
        local_disk: StorageDisk::Local { root: root.clone() },
        public_disk: StorageDisk::Local {
            root: root.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: root.join("private"),
        },
    };
    (storage, dir)
}

#[test]
fn d13_anchor_strip_and_lossless_roundtrip() {
    let md = concat!(
        "- [ ] 买牛奶 ^t_abcd1234\n",
        "- [x] **写周报** ^t_00112233\n",
        "- @time 09:00-10:30 晨会 ^e_deadbeef\n",
        "\n",
        "```markdown\n",
        "- [ ] 围栏里不剥 ^t_ffffffff\n",
        "```\n",
    );

    let session = RichEditorSession::from_markdown(md, "测试笔记");
    let blocks = &session.doc().blocks;

    assert_eq!(blocks[0].text.text, "买牛奶");
    assert_eq!(session.anchor_of(blocks[0].id), Some("^t_abcd1234"));

    assert_eq!(blocks[1].text.text, "写周报");
    assert!(blocks[1].text.runs.iter().all(|r| r.marks.bold));
    assert_eq!(session.anchor_of(blocks[1].id), Some("^t_00112233"));

    assert_eq!(blocks[2].text.text, "@time 09:00-10:30 晨会");
    assert_eq!(session.anchor_of(blocks[2].id), Some("^e_deadbeef"));
    assert_eq!(
        session.time_directive_of(blocks[2].id),
        Some(("09:00-10:30".to_string(), "晨会".to_string()))
    );

    // 代码块内锚点不应被剥离到旁表
    assert!(matches!(blocks[3].kind, BlockKind::Code { .. }));
    assert_eq!(session.anchor_of(blocks[3].id), None);

    let out = session.to_markdown();
    assert!(out.contains("- [ ] 买牛奶 ^t_abcd1234"), "got:\n{out}");
    assert!(out.contains("- [x] **写周报** ^t_00112233"), "got:\n{out}");
    assert!(
        out.contains("- @time 09:00-10:30 晨会 ^e_deadbeef"),
        "got:\n{out}"
    );
    assert!(out.contains("^t_ffffffff"), "got:\n{out}");
    assert!(!out.contains("\\_abcd1234"), "anchor underscore escaped:\n{out}");
}

#[test]
fn live_markdown_shortcuts_heading_todo_and_bold() {
    let mut s = RichEditorSession::from_markdown("", "t");
    s.insert_text("# ");
    assert_eq!(s.active_block_kind(), Some(RichBlockKind::Heading(1)));

    s.enter();
    s.insert_text("[] ");
    assert_eq!(s.active_block_kind(), Some(RichBlockKind::Todo));

    s.insert_text("**bold**");
    let todo_id = s.current_block_id();
    let blk = s.core().block(todo_id).expect("todo block");
    assert_eq!(blk.text.text, "bold");
    assert!(blk.text.runs.iter().any(|r| r.marks.bold));
    assert!(s.to_markdown().contains("- [ ] **bold**"));
}

#[test]
fn toggle_todo_flips_done_state() {
    let mut s = RichEditorSession::from_markdown("- [ ] 任务A\n", "t");
    let id = s.doc().blocks[0].id;
    assert!(matches!(s.doc().blocks[0].kind, BlockKind::Todo { done: false }));

    s.toggle_todo(id);
    assert!(matches!(s.doc().blocks[0].kind, BlockKind::Todo { done: true }));
    assert!(s.to_markdown().contains("- [x] 任务A"));

    s.toggle_todo(id);
    assert!(matches!(s.doc().blocks[0].kind, BlockKind::Todo { done: false }));
}

#[test]
fn pick_and_paint_format_transfers_inline_marks() {
    let mut s = RichEditorSession::from_markdown("**bold** plain", "t");
    let id = s.doc().blocks[0].id;
    // 选中 "bold"（0..4），不整块选中以便仅传递行内样式
    s.core_mut().sel = Selection {
        anchor: Pos::new(id, 0),
        head: Pos::new(id, 4),
    };
    assert!(s.pick_or_paint_format());
    assert!(s.has_brush());

    // 将光标移入 "plain" 并刷格式
    s.set_caret(Pos::new(id, 6));
    assert!(!s.pick_or_paint_format());
    assert!(!s.has_brush());

    let text = &s.doc().blocks[0].text;
    assert!(text.all_marks(5..10, |m| m.bold));
}

#[test]
fn table_insert_add_and_delete_rows_and_cols() {
    let mut s = RichEditorSession::from_markdown("表前文字\n", "t");
    s.move_end(false);
    s.insert_table(2, 2);
    assert!(s.in_table());

    let table_id = s
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Table(_)).then_some(b.id))
        .expect("table block");

    let table = s.core().table(table_id).expect("table");
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.ncols(), 2);

    s.table_add_row(true);
    assert_eq!(s.core().table(table_id).unwrap().rows.len(), 3);

    s.table_add_col(true);
    assert_eq!(s.core().table(table_id).unwrap().ncols(), 3);

    s.table_del_row();
    assert_eq!(s.core().table(table_id).unwrap().rows.len(), 2);

    s.table_del_col();
    assert_eq!(s.core().table(table_id).unwrap().ncols(), 2);
}

#[test]
fn insert_image_markdown_roundtrip() {
    let mut s = RichEditorSession::from_markdown("顶部\n", "t");
    s.move_end(false);
    let url = "/storage/local/org-1/notes/sample.png";
    s.insert_image(url, Some("架构图"));

    let md = s.to_markdown();
    assert!(md.contains("![架构图](/storage/local/org-1/notes/sample.png)"), "got:\n{md}");

    let reparsed = RichEditorSession::from_markdown(&md, "t");
    let has_img = reparsed.doc().blocks.iter().any(|b| {
        matches!(
            &b.kind,
            BlockKind::Image { src, caption, .. }
                if src == url && caption.as_deref() == Some("架构图")
        )
    });
    assert!(has_img, "image did not roundtrip:\n{md}");
}

#[test]
fn slash_query_filter_and_apply() {
    assert!(slash_items("h1").iter().any(|i| i.cmd == SlashCommand::Heading1));
    assert!(slash_items("标题").iter().any(|i| i.cmd == SlashCommand::Heading1));
    assert!(slash_items("待办").iter().any(|i| i.cmd == SlashCommand::Todo));
    assert!(slash_items("工时").iter().any(|i| i.cmd == SlashCommand::TimeEntry));
    assert!(slash_items("img").iter().any(|i| i.cmd == SlashCommand::Image));
    assert!(slash_items("图片").iter().any(|i| i.cmd == SlashCommand::Image));

    let mut s = RichEditorSession::from_markdown("", "t");
    s.insert_text("/img");
    let (bid, at, q) = s.slash_query().expect("slash query");
    assert_eq!(at, 0);
    assert_eq!(q, "img");
    assert_eq!(bid, s.current_block_id());

    // Image 命令移除 /img 并返回 true，通知上层打开选择器
    assert!(s.apply_slash_command(SlashCommand::Image));
    assert_eq!(s.doc().blocks[0].text.text, "");

    // 非空白边界后的 `/` 不触发斜杠菜单
    s.insert_text("foo/bar");
    assert!(s.slash_query().is_none());

    // 表格斜杠命令
    let mut s2 = RichEditorSession::from_markdown("", "t");
    s2.insert_text("/表格");
    assert!(!s2.apply_slash_command(SlashCommand::Table));
    assert!(s2.in_table());
}

#[test]
fn undo_redo_restores_text_and_anchors() {
    let mut s = RichEditorSession::from_markdown("- [ ] 初始 ^t_12345678\n", "t");
    let id = s.doc().blocks[0].id;
    s.move_end(false);
    s.insert_text("追加");
    assert_eq!(s.doc().blocks[0].text.text, "初始追加");

    assert!(s.undo());
    assert_eq!(s.doc().blocks[0].text.text, "初始");
    assert!(s.redo());
    assert_eq!(s.doc().blocks[0].text.text, "初始追加");

    // 删除带锚点块后撤销，锚点仍可无损导出
    s.delete_block(id);
    assert!(s.undo());
    assert!(s.to_markdown().contains("^t_12345678"));
}

#[test]
fn live_editor_core_applies_json_ops() {
    let adapter = LiveEditorCore;
    let doc = parse_markdown("hello\n", "t", None);

    let doc = adapter
        .apply_edit(&doc, &serde_json::json!({ "op": "insert_text", "text": " world" }))
        .expect("insert_text");
    assert_eq!(doc.blocks[0].text.text, "hello world");

    let doc = adapter
        .apply_edit(&doc, &serde_json::json!({ "op": "toggle_mark", "mark": "bold", "start": 0, "end": 5 }))
        .expect("toggle_mark");
    assert!(doc.blocks[0].text.all_marks(0..5, |m| m.bold));

    let doc = adapter
        .apply_edit(&doc, &serde_json::json!({ "op": "turn_into", "kind": "todo" }))
        .expect("turn_into");
    assert!(matches!(doc.blocks[0].kind, BlockKind::Todo { done: false }));

    let doc = adapter
        .apply_edit(&doc, &serde_json::json!({ "op": "toggle_todo" }))
        .expect("toggle_todo");
    assert!(matches!(doc.blocks[0].kind, BlockKind::Todo { done: true }));
    assert!(render_markdown(&doc).contains("- [x] **hello** world"));

    let err = adapter
        .apply_edit(&doc, &serde_json::json!({ "op": "nope" }))
        .unwrap_err();
    assert!(matches!(err, KejianError::BadRequest(_)));
}

#[test]
fn image_store_magic_validation_and_traversal_guards() {
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    let jpg = b"\xFF\xD8\xFF\xE0\x00\x10JFIF";
    let gif87 = b"GIF87a\x01\x00\x01\x00";
    let gif89 = b"GIF89a\x01\x00\x01\x00";
    let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";

    assert_eq!(detect_image_ext(png), Some(("png", "image/png")));
    assert_eq!(detect_image_ext(jpg), Some(("jpg", "image/jpeg")));
    assert_eq!(detect_image_ext(gif87), Some(("gif", "image/gif")));
    assert_eq!(detect_image_ext(gif89), Some(("gif", "image/gif")));
    assert_eq!(detect_image_ext(webp), Some(("webp", "image/webp")));

    assert_eq!(detect_image_ext(b""), None);
    assert_eq!(detect_image_ext(b"<svg xmlns='x'></svg>"), None);
    assert_eq!(detect_image_ext(b"<!doctype html><script>alert(1)</script>"), None);
    assert_eq!(detect_image_ext(b"RIFF\x00\x00\x00\x00WAVE"), None);

    let (storage, _dir) = test_storage();
    let org_id = Id::new_v4();

    let (url, mime) = save_note_image(&storage, org_id, png).expect("save png");
    assert_eq!(mime, "image/png");
    let rel = storage_rel_from_url(&url).expect("safe rel");
    assert!(rel.starts_with(&format!("{org_id}/notes/")));
    assert!(rel.ends_with(".png"));
    assert_eq!(storage.get("local", rel).expect("read back"), png);

    let err_empty = save_note_image(&storage, org_id, b"").unwrap_err();
    assert!(matches!(err_empty, KejianError::BadRequest(_)));

    let err_svg = save_note_image(&storage, org_id, b"<svg></svg>").unwrap_err();
    assert!(matches!(err_svg, KejianError::BadRequest(_)));

    let mut oversized = vec![0u8; MAX_NOTE_IMAGE_BYTES + 1];
    oversized[..png.len()].copy_from_slice(png);
    let err_big = save_note_image(&storage, org_id, &oversized).unwrap_err();
    assert!(matches!(err_big, KejianError::BadRequest(_)));

    assert_eq!(storage_rel_from_url("/storage/local/"), None);
    assert_eq!(storage_rel_from_url("/storage/local//etc/passwd"), None);
    assert_eq!(storage_rel_from_url("/storage/local/../secret.png"), None);
    assert_eq!(storage_rel_from_url("/storage/local/a/../../secret.png"), None);
    assert_eq!(storage_rel_from_url("/storage/local/a\\b.png"), None);
    assert_eq!(storage_rel_from_url("/storage/private/a.png"), None);
}

#[test]
fn image_width_resize_roundtrip_and_sanitize() {
    let mut s = RichEditorSession::from_markdown("", "t");
    let url = "/storage/local/org-1/notes/resize.png";
    s.insert_image(url, Some("可缩放图"));

    let img_id = s
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Image { .. }).then_some(b.id))
        .expect("image block");

    assert_eq!(s.image_width_of(img_id), None);
    assert!(s.set_image_width(img_id, Some(320.4)));
    assert_eq!(s.image_width_of(img_id), Some(320.0));

    let md = s.to_markdown();
    assert!(md.contains("width=\"320\""), "expected width attr in markdown:\n{md}");
    assert!(md.contains(url), "expected url in markdown:\n{md}");

    let reparsed = RichEditorSession::from_markdown(&md, "t");
    let re_id = reparsed
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Image { .. }).then_some(b.id))
        .expect("reparsed image block");
    assert_eq!(reparsed.image_width_of(re_id), Some(320.0));

    let safe_html = kejian_notes::sanitize::markdown_to_safe_html(&md, "t");
    assert!(safe_html.contains("width=\"320\""), "expected safe width in html: {safe_html}");
    kejian_notes::sanitize::assert_no_active_payload(&safe_html).unwrap();

    // Reject malicious width attributes in sanitize self-check
    assert!(
        kejian_notes::sanitize::assert_no_active_payload("<img src=\"a.png\" width=\"10px;alert(1)\">")
            .is_err()
    );

    // Resetting to None emits standard Markdown ![alt](src)
    assert!(s.set_image_width(img_id, None));
    assert_eq!(s.image_width_of(img_id), None);
    let reset_md = s.to_markdown();
    assert!(reset_md.contains("![可缩放图](/storage/local/org-1/notes/resize.png)"), "got:\n{reset_md}");
}

#[test]
fn siyuan_wikilink_fold_colors_outline_stats_and_find() {
    let md = "# 一级标题\n\n普通段落 Hello 世界 [[目标笔记]]\n\n- [x] 完成\n- [ ] 待办\n\n> [!tip]\n> 提示内容\n\n```rust\nlet x = 1;\n```\n";
    let mut s = RichEditorSession::from_markdown(md, "t");
    let h1_id = s.doc().blocks[0].id;
    let p_id = s.doc().blocks[1].id;
    let callout_id = s
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Callout { .. }).then_some(b.id))
        .expect("callout");
    let code_id = s
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Code { .. }).then_some(b.id))
        .expect("code");

    // 实时大纲与统计
    let out = s.live_outline();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0], (h1_id, 1, "一级标题".to_string()));
    let st = s.stats();
    assert_eq!(st.todos_done, 1);
    assert_eq!(st.todos_total, 2);
    assert_eq!(st.wikilinks, 1);
    assert!(st.chars > 10 && st.blocks >= 5);

    // 折叠与展开
    assert!(!s.is_folded(h1_id));
    assert!(s.toggle_fold(h1_id));
    assert!(s.is_folded(h1_id));
    assert!(s.toggle_fold(code_id));
    assert!(s.is_folded(code_id));

    // 块背景色 / 代码语言 / 提示框类型
    s.set_block_bg(p_id, Some("light-yellow"));
    assert_eq!(
        s.core().block(p_id).and_then(|b| b.bg.as_ref()).map(|c| c.0.as_str()),
        Some("light-yellow")
    );
    assert!(s.set_code_lang(code_id, "python"));
    assert!(matches!(
        &s.core().block(code_id).unwrap().kind,
        BlockKind::Code { lang, .. } if lang == "python"
    ));
    assert!(s.set_callout_type(callout_id, "warning"));
    assert!(matches!(
        &s.core().block(callout_id).unwrap().kind,
        BlockKind::Callout { md: Some(m), emoji, .. } if m == "warning" && emoji == "⚠️"
    ));

    // 文内不区分大小写查找
    let hits = s.find_matches("hello");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, p_id);
    assert_eq!(&s.core().block(p_id).unwrap().text.text[hits[0].1..hits[0].2], "Hello");

    // 双链触发与补全
    s.set_caret(Pos::new(p_id, s.core().len_of(p_id)));
    s.insert_text(" [[同步");
    let (bid, open_at, q) = s.wikilink_query().expect("wikilink query active");
    assert_eq!(bid, p_id);
    assert_eq!(q, "同步");
    assert!(open_at > 0);
    assert!(s.apply_wikilink("同步协议 3-way 合并记录"));
    assert!(s.wikilink_query().is_none());
    assert!(s.to_markdown().contains("[[同步协议 3-way 合并记录]]"));
}

#[test]
fn docxml_lossless_roundtrip_preserves_colors_fold_image_width_and_anchors() {
    let md = concat!(
        "# 折叠标题\n",
        "\n",
        "彩色重点与高亮\n",
        "\n",
        "参考 [[目标文档]]\n",
        "\n",
        "- [ ] 买牛奶 ^t_abcd1234\n",
        "- @time 09:00-10:30 晨会 ^e_11223344\n",
    );
    let mut s = RichEditorSession::from_markdown(md, "无损文档");
    let h1_id = s.doc().blocks[0].id;
    let p_id = s.doc().blocks[1].id;

    // 折叠标题 + 块背景 + 文字色 + 高亮背景色 + 插入缩放图片
    assert!(s.toggle_fold(h1_id));
    s.set_block_bg(p_id, Some("light-yellow"));
    s.core_mut().sel = Selection {
        anchor: Pos::new(p_id, 0),
        head: Pos::new(p_id, s.core().len_of(p_id)),
    };
    s.set_text_color(Some("red"));
    s.set_bg_color(Some("yellow"));

    let url = "/storage/local/org-1/notes/diagram.png";
    s.move_end(false);
    s.insert_image(url, Some("架构图"));
    let img_id = s
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Image { .. }).then_some(b.id))
        .expect("image block");
    assert!(s.set_image_width(img_id, Some(320.0)));

    let xml = s.to_docxml();
    assert!(kejian_notes::looks_like_docxml(&xml), "expected <title> root:\n{xml}");

    // 往返重新解析 DocxXML：全部富属性与 D13 锚点 100% 无损保留
    let reloaded = RichEditorSession::from_docxml(&xml, "无损文档").expect("reload docxml");
    let re_h1 = reloaded.doc().blocks[0].id;
    let re_p = &reloaded.doc().blocks[1];
    assert!(reloaded.is_folded(re_h1), "folded state lost");
    assert_eq!(
        re_p.bg.as_ref().map(|c| c.0.as_str()),
        Some("light-yellow"),
        "block bg lost"
    );
    assert!(
        re_p.text
            .runs
            .iter()
            .any(|r| r.marks.text_color.as_ref().map(|c| c.0.as_str()) == Some("red")),
        "text_color lost"
    );
    assert!(
        re_p.text
            .runs
            .iter()
            .any(|r| r.marks.bg_color.as_ref().map(|c| c.0.as_str()) == Some("yellow")),
        "bg_color lost"
    );

    let re_img_id = reloaded
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Image { .. }).then_some(b.id))
        .expect("reloaded image block");
    assert_eq!(reloaded.image_width_of(re_img_id), Some(320.0), "image width lost");

    let re_todo = reloaded
        .doc()
        .blocks
        .iter()
        .find(|b| matches!(b.kind, BlockKind::Todo { .. }))
        .expect("reloaded todo");
    assert_eq!(reloaded.anchor_of(re_todo.id), Some("^t_abcd1234"));

    let re_time = reloaded
        .doc()
        .blocks
        .iter()
        .find(|b| b.text.text.starts_with("@time"))
        .expect("reloaded @time");
    assert_eq!(reloaded.anchor_of(re_time.id), Some("^e_11223344"));

    // 双链提取与干净 Markdown 导出均正常
    assert_eq!(kejian_notes::wiki_links(&xml), vec!["目标文档".to_string()]);
    let md_out = reloaded.to_markdown();
    assert!(!md_out.contains("<title"), "to_markdown leaked xml:\n{md_out}");
    assert!(md_out.contains("[[目标文档]]"), "got:\n{md_out}");
    assert!(md_out.contains("^t_abcd1234"), "got:\n{md_out}");
    assert!(md_out.contains("^e_11223344"), "got:\n{md_out}");
    assert!(md_out.contains("width=\"320\""), "got:\n{md_out}");
}

#[test]
fn quiet_md_columns_align_autolink_move_and_replace_roundtrip() {
    use kejian_notes::rich_editor::Align;

    let mut s = RichEditorSession::from_markdown("旧词 甲\n\n旧词 乙\n", "Quiet 特性");
    let b0 = s.doc().blocks[0].id;
    let b1 = s.doc().blocks[1].id;

    // 1. autolink on space
    s.set_caret(Pos::new(b0, s.core().len_of(b0)));
    s.insert_text(" https://example.com ");
    let linked = s
        .core()
        .block(b0)
        .unwrap()
        .text
        .runs
        .iter()
        .any(|r| r.marks.link.as_deref() == Some("https://example.com"));
    assert!(linked, "expected autolink on space: {:?}", s.core().block(b0).unwrap().text);

    // 2. soft line break (Shift+Enter)
    let before_blocks = s.doc().blocks.len();
    s.soft_line_break();
    s.insert_text("续行");
    assert_eq!(s.doc().blocks.len(), before_blocks);
    assert!(s.core().block(b0).unwrap().text.text.contains('\n'));

    // 3. block horizontal alignment roundtrips through DocxXML
    s.set_block_align(b0, Align::Center);
    assert_eq!(s.block_align(b0), Align::Center);

    // 4. insert_columns(2) creates <grid><column>...</column></grid>
    s.set_caret(Pos::new(b1, s.core().len_of(b1)));
    s.insert_columns(2);
    let grid_id = s
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Grid).then_some(b.id))
        .expect("grid block inserted");
    let first_col_para = s.core().block(grid_id).unwrap().children[0].children[0].id;

    // 5. move_block_to reorders and rejects self / descendant drop
    assert!(!s.move_block_to(grid_id, grid_id, true));
    assert!(!s.move_block_to(grid_id, first_col_para, true));
    assert!(s.move_block_to(b1, b0, false));
    assert_eq!(s.doc().blocks[0].id, b1);

    // 6. replace_all
    let replaced = s.replace_all("旧词", "新词");
    assert_eq!(replaced, 2);

    // 7. DocxXML roundtrip preserves align="center" + grid/column + autolink + replaced text
    let xml = s.to_docxml();
    assert!(xml.contains("<grid>") && xml.contains("<column"), "got:\n{xml}");
    assert!(xml.contains("align=\"center\""), "got:\n{xml}");
    assert!(xml.contains("新词"), "got:\n{xml}");
    assert!(!xml.contains("旧词"), "got:\n{xml}");

    let reloaded = RichEditorSession::from_docxml(&xml, "Quiet 特性").expect("reload");
    assert!(reloaded.doc().blocks.iter().any(|b| b.align == Align::Center));
    assert!(reloaded.doc().blocks.iter().any(|b| matches!(b.kind, BlockKind::Grid)));
}

#[test]
fn notion_math_database_toggle_toc_and_page_cover_roundtrip() {
    use kejian_core::enums::NoteFormat;
    use kejian_notes::database::{
        self, db_add_column, db_set_cell_text, FieldType, Value as DbValue,
    };
    use kejian_notes::render_latex_unicode;
    use kejian_notes::sanitize::{assert_no_active_payload, note_to_safe_html};

    // 1. Unicode LaTeX renderer handles fractions, roots, Greek, scripts, and unbalanced braces
    assert_eq!(render_latex_unicode(r"\alpha + \beta \le \sqrt{x}"), "α + β ≤ √x");
    assert_eq!(render_latex_unicode(r"\sum_{i=1}^n x_i"), "∑ᵢ₌₁ⁿ xᵢ");
    assert_eq!(render_latex_unicode(r"\frac{a}{b} + x^2 + y_1"), "a/b + x² + y₁");
    let _ = render_latex_unicode(r"\frac{unclosed{x");

    let mut s = RichEditorSession::from_markdown("# 总览\n\n正文开始\n", "Notion 综合");
    let h1_id = s.doc().blocks[0].id;
    let p_id = s.doc().blocks[1].id;

    // 2. Page icon & cover
    s.set_doc_icon(Some("🚀"));
    s.set_doc_cover(Some("gradient:ocean"));
    assert_eq!(s.doc_icon(), Some("🚀"));
    assert_eq!(s.doc_cover(), Some("gradient:ocean"));

    // 3. Inline & display equations
    s.set_caret(Pos::new(p_id, s.core().len_of(p_id)));
    let inline_pos = s
        .insert_inline_equation(r"\alpha^2 + \beta^2")
        .expect("inline eq");
    assert_eq!(s.equation_at(inline_pos).as_deref(), Some(r"\alpha^2 + \beta^2"));
    let disp_pos = s
        .insert_display_equation(r"\sum_{i=1}^n x_i^2")
        .expect("display eq");
    assert_eq!(s.equation_at(disp_pos).as_deref(), Some(r"\sum_{i=1}^n x_i^2"));

    // 4. Toggle, TOC, Countdown
    s.insert_toggle();
    s.insert_toc();
    s.insert_countdown();
    assert!(!s.live_outline().is_empty());
    assert_eq!(s.live_outline()[0].0, h1_id);

    // 5. Inline database + formula recalculation + new formula column
    let db_id = s.insert_database("冲刺排期表", false);
    let mut base = s.inline_db(db_id).expect("parse db");
    let tbl = &base.tables[0];
    let hours_fid = tbl.fields.iter().find(|f| f.name == "工时").unwrap().id;
    let cost_fid = tbl.fields.iter().find(|f| f.name == "预估成本").unwrap().id;
    let rec0 = tbl.records[0].id;
    assert_eq!(tbl.records[0].get(cost_fid), &DbValue::Number(400.0));

    assert!(db_set_cell_text(&mut base, rec0, hours_fid, "10"));
    assert_eq!(base.tables[0].records[0].get(cost_fid), &DbValue::Number(2000.0));

    let tax_fid =
        db_add_column(&mut base, "含税成本", FieldType::Formula, Some("{预估成本} * 1.1"))
            .expect("add formula column");
    assert!(matches!(
        base.tables[0].records[0].get(tax_fid),
        DbValue::Number(v) if (*v - 2200.0).abs() < 1e-6
    ));

    // XSS payload stored in database cell must be escaped in HTML output
    let name_fid = base.tables[0].fields[0].id;
    assert!(db_set_cell_text(&mut base, rec0, name_fid, "<script>alert(1)</script>"));
    assert!(s.update_inline_db(db_id, &base));

    // 6. Lossless DocxXML roundtrip
    let xml = s.to_docxml();
    assert!(xml.contains("<latex"), "missing <latex> in:\n{xml}");
    assert!(xml.contains(&format!("<{}>", database::INLINE_DB_TAG)), "missing db tag:\n{xml}");
    assert!(xml.contains(&format!("<{}/>", database::INLINE_TOC_TAG)) || xml.contains(&format!("<{}>", database::INLINE_TOC_TAG)), "missing toc tag:\n{xml}");
    assert!(xml.contains("gradient:ocean"), "missing cover:\n{xml}");

    let reloaded = RichEditorSession::from_docxml(&xml, "Notion 综合").expect("reload docxml");
    assert_eq!(reloaded.doc_icon(), Some("🚀"));
    assert_eq!(reloaded.doc_cover(), Some("gradient:ocean"));
    let reloaded_db = reloaded
        .doc()
        .blocks
        .iter()
        .find_map(|b| reloaded.inline_db(b.id))
        .expect("reloaded db");
    assert_eq!(reloaded_db.tables[0].records[0].get(cost_fid), &DbValue::Number(2000.0));
    assert!(matches!(
        reloaded_db.tables[0].records[0].get(tax_fid),
        DbValue::Number(v) if (*v - 2200.0).abs() < 1e-6
    ));

    // 7. Markdown export, plain text search index, and XSS-safe HTML
    let md = kejian_notes::engine::doc_to_markdown(&xml, "Notion 综合", NoteFormat::Docxml);
    assert!(md.contains("冲刺排期表"), "md missing db title:\n{md}");
    assert!(md.contains("含税成本"), "md missing formula column:\n{md}");

    let plain = kejian_notes::engine::plain_text(&xml, "Notion 综合");
    assert!(plain.contains("2000"), "plain text missing formula value:\n{plain}");

    let html = note_to_safe_html(&xml, "Notion 综合", NoteFormat::Docxml);
    assert!(html.contains("<table"), "html missing db table:\n{html}");
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "html did not escape script:\n{html}");
    assert_no_active_payload(&html).expect("safe html");
}

#[test]
fn multi_column_nested_add_delete_set_count_and_exit_container() {
    let mut s = RichEditorSession::from_markdown("", "多栏测试");

    // 1. 插入两栏布局，并确认末尾自动补建了可编辑段落
    s.insert_columns(2);
    assert_eq!(s.doc().blocks.len(), 2, "expected grid + trailing paragraph");
    let outer_grid_id = s.doc().blocks[0].id;
    let info = s.active_grid_info().expect("in outer grid");
    assert_eq!(info.grid_id, outer_grid_id);
    assert_eq!(info.col_count, 2);
    assert_eq!(info.nesting_depth, 1);

    // 2. 切到右栏并在其中再插入嵌套两栏布局
    assert!(s.focus_adjacent_column(1));
    assert_eq!(s.active_grid_info().unwrap().col_index, 1);
    s.insert_columns(2);
    let inner_info = s.active_grid_info().expect("in inner nested grid");
    assert_eq!(inner_info.nesting_depth, 2);
    assert_eq!(inner_info.outermost_grid_id, outer_grid_id);
    assert_ne!(inner_info.grid_id, outer_grid_id);

    // 3. 动态增栏至 5 栏，检查比例总和为 1.0
    assert!(s.add_column_in_active_grid(true));
    assert_eq!(s.active_grid_info().unwrap().col_count, 3);
    assert!(s.set_active_grid_columns(5));
    let info5 = s.active_grid_info().unwrap();
    assert_eq!(info5.col_count, 5);
    let ratios = s.core().column_ratios(info5.grid_id);
    let sum: f32 = ratios.iter().sum();
    assert!((sum - 1.0).abs() < 0.01, "ratios sum={sum}, ratios={ratios:?}");

    // 缩减到 3 栏，确认内容无损迁移且比率均分
    s.insert_text("末栏待迁移内容");
    assert!(s.set_active_grid_columns(3));
    assert_eq!(s.active_grid_info().unwrap().col_count, 3);
    let xml = s.to_docxml();
    assert!(xml.contains("末栏待迁移内容"), "shrinking lost content:\n{xml}");

    // 4. 连续两次 exit_container_block：第一次跳出内层嵌套分栏到外层右栏，第二次跳出外层分栏到顶层段落
    assert!(s.exit_container_block());
    let after_first_exit = s.active_grid_info().expect("still in outer right column");
    assert_eq!(after_first_exit.nesting_depth, 1);
    assert_eq!(after_first_exit.grid_id, outer_grid_id);

    assert!(s.exit_container_block());
    assert!(s.active_grid_info().is_none(), "expected to exit outer grid to top level");
    s.insert_text("已跳出到正文");

    // 5. 从代码块与表格内跳出容器
    s.turn_current_into(RichBlockKind::Code("rust".into()));
    assert!(s.exit_container_block());
    assert!(!matches!(s.active_block_kind(), Some(RichBlockKind::Code { .. })));

    s.insert_table(2, 2);
    assert!(s.in_table());
    assert!(s.exit_container_block());
    assert!(!s.in_table());

    // 6. 删除 2 栏之一会自动拆解网格为普通块
    s.insert_columns(2);
    let g2 = s.active_grid_info().unwrap().grid_id;
    s.insert_text("保留内容");
    assert!(s.delete_active_column());
    assert!(s.active_grid_info().is_none());
    assert!(s.core().block(g2).is_none(), "1-col grid should dissolve");

    // DocxXML 无损往返
    let reloaded = RichEditorSession::from_docxml(&xml, "多栏测试").expect("reload");
    assert!(reloaded.to_docxml().contains("<grid>"));
    assert!(reloaded.to_docxml().contains("末栏待迁移内容"));
}

#[test]
fn siyuan_style_chinese_wikilink_slash_block_and_inline_shortcuts() {
    // 1. 双链触发：[[ / 【【 / 【[ / （（，以及单 【 不触发
    let mut s = RichEditorSession::from_markdown("", "中文双链");
    s.insert_text("【重要】");
    assert!(s.wikilink_query().is_none(), "single 【 must not trigger wikilink");

    s.enter();
    s.insert_text("【【");
    assert_eq!(s.wikilink_query().map(|(_, _, q)| q), Some(String::new()));
    s.insert_text("刻简");
    assert_eq!(s.wikilink_query().map(|(_, _, q)| q), Some("刻简".to_string()));
    // 模拟 IME 自动配对尾随 】】
    let head = s.core().sel.head;
    s.core_mut().replace_in_block(head.block, head.offset..head.offset, "】】");
    s.core_mut().sel = Selection::caret(head);
    assert!(s.apply_wikilink("刻简架构"));
    assert_eq!(s.core().block(head.block).unwrap().text.text, "[[刻简架构]]");

    // 完整手打 【【目标】】 与 （（目标）） 自动归一化为 [[目标]]
    s.enter();
    s.insert_text("【【研发周报】】");
    let b_wl1 = s.current_block_id();
    assert_eq!(s.core().block(b_wl1).unwrap().text.text, "[[研发周报]]");

    s.enter();
    s.insert_text("（（季度复盘））");
    let b_wl2 = s.current_block_id();
    assert_eq!(s.core().block(b_wl2).unwrap().text.text, "[[季度复盘]]");

    // 2. 斜杠菜单中文触发（、 / ／）+ 正文顿号不误触 + 拼音过滤
    let mut sl = RichEditorSession::from_markdown("", "斜杠中文");
    sl.insert_text("苹果、香蕉");
    assert!(sl.slash_query().is_none(), "inline 苹果、香蕉 must not trigger slash");

    sl.enter();
    sl.insert_text("、bt");
    assert_eq!(sl.slash_query().map(|(_, _, q)| q), Some("bt".to_string()));
    let bt_hits = slash_items("bt");
    assert!(
        bt_hits.iter().any(|i| i.label.contains("标题")),
        "expected pinyin bt -> 标题, got {bt_hits:?}"
    );
    let dm_hits = slash_items("dm");
    assert!(
        dm_hits.iter().any(|i| i.cmd == SlashCommand::Code),
        "expected pinyin dm -> Code, got {dm_hits:?}"
    );

    sl.enter();
    sl.insert_text("空格 ／");
    assert_eq!(sl.slash_query().map(|(_, _, q)| q), Some(String::new()));

    // 3. 中文块级快捷（＃ / 【】 / 【x】 / 》 / 1、 / ···rust / ——— / ￥￥ / 全角空格）
    let mut bk = RichEditorSession::from_markdown("", "中文块");
    bk.insert_text("＃ ");
    assert_eq!(bk.active_block_kind(), Some(RichBlockKind::Heading(1)));

    bk.enter();
    bk.insert_text("【】\u{3000}");
    assert!(matches!(bk.core().kind_of(bk.current_block_id()), Some(BlockKind::Todo { done: false })));

    bk.enter();
    bk.insert_text("【x】 ");
    assert!(matches!(bk.core().kind_of(bk.current_block_id()), Some(BlockKind::Todo { done: true })));

    bk.enter();
    bk.insert_text("》 ");
    assert_eq!(bk.active_block_kind(), Some(RichBlockKind::Quote));

    bk.enter();
    bk.insert_text("1、 ");
    assert!(matches!(bk.core().kind_of(bk.current_block_id()), Some(BlockKind::Ordered { .. })));

    bk.enter();
    bk.insert_text("···rust ");
    assert!(matches!(bk.core().kind_of(bk.current_block_id()), Some(BlockKind::Code { lang, .. }) if lang.eq_ignore_ascii_case("rust")));

    // 4. Enter 触发代码块、分割线、块级公式
    let mut en = RichEditorSession::from_markdown("", "回车块");
    en.insert_text("···py");
    en.enter();
    assert!(matches!(en.core().kind_of(en.current_block_id()), Some(BlockKind::Code { lang, .. }) if lang.eq_ignore_ascii_case("python")));

    let mut dv = RichEditorSession::from_markdown("", "分割线");
    dv.insert_text("———");
    dv.enter();
    assert!(dv.doc().blocks.iter().any(|b| matches!(b.kind, BlockKind::Divider)));

    let mut eq = RichEditorSession::from_markdown("", "公式块");
    eq.insert_text("￥￥");
    eq.enter();
    let eq_id = eq.current_block_id();
    assert!(eq.core().text_of(eq_id).unwrap().spans().any(|(_, m)| m.inline.is_some()));

    // 5. 中文行内快捷（＊＊粗体＊＊、～～删除线～～、··代码··、｀代码｀、＝＝高亮＝＝、￥公式￥）
    let mut inl = RichEditorSession::from_markdown("", "行内中文");
    inl.insert_text("＊＊加粗＊＊");
    let b0 = inl.current_block_id();
    assert!(inl.core().block(b0).unwrap().text.runs.iter().any(|r| r.marks.bold));

    inl.enter();
    inl.insert_text("～～删除～～");
    let b1 = inl.current_block_id();
    assert!(inl.core().block(b1).unwrap().text.runs.iter().any(|r| r.marks.strike));

    inl.enter();
    inl.insert_text("··let x··");
    let b2 = inl.current_block_id();
    assert!(inl.core().block(b2).unwrap().text.runs.iter().any(|r| r.marks.code));

    inl.enter();
    inl.insert_text("｀fn foo｀");
    let b3 = inl.current_block_id();
    assert!(inl.core().block(b3).unwrap().text.runs.iter().any(|r| r.marks.code));

    inl.enter();
    inl.insert_text("＝＝重点＝＝");
    let b4 = inl.current_block_id();
    assert!(inl.core().block(b4).unwrap().text.runs.iter().any(|r| r.marks.bg_color.is_some()));

    inl.enter();
    for ch in "￥a+b￥".chars() {
        inl.insert_text(&ch.to_string());
    }
    let b5 = inl.current_block_id();
    assert!(inl.core().block(b5).unwrap().text.spans().any(|(_, m)| {
        m.inline.as_ref().and_then(kejian_notes::fdl_core::model::Inline::equation) == Some("a+b")
    }));

    // 保护规则：约翰·史密斯 与 ￥100 不得误触
    inl.enter();
    inl.insert_text("约翰·史密斯 ￥100");
    let b6 = inl.current_block_id();
    let t6 = inl.core().block(b6).unwrap();
    assert_eq!(t6.text.text, "约翰·史密斯 ￥100");
    assert!(t6.text.runs.iter().all(|r| !r.marks.code && r.marks.inline.is_none()));

    // 6. 中文分割线原地替换不残留多余空段落
    let mut dv2 = RichEditorSession::from_markdown("", "分割线无空段");
    dv2.insert_text("——— ");
    assert!(
        matches!(dv2.doc().blocks[0].kind, BlockKind::Divider),
        "divider should replace paragraph in place, got: {:?}",
        dv2.doc().blocks.iter().map(|b| &b.kind).collect::<Vec<_>>()
    );

    // 7. 混合括号双链补全尾随消费无残留；完整 【【目标】】 自动规范化为 [[目标]]
    for (prefix, suffix) in [
        ("【[目标", "]】"),
        ("[【目标", "】]"),
        ("【【目标", "]"),
        ("【【目标", "】]"),
    ] {
        let mut wl = RichEditorSession::from_markdown("", "混合双链");
        wl.insert_text(prefix);
        wl.insert_text(suffix);
        let b = wl.current_block_id();
        let offset = prefix.len();
        wl.set_caret(Pos::new(b, offset));
        assert!(wl.apply_wikilink("目标"), "apply_wikilink failed for {prefix}{suffix}");
        let txt = wl.core().block(b).unwrap().text.text.clone();
        assert_eq!(txt, "[[目标]]", "leftover chars for {prefix}{suffix}: {txt:?}");
    }
    {
        let mut wl = RichEditorSession::from_markdown("", "自动规范化双链");
        wl.insert_text("【【目标");
        wl.insert_text("】】");
        let b = wl.current_block_id();
        assert_eq!(wl.core().block(b).unwrap().text.text, "[[目标]]");
    }

    // 8. 未闭合 $ 公式内不转换 【【x】】；＃×7 不误转；￥1,000 金额保护；【X】 大写待办
    let mut guard = RichEditorSession::from_markdown("", "守卫测试");
    guard.insert_text("$a + ");
    guard.insert_text("【【x】】");
    let gb0 = guard.current_block_id();
    assert!(
        guard.core().block(gb0).unwrap().text.text.contains("【【x】】"),
        "must not normalize wikilink inside unclosed math"
    );

    guard.enter();
    guard.insert_text("＃＃＃＃＃＃＃＃＃＃ ");
    let gb1 = guard.current_block_id();
    assert!(matches!(guard.core().block(gb1).unwrap().kind, BlockKind::Text));

    guard.enter();
    guard.insert_text("＃＃＃＃＃＃＃\u{3000}");
    let gb1_fw = guard.current_block_id();
    assert!(matches!(guard.core().block(gb1_fw).unwrap().kind, BlockKind::Text));

    guard.enter();
    guard.insert_text("￥1,000");
    let gb2 = guard.current_block_id();
    assert_eq!(guard.core().block(gb2).unwrap().text.text, "￥1,000");
    assert!(guard.core().block(gb2).unwrap().text.runs.iter().all(|r| r.marks.inline.is_none()));

    guard.enter();
    guard.insert_text("【X】 ");
    let gb3 = guard.current_block_id();
    assert!(matches!(guard.core().block(gb3).unwrap().kind, BlockKind::Todo { done: true }));
}

#[test]
fn instant_chinese_todo_brackets_and_restore_on_backspace_delete() {
    // 1. 无需空格：输入 `【` + `】` 即刻转为待办；紧随的习惯性空格被吞掉
    let mut s = RichEditorSession::from_markdown("", "即时待办");
    s.insert_text("【");
    let b0 = s.current_block_id();
    assert!(matches!(s.core().block(b0).unwrap().kind, BlockKind::Text));
    s.insert_text("】");
    assert!(matches!(s.core().block(b0).unwrap().kind, BlockKind::Todo { done: false }));
    assert_eq!(s.core().block(b0).unwrap().text.text, "");
    s.insert_text(" ");
    assert_eq!(s.core().block(b0).unwrap().text.text, "");

    // 2. 按 Backspace 恢复为普通文本 `【】` 并抑制二次误转；清空后可再次触发
    s.backspace();
    assert!(matches!(s.core().block(b0).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b0).unwrap().text.text, "【】");
    assert_eq!(s.core().sel.head.offset, "【】".len());
    s.insert_text(" ");
    assert!(matches!(s.core().block(b0).unwrap().kind, BlockKind::Text));
    // 删空后再输入 `【】` 仍能正常转换
    for _ in 0..3 {
        s.backspace();
    }
    assert_eq!(s.core().block(b0).unwrap().text.text, "");
    s.insert_text("【】");
    assert!(matches!(s.core().block(b0).unwrap().kind, BlockKind::Todo { done: false }));

    // 3. IME 一次性提交 `【】买菜` 即刻转换并保留正文；光标回行首按 Backspace 恢复 `【】买菜`
    s.enter();
    let b1 = s.current_block_id();
    s.insert_text("【】买菜");
    assert!(matches!(s.core().block(b1).unwrap().kind, BlockKind::Todo { done: false }));
    assert_eq!(s.core().block(b1).unwrap().text.text, "买菜");
    s.set_caret(Pos::new(b1, 0));
    s.backspace();
    assert!(matches!(s.core().block(b1).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b1).unwrap().text.text, "【】买菜");
    assert_eq!(s.core().sel.head.offset, "【】".len());

    // 4. `【x】` 与 `【X】` 无需空格直接转为已完成待办；Delete 还原 `【x】`
    let b1_len = s.core().block(b1).unwrap().text.len();
    s.set_caret(Pos::new(b1, b1_len));
    s.enter();
    let b2 = s.current_block_id();
    s.insert_text("【x】");
    assert!(matches!(s.core().block(b2).unwrap().kind, BlockKind::Todo { done: true }));
    s.delete_forward();
    assert!(matches!(s.core().block(b2).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b2).unwrap().text.text, "【x】");

    // 5. 守卫：`【重要】`、`请看【】`、`【【目标】】` 不得误转为待办
    s.enter();
    let b3 = s.current_block_id();
    s.insert_text("【重要】");
    assert!(matches!(s.core().block(b3).unwrap().kind, BlockKind::Text));
    s.enter();
    let b4 = s.current_block_id();
    s.insert_text("请看【】");
    assert!(matches!(s.core().block(b4).unwrap().kind, BlockKind::Text));
    s.enter();
    let b5 = s.current_block_id();
    s.insert_text("【【目标】】");
    assert!(matches!(s.core().block(b5).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b5).unwrap().text.text, "[[目标]]");

    // 6. macOS 中文输入法自动配对 `【】` 后紧随合成 Left 键：光标停留在当前待办行，绝不跳回上一行
    s.enter();
    let b6 = s.current_block_id();
    s.insert_text("【】");
    assert!(matches!(s.core().block(b6).unwrap().kind, BlockKind::Todo { done: false }));
    s.move_caret_left(false);
    assert_eq!(s.current_block_id(), b6, "synthetic Left after 【】 must not jump to previous line");
    assert_eq!(s.core().sel.head.offset, 0);
    // 再按一次左键才正常跳回上一行 b5
    s.move_caret_left(false);
    assert_eq!(s.current_block_id(), b5);
    // 且若未移走而是直接退格，仍可还原 `【】`
    s.enter();
    let b7 = s.current_block_id();
    s.insert_text("【】");
    s.move_caret_left(false);
    assert_eq!(s.current_block_id(), b7);
    s.backspace();
    assert!(matches!(s.core().block(b7).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b7).unwrap().text.text, "【】");

    // 7. 行首连按两次 `[`（`【】` + `Left` + `【】` + `Left`）自动升格为双链 `【【|】】`
    s.enter();
    let b8 = s.current_block_id();
    s.insert_text("【】");
    s.move_caret_left(false);
    s.insert_text("【】");
    s.move_caret_left(false);
    assert!(matches!(s.core().block(b8).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b8).unwrap().text.text, "【【】】");
    assert_eq!(s.core().sel.head.offset, "【【".len());
    assert!(s.wikilink_query().is_some(), "escalated 【【|】】 must activate wikilink query");
    assert!(s.apply_wikilink("目标"));
    assert_eq!(s.core().block(b8).unwrap().text.text, "[[目标]]");

    // 非自动配对场景：`【】` 后再敲单个 `【` 升格为 `【【`
    s.enter();
    let b9 = s.current_block_id();
    s.insert_text("【】");
    s.insert_text("【");
    assert!(matches!(s.core().block(b9).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b9).unwrap().text.text, "【【");
    assert!(s.wikilink_query().is_some());

    // 8. 输入正文后回行首：`Delete` 正常删首字符，`Backspace` 仍可撤销待办恢复 `【】`
    s.enter();
    let b10 = s.current_block_id();
    s.insert_text("【】");
    s.insert_text("买菜");
    s.set_caret(Pos::new(b10, 0));
    s.delete_forward();
    assert!(matches!(s.core().block(b10).unwrap().kind, BlockKind::Todo { done: false }));
    assert_eq!(s.core().block(b10).unwrap().text.text, "菜");
    s.backspace();
    assert!(matches!(s.core().block(b10).unwrap().kind, BlockKind::Text));
    assert_eq!(s.core().block(b10).unwrap().text.text, "【】菜");

    // 9. undo() 后清空旧待办起源状态，退格不再凭空插入旧括号
    s.enter();
    let b11 = s.current_block_id();
    s.insert_text("【】");
    assert!(matches!(s.core().block(b11).unwrap().kind, BlockKind::Todo { done: false }));
    assert!(s.undo());
    // 确认退格在撤销后的状态不会异常多出重复括号
    let text_after_undo = s.core().block(s.current_block_id()).unwrap().text.text.clone();
    assert!(!text_after_undo.contains("【】【】"));
}
