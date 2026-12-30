//! `reports` 视图：12 分组键、双口径（任务累计 / 去重墙钟）、计费金额、CSV/ZIP 导出链接与共享报表。

use kejian_core::aggregation::DualAggregatedEntry;
use kejian_core::entities::reports;

use crate::html::{Html, badge, card, data_table, esc, fmt_cost_cents, fmt_duration_secs, kpi_card, select_option};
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
    pub dual: DualAggregatedEntry,
    pub saved: Vec<reports::Model>,
    pub currency_symbol: String,
}

pub fn render(ctx: &ShellCtx, data: &ReportsData) -> (Html, Html) {
    let mut group_opts = String::new();
    let mut sub_opts = select_option("", "无二级分组", data.sub_group.is_empty()).0;
    for (k, lbl) in GROUP_KEYS {
        group_opts.push_str(&select_option(k, &format!("{lbl} ({k})"), data.group == k).0);
        sub_opts.push_str(&select_option(k, &format!("{lbl} ({k})"), data.sub_group == k).0);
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

    let export_links = Html(format!(
        "<div class=\"inline-form\"><a class=\"btn btn-sm\" href=\"/api/v1/export/detailed.csv?organization_id={org}\">导出 CSV</a><a class=\"btn btn-sm\" href=\"/api/v1/export/solidtime.zip?organization_id={org}\">导出 Solidtime ZIP</a></div>",
        org = esc(&ctx.org_id().to_string()),
    ));

    let main_html = card(
        "工时双口径聚合报表",
        Some("支持全部 12 种分组键与累计/墙钟并行口径"),
        Some(&export_links),
        &Html(format!("{filter_form}{kpis}{}", table.0)),
    );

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
