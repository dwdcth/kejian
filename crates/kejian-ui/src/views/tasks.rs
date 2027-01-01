//! 工作台（Tasks × Timeline 融合）：
//! - 左栏：智能视图 + 项目/领域筛选 + 活跃目标进度（宽/标准屏常驻，紧凑/窄屏收为左侧抽屉）；
//! - 中栏：无边框左对齐任务清单，支持宽容看板 / Must-Should-Want / 按项目切换、拖拽排块、快速开表与 `稍后` 折叠；
//! - 详情：`render_task_detail_body` 复用于任务详情抽屉与上下文右栏。

use chrono::Timelike;
use cpui::{Color, IconName, Sizing, Style, Tone, Ui};
use kejian_core::{Id, TaskStatus};

use crate::app::KejianApp;
use crate::state::{
    classify_task_kanban, classify_task_msw, matches_task_filter, matches_workbench_scope,
    AdaptiveLayout, DraggedTask, KanbanBucket, MswBucket, Tab, TaskFilter, TaskVm,
    TaskWorkflowMode, WorkbenchCenterView, WorkbenchScope,
};
use crate::theme::{card_style, divider_h, empty_state, fmt_minutes, inner_card_style};

enum TaskRowAction {
    SelectAndOpen(Id),
    StartTimer(TaskVm),
    ScheduleToday(TaskVm),
    SetStatus(Id, TaskStatus),
    RescheduleTomorrow(Id),
    TogglePin(Id),
    CopyTitle(String),
    OpenLinkedNote(String),
    OpenInSchedule,
}

