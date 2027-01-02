//! 视图 1：时间轴（日视图 = TimeTagger 竖直时间轨 + 斜角连接卡片 + 右侧总览；周视图 = 7 列网格）。

use std::collections::HashSet;

use chrono::Timelike;
use cpui::{Color, CursorIcon, IconName, Sizing, Style, Tone, Ui};

use crate::app::KejianApp;
use crate::state::{
    classify_task_msw, format_zh_date_badge, AdaptiveLayout, BlockKind, DraggedTask, MswBucket,
    Tab, TimelineColorTab, TimelineRange, WorkbenchTimelineMode,
};
use crate::theme::{
    card_style, divider_h, divider_v, empty_state, fmt_hms, fmt_minutes, inner_card_style,
    stat_card,
};
use crate::timeline_canvas::{
    aggregate_overview_items_with_prefs, compute_week_dates, find_gap_around, format_duration_hm,
    format_duration_short, format_hhmm, TimelineCanvasAction, TimelineContextTarget,
    TIMELINE_CANVAS_TAG,
};

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let danger = t.danger;
    let radius_sm = t.radius_sm;
    let unassigned_legend = Color::hex(app.snap.timeline_color_prefs.unassigned_color);
    let planned_legend = Color::hex(app.snap.timeline_color_prefs.planned_color).alpha(0.6);
    let fixed_legend = Color::hex(app.snap.timeline_color_prefs.fixed_color).alpha(0.55);

    app.timeline_canvas
        .sync_color_prefs(&app.snap.timeline_color_prefs);

    let local_now = chrono::Local::now();
    let today = local_now.date_naive();
    let now_min_actual = (local_now.hour() * 60 + local_now.minute()) as i32;
    let now_hhmm = local_now.format("%H:%M").to_string();

    let is_week = app.timeline_range == TimelineRange::Week;
    let visible_dates: Vec<chrono::NaiveDate> = if is_week {
        compute_week_dates(app.timeline_anchor_date).to_vec()
    } else {
        vec![app.timeline_anchor_date]
    };
    let range_badge = if is_week {
        format!(
            "{} – {}",
            visible_dates[0].format("%m/%d"),
            visible_dates[6].format("%m/%d")
        )
    } else {
        format_zh_date_badge(app.timeline_anchor_date)
    };

    let mut blocks_snap = app.snap.timeline_blocks.clone();
    if !app.headless_demo {
        for b in &mut blocks_snap {
            if b.kind == BlockKind::Actual && b.running && b.date == today {
                b.end_min = b.end_min.max(now_min_actual.clamp(b.start_min + 5, 1440));
            }
        }
    }
    crate::timeline_canvas::assign_day_lanes_all_kinds(&mut blocks_snap);
    let color_prefs_snap = app.snap.timeline_color_prefs.clone();
    let (overview_total_secs, overview_items) =
        aggregate_overview_items_with_prefs(&blocks_snap, &visible_dates, &color_prefs_snap);

    let mut start_quick_timer = false;
    let mut tl_create_proj_req: Option<String> = None;
    let mut open_gap_create = false;
    let ctx = crate::views::short_syntax_ui::local_parse_context();
    let projects_snap = app.snap.projects.clone();
    let known_tags = app.known_tags();
    let focus_tl_inp = std::mem::take(&mut app.timeline_timer_focus_req);
    let mut open_colors_modal: Option<(TimelineColorTab, Option<String>)> = None;
    let mut clear_tag_color: Option<String> = None;
    let mut shift_delta = 0i64;
    let mut jump_today = false;
    let mut jump_now = false;
    let mut zoom_op: Option<&'static str> = None;
    let mut set_tag_filter: Option<Option<String>> = None;
    let mut start_tag_timer: Option<String> = None;
    let mut canvas_actions: Vec<TimelineCanvasAction> = Vec::new();
    let mut ctx_menu_action: Option<TimelineCtxAction> = None;
    let mut ctx_menu_active = false;
    let mut timeline_input_focused = false;
    let accent = t.accent;

    ui.column().w_fill().gap(10).children(|ui| {
        // 顶工具条：日期导航 + 日/周切换 + 缩放预设 + 命名快速开表/补录（窄屏自动换行）
        ui.container(card_style(&t).p(12).gap(8)).children(|ui| {
            ui.flow()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text("时间轴").text_size(18).font_bold();
                        ui.row().gap(2).items_center().children(|ui| {
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::ChevronLeft)
                                .icon_only()
                                .tooltip(if is_week { "上一周 (←)" } else { "前一天 (←)" })
                                .clicked()
                            {
                                shift_delta = -1;
                            }
                            if ui
                                .button("今天")
                                .outline()
                                .small()
                                .tooltip("回到今天 (T)")
                                .clicked()
                            {
                                jump_today = true;
                            }
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::ChevronRight)
                                .icon_only()
                                .tooltip(if is_week { "下一周 (→)" } else { "后一天 (→)" })
                                .clicked()
                            {
                                shift_delta = 1;
                            }
                        });
                        ui.badge(&range_badge).primary();
                        ui.segmented(&mut app.timeline_range)
                            .small()
                            .children(|g| {
                                g.item(TimelineRange::Day, "日视图");
                                g.item(TimelineRange::Week, "周视图");
                            });
                    });

                    ui.row().gap(6).items_center().children(|ui| {
                        ui.row().gap(2).items_center().children(|ui| {
                            if ui.button("−").ghost().small().tooltip("缩小时间轴 (-)").clicked()
                            {
                                zoom_op = Some("out");
                            }
                            if ui
                                .button("工作时段")
                                .ghost()
                                .small()
                                .tooltip("聚焦 08:00–19:00 (0)")
                                .clicked()
                            {
                                zoom_op = Some("workday");
                            }
                            if ui
                                .button("全天")
                                .ghost()
                                .small()
                                .tooltip("显示全天 00:00–24:00")
                                .clicked()
                            {
                                zoom_op = Some("fullday");
                            }
                            if ui.button("+").ghost().small().tooltip("放大时间轴 (=)").clicked()
                            {
                                zoom_op = Some("in");
                            }
                        });
                        if ui
                            .button("配色")
                            .outline()
                            .small()
                            .icon(IconName::Sparkle)
                            .tooltip("自定义时间块、#标签与项目配色")
                            .clicked()
                        {
                            open_colors_modal = Some((TimelineColorTab::Tags, None));
                        }
                        if ui
                            .button("新建计时")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("新建时间记录（默认自动计时，可取消勾选改为补录）(N)")
                            .clicked()
                        {
                            open_gap_create = true;
                        }
                    });
                });

            let mut tl_inp_resp: Option<cpui::Response> = None;
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row()
                        .gap(8)
                        .items_center()
                        .w(Sizing::FILL)
                        .children(|ui| {
                            let inp = ui
                                .text_input(&mut app.timeline_timer_draft)
                                .placeholder("输入计时内容，支持 #标签 +项目 @时间…")
                                .small()
                                .w(280)
                                .response();
                            if focus_tl_inp {
                                ui.focus(&inp);
                            }
                            timeline_input_focused = inp.focused();
                            if inp.submitted() {
                                start_quick_timer = true;
                            }
                            tl_inp_resp = Some(inp);
                            if ui
                                .button("新建计时")
                                .primary()
                                .small()
                                .icon(IconName::Play)
                                .tooltip("立即开始计时 (R 切换主计时器)")
                                .clicked()
                            {
                                start_quick_timer = true;
                            }
                            ui.badge("多泳道并行").success();
                        });
                    ui.text("拖轨道/空白建立区间 · 拖边缘调时 · 双击填缝/编辑 · 按住 Shift 按 1 分钟微调")
                        .text_sm()
                        .muted()
                        .truncate();
                });

            if !app.timeline_timer_draft.trim().is_empty() {
                let parsed_tl =
                    kejian_core::short_syntax::parse_rich(&app.timeline_timer_draft, &ctx);
                crate::views::short_syntax_ui::render_parsed_preview_strip(
                    ui,
                    &parsed_tl,
                    &projects_snap,
                    false,
                );
            }
            if let Some(tl_resp) = tl_inp_resp {
                let tl_ac = crate::views::short_syntax_ui::render_autocomplete_popup(
                    ui,
                    "tl-ac",
                    &tl_resp,
                    &app.timeline_timer_draft,
                    &projects_snap,
                    &known_tags,
                    true,
                    &ctx,
                );
                if let Some(new_name) = tl_ac.create_project_name {
                    tl_create_proj_req = Some(new_name);
                }
                if tl_ac.refocus_input {
                    app.timeline_timer_focus_req = true;
                }
            }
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

        // 主体卡片：日视图采用 TimeTagger「时间轨 + 总览」双栏，周视图保留顶标签条 + 7 列网格
        ui.container(card_style(&t).p(0)).children(|ui| {
            if !is_week {
                ui.row().w_fill().items_start().children(|ui| {
                    // 左：时间轨 + 斜角连接记录卡片
                    ui.column()
                        .w(Sizing::FILL)
                        .p(12)
                        .gap(8)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text("时间轨").text_sm().font_semibold();
                                        ui.text("拖拽竖直轨道或空白区域快速创建区间")
                                            .text_sm()
                                            .muted();
                                    });
                                    ui.row().gap(10).items_center().children(|ui| {
                                        legend_dot(ui, unassigned_legend, "实际");
                                        legend_dot(ui, planned_legend, "计划");
                                        legend_dot(ui, fixed_legend, "固定");
                                        if now_jump_pill(ui, danger, radius_sm, &now_hhmm) {
                                            jump_now = true;
                                        }
                                    });
                                });
                            divider_h(ui, border);

                            let rev = app.timeline_canvas.paint_revision(
                                &blocks_snap,
                                &visible_dates,
                                now_min_actual,
                                app.settings.dark_mode,
                                app.settings.accent_seed,
                            );
                            let resp = ui
                                .custom_area(TIMELINE_CANVAS_TAG, Sizing::FILL, Sizing::Fixed(520.0))
                                .focusable()
                                .track_pointer()
                                .opaque()
                                .revision(rev)
                                .response();
                            let allow_kb = resp.focused()
                                && !app.header_text_focused
                                && !timeline_input_focused;
                            canvas_actions = app.timeline_canvas.handle_ui(
                                ui,
                                &resp,
                                &blocks_snap,
                                &visible_dates,
                                today,
                                now_min_actual,
                                allow_kb,
                            );
                            let rev_after = app.timeline_canvas.paint_revision(
                                &blocks_snap,
                                &visible_dates,
                                now_min_actual,
                                app.settings.dark_mode,
                                app.settings.accent_seed,
                            );
                            if rev_after != rev {
                                ui.request_repaint();
                            }
                            render_canvas_context_menu(
                                ui,
                                &resp,
                                app.timeline_canvas.context_target().cloned(),
                                &blocks_snap,
                                &mut ctx_menu_action,
                                &mut open_gap_create,
                                &mut zoom_op,
                                &mut ctx_menu_active,
                            );
                        });

                    divider_v(ui, border);

                    // 右：TimeTagger 总览面板（总计 + 标签分布卡片，点击筛选/右键开表）
                    ui.column()
                        .w(218)
                        .p(12)
                        .gap(8)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.text("总览").text_sm().font_semibold();
                                    if app.timeline_canvas.active_tag_filter.is_some() {
                                        if ui.button("清除筛选").ghost().small().clicked() {
                                            set_tag_filter = Some(None);
                                        }
                                    } else {
                                        ui.text("点击筛选").text_sm().muted();
                                    }
                                });
                            divider_h(ui, border);

                            // 总计卡
                            let all_selected = app.timeline_canvas.active_tag_filter.is_none();
                            let total_style = Style::row()
                                .w_fill()
                                .px(10)
                                .py(9)
                                .items_center()
                                .justify_between()
                                .rounded(t.radius_sm)
                                .border(1, if all_selected { accent } else { border })
                                .bg(if all_selected {
                                    accent.alpha(0.08)
                                } else {
                                    t.muted.alpha(0.55)
                                });
                            let ((), total_resp) = ui.container(total_style).children_with_response(|ui| {
                                ui.text("总计").text_sm().font_semibold();
                                ui.text(format_duration_hm((overview_total_secs / 60) as i32))
                                    .text_sm()
                                    .font_bold()
                                    .mono();
                            });
                            if total_resp.clicked() {
                                set_tag_filter = Some(None);
                            }

                            // 标签分布卡片列表
                            let denom = overview_total_secs.max(1) as f64;
                            for (tg, secs, color_hex, cnt) in &overview_items {
                                let is_active = app
                                    .timeline_canvas
                                    .active_tag_filter
                                    .as_deref()
                                    .is_some_and(|cur| cur.eq_ignore_ascii_case(tg));
                                let dot_col = Color::hex(*color_hex);
                                let tg_clone = tg.clone();
                                let ratio = (*secs as f64 / denom).clamp(0.0, 1.0);
                                ui.key(format!("ov-tag-{tg}"), |ui| {
                                    let st = Style::column()
                                        .w_fill()
                                        .px(10)
                                        .py(7)
                                        .gap(5)
                                        .rounded(t.radius_sm)
                                        .border(1, if is_active { dot_col } else { border })
                                        .bg(if is_active {
                                            dot_col.alpha(0.12)
                                        } else {
                                            t.surface
                                        });
                                    let ((), resp) = ui.container(st).children_with_response(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .items_center()
                                            .justify_between()
                                            .gap(6)
                                            .children(|ui| {
                                                ui.row()
                                                    .gap(6)
                                                    .items_center()
                                                    .w(Sizing::FILL)
                                                    .children(|ui| {
                                                        ui.container(
                                                            Style::row()
                                                                .w(8)
                                                                .h(8)
                                                                .rounded(4)
                                                                .bg(dot_col),
                                                        )
                                                        .children(|_| {});
                                                        ui.text(format!("#{tg_clone}"))
                                                            .text_sm()
                                                            .truncate();
                                                    });
                                                ui.text(format_duration_short((*secs / 60) as i32))
                                                    .text_sm()
                                                    .mono()
                                                    .font_semibold();
                                            });
                                        ui.progress(ratio);
                                    });
                                    ui.tooltip(&resp, format!("{cnt} 条记录 · 点击筛选，右键直接开表"));
                                    if resp.clicked() {
                                        set_tag_filter = Some(if is_active {
                                            None
                                        } else {
                                            Some(tg_clone.clone())
                                        });
                                    }
                                    ui.context_menu(&resp).children(|ui| {
                                        ctx_menu_active = true;
                                        if tg_clone != "未分类"
                                            && ui
                                                .menu_item(format!("以此标签开始计时 #{tg_clone}"))
                                                .clicked()
                                        {
                                            start_tag_timer = Some(tg_clone.clone());
                                        }
                                        if tg_clone != "未分类" {
                                            if ui
                                                .menu_item(format!("自定义 #{tg_clone} 颜色…"))
                                                .clicked()
                                            {
                                                open_colors_modal = Some((
                                                    TimelineColorTab::Tags,
                                                    Some(tg_clone.clone()),
                                                ));
                                            }
                                            if color_prefs_snap.tag_color(&tg_clone).is_some()
                                                && ui
                                                    .menu_item(format!("清除 #{tg_clone} 自定义颜色"))
                                                    .clicked()
                                            {
                                                clear_tag_color = Some(tg_clone.clone());
                                            }
                                            ui.menu_separator();
                                        }
                                        if ui
                                            .menu_item(if is_active {
                                                "清除筛选"
                                            } else {
                                                "筛选此标签"
                                            })
                                            .clicked()
                                        {
                                            set_tag_filter = Some(if is_active {
                                                None
                                            } else {
                                                Some(tg_clone.clone())
                                            });
                                        }
                                    });
                                });
                            }
                            if overview_items.is_empty() {
                                ui.text("当前日期暂无工时记录").text_sm().muted();
                            }
                        });
                });
            } else {
                // 周视图：顶部 `#tag` 筛选条 + 全宽 7 列交互网格
                ui.column().w_fill().p(12).gap(8).children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(10)
                        .children(|ui| {
                            ui.flow().w(Sizing::FILL).gap(6).items_center().children(|ui| {
                                let all_active = app.timeline_canvas.active_tag_filter.is_none();
                                let all_btn = if all_active {
                                    ui.button(format!(
                                        "全部 {}",
                                        format_duration_short((overview_total_secs / 60) as i32)
                                    ))
                                    .primary()
                                    .small()
                                } else {
                                    ui.button(format!(
                                        "全部 {}",
                                        format_duration_short((overview_total_secs / 60) as i32)
                                    ))
                                    .outline()
                                    .small()
                                };
                                if all_btn.clicked() {
                                    set_tag_filter = Some(None);
                                }
                                for (tg, secs, col, _cnt) in &overview_items {
                                    let is_active = app
                                        .timeline_canvas
                                        .active_tag_filter
                                        .as_deref()
                                        .is_some_and(|cur| cur.eq_ignore_ascii_case(tg));
                                    let dot_col = Color::hex(*col);
                                    let label = format!(
                                        "#{tg} {}",
                                        format_duration_short((*secs / 60) as i32)
                                    );
                                    let tg_clone = tg.clone();
                                    let has_custom = color_prefs_snap.tag_color(tg).is_some();
                                    ui.key(format!("wk-tag-{tg}"), |ui| {
                                        let st = Style::row()
                                            .px(8)
                                            .py(4)
                                            .gap(5)
                                            .items_center()
                                            .rounded(t.radius_sm)
                                            .border(1, if is_active { dot_col } else { border })
                                            .bg(if is_active {
                                                dot_col.alpha(0.14)
                                            } else {
                                                t.surface
                                            });
                                        let ((), resp) = ui.container(st).children_with_response(|ui| {
                                            ui.container(
                                                Style::row().w(8).h(8).rounded(4).bg(dot_col),
                                            )
                                            .children(|_| {});
                                            ui.text(&label).text_sm().font_medium();
                                        });
                                        ui.tooltip(
                                            &resp,
                                            if has_custom {
                                                "已自定义颜色 · 点击筛选，右键改色/开表"
                                            } else {
                                                "点击筛选/高亮该标签；右键改色/开表"
                                            },
                                        );
                                        if resp.clicked() {
                                            set_tag_filter = Some(if is_active {
                                                None
                                            } else {
                                                Some(tg_clone.clone())
                                            });
                                        }
                                        ui.context_menu(&resp).children(|ui| {
                                            ctx_menu_active = true;
                                            if tg_clone != "未分类"
                                                && ui
                                                    .menu_item(format!(
                                                        "以此标签开始计时 #{tg_clone}"
                                                    ))
                                                    .clicked()
                                            {
                                                start_tag_timer = Some(tg_clone.clone());
                                            }
                                            if tg_clone != "未分类" {
                                                if ui
                                                    .menu_item(format!("自定义 #{tg_clone} 颜色…"))
                                                    .clicked()
                                                {
                                                    open_colors_modal = Some((
                                                        TimelineColorTab::Tags,
                                                        Some(tg_clone.clone()),
                                                    ));
                                                }
                                                if has_custom
                                                    && ui
                                                        .menu_item(format!(
                                                            "清除 #{tg_clone} 自定义颜色"
                                                        ))
                                                        .clicked()
                                                {
                                                    clear_tag_color = Some(tg_clone.clone());
                                                }
                                                ui.menu_separator();
                                            }
                                            if ui
                                                .menu_item(if is_active {
                                                    "清除筛选"
                                                } else {
                                                    "筛选此标签"
                                                })
                                                .clicked()
                                            {
                                                set_tag_filter = Some(if is_active {
                                                    None
                                                } else {
                                                    Some(tg_clone.clone())
                                                });
                                            }
                                        });
                                    });
                                }
                            });
                            ui.row().gap(10).items_center().children(|ui| {
                                legend_dot(ui, unassigned_legend, "实际");
                                legend_dot(ui, planned_legend, "计划");
                                legend_dot(ui, fixed_legend, "固定");
                                if now_jump_pill(ui, danger, radius_sm, &now_hhmm) {
                                    jump_now = true;
                                }
                            });
                        });

                    divider_h(ui, border);

                    let rev = app.timeline_canvas.paint_revision(
                        &blocks_snap,
                        &visible_dates,
                        now_min_actual,
                        app.settings.dark_mode,
                        app.settings.accent_seed,
                    );
                    let resp = ui
                        .custom_area(TIMELINE_CANVAS_TAG, Sizing::FILL, Sizing::Fixed(500.0))
                        .focusable()
                        .track_pointer()
                        .opaque()
                        .revision(rev)
                        .response();
                    let allow_kb = resp.focused()
                        && !app.header_text_focused
                        && !timeline_input_focused;
                    canvas_actions = app.timeline_canvas.handle_ui(
                        ui,
                        &resp,
                        &blocks_snap,
                        &visible_dates,
                        today,
                        now_min_actual,
                        allow_kb,
                    );
                    let rev_after = app.timeline_canvas.paint_revision(
                        &blocks_snap,
                        &visible_dates,
                        now_min_actual,
                        app.settings.dark_mode,
                        app.settings.accent_seed,
                    );
                    if rev_after != rev {
                        ui.request_repaint();
                    }
                    render_canvas_context_menu(
                        ui,
                        &resp,
                        app.timeline_canvas.context_target().cloned(),
                        &blocks_snap,
                        &mut ctx_menu_action,
                        &mut open_gap_create,
                        &mut zoom_op,
                        &mut ctx_menu_active,
                    );
                });
            }
        });
    });

    app.timeline_text_focused = timeline_input_focused;
    app.context_menu_open_this_frame |= ctx_menu_active;

    if shift_delta != 0 {
        app.timeline_shift_period(shift_delta);
    }
    if jump_today {
        app.timeline_jump_today();
    }
    if jump_now {
        app.timeline_jump_today();
        app.timeline_canvas.focus_minute(now_min_actual as f32);
    }
    if let Some(op) = zoom_op {
        match op {
            "in" => app.timeline_canvas.zoom_around(1.25, 0.5),
            "out" => app.timeline_canvas.zoom_around(0.8, 0.5),
            "workday" => app.timeline_canvas.fit_workday(),
            "fullday" => app.timeline_canvas.fit_full_day(),
            _ => {}
        }
    }
    if let Some(filter) = set_tag_filter {
        app.timeline_canvas.active_tag_filter = filter;
    }
    if let Some(tg) = start_tag_timer {
        app.start_quick_timer(&format!("#{tg} "));
    }
    if let Some((tab, focus_tag)) = open_colors_modal {
        app.open_timeline_colors_modal(tab, focus_tag);
    }
    if let Some(tg) = clear_tag_color {
        app.set_tag_color_rule(&tg, None);
    }
    if open_gap_create {
        let date = app.timeline_anchor_date;
        let now_opt = (date == today).then_some(now_min_actual);
        let (s, e) = find_gap_around(&app.snap.timeline_blocks, date, now_min_actual, now_opt);
        let mode = if date == today {
            crate::state::TimeRecordMode::StartNow
        } else {
            crate::state::TimeRecordMode::AlreadyDone
        };
        app.open_create_time_record_modal_with_mode(date, s, e, mode);
    }
    if let Some(new_name) = tl_create_proj_req {
        let _ = app.create_project_inline(&new_name);
        app.timeline_timer_focus_req = true;
    }
    if start_quick_timer {
        let trimmed = app.timeline_timer_draft.trim().to_string();
        if trimmed.is_empty() {
            app.timeline_timer_focus_req = true;
            app.push_toast(
                crate::bus::ToastTone::Warning,
                "请输入计时内容后再开始计时",
            );
        } else {
            app.timeline_timer_draft.clear();
            app.start_quick_timer(&trimmed);
        }
    }

    dispatch_canvas_and_ctx_actions(
        app,
        today,
        now_min_actual,
        canvas_actions,
        ctx_menu_action,
    );
}

