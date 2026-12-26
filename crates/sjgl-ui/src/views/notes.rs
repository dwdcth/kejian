//! 视图 4：笔记（默认所见即所得原生富文本画布 + Markdown 源码双栏切换；
//! 右栏 = 大纲 / `[[反向链接]]` / 历史版本 diff）。
//!
//! D13 严格实现：
//! - 预览区与所见即所得画布均隐藏行尾 `^t_<8hex>` / `^e_<8hex>` 锚点；
//! - 任务行支持 `▶` 开表按钮 + `✓` 完成状态同步；
//! - `@time` 行渲染工时胶囊；
//! - 每篇笔记独立 `auto_extract_tasks` 开关；
//! - 工具栏一键 `"▶ 为当前笔记开表"`；
//! - 所见即所得模式下支持 Word 风格格式栏、选区悬浮条、`/` 斜杠菜单与块级菜单。

use cpui::{Color, IconName, Sizing, Style, Tone, Ui};
use sjgl_notes::fdl_core::model::BlockId;
use sjgl_notes::rich_editor::{slash_items, SlashCommand};
use sjgl_notes::RichBlockKind;

use crate::app::SjglApp;
use crate::rich_canvas::{CanvasAction, NOTE_CANVAS_TAG};
use crate::state::{parse_note_preview_lines, NoteEditorMode, NotePreviewLine};
use crate::theme::{card_style, divider_h, empty_state, inner_card_style};

enum ToolbarOp {
    TurnBlock(RichBlockKind),
    InsertTable,
    InsertImage,
    InsertTimeEntry,
    ToggleBold,
    ToggleItalic,
    ToggleUnderline,
    ToggleStrike,
    ToggleCode,
    FormatBrush,
    Indent,
    Outdent,
    Undo,
    Redo,
    TableAddRow,
    TableDelRow,
    TableAddCol,
    TableDelCol,
}

enum BlockMenuOp {
    Turn(BlockId, RichBlockKind),
    MoveUp(BlockId),
    MoveDown(BlockId),
    Duplicate(BlockId),
    Delete(BlockId),
    InsertParagraphBelow(BlockId),
    Close,
}

fn toolbar_btn(ui: &mut Ui<'_>, label: &str, active: bool) -> bool {
    let btn = ui.button(label);
    if active {
        btn.primary().small().clicked()
    } else {
        btn.ghost().small().clicked()
    }
}

fn toolbar_btn_tip(ui: &mut Ui<'_>, label: &str, tip: &str, active: bool) -> bool {
    let btn = ui.button(label).tooltip(tip);
    if active {
        btn.primary().small().clicked()
    } else {
        btn.ghost().small().clicked()
    }
}

