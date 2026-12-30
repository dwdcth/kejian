//! 视图 3：项目排班（左区 = 甘特图画布 + DAG 摘要 + 预览变更 diff / 应用 / 导出 .proj；
//! 右栏 = utf8proj L001–L004 诊断 + 成员负载与请假入口）。

use cpui::{Color, Font, IconName, Rect, Sizing, Style, Tone, Ui};
use kejian_sched::DiagnosticSeverity;

use crate::app::KejianApp;
use crate::state::{format_gantt_day_label, is_weekend_day, Tab};
use crate::theme::{card_style, divider_h, fmt_minutes, inner_card_style};

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let danger = t.danger;
    let warning = t.warning;
    let success = t.success;
    let fg = t.foreground;
    let muted_fg = t.muted_foreground;
    let today = chrono::Local::now().date_naive();

    let mut do_preview = false;
    let mut do_apply = false;
    let mut do_export_proj = false;
    let mut jump_task: Option<kejian_core::Id> = None;
    let mut toggle_pin: Option<kejian_core::Id> = None;
    let mut start_task_timer: Option<kejian_core::Id> = None;
    let mut ctx_menu_active = false;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(10)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text("自动排班与甘特图").text_size(18).font_bold();
                        ui.badge("utf8proj CPM + 15min 装箱").primary();
                    });
                    ui.row().gap(8).items_center().children(|ui| {
                        if ui.button("预览排班").outline().small().icon(IconName::Refresh).clicked() {
                            do_preview = true;
                        }
                        if ui.button("应用排班").primary().small().icon(IconName::Check).clicked() {
                            do_apply = true;
                        }
                        if ui.button("导出 .proj").ghost().small().icon(IconName::Download).clicked() {
                            do_export_proj = true;
                        }
                    });
                });
        });

        // 甘特图画布
        let sched = app.snap.schedule.clone();
        ui.container(card_style(&t).p(14).gap(10)).children(|ui| {
            ui.flow().w_fill().gap(12).items_center().children(|ui| {
                chip_legend(ui, danger, "关键路径");
                chip_legend(ui, accent, "普通任务");
                chip_legend(ui, warning.alpha(0.55), "预览新位置");
                chip_legend(ui, success, "已锁定保护");
            });
            divider_h(ui, border);

            let row_h = 44.0;
            let header_h = 28.0;
            let canvas_h = (header_h + (sched.bars.len().max(4) as f32) * row_h + 16.0).max(220.0);

            ui.canvas(Sizing::FILL, Sizing::Fixed(canvas_h))
                .paint(move |p| {
                    let (w, h) = p.size();
                    if w < 20.0 || h < 20.0 {
                        return;
                    }
                    let pt = *p.theme();
                    let label_w = 188.0;
                    let plot_w = (w - label_w - 16.0).max(80.0);
                    let days = sched.horizon_days.max(7).min(14) as f32;
                    let day_w = plot_w / days;

                    p.rect(Rect::new(0.0, 0.0, w, h), pt.surface);

                    // 日列网格（含周末浅底与真实日期表头）
                    for d in 0..days as usize {
                        let x = label_w + d as f32 * day_w;
                        if is_weekend_day(today, d) {
                            p.rect(Rect::new(x, 0.0, day_w, h), pt.muted.alpha(0.5));
                        }
                    }
                    for d in 0..=days as usize {
                        let x = label_w + d as f32 * day_w;
                        p.line((x, 0.0), (x, h), 1.0, pt.border.alpha(0.65));
                        if d < days as usize {
                            p.text(
                                Font::mono(10.0),
                                (x + 5.0, 7.0),
                                format_gantt_day_label(today, d),
                                muted_fg,
                            );
                        }
                    }

                    // 依赖连线（简化折线）
                    for (idx, bar) in sched.bars.iter().enumerate() {
                        let y_to = header_h + idx as f32 * row_h + row_h * 0.5;
                        for dep_id in &bar.deps {
                            if let Some((p_idx, pred)) = sched
                                .bars
                                .iter()
                                .enumerate()
                                .find(|(_, b)| &b.task_id == dep_id)
                            {
                                let x_from = label_w + (pred.start_day + pred.duration_days) * day_w;
                                let y_from = header_h + p_idx as f32 * row_h + row_h * 0.5;
                                let x_to = label_w + bar.start_day * day_w;
                                p.line((x_from, y_from), (x_to, y_from), 1.5, pt.border_strong);
                                p.line((x_to, y_from), (x_to, y_to), 1.5, pt.border_strong);
                            }
                        }
                    }

                    // 每行甘特条
                    for (idx, bar) in sched.bars.iter().enumerate() {
                        let row_y = header_h + idx as f32 * row_h;
                        p.line((0.0, row_y), (w, row_y), 1.0, pt.border.alpha(0.4));
                        p.text(Font::ui(12.0).bold(), (8.0, row_y + 8.0), &bar.title, fg);
                        p.text(Font::ui(10.5), (8.0, row_y + 24.0), &bar.assignee, muted_fg);

                        let x = label_w + bar.start_day * day_w;
                        let bw = (bar.duration_days * day_w).max(28.0);
                        let color = if bar.pinned {
                            success
                        } else if bar.critical {
                            danger
                        } else {
                            accent
                        };
                        p.rounded(Rect::new(x, row_y + 9.0, bw, 22.0), 6.0, color.alpha(0.24));
                        let fill_w = (bw * (bar.progress_pct as f32 / 100.0)).max(6.0);
                        p.rounded(Rect::new(x, row_y + 9.0, fill_w.min(bw), 22.0), 6.0, color);
                        if bar.pinned {
                            p.icon(IconName::Lock, Rect::new(x + bw - 18.0, row_y + 12.0, 14.0, 14.0), fg);
                        }

                        // 预览位移虚框提示
                        if let Some(new_d) = bar.preview_start_day {
                            let nx = label_w + new_d * day_w;
                            p.rounded(Rect::new(nx, row_y + 33.0, bw, 5.0), 2.5, warning);
                        }
                    }
                });
        });

        // 预览 diff 列表
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text(format!("排班变更预览 diff ({})", sched.preview_changes.len()))
                    .text_size(14)
                    .font_semibold();
                ui.text("默认保护手动锁定块（schedule_pinned）")
                    .text_sm()
                    .muted();
            });
            divider_h(ui, border);
            for ch in &sched.preview_changes {
                let is_pinned = app
                    .snap
                    .tasks
                    .iter()
                    .find(|tk| tk.id == ch.task_id)
                    .is_some_and(|tk| tk.schedule_pinned);
                ui.key(ch.task_id, |ui| {
                    let ((), resp) = ui
                        .container(
                            Style::row()
                                .w_fill()
                                .px(10)
                                .py(6)
                                .gap(8)
                                .items_center()
                                .justify_between()
                                .bg(t.muted)
                                .rounded(t.radius_sm),
                        )
                        .children_with_response(|ui| {
                            if ui
                                .button(&ch.title)
                                .ghost()
                                .small()
                                .tooltip("点击跳转到任务详情")
                                .clicked()
                            {
                                jump_task = Some(ch.task_id);
                            }
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.text(&ch.old_span).text_sm().muted().mono();
                                ui.icon(IconName::ArrowRight).size(13).text_color(accent);
                                ui.text(&ch.new_span).text_sm().font_semibold().mono();
                                if ui
                                    .button(if is_pinned { "已锁" } else { "锁定" })
                                    .ghost()
                                    .small()
                                    .icon(IconName::Lock)
                                    .tooltip(if is_pinned {
                                        "取消排班锁定"
                                    } else {
                                        "锁定此任务排班槽位"
                                    })
                                    .clicked()
                                {
                                    toggle_pin = Some(ch.task_id);
                                }
                            });
                        });
                    ui.context_menu(&resp).children(|ui| {
                        ctx_menu_active = true;
                        if ui.menu_item("查看任务详情").clicked() {
                            jump_task = Some(ch.task_id);
                        }
                        if ui
                            .menu_item(if is_pinned {
                                "取消锁定排班"
                            } else {
                                "锁定排班"
                            })
                            .clicked()
                        {
                            toggle_pin = Some(ch.task_id);
                        }
                        if ui.menu_item("开始计时").clicked() {
                            start_task_timer = Some(ch.task_id);
                        }
                    });
                });
            }
            if !sched.unscheduled.is_empty() {
                divider_h(ui, border);
                for (name, reason) in &sched.unscheduled {
                    let matched_id = app
                        .snap
                        .tasks
                        .iter()
                        .find(|tk| tk.title == *name)
                        .map(|tk| tk.id);
                    ui.key(format!("unsched-{name}"), |ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.badge("未排入").warning();
                            if ui
                                .button(name)
                                .ghost()
                                .small()
                                .tooltip("点击在任务视图查看")
                                .clicked()
                                && let Some(tid) = matched_id
                            {
                                jump_task = Some(tid);
                            }
                            ui.text(reason).text_sm().muted().truncate();
                        });
                    });
                }
            }
        });
    });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if do_preview {
        app.preview_schedule();
    }
    if do_apply {
        app.apply_schedule();
    }
    if do_export_proj {
        app.request_export_dialog(crate::bus::ExportKind::Proj);
    }
    if let Some(tid) = jump_task {
        app.jump_to_task(tid);
    }
    if let Some(tid) = toggle_pin {
        app.toggle_task_pin(tid);
    }
    if let Some(tid) = start_task_timer {
        if let Some(tk) = app.snap.tasks.iter().find(|x| x.id == tid).cloned() {
            app.start_task_timer(&tk);
        } else {
            let _ = Tab::Tasks;
        }
    }
}

