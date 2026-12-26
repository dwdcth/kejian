//! 视图 2：任务与收件箱（左区 = 收件箱置顶 + 项目分组 + 行内录入；右栏 = 任务详情/依赖/关联笔记）。

use cpui::{Color, IconName, Style, Tone, Ui};
use sjgl_core::{Id, TaskStatus};

use crate::app::SjglApp;
use crate::state::TaskVm;
use crate::theme::{card_style, divider_h, empty_state, fmt_minutes, inner_card_style};

pub fn render_main(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let mut selected_clicked: Option<Id> = None;
    let mut start_timer_task: Option<TaskVm> = None;
    let mut toggle_done: Option<(Id, TaskStatus)> = None;
    let mut add_inbox = false;

    ui.column().w_fill().gap(12).children(|ui| {
        // 行内新建任务卡
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Inbox).size(18).text_color(accent);
                let resp = ui
                    .text_input(&mut app.new_task_draft)
                    .placeholder("向收件箱添加任务，支持 +项目 #tag 30m !YYYY-MM-DD …")
                    .w_fill();
                if resp.submitted() {
                    add_inbox = true;
                }
                if ui.button("添加").primary().icon(IconName::Plus).clicked() {
                    add_inbox = true;
                }
            });
        });

        // 1. 收件箱（project_id IS NULL）固定置顶
        let inbox_tasks: Vec<TaskVm> = app
            .snap
            .tasks
            .iter()
            .filter(|tk| tk.project_id.is_none())
            .cloned()
            .collect();
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Inbox).size(16).text_color(accent);
                        ui.text("收件箱").text_size(15).font_semibold();
                        ui.badge(inbox_tasks.len().to_string()).primary();
                    });
                    ui.text("project_id IS NULL").text_sm().muted().mono();
                });
            divider_h(ui, border);
            if inbox_tasks.is_empty() {
                empty_state(ui, IconName::Inbox, "收件箱为空", "上方录入的未归属任务会集中停靠在这里");
            } else {
                for tk in &inbox_tasks {
                    render_task_row(
                        ui,
                        tk,
                        app.selected_task_id == Some(tk.id),
                        &mut selected_clicked,
                        &mut toggle_done,
                        &mut start_timer_task,
                    );
                }
            }
        });

        // 2. 按项目分组
        let projects = app.snap.projects.clone();
        for proj in &projects {
            let group_tasks: Vec<TaskVm> = app
                .snap
                .tasks
                .iter()
                .filter(|tk| tk.project_id == Some(proj.id))
                .cloned()
                .collect();
            let pcolor = Color::hex(proj.color);
            ui.key(proj.id, |ui| {
                ui.container(card_style(&t)).children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.container(Style::row().w(10).h(10).rounded(3).bg(pcolor))
                                    .children(|_| {});
                                ui.text(&proj.name).text_size(15).font_semibold();
                                ui.badge(format!("{} 项", group_tasks.len()));
                                if proj.is_billable {
                                    ui.badge("可计费").success();
                                }
                            });
                            ui.text(format!(
                                "已用 {}",
                                fmt_minutes(group_tasks.iter().map(|x| x.spent_minutes).sum())
                            ))
                            .text_sm()
                            .muted()
                            .mono();
                        });
                    divider_h(ui, border);
                    if group_tasks.is_empty() {
                        ui.text("暂无任务").text_sm().muted();
                    } else {
                        for tk in &group_tasks {
                            render_task_row(
                                ui,
                                tk,
                                app.selected_task_id == Some(tk.id),
                                &mut selected_clicked,
                                &mut toggle_done,
                                &mut start_timer_task,
                            );
                        }
                    }
                });
            });
        }
    });

    if add_inbox {
        let draft = std::mem::take(&mut app.new_task_draft);
        if !draft.trim().is_empty() {
            app.create_inbox_task(draft.trim());
        }
    }
    if let Some(id) = selected_clicked {
        app.selected_task_id = Some(id);
    }
    if let Some((id, status)) = toggle_done {
        app.set_task_status(id, status);
    }
    if let Some(tk) = start_timer_task {
        app.start_task_timer(&tk);
    }
}