/// 工作台右侧常驻时间轴抽屉（无外层 scroll，画布弹性填满，支持拖拽任务排块与单/双日自动切换）。
pub fn render_workbench_pane(app: &mut KejianApp, ui: &mut Ui<'_>, layout: AdaptiveLayout) {
    let t = ui.theme();
    let border = t.border;
    let danger = t.danger;
    let accent = t.accent;
    let warning = t.warning;
    let success = t.success;
    let radius_sm = t.radius_sm;
    let unassigned_legend = Color::hex(app.snap.timeline_color_prefs.unassigned_color);
    let planned_legend = Color::hex(app.snap.timeline_color_prefs.planned_color).alpha(0.6);
    let fixed_legend = Color::hex(app.snap.timeline_color_prefs.fixed_color).alpha(0.55);

    app.timeline_canvas
        .sync_color_prefs(&app.snap.timeline_color_prefs);

    let local_now = chrono::Local::now();
    let today = local_now.date_naive();
    let now_min_actual = (local_now.hour() * 60 + local_now.minute()) as i32;
    let now_hhmm = local_now.format("%H:%M").to_string();

    let dual = layout.workbench_dual_day;
    let visible_dates: Vec<chrono::NaiveDate> = if dual {
        vec![
            app.timeline_anchor_date,
            app.timeline_anchor_date + chrono::Duration::days(1),
        ]
    } else {
        vec![app.timeline_anchor_date]
    };
    let mut blocks_snap = app.snap.timeline_blocks.clone();
    if !app.headless_demo {
        for b in &mut blocks_snap {
            if b.kind == BlockKind::Actual && b.running && b.date == today {
                b.end_min = b.end_min.max(now_min_actual.clamp(b.start_min + 5, 1440));
            }
        }
    }
    crate::timeline_canvas::assign_day_lanes_all_kinds(&mut blocks_snap);
    let mut wb_rev_before = 0u64;

    let mut shift_delta = 0i64;
    let mut jump_today = false;
    let mut jump_now = false;
    let mut zoom_op: Option<&'static str> = None;
    let mut open_gap_create = false;
    let mut open_fullscreen = false;
    let mut req_tl_mode: Option<WorkbenchTimelineMode> = None;
    let mut canvas_actions: Vec<TimelineCanvasAction> = Vec::new();
    let mut ctx_menu_action: Option<TimelineCtxAction> = None;
    let mut ctx_menu_active = false;
    let mut dropped_task: Option<(DraggedTask, chrono::NaiveDate, i32)> = None;
    let mut hover_preview: Option<(usize, i32, i32, String)> = None;
    let mut ac_complete_timer: Option<(kejian_core::Id, Option<kejian_core::Id>)> = None;
    let mut ac_stop_timer: Option<kejian_core::Id> = None;
    let mut ac_reset_timer_now: Option<kejian_core::Id> = None;
    let mut ac_start_next: Option<crate::state::TaskVm> = None;
    let mut ac_schedule_next: Option<crate::state::TaskVm> = None;
    let mut ac_checkin_habit: Option<kejian_core::Id> = None;
    let mut ac_open_habits = false;

    let running_first = app.snap.running_timers.first().cloned();
    let next_task = app
        .snap
        .tasks
        .iter()
        .filter(|tk| !matches!(tk.status, kejian_core::TaskStatus::Done | kejian_core::TaskStatus::Dropped))
        .min_by_key(|tk| match classify_task_msw(tk) {
            MswBucket::Must => (0u8, -tk.priority),
            MswBucket::Should => (1u8, -tk.priority),
            MswBucket::Want => (2u8, -tk.priority),
            MswBucket::Later => (3u8, -tk.priority),
        })
        .cloned();
    let running_task_id = running_first.as_ref().and_then(|rt| {
        app.snap
            .timeline_blocks
            .iter()
            .find(|b| b.id == rt.id)
            .and_then(|b| b.task_id)
    });

    ui.column().fill().bg(t.surface).children(|ui| {
        // 顶栏：标题 + 现在胶囊 + 单/双日 + 补录 + 全屏展开
        ui.row()
            .w_fill()
            .px(10)
            .py(8)
            .gap(6)
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("时间轴").text_size(13).font_bold();
                    if now_jump_pill(ui, danger, radius_sm, &now_hhmm) {
                        jump_now = true;
                    }
                });
                ui.row().gap(3).items_center().children(|ui| {
                    let cur_dual = dual;
                    if ui
                        .button(if cur_dual { "双日" } else { "单日" })
                        .outline()
                        .small()
                        .tooltip("切换今日单列 / 今日+明日双列（拉宽分隔条亦自动展开）")
                        .clicked()
                    {
                        req_tl_mode = Some(if cur_dual {
                            WorkbenchTimelineMode::SingleDay
                        } else {
                            WorkbenchTimelineMode::DualDay
                        });
                    }
                    if ui
                        .button("")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .icon_only()
                        .tooltip("补录时间块 (N)")
                        .clicked()
                    {
                        open_gap_create = true;
                    }
                    if ui
                        .button("")
                        .ghost()
                        .small()
                        .icon(IconName::Expand)
                        .icon_only()
                        .tooltip("全屏 7 日周视图与统计总览 (Alt+1)")
                        .clicked()
                    {
                        open_fullscreen = true;
                    }
                });
            });

        // 次条：日期切换 + 图例 + 缩放
        ui.row()
            .w_fill()
            .px(10)
            .pb(6)
            .gap(6)
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.row().gap(2).items_center().children(|ui| {
                    if ui
                        .button("")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronLeft)
                        .icon_only()
                        .tooltip("前一天")
                        .clicked()
                    {
                        shift_delta = -1;
                    }
                    if ui.button("今天").ghost().small().clicked() {
                        jump_today = true;
                    }
                    if ui
                        .button("")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronRight)
                        .icon_only()
                        .tooltip("后一天")
                        .clicked()
                    {
                        shift_delta = 1;
                    }
                });
                ui.row().gap(8).items_center().children(|ui| {
                    legend_dot(ui, unassigned_legend, "实");
                    legend_dot(ui, planned_legend, "计");
                    legend_dot(ui, fixed_legend, "固");
                    if ui.button("−").ghost().small().tooltip("缩小").clicked() {
                        zoom_op = Some("out");
                    }
                    if ui.button("+").ghost().small().tooltip("放大").clicked() {
                        zoom_op = Some("in");
                    }
                });
            });

        divider_h(ui, border);

        // 弹性主画布（严禁外包 scroll，保证坐标与命中 1:1）
        let rev = app.timeline_canvas.paint_revision(
            &blocks_snap,
            &visible_dates,
            now_min_actual,
            app.settings.dark_mode,
            app.settings.accent_seed,
        );
        wb_rev_before = rev;
        let resp = ui
            .custom_area(TIMELINE_CANVAS_TAG, Sizing::FILL, Sizing::FILL)
            .focusable()
            .track_pointer()
            .opaque()
            .revision(rev)
            .response();

        let rect = resp.rect();
        let allow_kb = resp.focused() && !app.header_text_focused;
        canvas_actions = app.timeline_canvas.handle_ui(
            ui,
            &resp,
            &blocks_snap,
            &visible_dates,
            today,
            now_min_actual,
            allow_kb,
        );

        let mut drop_tgt = ui.drop_target::<DraggedTask>(&resp);
        if drop_tgt.hovered()
            && let Some((rx, ry)) = drop_tgt.pointer_relative()
            && let Some((col, date, start_min)) = app
                .timeline_canvas
                .drop_slot_from_relative(rect.w, rect.h, &visible_dates, rx, ry)
            && let Some(payload) = drop_tgt.payload().cloned()
        {
            let dur = payload.estimate_minutes.clamp(15, 180);
            hover_preview = Some((col, start_min, (start_min + dur).min(1440), payload.title));
            if let Some(dropped) = drop_tgt.drop() {
                dropped_task = Some((dropped, date, start_min));
            }
        }

        render_canvas_context_menu(
            ui,
            &resp,
            app.timeline_canvas.context_target().cloned(),
            &blocks_snap,
            &mut ctx_menu_action,
            &mut open_gap_create,
            &mut zoom_op,
            &mut ctx_menu_active,
        );

        divider_h(ui, border);

        // 底部常驻行动卡（借鉴 Lunatask NEXT HABIT：计时中 / 下一步建议 / 今日功课微入口）
        let due_habit = if app.snap.gamification.enabled {
            app.snap
                .habits
                .iter()
                .find(|h| h.due_today && !h.done_today)
                .map(|h| (h.id, h.title.clone(), h.streak))
        } else {
            None
        };

        ui.container(Style::column().w_fill().p(10).gap(6).bg(t.muted.alpha(0.55)))
            .children(|ui| {
                if let Some(ref rt) = running_first {
                    let elapsed = app.running_elapsed_secs(rt);
                    ui.row()
                        .w_fill()
                        .gap(6)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.badge("计时中").danger();
                            ui.text(&rt.title)
                                .text_sm()
                                .font_semibold()
                                .w(Sizing::FILL)
                                .truncate();
                            ui.text(fmt_hms(elapsed)).text_sm().font_bold().mono();
                        });
                    ui.row().w_fill().gap(6).children(|ui| {
                        if ui
                            .button("完成并停表")
                            .primary()
                            .small()
                            .w_fill()
                            .icon(IconName::Check)
                            .clicked()
                        {
                            ac_complete_timer = Some((rt.id, running_task_id));
                        }
                        if rt.started_hhmm == "00:00"
                            && ui
                                .button("重设为现在")
                                .outline()
                                .small()
                                .tooltip("该计时从 00:00 自动延续；点击将起点重置为当前时刻以跳过夜间时段")
                                .clicked()
                        {
                            ac_reset_timer_now = Some(rt.id);
                        }
                        if ui
                            .button("停止")
                            .outline()
                            .small()
                            .w_fill()
                            .clicked()
                        {
                            ac_stop_timer = Some(rt.id);
                        }
                    });
                } else if let Some(ref nt) = next_task {
                    ui.row()
                        .w_fill()
                        .gap(6)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.badge("下一步").tone(Tone::Warning);
                            ui.text(&nt.title).text_sm().font_semibold().w(Sizing::FILL).truncate();
                            ui.text(fmt_minutes(nt.estimate_minutes))
                                .text_sm()
                                .muted()
                                .mono();
                        });
                    ui.row().w_fill().gap(6).children(|ui| {
                        if ui
                            .button("开始计时")
                            .primary()
                            .small()
                            .w_fill()
                            .icon(IconName::Play)
                            .clicked()
                        {
                            ac_start_next = Some(nt.clone());
                        }
                        if ui
                            .button("排入今日")
                            .outline()
                            .small()
                            .w_fill()
                            .icon(IconName::Calendar)
                            .clicked()
                        {
                            ac_schedule_next = Some(nt.clone());
                        }
                    });
                } else {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Check).size(14).text_color(success);
                        ui.text("当前待办已清空，享受专注或休息吧")
                            .text_sm()
                            .muted()
                            .truncate();
                    });
                }
                if running_first.is_none()
                    && let Some((hid, ref htitle, hstreak)) = due_habit
                {
                    ui.row()
                        .w_fill()
                        .gap(6)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.badge(format!("功课 · {hstreak}日")).tone(Tone::Success);
                            ui.text(htitle).text_sm().muted().w(Sizing::FILL).truncate();
                            if ui
                                .button("打卡")
                                .outline()
                                .small()
                                .icon(IconName::Check)
                                .clicked()
                            {
                                ac_checkin_habit = Some(hid);
                            }
                            if ui.button("全部").ghost().small().clicked() {
                                ac_open_habits = true;
                            }
                        });
                }
            });
    });

    app.timeline_canvas.drop_preview = hover_preview;
    let wb_rev_after = app.timeline_canvas.paint_revision(
        &blocks_snap,
        &visible_dates,
        now_min_actual,
        app.settings.dark_mode,
        app.settings.accent_seed,
    );
    if wb_rev_after != wb_rev_before {
        ui.request_repaint();
    }
    app.context_menu_open_this_frame |= ctx_menu_active;
    let _ = (accent, warning);

    if let Some((dragged, date, start_min)) = dropped_task {
        app.timeline_canvas.drop_preview = None;
        app.schedule_task_on_timeline(dragged, date, start_min);
    }
    if shift_delta != 0 {
        app.timeline_shift_period(shift_delta);
    }
    if jump_today {
        app.timeline_jump_today();
    }
    if jump_now {
        app.timeline_jump_today();
        app.timeline_canvas.focus_minute(now_min_actual as f32);
    }
    if let Some(op) = zoom_op {
        match op {
            "in" => app.timeline_canvas.zoom_around(1.25, 0.5),
            "out" => app.timeline_canvas.zoom_around(0.8, 0.5),
            "workday" => app.timeline_canvas.fit_workday(),
            "fullday" => app.timeline_canvas.fit_full_day(),
            _ => {}
        }
    }
    if let Some(mode) = req_tl_mode {
        app.workbench_tl_mode = mode;
        if mode == WorkbenchTimelineMode::DualDay && app.settings.workbench_right_w < 500.0 {
            app.settings.workbench_right_w = 520.0;
            app.persist_settings();
        } else if mode == WorkbenchTimelineMode::SingleDay && app.settings.workbench_right_w > 460.0
        {
            app.settings.workbench_right_w = 368.0;
            app.persist_settings();
        }
    }
    if open_fullscreen {
        app.active_tab = Tab::Timeline;
        app.timeline_range = TimelineRange::Week;
    }
    if open_gap_create {
        let date = app.timeline_anchor_date;
        let now_opt = (date == today).then_some(now_min_actual);
        let (s, e) = find_gap_around(&app.snap.timeline_blocks, date, now_min_actual, now_opt);
        let mode = if date == today {
            crate::state::TimeRecordMode::StartNow
        } else {
            crate::state::TimeRecordMode::AlreadyDone
        };
        app.open_create_time_record_modal_with_mode(date, s, e, mode);
    }
    if let Some((entry_id, tid_opt)) = ac_complete_timer {
        app.stop_timer(entry_id);
        if let Some(tid) = tid_opt {
            app.set_task_status(tid, kejian_core::TaskStatus::Done);
        }
    } else if let Some(entry_id) = ac_reset_timer_now {
        app.reset_timer_start_to_now(entry_id);
    } else if let Some(entry_id) = ac_stop_timer {
        app.stop_timer(entry_id);
    } else if let Some(hid) = ac_checkin_habit {
        app.checkin_habit(hid, "pos");
    } else if ac_open_habits {
        app.active_tab = Tab::Tasks;
        app.workbench_center_view = crate::state::WorkbenchCenterView::HabitsRewards;
    } else if let Some(nt) = ac_start_next {
        app.start_task_timer(&nt);
    } else if let Some(nt) = ac_schedule_next {
        let rounded = ((now_min_actual + 14) / 15) * 15;
        let (target_date, start_min) = if rounded >= 23 * 60 {
            (today + chrono::Duration::days(1), 9 * 60)
        } else {
            (today, rounded)
        };
        let dragged = DraggedTask {
            task_id: nt.id,
            title: nt.title,
            estimate_minutes: nt.estimate_minutes,
            project_id: nt.project_id,
            project_name: nt.project_name,
        };
        app.schedule_task_on_timeline(dragged, target_date, start_min);
    }

    dispatch_canvas_and_ctx_actions(
        app,
        today,
        now_min_actual,
        canvas_actions,
        ctx_menu_action,
    );
}

