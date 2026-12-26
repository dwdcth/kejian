//! 视图 1：时间轴（主区 = 日/周多泳道时间轴画布 + 图例 + 并行计时卡；右栏 = 今日面板）。

use cpui::{Color, Font, IconName, Rect, Sizing, Style, Tone, Ui};

use crate::app::SjglApp;
use crate::state::{BlockKind, TimelineRange};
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

    ui.column().w_fill().gap(12).children(|ui| {
        // 顶工具条：日/周切换 + 日期 + 快速开表
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(10)
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.text("时间轴").text_size(18).font_bold();
                        ui.badge("2026-12-26 周六").primary();
                        ui.segmented(&mut app.timeline_range)
                            .small()
                            .children(|g| {
                                g.item(TimelineRange::Day, "日视图");
                                g.item(TimelineRange::Week, "周视图");
                            });
                    });
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.badge("多泳道并行已启用").success();
                        if ui.button("新建计时").primary().small().icon(IconName::Play).clicked() {
                            app.start_quick_timer("专注开发 · sjgl 工作台");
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

        // 时间轴主画布（实际实心 / 计划半透明 / 固定灰底 / 多 lane / now 线）
        let blocks = app.snap.timeline_blocks.clone();
        let is_week = app.timeline_range == TimelineRange::Week;
        ui.container(card_style(&t).p(14).gap(10)).children(|ui| {
            ui.flow().w_fill().gap(12).items_center().children(|ui| {
                legend_dot(ui, accent, "实际工时（实心）");
                legend_dot(ui, warning.alpha(0.45), "计划块（半透明）");
                legend_dot(ui, Color::hex(0x64748B).alpha(0.32), "固定日程（灰底）");
                legend_dot(ui, danger, "Now 指示线 (15:10)");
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
                    let start_hour = 8;
                    let end_hour = 19;
                    let hours = (end_hour - start_hour) as f32;
                    let left_gutter = 54.0;
                    let top_pad = if is_week { 26.0 } else { 10.0 };
                    let plot_w = (w - left_gutter - 12.0).max(60.0);
                    let plot_h = (h - top_pad - 10.0).max(60.0);
                    let day_cols = if is_week { 5 } else { 1 };
                    let col_w = plot_w / day_cols as f32;

                    p.rect(Rect::new(0.0, 0.0, w, h), pt.surface);

                    // 周视图星期表头
                    if is_week {
                        let days = ["周一 12/22", "周二 12/23", "周三 12/24", "周四 12/25", "周五 12/26"];
                        for (i, d) in days.iter().enumerate() {
                            let x = left_gutter + i as f32 * col_w;
                            p.text(Font::ui(11.0).bold(), (x + 8.0, 4.0), *d, muted_fg);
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

                    // Now 指示线（15:10）
                    let now_min = 15.0 * 60.0 + 10.0;
                    let now_y = top_pad + ((now_min / 60.0 - start_hour as f32) / hours) * plot_h;
                    p.line((left_gutter - 4.0, now_y), (w - 6.0, now_y), 2.0, danger);
                    p.circle((left_gutter - 2.0, now_y), 4.0, 2.0, danger);
                    p.rounded(
                        Rect::new(w - 50.0, now_y - 9.0, 42.0, 17.0),
                        4.0,
                        danger,
                    );
                    p.text(Font::mono(10.0).bold(), (w - 45.0, now_y - 7.0), "15:10", Color::hex(0xFFFFFF));

                    // 底部提示
                    let _ = success;
                });
        });
    });
}

/// 右栏：今日面板（运行中计时、Σ预估 vs 容量超载提示、逾期三键处理、今日任务）。
pub fn render_right(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let danger = t.danger;
    let warning = t.warning;

    let mut stop_id = None;
    let mut stop_all = false;
    let mut task_action: Option<(sjgl_core::Id, &'static str)> = None;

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
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Warning).size(14).text_color(danger);
                    ui.text(format!("已超载 {}，建议延后或重新排班", fmt_minutes(est - cap)))
                        .text_sm()
                        .text_color(danger);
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
                    ui.key(timer.id, |ui| {
                        ui.container(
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
                        .children(|ui| {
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
                    ui.container(inner_card_style(&t).p(9).gap(6)).children(|ui| {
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
                    ui.container(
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
                    .children(|ui| {
                        ui.column().w(Sizing::FILL).gap(1).children(|ui| {
                            ui.text(&tk.title).text_sm().truncate();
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
                });
            }
        });
    });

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
