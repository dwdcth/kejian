//! 视图 4：笔记（左区 = 搜索 + 笔记列表 + Markdown 源码与结构化实时预览双栏；
//! 右栏 = 大纲 / `[[反向链接]]` / 历史版本 diff）。
//!
//! D13 严格实现：
//! - 预览区隐藏行尾 `^t_<8hex>` / `^e_<8hex>` 锚点；
//! - 任务行渲染 `▶` 开表按钮 + `✓` 完成胶囊；
//! - `@time` 行渲染时长胶囊；
//! - 每篇笔记独立 `auto_extract_tasks` 开关；
//! - 工具栏一键 `"▶ 为当前笔记开表"`。

use cpui::{Color, IconName, Sizing, Style, Tone, Ui};

use crate::app::SjglApp;
use crate::state::{parse_note_preview_lines, NotePreviewLine};
use crate::theme::{card_style, divider_h, empty_state, inner_card_style};

pub fn render_main(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let success = t.success;

    let mut select_note_id = None;
    let mut click_new = false;
    let mut click_save = false;
    let mut click_timer_note = false;
    let mut click_export_md = false;
    let mut toggle_auto_extract: Option<bool> = None;
    let mut start_directive_timer: Option<(String, Option<String>)> = None;
    let mut toggle_directive_done: Option<(usize, bool)> = None;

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
                || n.tags.iter().any(|tg| tg.to_ascii_lowercase().contains(&query))
        })
        .cloned()
        .collect();

    let active_note = app
        .selected_note_id
        .and_then(|id| app.snap.notes.iter().find(|n| n.id == id).cloned());

    ui.column().w_fill().gap(10).children(|ui| {
        // 工具栏
        ui.container(card_style(&t).p(11)).children(|ui| {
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
                            .w(240);
                        if ui.button("新建").outline().small().icon(IconName::Plus).clicked() {
                            click_new = true;
                        }
                    });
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
                        }
                        if ui
                            .button("▶ 为当前笔记开表")
                            .primary()
                            .small()
                            .clicked()
                        {
                            click_timer_note = true;
                        }
                        if ui.button("保存").outline().small().icon(IconName::Save).clicked() {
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

        // Markdown 源码 + 结构化实时预览双栏
        if let Some(ref note) = active_note {
            ui.row().w_fill().gap(10).items_stretch().children(|ui| {
                // 左：源码编辑（增加底部留白，避免末行贴边框）
                ui.container(card_style(&t).p(12).pb(16).gap(8).w_fill()).children(|ui| {
                    ui.row().w_fill().items_center().justify_between().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Markdown).size(15).text_color(accent);
                            ui.text("Markdown 源码").text_sm().font_semibold();
                        });
                        ui.badge(if note.visibility == "org" { "组织可见" } else { "仅自己私密" })
                            .tone(if note.visibility == "org" {
                                Tone::Accent
                            } else {
                                Tone::Neutral
                            });
                    });
                    divider_h(ui, border);
                    ui.textarea(&mut app.note_body_draft)
                        .mono()
                        .h(404)
                        .placeholder("输入 Markdown… 支持 - [ ] 任务 +项目 30m 与 - @time 09:00-10:30 描述");
                });

                // 右：D13 结构化实时预览（隐藏锚点 + 渲染胶囊）
                let preview_lines = parse_note_preview_lines(&app.note_body_draft);
                ui.container(card_style(&t).p(12).gap(8).w_fill()).children(|ui| {
                    ui.row().w_fill().items_center().justify_between().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::FileText).size(15).text_color(success);
                            ui.text("实时预览（隐藏行尾锚点）").text_sm().font_semibold();
                        });
                        ui.badge(if note.auto_extract_tasks { "D13 已开启" } else { "D13 已关闭" })
                            .tone(if note.auto_extract_tasks {
                                Tone::Success
                            } else {
                                Tone::Neutral
                            });
                    });
                    divider_h(ui, border);
                    ui.scroll().w_fill().h(390).children(|ui| {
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
                                            ui.row().gap(6).items_center().w(Sizing::FILL).children(|ui| {
                                                if ui
                                                    .button(if *done { "✓" } else { "○" })
                                                    .ghost()
                                                    .small()
                                                    .clicked()
                                                {
                                                    toggle_directive_done = Some((*line_no, !*done));
                                                }
                                                ui.text(text).text_sm().truncate();
                                            });
                                            ui.row().gap(4).items_center().children(|ui| {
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
                                                        anchor.as_ref().map(|a| a.0.clone()),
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
                                            ui.badge(format!("⏱ {span_label}")).success();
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
                                        ui.container(Style::row().h(4)).children(|_| {});
                                    }
                                });
                            }
                        });
                    });
                });
            });
        } else {
            empty_state(ui, IconName::FileMarkdown, "暂无笔记", "点击左上角「新建」创建第一篇 Markdown 笔记");
        }
    });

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
        empty_state(ui, IconName::FileText, "未选中笔记", "选择笔记查看大纲、反向链接与历史版本");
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
                        ui.icon(IconName::FileMarkdown).size(13).text_color(t.muted_foreground);
                        ui.text(bl).text_sm().truncate();
                    });
                }
            }
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::History).size(14).text_color(t.muted_foreground);
                ui.text(format!("历史版本 ({})", note.revisions.len()))
                    .text_sm()
                    .font_semibold();
            });
            for rev in &note.revisions {
                ui.key(rev.id, |ui| {
                    ui.container(inner_card_style(&t).p(8).gap(4)).children(|ui| {
                        ui.row().w_fill().items_center().justify_between().children(|ui| {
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