fn dispatch_canvas_and_ctx_actions(
    app: &mut KejianApp,
    today: chrono::NaiveDate,
    now_min_actual: i32,
    canvas_actions: Vec<TimelineCanvasAction>,
    ctx_menu_action: Option<TimelineCtxAction>,
) {
    for act in canvas_actions {
        match act {
            TimelineCanvasAction::OpenCreateDialog {
                date,
                start_min,
                end_min,
                running,
            } => app.open_create_time_record_modal(date, start_min, end_min, running),
            TimelineCanvasAction::OpenEditDialog { block_id } => {
                app.open_edit_time_record_modal(block_id);
            }
            TimelineCanvasAction::CommitUpdateTime {
                block_id,
                date,
                start_min,
                end_min,
            } => app.commit_timeline_block_time(block_id, date, start_min, end_min),
            TimelineCanvasAction::DeleteBlock { block_id } => {
                let confirmed = app
                    .pending_delete_timeline_block
                    .is_some_and(|(id, at)| {
                        id == block_id && at.elapsed() < std::time::Duration::from_secs(5)
                    });
                if confirmed {
                    app.pending_delete_timeline_block = None;
                    app.delete_timeline_block(block_id);
                } else {
                    app.pending_delete_timeline_block =
                        Some((block_id, std::time::Instant::now()));
                    app.push_toast(
                        crate::bus::ToastTone::Warning,
                        "再按一次 Delete/Backspace 确认删除该时间记录（Esc 取消）",
                    );
                }
            }
            TimelineCanvasAction::JumpToTask { task_id } => app.jump_to_task(task_id),
        }
    }

    if let Some(act) = ctx_menu_action {
        match act {
            TimelineCtxAction::Edit(id) => app.open_edit_time_record_modal(id),
            TimelineCtxAction::Resume(id) => app.resume_timeline_block(id),
            TimelineCtxAction::Stop(id) => app.stop_timer(id),
            TimelineCtxAction::Split(id) => app.split_timeline_block(id),
            TimelineCtxAction::Duplicate(id) => app.duplicate_timeline_block(id),
            TimelineCtxAction::SnapPrev(id) => app.snap_timeline_block_to_neighbor(id, true),
            TimelineCtxAction::SnapNext(id) => app.snap_timeline_block_to_neighbor(id, false),
            TimelineCtxAction::Delete(id) => {
                app.pending_delete_timeline_block = None;
                app.delete_timeline_block(id);
            }
            TimelineCtxAction::ClearEntryColor(id) => app.set_entry_color_override(id, None),
            TimelineCtxAction::EditTagColor(tg) => {
                app.open_timeline_colors_modal(TimelineColorTab::Tags, Some(tg));
            }
            TimelineCtxAction::PromoteToTask(id) => app.promote_time_entry_to_task(id),
            TimelineCtxAction::UnscheduleTask(tid) => app.unschedule_task(tid),
            TimelineCtxAction::JumpTask(tid) => app.jump_to_task(tid),
            TimelineCtxAction::CreateGap { date, min } => {
                let now_opt = (date == today).then_some(now_min_actual);
                let (s, e) = find_gap_around(&app.snap.timeline_blocks, date, min, now_opt);
                app.open_create_time_record_modal(date, s, e, date == today);
            }
            TimelineCtxAction::StartBackdated { date, min } => {
                let title = app
                    .timeline_canvas
                    .active_tag_filter
                    .as_ref()
                    .filter(|tg| *tg != "未分类")
                    .map(|tg| format!("#{tg} "))
                    .unwrap_or_else(|| "专注计时".into());
                app.start_timer_from_time(date, min, &title, None);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_canvas_context_menu(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    target_opt: Option<TimelineContextTarget>,
    blocks_snap: &[crate::state::TimelineBlock],
    ctx_menu_action: &mut Option<TimelineCtxAction>,
    open_gap_create: &mut bool,
    zoom_op: &mut Option<&'static str>,
    ctx_menu_active: &mut bool,
) {
    ui.context_menu(resp).children(|ui| {
        *ctx_menu_active = true;
        match target_opt {
            Some(TimelineContextTarget::Block(bid)) => {
                if let Some(blk) = blocks_snap.iter().find(|b| b.id == bid) {
                    match blk.kind {
                        BlockKind::Actual => {
                            if ui.menu_item("编辑记录…").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::Edit(bid));
                            }
                            if ui.menu_item("自定义块颜色…").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::Edit(bid));
                            }
                            if blk.color_override.is_some()
                                && ui.menu_item("恢复自动配色").clicked()
                            {
                                *ctx_menu_action = Some(TimelineCtxAction::ClearEntryColor(bid));
                            }
                            if let Some(first_tag) = blk.tags.first()
                                && ui
                                    .menu_item(format!("自定义 #{first_tag} 颜色…"))
                                    .clicked()
                            {
                                *ctx_menu_action =
                                    Some(TimelineCtxAction::EditTagColor(first_tag.clone()));
                            }
                            if let Some(tid) = blk.task_id {
                                if ui.menu_item("跳转到关联待办").clicked() {
                                    *ctx_menu_action = Some(TimelineCtxAction::JumpTask(tid));
                                }
                            } else if ui.menu_item("添加到待办清单").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::PromoteToTask(bid));
                            }
                            ui.menu_separator();
                            if ui.menu_item("以此继续计时 ▶").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::Resume(bid));
                            }
                            if blk.running {
                                if ui.menu_item("停止该计时器").clicked() {
                                    *ctx_menu_action = Some(TimelineCtxAction::Stop(bid));
                                }
                            } else {
                                if ui.menu_item("从中间拆分").clicked() {
                                    *ctx_menu_action = Some(TimelineCtxAction::Split(bid));
                                }
                                if ui.menu_item("复制一份到紧邻时段").clicked() {
                                    *ctx_menu_action = Some(TimelineCtxAction::Duplicate(bid));
                                }
                            }
                            ui.menu_separator();
                            if ui.menu_item("开始贴齐前块结束").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::SnapPrev(bid));
                            }
                            if !blk.running && ui.menu_item("结束贴齐后块开始").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::SnapNext(bid));
                            }
                            ui.menu_separator();
                            if ui.menu_item("删除记录").danger().clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::Delete(bid));
                            }
                        }
                        BlockKind::Planned => {
                            if let Some(tid) = blk.task_id
                                && ui.menu_item("跳转到关联任务").clicked()
                            {
                                *ctx_menu_action = Some(TimelineCtxAction::JumpTask(tid));
                            }
                            if ui.menu_item("按此计划开始计时 ▶").clicked() {
                                *ctx_menu_action = Some(TimelineCtxAction::Resume(bid));
                            }
                            if let Some(tid) = blk.task_id
                                && ui.menu_item("取消排入时间轴").clicked()
                            {
                                *ctx_menu_action = Some(TimelineCtxAction::UnscheduleTask(tid));
                            }
                        }
                        BlockKind::Fixed => {
                            let _ = ui.menu_item("固定日程（不可拖拽）").disabled(true);
                        }
                    }
                }
            }
            Some(TimelineContextTarget::Empty { date, min }) => {
                let lbl = format!("在此填补空隙补录 ({})", format_hhmm(min));
                if ui.menu_item(lbl).clicked() {
                    *ctx_menu_action = Some(TimelineCtxAction::CreateGap { date, min });
                }
                if ui
                    .menu_item(format!("从 {} 开始倒推计时 ▶", format_hhmm(min)))
                    .clicked()
                {
                    *ctx_menu_action = Some(TimelineCtxAction::StartBackdated { date, min });
                }
                ui.menu_separator();
                if ui.menu_item("聚焦工作时段 (08:00–19:00)").clicked() {
                    *zoom_op = Some("workday");
                }
                if ui.menu_item("显示全天").clicked() {
                    *zoom_op = Some("fullday");
                }
            }
            None => {
                if ui.menu_item("智能填补空隙补录").clicked() {
                    *open_gap_create = true;
                }
                if ui.menu_item("聚焦工作时段 (08:00–19:00)").clicked() {
                    *zoom_op = Some("workday");
                }
            }
        }
    });
}

