//! `kejian_ui::rich_canvas::NoteCanvasState` 无头离屏渲染与交互测试。

use std::collections::HashSet;

use cpui::{App, Context, Frame, Key, Offscreen, Rect, Shortcut, Sizing, Theme, Ui};
use kejian_notes::fdl_core::model::BlockKind;
use kejian_notes::rich_editor::slash_items;
use kejian_notes::SlashCommand;
use kejian_ui::rich_canvas::{CanvasAction, NoteCanvasState, NOTE_CANVAS_TAG};
use kejian_ui::theme::build_theme;

const SAMPLE_MD: &str = "\
# 产品迭代周报

这是一段包含 **加粗**、*斜体*、`行内代码`、~~删除线~~ 与普通中文混排 English wrapping 的正文段落。

## 本周待办

- [ ] 完成富文本画布离屏验收 ^t_abcd1234
- [x] 打通双向同步锚点 ^t_0f1e2d3c
- @time @45m 架构评审与接口冻结 ^e_11223344
- 普通无序列表项
1. 有序列表第一项
2. 有序列表第二项

> 引用块：保持零 WebKitGTK 动态依赖与纯 CPU 高帧率绘制。

> [!tip]
> 这是一个提示框，用于展示关键约束与快捷键。

```rust
fn main() {
    let answer = 42;
    let _ = answer;
}
```

| 模块 | 状态 | 备注 |
| --- | --- | --- |
| rich_canvas | 进行中 | 支持 IME 与 D13 |
| image_store | 已完成 | 魔数校验 + 缓存 |

---

![架构草图](/storage/local/missing/architecture-demo.png)
";

struct HarnessApp {
    canvas: NoteCanvasState,
    theme: Theme,
    dark: bool,
    actions: Vec<CanvasAction>,
    rev: u64,
}

impl HarnessApp {
    fn new(md: &str, dark: bool) -> Self {
        let theme = build_theme(dark, 0x3B63D6, false);
        Self {
            canvas: NoteCanvasState::new_from_markdown(None, "周报", md),
            theme,
            dark,
            actions: Vec::new(),
            rev: 1,
        }
    }
}

impl App for HarnessApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.set_theme(self.theme);
        let h = self.canvas.content_height();
        let resp = ui
            .custom_area(NOTE_CANVAS_TAG, Sizing::FILL, h)
            .ime()
            .keys(&[Key::Tab, Key::Escape, Key::PageUp, Key::PageDown])
            .track_pointer()
            .opaque()
            .revision(self.canvas.paint_rev(self.dark) ^ self.rev)
            .response();
        let emitted = self.canvas.handle_ui(ui, &resp);
        if !emitted.is_empty() {
            self.rev = self.rev.wrapping_add(1);
            self.actions.extend(emitted);
        }
    }

    fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
        if tag == NOTE_CANVAS_TAG {
            self.canvas.paint(frame, rect, &self.theme, self.dark);
        }
    }
}

fn render_two_frames(app: &mut HarnessApp, w: f32, h: f32) -> Vec<u32> {
    let mut target = Offscreen::new(w, h, 1.0).expect("offscreen target");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, app);
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, app);
    target.snapshot().pixels.clone()
}

#[test]
fn offscreen_renders_rich_markdown_light_and_dark() {
    let mut light_app = HarnessApp::new(SAMPLE_MD, false);
    let light_px = render_two_frames(&mut light_app, 900.0, 980.0);
    let light_unique: HashSet<u32> = light_px.iter().copied().collect();
    assert!(
        light_unique.len() > 16,
        "expected rich light render, got only {} unique colors",
        light_unique.len()
    );
    assert!(light_app.canvas.content_height() > 460.0);

    let mut dark_app = HarnessApp::new(SAMPLE_MD, true);
    let dark_px = render_two_frames(&mut dark_app, 900.0, 980.0);
    let dark_unique: HashSet<u32> = dark_px.iter().copied().collect();
    assert!(
        dark_unique.len() > 16,
        "expected rich dark render, got only {} unique colors",
        dark_unique.len()
    );
    assert_ne!(
        light_px[0], dark_px[0],
        "light and dark canvas backgrounds must differ"
    );

    let md_out = light_app.canvas.to_markdown();
    assert!(md_out.contains("^t_abcd1234"), "missing task anchor in: {md_out}");
    assert!(md_out.contains("^t_0f1e2d3c"), "missing done anchor in: {md_out}");
    assert!(md_out.contains("^e_11223344"), "missing time anchor in: {md_out}");
}

#[test]
fn state_transitions_todo_image_slash_and_sync() {
    let id_a = kejian_core::Id::new_v4();
    let id_b = kejian_core::Id::new_v4();
    let initial = "- [ ] 待办任务 ^t_deadbeef\n\n普通段落\n";
    let mut canvas = NoteCanvasState::new_from_markdown(Some(id_a), "测试", initial);

    assert!(!canvas.has_text_selection());
    assert!(!canvas.dirty);

    // 切换 Todo 状态并验证 D13 锚点无损保留
    let todo_id = canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| matches!(b.kind, BlockKind::Todo { .. }))
        .expect("todo block")
        .id;
    canvas.session.toggle_todo(todo_id);
    canvas.dirty = true;
    let toggled_md = canvas.to_markdown();
    assert!(toggled_md.contains("[x]"), "expected checked todo: {toggled_md}");
    assert!(toggled_md.contains("^t_deadbeef"), "anchor lost: {toggled_md}");

    // 同笔记有未保存修改时，sync_from_markdown 应保护草稿不被覆盖
    canvas.sync_from_markdown(Some(id_a), "测试", "外部旧内容");
    assert!(canvas.to_markdown().contains("^t_deadbeef"));

    // 插入上传图片
    canvas.insert_uploaded_image("/storage/local/org/notes/demo.png", Some("示意图"));
    let img_md = canvas.to_markdown();
    assert!(
        img_md.contains("/storage/local/org/notes/demo.png"),
        "expected image URL in markdown: {img_md}"
    );

    // 切换笔记 ID 时强制重同步并重置 dirty
    canvas.sync_from_markdown(Some(id_b), "新笔记", "");
    assert!(!canvas.dirty);
    assert_eq!(canvas.note_id, Some(id_b));

    // 斜杠命令筛选与执行
    canvas.session.insert_text("/h2");
    let (_, _, q) = canvas.session.slash_query().expect("slash query active");
    assert_eq!(q, "h2");
    let matches = slash_items(&q);
    assert!(matches.iter().any(|item| item.cmd == SlashCommand::Heading2));
    assert!(!canvas.session.apply_slash_command(SlashCommand::Heading2));
    assert!(canvas.session.slash_query().is_none());
    canvas.session.insert_text("二级标题");
    let h2_md = canvas.to_markdown();
    assert!(h2_md.contains("## 二级标题"), "expected h2 markdown: {h2_md}");
}

#[test]
fn keyboard_shortcuts_and_slash_nav_via_offscreen() {
    let mut app = HarnessApp::new("第一行\n\n第二行\n", false);
    let mut target = Offscreen::new(800.0, 560.0, 1.0).expect("offscreen target");
    let mut ctx = Context::new(app.theme);

    // 首帧建立布局，次帧点击画布内获取焦点
    ctx.frame(&mut target, &mut app);
    ctx.input.pointer = Some((120.0, 40.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    // 发送保存快捷键 mod-s
    app.actions.clear();
    ctx.input.push_shortcut(Shortcut::command('s'));
    ctx.frame(&mut target, &mut app);
    assert!(
        app.actions.contains(&CanvasAction::RequestSave),
        "expected RequestSave action, got {:?}",
        app.actions
    );

    // 发送 Tab 缩进并确保产生 DocumentEdited 且未崩
    app.actions.clear();
    ctx.input.push_key(Key::Tab);
    ctx.frame(&mut target, &mut app);
    assert!(
        app.actions.contains(&CanvasAction::DocumentEdited),
        "expected DocumentEdited after Tab, got {:?}",
        app.actions
    );

    // 输入斜杠并测试 Down/Escape 导航与收起
    ctx.input.text.push_str(" /");
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.session.slash_query().is_some());
    ctx.input.push_key(Key::Down);
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.slash_selected_idx, 1);
    ctx.input.push_key(Key::Escape);
    ctx.frame(&mut target, &mut app);
    // 再次调用 invalidate_layout 不应丢失文档内容
    app.canvas.invalidate_layout();
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.to_markdown().contains("第一行"));
}