pub fn render_main(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let success = t.success;
    let radius_sm = t.radius_sm;

    let mut select_note_id = None;
    let mut click_new = false;
    let mut click_save = false;
    let mut click_timer_note = false;
    let mut click_export_md = false;
    let mut toggle_auto_extract: Option<bool> = None;
    let mut switch_mode: Option<NoteEditorMode> = None;
    let mut start_directive_timer: Option<(String, Option<String>)> = None;
    let mut toggle_directive_done: Option<(usize, bool)> = None;
    let mut toolbar_op: Option<ToolbarOp> = None;
    let mut clicked_slash: Option<SlashCommand> = None;
    let mut block_menu_op: Option<BlockMenuOp> = None;
    let mut canvas_actions: Vec<CanvasAction> = Vec::new();

    // 保证始终有一篇选中笔记
    if app.selected_note_id.is_none()
        && let Some(first) = app.snap.notes.first()
    {
        app.select_note(first.id);
    }

    let query = app.note_search.trim().to_ascii_lowercase();
    let filtered_notes: Vec<_> = app
        .snap
        .notes
        .iter()
        .filter(|n| {
            query.is_empty()
                || n.title.to_ascii_lowercase().contains(&query)
                || n.body.to_ascii_lowercase().contains(&query)
                || n.tags
                    .iter()
                    .any(|tg| tg.to_ascii_lowercase().contains(&query))
        })
        .cloned()
        .collect();

    let active_note = app
        .selected_note_id
        .and_then(|id| app.snap.notes.iter().find(|n| n.id == id).cloned());

    let editor_mode = app.note_editor_mode;
    let active_block = app.note_canvas.session.active_block_kind();
    let active_marks = app.note_canvas.session.active_marks();
    let has_brush = app.note_canvas.session.has_brush();
    let in_table = app.note_canvas.session.in_table();
    let has_text_sel = app.note_canvas.has_text_selection();
    let slash_query = app.note_canvas.session.slash_query();
    let slash_selected_idx = app.note_canvas.slash_selected_idx;
    let open_block_menu = app.note_canvas.open_block_menu;
    let canvas_dirty = app.note_canvas.dirty;

    ui.column().w_fill().gap(10).children(|ui| {
        // 顶部工具栏（双行紧凑布局，确保 980px–1280px 均不裁剪）
        ui.container(card_style(&t).p(11).gap(8)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text_input(&mut app.note_search)
                            .placeholder("搜索笔记（支持拼音/关键词/标签）…")
                            .icon(IconName::Search)
                            .small()
                            .w(220);
                        if ui
                            .button("新建")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .clicked()
                        {
                            click_new = true;
                        }
                    });
                    ui.row().gap(4).items_center().children(|ui| {
                        let wysiwyg_btn = ui.button("所见即所得");
                        if if editor_mode == NoteEditorMode::Wysiwyg {
                            wysiwyg_btn.primary().small().clicked()
                        } else {
                            wysiwyg_btn.outline().small().clicked()
                        } {
                            switch_mode = Some(NoteEditorMode::Wysiwyg);
                        }
                        let split_btn = ui.button("Markdown 源码双栏");
                        if if editor_mode == NoteEditorMode::SourceSplit {
                            split_btn.primary().small().clicked()
                        } else {
                            split_btn.outline().small().clicked()
                        } {
                            switch_mode = Some(NoteEditorMode::SourceSplit);
                        }
                    });
                });

            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        if let Some(ref note) = active_note {
                            let mut auto_ext = note.auto_extract_tasks;
                            if ui
                                .switch(&mut auto_ext, "自动提取任务")
                                .tooltip("D13：保存时提取 - [ ] 与 - @time 行并附加行尾短锚点")
                                .changed()
                            {
                                toggle_auto_extract = Some(auto_ext);
                            }
                            if canvas_dirty {
                                ui.badge("未保存").tone(Tone::Warning);
                            }
                        }
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        if ui.button("▶ 为当前笔记开表").primary().small().clicked() {
                            click_timer_note = true;
                        }
                        if ui
                            .button("保存")
                            .outline()
                            .small()
                            .icon(IconName::Save)
                            .clicked()
                        {
                            click_save = true;
                        }
                        if ui
                            .button("导出 .md")
                            .ghost()
                            .small()
                            .icon(IconName::Download)
                            .clicked()
                        {
                            click_export_md = true;
                        }
                    });
                });
        });

        // 紧凑笔记选择胶囊条
        ui.flow().w_fill().gap(6).children(|ui| {
            for n in &filtered_notes {
                let sel = app.selected_note_id == Some(n.id);
                ui.key(n.id, |ui| {
                    let btn = ui.button(format!(
                        "{}{}",
                        if n.pinned { "📌 " } else { "" },
                        n.title
                    ));
                    let clicked = if sel {
                        btn.primary().small().clicked()
                    } else {
                        btn.outline().small().clicked()
                    };
                    if clicked {
                        select_note_id = Some(n.id);
                    }
                });
            }
        });

        // 主编辑区：所见即所得 / Markdown 源码双栏
        if let Some(ref note) = active_note {
            match editor_mode {
                NoteEditorMode::Wysiwyg => {
                    // Word 风格紧凑格式工具栏（单行紧凑排布，窄窗自动折行）
                    ui.container(card_style(&t).p(6).gap(4)).children(|ui| {
                        ui.flow().w_fill().gap(2).items_center().children(|ui| {
                            if toolbar_btn(
                                ui,
                                "正文",
                                active_block == Some(RichBlockKind::Paragraph),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Paragraph));
                            }
                            if toolbar_btn(
                                ui,
                                "H1",
                                active_block == Some(RichBlockKind::Heading(1)),
                            ) {
                                toolbar_op =
                                    Some(ToolbarOp::TurnBlock(RichBlockKind::Heading(1)));
                            }
                            if toolbar_btn(
                                ui,
                                "H2",
                                active_block == Some(RichBlockKind::Heading(2)),
                            ) {
                                toolbar_op =
                                    Some(ToolbarOp::TurnBlock(RichBlockKind::Heading(2)));
                            }
                            if toolbar_btn(
                                ui,
                                "H3",
                                active_block == Some(RichBlockKind::Heading(3)),
                            ) {
                                toolbar_op =
                                    Some(ToolbarOp::TurnBlock(RichBlockKind::Heading(3)));
                            }
                            if toolbar_btn(
                                ui,
                                "待办",
                                active_block == Some(RichBlockKind::Todo),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Todo));
                            }
                            if toolbar_btn(
                                ui,
                                "列表",
                                active_block == Some(RichBlockKind::Bullet),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Bullet));
                            }
                            if toolbar_btn(
                                ui,
                                "引用",
                                active_block == Some(RichBlockKind::Quote),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Quote));
                            }
                            if toolbar_btn(
                                ui,
                                "代码",
                                matches!(active_block, Some(RichBlockKind::Code(_))),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Code(
                                    String::new(),
                                )));
                            }
                            if toolbar_btn(ui, "表格", false) {
                                toolbar_op = Some(ToolbarOp::InsertTable);
                            }
                            if toolbar_btn(ui, "插图", false) {
                                toolbar_op = Some(ToolbarOp::InsertImage);
                            }
                            if toolbar_btn(ui, "⏱ 工时", false) {
                                toolbar_op = Some(ToolbarOp::InsertTimeEntry);
                            }

                            if toolbar_btn(ui, "B", active_marks.bold) {
                                toolbar_op = Some(ToolbarOp::ToggleBold);
                            }
                            if toolbar_btn(ui, "I", active_marks.italic) {
                                toolbar_op = Some(ToolbarOp::ToggleItalic);
                            }
                            if toolbar_btn(ui, "U", active_marks.underline) {
                                toolbar_op = Some(ToolbarOp::ToggleUnderline);
                            }
                            if toolbar_btn(ui, "S", active_marks.strike) {
                                toolbar_op = Some(ToolbarOp::ToggleStrike);
                            }
                            if toolbar_btn(ui, "</>", active_marks.code) {
                                toolbar_op = Some(ToolbarOp::ToggleCode);
                            }

                            if toolbar_btn_tip(ui, "格式刷", "格式刷：复制当前样式并刷到下一选区", has_brush) {
                                toolbar_op = Some(ToolbarOp::FormatBrush);
                            }
                            if toolbar_btn_tip(ui, "⇥", "缩进 (Tab)", false) {
                                toolbar_op = Some(ToolbarOp::Indent);
                            }
                            if toolbar_btn_tip(ui, "⇤", "反缩进 (Shift+Tab)", false) {
                                toolbar_op = Some(ToolbarOp::Outdent);
                            }
                            if toolbar_btn_tip(ui, "↶", "撤销 (Ctrl/Cmd+Z)", false) {
                                toolbar_op = Some(ToolbarOp::Undo);
                            }
                            if toolbar_btn_tip(ui, "↷", "重做 (Ctrl/Cmd+Shift+Z)", false) {
                                toolbar_op = Some(ToolbarOp::Redo);
                            }
                        });

                        if in_table {
                            divider_h(ui, border);
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                ui.badge("表格").tone(Tone::Accent);
                                if ui.button("+行").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableAddRow);
                                }
                                if ui.button("-行").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableDelRow);
                                }
                                if ui.button("+列").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableAddCol);
                                }
                                if ui.button("-列").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableDelCol);
                                }
                            });
                        }
                    });

                    // 上下文选区格式条
                    if has_text_sel {
                        ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                ui.badge("选区").tone(Tone::Accent);
                                if toolbar_btn(ui, "加粗", active_marks.bold) {
                                    toolbar_op = Some(ToolbarOp::ToggleBold);
                                }
                                if toolbar_btn(ui, "斜体", active_marks.italic) {
                                    toolbar_op = Some(ToolbarOp::ToggleItalic);
                                }
                                if toolbar_btn(ui, "下划线", active_marks.underline) {
                                    toolbar_op = Some(ToolbarOp::ToggleUnderline);
                                }
                                if toolbar_btn(ui, "删除线", active_marks.strike) {
                                    toolbar_op = Some(ToolbarOp::ToggleStrike);
                                }
                                if toolbar_btn(ui, "代码", active_marks.code) {
                                    toolbar_op = Some(ToolbarOp::ToggleCode);
                                }
                                if toolbar_btn(
                                    ui,
                                    "设为待办",
                                    active_block == Some(RichBlockKind::Todo),
                                ) {
                                    toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Todo));
                                }
                            });
                        });
                    }

                    // SiYuan `/` 斜杠命令面板
                    if let Some((_, _, ref q)) = slash_query {
                        let items = slash_items(q);
                        let sel_idx = if items.is_empty() {
                            0
                        } else {
                            slash_selected_idx.min(items.len() - 1)
                        };
                        ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                ui.badge(if q.is_empty() {
                                    "/ 命令".to_string()
                                } else {
                                    format!("/{q}")
                                })
                                .tone(Tone::Accent);
                                if items.is_empty() {
                                    ui.text("无匹配命令").text_sm().muted();
                                } else {
                                    for (i, item) in items.iter().enumerate() {
                                        let label = if item.shortcut.is_empty() {
                                            item.label.to_string()
                                        } else {
                                            format!("{} {}", item.label, item.shortcut.trim())
                                        };
                                        let is_sel = i == sel_idx;
                                        let cmd = item.cmd;
                                        ui.key(format!("slash-{i}"), |ui| {
                                            if toolbar_btn(ui, &label, is_sel) {
                                                clicked_slash = Some(cmd);
                                            }
                                        });
                                    }
                                }
                            });
                        });
                    }

                    // SiYuan 块级操作菜单条
                    if let Some(bid) = open_block_menu {
                        ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                ui.badge("块操作").tone(Tone::Accent);
                                if ui.button("转正文").ghost().small().clicked() {
                                    block_menu_op =
                                        Some(BlockMenuOp::Turn(bid, RichBlockKind::Paragraph));
                                }
                                if ui.button("转H1").ghost().small().clicked() {
                                    block_menu_op =
                                        Some(BlockMenuOp::Turn(bid, RichBlockKind::Heading(1)));
                                }
                                if ui.button("转H2").ghost().small().clicked() {
                                    block_menu_op =
                                        Some(BlockMenuOp::Turn(bid, RichBlockKind::Heading(2)));
                                }
                                if ui.button("转待办").ghost().small().clicked() {
                                    block_menu_op =
                                        Some(BlockMenuOp::Turn(bid, RichBlockKind::Todo));
                                }
                                if ui.button("转引用").ghost().small().clicked() {
                                    block_menu_op =
                                        Some(BlockMenuOp::Turn(bid, RichBlockKind::Quote));
                                }
                                if ui.button("转代码").ghost().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::Turn(
                                        bid,
                                        RichBlockKind::Code(String::new()),
                                    ));
                                }
                                if ui.button("上移").outline().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::MoveUp(bid));
                                }
                                if ui.button("下移").outline().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::MoveDown(bid));
                                }
                                if ui.button("复制块").outline().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::Duplicate(bid));
                                }
                                if ui.button("删除块").danger().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::Delete(bid));
                                }
                                if ui.button("下方插段").outline().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::InsertParagraphBelow(bid));
                                }
                                if ui.button("关闭").ghost().small().clicked() {
                                    block_menu_op = Some(BlockMenuOp::Close);
                                }
                            });
                        });
                    }

                    // 单一原生所见即所得文档画布
                    ui.container(card_style(&t).p(6)).children(|ui| {
                        ui.scroll().w_fill().h(490).children(|ui| {
                            let resp = ui
                                .custom_area(
                                    NOTE_CANVAS_TAG,
                                    Sizing::FILL,
                                    app.note_canvas.content_height(),
                                )
                                .ime()
                                .keys(&[cpui::Key::Tab, cpui::Key::Escape])
                                .track_pointer()
                                .opaque()
                                .rounded(radius_sm)
                                .response();
                            canvas_actions = app.note_canvas.handle_ui(ui, &resp);
                        });
                    });
                }
                NoteEditorMode::SourceSplit => {
                    ui.row().w_fill().gap(10).items_stretch().children(|ui| {
                        // 左：源码编辑（增加底部留白，避免末行贴边框）
                        ui.container(card_style(&t).p(12).pb(16).gap(8).w_fill())
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.icon(IconName::Markdown).size(15).text_color(accent);
                                            ui.text("Markdown 源码").text_sm().font_semibold();
                                        });
                                        ui.badge(if note.visibility == "org" {
                                            "组织可见"
                                        } else {
                                            "仅自己私密"
                                        })
                                        .tone(if note.visibility == "org" {
                                            Tone::Accent
                                        } else {
                                            Tone::Neutral
                                        });
                                    });
                                divider_h(ui, border);
                                ui.textarea(&mut app.note_body_draft)
                                    .mono()
                                    .h(440)
                                    .placeholder(
                                        "输入 Markdown… 支持 - [ ] 任务 +项目 30m 与 - @time 09:00-10:30 描述",
                                    );
                            });

                        // 右：D13 结构化实时预览（隐藏锚点 + 渲染胶囊）
                        let preview_lines = parse_note_preview_lines(&app.note_body_draft);
                        ui.container(card_style(&t).p(12).gap(8).w_fill())
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.icon(IconName::FileText)
                                                .size(15)
                                                .text_color(success);
                                            ui.text("实时预览（隐藏行尾锚点）")
                                                .text_sm()
                                                .font_semibold();
                                        });
                                        ui.badge(if note.auto_extract_tasks {
                                            "D13 已开启"
                                        } else {
                                            "D13 已关闭"
                                        })
                                        .tone(if note.auto_extract_tasks {
                                            Tone::Success
                                        } else {
                                            Tone::Neutral
                                        });
                                    });
                                divider_h(ui, border);
                                ui.scroll().w_fill().h(440).children(|ui| {
                                    ui.column().w_fill().gap(6).children(|ui| {
                                        for (idx, line) in preview_lines.iter().enumerate() {
                                            ui.key(format!("pl-{idx}"), |ui| match line {
                                                NotePreviewLine::Heading { level, text } => {
                                                    let sz = match level {
                                                        1 => 17.0,
                                                        2 => 15.0,
                                                        _ => 14.0,
                                                    };
                                                    ui.text(text).text_size(sz).font_bold();
                                                }
                                                NotePreviewLine::Task {
                                                    line_no,
                                                    done,
                                                    text,
                                                    anchor,
                                                    estimate,
                                                    project,
                                                } => {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .px(8)
                                                            .py(5)
                                                            .gap(6)
                                                            .items_center()
                                                            .justify_between()
                                                            .bg(if *done {
                                                                success.alpha(0.08)
                                                            } else {
                                                                accent.alpha(0.07)
                                                            })
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.row()
                                                            .gap(6)
                                                            .items_center()
                                                            .w(Sizing::FILL)
                                                            .children(|ui| {
                                                                if ui
                                                                    .button(if *done {
                                                                        "✓"
                                                                    } else {
                                                                        "○"
                                                                    })
                                                                    .ghost()
                                                                    .small()
                                                                    .clicked()
                                                                {
                                                                    toggle_directive_done =
                                                                        Some((*line_no, !*done));
                                                                }
                                                                ui.text(text).text_sm().truncate();
                                                            });
                                                        ui.row()
                                                            .gap(4)
                                                            .items_center()
                                                            .children(|ui| {
                                                                if let Some(p) = project {
                                                                    ui.badge(format!("+{p}"));
                                                                }
                                                                if let Some(e) = estimate {
                                                                    ui.badge(e).primary();
                                                                }
                                                                if anchor.is_some() {
                                                                    ui.badge("已联动").success();
                                                                }
                                                                if ui
                                                                    .button("▶")
                                                                    .outline()
                                                                    .small()
                                                                    .tooltip("为该任务行启动计时器")
                                                                    .clicked()
                                                                {
                                                                    start_directive_timer = Some((
                                                                        text.clone(),
                                                                        anchor
                                                                            .as_ref()
                                                                            .map(|a| a.0.clone()),
                                                                    ));
                                                                }
                                                            });
                                                    });
                                                }
                                                NotePreviewLine::TimeEntry {
                                                    span_label,
                                                    text,
                                                    anchor,
                                                    ..
                                                } => {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .px(8)
                                                            .py(5)
                                                            .gap(6)
                                                            .items_center()
                                                            .bg(Color::hex(0x0D9488).alpha(0.10))
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.badge(format!("⏱ {span_label}"))
                                                            .success();
                                                        ui.text(text).text_sm().truncate();
                                                        ui.spacer();
                                                        if anchor.is_some() {
                                                            ui.badge("已入库");
                                                        }
                                                    });
                                                }
                                                NotePreviewLine::Bullet(s) => {
                                                    ui.row().gap(6).children(|ui| {
                                                        ui.text("•").text_sm().muted();
                                                        ui.text(s).text_sm();
                                                    });
                                                }
                                                NotePreviewLine::Quote(s) => {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .pl(10)
                                                            .py(4)
                                                            .bg(t.muted)
                                                            .border(1, border)
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(s).text_sm().muted();
                                                    });
                                                }
                                                NotePreviewLine::CodeFence(code) => {
                                                    ui.container(
                                                        Style::column()
                                                            .w_fill()
                                                            .p(8)
                                                            .bg(t.muted)
                                                            .border(1, border)
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(code).text_sm().mono();
                                                    });
                                                }
                                                NotePreviewLine::Paragraph(s) => {
                                                    ui.text(s).text_sm();
                                                }
                                                NotePreviewLine::Blank => {
                                                    ui.container(Style::row().h(4))
                                                        .children(|_| {});
                                                }
                                            });
                                        }
                                    });
                                });
                            });
                    });
                }
            }
        } else {
            empty_state(
                ui,
                IconName::FileMarkdown,
                "暂无笔记",
                "点击左上角「新建」创建第一篇 Markdown 笔记",
            );
        }
    });

    // 统一在闭包外延迟应用动作，避免双借用
    if let Some(op) = toolbar_op {
        let mut edited = true;
        match op {
            ToolbarOp::TurnBlock(kind) => app.note_canvas.session.turn_current_into(kind),
            ToolbarOp::InsertTable => app.note_canvas.session.insert_table(3, 3),
            ToolbarOp::InsertImage => {
                app.queue_insert_image();
                edited = false;
            }
            ToolbarOp::InsertTimeEntry => app.note_canvas.session.insert_time_directive("@30m", ""),
            ToolbarOp::ToggleBold => app.note_canvas.session.toggle_bold(),
            ToolbarOp::ToggleItalic => app.note_canvas.session.toggle_italic(),
            ToolbarOp::ToggleUnderline => app.note_canvas.session.toggle_underline(),
            ToolbarOp::ToggleStrike => app.note_canvas.session.toggle_strike(),
            ToolbarOp::ToggleCode => app.note_canvas.session.toggle_code(),
            ToolbarOp::FormatBrush => {
                let had_brush = app.note_canvas.session.has_brush();
                let _ = app.note_canvas.session.pick_or_paint_format();
                edited = had_brush;
            }
            ToolbarOp::Indent => app.note_canvas.session.indent(),
            ToolbarOp::Outdent => app.note_canvas.session.outdent(),
            ToolbarOp::Undo => {
                edited = app.note_canvas.session.undo();
            }
            ToolbarOp::Redo => {
                edited = app.note_canvas.session.redo();
            }
            ToolbarOp::TableAddRow => app.note_canvas.session.table_add_row(true),
            ToolbarOp::TableDelRow => app.note_canvas.session.table_del_row(),
            ToolbarOp::TableAddCol => app.note_canvas.session.table_add_col(true),
            ToolbarOp::TableDelCol => app.note_canvas.session.table_del_col(),
        }
        if edited {
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
    }

    if let Some(cmd) = clicked_slash {
        let open_img = app.note_canvas.session.apply_slash_command(cmd);
        app.note_canvas.slash_selected_idx = 0;
        app.note_canvas.dirty = true;
        app.note_canvas.invalidate_layout();
        app.note_body_draft = app.note_canvas.to_markdown();
        if open_img {
            app.queue_insert_image();
        }
    }

    if let Some(op) = block_menu_op {
        let mut mutated = false;
        match op {
            BlockMenuOp::Turn(bid, kind) => {
                app.note_canvas.session.turn_block_into(bid, kind);
                mutated = true;
            }
            BlockMenuOp::MoveUp(bid) => {
                mutated = app.note_canvas.session.move_block_up(bid);
            }
            BlockMenuOp::MoveDown(bid) => {
                mutated = app.note_canvas.session.move_block_down(bid);
            }
            BlockMenuOp::Duplicate(bid) => {
                app.note_canvas.session.duplicate_block(bid);
                mutated = true;
            }
            BlockMenuOp::Delete(bid) => {
                app.note_canvas.session.delete_block(bid);
                mutated = true;
            }
            BlockMenuOp::InsertParagraphBelow(bid) => {
                app.note_canvas.session.insert_paragraph_below(bid);
                mutated = true;
            }
            BlockMenuOp::Close => {}
        }
        app.note_canvas.open_block_menu = None;
        app.note_canvas.invalidate_layout();
        if mutated {
            app.note_canvas.dirty = true;
            app.note_body_draft = app.note_canvas.to_markdown();
        }
    }

    for action in canvas_actions {
        match action {
            CanvasAction::StartTaskTimer { title, anchor_id } => {
                if let Some(ref note) = active_note {
                    app.start_directive_timer(note.id, anchor_id, &title, note.project_id);
                }
            }
            CanvasAction::ToggleTodoChanged | CanvasAction::DocumentEdited => {
                app.note_body_draft = app.note_canvas.to_markdown();
            }
            CanvasAction::RequestSave => {
                app.save_active_note();
            }
            CanvasAction::RequestInsertImage => {
                app.queue_insert_image();
            }
            CanvasAction::PasteClipboardImage { png } => {
                app.save_note_image_bytes(png, None);
            }
            CanvasAction::OpenBlockMenu { .. } => {}
        }
    }

    if let Some(next_mode) = switch_mode
        && next_mode != app.note_editor_mode
    {
        match (app.note_editor_mode, next_mode) {
            (NoteEditorMode::Wysiwyg, NoteEditorMode::SourceSplit) => {
                app.note_body_draft = app.note_canvas.to_markdown();
            }
            (NoteEditorMode::SourceSplit, NoteEditorMode::Wysiwyg) => {
                let (nid, title) = active_note
                    .as_ref()
                    .map(|n| (Some(n.id), n.title.as_str()))
                    .unwrap_or((None, ""));
                app.note_canvas
                    .sync_from_markdown(nid, title, &app.note_body_draft);
                app.note_canvas.open_block_menu = None;
                app.note_canvas.slash_selected_idx = 0;
            }
            _ => {}
        }
        app.note_editor_mode = next_mode;
    }

    if let Some(id) = select_note_id {
        app.select_note(id);
    }
    if click_new {
        app.create_quick_note();
    }
    if click_save {
        app.save_active_note();
    }
    if click_timer_note
        && let Some(ref note) = active_note
    {
        app.start_note_timer(note);
    }
    if click_export_md {
        app.request_export_dialog(crate::bus::ExportKind::MdDir);
    }
    if let Some(auto_ext) = toggle_auto_extract
        && let Some(ref note) = active_note
    {
        app.set_note_auto_extract(note.id, auto_ext);
    }
    if let Some((title, anchor_id)) = start_directive_timer
        && let Some(ref note) = active_note
    {
        app.start_directive_timer(note.id, anchor_id, &title, note.project_id);
    }
    if let Some((line_no, done)) = toggle_directive_done {
        app.toggle_draft_task_line(line_no, done);
    }
}