enum TimelineCtxAction {
    Edit(kejian_core::Id),
    Resume(kejian_core::Id),
    Stop(kejian_core::Id),
    Split(kejian_core::Id),
    Duplicate(kejian_core::Id),
    SnapPrev(kejian_core::Id),
    SnapNext(kejian_core::Id),
    Delete(kejian_core::Id),
    ClearEntryColor(kejian_core::Id),
    EditTagColor(String),
    PromoteToTask(kejian_core::Id),
    UnscheduleTask(kejian_core::Id),
    JumpTask(kejian_core::Id),
    CreateGap { date: chrono::NaiveDate, min: i32 },
    StartBackdated { date: chrono::NaiveDate, min: i32 },
}

/// 右栏：今日面板（容量预算、运行中计时、一键续记、逾期三键处理、今日任务）。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let danger = t.danger;
    let warning = t.warning;

    let mut stop_id = None;
    let mut reset_now_id = None;
    let mut stop_all = false;
    let mut resume_id = None;
    let mut edit_id = None;
    let mut copy_text: Option<String> = None;
    let mut jump_schedule_preview = false;
    let mut task_action: Option<(kejian_core::Id, &'static str)> = None;
    let mut ctx_menu_active = false;

    let mut recent_seen = HashSet::new();
    let mut recent_activities = Vec::new();
    for b in app.snap.timeline_blocks.iter().rev() {
        if b.kind != BlockKind::Actual {
            continue;
        }
        let key = b.title.trim().to_lowercase();
        if key.is_empty() || !recent_seen.insert(key) {
            continue;
        }
        recent_activities.push((b.id, b.title.clone(), b.project.clone(), b.color));
        if recent_activities.len() >= 5 {
            break;
        }
    }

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
                    if ui.button("去重新排班").outline().small().clicked() {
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
                empty_state(ui, IconName::Clock, "暂无运行中计时", "在时间轨拖拽或双击空白即可补录");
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
                                    ui.text(format!(
                                        "{} · {}",
                                        timer.project,
                                        fmt_hms(app.running_elapsed_secs(timer))
                                    ))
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
                            if ui.menu_item("编辑该记录…").clicked() {
                                edit_id = Some(timer.id);
                            }
                            if timer.started_hhmm == "00:00"
                                && ui.menu_item("将起点调整为现在").clicked()
                            {
                                reset_now_id = Some(timer.id);
                            }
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

        // 2b. TimeTagger 一键续记（最近活动）
        if !recent_activities.is_empty() {
            divider_h(ui, border);
            ui.column().w_fill().gap(5).children(|ui| {
                ui.text("一键续记（最近活动）").text_sm().font_semibold();
                for (bid, btitle, bproj, bcol) in &recent_activities {
                    let color = Color::hex(*bcol);
                    ui.key(format!("rec-{bid}"), |ui| {
                        ui.container(
                            Style::row()
                                .w_fill()
                                .px(8)
                                .py(6)
                                .gap(7)
                                .items_center()
                                .justify_between()
                                .bg(t.surface)
                                .border(1, border)
                                .rounded(t.radius_sm),
                        )
                        .children(|ui| {
                            ui.container(Style::row().w(8).h(8).rounded(4).bg(color))
                                .children(|_| {});
                            ui.column().w(Sizing::FILL).gap(1).children(|ui| {
                                ui.text(btitle).text_sm().truncate();
                                ui.text(bproj).text_sm().muted().truncate();
                            });
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::Play)
                                .icon_only()
                                .tooltip("一键续记此活动")
                                .clicked()
                            {
                                resume_id = Some(*bid);
                            }
                        });
                    });
                }
            });
        }

        divider_h(ui, border);

        // 3. 逾期任务三键处置（改期 / 完成 / 放弃）
        let overdue: Vec<_> = app
            .snap
            .tasks
            .iter()
            .filter(|tk| {
                tk.overdue
                    && tk.status != kejian_core::TaskStatus::Done
                    && tk.status != kejian_core::TaskStatus::Dropped
            })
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
            .filter(|tk| tk.today && !tk.overdue && tk.status != kejian_core::TaskStatus::Done)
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
                                ui.text(format!(
                                    "{} · {}",
                                    tk.project_name,
                                    fmt_minutes(tk.estimate_minutes)
                                ))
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
    if let Some(id) = edit_id {
        app.open_edit_time_record_modal(id);
    }
    if let Some(id) = resume_id {
        app.resume_timeline_block(id);
    }
    if stop_all {
        app.stop_all_timers();
    } else if let Some(id) = reset_now_id {
        app.reset_timer_start_to_now(id);
    } else if let Some(id) = stop_id {
        app.stop_timer(id);
    }
    if let Some((tid, act)) = task_action {
        match act {
            "done" => app.set_task_status(tid, kejian_core::TaskStatus::Done),
            "drop" => app.set_task_status(tid, kejian_core::TaskStatus::Dropped),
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
        ui.container(Style::row().w(9).h(9).rounded(3).bg(color))
            .children(|_| {});
        ui.text(label).text_sm().muted();
    });
}

fn now_jump_pill(ui: &mut Ui<'_>, danger: Color, radius: f32, now_hhmm: &str) -> bool {
    let st = Style::row()
        .px(8)
        .py(3)
        .gap(5)
        .items_center()
        .rounded(radius)
        .border(1, danger.alpha(0.35))
        .bg(danger.alpha(0.08));
    let ((), resp) = ui.container(st).children_with_response(|ui| {
        ui.container(Style::row().w(8).h(8).rounded(4).bg(danger))
            .children(|_| {});
        ui.text(format!("现在 {now_hhmm}"))
            .text_sm()
            .font_medium()
            .text_color(danger);
    });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "点击定位到当前时间");
    resp.clicked()
}
