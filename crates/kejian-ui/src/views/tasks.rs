//! 视图 2：任务与收件箱（左区 = 收件箱置顶 + 项目分组 + 行内录入 + 筛选与搜索；右栏 = 任务详情/依赖/关联笔记）。

use cpui::{Color, IconName, Style, Tone, Ui};
use kejian_core::{Id, TaskStatus};

use crate::app::KejianApp;
use crate::state::{matches_task_filter, Tab, TaskFilter, TaskVm};
use crate::theme::{card_style, divider_h, empty_state, fmt_minutes, inner_card_style};

enum TaskRowAction {
    Select(Id),
    StartTimer(TaskVm),
    SetStatus(Id, TaskStatus),
    RescheduleTomorrow(Id),
    TogglePin(Id),
    CopyTitle(String),
    OpenInSchedule,
}

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let mut row_action: Option<TaskRowAction> = None;
    let mut add_inbox = false;
    let mut clear_filter = false;
    let mut start_add_in_proj: Option<Id> = None;
    let mut submit_proj_task: Option<Id> = None;
    let mut cancel_proj_task = false;
    let mut ctx_menu_active = false;
    let focus_proj_task = std::mem::take(&mut app.project_task_focus_req);

    let filter = app.task_filter;
    let search_q = app.task_search.clone();
    let all_total = app.snap.tasks.len();
    let matched_total = app
        .snap
        .tasks
        .iter()
        .filter(|tk| matches_task_filter(tk, filter, &search_q))
        .count();
    let filtering = filter != TaskFilter::All || !search_q.trim().is_empty();

    ui.column().w_fill().gap(12).children(|ui| {
        // 行内新建任务卡 + 筛选搜索栏
        ui.container(card_style(&t).p(12).gap(10)).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Inbox).size(18).text_color(accent);
                let resp = ui
                    .text_input(&mut app.new_task_draft)
                    .placeholder("快速添加任务，支持 +项目 #tag 30m @今天 !周五 …")
                    .w_fill();
                if resp.submitted() {
                    add_inbox = true;
                }
                if ui.button("添加").primary().icon(IconName::Plus).clicked() {
                    add_inbox = true;
                }
            });
            ui.row()
                .w_fill()
                .gap(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.segmented(&mut app.task_filter).small().children(|g| {
                        g.item(TaskFilter::All, "全部");
                        g.item(TaskFilter::Open, "未完成");
                        g.item(TaskFilter::Doing, "进行中");
                        g.item(TaskFilter::Done, "已完成");
                        g.item(TaskFilter::Overdue, "逾期");
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.text_input(&mut app.task_search)
                            .placeholder("搜索任务、项目或标签…")
                            .icon(IconName::Search)
                            .small()
                            .w(220);
                        if !app.task_search.is_empty()
                            && ui
                                .button("×")
                                .ghost()
                                .small()
                                .tooltip("清空搜索词")
                                .clicked()
                        {
                            app.task_search.clear();
                        }
                        ui.badge(format!("{matched_total}/{all_total}"))
                            .tone(if matched_total == 0 && all_total > 0 {
                                Tone::Warning
                            } else {
                                Tone::Neutral
                            });
                    });
                });
        });

        if filtering && matched_total == 0 {
            ui.container(card_style(&t)).children(|ui| {
                empty_state(
                    ui,
                    IconName::Search,
                    "无匹配任务",
                    "当前筛选条件或关键词没有命中任何任务",
                );
                ui.row().w_fill().justify_center().children(|ui| {
                    if ui.button("清除筛选").outline().small().clicked() {
                        clear_filter = true;
                    }
                });
            });
        }

        // 1. 收件箱固定置顶
        let inbox_tasks: Vec<TaskVm> = app
            .snap
            .tasks
            .iter()
            .filter(|tk| tk.project_id.is_none() && matches_task_filter(tk, filter, &search_q))
            .cloned()
            .collect();
        if !filtering || !inbox_tasks.is_empty() {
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
                        ui.text("未归属项目的临时任务").text_sm().muted();
                    });
                divider_h(ui, border);
                if inbox_tasks.is_empty() {
                    empty_state(
                        ui,
                        IconName::Inbox,
                        "收件箱为空",
                        "上方录入的未归属任务会集中停靠在这里",
                    );
                } else {
                    for tk in &inbox_tasks {
                        render_task_row(
                            ui,
                            tk,
                            app.selected_task_id == Some(tk.id),
                            &mut row_action,
                            &mut ctx_menu_active,
                        );
                    }
                }
            });
        }

        // 2. 按项目分组
        let projects = app.snap.projects.clone();
        let adding_in = app.adding_task_in_project;
        for proj in &projects {
            let group_tasks: Vec<TaskVm> = app
                .snap
                .tasks
                .iter()
                .filter(|tk| {
                    tk.project_id == Some(proj.id) && matches_task_filter(tk, filter, &search_q)
                })
                .cloned()
                .collect();
            let is_adding_here = adding_in == Some(proj.id);
            if filtering && group_tasks.is_empty() && !is_adding_here {
                continue;
            }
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
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text(format!(
                                    "已用 {}",
                                    fmt_minutes(group_tasks.iter().map(|x| x.spent_minutes).sum())
                                ))
                                .text_sm()
                                .muted()
                                .mono();
                                if ui
                                    .button("新建")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Plus)
                                    .tooltip("在此项目下快速新建任务")
                                    .clicked()
                                {
                                    start_add_in_proj = Some(proj.id);
                                }
                            });
                        });
                    divider_h(ui, border);
                    if is_adding_here {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            let resp = ui
                                .text_input(&mut app.project_task_draft)
                                .placeholder(format!("在「{}」新建任务…（Enter 提交 / Esc 取消）", proj.name))
                                .small()
                                .w_fill()
                                .response();
                            if focus_proj_task {
                                ui.focus(&resp);
                            }
                            if resp.submitted() {
                                submit_proj_task = Some(proj.id);
                            }
                            if ui.button("确定").primary().small().clicked() {
                                submit_proj_task = Some(proj.id);
                            }
                            if ui.button("取消").ghost().small().clicked() {
                                cancel_proj_task = true;
                            }
                        });
                    }
                    if group_tasks.is_empty() {
                        if !is_adding_here {
                            ui.text("暂无任务").text_sm().muted();
                        }
                    } else {
                        for tk in &group_tasks {
                            render_task_row(
                                ui,
                                tk,
                                app.selected_task_id == Some(tk.id),
                                &mut row_action,
                                &mut ctx_menu_active,
                            );
                        }
                    }
                });
            });
        }
    });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if clear_filter {
        app.task_filter = TaskFilter::All;
        app.task_search.clear();
    }
    if add_inbox {
        let draft = std::mem::take(&mut app.new_task_draft);
        if !draft.trim().is_empty() {
            app.submit_quick_capture(draft.trim());
        }
    }
    if let Some(pid) = start_add_in_proj {
        app.adding_task_in_project = Some(pid);
        app.project_task_draft.clear();
        app.project_task_focus_req = true;
    }
    if cancel_proj_task {
        app.adding_task_in_project = None;
        app.project_task_draft.clear();
    } else if let Some(pid) = submit_proj_task {
        let draft = std::mem::take(&mut app.project_task_draft);
        app.adding_task_in_project = None;
        if !draft.trim().is_empty() {
            app.create_project_task(draft.trim(), Some(pid));
        }
    }
    if let Some(action) = row_action {
        match action {
            TaskRowAction::Select(id) => app.selected_task_id = Some(id),
            TaskRowAction::StartTimer(tk) => app.start_task_timer(&tk),
            TaskRowAction::SetStatus(id, status) => app.set_task_status(id, status),
            TaskRowAction::RescheduleTomorrow(id) => app.reschedule_task_tomorrow(id),
            TaskRowAction::TogglePin(id) => app.toggle_task_pin(id),
            TaskRowAction::CopyTitle(title) => {
                app.copy_to_clipboard(&title, "已复制任务标题");
            }
            TaskRowAction::OpenInSchedule => {
                app.active_tab = Tab::Schedule;
                app.preview_schedule();
            }
        }
    }
}

