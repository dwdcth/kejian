//! `reports` 视图：12 分组键、双口径（任务累计 / 去重墙钟）、计费金额、CSV/ZIP 导出链接与共享报表。

use kejian_core::aggregation::{ActivityHeatmap, DualAggregatedEntry, HeatmapMetric};
use kejian_core::entities::reports;

use crate::html::{
    Html, badge, card, data_table, esc, fmt_cost_cents, fmt_duration_secs, kpi_card,
    percent_encode, select_option,
};
use crate::views::ShellCtx;

pub const GROUP_KEYS: [(&str, &str); 12] = [
    ("day", "按天"),
    ("week", "按周"),
    ("month", "按月"),
    ("year", "按年"),
    ("user", "按用户"),
    ("project", "按项目"),
    ("task", "按任务"),
    ("client", "按客户"),
    ("billable", "按计费"),
    ("description", "按描述"),
    ("tag", "按标签"),
    ("type", "按类型"),
];

pub struct ReportsData {
    pub group: String,
    pub sub_group: String,
    pub start: String,
    pub end: String,
    pub metric: HeatmapMetric,
    pub scope_label: &'static str,
    pub heatmap: ActivityHeatmap,
    pub dual: DualAggregatedEntry,
    pub saved: Vec<reports::Model>,
    pub currency_symbol: String,
}

fn render_heatmap_card(data: &ReportsData) -> String {
    let metric = data.metric;
    let summary = data.heatmap.summary_for(metric);
    let levels = data.heatmap.levels_for(metric);
    let weeks = data.heatmap.weeks().max(1);
    let metric_str = metric.as_str();

    let mut tabs = String::new();
    for (m, lbl) in [
        (HeatmapMetric::Combined, "综合"),
        (HeatmapMetric::Time, "工时"),
        (HeatmapMetric::Notes, "笔记"),
        (HeatmapMetric::Tasks, "任务"),
    ] {
        let active_cls = if m == metric { " btn-primary" } else { "" };
        let raw_href = format!(
            "/web/reports?metric={}&group={}&sub_group={}&start={}&end={}",
            m.as_str(),
            percent_encode(&data.group),
            percent_encode(&data.sub_group),
            percent_encode(&data.start),
            percent_encode(&data.end),
        );
        let href = esc(&raw_href);
        tabs.push_str(&format!(
            r#"<a href="{href}" class="btn btn-sm{active_cls}">{lbl}</a>"#
        ));
    }

    let mut cells = String::new();
    let mut month_labels = String::new();
    let mut last_month = 0u32;
    let mut last_month_col = -4i32;
    use chrono::Datelike;
    for col in 0..weeks {
        if let Some(first_day) = data.heatmap.days.get(col * 7) {
            let m = first_day.date.month();
            if m != last_month {
                if (col as i32) - last_month_col >= 4 {
                    month_labels.push_str(&format!(
                        "<span class=\"heatmap-month\" style=\"grid-column:{}\">{}月</span>",
                        col + 1,
                        m
                    ));
                    last_month_col = col as i32;
                }
                last_month = m;
            }
        }
    }
    for (idx, day) in data.heatmap.days.iter().enumerate() {
        let col = (idx / 7) + 1;
        let row = (idx % 7) + 1;
        let lvl = levels.get(idx).copied().unwrap_or(0);
        let tip = format!(
            "{} · 工时 {}h {}m · 笔记 {} 篇 · 完成任务 {} 项",
            day.date.format("%Y-%m-%d"),
            day.time_minutes / 60,
            day.time_minutes % 60,
            day.note_count,
            day.task_done_count
        );
        cells.push_str(&format!(
            "<span class=\"heatmap-cell\" data-level=\"{lvl}\" style=\"grid-column:{col};grid-row:{row}\" title=\"{}\"></span>",
            esc(&tip)
        ));
    }

    let total_hrs = data.heatmap.total_time_minutes as f64 / 60.0;
    let body = Html(format!(
        r#"<div class="heatmap-head">
  <div class="heatmap-summary muted">活跃 <strong>{active}</strong> 天 · 当前连续 <strong>{cur}</strong> 天 · 最长连续 <strong>{longest}</strong> 天</div>
  <div class="heatmap-tabs">{tabs}</div>
</div>
<div class="heatmap-wrap" data-metric="{metric_str}">
  <div class="heatmap-months" style="grid-template-columns:repeat({weeks},12px)">{month_labels}</div>
  <div class="heatmap-body">
    <div class="heatmap-weekdays"><span>一</span><span></span><span>三</span><span></span><span>五</span><span></span><span></span></div>
    <div class="heatmap-grid" style="grid-template-columns:repeat({weeks},12px)">{cells}</div>
  </div>
</div>
<div class="heatmap-foot">
  <span class="muted">近一年：工时 {total_hrs:.1}h · 活跃笔记 {tn} 篇次 · 完成任务 {tt} 项</span>
  <div class="heatmap-legend" data-metric="{metric_str}">
    <span class="muted">少</span>
    <span class="heatmap-cell" data-level="0"></span>
    <span class="heatmap-cell" data-level="1"></span>
    <span class="heatmap-cell" data-level="2"></span>
    <span class="heatmap-cell" data-level="3"></span>
    <span class="heatmap-cell" data-level="4"></span>
    <span class="muted">多</span>
  </div>
</div>"#,
        active = summary.active_days,
        cur = summary.current_streak,
        longest = summary.longest_streak,
        tn = data.heatmap.total_notes,
        tt = data.heatmap.total_tasks_done,
    ));

    card(
        &format!("活动热力图（近一年 · {}）", data.scope_label),
        Some("支持综合 / 工时 / 笔记 / 任务分开或合并统计"),
        None,
        &body,
    )
    .0
}

