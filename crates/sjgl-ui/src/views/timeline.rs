//! 视图 1：时间轴（主区 = 日/周多泳道时间轴画布 + 图例 + 并行计时卡；右栏 = 今日面板）。

use chrono::Timelike;
use cpui::{Color, Font, IconName, Rect, Sizing, Style, Tone, Ui};

use crate::app::SjglApp;
use crate::state::{format_week_headers, format_zh_date_badge, BlockKind, Tab, TimelineRange};
use crate::theme::{card_style, divider_h, empty_state, fmt_hms, fmt_minutes, inner_card_style, stat_card};

pub fn render_main(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let muted_fg = t.muted_foreground;
    let fg = t.foreground;
    let danger = t.danger;
    let success = t.success;
    let warning = t.warning;

    let local_now = chrono::Local::now();
    let today = local_now.date_naive();
    let date_badge = format_zh_date_badge(today);
    let week_headers = format_week_headers(today);
    let now_min_actual = (local_now.hour() * 60 + local_now.minute()) as i32;
    let now_hhmm = local_now.format("%H:%M").to_string();
    let mut start_quick_timer = false;

    ui.column().w_fill().gap(12).children(|ui| {
        // 顶工具条：日/周切换 + 实时日期 + 命名快速开表
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(10)
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.text("时间轴").text_size(18).font_bold();
                        ui.badge(&date_badge).primary();
                        ui.segmented(&mut app.timeline_range)
                            .small()
                            .children(|g| {
                                g.item(TimelineRange::Day, "日视图");
                                g.item(TimelineRange::Week, "周视图");
                            });
                    });
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.badge("多泳道并行已启用").success();
                        if ui
                            .text_input(&mut app.timeline_timer_draft)
                            .placeholder("输入计时内容…")
                            .small()
                            .w(210)
                            .submitted()
                        {
                            start_quick_timer = true;
                        }
                        if ui
                            .button("新建计时")
                            .primary()
                            .small()
                            .icon(IconName::Play)
                            .clicked()
                        {
                            start_quick_timer = true;
                        }
                    });
                });
        });

        // 双口径 + 并行状态 KPI 条
        let cum_str = fmt_hms(app.snap.today_cumulative_secs);
        let wall_str = fmt_hms(app.snap.today_wall_clock_secs);
        let overlap_secs = (app.snap.today_cumulative_secs - app.snap.today_wall_clock_secs).max(0);
        let running_n = app.snap.running_timers.len();
        ui.row().w_fill().gap(10).children(|ui| {
            stat_card(ui, IconName::Clock, "任务累计时长", &cum_str, "并行计时各算各的", Tone::Accent);
            stat_card(ui, IconName::Timer, "去重墙钟时长", &wall_str, "重叠区间合并去重", Tone::Success);
            stat_card(
                ui,
                IconName::Layers,
                "并行重叠差额",
                &fmt_hms(overlap_secs),
                &format!("{running_n} 个计时器正在运行"),
                if overlap_secs > 0 { Tone::Warning } else { Tone::Neutral },
            );
        });

        // 时间轴主画布（实际实心 / 计划半透明 / 固定灰底 / 多 lane / 动态 now 线）
        let blocks = app.snap.timeline_blocks.clone();
        let is_week = app.timeline_range == TimelineRange::Week;
        let now_legend = format!("Now 指示线 ({now_hhmm})");
        let now_hhmm_canvas = now_hhmm.clone();
        let mut min_hr = 8i32;
        let mut max_hr = 19i32;
        for blk in &blocks {
            if !is_week && blk.day_idx != 0 {
                continue;
            }
            min_hr = min_hr.min((blk.start_min / 60).clamp(0, 23));
            max_hr = max_hr.max(((blk.end_min + 59) / 60).clamp(1, 24));
        }
        min_hr = min_hr.min((now_min_actual / 60).clamp(0, 23));
        max_hr = max_hr.max(((now_min_actual + 59) / 60).clamp(1, 24)).max(min_hr + 1);

        ui.container(card_style(&t).p(14).gap(10)).children(|ui| {
            ui.flow().w_fill().gap(12).items_center().children(|ui| {
                legend_dot(ui, accent, "实际工时（实心）");
                legend_dot(ui, warning.alpha(0.45), "计划块（半透明）");
                legend_dot(ui, Color::hex(0x64748B).alpha(0.32), "固定日程（灰底）");
                legend_dot(ui, danger, &now_legend);
            });
            divider_h(ui, border);

            let canvas_h = 408.0;
            ui.canvas(Sizing::FILL, Sizing::Fixed(canvas_h))
                .paint(move |p| {
                    let (w, h) = p.size();
                    if w < 10.0 || h < 10.0 {
                        return;
                    }
                    let pt = *p.theme();
                    let start_hour = min_hr;
                    let end_hour = max_hr;
                    let hours = (end_hour - start_hour) as f32;
                    let left_gutter = 54.0;
                    let top_pad = if is_week { 26.0 } else { 10.0 };
                    let plot_w = (w - left_gutter - 12.0).max(60.0);
                    let plot_h = (h - top_pad - 10.0).max(60.0);
                    let day_cols = if is_week { 5 } else { 1 };
                    let col_w = plot_w / day_cols as f32;

                    p.rect(Rect::new(0.0, 0.0, w, h), pt.surface);

                    // 周视图星期表头（动态取本周一至周五）
                    if is_week {
                        for (i, d) in week_headers.iter().enumerate() {
                            let x = left_gutter + i as f32 * col_w;
                            p.text(Font::ui(11.0).bold(), (x + 8.0, 4.0), d.as_str(), muted_fg);
                            p.line((x, 0.0), (x, h), 1.0, pt.border);
                        }
                    }

                    // 小时网格线
                    for hr in start_hour..=end_hour {
                        let y = top_pad + ((hr - start_hour) as f32 / hours) * plot_h;
                        p.line((left_gutter, y), (w - 8.0, y), 1.0, pt.border.alpha(0.65));
                        p.text(
                            Font::mono(10.5),
                            (6.0, (y - 6.0).max(0.0)),
                            format!("{hr:02}:00"),
                            muted_fg,
                        );
                    }

                    // 绘制时间块（交叉自动分 lane）
                    for blk in &blocks {
                        if !is_week && blk.day_idx != 0 {
                            continue;
                        }
                        let col = blk.day_idx.min(day_cols - 1);
                        let lane_cnt = blk.lane_count.max(1) as f32;
                        let lane_w = (col_w - 8.0) / lane_cnt;
                        let x = left_gutter + col as f32 * col_w + 4.0 + blk.lane as f32 * lane_w;
                        let bw = (lane_w - 4.0).max(24.0);

                        let s_h = (blk.start_min as f32 / 60.0 - start_hour as f32).clamp(0.0, hours);
                        let e_h = (blk.end_min as f32 / 60.0 - start_hour as f32).clamp(s_h + 0.25, hours);
                        let y = top_pad + (s_h / hours) * plot_h;
                        let bh = ((e_h - s_h) / hours) * plot_h;
                        let rect = Rect::new(x, y, bw, bh.max(20.0));
                        let base = Color::hex(blk.color);

                        match blk.kind {
                            BlockKind::Actual => {
                                p.rounded(rect, 7.0, base);
                                if blk.running {
                                    p.rounded(
                                        Rect::new(x + 2.0, y + 2.0, 5.0, (bh - 4.0).max(12.0)),
                                        2.5,
                                        Color::hex(0xFFFFFF).alpha(0.85),
                                    );
                                }
                                p.text(
                                    Font::ui(11.5).bold(),
                                    (x + 11.0, y + 5.0),
                                    &blk.title,
                                    Color::hex(0xFFFFFF),
                                );
                                if bh > 36.0 {
                                    p.text(
                                        Font::mono(10.0),
                                        (x + 11.0, y + 21.0),
                                        format!(
                                            "{:02}:{:02}–{:02}:{:02}{}",
                                            blk.start_min / 60,
                                            blk.start_min % 60,
                                            blk.end_min / 60,
                                            blk.end_min % 60,
                                            if blk.running { " · 运行中" } else { "" }
                                        ),
                                        Color::hex(0xFFFFFF).alpha(0.85),
                                    );
                                }
                            }
                            BlockKind::Planned => {
                                p.rounded(rect, 7.0, base.alpha(0.18));
                                p.rounded(
                                    Rect::new(x, y, 4.0, bh.max(20.0)),
                                    2.0,
                                    base.alpha(0.9),
                                );
                                p.text(
                                    Font::ui(11.5).bold(),
                                    (x + 10.0, y + 5.0),
                                    format!("[计划] {}", blk.title),
                                    fg,
                                );
                                if bh > 34.0 {
                                    p.text(
                                        Font::mono(10.0),
                                        (x + 10.0, y + 20.0),
                                        if blk.pinned { "已锁定 · 重算保护" } else { "建议槽位" },
                                        muted_fg,
                                    );
                                }
                            }
                            BlockKind::Fixed => {
                                p.rounded(rect, 7.0, Color::hex(0x64748B).alpha(0.22));
                                p.text(
                                    Font::ui(11.0).bold(),
                                    (x + 9.0, y + 5.0),
                                    &blk.title,
                                    fg,
                                );
                            }
                        }
                    }

                    // Now 指示线（实时本地时间）
                    let now_min = now_min_actual as f32;
                    let now_y = top_pad
                        + ((now_min / 60.0 - start_hour as f32).clamp(0.0, hours) / hours) * plot_h;
                    p.line((left_gutter - 4.0, now_y), (w - 6.0, now_y), 2.0, danger);
                    p.circle((left_gutter - 2.0, now_y), 4.0, 2.0, danger);
                    p.rounded(
                        Rect::new(w - 50.0, now_y - 9.0, 42.0, 17.0),
                        4.0,
                        danger,
                    );
                    p.text(
                        Font::mono(10.0).bold(),
                        (w - 45.0, now_y - 7.0),
                        &now_hhmm_canvas,
                        Color::hex(0xFFFFFF),
                    );

                    // 底部提示
                    let _ = success;
                });
        });
    });

    if start_quick_timer {
        let draft = std::mem::take(&mut app.timeline_timer_draft);
        let title = if draft.trim().is_empty() {
            "专注开发"
        } else {
            draft.trim()
        };
        app.start_quick_timer(title);
    }
}