fn render_task_row(
    ui: &mut Ui<'_>,
    tk: &TaskVm,
    selected: bool,
    on_action: &mut Option<TaskRowAction>,
    ctx_menu_active: &mut bool,
) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let mut done = tk.status == TaskStatus::Done;
    ui.key(tk.id, |ui| {
        let ((), resp) = ui
            .container(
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
                    .border(
                        1,
                        if selected {
                            accent.alpha(0.45)
                        } else {
                            border.alpha(0.5)
                        },
                    )
                    .rounded(t.radius_sm),
            )
            .children_with_response(|ui| {
                if ui.checkbox(&mut done, "").changed() {
                    *on_action = Some(TaskRowAction::SetStatus(
                        tk.id,
                        if done {
                            TaskStatus::Done
                        } else {
                            TaskStatus::Todo
                        },
                    ));
                }
                if ui.button(&tk.title).ghost().small().w_fill().clicked() {
                    *on_action = Some(TaskRowAction::Select(tk.id));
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
                        *on_action = Some(TaskRowAction::StartTimer(tk.clone()));
                    }
                });
            });
        ui.context_menu(&resp).children(|ui| {
            *ctx_menu_active = true;
            if ui.menu_item("开始计时").clicked() {
                *on_action = Some(TaskRowAction::StartTimer(tk.clone()));
            }
            if ui
                .menu_item(if done { "标为待办" } else { "标记完成" })
                .clicked()
            {
                *on_action = Some(TaskRowAction::SetStatus(
                    tk.id,
                    if done {
                        TaskStatus::Todo
                    } else {
                        TaskStatus::Done
                    },
                ));
            }
            if ui.menu_item("改期到明天").clicked() {
                *on_action = Some(TaskRowAction::RescheduleTomorrow(tk.id));
            }
            if ui
                .menu_item(if tk.schedule_pinned {
                    "取消锁定排班"
                } else {
                    "锁定排班"
                })
                .clicked()
            {
                *on_action = Some(TaskRowAction::TogglePin(tk.id));
            }
            ui.menu_separator();
            if ui.menu_item("复制任务标题").clicked() {
                *on_action = Some(TaskRowAction::CopyTitle(tk.title.clone()));
            }
            if ui.menu_item("在排班中查看").clicked() {
                *on_action = Some(TaskRowAction::OpenInSchedule);
            }
        });
    });
}

