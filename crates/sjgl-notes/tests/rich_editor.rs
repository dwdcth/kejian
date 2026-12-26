use sjgl_core::storage::{Storage, StorageDisk};
use sjgl_core::{Id, SjglError};
use sjgl_notes::fdl_core::editor::core::{Pos, Selection};
use sjgl_notes::fdl_core::model::BlockKind;
use sjgl_notes::image_store::{
    detect_image_ext, save_note_image, storage_rel_from_url, MAX_NOTE_IMAGE_BYTES,
};
use sjgl_notes::rich_editor::slash_items;
use sjgl_notes::{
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
    assert!(matches!(err, SjglError::BadRequest(_)));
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
    assert!(matches!(err_empty, SjglError::BadRequest(_)));

    let err_svg = save_note_image(&storage, org_id, b"<svg></svg>").unwrap_err();
    assert!(matches!(err_svg, SjglError::BadRequest(_)));

    let mut oversized = vec![0u8; MAX_NOTE_IMAGE_BYTES + 1];
    oversized[..png.len()].copy_from_slice(png);
    let err_big = save_note_image(&storage, org_id, &oversized).unwrap_err();
    assert!(matches!(err_big, SjglError::BadRequest(_)));

    assert_eq!(storage_rel_from_url("/storage/local/"), None);
    assert_eq!(storage_rel_from_url("/storage/local//etc/passwd"), None);
    assert_eq!(storage_rel_from_url("/storage/local/../secret.png"), None);
    assert_eq!(storage_rel_from_url("/storage/local/a/../../secret.png"), None);
    assert_eq!(storage_rel_from_url("/storage/local/a\\b.png"), None);
    assert_eq!(storage_rel_from_url("/storage/private/a.png"), None);
}