/// 右栏：utf8proj L001–L004 诊断 + 成员容量负载。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let sched = app.snap.schedule.clone();

    ui.column().w_fill().gap(12).children(|ui| {
        ui.column().w_fill().gap(6).children(|ui| {
            ui.text(format!("排班诊断 ({})", sched.diagnostics.len()))
                .text_sm()
                .font_semibold();
            for (i, diag) in sched.diagnostics.iter().enumerate() {
                let tone = match diag.severity {
                    DiagnosticSeverity::Error => Tone::Danger,
                    DiagnosticSeverity::Warning => Tone::Warning,
                    DiagnosticSeverity::Hint => Tone::Accent,
                    DiagnosticSeverity::Info => Tone::Success,
                };
                ui.key(format!("diag-{i}-{}", diag.code), |ui| {
                    ui.container(inner_card_style(&t).p(10).gap(4)).children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.badge(&diag.code).tone(tone);
                            ui.text(diag.severity.as_str()).text_sm().muted().mono();
                        });
                        ui.text(&diag.message).text_sm();
                    });
                });
            }
        });

        divider_h(ui, border);

        ui.column().w_fill().gap(8).children(|ui| {
            ui.text("成员日容量与负载").text_sm().font_semibold();
            for (name, load_min, cap_min) in &sched.member_loads {
                let over = load_min > cap_min;
                let ratio = (*load_min as f64 / (*cap_min).max(1) as f64).min(1.0);
                ui.key(name.as_str(), |ui| {
                    ui.container(inner_card_style(&t).p(9).gap(5)).children(|ui| {
                        ui.row().w_fill().items_center().justify_between().children(|ui| {
                            ui.text(name).text_sm().font_semibold();
                            ui.badge(format!("{} / {}", fmt_minutes(*load_min), fmt_minutes(*cap_min)))
                                .tone(if over { Tone::Danger } else { Tone::Neutral });
                        });
                        ui.progress(ratio);
                    });
                });
            }
        });
    });
}

fn chip_legend(ui: &mut Ui<'_>, color: Color, label: &str) {
    ui.row().gap(5).items_center().children(|ui| {
        ui.container(Style::row().w(10).h(10).rounded(3).bg(color))
            .children(|_| {});
        ui.text(label).text_sm().muted();
    });
}
