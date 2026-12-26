//! `sjgl_ui::rich_canvas::NoteCanvasState` 无头离屏渲染与交互测试。

use std::collections::HashSet;

use cpui::{App, Context, Frame, Key, Offscreen, Rect, Shortcut, Sizing, Theme, Ui};
use sjgl_notes::fdl_core::model::BlockKind;
use sjgl_notes::rich_editor::slash_items;
use sjgl_notes::SlashCommand;
use sjgl_ui::rich_canvas::{CanvasAction, NoteCanvasState, NOTE_CANVAS_TAG};
use sjgl_ui::theme::build_theme;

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
            .keys(&[Key::Tab, Key::Escape])
            .track_pointer()
            .opaque()
            .revision(self.rev)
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
    let id_a = sjgl_core::Id::new_v4();
    let id_b = sjgl_core::Id::new_v4();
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