fn save_offscreen_png(snapshot: &cpui::Snapshot, path: &std::path::Path) {
    let mut rgba = Vec::with_capacity(snapshot.pixels.len() * 4);
    for &px in &snapshot.pixels {
        rgba.push(((px >> 16) & 0xff) as u8);
        rgba.push(((px >> 8) & 0xff) as u8);
        rgba.push((px & 0xff) as u8);
        rgba.push(255);
    }
    image::save_buffer(
        path,
        &rgba,
        snapshot.width,
        snapshot.height,
        image::ColorType::Rgba8,
    )
    .expect("save slash preview PNG");
}

#[test]
fn slash_dropdown_renders_anchored_below_caret_and_flips_near_bottom() {
    let shot_dir = std::env::var_os("KEJIAN_SLASH_SHOT_DIR").map(|d| {
        let p = std::path::PathBuf::from(d);
        std::fs::create_dir_all(&p).expect("create KEJIAN_SLASH_SHOT_DIR");
        p
    });

    // 1. 光标靠上：`/` 下拉菜单应出现在光标下方（浅色 + 深色渲染校验）
    for (dark, slug) in [(false, "light"), (true, "dark")] {
        let mut app = HarnessApp::new("# 新笔记 1\n\n- [ ] 待办事项 +项目 30m\n\n正文草稿", dark);
        app.canvas.set_visible_viewport(0.0, 500.0);
        let mut target = Offscreen::new(820.0, 500.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(app.theme);
        ctx.frame(&mut target, &mut app);

        // 点击第 3 段行尾并回车新建空白段落，再输入 `/`
        ctx.input.pointer = Some((360.0, 112.0));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);

        ctx.input.push_key(Key::Enter);
        ctx.frame(&mut target, &mut app);

        ctx.input.text.push('/');
        ctx.frame(&mut target, &mut app);
        app.rev = app.rev.wrapping_add(1);
        ctx.frame(&mut target, &mut app);

        assert!(app.canvas.slash_menu_visible());
        let card = app.canvas.slash_overlay_card().expect("slash card geom");
        assert!(
            card.y >= 112.0 && card.y + card.h <= 500.0,
            "expected dropdown below top caret within viewport, got {card:?}"
        );
        assert!(card.w >= 240.0 && card.h >= 200.0, "unexpected dropdown size: {card:?}");

        if let Some(ref dir) = shot_dir {
            save_offscreen_png(
                target.snapshot(),
                &dir.join(format!("slash_below_{slug}.png")),
            );
        }

        // 点击第 3 项（二级标题）应立即应用并收起下拉菜单
        let item_r = app.canvas.slash_overlay_item_rect(2).expect("item 2 rect");
        ctx.input.pointer = Some((item_r.x + item_r.w * 0.5, item_r.y + item_r.h * 0.5));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);

        assert!(!app.canvas.slash_menu_visible());
        ctx.input.text.push_str("新标题");
        ctx.frame(&mut target, &mut app);
        assert!(
            app.canvas.to_markdown().contains("## 新标题"),
            "clicking H2 should transform block: {}",
            app.canvas.to_markdown()
        );
    }

    // 2. 光标靠近可视区域底部：`/` 下拉菜单应自动向上翻转且不超出可视区域
    let mut bottom_app = HarnessApp::new(
        "# 新笔记 1\n\n- [ ] 待办事项 +项目 30m\n\n## 黄\n\n## ads\n\n第一段文字\n\n第二段文字\n\n第三段文字\n\n第四段文字\n\n第五段文字\n\n第六段文字\n\n第七段文字\n\n第八段文字\n\n第九段文字",
        false,
    );
    bottom_app.canvas.set_visible_viewport(0.0, 500.0);
    let mut target = Offscreen::new(820.0, 500.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(bottom_app.theme);
    ctx.frame(&mut target, &mut bottom_app);

    let last_y = bottom_app.canvas.content_height() - 40.0;
    ctx.input.pointer = Some((360.0, last_y.min(460.0)));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut bottom_app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut bottom_app);

    ctx.input.push_key(Key::Enter);
    ctx.frame(&mut target, &mut bottom_app);

    ctx.input.text.push('/');
    ctx.frame(&mut target, &mut bottom_app);
    bottom_app.rev = bottom_app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut bottom_app);

    assert!(bottom_app.canvas.slash_menu_visible());
    let flip_card = bottom_app.canvas.slash_overlay_card().expect("flipped card");
    assert!(
        flip_card.y >= 4.0 && flip_card.y + flip_card.h <= 500.0,
        "flipped dropdown must stay inside viewport: {flip_card:?}"
    );
    assert!(
        flip_card.y < 300.0,
        "expected dropdown to flip above near-bottom caret, got {flip_card:?}"
    );

    if let Some(ref dir) = shot_dir {
        save_offscreen_png(target.snapshot(), &dir.join("slash_flip_light.png"));
    }
}

#[test]
fn image_select_drag_resize_and_presets_work() {
    let shot_dir = std::env::var_os("KEJIAN_SLASH_SHOT_DIR").map(|d| {
        let p = std::path::PathBuf::from(d);
        std::fs::create_dir_all(&p).expect("create KEJIAN_SLASH_SHOT_DIR");
        p
    });

    let url = "/storage/local/demo-org/notes/sample-grid.png";
    // 生成一张 480×240 渐变棋盘测试图（纯内存，零磁盘污染）
    let (iw, ih) = (480u32, 240u32);
    let mut rgba = Vec::with_capacity((iw * ih * 4) as usize);
    for y in 0..ih {
        for x in 0..iw {
            let checker = ((x / 24) + (y / 24)) % 2 == 0;
            let r = if checker { 59 + (x * 90 / iw) as u8 } else { 226 };
            let g = if checker { 99 + (y * 70 / ih) as u8 } else { 232 };
            let b = if checker { 214 } else { 240 };
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }

    for (dark, slug) in [(false, "light"), (true, "dark")] {
        let md = format!("# 图文笔记\n\n![架构示意图]({url})\n\n图片下方正文段落。\n");
        let mut app = HarnessApp::new(&md, dark);
        app.canvas.seed_test_image(url, iw, ih, rgba.clone());
        app.canvas.set_visible_viewport(0.0, 520.0);

        let img_id = app
            .canvas
            .session
            .doc()
            .blocks
            .iter()
            .find_map(|b| matches!(b.kind, BlockKind::Image { .. }).then_some(b.id))
            .expect("image block");

        let mut target = Offscreen::new(820.0, 520.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(app.theme);
        ctx.frame(&mut target, &mut app);

        let init_rect = app.canvas.image_rect_of(img_id).expect("initial image rect");
        assert!(init_rect.w >= 400.0, "expected natural width ~480, got {init_rect:?}");

        // 点击图片选中，应弹出宽度工具栏与手柄
        ctx.input.pointer = Some((init_rect.x + 80.0, init_rect.y + 80.0));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.canvas.selected_image, Some(img_id));

        // 拖拽右侧手柄向左缩窄 140px
        let rh = app
            .canvas
            .image_right_handle_rect(img_id)
            .expect("right handle");
        let start_x = rh.x + rh.w * 0.5;
        let mid_y = rh.y + rh.h * 0.5;
        ctx.input.pointer = Some((start_x, mid_y));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.pointer = Some((start_x - 140.0, mid_y));
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        app.rev = app.rev.wrapping_add(1);
        ctx.frame(&mut target, &mut app);

        let resized_rect = app.canvas.image_rect_of(img_id).expect("resized image rect");
        assert!(
            resized_rect.w < init_rect.w - 100.0,
            "expected image narrowed by drag: init={init_rect:?}, after={resized_rect:?}"
        );
        assert!(
            app.canvas.to_markdown().contains("width=\""),
            "expected width attr in markdown: {}",
            app.canvas.to_markdown()
        );

        if let Some(ref dir) = shot_dir {
            save_offscreen_png(
                target.snapshot(),
                &dir.join(format!("image_resize_{slug}.png")),
            );
        }

        // 点击「50%」预设按钮（索引 1）
        let btn50 = app
            .canvas
            .image_toolbar_button_rect(1)
            .expect("50% preset button");
        ctx.input.pointer = Some((btn50.x + btn50.w * 0.5, btn50.y + btn50.h * 0.5));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);

        let p50 = app.canvas.session.image_width_of(img_id).expect("50% width set");
        assert!(
            (p50 - 386.0).abs() <= 12.0,
            "expected 50% width around ~386px on 820px canvas, got {p50}"
        );

        // 点击「原始」按钮（索引 4）应恢复无 width 的 ![alt](src)
        let btn_reset = app
            .canvas
            .image_toolbar_button_rect(4)
            .expect("reset preset button");
        ctx.input.pointer = Some((btn_reset.x + btn_reset.w * 0.5, btn_reset.y + btn_reset.h * 0.5));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.canvas.session.image_width_of(img_id), None);
    }
}

