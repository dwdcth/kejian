//! 视图 5：报表（KPI 卡片 + 双口径累计/墙钟对比图 + 虚拟化 `ui.table` 延迟动作收集）。

use cpui::{Align, Font, IconName, Rect, Sizing, TableColumn, Tone, Ui};

use crate::app::KejianApp;
use crate::state::{format_report_markdown, REPORT_GROUP_KEYS};
use crate::theme::{
    card_style, divider_h, empty_state, fmt_cents, fmt_hours_decimal, inner_card_style, stat_card,
};

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>, kpi_cols: usize) {
    let t = ui.theme();
    let accent = t.accent;
    let success = t.success;
    let border = t.border;
    let fg = t.foreground;
    let muted_fg = t.muted_foreground;

    let currency = app
        .active_org()
        .map(|o| o.currency.clone())
        .unwrap_or_else(|| "CNY".into());

    let group_opts: Vec<(String, String)> = REPORT_GROUP_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let mut group_sel = app.snap.report_group_by.clone();
    let mut group_changed: Option<String> = None;
    let mut copy_md = false;
    let mut save_md_note = false;

    let total_cum: i64 = app.snap.report_rows.iter().map(|r| r.cumulative_secs).sum();
    let total_wall: i64 = app.snap.report_rows.iter().map(|r| r.wall_clock_secs).sum();
    let total_cost: i64 = app.snap.report_rows.iter().map(|r| r.cost_cents).sum();
    let overlap_diff = (total_cum - total_wall).max(0);

    ui.column().w_fill().gap(12).children(|ui| {
        // 工具条（窄屏自动换行）
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.flow()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(10)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text("双口径工时报表").text_size(18).font_bold();
                        ui.text("分组：").text_sm().muted();
                        if ui.select(&mut group_sel, &group_opts).small().w(120).changed() {
                            group_changed = Some(group_sel.clone());
                        }
                    });
                    ui.row().gap(8).items_center().children(|ui| {
                        if ui
                            .button("复制汇总")
                            .outline()
                            .small()
                            .icon(IconName::Copy)
                            .tooltip("将当前报表复制为 Markdown 表格")
                            .clicked()
                        {
                            copy_md = true;
                        }
                        if ui
                            .button("存为笔记")
                            .outline()
                            .small()
                            .icon(IconName::FilePlus)
                            .tooltip("将当前汇总报表保存为新笔记")
                            .clicked()
                        {
                            save_md_note = true;
                        }
                    });
                });
        });

        // 4 KPI 卡（单一数据源驱动：来自 AdaptiveLayout::kpi_cols）
        let compact_kpi = kpi_cols < 4;
        let currency_sub = format!(
            "币种：{}",
            kejian_core::permissions::currency_label_zh(&currency)
        );
        if compact_kpi {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.row().w_fill().gap(10).children(|ui| {
                    stat_card(ui, IconName::Clock, "任务累计时长", &fmt_hours_decimal(total_cum), "含并行计时叠加", Tone::Accent);
                    stat_card(ui, IconName::Timer, "去重墙钟时长", &fmt_hours_decimal(total_wall), "真实流逝时间并集", Tone::Success);
                });
                ui.row().w_fill().gap(10).children(|ui| {
                    stat_card(ui, IconName::Layers, "并行重叠差额", &fmt_hours_decimal(overlap_diff), "累计 − 墙钟", if overlap_diff > 0 { Tone::Warning } else { Tone::Neutral });
                    stat_card(ui, IconName::DollarSign, "预估可计费金额", &fmt_cents(total_cost, &currency), &currency_sub, Tone::Accent);
                });
            });
        } else {
            ui.row().w_fill().gap(10).children(|ui| {
                stat_card(ui, IconName::Clock, "任务累计时长", &fmt_hours_decimal(total_cum), "含并行计时叠加", Tone::Accent);
                stat_card(ui, IconName::Timer, "去重墙钟时长", &fmt_hours_decimal(total_wall), "真实流逝时间并集", Tone::Success);
                stat_card(ui, IconName::Layers, "并行重叠差额", &fmt_hours_decimal(overlap_diff), "累计 − 墙钟", if overlap_diff > 0 { Tone::Warning } else { Tone::Neutral });
                stat_card(ui, IconName::DollarSign, "预估可计费金额", &fmt_cents(total_cost, &currency), &currency_sub, Tone::Accent);
            });
        }

        // 双口径对比柱状图（Canvas 纯 CPU 绘制）
        let rows_chart = app.snap.report_rows.clone();
        const MAX_CHART_ROWS: usize = 6;
        let hidden_chart_rows = rows_chart.len().saturating_sub(MAX_CHART_ROWS);
        let chart_slice: Vec<_> = rows_chart.into_iter().take(MAX_CHART_ROWS).collect();
        ui.container(card_style(&t).p(14).gap(8)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("任务累计与去重墙钟对比").text_size(14).font_semibold();
                    if hidden_chart_rows > 0 {
                        ui.badge(format!("显示前 {MAX_CHART_ROWS} 组，其余 {hidden_chart_rows} 组见下表"))
                            .tone(Tone::Neutral);
                    }
                });
                ui.row().gap(12).items_center().children(|ui| {
                    ui.badge("任务累计").primary();
                    ui.badge("去重墙钟").success();
                });
            });
            divider_h(ui, border);
            if chart_slice.is_empty() {
                empty_state(
                    ui,
                    IconName::Clock,
                    "暂无统计数据",
                    "当前筛选条件下尚无工时记录",
                );
            } else {
                let h_chart = (chart_slice.len().max(2) as f32 * 40.0 + 18.0).clamp(110.0, 260.0);
                ui.canvas(Sizing::FILL, Sizing::Fixed(h_chart))
                    .pointer_events_none()
                    .paint(move |p| {
                        let (w, h) = p.size();
                        if w < 20.0 || h < 20.0 {
                            return;
                        }
                        let pt = *p.theme();
                        p.rect(Rect::new(0.0, 0.0, w, h), pt.surface);
                        let max_s = chart_slice
                            .iter()
                            .map(|r| r.cumulative_secs.max(r.wall_clock_secs))
                            .max()
                            .unwrap_or(1)
                            .max(1) as f32;
                        let label_w = 180.0;
                        let bar_area = (w - label_w - 90.0).max(60.0);
                        for (i, r) in chart_slice.iter().enumerate() {
                            let y = 10.0 + i as f32 * 40.0;
                            let lbl = if r.key.chars().count() > 14 {
                                let head: String = r.key.chars().take(13).collect();
                                format!("{head}…")
                            } else {
                                r.key.clone()
                            };
                            p.text(Font::ui(12.0), (6.0, y + 6.0), &lbl, fg);
                            let cw = (r.cumulative_secs as f32 / max_s) * bar_area;
                            let ww = (r.wall_clock_secs as f32 / max_s) * bar_area;
                            p.rounded(Rect::new(label_w, y + 3.0, cw.max(4.0), 12.0), 4.0, accent);
                            p.rounded(Rect::new(label_w, y + 18.0, ww.max(4.0), 12.0), 4.0, success);
                            p.text(
                                Font::mono(10.5),
                                (label_w + bar_area + 8.0, y + 8.0),
                                fmt_hours_decimal(r.cumulative_secs),
                                muted_fg,
                            );
                        }
                    });
            }
        });

        // 虚拟化表格（严禁在 .show 闭包内直接改 app 状态 -> 延迟收集动作）
        let rows = app.snap.report_rows.clone();
        let cols = [
            TableColumn::new("分组名称").w_fill(),
            TableColumn::new("条目数").w(76).align(Align::End),
            TableColumn::new("任务累计").w(104).align(Align::End),
            TableColumn::new("去重墙钟").w(104).align(Align::End),
            TableColumn::new("金额").w(116).align(Align::End),
            TableColumn::new("操作").w(86).align(Align::End),
        ];
        let table_h = ((rows.len() as f32) * t.row_height + 40.0).clamp(180.0, 360.0);
        let mut selected_row = app.selected_report_idx.filter(|&i| i < rows.len());
        let prev_selected = selected_row;
        let mut pending_inspect: Option<usize> = None;

        ui.container(card_style(&t).p(12).gap(8)).children(|ui| {
            let table = ui
                .table(&cols, rows.len())
                .h(table_h)
                .row_height(t.row_height)
                .selected(&mut selected_row)
                .show(|row, idx| {
                    let r = &rows[idx];
                    row.cell(|ui| {
                        ui.text(&r.key).text_sm().font_semibold().truncate();
                    });
                    row.cell(|ui| {
                        ui.text(r.entries.to_string()).text_sm().muted().mono();
                    });
                    row.cell(|ui| {
                        ui.text(fmt_hours_decimal(r.cumulative_secs))
                            .text_sm()
                            .mono();
                    });
                    row.cell(|ui| {
                        ui.text(fmt_hours_decimal(r.wall_clock_secs))
                            .text_sm()
                            .text_color(success)
                            .mono();
                    });
                    row.cell(|ui| {
                        ui.text(fmt_cents(r.cost_cents, &currency))
                            .text_sm()
                            .mono();
                    });
                    row.cell(|ui| {
                        if ui.button("详情").ghost().small().clicked() {
                            pending_inspect = Some(idx);
                        }
                    });
                });
            if pending_inspect.is_none()
                && let Some(act_idx) = table.activated()
            {
                pending_inspect = Some(act_idx);
            }
        });

        // .show() 之外统一派发延迟动作
        if let Some(idx) = pending_inspect {
            app.selected_report_idx = Some(idx);
        } else if selected_row != prev_selected {
            app.selected_report_idx = selected_row;
        }
    });

    if let Some(key) = group_changed {
        app.set_report_group_by(key);
    }
    if copy_md {
        let md = format_report_markdown(&app.snap.report_group_by, &currency, &app.snap.report_rows);
        app.copy_to_clipboard(&md, "已复制报表 Markdown 汇总");
    }
    if save_md_note {
        let md = format_report_markdown(&app.snap.report_group_by, &currency, &app.snap.report_rows);
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        app.create_note_with_markdown(
            &format!("工时报表汇总 {today}"),
            &md,
            vec!["报表".into()],
        );
    }
}

pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let idx = app.selected_report_idx.unwrap_or(0);
    let currency = app
        .active_org()
        .map(|o| o.currency.clone())
        .unwrap_or_else(|| "CNY".into());
    let mut copy_row_text: Option<String> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.text("报表口径说明").text_sm().font_semibold();
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.text("任务累计").text_sm().font_semibold();
            ui.text("同一成员并行开启多个计时器时，每条记录时长各自累计求和，便于项目工时核算。")
                .text_sm()
                .muted();
            ui.text("去重墙钟").text_sm().font_semibold();
            ui.text("合并重叠时间区间后计算真实流逝时长，反映实际投入的自然工作时间。")
                .text_sm()
                .muted();
        });
        if let Some(r) = app.snap.report_rows.get(idx) {
            let cum_s = fmt_hours_decimal(r.cumulative_secs);
            let wall_s = fmt_hours_decimal(r.wall_clock_secs);
            let cost_s = fmt_cents(r.cost_cents, &currency);
            ui.container(inner_card_style(&t)).children(|ui| {
                ui.text(format!("当前分组：{}", r.key))
                    .text_sm()
                    .font_bold();
                ui.text(format!("累计：{cum_s}")).text_sm().mono();
                ui.text(format!("墙钟：{wall_s}")).text_sm().mono();
                ui.text(format!("金额：{cost_s}")).text_sm().mono();
                ui.text(format!("记录数：{} 条", r.entries))
                    .text_sm()
                    .muted();
                if ui
                    .button("复制本组明细")
                    .outline()
                    .small()
                    .icon(IconName::Copy)
                    .clicked()
                {
                    copy_row_text = Some(format!(
                        "{}｜累计 {cum_s}｜墙钟 {wall_s}｜金额 {cost_s}｜{} 条",
                        r.key, r.entries
                    ));
                }
            });
        }
    });

    if let Some(txt) = copy_row_text {
        app.copy_to_clipboard(&txt, "已复制分组明细");
    }
}