/// 工作台 / 排班共享的左侧导航栏（智能视图 + 项目/领域 + 活跃目标/里程碑）。
pub fn render_left_sidebar(app: &mut KejianApp, ui: &mut Ui<'_>, show_org_switcher: bool) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let danger = t.danger;
    let success = t.success;
    let warning = t.warning;

    let org_opts: Vec<(Id, String)> = app
        .snap
        .orgs
        .iter()
        .map(|o| (o.id, o.name.clone()))
        .collect();
    let mut org_sel = app.snap.active_org_id;
    let mut switch_org_to: Option<Id> = None;
    let mut next_scope: Option<WorkbenchScope> = None;
    let mut start_add_in_proj: Option<Id> = None;
    let mut open_habits_view = false;
    let gam = app.snap.gamification.clone();
    let pending_habits = app
        .snap
        .habits
        .iter()
        .filter(|h| h.due_today && !h.done_today)
        .count();

    let open_today = app
        .snap
        .tasks
        .iter()
        .filter(|tk| matches_workbench_scope(tk, WorkbenchScope::Today))
        .count();
    let open_inbox = app
        .snap
        .tasks
        .iter()
        .filter(|tk| matches_workbench_scope(tk, WorkbenchScope::Inbox))
        .count();
    let open_all = app
        .snap
        .tasks
        .iter()
        .filter(|tk| matches_workbench_scope(tk, WorkbenchScope::AllOpen))
        .count();
    let done_count = app
        .snap
        .tasks
        .iter()
        .filter(|tk| matches_workbench_scope(tk, WorkbenchScope::Done))
        .count();

    let scope = app.workbench_scope;
    let projects = &app.snap.projects;
    let mut active_goals: Vec<(Id, String, f64, usize, usize, u32)> = projects
        .iter()
        .filter_map(|p| {
            let total = app
                .snap
                .tasks
                .iter()
                .filter(|tk| tk.project_id == Some(p.id))
                .count();
            if total == 0 {
                return None;
            }
            let done = app
                .snap
                .tasks
                .iter()
                .filter(|tk| tk.project_id == Some(p.id) && tk.status == TaskStatus::Done)
                .count();
            let pct = done as f64 / total as f64;
            Some((p.id, p.name.clone(), pct, done, total, p.color))
        })
        .collect();
    // 优先展示尚有未完成任务、进度靠前的活跃项目
    active_goals.sort_by_key(|(_, _, _, done, total, _)| (*done == *total, *done, std::cmp::Reverse(*total)));
    active_goals.truncate(3);

    ui.scroll().fill().children(|ui| {
        ui.column().w_fill().p(10).gap(14).children(|ui| {
            if show_org_switcher && !org_opts.is_empty() {
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.text("工作空间").text_sm().muted();
                    if ui.select(&mut org_sel, &org_opts).small().w_fill().changed() {
                        switch_org_to = Some(org_sel);
                    }
                });
                divider_h(ui, border);
            }

            // 0. 国风修为迷你卡（可在设置中关闭）
            if gam.enabled {
                let rank_col = Color::hex(gam.rank_color);
                let xp_pct = if gam.xp_next > 0 {
                    (gam.xp as f64 / gam.xp_next as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let hp_pct = if gam.max_hp > 0 {
                    (gam.hp as f64 / gam.max_hp as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let ((), gresp) = ui
                    .container(
                        Style::column()
                            .w_fill()
                            .p(9)
                            .gap(5)
                            .bg(rank_col.alpha(0.07))
                            .border(1, rank_col.alpha(0.28))
                            .rounded(t.radius),
                    )
                    .children_with_response(|ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(4)
                            .children(|ui| {
                                ui.badge(format!("{}级 {}", gam.level, gam.rank_title))
                                    .tone(Tone::Accent);
                                if gam.forgiving_mode {
                                    ui.badge("休沐").tone(Tone::Success);
                                }
                                ui.text(format!("{} 青蚨", gam.coins))
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(warning)
                                    .mono();
                            });
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text("修为").text_sm().muted();
                            ui.container(Style::row().w(84).h(5).rounded(99).bg(t.muted))
                                .children(|ui| {
                                    ui.container(
                                        Style::row()
                                            .w((84.0 * xp_pct as f32).round().max(2.0))
                                            .h(5)
                                            .rounded(99)
                                            .bg(rank_col),
                                    )
                                    .children(|_| {});
                                });
                            ui.text(format!("{}/{}", gam.xp, gam.xp_next))
                                .text_sm()
                                .muted()
                                .mono()
                                .truncate();
                        });
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text("心力").text_sm().muted();
                            ui.container(Style::row().w(84).h(5).rounded(99).bg(t.muted))
                                .children(|ui| {
                                    ui.container(
                                        Style::row()
                                            .w((84.0 * hp_pct as f32).round().max(2.0))
                                            .h(5)
                                            .rounded(99)
                                            .bg(if hp_pct < 0.35 { danger } else { success }),
                                    )
                                    .children(|_| {});
                                });
                            ui.text(format!("{}/{}", gam.hp, gam.max_hp))
                                .text_sm()
                                .muted()
                                .mono()
                                .truncate();
                        });
                        if pending_habits > 0 {
                            ui.text(format!("待修功课 {pending_habits} 项 · 查看 →"))
                                .text_sm()
                                .text_color(accent)
                                .truncate();
                        }
                    });
                if gresp.clicked() {
                    open_habits_view = true;
                }
            }

            // 1. 智能视图
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text("智能视图").text_sm().font_semibold().muted();
                let smart_items: [(WorkbenchScope, &str, IconName, usize, bool); 4] = [
                    (WorkbenchScope::Today, "今日聚焦", IconName::Flame, open_today, true),
                    (WorkbenchScope::Inbox, "收件箱", IconName::Inbox, open_inbox, false),
                    (WorkbenchScope::AllOpen, "全部未完成", IconName::Checklist, open_all, false),
                    (WorkbenchScope::Done, "已完成日志", IconName::Check, done_count, false),
                ];
                for (sc, label, icon, count, hot) in smart_items {
                    let active = scope == sc;
                    ui.key(label, |ui| {
                        let st = Style::row()
                            .w_fill()
                            .px(8)
                            .py(6)
                            .gap(7)
                            .items_center()
                            .rounded(t.radius_sm)
                            .bg(if active {
                                accent.alpha(0.11)
                            } else {
                                Color::hex(0).alpha(0.0)
                            });
                        let ((), resp) = ui.container(st).children_with_response(|ui| {
                            if active {
                                ui.container(Style::row().w(3).h(14).rounded(2).bg(accent))
                                    .children(|_| {});
                            }
                            ui.icon(icon)
                                .size(14)
                                .text_color(if active { accent } else { t.muted_foreground });
                            ui.text(label)
                                .text_sm()
                                .font_medium()
                                .w(Sizing::FILL)
                                .truncate();
                            if count > 0 {
                                if hot {
                                    ui.badge(count.to_string()).tone(Tone::Danger);
                                } else {
                                    ui.text(count.to_string()).text_sm().muted().mono();
                                }
                            }
                        });
                        if resp.clicked() {
                            next_scope = Some(sc);
                        }
                    });
                }
            });

            // 2. 项目与领域
            ui.column().w_fill().gap(2).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("项目与领域").text_sm().font_semibold().muted();
                    });
                for proj in projects {
                    let open_cnt = app
                        .snap
                        .tasks
                        .iter()
                        .filter(|tk| {
                            tk.project_id == Some(proj.id)
                                && !matches!(tk.status, TaskStatus::Done | TaskStatus::Dropped)
                        })
                        .count();
                    let active = scope == WorkbenchScope::Project(proj.id);
                    let pcol = Color::hex(proj.color);
                    ui.key(proj.id, |ui| {
                        let st = Style::row()
                            .w_fill()
                            .px(8)
                            .py(5)
                            .gap(7)
                            .items_center()
                            .rounded(t.radius_sm)
                            .bg(if active {
                                accent.alpha(0.11)
                            } else {
                                Color::hex(0).alpha(0.0)
                            });
                        let ((), resp) = ui.container(st).children_with_response(|ui| {
                            if active {
                                ui.container(Style::row().w(3).h(14).rounded(2).bg(accent))
                                    .children(|_| {});
                            }
                            ui.container(Style::row().w(8).h(8).rounded(3).bg(pcol))
                                .children(|_| {});
                            ui.text(&proj.name)
                                .text_sm()
                                .w(Sizing::FILL)
                                .truncate();
                            ui.text(open_cnt.to_string()).text_sm().muted().mono();
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::Plus)
                                .icon_only()
                                .tooltip("在此项目快速新建任务")
                                .clicked()
                            {
                                start_add_in_proj = Some(proj.id);
                            }
                        });
                        if resp.clicked() {
                            next_scope = Some(WorkbenchScope::Project(proj.id));
                        }
                    });
                }
            });

            // 3. 活跃目标 / 里程碑
            if !active_goals.is_empty() {
                divider_h(ui, border);
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.text("项目进度 · 里程碑").text_sm().font_semibold().muted();
                    for (pid, name, pct, done, total, col) in active_goals {
                        ui.key(pid, |ui| {
                            ui.container(inner_card_style(&t).p(9).gap(5)).children(|ui| {
                                ui.text(&name).text_sm().font_semibold().truncate();
                                ui.progress(pct);
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.text(format!("{done}/{total} 已完成"))
                                            .text_sm()
                                            .muted()
                                            .mono();
                                        let pct_text = format!("{}%", (pct * 100.0).round() as i32);
                                        ui.text(pct_text)
                                            .text_sm()
                                            .font_medium()
                                            .text_color(if pct >= 0.99 {
                                                success
                                            } else if pct >= 0.5 {
                                                Color::hex(col)
                                            } else {
                                                warning
                                            })
                                            .mono();
                                    });
                            });
                        });
                    }
                });
            }
            let _ = danger;
        });
    });

    if let Some(oid) = switch_org_to {
        app.switch_org(oid);
    }
    if let Some(sc) = next_scope {
        app.workbench_scope = sc;
        app.workbench_center_view = WorkbenchCenterView::Tasks;
        app.active_tab = Tab::Tasks;
        app.close_nav_sheet_req = true;
    }
    if open_habits_view {
        app.workbench_center_view = WorkbenchCenterView::HabitsRewards;
        app.active_tab = Tab::Tasks;
        app.close_nav_sheet_req = true;
    }
    if let Some(pid) = start_add_in_proj {
        app.workbench_scope = WorkbenchScope::Project(pid);
        app.active_tab = Tab::Tasks;
        app.adding_task_in_project = Some(pid);
        app.project_task_draft.clear();
        app.project_task_focus_req = true;
        app.close_nav_sheet_req = true;
    }
}

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>, layout: AdaptiveLayout) {
    if app.snap.gamification.enabled
        && app.workbench_center_view == WorkbenchCenterView::HabitsRewards
    {
        render_habits_and_rewards(app, ui, layout);
        return;
    }

    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let danger = t.danger;
    let warning = t.warning;
    let success = t.success;

    let mut row_action: Option<TaskRowAction> = None;
    let mut add_task = false;
    let mut wb_create_proj_req: Option<String> = None;
    let wb_ctx = crate::views::short_syntax_ui::local_parse_context();
    let wb_projects_snap = app.snap.projects.clone();
    let wb_known_tags = app.known_tags();
    let mut clear_filter = false;
    let mut submit_proj_task: Option<Id> = None;
    let mut cancel_proj_task = false;
    let mut ctx_menu_active = false;
    let mut quick_checkin_habit: Option<Id> = None;
    let mut open_ai_planner = false;
    let focus_proj_task = std::mem::take(&mut app.project_task_focus_req);
    let focus_quick_add = std::mem::take(&mut app.workbench_quick_add_focus_req);
    let due_habits_strip: Vec<(Id, String, i32)> = if app.snap.gamification.enabled {
        app.snap
            .habits
            .iter()
            .filter(|h| h.due_today && !h.done_today)
            .take(3)
            .map(|h| (h.id, h.title.clone(), h.streak))
            .collect()
    } else {
        Vec::new()
    };

    let scope = app.workbench_scope;
    let filter = app.task_filter;
    let search_q = app.task_search.clone();
    let scope_title = match scope {
        WorkbenchScope::Today => "今日聚焦".to_string(),
        WorkbenchScope::Inbox => "收件箱".to_string(),
        WorkbenchScope::AllOpen => "全部未完成".to_string(),
        WorkbenchScope::Done => "已完成日志".to_string(),
        WorkbenchScope::Project(pid) => app
            .snap
            .projects
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "项目任务".to_string()),
    };

    let matched: Vec<&TaskVm> = app
        .snap
        .tasks
        .iter()
        .filter(|tk| matches_workbench_scope(tk, scope) && matches_task_filter(tk, filter, &search_q))
        .collect();
    let total_est: i32 = matched.iter().map(|tk| tk.estimate_minutes).sum();
    let hide_proj_chip = matches!(scope, WorkbenchScope::Project(_)) || layout.win_w < 860.0;
    let filtering = filter != TaskFilter::All || !search_q.trim().is_empty();
    let is_narrow = layout.win_w < 920.0;
    let adding_in = app.adding_task_in_project;
    let active_proj_color = match scope {
        WorkbenchScope::Project(pid) => app
            .snap
            .projects
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.color),
        _ => None,
    };

    ui.column().w_fill().gap(10).children(|ui| {
        // 顶标题 + 工作流模式切换 + 搜索
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(8)
            .children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    if let Some(col) = active_proj_color {
                        ui.container(Style::row().w(10).h(10).rounded(3).bg(Color::hex(col)))
                            .children(|_| {});
                    }
                    ui.text(&scope_title).text_size(19).font_bold().truncate();
                    ui.badge(format!("{} 项", matched.len())).primary();
                    if total_est > 0 && !is_narrow {
                        ui.text(format!("合计估时 {}", fmt_minutes(total_est)))
                            .text_sm()
                            .muted()
                            .mono();
                    }
                });
                if !is_narrow {
                    ui.row().gap(6).items_center().children(|ui| {
                        if app.snap.gamification.enabled {
                            ui.segmented(&mut app.workbench_center_view)
                                .small()
                                .children(|g| {
                                    g.item(WorkbenchCenterView::Tasks, "任务清单");
                                    g.item(WorkbenchCenterView::HabitsRewards, "功课与雅赏");
                                });
                        }
                        if ui
                            .button("AI 规划")
                            .outline()
                            .small()
                            .icon(IconName::Sparkle)
                            .tooltip("打开 AI 国风目标与功课规划器")
                            .clicked()
                        {
                            open_ai_planner = true;
                        }
                    });
                }
            });

        if is_narrow {
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                if app.snap.gamification.enabled {
                    ui.segmented(&mut app.workbench_center_view)
                        .small()
                        .children(|g| {
                            g.item(WorkbenchCenterView::Tasks, "任务");
                            g.item(WorkbenchCenterView::HabitsRewards, "功课");
                        });
                }
                ui.segmented(&mut app.task_workflow).small().children(|g| {
                    g.item(TaskWorkflowMode::Kanban, "看板");
                    g.item(TaskWorkflowMode::MustShouldWant, "轻重");
                    g.item(TaskWorkflowMode::ByProject, "项目");
                });
                if ui
                    .button("AI 规划")
                    .outline()
                    .small()
                    .icon(IconName::Sparkle)
                    .clicked()
                {
                    open_ai_planner = true;
                }
            });
        } else {
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                ui.segmented(&mut app.task_workflow).small().children(|g| {
                    g.item(TaskWorkflowMode::Kanban, "宽容看板");
                    g.item(TaskWorkflowMode::MustShouldWant, "必做/应做/愿做");
                    g.item(TaskWorkflowMode::ByProject, "按项目");
                });
            });
        }

        // 今日功课微打卡条（有待修功课时出现，一键打卡）
        if !due_habits_strip.is_empty() {
            ui.flow()
                .w_fill()
                .px(8)
                .py(5)
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.badge("今日功课").tone(Tone::Success);
                    for (hid, htitle, hstreak) in &due_habits_strip {
                        ui.key(*hid, |ui| {
                            if ui
                                .button(format!("+ {htitle} ({hstreak}日)"))
                                .outline()
                                .small()
                                .clicked()
                            {
                                quick_checkin_habit = Some(*hid);
                            }
                        });
                    }
                    if ui.button("全部 →").ghost().small().clicked() {
                        app.workbench_center_view = WorkbenchCenterView::HabitsRewards;
                    }
                });
        }

        // Super Productivity 风格快速添加任务卡（标题 + 7 符号自动补全 + 工具栏浮层 + 可展开笔记）
        ui.column().w_fill().gap(8).children(|ui| {
            let parsed_wb = kejian_core::short_syntax::parse_rich(&app.new_task_draft, &wb_ctx);
            let mut quick_add_resp: Option<cpui::Response> = None;
            let qa_pop_before = app.quick_add.open_popover;

            let ((), qa_card_resp) = ui.container(card_style(&t).p(10).gap(6)).children_with_response(|ui| {
                // 1. 标题输入行
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let placeholder = match scope {
                        WorkbenchScope::Project(_) => format!(
                            "在「{scope_title}」添加任务（#标签 @16:00 ^截止 !1 ~30m *每天 // 备注）…"
                        ),
                        _ => "任务标题（支持 +项目 #标签 @16:00 ^截止 !1 ~30m *每天 // 备注）…".to_string(),
                    };
                    let resp = ui
                        .text_input(&mut app.new_task_draft)
                        .placeholder(placeholder)
                        .small()
                        .w_fill()
                        .response();
                    if focus_quick_add {
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        add_task = true;
                    }
                    quick_add_resp = Some(resp);
                    if ui.button("添加").primary().small().icon(IconName::Plus).clicked() {
                        add_task = true;
                    }
                });

                // 2. 自动补全弹条（# + @ ^ ! ~ *）+ 实时元数据胶囊预览
                if let Some(qa_resp) = quick_add_resp {
                    let wb_ac = crate::views::short_syntax_ui::render_autocomplete_popup(
                        ui,
                        "wb-ac",
                        &qa_resp,
                        &app.new_task_draft,
                        &wb_projects_snap,
                        &wb_known_tags,
                        true,
                        &wb_ctx,
                    );
                    if wb_ac.completed {
                        add_task = false;
                    }
                    if let Some(new_name) = wb_ac.create_project_name {
                        wb_create_proj_req = Some(new_name);
                    }
                    if wb_ac.refocus_input {
                        app.workbench_quick_add_focus_req = true;
                    }
                }
                if !app.new_task_draft.trim().is_empty() {
                    crate::views::short_syntax_ui::render_parsed_preview_strip(
                        ui,
                        &parsed_wb,
                        &wb_projects_snap,
                        false,
                    );
                }

                divider_h(ui, border);

                // 3. Super Productivity 快捷元数据工具栏
                let effective_proj_id = parsed_wb
                    .directive
                    .project
                    .as_deref()
                    .and_then(|pn| {
                        crate::views::short_syntax_ui::match_project(&wb_projects_snap, pn)
                            .map(|p| p.id)
                    })
                    .or_else(|| app.quick_add.project_override.flatten())
                    .or_else(|| match scope {
                        WorkbenchScope::Project(pid)
                            if app.quick_add.project_override.is_none()
                                && parsed_wb.directive.project.is_none() =>
                        {
                            Some(pid)
                        }
                        _ => None,
                    });
                let (proj_label, proj_dot_col) = if let Some(pid) = effective_proj_id {
                    wb_projects_snap
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| (p.name.clone(), Some(p.color)))
                        .unwrap_or_else(|| ("项目".into(), None))
                } else if let Some(ref pn) = parsed_wb.directive.project {
                    (format!("{pn}*"), Some(0x16A34A))
                } else {
                    ("收件箱".into(), None)
                };

                let eff_sched_date = parsed_wb.directive.date.or_else(|| {
                    if app.quick_add.schedule_cleared {
                        None
                    } else {
                        app.quick_add.schedule_date.or(match scope {
                            WorkbenchScope::Today => Some(wb_ctx.today),
                            _ => None,
                        })
                    }
                });
                let eff_sched_time = parsed_wb.scheduled_time.or(app.quick_add.schedule_time);
                let sched_label = if parsed_wb.is_now {
                    Some("现在".to_string())
                } else if let Some(d) = eff_sched_date {
                    let day_lbl = if d == wb_ctx.today {
                        "今天".to_string()
                    } else if d == wb_ctx.today + chrono::Duration::days(1) {
                        "明天".to_string()
                    } else {
                        d.format("%m/%d").to_string()
                    };
                    if let Some(tm) = eff_sched_time {
                        Some(format!("{day_lbl} {}", tm.format("%H:%M")))
                    } else {
                        Some(day_lbl)
                    }
                } else {
                    None
                };

                let eff_dl = parsed_wb.directive.deadline.or(app.quick_add.deadline);
                let dl_label = eff_dl.map(|d| {
                    if d == wb_ctx.today {
                        "今天".to_string()
                    } else if d == wb_ctx.today + chrono::Duration::days(1) {
                        "明天".to_string()
                    } else {
                        d.format("%m/%d").to_string()
                    }
                });

                let eff_prio = parsed_wb.priority.or(app.quick_add.priority);
                let (prio_label, prio_col) = match eff_prio {
                    Some(p) if p >= 800 => (Some("高优"), danger),
                    Some(p) if p >= 600 => (Some("中优"), warning),
                    Some(_) => (Some("低优"), accent),
                    None => (None, t.muted_foreground),
                };

                let eff_est = parsed_wb
                    .directive
                    .estimate_minutes
                    .or(app.quick_add.estimate_minutes);
                let est_label = eff_est.map(kejian_core::short_syntax::format_duration);

                let eff_rec = parsed_wb
                    .recurrence_rule
                    .as_deref()
                    .or(app.quick_add.recurrence_rule.as_deref());
                let rec_label = kejian_core::recurrence::format_recurrence_label(eff_rec);

                let note_active = app.quick_add.show_note
                    || !app.quick_add.note_draft.trim().is_empty()
                    || parsed_wb.note.is_some();
                let top_active = app.quick_add.add_to_top || parsed_wb.add_to_top;
                let cur_pop = app.quick_add.open_popover;
                let toggle_pop = |app_qa: &mut crate::state::QuickAddState, target| {
                    app_qa.open_popover = if app_qa.open_popover == Some(target) {
                        None
                    } else {
                        Some(target)
                    };
                };

                use crate::state::QuickAddPopover;
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    // 1. 附加笔记开关
                    ui.key("qa-note-btn", |ui| {
                        let st = Style::row()
                            .w(28)
                            .h(26)
                            .rounded(13)
                            .items_center()
                            .justify_center()
                            .bg(if note_active {
                                accent.alpha(0.14)
                            } else {
                                t.surface
                            })
                            .border(1, if note_active { accent.alpha(0.45) } else { border });
                        let ((), r) = ui.container(st).children_with_response(|ui| {
                            ui.icon(IconName::MessageSquare)
                                .size(14)
                                .text_color(if note_active { accent } else { t.muted_foreground });
                        });
                        ui.tooltip(&r, "展开/收起附加笔记（或行尾输入 // 备注）");
                        if r.clicked() {
                            app.quick_add.show_note = !app.quick_add.show_note;
                        }
                    });

                    // 2. 置顶添加开关
                    ui.key("qa-top-btn", |ui| {
                        let st = Style::row()
                            .w(26)
                            .h(26)
                            .rounded(t.radius_sm)
                            .items_center()
                            .justify_center()
                            .bg(if top_active {
                                accent.alpha(0.14)
                            } else {
                                t.surface
                            })
                            .border(1, if top_active { accent.alpha(0.45) } else { border });
                        let ((), r) = ui.container(st).children_with_response(|ui| {
                            ui.icon(IconName::UploadLine)
                                .size(14)
                                .text_color(if top_active { accent } else { t.muted_foreground });
                        });
                        ui.tooltip(&r, "置顶添加到顶部（或输入 ^top）");
                        if r.clicked() {
                            app.quick_add.add_to_top = !app.quick_add.add_to_top;
                        }
                    });

                    // 竖分隔线
                    ui.container(Style::row().w(1).h(16).bg(border))
                        .children(|_| {});

                    // 3. 项目 / 收件箱
                    ui.key("qa-proj-pill", |ui| {
                        let active =
                            effective_proj_id.is_some() || cur_pop == Some(QuickAddPopover::Project);
                        let ((), r) = ui
                            .container(
                                Style::row()
                                    .px(8)
                                    .h(26)
                                    .gap(5)
                                    .items_center()
                                    .rounded(t.radius_sm)
                                    .bg(if active { accent.alpha(0.08) } else { t.surface })
                                    .border(
                                        1,
                                        if cur_pop == Some(QuickAddPopover::Project) {
                                            accent.alpha(0.55)
                                        } else {
                                            border
                                        },
                                    ),
                            )
                            .children_with_response(|ui| {
                                if let Some(col) = proj_dot_col {
                                    ui.container(Style::row().w(8).h(8).rounded(4).bg(Color::hex(col)))
                                        .children(|_| {});
                                } else {
                                    ui.icon(IconName::Inbox)
                                        .size(13)
                                        .text_color(t.success);
                                }
                                ui.text(&proj_label).text_sm().font_medium().truncate();
                            });
                        ui.tooltip(&r, "选择归属项目（或输入 +项目名）");
                        if r.clicked() {
                            toggle_pop(&mut app.quick_add, QuickAddPopover::Project);
                        }
                    });

                    // 4. 日程（今天 / 时间 + 内联 ×）
                    ui.key("qa-sched-pill", |ui| {
                        let has_sched = sched_label.is_some();
                        ui.row().gap(2).items_center().children(|ui| {
                            let ((), r) = ui
                                .container(
                                    Style::row()
                                        .px(8)
                                        .h(26)
                                        .gap(5)
                                        .items_center()
                                        .rounded(t.radius_sm)
                                        .bg(if has_sched {
                                            accent.alpha(0.12)
                                        } else {
                                            t.surface
                                        })
                                        .border(
                                            1,
                                            if cur_pop == Some(QuickAddPopover::Schedule) {
                                                accent.alpha(0.55)
                                            } else if has_sched {
                                                accent.alpha(0.32)
                                            } else {
                                                border
                                            },
                                        ),
                                )
                                .children_with_response(|ui| {
                                    ui.icon(IconName::Calendar)
                                        .size(13)
                                        .text_color(if has_sched { accent } else { t.muted_foreground });
                                    ui.text(sched_label.as_deref().unwrap_or("日程"))
                                        .text_sm()
                                        .font_medium()
                                        .text_color(if has_sched { t.foreground } else { t.muted_foreground });
                                });
                            ui.tooltip(&r, "设置计划日期/时间（或输入 @16:00 / @明天下午3点）");
                            if r.clicked() {
                                toggle_pop(&mut app.quick_add, QuickAddPopover::Schedule);
                            }
                            if has_sched
                                && ui.button("×").ghost().small().tooltip("清除计划日程").clicked()
                            {
                                app.quick_add.schedule_date = None;
                                app.quick_add.schedule_time = None;
                                app.quick_add.schedule_cleared = true;
                            }
                        });
                    });

                    // 5. 截止日期
                    ui.key("qa-dl-pill", |ui| {
                        let has_dl = dl_label.is_some();
                        ui.row().gap(2).items_center().children(|ui| {
                            let ((), r) = ui
                                .container(
                                    Style::row()
                                        .px(8)
                                        .h(26)
                                        .gap(5)
                                        .items_center()
                                        .rounded(t.radius_sm)
                                        .bg(if has_dl { danger.alpha(0.10) } else { t.surface })
                                        .border(
                                            1,
                                            if cur_pop == Some(QuickAddPopover::Deadline) {
                                                danger.alpha(0.55)
                                            } else {
                                                border
                                            },
                                        ),
                                )
                                .children_with_response(|ui| {
                                    ui.icon(IconName::Flag)
                                        .size(13)
                                        .text_color(if has_dl { danger } else { t.muted_foreground });
                                    ui.text(dl_label.as_deref().unwrap_or("截止日期"))
                                        .text_sm()
                                        .text_color(if has_dl { danger } else { t.muted_foreground });
                                });
                            ui.tooltip(&r, "设置硬截止日期（或输入 ^周五 / !月底）");
                            if r.clicked() {
                                toggle_pop(&mut app.quick_add, QuickAddPopover::Deadline);
                            }
                            if has_dl
                                && ui.button("×").ghost().small().tooltip("清除截止日期").clicked()
                            {
                                app.quick_add.deadline = None;
                            }
                        });
                    });

                    // 6. 优先级
                    ui.key("qa-prio-pill", |ui| {
                        let has_prio = prio_label.is_some();
                        ui.row().gap(2).items_center().children(|ui| {
                            let ((), r) = ui
                                .container(
                                    Style::row()
                                        .px(8)
                                        .h(26)
                                        .gap(4)
                                        .items_center()
                                        .rounded(t.radius_sm)
                                        .bg(if has_prio { prio_col.alpha(0.12) } else { t.surface })
                                        .border(
                                            1,
                                            if cur_pop == Some(QuickAddPopover::Priority) {
                                                prio_col.alpha(0.55)
                                            } else {
                                                border
                                            },
                                        ),
                                )
                                .children_with_response(|ui| {
                                    ui.text("!")
                                        .text_sm()
                                        .font_bold()
                                        .text_color(if has_prio { prio_col } else { t.muted_foreground });
                                    ui.text(prio_label.unwrap_or("优先级"))
                                        .text_sm()
                                        .text_color(if has_prio { prio_col } else { t.muted_foreground });
                                });
                            ui.tooltip(&r, "设置优先级（或输入 !1 / !2 / !3 / !!! / p1）");
                            if r.clicked() {
                                toggle_pop(&mut app.quick_add, QuickAddPopover::Priority);
                            }
                            if has_prio
                                && ui.button("×").ghost().small().tooltip("恢复默认优先级").clicked()
                            {
                                app.quick_add.priority = None;
                            }
                        });
                    });

                    // 7. 预估时长
                    ui.key("qa-est-pill", |ui| {
                        let has_est = est_label.is_some();
                        ui.row().gap(2).items_center().children(|ui| {
                            let ((), r) = ui
                                .container(
                                    Style::row()
                                        .px(8)
                                        .h(26)
                                        .gap(4)
                                        .items_center()
                                        .rounded(t.radius_sm)
                                        .bg(if has_est { accent.alpha(0.10) } else { t.surface })
                                        .border(
                                            1,
                                            if cur_pop == Some(QuickAddPopover::Estimate) {
                                                accent.alpha(0.55)
                                            } else {
                                                border
                                            },
                                        ),
                                )
                                .children_with_response(|ui| {
                                    ui.icon(IconName::Hourglass)
                                        .size(13)
                                        .text_color(if has_est { accent } else { t.muted_foreground });
                                    ui.text(est_label.as_deref().unwrap_or("估计"))
                                        .text_sm()
                                        .text_color(if has_est { accent } else { t.muted_foreground });
                                });
                            ui.tooltip(&r, "设置预估时长（或输入 ~30m / 1.5h）");
                            if r.clicked() {
                                toggle_pop(&mut app.quick_add, QuickAddPopover::Estimate);
                            }
                            if has_est
                                && ui.button("×").ghost().small().tooltip("清除估时").clicked()
                            {
                                app.quick_add.estimate_minutes = None;
                            }
                        });
                    });

                    // 8. 重复规则
                    ui.key("qa-rec-pill", |ui| {
                        let has_rec = rec_label.is_some();
                        ui.row().gap(2).items_center().children(|ui| {
                            let ((), r) = ui
                                .container(
                                    Style::row()
                                        .px(8)
                                        .h(26)
                                        .gap(4)
                                        .items_center()
                                        .rounded(t.radius_sm)
                                        .bg(if has_rec { success.alpha(0.12) } else { t.surface })
                                        .border(
                                            1,
                                            if cur_pop == Some(QuickAddPopover::Recurrence) {
                                                success.alpha(0.55)
                                            } else {
                                                border
                                            },
                                        ),
                                )
                                .children_with_response(|ui| {
                                    ui.icon(IconName::Repeat)
                                        .size(13)
                                        .text_color(if has_rec { success } else { t.muted_foreground });
                                    ui.text(rec_label.as_deref().unwrap_or("重复"))
                                        .text_sm()
                                        .text_color(if has_rec { success } else { t.muted_foreground });
                                });
                            ui.tooltip(&r, "设置重复规则（或输入 *每天 / *工作日 / *每周一三五）");
                            if r.clicked() {
                                toggle_pop(&mut app.quick_add, QuickAddPopover::Recurrence);
                            }
                            if has_rec
                                && ui.button("×").ghost().small().tooltip("清除重复").clicked()
                            {
                                app.quick_add.recurrence_rule = None;
                            }
                        });
                    });
                });

                // 4. 内联快捷选择面板
                if let Some(pop) = app.quick_add.open_popover {
                    ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                        ui.flow().w_fill().gap(4).items_center().children(|ui| {
                            match pop {
                                QuickAddPopover::Project => {
                                    ui.key("qp-inbox", |ui| {
                                        if ui.button("收件箱").outline().small().clicked() {
                                            app.quick_add.project_override = Some(None);
                                            app.quick_add.open_popover = None;
                                        }
                                    });
                                    for p in &wb_projects_snap {
                                        ui.key(format!("qp-{}", p.id), |ui| {
                                            if ui.button(format!("+{}", p.name)).outline().small().clicked() {
                                                app.quick_add.project_override = Some(Some(p.id));
                                                app.quick_add.open_popover = None;
                                            }
                                        });
                                    }
                                }
                                QuickAddPopover::Schedule => {
                                    use chrono::{Datelike, Duration, NaiveTime};
                                    let today = wb_ctx.today;
                                    let tomorrow = today + Duration::days(1);
                                    let days_to_mon =
                                        (7 - today.weekday().num_days_from_monday()) as i64;
                                    let next_mon = today + Duration::days(days_to_mon.max(1));
                                    let presets: [(&str, chrono::NaiveDate, Option<NaiveTime>); 6] = [
                                        ("今天", today, None),
                                        ("明天", tomorrow, None),
                                        ("下周一", next_mon, None),
                                        ("今天 14:00", today, NaiveTime::from_hms_opt(14, 0, 0)),
                                        ("今天 16:00", today, NaiveTime::from_hms_opt(16, 0, 0)),
                                        ("明天 09:00", tomorrow, NaiveTime::from_hms_opt(9, 0, 0)),
                                    ];
                                    for (lbl, d, tm) in presets {
                                        ui.key(format!("qs-{lbl}"), |ui| {
                                            if ui.button(lbl).outline().small().clicked() {
                                                app.quick_add.schedule_date = Some(d);
                                                app.quick_add.schedule_time = tm;
                                                app.quick_add.schedule_cleared = false;
                                                app.quick_add.open_popover = None;
                                            }
                                        });
                                    }
                                    ui.key("qs-clear", |ui| {
                                        if ui.button("清除").ghost().small().clicked() {
                                            app.quick_add.schedule_date = None;
                                            app.quick_add.schedule_time = None;
                                            app.quick_add.schedule_cleared = true;
                                            app.quick_add.open_popover = None;
                                        }
                                    });
                                }
                                QuickAddPopover::Deadline => {
                                    use chrono::{Datelike, Duration};
                                    let today = wb_ctx.today;
                                    let tomorrow = today + Duration::days(1);
                                    let fri_delta = (4i64 - today.weekday().num_days_from_monday() as i64 + 7) % 7;
                                    let this_fri = today + Duration::days(fri_delta);
                                    let next_month_first = if today.month() == 12 {
                                        chrono::NaiveDate::from_ymd_opt(today.year() + 1, 1, 1)
                                    } else {
                                        chrono::NaiveDate::from_ymd_opt(today.year(), today.month() + 1, 1)
                                    };
                                    let month_end = next_month_first
                                        .map(|d| d - Duration::days(1))
                                        .unwrap_or(today);
                                    let plus_7 = today + Duration::days(7);
                                    for (lbl, d) in [
                                        ("今天", today),
                                        ("明天", tomorrow),
                                        ("本周五", this_fri),
                                        ("月底", month_end),
                                        ("7天后", plus_7),
                                    ] {
                                        ui.key(format!("qd-{lbl}"), |ui| {
                                            if ui.button(lbl).outline().small().clicked() {
                                                app.quick_add.deadline = Some(d);
                                                app.quick_add.open_popover = None;
                                            }
                                        });
                                    }
                                    ui.key("qd-clear", |ui| {
                                        if ui.button("清除").ghost().small().clicked() {
                                            app.quick_add.deadline = None;
                                            app.quick_add.open_popover = None;
                                        }
                                    });
                                }
                                QuickAddPopover::Priority => {
                                    for (lbl, p) in [
                                        ("高优 (!1)", Some(900)),
                                        ("中优 (!2)", Some(650)),
                                        ("低优 (!3)", Some(350)),
                                        ("默认", None),
                                    ] {
                                        ui.key(format!("qpr-{lbl}"), |ui| {
                                            if ui.button(lbl).outline().small().clicked() {
                                                app.quick_add.priority = p;
                                                app.quick_add.open_popover = None;
                                            }
                                        });
                                    }
                                }
                                QuickAddPopover::Estimate => {
                                    for (lbl, m) in [
                                        ("15m", 15),
                                        ("30m", 30),
                                        ("45m", 45),
                                        ("1h", 60),
                                        ("1.5h", 90),
                                        ("2h", 120),
                                        ("4h", 240),
                                    ] {
                                        ui.key(format!("qe-{lbl}"), |ui| {
                                            if ui.button(lbl).outline().small().clicked() {
                                                app.quick_add.estimate_minutes = Some(m);
                                                app.quick_add.open_popover = None;
                                            }
                                        });
                                    }
                                    ui.key("qe-clear", |ui| {
                                        if ui.button("清除").ghost().small().clicked() {
                                            app.quick_add.estimate_minutes = None;
                                            app.quick_add.open_popover = None;
                                        }
                                    });
                                }
                                QuickAddPopover::Recurrence => {
                                    for (lbl, rule) in [
                                        ("不重复", ""),
                                        ("每日", "daily"),
                                        ("工作日", "weekdays"),
                                        ("每周", "weekly:1"),
                                        ("每周一三五", "weekly:1,3,5"),
                                        ("每月", "monthly:1"),
                                    ] {
                                        ui.key(format!("qr-{lbl}"), |ui| {
                                            if ui.button(lbl).outline().small().clicked() {
                                                app.quick_add.recurrence_rule =
                                                    (!rule.is_empty()).then(|| rule.to_string());
                                                app.quick_add.open_popover = None;
                                            }
                                        });
                                    }
                                }
                            }
                        });
                    });
                }

                // 5. 可展开附加笔记框（Ctrl+Enter / ⌘+Enter 提交任务）
                if app.quick_add.show_note {
                    divider_h(ui, border);
                    let note_resp = ui
                        .textarea(&mut app.quick_add.note_draft)
                        .multiline(2)
                        .placeholder("添加笔记…（按 Ctrl+Enter / ⌘+Enter 添加任务）")
                        .w_fill()
                        .response();
                    let submit_note = note_resp.focused()
                        && (ui.input().shortcuts.iter().any(|s| {
                            s.key == cpui::KeyCode::Named(cpui::Key::Enter)
                                && (s.mods.ctrl || s.mods.cmd)
                        }) || (ui.input().command && ui.key_pressed(cpui::Key::Enter)));
                    if submit_note {
                        ui.take_key(cpui::Key::Enter);
                        add_task = true;
                    }
                }
            });
            if qa_pop_before.is_some()
                && qa_pop_before == app.quick_add.open_popover
                && ui.input().pressed
                && ui
                    .pointer()
                    .is_some_and(|(px, py)| !qa_card_resp.rect().contains(px, py))
            {
                app.quick_add.open_popover = None;
            }

            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                ui.segmented(&mut app.task_filter).small().children(|g| {
                    g.item(TaskFilter::All, "全部");
                    g.item(TaskFilter::Open, "未完");
                    g.item(TaskFilter::Doing, "进行");
                    g.item(TaskFilter::Done, "已完");
                    g.item(TaskFilter::Overdue, "逾期");
                });
                ui.row().gap(4).items_center().children(|ui| {
                    let sresp = ui
                        .text_input(&mut app.task_search)
                        .placeholder("搜索任务或标签…")
                        .icon(IconName::Search)
                        .small()
                        .w(if is_narrow { 150 } else { 190 })
                        .response();
                    if sresp.submitted() {
                        // 即时筛选，保持聚焦
                    }
                    if !app.task_search.is_empty()
                        && ui.button("×").ghost().small().tooltip("清空搜索").clicked()
                    {
                        app.task_search.clear();
                    }
                });
            });
        });

        // 若从左栏点击了某项目的 + 新建，内联显示录入条
        if let Some(pid) = adding_in {
            let pname = app
                .snap
                .projects
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.name.as_str())
                .unwrap_or("项目");
            ui.container(inner_card_style(&t).p(8)).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let resp = ui
                        .text_input(&mut app.project_task_draft)
                        .placeholder(format!("在「{pname}」新建任务…（回车提交）"))
                        .small()
                        .w_fill()
                        .response();
                    if focus_proj_task {
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        submit_proj_task = Some(pid);
                    }
                    if ui.button("确定").primary().small().clicked() {
                        submit_proj_task = Some(pid);
                    }
                    if ui.button("取消").ghost().small().clicked() {
                        cancel_proj_task = true;
                    }
                });
            });
        }

        divider_h(ui, border);

        if matched.is_empty() {
            empty_state(
                ui,
                if filtering { IconName::Search } else { IconName::Inbox },
                if filtering { "无匹配任务" } else { "当前清单已清空" },
                if filtering {
                    "当前筛选条件或关键词未命中任务"
                } else {
                    "可在上方快速录入，或从左侧切换其他项目/智能视图"
                },
            );
            if filtering {
                ui.row().w_fill().justify_center().children(|ui| {
                    if ui.button("清除筛选").outline().small().clicked() {
                        clear_filter = true;
                    }
                });
            }
        } else if scope == WorkbenchScope::Done {
            render_group_section(
                ui,
                "done-all",
                "已完成",
                success,
                &matched,
                app.selected_task_id,
                hide_proj_chip,
                false,
                &mut row_action,
                &mut ctx_menu_active,
            );
        } else {
            let mut later_items: Vec<&TaskVm> = Vec::new();
            match app.task_workflow {
                TaskWorkflowMode::Kanban => {
                    let mut doing = Vec::new();
                    let mut next = Vec::new();
                    let mut waiting = Vec::new();
                    for &tk in &matched {
                        match classify_task_kanban(tk) {
                            KanbanBucket::InProgress => doing.push(tk),
                            KanbanBucket::Next => next.push(tk),
                            KanbanBucket::Waiting => waiting.push(tk),
                            KanbanBucket::Later => later_items.push(tk),
                        }
                    }
                    for (idx, (gkey, title, color, items)) in [
                        ("kb-doing", "进行中", danger, doing),
                        ("kb-next", "下一步", accent, next),
                        ("kb-wait", "等待中", warning, waiting),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if !items.is_empty() {
                            render_group_section(
                                ui,
                                gkey,
                                title,
                                color,
                                &items,
                                app.selected_task_id,
                                hide_proj_chip,
                                idx == 0,
                                &mut row_action,
                                &mut ctx_menu_active,
                            );
                        }
                    }
                }
                TaskWorkflowMode::MustShouldWant => {
                    let mut must = Vec::new();
                    let mut should = Vec::new();
                    let mut want = Vec::new();
                    for &tk in &matched {
                        match classify_task_msw(tk) {
                            MswBucket::Must => must.push(tk),
                            MswBucket::Should => should.push(tk),
                            MswBucket::Want => want.push(tk),
                            MswBucket::Later => later_items.push(tk),
                        }
                    }
                    for (idx, (gkey, title, color, items)) in [
                        ("msw-must", "必做", danger, must),
                        ("msw-should", "应做", warning, should),
                        ("msw-want", "愿做", accent, want),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if !items.is_empty() {
                            render_group_section(
                                ui,
                                gkey,
                                title,
                                color,
                                &items,
                                app.selected_task_id,
                                hide_proj_chip,
                                idx == 0,
                                &mut row_action,
                                &mut ctx_menu_active,
                            );
                        }
                    }
                }
                TaskWorkflowMode::ByProject => {
                    let inbox_items: Vec<&TaskVm> = matched
                        .iter()
                        .copied()
                        .filter(|tk| tk.project_id.is_none())
                        .collect();
                    if !inbox_items.is_empty() {
                        render_group_section(
                            ui,
                            "proj-inbox",
                            "收件箱",
                            t.muted_foreground,
                            &inbox_items,
                            app.selected_task_id,
                            true,
                            false,
                            &mut row_action,
                            &mut ctx_menu_active,
                        );
                    }
                    for proj in &app.snap.projects {
                        let pitems: Vec<&TaskVm> = matched
                            .iter()
                            .copied()
                            .filter(|tk| tk.project_id == Some(proj.id))
                            .collect();
                        if !pitems.is_empty() {
                            let gkey = format!("proj-{}", proj.id);
                            render_group_section(
                                ui,
                                &gkey,
                                &proj.name,
                                Color::hex(proj.color),
                                &pitems,
                                app.selected_task_id,
                                true,
                                false,
                                &mut row_action,
                                &mut ctx_menu_active,
                            );
                        }
                    }
                }
            }

            if !later_items.is_empty() {
                ui.column().w_fill().gap(4).children(|ui| {
                    let toggle_lbl = format!(
                        "{} 稍后 — {} 项（默认折叠降低压迫感）",
                        if app.workbench_later_open { "▾" } else { "▸" },
                        later_items.len()
                    );
                    if ui.button(toggle_lbl).ghost().small().clicked() {
                        app.workbench_later_open = !app.workbench_later_open;
                    }
                    if app.workbench_later_open {
                        for tk in &later_items {
                            render_task_row(
                                ui,
                                tk,
                                app.selected_task_id == Some(tk.id),
                                hide_proj_chip,
                                false,
                                &mut row_action,
                                &mut ctx_menu_active,
                            );
                        }
                    }
                });
            }
        }
    });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if open_ai_planner {
        app.show_ai_goal_planner_modal = true;
    }
    if let Some(hid) = quick_checkin_habit {
        app.checkin_habit(hid, "pos");
    }
    if clear_filter {
        app.task_filter = TaskFilter::All;
        app.task_search.clear();
    }
    if let Some(new_name) = wb_create_proj_req {
        let _ = app.create_project_inline(&new_name);
        app.workbench_quick_add_focus_req = true;
    }
    if add_task {
        app.submit_quick_add(scope);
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
            TaskRowAction::SelectAndOpen(id) => {
                app.selected_task_id = Some(id);
                app.show_task_detail_sheet = true;
            }
            TaskRowAction::StartTimer(tk) => app.start_task_timer(&tk),
            TaskRowAction::ScheduleToday(tk) => {
                let now = chrono::Local::now();
                let rounded = (((now.hour() * 60 + now.minute()) + 14) / 15 * 15) as i32;
                let (target_date, start_min) = if rounded >= 23 * 60 {
                    (now.date_naive() + chrono::Duration::days(1), 9 * 60)
                } else {
                    (now.date_naive(), rounded)
                };
                let dragged = DraggedTask {
                    task_id: tk.id,
                    title: tk.title,
                    estimate_minutes: tk.estimate_minutes,
                    project_id: tk.project_id,
                    project_name: tk.project_name,
                };
                app.schedule_task_on_timeline(dragged, target_date, start_min);
            }
            TaskRowAction::SetStatus(id, status) => app.set_task_status(id, status),
            TaskRowAction::RescheduleTomorrow(id) => app.reschedule_task_tomorrow(id),
            TaskRowAction::TogglePin(id) => app.toggle_task_pin(id),
            TaskRowAction::CopyTitle(title) => {
                app.copy_to_clipboard(&title, "已复制任务标题");
            }
            TaskRowAction::OpenLinkedNote(title) => {
                app.open_note_by_title(&title);
            }
            TaskRowAction::OpenInSchedule => {
                app.active_tab = Tab::Schedule;
                app.preview_schedule();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_group_section(
    ui: &mut Ui<'_>,
    group_key: &str,
    title: &str,
    accent_color: Color,
    items: &[&TaskVm],
    selected_id: Option<Id>,
    hide_proj_chip: bool,
    highlight_first: bool,
    row_action: &mut Option<TaskRowAction>,
    ctx_menu_active: &mut bool,
) {
    let t = ui.theme();
    let total_est: i32 = items.iter().map(|tk| tk.estimate_minutes).sum();
    ui.key(group_key, |ui| {
        ui.column().w_fill().gap(2).children(|ui| {
            ui.row()
                .w_fill()
                .px(6)
                .pt(6)
                .pb(4)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.row().gap(7).items_center().children(|ui| {
                        ui.container(Style::row().w(3).h(13).rounded(2).bg(accent_color))
                            .children(|_| {});
                        ui.text(title).text_size(13).font_bold();
                    });
                    ui.text(format!("{} 项 · {}", items.len(), fmt_minutes(total_est)))
                        .text_sm()
                        .muted()
                        .mono();
                });
            divider_h(ui, t.border.alpha(0.65));
            for (idx, tk) in items.iter().enumerate() {
                render_task_row(
                    ui,
                    tk,
                    selected_id == Some(tk.id),
                    hide_proj_chip,
                    highlight_first && idx == 0,
                    row_action,
                    ctx_menu_active,
                );
            }
        });
    });
}

