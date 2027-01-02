//! 视图 5：报表（KPI 卡片 + GitHub 风格活动热力图 + 双口径累计/墙钟对比图 + 虚拟化 `ui.table` 延迟动作收集）。

use std::sync::Arc;

use chrono::Datelike;
use cpui::{Align, Color, CursorIcon, Font, IconName, Rect, Sizing, Style, TableColumn, Tone, Ui};
use kejian_core::aggregation::{ActivityHeatmap, HeatmapMetric, HeatmapSummary};

use crate::app::KejianApp;
use crate::state::{format_report_markdown, weekday_zh, Tab, REPORT_GROUP_KEYS};
use crate::theme::{
    card_style, divider_h, empty_state, fmt_cents, fmt_hours_decimal, fmt_minutes,
    inner_card_style, stat_card,
};

fn heatmap_palette(metric: HeatmapMetric, dark: bool) -> [Color; 5] {
    if dark {
        let l0 = Color::hex(0x21262D);
        match metric {
            HeatmapMetric::Combined => [
                l0,
                Color::hex(0x0E4429),
                Color::hex(0x006D32),
                Color::hex(0x26A641),
                Color::hex(0x39D353),
            ],
            HeatmapMetric::Time => [
                l0,
                Color::hex(0x1E3A5F),
                Color::hex(0x1D4ED8),
                Color::hex(0x3B82F6),
                Color::hex(0x60A5FA),
            ],
            HeatmapMetric::Notes => [
                l0,
                Color::hex(0x3B1D5E),
                Color::hex(0x6D28D9),
                Color::hex(0x8B5CF6),
                Color::hex(0xC4B5FD),
            ],
            HeatmapMetric::Tasks => [
                l0,
                Color::hex(0x5C2D0C),
                Color::hex(0xB45309),
                Color::hex(0xD97706),
                Color::hex(0xFBBF24),
            ],
        }
    } else {
        let l0 = Color::hex(0xEBEDF0);
        match metric {
            HeatmapMetric::Combined => [
                l0,
                Color::hex(0x9BE9A8),
                Color::hex(0x40C463),
                Color::hex(0x30A14E),
                Color::hex(0x216E39),
            ],
            HeatmapMetric::Time => [
                l0,
                Color::hex(0xBFDBFE),
                Color::hex(0x60A5FA),
                Color::hex(0x2563EB),
                Color::hex(0x1E3A8A),
            ],
            HeatmapMetric::Notes => [
                l0,
                Color::hex(0xDDD6FE),
                Color::hex(0xA78BFA),
                Color::hex(0x7C3AED),
                Color::hex(0x4C1D95),
            ],
            HeatmapMetric::Tasks => [
                l0,
                Color::hex(0xFDE68A),
                Color::hex(0xFBBF24),
                Color::hex(0xD97706),
                Color::hex(0x92400E),
            ],
        }
    }
}

/// 缓存后的热力图渲染包：仅在快照或统计口径变化时重建，避免每帧深克隆与 P95 重算。
pub struct HeatmapRenderCache {
    pub heatmap: ActivityHeatmap,
    pub levels: Vec<u8>,
    pub summary: HeatmapSummary,
}

/// 共享几何参数：渲染与鼠标命中测试使用同一套计算公式，杜绝坐标漂移。
pub(crate) struct HeatmapGeom {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) cols: usize,
    pub(crate) cell: f32,
    pub(crate) step: f32,
    pub(crate) total_h: f32,
}

pub(crate) fn heatmap_geometry(w: f32, max_h: Option<f32>, weeks: usize) -> HeatmapGeom {
    let cols = weeks.max(1);
    let left = 26.0;
    let top = 20.0;
    let right = 8.0;
    let avail = (w - left - right).max(120.0);
    let gap = if avail < 460.0 { 1.0 } else { 2.0 };
    let raw_cell = (avail - gap * (cols.saturating_sub(1) as f32)) / cols as f32;
    let mut cell = raw_cell.clamp(3.0, 14.0);
    if let Some(mh) = max_h {
        let h_cell = (mh - top - 6.0 - 6.0 * gap) / 7.0;
        cell = cell.min(h_cell.max(3.0));
    }
    let step = cell + gap;
    let total_h = top + 7.0 * cell + 6.0 * gap + 6.0;
    HeatmapGeom {
        left,
        top,
        cols,
        cell,
        step,
        total_h,
    }
}