/// 右栏：文档大纲 / `[[反向链接]]` / 历史版本 diff。
pub fn render_right(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let Some(note) = app
        .selected_note_id
        .and_then(|id| app.snap.notes.iter().find(|n| n.id == id).cloned())
    else {
        empty_state(
            ui,
            IconName::FileText,
            "未选中笔记",
            "选择笔记查看大纲、反向链接与历史版本",
        );
        return;
    };

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.text("文档元信息").text_sm().font_semibold();
            ui.text(&note.title).text_sm().font_bold();
            if let Some(ref p) = note.project_name {
                ui.badge(format!("关联项目：{p}")).primary();
            }
            ui.text(format!("最近更新：{}", note.updated_label))
                .text_sm()
                .muted();
            if !note.tags.is_empty() {
                ui.flow().gap(4).children(|ui| {
                    for tg in &note.tags {
                        ui.badge(format!("#{tg}"));
                    }
                });
            }
        });

        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::List).size(14).text_color(accent);
                ui.text("文档大纲").text_sm().font_semibold();
            });
            if note.outline.is_empty() {
                ui.text("暂无标题").text_sm().muted();
            } else {
                for (i, (lvl, txt)) in note.outline.iter().enumerate() {
                    let indent = (*lvl as f32 - 1.0).max(0.0) * 12.0;
                    ui.key(format!("out-{i}"), |ui| {
                        ui.row().pl(indent).children(|ui| {
                            ui.text(txt).text_sm().truncate();
                        });
                    });
                }
            }
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Link).size(14).text_color(accent);
                ui.text(format!("反向链接 ({})", note.backlinks.len()))
                    .text_sm()
                    .font_semibold();
            });
            if note.backlinks.is_empty() {
                ui.text("暂无其他笔记引用此文档").text_sm().muted();
            } else {
                for bl in &note.backlinks {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::FileMarkdown)
                            .size(13)
                            .text_color(t.muted_foreground);
                        ui.text(bl).text_sm().truncate();
                    });
                }
            }
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::History)
                    .size(14)
                    .text_color(t.muted_foreground);
                ui.text(format!("历史版本 ({})", note.revisions.len()))
                    .text_sm()
                    .font_semibold();
            });
            for rev in &note.revisions {
                ui.key(rev.id, |ui| {
                    ui.container(inner_card_style(&t).p(8).gap(4)).children(|ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(&rev.summary).text_sm().font_semibold().truncate();
                                ui.text(&rev.created_label).text_sm().muted().mono();
                            });
                        let diff = sjgl_notes::engine::diff_documents(&rev.body, &note.body, true);
                        ui.text(format!("+{} 行 / -{} 行", diff.added, diff.removed))
                            .text_sm()
                            .muted()
                            .mono();
                    });
                });
            }
        });
    });
}