fn render_task_row(
    ui: &mut Ui<'_>,
    tk: &TaskVm,
    selected: bool,
    on_select: &mut Option<Id>,
    on_toggle: &mut Option<(Id, TaskStatus)>,
    on_start: &mut Option<TaskVm>,
) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let mut done = tk.status == TaskStatus::Done;
    ui.key(tk.id, |ui| {
        ui.container(
            Style::row()
                .w_fill()
                .px(10)
                .py(7)
                .gap(8)
                .items_center()
                .justify_between()
                .bg(if selected {
                    accent.alpha(0.10)
                } else {
                    Color::hex(0).alpha(0.0)
                })
                .border(1, if selected { accent.alpha(0.45) } else { border.alpha(0.5) })
                .rounded(t.radius_sm),
        )
        .children(|ui| {
            if ui.checkbox(&mut done, "").changed() {
                *on_toggle = Some((
                    tk.id,
                    if done { TaskStatus::Done } else { TaskStatus::Todo },
                ));
            }
            if ui.button(&tk.title).ghost().small().w_fill().clicked() {
                *on_select = Some(tk.id);
            }
            ui.row().gap(6).items_center().children(|ui| {
                if tk.schedule_pinned {
                    ui.icon(IconName::Lock)
                        .size(13)
                        .text_color(t.muted_foreground)
                        .tooltip("排班已锁定");
                }
                if tk.overdue {
                    ui.badge("逾期").danger();
                } else if let Some(ref due) = tk.due_label {
                    ui.badge(due);
                }
                ui.text(format!(
                    "{}/{}",
                    fmt_minutes(tk.spent_minutes),
                    fmt_minutes(tk.estimate_minutes)
                ))
                .text_sm()
                .muted()
                .mono();
                if ui
                    .button("")
                    .ghost()
                    .small()
                    .icon(IconName::Play)
                    .icon_only()
                    .tooltip("开表计时")
                    .clicked()
                {
                    *on_start = Some(tk.clone());
                }
            });
        });
    });
}

/// 右栏：任务详情 / 状态 / 依赖 / 关联笔记。
pub fn render_right(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let selected_id = app
        .selected_task_id
        .or_else(|| app.snap.tasks.first().map(|x| x.id));
    let Some(tk) = selected_id.and_then(|id| app.snap.tasks.iter().find(|x| x.id == id).cloned())
    else {
        empty_state(ui, IconName::Checklist, "未选中任务", "点击左侧任意任务查看详情、依赖与关联笔记");
        return;
    };

    let mut new_status = tk.status;
    let mut status_changed = false;
    let mut start_now = false;
    let mut toggle_pin = false;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.badge(&tk.project_name).primary();
                ui.badge(format!("P{}", tk.priority)).tone(if tk.priority >= 800 {
                    Tone::Warning
                } else {
                    Tone::Neutral
                });
            });
            ui.text(&tk.title).text_size(15).font_bold();
            ui.segmented(&mut new_status).small().children(|g| {
                g.item(TaskStatus::Todo, "待办");
                g.item(TaskStatus::Doing, "进行中");
                g.item(TaskStatus::Done, "已完成");
                g.item(TaskStatus::Dropped, "放弃");
            });
            if new_status != tk.status {
                status_changed = true;
            }
            ui.row().gap(8).items_center().children(|ui| {
                if ui.button("开始计时").primary().small().icon(IconName::Play).clicked() {
                    start_now = true;
                }
                if ui
                    .button(if tk.schedule_pinned { "取消锁定" } else { "锁定排班" })
                    .outline()
                    .small()
                    .icon(IconName::Lock)
                    .clicked()
                {
                    toggle_pin = true;
                }
            });
        });

        ui.container(inner_card_style(&t)).children(|ui| {
            ui.text("排班与工时").text_sm().font_semibold();
            meta_line(ui, "预估工时", &fmt_minutes(tk.estimate_minutes));
            meta_line(ui, "已记工时", &fmt_minutes(tk.spent_minutes));
            meta_line(
                ui,
                "计划时段",
                tk.scheduled_label.as_deref().unwrap_or("尚未排定"),
            );
            meta_line(
                ui,
                "硬截止",
                tk.due_label.as_deref().unwrap_or("无"),
            );
            let pct = if tk.estimate_minutes > 0 {
                (tk.spent_minutes as f64 / tk.estimate_minutes as f64).min(1.0)
            } else {
                0.0
            };
            ui.progress(pct);
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.text("前置依赖").text_sm().font_semibold();
            if tk.deps.is_empty() {
                ui.text("无前置依赖").text_sm().muted();
            } else {
                for dep in &tk.deps {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::GitBranch).size(13).text_color(t.muted_foreground);
                        ui.text(dep).text_sm().truncate();
                    });
                }
            }
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.text("关联笔记").text_sm().font_semibold();
            if tk.linked_notes.is_empty() {
                ui.text("暂无关联笔记").text_sm().muted();
            } else {
                for n in &tk.linked_notes {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::FileMarkdown).size(13).text_color(t.accent);
                        ui.text(n).text_sm().truncate();
                    });
                }
            }
        });
    });

    if status_changed {
        app.set_task_status(tk.id, new_status);
    }
    if start_now {
        app.start_task_timer(&tk);
    }
    if toggle_pin {
        app.toggle_task_pin(tk.id);
    }
}

fn meta_line(ui: &mut Ui<'_>, k: &str, v: &str) {
    ui.row()
        .w_fill()
        .items_center()
        .justify_between()
        .children(|ui| {
            ui.text(k).text_sm().muted();
            ui.text(v).text_sm().mono();
        });
}