pub(crate) fn heatmap_hit_date(
    hm: &ActivityHeatmap,
    w: f32,
    max_h: Option<f32>,
    px: f32,
    py: f32,
) -> Option<chrono::NaiveDate> {
    let g = heatmap_geometry(w, max_h, hm.weeks());
    if px < g.left || py < g.top {
        return None;
    }
    let col = ((px - g.left) / g.step).floor() as isize;
    let row = ((py - g.top) / g.step).floor() as isize;
    if col < 0 || row < 0 || row >= 7 || col >= g.cols as isize {
        return None;
    }
    let local_x = (px - g.left) - col as f32 * g.step;
    let local_y = (py - g.top) - row as f32 * g.step;
    if local_x > g.cell + 1.0 || local_y > g.cell + 1.0 {
        return None;
    }
    let idx = col as usize * 7 + row as usize;
    hm.days.get(idx).map(|d| d.date)
}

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

        // GitHub 风格活动热力图（支持综合 / 工时 / 笔记 / 任务分开或合并统计；Arc 缓存防每帧克隆与重算）
        let hm_metric = app.report_heatmap_metric;
        let hm_dark = app.settings.dark_mode;
        let hm_rev = app.heatmap_rev;
        let hm_cache = match &app.heatmap_render_cache {
            Some((r, m, arc)) if *r == hm_rev && *m == hm_metric => Arc::clone(arc),
            _ => {
                let hm = app.snap.activity_heatmap.clone();
                let levels = hm.levels_for(hm_metric);
                let summary = hm.summary_for(hm_metric);
                let arc = Arc::new(HeatmapRenderCache {
                    heatmap: hm,
                    levels,
                    summary,
                });
                app.heatmap_render_cache = Some((hm_rev, hm_metric, Arc::clone(&arc)));
                arc
            }
        };
        let hm_summary = hm_cache.summary;
        let hm_palette = heatmap_palette(hm_metric, hm_dark);
        let hm_selected = app.selected_heatmap_date;
        let hm_hovered = app.hovered_heatmap_date;
        let hm_weeks = hm_cache.heatmap.weeks();

        ui.container(card_style(&t).p(14).gap(8)).children(|ui| {
            ui.flow()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text("活动热力图（近一年 · 全工作区）")
                            .text_size(14)
                            .font_semibold();
                        ui.badge(format!(
                            "活跃 {} 天 · 连续 {} 天 · 最长 {} 天",
                            hm_summary.active_days,
                            hm_summary.current_streak,
                            hm_summary.longest_streak
                        ))
                        .tone(Tone::Neutral);
                    });
                    ui.segmented(&mut app.report_heatmap_metric)
                        .small()
                        .children(|g| {
                            g.item(HeatmapMetric::Combined, "综合");
                            g.item(HeatmapMetric::Time, "工时");
                            g.item(HeatmapMetric::Notes, "笔记");
                            g.item(HeatmapMetric::Tasks, "任务");
                        });
                });
            divider_h(ui, border);

            if hm_cache.heatmap.days.is_empty() {
                empty_state(
                    ui,
                    IconName::Calendar,
                    "暂无活动热力图数据",
                    "开始计时、写笔记或完成任务后自动点亮方格",
                );
            } else {
                let est_w = (ui.window_size().0 - 300.0).clamp(320.0, 1100.0);
                let g_est = heatmap_geometry(est_w, None, hm_weeks);
                let cache_for_paint = Arc::clone(&hm_cache);
                let canvas_resp = ui
                    .canvas(Sizing::FILL, Sizing::Fixed(g_est.total_h))
                    .track_pointer()
                    .paint(move |p| {
                        let (w, h) = p.size();
                        if w < 60.0 || h < 40.0 {
                            return;
                        }
                        let pt = *p.theme();
                        p.rect(Rect::new(0.0, 0.0, w, h), pt.surface);
                        let g = heatmap_geometry(w, Some(h), cache_for_paint.heatmap.weeks());
                        let lbl_font = Font::ui(10.0);

                        // 星期标签（一 / 三 / 五）
                        for (row_idx, lbl) in [(0usize, "一"), (2, "三"), (4, "五")] {
                            let y = g.top + row_idx as f32 * g.step + ((g.cell - 11.0) * 0.5).max(0.0);
                            p.text(lbl_font, (4.0, y), lbl, muted_fg);
                        }

                        // 月份标签（防相邻重叠）
                        let mut last_month_x = -100.0f32;
                        let mut last_month = 0u32;
                        for col in 0..g.cols {
                            let Some(day) = cache_for_paint.heatmap.days.get(col * 7) else {
                                break;
                            };
                            let m = day.date.month();
                            if m != last_month {
                                let x = g.left + col as f32 * g.step;
                                if x - last_month_x >= 30.0 {
                                    p.text(lbl_font, (x, 2.0), format!("{m}月"), muted_fg);
                                    last_month_x = x;
                                }
                                last_month = m;
                            }
                        }

                        // 53×7 网格方格
                        for (idx, day) in cache_for_paint.heatmap.days.iter().enumerate() {
                            let col = idx / 7;
                            let row = idx % 7;
                            let x = g.left + col as f32 * g.step;
                            let y = g.top + row as f32 * g.step;
                            let lvl = cache_for_paint.levels.get(idx).copied().unwrap_or(0) as usize;
                            let fill = hm_palette[lvl.min(4)];
                            let cell_rect = Rect::new(x, y, g.cell, g.cell);
                            if hm_selected == Some(day.date) || hm_hovered == Some(day.date) {
                                p.rounded(
                                    Rect::new(x - 1.5, y - 1.5, g.cell + 3.0, g.cell + 3.0),
                                    3.0,
                                    fg,
                                );
                            }
                            p.rounded(cell_rect, 2.5, fill);
                        }
                    });

                let c_rect = canvas_resp.rect();
                if canvas_resp.hovered()
                    && let Some((px, py)) = ui.pointer()
                {
                    let hit = heatmap_hit_date(
                        &hm_cache.heatmap,
                        c_rect.w,
                        Some(c_rect.h),
                        px - c_rect.x,
                        py - c_rect.y,
                    );
                    app.hovered_heatmap_date = hit;
                    if hit.is_some() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if canvas_resp.clicked()
                        && let Some(d) = hit
                    {
                        app.selected_heatmap_date = if app.selected_heatmap_date == Some(d) {
                            None
                        } else {
                            Some(d)
                        };
                    }
                } else if app.hovered_heatmap_date.is_some() {
                    app.hovered_heatmap_date = None;
                }

                // 底栏：左侧明细或全年汇总，右侧「少 □□□□□ 多」图例
                let focus_day = app
                    .hovered_heatmap_date
                    .or(app.selected_heatmap_date)
                    .and_then(|d| hm_cache.heatmap.find_day(d));
                ui.flow()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        if let Some(d) = focus_day {
                            let wd = weekday_zh(d.date.weekday());
                            ui.text(format!(
                                "{}（{wd}）· 工时 {} · 笔记 {} 篇 · 任务 {} 项",
                                d.date.format("%Y-%m-%d"),
                                fmt_minutes(d.time_minutes as i32),
                                d.note_count,
                                d.task_done_count
                            ))
                            .text_sm()
                            .font_medium()
                            .mono();
                        } else {
                            let total_hrs = hm_cache.heatmap.total_time_minutes as f64 / 60.0;
                            ui.text(format!(
                                "近一年：工时 {total_hrs:.1}h · 活跃笔记 {} 篇次 · 完成任务 {} 项（悬停或点击方格查看单日）",
                                hm_cache.heatmap.total_notes, hm_cache.heatmap.total_tasks_done
                            ))
                            .text_sm()
                            .muted();
                        }
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.text("少").text_sm().muted();
                            for &col in &hm_palette {
                                ui.container(
                                    Style::row().w(11).h(11).rounded(2).bg(col),
                                )
                                .children(|_| {});
                            }
                            ui.text("多").text_sm().muted();
                        });
                    });
            }
        });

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
                .striped()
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
    let mut jump_timeline_date: Option<chrono::NaiveDate> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        if let Some(sel_date) = app.selected_heatmap_date
            && let Some(hd) = app.snap.activity_heatmap.find_day(sel_date)
        {
            let wd = weekday_zh(sel_date.weekday());
            ui.container(inner_card_style(&t)).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text(format!("{}（{wd}）", sel_date.format("%Y-%m-%d")))
                            .text_sm()
                            .font_bold()
                            .mono();
                        ui.badge("热力图").primary();
                    });
                ui.text(format!("工时：{}", fmt_minutes(hd.time_minutes as i32)))
                    .text_sm()
                    .mono();
                ui.text(format!("活跃笔记：{} 篇", hd.note_count))
                    .text_sm()
                    .mono();
                ui.text(format!("完成任务：{} 项", hd.task_done_count))
                    .text_sm()
                    .mono();
                if ui
                    .button("查看当日时间轴")
                    .outline()
                    .small()
                    .icon(IconName::Calendar)
                    .clicked()
                {
                    jump_timeline_date = Some(sel_date);
                }
            });
        }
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

    if let Some(d) = jump_timeline_date {
        app.timeline_anchor_date = d;
        app.active_tab = Tab::Timeline;
    }
    if let Some(txt) = copy_row_text {
        app.copy_to_clipboard(&txt, "已复制分组明细");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use kejian_core::aggregation::build_activity_heatmap;

    #[test]
    fn heatmap_geometry_fits_narrow_width_and_roundtrips_hit_test() {
        let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let hm = build_activity_heatmap(today, 53, &[], &[], &[], offset);

        // 窄屏 320px：53 列不得横向溢出画布宽度
        let g_narrow = heatmap_geometry(320.0, None, hm.weeks());
        let right_edge = g_narrow.left + g_narrow.cols as f32 * g_narrow.step;
        assert!(
            right_edge <= 320.0 + 1.0,
            "heatmap overflowed narrow canvas: right_edge={right_edge}"
        );

        // 高度约束：当容器高度偏小，底行（row=6）仍不得被裁切
        let g_capped = heatmap_geometry(900.0, Some(90.0), hm.weeks());
        assert!(
            g_capped.total_h <= 90.5,
            "heatmap exceeded max_h: total_h={}",
            g_capped.total_h
        );

        // 命中测试与绘制坐标完全一致
        let g = heatmap_geometry(900.0, None, hm.weeks());
        let col = 10usize;
        let row = 6usize;
        let cx = g.left + col as f32 * g.step + g.cell * 0.5;
        let cy = g.top + row as f32 * g.step + g.cell * 0.5;
        let expected = hm.days[col * 7 + row].date;
        assert_eq!(heatmap_hit_date(&hm, 900.0, Some(g.total_h), cx, cy), Some(expected));
        assert_eq!(heatmap_hit_date(&hm, 900.0, Some(g.total_h), 2.0, 2.0), None);
    }
}
