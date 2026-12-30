//! `schedule` 视图：左=甘特图 + DAG 依赖 SVG + 排班预览 diff / 确认应用 + `.proj` 导出；
//! 右=任务/依赖编辑器 + `utf8proj` L001–L004 诊断码 + 成员容量与请假入口。

use std::collections::{HashMap, HashSet};

use kejian_core::entities::{member_leaves, members, resource_calendars, task_dependencies, tasks, users};
use kejian_sched::{DiagnosticSeverity, SchedulePreview};
use uuid::Uuid;

use crate::html::{Html, badge, card, data_table, esc, select_option};
use crate::views::ShellCtx;

pub struct ScheduleData {
    pub tasks: Vec<tasks::Model>,
    pub deps: Vec<task_dependencies::Model>,
    pub preview: Option<SchedulePreview>,
    pub preview_error: Option<String>,
    pub calendars: Vec<resource_calendars::Model>,
    pub leaves: Vec<member_leaves::Model>,
    pub members: Vec<(members::Model, Option<users::Model>)>,
}

pub fn render(ctx: &ShellCtx, data: &ScheduleData) -> (Html, Html) {
    let task_names: HashMap<Uuid, &str> = data
        .tasks
        .iter()
        .map(|t| (t.id, t.name.as_str()))
        .collect();
    let critical_set: HashSet<Uuid> = data
        .preview
        .as_ref()
        .map(|p| p.critical_path.iter().copied().collect())
        .unwrap_or_default();

    // 甘特图（相对最早计划日期，14 天窗口）
    let mut gantt_rows = String::new();
    let base_day = data
        .tasks
        .iter()
        .filter_map(|t| t.scheduled_start.map(|d| d.date_naive()))
        .min()
        .unwrap_or_else(|| ctx.now_utc.date_naive());
    let span_days = 14.0f64;
    for t in &data.tasks {
        let bar = if let (Some(ss), Some(se)) = (t.scheduled_start, t.scheduled_end) {
            let start_off = (ss.date_naive() - base_day).num_minutes() as f64 / 1440.0;
            let dur_days = ((se - ss).num_minutes().max(60) as f64) / 1440.0;
            let left_pct = (start_off / span_days * 100.0).clamp(0.0, 96.0);
            let width_pct = (dur_days / span_days * 100.0).clamp(3.0, 100.0 - left_pct);
            let cls = if t.schedule_pinned {
                "gantt-bar pinned"
            } else if critical_set.contains(&t.id) {
                "gantt-bar critical"
            } else {
                "gantt-bar"
            };
            format!(
                "<div class=\"{cls}\" style=\"left:{left_pct:.2}%;width:{width_pct:.2}%\" title=\"{} .. {}\">{}</div>",
                esc(&ss.format("%m-%d %H:%M").to_string()),
                esc(&se.format("%m-%d %H:%M").to_string()),
                esc(if t.schedule_pinned { "🔒" } else { "" }),
            )
        } else {
            "<span class=\"muted\" style=\"padding-left:6px;font-size:11px\">未排期</span>"
                .to_string()
        };
        gantt_rows.push_str(&format!(
            "<div class=\"gantt-row\"><div><a href=\"/web/tasks?selected={}\">{}</a></div><div class=\"gantt-track\">{bar}</div></div>",
            esc(&t.id.to_string()),
            esc(&t.name),
        ));
    }
    if gantt_rows.is_empty() {
        gantt_rows.push_str("<p class=\"muted\">暂无任务参与排班</p>");
    }

    let toolbar = Html(format!(
        r#"<div class="inline-form">
  <a href="/web/schedule?preview=1" class="btn btn-sm">预览排班</a>
  <form method="post" action="/web/schedule/apply" class="inline-form"><button type="submit" class="btn btn-primary btn-sm">确认应用</button></form>
  <a href="/api/v1/organizations/{}/schedule/export.proj" class="btn btn-sm">导出 .proj</a>
</div>"#,
        esc(&ctx.org_id().to_string()),
    ));

    let gantt_html = Html(format!(
        "<div class=\"pill-strip\" style=\"margin-bottom:8px\">{} {} {}</div><div class=\"gantt-wrap\">{gantt_rows}</div>",
        badge("普通计划块", "accent").0,
        badge("关键路径", "danger").0,
        badge("已锁定保护", "warn").0,
    ));

    // DAG 依赖 SVG（只用 xmlns="http://www.w3.org/2000/svg"）
    let mut node_pos: HashMap<Uuid, (i32, i32)> = HashMap::new();
    let mut svg_nodes = String::new();
    for (idx, t) in data.tasks.iter().take(12).enumerate() {
        let col = (idx % 4) as i32;
        let row = (idx / 4) as i32;
        let x = 20 + col * 185;
        let y = 20 + row * 68;
        node_pos.insert(t.id, (x, y));
        let short_name: String = t.name.chars().take(14).collect();
        let stroke = if critical_set.contains(&t.id) {
            "#B91C1C"
        } else {
            "#3B6EF5"
        };
        svg_nodes.push_str(&format!(
            "<rect x=\"{x}\" y=\"{y}\" width=\"156\" height=\"36\" rx=\"6\" fill=\"var(--bg-surface)\" stroke=\"{stroke}\" stroke-width=\"1.5\"/><text x=\"{}\" y=\"{}\" font-size=\"11\" fill=\"var(--text-primary)\">{}</text>",
            x + 10,
            y + 22,
            esc(&short_name),
        ));
    }
    let mut svg_edges = String::new();
    for d in &data.deps {
        if let (Some(&(x1, y1)), Some(&(x2, y2))) =
            (node_pos.get(&d.predecessor_id), node_pos.get(&d.successor_id))
        {
            svg_edges.push_str(&format!(
                "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"var(--text-muted)\" stroke-width=\"1.5\"/>",
                x1 + 156,
                y1 + 18,
                x2,
                y2 + 18,
            ));
        }
    }
    let dag_rows = (data.tasks.len().clamp(1, 12).div_ceil(4)) as i32;
    let svg_h = (dag_rows * 68 + 20).max(160);
    let dag_svg = Html(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 780 {svg_h}\" class=\"dag-svg\">{svg_edges}{svg_nodes}</svg>"
    ));

    // 排班预览变更表
    let mut preview_body = String::new();
    if let Some(err) = &data.preview_error {
        preview_body.push_str(&crate::html::alert(err, "danger").0);
    } else if let Some(prev) = &data.preview {
        let rows: Vec<Vec<Html>> = prev
            .changes
            .iter()
            .map(|c| {
                let name = task_names
                    .get(&c.task_id)
                    .copied()
                    .unwrap_or("未知任务");
                let old_s = match (c.old_start, c.old_end) {
                    (Some(s), Some(e)) => format!("{} ~ {}", s.format("%m-%d %H:%M"), e.format("%H:%M")),
                    _ => "未排期".into(),
                };
                let new_s = match (c.new_start, c.new_end) {
                    (Some(s), Some(e)) => format!("{} ~ {}", s.format("%m-%d %H:%M"), e.format("%H:%M")),
                    _ => "—".into(),
                };
                vec![Html::text(name), Html::text(&old_s), Html::text(&new_s)]
            })
            .collect();
        preview_body.push_str(&data_table(&["任务", "原计划", "建议新计划"], &rows).0);
        if !prev.unscheduled.is_empty() {
            let mut u = String::from("<div class=\"stack-sm\" style=\"margin-top:8px\">");
            for (tid, reason) in &prev.unscheduled {
                let nm = task_names.get(tid).copied().unwrap_or("任务");
                u.push_str(&crate::html::alert(&format!("未排入「{nm}」：{reason}"), "warn").0);
            }
            u.push_str("</div>");
            preview_body.push_str(&u);
        }
    } else {
        preview_body.push_str("<p class=\"muted\">点击上方「预览排班」运行 utf8proj CPM + 15min 时间块装箱器</p>");
    }

    let main_html = Html(format!(
        "<div class=\"stack-md\">{}{}{}</div>",
        card("甘特时间表", Some("基于 utf8proj + 15 分钟 Slot Packer"), Some(&toolbar), &gantt_html).0,
        card("任务依赖 DAG 视图", Some("写入依赖时自动执行环检测"), None, &dag_svg).0,
        card("排班变更预览", Some("锁定块受保护，不会出现在变更中"), None, &Html(preview_body)).0,
    ));

    // —— 右栏：依赖编辑器 + 诊断码 + 日历与请假 ——
    let mut task_opts = String::new();
    for t in &data.tasks {
        task_opts.push_str(&select_option(&t.id.to_string(), &t.name, false).0);
    }
    let dep_form = Html(format!(
        r#"<form method="post" action="/web/deps" class="stack-sm">
  <div class="field"><label>前置任务</label><select name="predecessor_id" required>{task_opts}</select></div>
  <div class="field"><label>后置任务</label><select name="successor_id" required>{task_opts}</select></div>
  <div class="form-row">
    <select name="dep_type" style="width:90px"><option value="FS">FS</option><option value="SS">SS</option><option value="FF">FF</option><option value="SF">SF</option></select>
    <input type="number" name="lag_minutes" value="0" placeholder="滞后(分)" style="flex:1">
    <button type="submit" class="btn btn-primary btn-sm">添加依赖</button>
  </div>
</form>"#
    ));

    let mut diag_html = String::new();
    if let Some(prev) = &data.preview {
        if prev.diagnostics.is_empty() && prev.warnings.is_empty() {
            diag_html.push_str("<p class=\"text-ok\">无异常诊断码</p>");
        } else {
            for d in &prev.diagnostics {
                let variant = match d.severity {
                    DiagnosticSeverity::Error => "danger",
                    DiagnosticSeverity::Warning => "warn",
                    DiagnosticSeverity::Hint | DiagnosticSeverity::Info => "info",
                };
                diag_html.push_str(&format!(
                    "<div class=\"item-row\">{} <span>{}</span></div>",
                    badge(&d.code, variant).0,
                    esc(&d.message),
                ));
            }
            for w in &prev.warnings {
                diag_html.push_str(&crate::html::alert(w, "warn").0);
            }
        }
    } else {
        diag_html.push_str("<p class=\"muted\">运行预览后展示 L001–L004 等排班诊断码</p>");
    }

    let mut member_opts = String::new();
    for (m, u) in &data.members {
        let nm = u.as_ref().map(|x| x.name.as_str()).unwrap_or("成员");
        member_opts.push_str(&select_option(&m.id.to_string(), nm, false).0);
    }
    let cal_info = format!(
        "<p class=\"muted\">当前日历 {} 条 · 请假 {} 条</p><form method=\"post\" action=\"/web/leaves\" class=\"stack-sm\"><div class=\"field\"><label>请假成员</label><select name=\"member_id\" required>{member_opts}</select></div><div class=\"form-row\"><input type=\"date\" name=\"start\" required style=\"flex:1\"><input type=\"date\" name=\"end\" required style=\"flex:1\"></div><input type=\"text\" name=\"reason\" placeholder=\"原因（可选）\"><button type=\"submit\" class=\"btn btn-sm\">登记请假</button></form>",
        data.calendars.len(),
        data.leaves.len(),
    );

    let aside_html = Html(format!(
        "<div class=\"stack-md\">{}{}{}</div>",
        card("添加任务依赖", None, None, &dep_form).0,
        card("排班诊断（L001–L004）", None, None, &Html(format!("<div class=\"stack-sm\">{diag_html}</div>"))).0,
        card("成员容量与请假", None, None, &Html(cal_info)).0,
    ));

    (main_html, aside_html)
}