fn render_task_row(
    ui: &mut Ui<'_>,
    tk: &TaskVm,
    selected: bool,
    hide_proj_chip: bool,
    emphasize: bool,
    on_action: &mut Option<TaskRowAction>,
    ctx_menu_active: &mut bool,
) {
    let t = ui.theme();
    let accent = t.accent;
    let danger = t.danger;
    let warning = t.warning;
    let mut done = tk.status == TaskStatus::Done;
    let (prio_sym, prio_color) = if tk.overdue || tk.priority >= 800 {
        ("▲", danger)
    } else if tk.priority >= 500 || tk.today {
        ("△", warning)
    } else {
        ("▽", accent)
    };
    let dragged_payload = DraggedTask {
        task_id: tk.id,
        title: tk.title.clone(),
        estimate_minutes: tk.estimate_minutes,
        project_id: tk.project_id,
        project_name: tk.project_name.clone(),
    };

    ui.key(tk.id, |ui| {
        let ((), resp) = ui
            .container(
                Style::row()
                    .w_fill()
                    .px(8)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .bg(if selected {
                        accent.alpha(0.10)
                    } else {
                        Color::hex(0).alpha(0.0)
                    })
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
                ui.text(prio_sym).text_sm().font_bold().text_color(prio_color);

                ui.row()
                    .w(Sizing::FILL)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        let mut txt = ui.text(&tk.title).truncate();
                        if emphasize && !done {
                            txt = txt.font_semibold();
                        }
                        if done {
                            txt = txt.muted();
                        }
                        drop(txt);
                        if tk.status == TaskStatus::Doing && tk.estimate_minutes > 0 {
                            let pct = (tk.spent_minutes as f64 / tk.estimate_minutes as f64)
                                .clamp(0.05, 1.0);
                            ui.container(Style::row().w(34).h(4).rounded(99).bg(t.muted))
                                .children(|ui| {
                                    ui.container(
                                        Style::row()
                                            .w((34.0 * pct as f32).max(3.0))
                                            .h(4)
                                            .rounded(99)
                                            .bg(accent),
                                    )
                                    .children(|_| {});
                                });
                        }
                    });

                ui.row().gap(5).items_center().children(|ui| {
                    if let Some(first_note) = tk.linked_notes.first()
                        && ui
                            .button("")
                            .ghost()
                            .small()
                            .icon(IconName::FileText)
                            .icon_only()
                            .tooltip(format!("关联笔记：{first_note}（点击打开）"))
                            .clicked()
                    {
                        *on_action = Some(TaskRowAction::OpenLinkedNote(first_note.clone()));
                    }
                    if tk.schedule_pinned {
                        ui.icon(IconName::Lock)
                            .size(12)
                            .text_color(t.muted_foreground)
                            .tooltip("排班已锁定");
                    }
                    if let Some(ref rlabel) = tk.recurrence_label {
                        ui.badge(format!("↻ {rlabel}")).tone(Tone::Accent);
                    }
                    if tk.difficulty == "hard" {
                        ui.badge("艰").danger();
                    } else if tk.difficulty == "trivial" {
                        ui.badge("轻").tone(Tone::Neutral);
                    }
                    if tk.overdue {
                        ui.badge("逾期").danger();
                    } else if let Some(ref due) = tk.due_label {
                        ui.badge(due).tone(Tone::Neutral);
                    }
                    if let Some(ref sched) = tk.scheduled_label {
                        ui.badge(sched).tone(Tone::Accent);
                    }
                    if tk.spent_minutes > 0 {
                        ui.badge(format!("已记 {}", fmt_minutes(tk.spent_minutes)))
                            .tone(Tone::Success);
                    }
                    ui.text(fmt_minutes(tk.estimate_minutes))
                        .text_sm()
                        .muted()
                        .mono();
                    if !hide_proj_chip {
                        ui.badge(&tk.project_name).tone(Tone::Neutral);
                    }
                    if ui
                        .button("")
                        .ghost()
                        .small()
                        .icon(IconName::Calendar)
                        .icon_only()
                        .tooltip("排入今日时间轴")
                        .clicked()
                    {
                        *on_action = Some(TaskRowAction::ScheduleToday(tk.clone()));
                    }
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

        // 支持直接拖任务行到右侧时间轴排块
        let _ = ui.drag_source(&resp, || dragged_payload);
        if resp.clicked() && on_action.is_none() {
            *on_action = Some(TaskRowAction::SelectAndOpen(tk.id));
        }
        ui.context_menu(&resp).children(|ui| {
            *ctx_menu_active = true;
            if ui.menu_item("开始计时").clicked() {
                *on_action = Some(TaskRowAction::StartTimer(tk.clone()));
            }
            if ui.menu_item("排入今日时间轴").clicked() {
                *on_action = Some(TaskRowAction::ScheduleToday(tk.clone()));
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
            if ui.menu_item("查看任务详情").clicked() {
                *on_action = Some(TaskRowAction::SelectAndOpen(tk.id));
            }
            if ui.menu_item("复制任务标题").clicked() {
                *on_action = Some(TaskRowAction::CopyTitle(tk.title.clone()));
            }
            if ui.menu_item("在排班中查看").clicked() {
                *on_action = Some(TaskRowAction::OpenInSchedule);
            }
        });
    });
}

/// 供任务详情抽屉与上下文右栏共用的详情主体。
pub fn render_task_detail_body(app: &mut KejianApp, ui: &mut Ui<'_>) {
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
            "点击任意任务查看详情、依赖与关联笔记",
        );
        return;
    };

    let mut new_status = tk.status;
    let mut status_changed = false;
    let mut start_now = false;
    let mut schedule_now = false;
    let mut toggle_pin = false;
    let mut reschedule_now = false;
    let mut copy_title = false;
    let mut jump_dep_title: Option<String> = None;
    let mut open_note_title: Option<String> = None;
    let mut create_linked_note = false;
    let mut rec_sel = tk.recurrence_rule.clone().unwrap_or_default();
    let mut diff_sel = tk.difficulty.clone();
    let mut rec_changed = false;
    let mut diff_changed = false;
    let rec_opts: Vec<(String, String)> = kejian_core::recurrence::PRESET_RECURRENCE_OPTIONS
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let diff_opts: Vec<(String, String)> = kejian_core::gamification::TaskDifficulty::ALL
        .iter()
        .map(|d| (d.as_str().to_string(), d.label_zh().to_string()))
        .collect();

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.badge(&tk.project_name).primary();
                    ui.badge(format!("优先级 {}", tk.priority)).tone(if tk.priority >= 800 {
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
                    .button("排入今日时间轴")
                    .outline()
                    .small()
                    .icon(IconName::Calendar)
                    .clicked()
                {
                    schedule_now = true;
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
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.text("重复规则").text_sm().muted();
                    if ui.select(&mut rec_sel, &rec_opts).small().w(140).changed() {
                        rec_changed = true;
                    }
                });
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.text("任务难度").text_sm().muted();
                    if ui.select(&mut diff_sel, &diff_opts).small().w(90).changed() {
                        diff_changed = true;
                    }
                });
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
                        .tooltip("打开或创建与当前任务关联的笔记")
                        .clicked()
                    {
                        create_linked_note = true;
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
    if schedule_now {
        let now = chrono::Local::now();
        let rounded = (((now.hour() * 60 + now.minute()) + 14) / 15 * 15) as i32;
        let (target_date, start_min) = if rounded >= 23 * 60 {
            (now.date_naive() + chrono::Duration::days(1), 9 * 60)
        } else {
            (now.date_naive(), rounded)
        };
        let dragged = DraggedTask {
            task_id: tk.id,
            title: tk.title.clone(),
            estimate_minutes: tk.estimate_minutes,
            project_id: tk.project_id,
            project_name: tk.project_name.clone(),
        };
        app.schedule_task_on_timeline(dragged, target_date, start_min);
    }
    if toggle_pin {
        app.toggle_task_pin(tk.id);
    }
    if rec_changed || diff_changed {
        let rr = rec_changed.then(|| (!rec_sel.trim().is_empty()).then_some(rec_sel));
        let dd = diff_changed.then_some(diff_sel);
        app.update_task_meta(tk.id, rr, dd);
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
    if create_linked_note {
        app.open_or_create_task_note(tk.id, &tk.title, tk.project_id);
    } else if let Some(note_title) = open_note_title {
        app.open_note_by_title(&note_title);
    }
}

/// 兼容右栏入口。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    render_task_detail_body(app, ui);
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

/// 功课 / 雅赏阁 / 篆印徽章 国风主视图。
fn render_habits_and_rewards(app: &mut KejianApp, ui: &mut Ui<'_>, layout: AdaptiveLayout) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let danger = t.danger;
    let success = t.success;
    let is_narrow = layout.win_w < 920.0;
    let gam = app.snap.gamification.clone();
    let rank_col = Color::hex(gam.rank_color);
    let cinnabar = Color::hex(0xB91C1C);

    let mut add_habit = false;
    let mut add_reward = false;
    let mut checkin_op: Option<(Id, &'static str)> = None;
    let mut delete_habit_id: Option<Id> = None;
    let mut redeem_reward_id: Option<Id> = None;
    let mut delete_reward_id: Option<Id> = None;
    let mut toggle_forgiving: Option<bool> = None;
    let mut open_ai_planner = false;
    let mut ctx_menu_active = false;

    let kind_opts = vec![
        ("positive".to_string(), "修身·正向".to_string()),
        ("negative".to_string(), "戒律·避害".to_string()),
        ("both".to_string(), "双修·正负".to_string()),
    ];
    let cadence_opts = vec![
        ("daily".to_string(), "每日".to_string()),
        ("weekdays".to_string(), "工作日".to_string()),
        ("weekly:1,3,5".to_string(), "每周一三五".to_string()),
        ("free".to_string(), "随时".to_string()),
    ];
    let diff_opts: Vec<(String, String)> = kejian_core::gamification::TaskDifficulty::ALL
        .iter()
        .map(|d| (d.as_str().to_string(), d.label_zh().to_string()))
        .collect();

    ui.column().w_fill().gap(12).children(|ui| {
        // 顶栏切换
        ui.flow()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(8)
            .children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("功课与雅赏").text_size(19).font_bold();
                    ui.badge(format!("{}级 {}", gam.level, gam.rank_title))
                        .tone(Tone::Accent);
                });
                ui.row().gap(6).items_center().children(|ui| {
                    ui.segmented(&mut app.workbench_center_view)
                        .small()
                        .children(|g| {
                            g.item(
                                WorkbenchCenterView::Tasks,
                                if is_narrow { "任务" } else { "任务清单" },
                            );
                            g.item(
                                WorkbenchCenterView::HabitsRewards,
                                if is_narrow { "功课" } else { "功课与雅赏" },
                            );
                        });
                    if ui
                        .button("AI 自动规划")
                        .primary()
                        .small()
                        .icon(IconName::Sparkle)
                        .clicked()
                    {
                        open_ai_planner = true;
                    }
                });
            });

        // 1. 国风修为状态卡
        let xp_pct = if gam.xp_next > 0 {
            (gam.xp as f64 / gam.xp_next as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let hp_pct = if gam.max_hp > 0 {
            (gam.hp as f64 / gam.max_hp as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut forgiving = gam.forgiving_mode;
        ui.container(
            Style::column()
                .w_fill()
                .p(14)
                .gap(8)
                .bg(rank_col.alpha(0.06))
                .border(1, rank_col.alpha(0.30))
                .rounded(t.radius_lg),
        )
        .children(|ui| {
            ui.flow()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text(format!("{}阶 · {}", gam.rank_title, gam.rank_motto))
                            .text_size(14)
                            .font_semibold()
                            .text_color(rank_col);
                    });
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.badge(format!("青蚨 {} 枚", gam.coins)).tone(Tone::Warning);
                        ui.badge(format!("护连 {} 次", gam.streak_freeze_count))
                            .tone(Tone::Neutral);
                        if ui.switch(&mut forgiving, "休沐模式").changed() {
                            toggle_forgiving = Some(forgiving);
                        }
                    });
                });
            ui.flow().w_fill().gap(14).items_center().children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("修为").text_sm().muted();
                    ui.container(Style::row().w(128).h(7).rounded(99).bg(t.muted))
                        .children(|ui| {
                            ui.container(
                                Style::row()
                                    .w((128.0 * xp_pct as f32).round().max(3.0))
                                    .h(7)
                                    .rounded(99)
                                    .bg(rank_col),
                            )
                            .children(|_| {});
                        });
                    ui.text(format!("{}/{}", gam.xp, gam.xp_next))
                        .text_sm()
                        .mono();
                });
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("心力").text_sm().muted();
                    ui.container(Style::row().w(128).h(7).rounded(99).bg(t.muted))
                        .children(|ui| {
                            ui.container(
                                Style::row()
                                    .w((128.0 * hp_pct as f32).round().max(3.0))
                                    .h(7)
                                    .rounded(99)
                                    .bg(if hp_pct < 0.35 { danger } else { success }),
                            )
                            .children(|_| {});
                        });
                    ui.text(format!("{}/{}", gam.hp, gam.max_hp))
                        .text_sm()
                        .mono();
                });
                ui.text(format!(
                    "累计专注 {} 分钟（每 25 分钟奖修为）",
                    gam.total_focus_xp_minutes
                ))
                    .text_sm()
                    .muted()
                    .mono();
            });
        });

        // 2. 今日功课（Habitica 式正/负习惯 + 7日点阵 + 连击）
        ui.container(inner_card_style(&t).p(12).gap(10)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("日课功课（{}）", app.snap.habits.len()))
                        .text_size(15)
                        .font_semibold();
                    ui.text("7日点阵：绿=达成 · 红=失守 · 灰=跳过")
                        .text_sm()
                        .muted();
                });

            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                let resp = ui
                    .text_input(&mut app.habit_title_draft)
                    .placeholder("添加一项日课功课（如「晨读 20 分钟」）…")
                    .small()
                    .w(if is_narrow { 200 } else { 250 })
                    .response();
                if resp.submitted() {
                    add_habit = true;
                }
                ui.select(&mut app.habit_kind_draft, &kind_opts)
                    .small()
                    .w(108);
                ui.select(&mut app.habit_cadence_draft, &cadence_opts)
                    .small()
                    .w(108);
                ui.select(&mut app.habit_diff_draft, &diff_opts)
                    .small()
                    .w(68);
                if ui.button("新增功课").primary().small().icon(IconName::Plus).clicked() {
                    add_habit = true;
                }
            });

            divider_h(ui, border);

            if app.snap.habits.is_empty() {
                empty_state(
                    ui,
                    IconName::Flame,
                    "尚无功课记录",
                    "可手动新增，或点击右上角「AI 自动规划」一键生成目标与习惯",
                );
            } else {
                for h in &app.snap.habits {
                    let hid = h.id;
                    let show_pos = h.kind == "positive" || h.kind == "both";
                    let show_neg = h.kind == "negative" || h.kind == "both";
                    let diff_lbl = kejian_core::gamification::TaskDifficulty::parse(&h.difficulty)
                        .map(|d| d.label_zh())
                        .unwrap_or("常");
                    ui.key(hid, |ui| {
                        let ((), resp) = ui
                            .container(
                                Style::row()
                                    .w_fill()
                                    .px(8)
                                    .py(7)
                                    .gap(8)
                                    .items_center()
                                    .bg(t.surface)
                                    .border(1, border)
                                    .rounded(t.radius_sm),
                            )
                            .children_with_response(|ui| {
                                if show_pos {
                                    if ui
                                        .button("+")
                                        .primary()
                                        .small()
                                        .tooltip("功课达成（加修为与青蚨）")
                                        .clicked()
                                    {
                                        checkin_op = Some((hid, "pos"));
                                    }
                                }
                                if show_neg {
                                    if ui
                                        .button("−")
                                        .outline()
                                        .small()
                                        .tooltip("记录失守（休沐模式下不扣心力）")
                                        .clicked()
                                    {
                                        checkin_op = Some((hid, "neg"));
                                    }
                                }
                                ui.column().w(Sizing::FILL).gap(2).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(&h.title).text_sm().font_semibold().truncate();
                                        ui.badge(&h.cadence_label).tone(Tone::Neutral);
                                        ui.badge(diff_lbl).tone(Tone::Neutral);
                                        if h.streak > 0 {
                                            ui.badge(format!("🔥 {}日", h.streak))
                                                .tone(Tone::Warning);
                                        }
                                    });
                                    ui.row().gap(4).items_center().children(|ui| {
                                        for (di, &dot) in h.week_dots.iter().enumerate() {
                                            let dcol = match dot {
                                                1 => success,
                                                2 => danger,
                                                3 => t.muted_foreground,
                                                _ => t.border_strong,
                                            };
                                            ui.key(format!("dot-{di}"), |ui| {
                                                ui.container(
                                                    Style::row()
                                                        .w(9)
                                                        .h(9)
                                                        .rounded(3)
                                                        .bg(dcol),
                                                )
                                                .children(|_| {});
                                            });
                                        }
                                        ui.text(format!("+{} / −{}", h.positive_count, h.negative_count))
                                            .text_sm()
                                            .muted()
                                            .mono();
                                    });
                                });
                                if h.done_today {
                                    ui.badge("今日已修").tone(Tone::Success);
                                }
                            });
                        ui.context_menu(&resp).children(|ui| {
                            ctx_menu_active = true;
                            if show_pos && ui.menu_item("标记今日达成 (+)").clicked() {
                                checkin_op = Some((hid, "pos"));
                            }
                            if show_neg && ui.menu_item("记录一次失守 (−)").clicked() {
                                checkin_op = Some((hid, "neg"));
                            }
                            if ui.menu_item("今日跳过（保连击）").clicked() {
                                checkin_op = Some((hid, "skip"));
                            }
                            ui.menu_separator();
                            if ui.menu_item("删除功课").clicked() {
                                delete_habit_id = Some(hid);
                            }
                        });
                    });
                }
            }
        });

        // 3. 雅赏阁（自定义奖励兑换）
        ui.container(inner_card_style(&t).p(12).gap(10)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("雅赏阁（可用 {} 青蚨）", gam.coins))
                        .text_size(15)
                        .font_semibold();
                    ui.text("用修为积累的青蚨兑换自赏").text_sm().muted();
                });
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                let resp = ui
                    .text_input(&mut app.reward_title_draft)
                    .placeholder("自赏名称（如「茗茶小憩」）")
                    .small()
                    .w(190)
                    .response();
                if resp.submitted() {
                    add_reward = true;
                }
                if ui
                    .text_input(&mut app.reward_desc_draft)
                    .placeholder("简短描述（可选）")
                    .small()
                    .w(190)
                    .submitted()
                {
                    add_reward = true;
                }
                if ui
                    .text_input(&mut app.reward_cost_draft)
                    .placeholder("青蚨")
                    .small()
                    .w(68)
                    .mono()
                    .submitted()
                {
                    add_reward = true;
                }
                if ui.button("上架雅赏").outline().small().icon(IconName::Plus).clicked() {
                    add_reward = true;
                }
            });

            let approx_center_w = layout.win_w
                - if layout.show_left_inline {
                    layout.left_w
                } else {
                    0.0
                }
                - if layout.show_right_inline {
                    layout.right_w
                } else {
                    0.0
                };
            let reward_cols: u32 = if approx_center_w >= 680.0 {
                3
            } else if approx_center_w >= 440.0 {
                2
            } else {
                1
            };
            ui.grid_cols(reward_cols).w_fill().gap(8).children(|ui| {
                for rw in &app.snap.rewards {
                    let rid = rw.id;
                    let can_afford = gam.coins >= rw.cost_coins;
                    ui.key(rid, |ui| {
                        let ((), rresp) = ui
                            .container(
                                Style::column()
                                    .w_fill()
                                    .p(10)
                                    .gap(5)
                                    .bg(t.surface)
                                    .border(1, border)
                                    .rounded(t.radius),
                            )
                            .children_with_response(|ui| {
                                ui.text(&rw.title).text_sm().font_semibold().truncate();
                                if !rw.description.is_empty() {
                                    ui.text(&rw.description).text_sm().muted().truncate();
                                }
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        let btn = ui.button(format!("兑换 ({})", rw.cost_coins));
                                        let clicked = if can_afford {
                                            btn.primary().small().clicked()
                                        } else {
                                            btn.outline().small().clicked()
                                        };
                                        if clicked {
                                            redeem_reward_id = Some(rid);
                                        }
                                        if rw.redeemed_count > 0 {
                                            ui.text(format!("已兑 {} 次", rw.redeemed_count))
                                                .text_sm()
                                                .muted()
                                                .mono();
                                        }
                                    });
                            });
                        ui.context_menu(&rresp).children(|ui| {
                            ctx_menu_active = true;
                            if ui.menu_item("兑换此雅赏").clicked() {
                                redeem_reward_id = Some(rid);
                            }
                            if ui.menu_item("下架雅赏").clicked() {
                                delete_reward_id = Some(rid);
                            }
                        });
                    });
                }
            });
        });

        // 4. 篆印徽章墙（朱砂双框方印）
        ui.container(inner_card_style(&t).p(12).gap(8)).children(|ui| {
            let unlocked_cnt = gam.seals.iter().filter(|s| s.unlocked).count();
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("篆印徽章（{unlocked_cnt}/{} 已镌刻）", gam.seals.len()))
                        .text_size(15)
                        .font_semibold();
                    ui.text("达成连击、专注与雅赏成就自动落印").text_sm().muted();
                });
            let approx_center_w = layout.win_w
                - if layout.show_left_inline {
                    layout.left_w
                } else {
                    0.0
                }
                - if layout.show_right_inline {
                    layout.right_w
                } else {
                    0.0
                };
            let seal_cols: u32 = if approx_center_w >= 640.0 {
                3
            } else if approx_center_w >= 400.0 {
                2
            } else {
                1
            };
            ui.grid_cols(seal_cols).w_fill().gap(10).children(|ui| {
                for seal in &gam.seals {
                    let frame_col = if seal.unlocked {
                        cinnabar
                    } else {
                        t.border_strong
                    };
                    let fill_col = if seal.unlocked {
                        cinnabar.alpha(0.08)
                    } else {
                        t.muted.alpha(0.5)
                    };
                    let text_col = if seal.unlocked {
                        cinnabar
                    } else {
                        t.muted_foreground
                    };
                    ui.key(seal.code.as_str(), |ui| {
                        ui.container(
                            Style::row()
                                .w_fill()
                                .p(8)
                                .gap(10)
                                .items_center()
                                .bg(t.surface)
                                .border(
                                    1,
                                    if seal.unlocked {
                                        frame_col.alpha(0.35)
                                    } else {
                                        border
                                    },
                                )
                                .rounded(t.radius_sm),
                        )
                        .children(|ui| {
                            ui.container(
                                Style::column()
                                    .w(44)
                                    .h(44)
                                    .p(3)
                                    .items_center()
                                    .justify_center()
                                    .bg(fill_col)
                                    .border(2, frame_col)
                                    .rounded(6),
                            )
                            .children(|ui| {
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .h_fill()
                                        .items_center()
                                        .justify_center()
                                        .border(1, frame_col.alpha(0.45))
                                        .rounded(3),
                                )
                                .children(|ui| {
                                    ui.text(&seal.glyph)
                                        .text_sm()
                                        .font_bold()
                                        .text_color(text_col);
                                });
                            });
                            ui.column().w(Sizing::FILL).gap(2).children(|ui| {
                                ui.text(&seal.name).text_sm().font_semibold().truncate();
                                ui.text(&seal.condition).text_sm().muted().truncate();
                            });
                        });
                    });
                }
            });
        });
    });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if open_ai_planner {
        app.show_ai_goal_planner_modal = true;
    }
    if let Some(fg) = toggle_forgiving {
        app.update_gamification_settings(None, Some(fg));
    }
    if add_habit {
        let title = std::mem::take(&mut app.habit_title_draft);
        let kind = app.habit_kind_draft.clone();
        let cadence = app.habit_cadence_draft.clone();
        let diff = app.habit_diff_draft.clone();
        app.create_habit(&title, &kind, &cadence, &diff);
    }
    if let Some((hid, dir)) = checkin_op {
        app.checkin_habit(hid, dir);
    }
    if let Some(hid) = delete_habit_id {
        app.delete_habit(hid);
    }
    if add_reward {
        let title = std::mem::take(&mut app.reward_title_draft);
        let desc = std::mem::take(&mut app.reward_desc_draft);
        let cost: i32 = app.reward_cost_draft.trim().parse().unwrap_or(25);
        app.create_reward(&title, &desc, cost);
    }
    if let Some(rid) = redeem_reward_id {
        app.redeem_reward(rid);
    }
    if let Some(rid) = delete_reward_id {
        app.delete_reward(rid);
    }
    let _ = accent;
}