#[test]
fn wikilink_dropdown_and_heading_fold_work() {
    let shot_dir = std::env::var_os("KEJIAN_SLASH_SHOT_DIR").map(|d| {
        let p = std::path::PathBuf::from(d);
        std::fs::create_dir_all(&p).expect("create KEJIAN_SLASH_SHOT_DIR");
        p
    });

    // 1. 输入 `[[同步` 触发思源风格双链下拉菜单并补全
    let mut app = HarnessApp::new("# 笔记首页\n\n相关文档：\n", false);
    app.canvas.set_visible_viewport(0.0, 500.0);
    app.canvas.set_wikilink_candidates(vec![
        (uuid::Uuid::from_u128(0x4001), "M6 发布与验收清单".into()),
        (uuid::Uuid::from_u128(0x4002), "同步协议 3-way 合并记录".into()),
        (uuid::Uuid::from_u128(0x4003), "知识库补丁维护指南".into()),
    ]);
    let mut target = Offscreen::new(820.0, 500.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);

    ctx.input.pointer = Some((160.0, 72.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    ctx.input.text.push_str("[[同步");
    ctx.frame(&mut target, &mut app);
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);

    assert!(app.canvas.wikilink_menu_visible());
    if let Some(ref dir) = shot_dir {
        save_offscreen_png(target.snapshot(), &dir.join("wikilink_light.png"));
    }

    let first_item = app.canvas.wikilink_overlay_item_rect(0).expect("wikilink item 0");
    ctx.input.pointer = Some((first_item.x + 20.0, first_item.y + first_item.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    assert!(!app.canvas.wikilink_menu_visible());
    assert!(
        app.canvas.to_markdown().contains("[[同步协议 3-way 合并记录]]"),
        "expected inserted wikilink, got:\n{}",
        app.canvas.to_markdown()
    );

    // 2. 折叠标题后应隐藏子节点并渲染「已折叠 N 块」胶囊
    let mut fold_app = HarnessApp::new(
        "# 第一章\n\n被折叠的第一段。\n\n被折叠的第二段。\n\n# 第二章\n\n可见章节正文。\n",
        false,
    );
    let h1_id = fold_app.canvas.session.doc().blocks[0].id;
    assert!(fold_app.canvas.session.toggle_fold(h1_id));
    fold_app.canvas.invalidate_layout();
    let mut target2 = Offscreen::new(820.0, 420.0, 1.0).expect("offscreen");
    let mut ctx2 = Context::new(fold_app.theme);
    ctx2.frame(&mut target2, &mut fold_app);
    fold_app.rev = fold_app.rev.wrapping_add(1);
    ctx2.frame(&mut target2, &mut fold_app);
    if let Some(ref dir) = shot_dir {
        save_offscreen_png(target2.snapshot(), &dir.join("fold_light.png"));
    }
}

#[test]
fn quiet_md_columns_align_drag_and_readonly_work() {
    use kejian_notes::fdl_core::editor::core::Pos;
    use kejian_notes::fdl_core::model::{Align, Block, BlockKind, RichText};

    let shot_dir = std::env::var_os("KEJIAN_SHOTS_DIR")
        .or_else(|| std::env::var_os("KEJIAN_SLASH_SHOT_DIR"))
        .map(|d| {
            let p = std::path::PathBuf::from(d);
            std::fs::create_dir_all(&p).expect("create shot dir");
            p
        });

    let url = "/storage/local/demo-org/notes/quiet-center.png";
    let (iw, ih) = (260u32, 120u32);
    let mut rgba = Vec::with_capacity((iw * ih * 4) as usize);
    for y in 0..ih {
        for x in 0..iw {
            rgba.extend_from_slice(&[
                (59 + x * 80 / iw) as u8,
                (110 + y * 80 / ih) as u8,
                220,
                255,
            ]);
        }
    }

    let mut app = HarnessApp::new(
        "# 居中标题\n\n- [ ] 待办切换测试\n\n",
        false,
    );
    app.canvas.seed_test_image(url, iw, ih, rgba);
    app.canvas.set_visible_viewport(0.0, 560.0);

    let h1_id = app.canvas.session.doc().blocks[0].id;
    let todo_id = app.canvas.session.doc().blocks[1].id;
    app.canvas.session.set_block_align(h1_id, Align::Center);

    // 插入两栏分栏并填入内容
    app.canvas.session.insert_columns(2);
    let grid_id = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find_map(|b| matches!(b.kind, BlockKind::Grid).then_some(b.id))
        .expect("grid block");
    let col1_para = app.canvas.session.core().block(grid_id).unwrap().children[0].children[0].id;
    let col2_para = app.canvas.session.core().block(grid_id).unwrap().children[1].children[0].id;
    app.canvas
        .session
        .core_mut()
        .block_mut(col1_para)
        .unwrap()
        .text = RichText::plain("左栏：目标拆解与排期");
    app.canvas
        .session
        .core_mut()
        .block_mut(col2_para)
        .unwrap()
        .text = RichText::plain("右栏：风险评估与工时预算");

    // 插入居中图片
    let mut img_blk = Block::new(
        BlockKind::Image {
            src_kind: "src".into(),
            src: url.into(),
            width: Some(260.0),
            height: None,
            caption: Some("居中图片示例".into()),
            crop: None,
            share: None,
        },
        RichText::default(),
    );
    img_blk.align = Align::Center;
    let img_id = img_blk.id;
    app.canvas.session.core_mut().doc.blocks.push(img_blk);
    app.canvas.session.bump();
    app.canvas.invalidate_layout();

    let mut target = Offscreen::new(820.0, 560.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);

    // 1. 验证两栏真正水平并排
    let col1_x = app.canvas.first_line_x_of(col1_para).expect("col1 x");
    let col2_x = app.canvas.first_line_x_of(col2_para).expect("col2 x");
    assert!(
        col2_x > col1_x + 250.0,
        "expected side-by-side columns: col1_x={col1_x}, col2_x={col2_x}"
    );

    // 2. 验证居中标题与居中图片均已水平居中偏移
    let h1_x = app.canvas.first_line_x_of(h1_id).expect("h1 x");
    assert!(h1_x > 250.0, "expected centered heading x > 250, got {h1_x}");
    let img_rect = app.canvas.image_rect_of(img_id).expect("centered img rect");
    assert!(
        img_rect.x > 200.0,
        "expected centered image x > 200, got {img_rect:?}"
    );

    if let Some(ref dir) = shot_dir {
        save_offscreen_png(target.snapshot(), &dir.join("quiet_features_light.png"));
    }

    // 3. 先点击画布获得焦点，再测试 Shift+Enter 块内软换行 + Cmd+Enter 待办切换
    ctx.input.pointer = Some((120.0, 102.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    let before_blocks = app.canvas.session.doc().blocks.len();
    app.canvas.session.set_caret(Pos::new(todo_id, 0));
    ctx.input.shift = true;
    ctx.input.keys.push(cpui::Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.input.shift = false;
    assert_eq!(app.canvas.session.doc().blocks.len(), before_blocks);
    assert!(app.canvas.session.core().block(todo_id).unwrap().text.text.contains('\n'));

    ctx.input.command = true;
    ctx.input.keys.push(cpui::Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.input.command = false;
    assert!(matches!(
        app.canvas.session.core().block(todo_id).unwrap().kind,
        BlockKind::Todo { done: true }
    ));

    // 4. 阅读模式阻止文本写入，但允许折叠
    app.canvas.read_only = true;
    let before_md = app.canvas.to_markdown();
    ctx.input.text.push_str("SHOULD_NOT_INSERT");
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.to_markdown(), before_md);
    assert!(app.canvas.session.toggle_fold(h1_id));
    assert!(app.canvas.session.is_folded(h1_id));
}

#[test]
fn slash_menu_stays_below_with_room_and_scrolls_by_wheel_and_keyboard() {
    use kejian_notes::fdl_core::editor::core::Pos;

    let shot_dir = std::env::var_os("KEJIAN_SHOTS_DIR").map(std::path::PathBuf::from);
    if let Some(ref dir) = shot_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    // 构造足够多行，使光标落在 y≈180..202 附近，视口高 432 -> 下方约 220px 可用空间
    let md = (1..=8)
        .map(|i| format!("第 {i} 行内容"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut app = HarnessApp::new(&md, false);
    app.canvas.set_visible_viewport(0.0, 432.0);
    let last_id = app.canvas.session.doc().blocks.last().unwrap().id;
    app.canvas.session.set_caret(Pos::new(last_id, 0));

    let mut target = Offscreen::new(820.0, 432.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);

    // 点击画布聚焦，然后插入空行并输入 `/`
    ctx.input.pointer = Some((120.0, 180.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    let last_end = app.canvas.session.core().len_of(last_id);
    app.canvas.session.set_caret(Pos::new(last_id, last_end));
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.input.text.push('/');
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);

    let card_slash = app.canvas.slash_overlay_card().expect("slash card visible");
    let caret_y = app.canvas.caret_rect().map(|r| r.y + r.h).expect("caret rect");
    assert!(
        card_slash.y >= caret_y,
        "expected slash menu BELOW caret when room exists: card={card_slash:?}, caret_bottom={caret_y}"
    );
    let slash_x = card_slash.x;
    assert!(
        app.canvas.slash_vis_rows() >= 3 && app.canvas.slash_vis_rows() < 22,
        "expected shrunk scrollable window below caret, got {}",
        app.canvas.slash_vis_rows()
    );

    if let Some(ref dir) = shot_dir {
        save_offscreen_png(target.snapshot(), &dir.join("slash_below_light.png"));
    }

    // 悬停在第 0 行并保持鼠标不动，连续按 9 次 Down：不得被静止指针拉回第 0 行
    let row0 = app.canvas.slash_overlay_item_rect(0).expect("row 0");
    ctx.input.pointer = Some((row0.x + 12.0, row0.y + 8.0));
    ctx.frame(&mut target, &mut app);
    for _ in 0..9 {
        ctx.input.pointer = Some((row0.x + 12.0, row0.y + 8.0));
        ctx.input.keys.push(Key::Down);
        ctx.frame(&mut target, &mut app);
    }
    assert_eq!(app.canvas.slash_selected_idx, 9);
    assert!(
        app.canvas.slash_scroll_top() > 0,
        "expected keyboard Down to scroll slash list, top={}",
        app.canvas.slash_scroll_top()
    );

    // 鼠标滚轮在菜单内向下滚动：应消耗滚轮事件并推进 scroll_top
    let top_before = app.canvas.slash_scroll_top();
    let card_now = app.canvas.slash_overlay_card().expect("card still visible");
    ctx.input.pointer = Some((card_now.x + 40.0, card_now.y + 50.0));
    ctx.input.scroll = 90.0;
    ctx.frame(&mut target, &mut app);
    assert!(
        app.canvas.consumed_wheel_this_frame(),
        "expected wheel over slash menu to be consumed"
    );
    assert!(
        app.canvas.slash_scroll_top() > top_before,
        "expected wheel to advance slash_scroll_top: before={top_before}, after={}",
        app.canvas.slash_scroll_top()
    );

    // 继续输入 `ta` 过滤：横向锚点应保持在 `/` 字符处（不右漂）
    ctx.input.text.push_str("ta");
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);
    let card_ta = app.canvas.slash_overlay_card().expect("filtered card");
    assert!(
        (card_ta.x - slash_x).abs() < 2.0,
        "expected slash menu anchored at '/': slash_x={slash_x}, card_ta.x={}",
        card_ta.x
    );
}

#[test]
fn notion_database_and_equation_render_and_interact() {
    use kejian_notes::fdl_core::editor::core::Pos;

    let shot_dir = std::env::var_os("KEJIAN_SHOTS_DIR").map(std::path::PathBuf::from);
    if let Some(ref dir) = shot_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    let build_app = |dark: bool| -> (HarnessApp, kejian_notes::fdl_core::model::BlockId) {
        let mut app = HarnessApp::new("# Notion 块体验验收\n\n正文含行内公式：", dark);
        let p_id = app.canvas.session.doc().blocks[1].id;
        app.canvas
            .session
            .set_caret(Pos::new(p_id, app.canvas.session.core().len_of(p_id)));
        app.canvas.session.insert_inline_equation(r"\alpha^2 + \beta^2");
        app.canvas.session.insert_display_equation(r"\frac{\sum_{i=1}^n x_i}{n} = \mu");
        app.canvas.session.insert_toc();
        app.canvas.session.insert_toggle();
        app.canvas.session.insert_countdown();
        let db_id = app.canvas.session.insert_database("冲刺任务表", false);
        app.canvas.invalidate_layout();
        app.canvas.set_visible_viewport(0.0, 1200.0);
        (app, db_id)
    };

    let (mut light_app, db_id) = build_app(false);
    let mut light_target = Offscreen::new(860.0, 960.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(light_app.theme);
    ctx.frame(&mut light_target, &mut light_app);
    light_app.rev = light_app.rev.wrapping_add(1);
    ctx.frame(&mut light_target, &mut light_app);
    if let Some(ref dir) = shot_dir {
        save_offscreen_png(light_target.snapshot(), &dir.join("notion_blocks_light.png"));
    }

    // 交互 1：点击复选框切换完成态
    let before_done = light_app
        .canvas
        .session
        .inline_db(db_id)
        .unwrap()
        .tables[0]
        .records[0]
        .get(
            light_app
                .canvas
                .session
                .inline_db(db_id)
                .unwrap()
                .tables[0]
                .fields
                .iter()
                .find(|f| f.name == "完成")
                .unwrap()
                .id,
        )
        .clone();
    let cb_rect = light_app
        .canvas
        .db_hit_rect(db_id, "checkbox")
        .expect("checkbox rect");
    ctx.input.pointer = Some((cb_rect.x + cb_rect.w * 0.5, cb_rect.y + cb_rect.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut light_target, &mut light_app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut light_target, &mut light_app);
    let db_after_cb = light_app.canvas.session.inline_db(db_id).unwrap();
    let done_fid = db_after_cb.tables[0]
        .fields
        .iter()
        .find(|f| f.name == "完成")
        .unwrap()
        .id;
    assert_ne!(db_after_cb.tables[0].records[0].get(done_fid), &before_done);

    // 交互 2：点击 "+ 新建行" 增加记录数
    let before_rows = db_after_cb.tables[0].records.len();
    let add_rect = light_app
        .canvas
        .db_hit_rect(db_id, "add_row")
        .expect("add_row rect");
    ctx.input.pointer = Some((add_rect.x + add_rect.w * 0.5, add_rect.y + add_rect.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut light_target, &mut light_app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut light_target, &mut light_app);
    let after_rows = light_app
        .canvas
        .session
        .inline_db(db_id)
        .unwrap()
        .tables[0]
        .records
        .len();
    assert_eq!(after_rows, before_rows + 1);

    // 交互 3：点击看板视图页签切换到 Kanban 视图
    let kanban_rect = light_app
        .canvas
        .db_hit_rect(db_id, "kanban")
        .expect("kanban tab rect");
    ctx.input.pointer = Some((
        kanban_rect.x + kanban_rect.w * 0.5,
        kanban_rect.y + kanban_rect.h * 0.5,
    ));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut light_target, &mut light_app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut light_target, &mut light_app);
    assert!(
        light_app.canvas.db_hit_rect(db_id, "checkbox").is_none(),
        "expected Kanban view without Grid checkboxes"
    );

    // 暗色模式渲染快照
    let (mut dark_app, _) = build_app(true);
    let mut dark_target = Offscreen::new(860.0, 960.0, 1.0).expect("offscreen");
    let mut dctx = Context::new(dark_app.theme);
    dctx.frame(&mut dark_target, &mut dark_app);
    dark_app.rev = dark_app.rev.wrapping_add(1);
    dctx.frame(&mut dark_target, &mut dark_app);
    if let Some(ref dir) = shot_dir {
        save_offscreen_png(dark_target.snapshot(), &dir.join("notion_blocks_dark.png"));
    }
}

#[test]
fn keyboard_ergonomics_tab_ctrl_np_page_scroll_and_viewport_culling() {
    use kejian_notes::fdl_core::editor::core::Pos;

    // 构造 80 段落长文档，验证视口裁剪、确定性 paint_rev、翻页、块快捷键与自动滚屏事件
    let md = (1..=80)
        .map(|i| format!("段落 {i}：用于键盘滚动与视口裁剪验证的长文本行"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut app = HarnessApp::new(&md, false);
    app.canvas.set_visible_viewport(0.0, 400.0);
    let b0 = app.canvas.session.doc().blocks[0].id;
    let mut target = Offscreen::new(820.0, 400.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    // 1. 静止帧 paint_rev 完全稳定
    let rev_idle_1 = app.canvas.paint_rev(false);
    ctx.frame(&mut target, &mut app);
    let rev_idle_2 = app.canvas.paint_rev(false);
    assert_eq!(rev_idle_1, rev_idle_2, "idle frames must keep stable paint_rev");

    // 点击首行聚焦
    ctx.input.pointer = Some((120.0, 26.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    // 2. PageDown 向下跨行跳转并触发 EnsureCaretVisible
    app.actions.clear();
    ctx.input.keys.push(Key::PageDown);
    ctx.frame(&mut target, &mut app);
    assert_ne!(
        app.canvas.session.core().sel.head.block, b0,
        "PageDown should move caret down multiple blocks"
    );
    assert!(
        app.actions
            .iter()
            .any(|a| matches!(a, CanvasAction::EnsureCaretVisible { .. })),
        "expected EnsureCaretVisible after PageDown, got {:?}",
        app.actions
    );

    // 3. Cmd+Shift+4 转为待办，Cmd+Shift+M 插入公式卡片并触发 EditEquation
    app.actions.clear();
    ctx.input.shortcuts.push(Shortcut::command('4').shift());
    ctx.frame(&mut target, &mut app);
    assert_eq!(
        app.canvas.session.active_block_kind(),
        Some(kejian_notes::RichBlockKind::Todo)
    );
    app.actions.clear();
    ctx.input.shortcuts.push(Shortcut::command('m').shift());
    ctx.frame(&mut target, &mut app);
    assert!(
        app.actions
            .iter()
            .any(|a| matches!(a, CanvasAction::EditEquation { .. })),
        "expected EditEquation after Cmd+Shift+M, got {:?}",
        app.actions
    );

    // 4. 斜杠菜单 Tab / Home / End / Ctrl+N / Ctrl+P 与查询词变化重置
    let b_cur = app.canvas.session.current_block_id();
    app.canvas.session.set_caret(Pos::new(b_cur, 0));
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.input.text.push('/');
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.slash_menu_visible());

    ctx.input.keys.push(Key::End);
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.slash_selected_idx > 10);

    ctx.input.keys.push(Key::Home);
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.slash_selected_idx, 0);

    ctx.input.shortcuts.push(Shortcut::new('n').ctrl());
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.slash_selected_idx, 1);

    ctx.input.shortcuts.push(Shortcut::new('p').ctrl());
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.slash_selected_idx, 0);

    // 查询词变化应重置选中索引回 0
    ctx.input.shortcuts.push(Shortcut::new('n').ctrl());
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.slash_selected_idx, 1);
    ctx.input.text.push_str("to");
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.slash_selected_idx, 0);

    // Tab 确认插入选中命令
    ctx.input.keys.push(Key::Tab);
    ctx.frame(&mut target, &mut app);
    assert!(!app.canvas.slash_menu_visible());

    // 5. Cmd+Shift+Enter 切换标题折叠
    let h_blk = kejian_notes::fdl_core::model::Block::new(
        BlockKind::Heading {
            level: 1,
            seq_auto: false,
        },
        kejian_notes::fdl_core::model::RichText::plain("可折叠标题"),
    );
    let h_id = h_blk.id;
    app.canvas.session.core_mut().doc.blocks.insert(0, h_blk);
    app.canvas.session.set_caret(Pos::new(h_id, 0));
    app.canvas.session.bump();
    app.canvas.invalidate_layout();
    ctx.frame(&mut target, &mut app);
    ctx.input.command = true;
    ctx.input.shift = true;
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.input.command = false;
    ctx.input.shift = false;
    assert!(app.canvas.session.is_folded(h_id));

    // 视口变更应改变 paint_rev
    app.canvas.set_visible_viewport(600.0, 1000.0);
    assert_ne!(rev_idle_2, app.canvas.paint_rev(false));
    ctx.frame(&mut target, &mut app);
}

#[test]
fn nested_columns_click_navigation_multi_cols_and_ctrl_enter_escape() {
    use kejian_notes::fdl_core::editor::core::Pos;
    use kejian_notes::fdl_core::model::RichText;

    let shot_dir = std::env::var_os("KEJIAN_SHOTS_DIR").map(std::path::PathBuf::from);
    if let Some(ref dir) = shot_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    // 复现用户截图结构：外层两栏（左：降温的/奥森撒的；右：啊发烧/阿塞夫 + 嵌套两栏[烂反垄断/奥森东 | 空右子栏]）
    let mut app = HarnessApp::new("", false);
    app.canvas.session.insert_columns(2);
    let outer_grid_id = app.canvas.session.active_grid_info().unwrap().grid_id;
    let left_p1 = app.canvas.session.current_block_id();
    app.canvas.session.insert_text("降温的");
    app.canvas.session.enter();
    app.canvas.session.insert_text("奥森撒的");

    assert!(app.canvas.session.focus_adjacent_column(1));
    app.canvas.session.insert_text("啊发烧");
    app.canvas.session.enter();
    app.canvas.session.insert_text("阿塞夫");
    app.canvas.session.enter();
    app.canvas.session.insert_columns(2);
    let inner_left_p1 = app.canvas.session.current_block_id();
    app.canvas.session.insert_text("烂反垄断");
    app.canvas.session.enter();
    let inner_left_p2 = app.canvas.session.current_block_id();
    app.canvas.session.insert_text("奥森东");

    // 定位嵌套右子栏的唯一空段落 ID
    let inner_grid_id = app.canvas.session.active_grid_info().unwrap().grid_id;
    let inner_right_para = app
        .canvas
        .session
        .core()
        .block(inner_grid_id)
        .unwrap()
        .children[1]
        .children[0]
        .id;

    let mut target = Offscreen::new(920.0, 420.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    app.canvas.set_visible_viewport(0.0, 420.0);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    // 1. 直接点击嵌套右子栏空白区域（与 "奥森东" 同一 y，水平位于内层分隔线右侧）
    let right_col_click_x = 790.0;
    let same_y_as_left_row2 = 96.0;
    ctx.input.pointer = Some((right_col_click_x, same_y_as_left_row2));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    assert_eq!(
        app.canvas.session.current_block_id(),
        inner_right_para,
        "clicking nested right sub-column must focus inner_right_para, not left sub-column"
    );
    ctx.input.text.push_str("右子栏内容");
    ctx.frame(&mut target, &mut app);
    assert!(
        app.canvas
            .session
            .core()
            .block(inner_right_para)
            .unwrap()
            .text
            .text
            .contains("右子栏内容")
    );
    assert!(
        !app.canvas
            .session
            .core()
            .block(inner_left_p2)
            .unwrap()
            .text
            .text
            .contains("右子栏内容")
    );
    let _ = (left_p1, inner_left_p1);

    // 2. 用 Ctrl+Enter 连续两次跳出内层嵌套分栏和外层分栏
    ctx.input.shortcuts.push(Shortcut::new(Key::Enter).ctrl());
    ctx.frame(&mut target, &mut app);
    assert_eq!(
        app.canvas.session.active_grid_info().unwrap().grid_id,
        outer_grid_id,
        "first Ctrl+Enter should exit inner grid to outer right column"
    );
    ctx.input.shortcuts.push(Shortcut::new(Key::Enter).ctrl());
    ctx.frame(&mut target, &mut app);
    assert!(
        app.canvas.session.active_grid_info().is_none(),
        "second Ctrl+Enter should exit outer grid to top-level paragraph"
    );
    ctx.input.text.push_str("已跳出多栏");
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.to_docxml().contains("已跳出多栏"));

    // 3. 在下方再插入 4 栏布局并截图验收
    app.canvas.session.enter();
    app.canvas.session.insert_columns(4);
    let g4_id = app.canvas.session.active_grid_info().unwrap().grid_id;
    let g4_cols: Vec<_> = app
        .canvas
        .session
        .core()
        .block(g4_id)
        .unwrap()
        .children
        .iter()
        .map(|c| c.children[0].id)
        .collect();
    for (idx, pid) in g4_cols.iter().enumerate() {
        app.canvas
            .session
            .core_mut()
            .block_mut(*pid)
            .unwrap()
            .text = RichText::plain(&format!("第 {} 栏内容", idx + 1));
    }
    app.canvas.session.set_caret(Pos::new(g4_cols[0], 0));
    app.canvas.session.bump();
    app.canvas.invalidate_layout();
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    if let Some(ref dir) = shot_dir {
        save_offscreen_png(target.snapshot(), &dir.join("multi_columns_light.png"));
    }

    // 4. 点击末尾容器下方空白区确保聚焦到顶层段落
    app.canvas.session.core_mut().doc.blocks.retain(|b| {
        !(matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty())
    });
    app.canvas.session.bump();
    app.canvas.invalidate_layout();
    ctx.frame(&mut target, &mut app);
    let bottom_blank_y = app.canvas.content_height() - 10.0;
    ctx.input.pointer = Some((200.0, bottom_blank_y));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    assert!(
        app.canvas.session.active_grid_info().is_none(),
        "clicking blank area below trailing grid must focus a top-level paragraph"
    );
}

#[test]
fn right_click_opens_context_menu_at_pointer_and_runs_quick_insert() {
    let mut app = HarnessApp::new("右键快捷菜单测试行", false);
    app.canvas.set_visible_viewport(0.0, 600.0);
    let mut target = Offscreen::new(820.0, 600.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    // 在 x=320 右键点击，菜单应贴近指针 x≈320 打开（而非停留在左侧 gutter 42）
    ctx.input.pointer = Some((320.0, 26.0));
    ctx.input.secondary = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.secondary = false;
    ctx.frame(&mut target, &mut app);

    assert!(app.canvas.open_block_menu.is_some());
    let card = app.canvas.block_menu_card().expect("context menu card");
    assert!(
        card.x >= 300.0 && card.x <= 340.0,
        "expected context menu anchored near pointer x=320, got {card:?}"
    );

    // 点击右键菜单中的 "+多栏" 快捷插入按钮
    let cols_btn = app
        .canvas
        .block_menu_button_rect("+多栏")
        .expect("+多栏 button in context menu");
    ctx.input.pointer = Some((cols_btn.x + cols_btn.w * 0.5, cols_btn.y + cols_btn.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    assert!(app.canvas.open_block_menu.is_none());
    assert!(
        app.canvas.to_docxml().contains("<grid>"),
        "expected +多栏 quick action to insert grid block"
    );

    // 再次右键并点击 "+数据表" 快捷插入内联数据库
    ctx.input.pointer = Some((260.0, 26.0));
    ctx.input.secondary = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.secondary = false;
    ctx.frame(&mut target, &mut app);

    let db_btn = app
        .canvas
        .block_menu_button_rect("+数据表")
        .expect("+数据表 button in context menu");
    ctx.input.pointer = Some((db_btn.x + db_btn.w * 0.5, db_btn.y + db_btn.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    assert!(
        app.canvas.to_docxml().contains("<kejian-db>"),
        "expected +数据表 quick action to insert inline database"
    );
}

#[test]
fn code_lang_picker_click_filter_apply_and_disable_auto() {
    let md = concat!(
        "```\n",
        "use thiserror::Error;\n\n",
        "#[derive(Debug, Error)]\n",
        "pub enum AiError {\n",
        "    #[error(\"unknown AI strategy: {0}\")]\n",
        "    UnknownStrategy(String),\n",
        "}\n",
        "```\n",
    );
    let mut app = HarnessApp::new(md, false);
    app.canvas.set_visible_viewport(0.0, 600.0);
    let code_id = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| matches!(b.kind, kejian_notes::fdl_core::model::BlockKind::Code { .. }))
        .map(|b| b.id)
        .expect("code block");
    let orig_code = app
        .canvas
        .session
        .core()
        .block(code_id)
        .expect("code block ref")
        .text
        .text
        .clone();

    let mut target = Offscreen::new(820.0, 600.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    // 点击语言角标打开专用可搜索语言选择器
    let badge = app
        .canvas
        .code_lang_badge_rect(code_id)
        .expect("code lang badge rect");
    ctx.input.pointer = Some((badge.x + badge.w * 0.5, badge.y + badge.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.lang_picker_visible(), "lang picker should open on badge click");

    // 输入过滤词 "py"，验证只进入搜索框而不修改代码正文
    ctx.input.text.push_str("py");
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.canvas.lang_picker_query(), Some("py"));
    assert_eq!(
        app.canvas.session.core().block(code_id).unwrap().text.text,
        orig_code,
        "typing in lang picker must not mutate code block body"
    );

    // 回车应用 Python
    ctx.input.push_key(Key::Enter);
    ctx.frame(&mut target, &mut app);
    assert!(!app.canvas.lang_picker_visible());
    assert!(matches!(
        &app.canvas.session.core().block(code_id).unwrap().kind,
        kejian_notes::fdl_core::model::BlockKind::Code { lang, .. } if lang == "python"
    ));

    // 再次打开并选择 "none"（关闭自动识别）
    let badge2 = app
        .canvas
        .code_lang_badge_rect(code_id)
        .expect("code lang badge rect after switch");
    ctx.input.pointer = Some((badge2.x + badge2.w * 0.5, badge2.y + badge2.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.lang_picker_visible());

    ctx.input.text.push_str("none");
    ctx.frame(&mut target, &mut app);
    ctx.input.push_key(Key::Enter);
    ctx.frame(&mut target, &mut app);
    assert!(matches!(
        &app.canvas.session.core().block(code_id).unwrap().kind,
        kejian_notes::fdl_core::model::BlockKind::Code { lang, .. } if lang == "none"
    ));

    // DocxXML 往返必须完整保留 lang="none"
    let xml = app.canvas.to_docxml();
    assert!(xml.contains("lang=\"none\""), "expected lang=\"none\" in docxml: {xml}");
    let reloaded = kejian_notes::RichEditorSession::from_docxml(&xml, "复载").expect("reload docxml");
    assert!(reloaded.doc().blocks.iter().any(|b| {
        matches!(&b.kind, kejian_notes::fdl_core::model::BlockKind::Code { lang, .. } if lang == "none")
    }));
}

#[test]
fn lone_dollar_inline_equation_stays_inline_and_allows_typing_after() {
    let mut app = HarnessApp::new("", false);
    app.canvas.set_visible_viewport(0.0, 600.0);
    let mut target = Offscreen::new(820.0, 600.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    // 聚焦首段并粘贴单行 `$\sum_{i=1}^n x_i^2$`
    ctx.input.pointer = Some((120.0, 26.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    app.canvas.paste_plain_text(r"$\sum_{i=1}^n x_i^2$");
    ctx.frame(&mut target, &mut app);

    let eq_block = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.id != kejian_notes::fdl_core::editor::core::TITLE)
        .expect("equation block");
    assert_eq!(
        eq_block.align,
        kejian_notes::rich_editor::Align::Left,
        "lone single-dollar equation must remain left-aligned inline, not display"
    );
    let xml_inline = app.canvas.to_docxml();
    assert!(
        xml_inline.contains("<latex>") && !xml_inline.contains("align=\"center\""),
        "unexpected docxml for inline equation: {xml_inline}"
    );
    let md_inline = app.canvas.to_markdown();
    assert!(
        !md_inline.contains("$$\n"),
        "lone single-dollar equation must not serialize as display block: {md_inline}"
    );

    // 继续在右侧同行输入文字，应自然接在同一段内
    ctx.input.text.push_str(" 是平方和");
    ctx.frame(&mut target, &mut app);
    let body_blocks: Vec<_> = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .filter(|b| b.id != kejian_notes::fdl_core::editor::core::TITLE)
        .collect();
    assert_eq!(body_blocks.len(), 1, "text after inline equation must stay in same paragraph");
    assert!(body_blocks[0].text.text.contains("是平方和"));

    // 另起空行输入 `$$` + Enter 应生成居中块级公式并触发 EditEquation 动作
    ctx.input.push_key(Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.input.text.push_str("$$");
    ctx.frame(&mut target, &mut app);
    app.actions.clear();
    ctx.input.push_key(Key::Enter);
    ctx.frame(&mut target, &mut app);
    assert!(
        app.actions
            .iter()
            .any(|a| matches!(a, CanvasAction::EditEquation { source, .. } if source.is_empty())),
        "$$ + Enter should emit EditEquation to open modal, got {:?}",
        app.actions
    );
    let disp_blk = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .last()
        .expect("display equation block");
    assert_eq!(disp_blk.align, kejian_notes::rich_editor::Align::Center);
}

#[test]
fn clicking_equation_moves_caret_and_lang_picker_commit_skips_caret_scroll() {
    let md = concat!(
        "# 顶部标题\n\n",
        "第一段文字。\n\n",
        "测试行内公式 $\\sum_{i=1}^n x_i^2$ 后续文字。\n\n",
        "```\nfn hello() {}\n```\n",
    );
    let mut app = HarnessApp::new(md, false);
    app.canvas.set_visible_viewport(0.0, 600.0);
    let mut target = Offscreen::new(820.0, 600.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    // 将光标停留在首段（模拟用户滚动浏览后未先点正文就点公式/代码块语言徽章）
    let first_para = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.text.text.contains("第一段"))
        .expect("first para")
        .id;
    app.canvas
        .session
        .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(first_para, 0));

    let eq_block = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.text.text.contains('\u{fffc}'))
        .expect("eq block")
        .id;
    let eq_off = app
        .canvas
        .session
        .core()
        .block(eq_block)
        .expect("eq block")
        .text
        .text
        .find('\u{fffc}')
        .expect("eq char");
    let eq_pos = kejian_notes::fdl_core::editor::core::Pos::new(eq_block, eq_off);
    let eq_rect = app
        .canvas
        .equation_hit_rect(eq_pos)
        .expect("equation hit rect");

    app.actions.clear();
    ctx.input.pointer = Some((eq_rect.x + eq_rect.w * 0.5, eq_rect.y + eq_rect.h * 0.5));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    assert!(
        app.actions
            .iter()
            .any(|a| matches!(a, CanvasAction::EditEquation { pos, .. } if *pos == eq_pos)),
        "expected EditEquation action, got {:?}",
        app.actions
    );
    assert!(
        !app.actions
            .iter()
            .any(|a| matches!(a, CanvasAction::EnsureCaretVisible { .. })),
        "clicking inline equation must not emit EnsureCaretVisible, got {:?}",
        app.actions
    );
    assert_eq!(
        app.canvas.session.core().sel.head,
        kejian_notes::fdl_core::editor::core::Pos::new(eq_block, eq_off + '\u{fffc}'.len_utf8()),
        "caret must move right after clicked inline equation"
    );

    // 把光标移回顶部首段，然后通过语言下拉框键盘回车修改代码块语言，不应触发 EnsureCaretVisible
    app.canvas
        .session
        .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(first_para, 0));
    let code_bid = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| matches!(b.kind, kejian_notes::fdl_core::model::BlockKind::Code { .. }))
        .expect("code block")
        .id;
    assert!(app.canvas.open_lang_picker_for_block(code_bid));
    ctx.frame(&mut target, &mut app);

    app.actions.clear();
    ctx.input.text.push_str("py");
    ctx.frame(&mut target, &mut app);
    ctx.input.push_key(Key::Enter);
    ctx.frame(&mut target, &mut app);

    assert!(
        !app.actions
            .iter()
            .any(|a| matches!(a, CanvasAction::EnsureCaretVisible { .. })),
        "committing code language via Enter must not emit EnsureCaretVisible, got {:?}",
        app.actions
    );
    let updated_lang = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.id == code_bid)
        .and_then(|b| match &b.kind {
            kejian_notes::fdl_core::model::BlockKind::Code { lang, .. } => Some(lang.as_str()),
            _ => None,
        });
    assert_eq!(updated_lang, Some("python"));
}

#[test]
fn focus_match_y_scrolls_deep_into_code_block_and_delete_equation_works() {
    let mut code = String::from("```rust\n");
    for i in 0..30 {
        code.push_str(&format!("let line_{i} = {i};\n"));
    }
    code.push_str("let needle_target = 999;\n");
    code.push_str("```\n\n");
    code.push_str("末尾公式 $E = mc^2$ 后文。");

    let mut app = HarnessApp::new(&code, false);
    app.canvas.set_visible_viewport(0.0, 900.0);
    let mut target = Offscreen::new(820.0, 900.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    let code_blk = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| matches!(b.kind, kejian_notes::fdl_core::model::BlockKind::Code { .. }))
        .expect("code block");
    let code_bid = code_blk.id;
    let needle_off = code_blk.text.text.find("needle_target").expect("needle offset");

    let block_top = app.canvas.focus_block_y(code_bid).expect("code block top");
    let match_y = app
        .canvas
        .focus_match_y(code_bid, needle_off)
        .expect("match line y");
    assert!(
        match_y > block_top + 200.0,
        "expected deep match y ({match_y}) well below block top ({block_top})"
    );
    assert_eq!(
        app.canvas.session.core().sel.head,
        kejian_notes::fdl_core::editor::core::Pos::new(code_bid, needle_off)
    );

    // 验证公式删除 helper 与 external_update 清理 editing_eq_preview
    let eq_blk = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.text.text.contains('\u{fffc}'))
        .expect("eq block");
    let eq_bid = eq_blk.id;
    let eq_off = eq_blk.text.text.find('\u{fffc}').expect("eq offset");
    let eq_pos = kejian_notes::fdl_core::editor::core::Pos::new(eq_bid, eq_off);
    app.canvas
        .set_editing_equation_preview(Some((eq_pos, "E = mc^2".into())));
    assert!(app.canvas.session.delete_equation_at(eq_pos));
    assert!(
        app.canvas.session.equation_at(eq_pos).is_none(),
        "equation should be deleted"
    );

    // 同笔记外部更新（dirty=false 且正文变化）必须清理 editing_eq_preview，避免旧 Pos 静默 no-op
    app.canvas.dirty = false;
    app.canvas
        .set_editing_equation_preview(Some((eq_pos, "stale".into())));
    let before_rev = app.canvas.paint_rev(false);
    app.canvas.sync_from_note(
        None,
        "测试标题",
        "外部同步新内容",
        kejian_core::NoteFormat::Markdown,
    );
    let after_rev = app.canvas.paint_rev(false);
    assert_ne!(before_rev, after_rev);
    assert!(app.canvas.session.doc().blocks.iter().any(|b| b.text.text.contains("外部同步新内容")));
}

fn encode_solid_webp(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    use image::ImageEncoder;
    let mut pixels = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..w * h {
        pixels.extend_from_slice(&rgb);
    }
    let mut out = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut out)
        .write_image(&pixels, w, h, image::ExtendedColorType::Rgb8)
        .expect("encode solid webp");
    out
}

fn rect_contains_rgb(snapshot: &cpui::Snapshot, r: Rect, rgb: [u8; 3]) -> bool {
    let x0 = (r.x.max(0.0) as u32).min(snapshot.width.saturating_sub(1));
    let y0 = (r.y.max(0.0) as u32).min(snapshot.height.saturating_sub(1));
    let x1 = ((r.x + r.w).ceil().max(0.0) as u32).min(snapshot.width);
    let y1 = ((r.y + r.h).ceil().max(0.0) as u32).min(snapshot.height);
    for y in y0..y1 {
        for x in x0..x1 {
            let px = snapshot.pixels[(y * snapshot.width + x) as usize];
            let pr = ((px >> 16) & 0xff) as i32;
            let pg = ((px >> 8) & 0xff) as i32;
            let pb = (px & 0xff) as i32;
            if (pr - rgb[0] as i32).abs() <= 4
                && (pg - rgb[1] as i32).abs() <= 4
                && (pb - rgb[2] as i32).abs() <= 4
            {
                return true;
            }
        }
    }
    false
}

#[test]
fn webp_inline_standalone_table_and_link_images_render_and_roundtrip() {
    let avatar_url = "/storage/local/org/notes/avatar.webp";
    let shot_url = "/storage/local/org/notes/shot.webp";
    let formula_url = "/storage/local/org/notes/formula.webp";
    let cell_blk_url = "/storage/local/org/notes/cell_blk.webp";
    let cell_inl_url = "/storage/local/org/notes/cell_inl.webp";
    let badge_url = "/storage/local/org/notes/badge.webp";

    let c_avatar = [210u8, 45, 55];
    let c_shot = [40u8, 160, 85];
    let c_formula = [45u8, 110, 220];
    let c_cell_blk = [230u8, 150, 25];
    let c_cell_inl = [145u8, 65, 210];
    let c_badge = [20u8, 175, 185];

    let md = format!(
        "![]({avatar_url})[https://example.com/u/demo](https://example.com/u/demo)\n\n\
         ![image]({shot_url})\n\n\
         - 公式：![]({formula_url})\n\n\
         | 独立图 | 行内图 |\n\
         | --- | --- |\n\
         | ![图]({cell_blk_url}) | ![]({cell_inl_url})[链接](https://example.com) |\n\n\
         [![]({badge_url})](https://example.com/badge)\n"
    );

    let mut app = HarnessApp::new(&md, false);
    app.canvas
        .seed_test_image_bytes(avatar_url, &encode_solid_webp(28, 28, c_avatar), Some("webp"))
        .expect("seed avatar webp");
    app.canvas
        .seed_test_image_bytes(shot_url, &encode_solid_webp(140, 80, c_shot), Some("webp"))
        .expect("seed shot webp");
    app.canvas
        .seed_test_image_bytes(formula_url, &encode_solid_webp(44, 24, c_formula), Some("webp"))
        .expect("seed formula webp");
    app.canvas
        .seed_test_image_bytes(cell_blk_url, &encode_solid_webp(60, 40, c_cell_blk), Some("webp"))
        .expect("seed cell_blk webp");
    app.canvas
        .seed_test_image_bytes(cell_inl_url, &encode_solid_webp(24, 24, c_cell_inl), Some("webp"))
        .expect("seed cell_inl webp");
    app.canvas
        .seed_test_image_bytes(badge_url, &encode_solid_webp(36, 22, c_badge), Some("webp"))
        .expect("seed badge webp");

    app.canvas.set_visible_viewport(0.0, 900.0);
    let mut target = Offscreen::new(820.0, 900.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);

    let inline_rects = app.canvas.inline_image_rects();
    let decor_rects = app.canvas.image_decor_rects();
    let snap = target.snapshot();

    for (url, rgb) in [
        (avatar_url, c_avatar),
        (formula_url, c_formula),
        (cell_inl_url, c_cell_inl),
        (badge_url, c_badge),
    ] {
        let (_, r) = inline_rects
            .iter()
            .find(|(u, _)| u == url)
            .unwrap_or_else(|| panic!("missing inline webp rect for {url}: {inline_rects:?}"));
        assert!(
            rect_contains_rgb(snap, *r, rgb),
            "expected webp pixels {rgb:?} for {url} in rect {r:?}"
        );
    }
    for (url, rgb) in [(shot_url, c_shot), (cell_blk_url, c_cell_blk)] {
        let r = decor_rects
            .iter()
            .find_map(|(u, ir)| (u == url).then_some(*ir).flatten())
            .unwrap_or_else(|| panic!("missing block/table webp rect for {url}: {decor_rects:?}"));
        assert!(
            rect_contains_rgb(snap, r, rgb),
            "expected webp pixels {rgb:?} for {url} in rect {r:?}"
        );
    }

    // Markdown 往返必须保留全部 6 张 WebP 引用
    let roundtrip = app.canvas.to_markdown();
    for url in [
        avatar_url,
        shot_url,
        formula_url,
        cell_blk_url,
        cell_inl_url,
        badge_url,
    ] {
        assert!(
            roundtrip.contains(url),
            "roundtrip markdown dropped {url}: {roundtrip}"
        );
    }

    // 聚焦时把光标移入行内图片源码内部，必须切回源码显示；移出后恢复图片渲染
    let avatar_bid = app
        .canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.text.text.contains(avatar_url))
        .expect("avatar block")
        .id;
    ctx.input.pointer = Some((600.0, 24.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    assert!(app.canvas.is_focused(), "canvas should gain focus on click");

    app.canvas
        .session
        .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(avatar_bid, 5));
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);
    assert!(
        !app.canvas.inline_image_rects().iter().any(|(u, _)| u == avatar_url),
        "caret inside inline image must reveal raw markdown"
    );

    app.canvas
        .session
        .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(avatar_bid, 0));
    app.rev = app.rev.wrapping_add(1);
    ctx.frame(&mut target, &mut app);
    assert!(
        app.canvas.inline_image_rects().iter().any(|(u, _)| u == avatar_url),
        "caret outside inline image must restore inline webp rendering"
    );
}