/// 右栏：任务详情 / 状态 / 依赖 / 关联笔记。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let selected_id = app
        .selected_task_id
        .or_else(|| app.snap.tasks.first().map(|x| x.id));
    let Some(tk) = selected_id.and_then(|id| app.snap.tasks.iter().find(|x| x.id == id).cloned())
    else {
        empty_state(
            ui,
            IconName::Checklist,
            "未选中任务",
            "点击左侧任意任务查看详情、依赖与关联笔记",
        );
        return;
    };

    let mut new_status = tk.status;
    let mut status_changed = false;
    let mut start_now = false;
    let mut toggle_pin = false;
    let mut reschedule_now = false;
    let mut copy_title = false;
    let mut jump_dep_title: Option<String> = None;
    let mut open_note_title: Option<String> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.badge(&tk.project_name).primary();
                    ui.badge(format!("P{}", tk.priority)).tone(if tk.priority >= 800 {
                        Tone::Warning
                    } else {
                        Tone::Neutral
                    });
                });
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(6)
                .children(|ui| {
                    ui.text(&tk.title).text_size(15).font_bold();
                    if ui
                        .button("")
                        .ghost()
                        .small()
                        .icon(IconName::Copy)
                        .icon_only()
                        .tooltip("复制任务标题")
                        .clicked()
                    {
                        copy_title = true;
                    }
                });
            ui.segmented(&mut new_status).small().children(|g| {
                g.item(TaskStatus::Todo, "待办");
                g.item(TaskStatus::Doing, "进行中");
                g.item(TaskStatus::Done, "已完成");
                g.item(TaskStatus::Dropped, "放弃");
            });
            if new_status != tk.status {
                status_changed = true;
            }
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                if ui
                    .button("开始计时")
                    .primary()
                    .small()
                    .icon(IconName::Play)
                    .clicked()
                {
                    start_now = true;
                }
                if ui
                    .button(if tk.schedule_pinned {
                        "取消锁定"
                    } else {
                        "锁定排班"
                    })
                    .outline()
                    .small()
                    .icon(IconName::Lock)
                    .clicked()
                {
                    toggle_pin = true;
                }
                if ui.button("改期到明天").outline().small().clicked() {
                    reschedule_now = true;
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
            meta_line(ui, "硬截止", tk.due_label.as_deref().unwrap_or("无"));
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
                    ui.key(dep.as_str(), |ui| {
                        if ui
                            .button(dep)
                            .ghost()
                            .small()
                            .icon(IconName::GitBranch)
                            .tooltip("点击跳转至前置任务")
                            .clicked()
                        {
                            jump_dep_title = Some(dep.clone());
                        }
                    });
                }
            }
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("关联笔记").text_sm().font_semibold();
                    if ui
                        .button("新建关联笔记")
                        .ghost()
                        .small()
                        .icon(IconName::FilePlus)
                        .tooltip("打开或创建同名笔记")
                        .clicked()
                    {
                        open_note_title = Some(tk.title.clone());
                    }
                });
            if tk.linked_notes.is_empty() {
                ui.text("暂无关联笔记").text_sm().muted();
            } else {
                for n in &tk.linked_notes {
                    ui.key(n.as_str(), |ui| {
                        if ui
                            .button(n)
                            .ghost()
                            .small()
                            .icon(IconName::FileMarkdown)
                            .tooltip("点击在笔记视图中打开")
                            .clicked()
                        {
                            open_note_title = Some(n.clone());
                        }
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
    if reschedule_now {
        app.reschedule_task_tomorrow(tk.id);
    }
    if copy_title {
        app.copy_to_clipboard(&tk.title, "已复制任务标题");
    }
    if let Some(dep_name) = jump_dep_title {
        let lower = dep_name.to_lowercase();
        let found = app
            .snap
            .tasks
            .iter()
            .find(|x| x.title.to_lowercase() == lower)
            .or_else(|| {
                app.snap
                    .tasks
                    .iter()
                    .find(|x| x.title.to_lowercase().contains(&lower))
            })
            .map(|x| x.id);
        if let Some(id) = found {
            app.selected_task_id = Some(id);
        } else {
            app.push_toast(
                crate::bus::ToastTone::Info,
                format!("未在当前列表找到前置任务：{dep_name}"),
            );
        }
    }
    if let Some(note_title) = open_note_title {
        app.open_note_by_title(&note_title);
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