pub fn render(_ctx: &ShellCtx, data: &ReportsData) -> (Html, Html) {
    let mut group_opts = String::new();
    let mut sub_opts = select_option("", "无二级分组", data.sub_group.is_empty()).0;
    for (k, lbl) in GROUP_KEYS {
        group_opts.push_str(&select_option(k, lbl, data.group == k).0);
        sub_opts.push_str(&select_option(k, lbl, data.sub_group == k).0);
    }

    let filter_form = format!(
        r#"<form method="get" action="/web/reports" class="form-grid" style="margin-bottom:12px">
  <div class="field"><label>一级分组（12 键）</label><select name="group">{group_opts}</select></div>
  <div class="field"><label>二级分组</label><select name="sub_group">{sub_opts}</select></div>
  <div class="field"><label>开始日期</label><input type="date" name="start" value="{start}"></div>
  <div class="field"><label>结束日期</label><input type="date" name="end" value="{end}"></div>
  <div class="form-row"><button type="submit" class="btn btn-primary btn-sm">查询</button></div>
</form>"#,
        start = esc(&data.start),
        end = esc(&data.end),
    );

    let cost_str = data
        .dual
        .cost
        .map(|c| fmt_cost_cents(c, &data.currency_symbol))
        .unwrap_or_else(|| "—".into());
    let kpis = format!(
        "<div class=\"kpi-row\" style=\"margin-bottom:12px\">{}{}{}</div>",
        kpi_card(
            "任务累计时长",
            &fmt_duration_secs(data.dual.task_cumulative_seconds),
            Some("并行任务各自累计"),
        )
        .0,
        kpi_card(
            "去重墙钟时长",
            &fmt_duration_secs(data.dual.wall_clock_seconds),
            Some("区间合并去重"),
        )
        .0,
        kpi_card("计费金额", &cost_str, None).0,
    );

    let mut rows = Vec::new();
    if let Some(items) = &data.dual.grouped_data {
        for item in items {
            let key_label = item.key.as_deref().unwrap_or("(未分类)");
            let c_str = item
                .cost
                .map(|c| fmt_cost_cents(c, &data.currency_symbol))
                .unwrap_or_else(|| "—".into());
            rows.push(vec![
                Html::text(key_label),
                Html::text(&fmt_duration_secs(item.task_cumulative_seconds)),
                Html::text(&fmt_duration_secs(item.wall_clock_seconds)),
                Html::text(&c_str),
            ]);
        }
    }
    let table = data_table(&["分组键", "任务累计", "去重墙钟", "金额"], &rows);

    let heatmap_html = render_heatmap_card(data);
    let report_card = card(
        "工时双口径聚合报表",
        Some("支持全部 12 种分组键与累计/墙钟并行口径"),
        None,
        &Html(format!("{filter_form}{kpis}{}", table.0)),
    );
    let main_html = Html(format!("<div class=\"stack-md\">{heatmap_html}{}</div>", report_card.0));

    // —— 右栏：已保存报表与公开分享 ——
    let mut saved_html = String::new();
    if data.saved.is_empty() {
        saved_html.push_str("<p class=\"muted\">暂无已保存报表</p>");
    } else {
        for r in &data.saved {
            let share = if r.is_public {
                let sec = r.share_secret.as_deref().unwrap_or("");
                format!(
                    "<div class=\"item-meta\">{}<button type=\"button\" class=\"btn btn-sm\" data-copy=\"/api/v1/public/reports/{}?X-Api-Key={}\">复制链接</button></div>",
                    badge("公开", "ok").0,
                    esc(&r.id.to_string()),
                    esc(sec),
                )
            } else {
                format!("<div class=\"item-meta\">{}</div>", badge("私有", "default").0)
            };
            saved_html.push_str(&format!(
                "<div class=\"item-row\"><div class=\"item-main\"><div class=\"item-title\">{}</div>{share}</div></div>",
                esc(&r.name),
            ));
        }
    }

    let aside_html = card(
        "已保存报表",
        Some("公开报表通过 X-Api-Key 访问"),
        None,
        &Html(format!("<div class=\"item-list\">{saved_html}</div>")),
    );

    (main_html, aside_html)
}