/// 右栏：今日面板（运行中计时、Σ预估 vs 容量超载提示、逾期三键处理、今日任务）。
pub fn render_right(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let danger = t.danger;
    let warning = t.warning;

    let mut stop_id = None;
    let mut stop_all = false;
    let mut copy_text: Option<String> = None;
    let mut jump_schedule_preview = false;
    let mut task_action: Option<(sjgl_core::Id, &'static str)> = None;
    let mut ctx_menu_active = false;

    ui.column().w_fill().gap(12).children(|ui| {
        // 1. 容量进度与超载警告
        let est = app.snap.today_estimate_mins;
        let cap = app.snap.daily_capacity_mins.max(1);
        let ratio = (est as f64 / cap as f64).min(1.0);
        let overloaded = est > cap;
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("今日容量预算").text_sm().font_semibold();
                    ui.badge(format!("{} / {}", fmt_minutes(est), fmt_minutes(cap)))
                        .tone(if overloaded { Tone::Danger } else { Tone::Success });
                });
            ui.progress(ratio);
            if overloaded {
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Warning).size(14).text_color(danger);
                        ui.text(format!("已超载 {}，建议延后或重新排班", fmt_minutes(est - cap)))
                            .text_sm()
                            .text_color(danger);
                    });
                    if ui
                        .button("去重新排班")
                        .outline()
                        .small()
                        .clicked()
                    {
                        jump_schedule_preview = true;
                    }
                });
            } else {
                ui.text(format!("剩余可用 {}", fmt_minutes(cap - est)))
                    .text_sm()
                    .muted();
            }
        });

        // 2. 并行运行中计时器
        ui.column().w_fill().gap(6).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("运行中计时器 ({})", app.snap.running_timers.len()))
                        .text_sm()
                        .font_semibold();
                    if !app.snap.running_timers.is_empty()
                        && ui.button("全部停止").danger().small().clicked()
                    {
                        stop_all = true;
                    }
                });
            if app.snap.running_timers.is_empty() {
                empty_state(ui, IconName::Clock, "暂无运行中计时", "从任务或笔记点击 ▶ 立即开表");
            } else {
                for timer in &app.snap.running_timers {
                    let color = Color::hex(timer.color);
                    let timer_title = timer.title.clone();
                    ui.key(timer.id, |ui| {
                        let ((), resp) = ui
                            .container(
                                Style::row()
                                    .w_fill()
                                    .p(9)
                                    .gap(8)
                                    .items_center()
                                    .justify_between()
                                    .bg(t.surface)
                                    .border(1, border)
                                    .rounded(t.radius),
                            )
                            .children_with_response(|ui| {
                                ui.container(Style::row().w(4).h(28).rounded(2).bg(color))
                                    .children(|_| {});
                                ui.column().w(Sizing::FILL).gap(1).children(|ui| {
                                    ui.text(&timer.title).text_sm().font_semibold().truncate();
                                    ui.text(format!("{} · {}", timer.project, fmt_hms(timer.elapsed_secs)))
                                        .text_sm()
                                        .muted()
                                        .mono()
                                        .truncate();
                                });
                                if ui
                                    .button("")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Stop)
                                    .icon_only()
                                    .tooltip("停止该计时器")
                                    .clicked()
                                {
                                    stop_id = Some(timer.id);
                                }
                            });
                        ui.context_menu(&resp).children(|ui| {
                            ctx_menu_active = true;
                            if ui.menu_item("停止该计时器").clicked() {
                                stop_id = Some(timer.id);
                            }
                            if ui.menu_item("复制标题").clicked() {
                                copy_text = Some(timer_title.clone());
                            }
                            ui.menu_separator();
                            if ui.menu_item("停止全部计时器").danger().clicked() {
                                stop_all = true;
                            }
                        });
                    });
                }
            }
        });

        divider_h(ui, border);

        // 3. 逾期任务三键处置（改期 / 完成 / 放弃）
        let overdue: Vec<_> = app
            .snap
            .tasks
            .iter()
            .filter(|tk| tk.overdue && tk.status != sjgl_core::TaskStatus::Done && tk.status != sjgl_core::TaskStatus::Dropped)
            .cloned()
            .collect();
        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Alert).size(14).text_color(warning);
                ui.text(format!("逾期需处理 ({})", overdue.len()))
                    .text_sm()
                    .font_semibold();
            });
            for tk in &overdue {
                ui.key(tk.id, |ui| {
                    let ((), resp) = ui
                        .container(inner_card_style(&t).p(9).gap(6))
                        .children_with_response(|ui| {
                            ui.text(&tk.title).text_sm().font_semibold().truncate();
                            ui.row().w_fill().gap(4).items_center().children(|ui| {
                                if ui.button("改期").outline().small().clicked() {
                                    task_action = Some((tk.id, "reschedule"));
                                }
                                if ui.button("完成").primary().small().clicked() {
                                    task_action = Some((tk.id, "done"));
                                }
                                if ui.button("放弃").ghost().small().clicked() {
                                    task_action = Some((tk.id, "drop"));
                                }
                            });
                        });
                    ui.context_menu(&resp).children(|ui| {
                        ctx_menu_active = true;
                        if ui.menu_item("开始计时").clicked() {
                            task_action = Some((tk.id, "start"));
                        }
                        if ui.menu_item("查看任务详情").clicked() {
                            task_action = Some((tk.id, "jump"));
                        }
                        if ui.menu_item("改期到明天").clicked() {
                            task_action = Some((tk.id, "reschedule"));
                        }
                        if ui.menu_item("标记完成").clicked() {
                            task_action = Some((tk.id, "done"));
                        }
                        ui.menu_separator();
                        if ui.menu_item("放弃任务").danger().clicked() {
                            task_action = Some((tk.id, "drop"));
                        }
                    });
                });
            }
        });

        divider_h(ui, border);

        // 4. 今日任务并集
        let today_tasks: Vec<_> = app
            .snap
            .tasks
            .iter()
            .filter(|tk| tk.today && !tk.overdue && tk.status != sjgl_core::TaskStatus::Done)
            .cloned()
            .collect();
        ui.column().w_fill().gap(6).children(|ui| {
            ui.text(format!("今日聚焦 ({})", today_tasks.len()))
                .text_sm()
                .font_semibold();
            for tk in &today_tasks {
                ui.key(tk.id, |ui| {
                    let ((), resp) = ui
                        .container(
                            Style::row()
                                .w_fill()
                                .p(8)
                                .gap(6)
                                .items_center()
                                .justify_between()
                                .bg(t.surface)
                                .border(1, border)
                                .rounded(t.radius_sm),
                        )
                        .children_with_response(|ui| {
                            ui.column().w(Sizing::FILL).gap(1).children(|ui| {
                                let ((), t_resp) = ui
                                    .container(Style::row().w_fill())
                                    .children_with_response(|ui| {
                                        ui.text(&tk.title).text_sm().truncate();
                                    });
                                if t_resp.clicked() {
                                    task_action = Some((tk.id, "jump"));
                                }
                                ui.text(format!("{} · {}", tk.project_name, fmt_minutes(tk.estimate_minutes)))
                                    .text_sm()
                                    .muted()
                                    .truncate();
                            });
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::Play)
                                .icon_only()
                                .tooltip("立即开表")
                                .clicked()
                            {
                                task_action = Some((tk.id, "start"));
                            }
                        });
                    ui.context_menu(&resp).children(|ui| {
                        ctx_menu_active = true;
                        if ui.menu_item("立即开表").clicked() {
                            task_action = Some((tk.id, "start"));
                        }
                        if ui.menu_item("查看任务详情").clicked() {
                            task_action = Some((tk.id, "jump"));
                        }
                        if ui.menu_item("标记完成").clicked() {
                            task_action = Some((tk.id, "done"));
                        }
                        if ui.menu_item("改期到明天").clicked() {
                            task_action = Some((tk.id, "reschedule"));
                        }
                        if ui
                            .menu_item(if tk.schedule_pinned {
                                "取消锁定排班"
                            } else {
                                "锁定排班"
                            })
                            .clicked()
                        {
                            task_action = Some((tk.id, "pin"));
                        }
                    });
                });
            }
        });
    });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if jump_schedule_preview {
        app.active_tab = Tab::Schedule;
        app.preview_schedule();
    }
    if let Some(txt) = copy_text {
        app.copy_to_clipboard(&txt, "已复制计时器标题");
    }
    if stop_all {
        app.stop_all_timers();
    } else if let Some(id) = stop_id {
        app.stop_timer(id);
    }
    if let Some((tid, act)) = task_action {
        match act {
            "done" => app.set_task_status(tid, sjgl_core::TaskStatus::Done),
            "drop" => app.set_task_status(tid, sjgl_core::TaskStatus::Dropped),
            "reschedule" => app.reschedule_task_tomorrow(tid),
            "pin" => app.toggle_task_pin(tid),
            "jump" => app.jump_to_task(tid),
            "start" => {
                if let Some(t) = app.snap.tasks.iter().find(|x| x.id == tid).cloned() {
                    app.start_task_timer(&t);
                }
            }
            _ => {}
        }
    }
}

fn legend_dot(ui: &mut Ui<'_>, color: Color, label: &str) {
    ui.row().gap(5).items_center().children(|ui| {
        ui.container(Style::row().w(10).h(10).rounded(3).bg(color))
            .children(|_| {});
        ui.text(label).text_sm().muted();
    });
}
