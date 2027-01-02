//! `timeline` 视图：左=日/周时间轴（实心实际块 / 半透明计划块 / 灰底固定日程 / 多 lane / now 线 / 拖拽缩放），
//! 右=今日面板（运行中 / 今日任务并集 / 逾期三键 / 容量超载提示 / 双口径当日统计）。

use std::collections::HashMap;

use chrono::{NaiveDate, NaiveDateTime, Timelike};
use kejian_core::entities::{fixed_events, projects, tasks, time_entries};
use kejian_core::timeline_colors::{
    extract_inline_tags, format_hex_rgb, parse_hex_rgb, resolve_block_color, TimelineBlockKind,
    TimelineColorPrefs,
};
use kejian_core::timer::assign_lanes;
use uuid::Uuid;

use crate::html::{Html, badge, card, esc, fmt_duration_mins, fmt_duration_secs, kpi_card};
use crate::views::ShellCtx;

const PX_PER_HOUR: f64 = 48.0;

pub struct TimelineData {
    pub day: NaiveDate,
    pub entries: Vec<time_entries::Model>,
    pub tasks: Vec<tasks::Model>,
    pub fixed: Vec<fixed_events::Model>,
    pub projects: Vec<projects::Model>,
    pub color_prefs: TimelineColorPrefs,
    pub today_cumulative_secs: i64,
    pub today_wall_secs: i64,
    pub flash_error: Option<String>,
}

fn clamp_day_minutes(
    start_utc: NaiveDateTime,
    end_utc: NaiveDateTime,
    day: NaiveDate,
    tz_offset: chrono::FixedOffset,
) -> Option<(i32, i32)> {
    let day_start = day.and_hms_opt(0, 0, 0)? - tz_offset;
    let day_end = (day + chrono::Duration::days(1)).and_hms_opt(0, 0, 0)? - tz_offset;
    if end_utc <= day_start || start_utc >= day_end {
        return None;
    }
    let s_loc = start_utc.max(day_start) + tz_offset;
    let e_loc = end_utc.min(day_end) + tz_offset;
    let s_min = if s_loc.date() < day {
        0
    } else {
        (s_loc.hour() * 60 + s_loc.minute()) as i32
    };
    let e_min = if e_loc.date() > day {
        24 * 60
    } else {
        ((e_loc.hour() * 60 + e_loc.minute()) as i32)
            .max(s_min + 15)
            .min(24 * 60)
    };
    Some((s_min, (e_min - s_min).max(15)))
}

pub fn render(ctx: &ShellCtx, data: &TimelineData) -> (Html, Html) {
    let user_tz: chrono_tz::Tz = ctx.user.timezone.parse().unwrap_or(chrono_tz::UTC);
    let tz_offset = {
        use chrono::Offset;
        chrono::TimeZone::offset_from_utc_datetime(&user_tz, &ctx.now_utc.naive_utc()).fix()
    };
    let proj_meta: HashMap<Uuid, (&str, Option<u32>)> = data
        .projects
        .iter()
        .map(|p| (p.id, (p.name.as_str(), parse_hex_rgb(&p.color))))
        .collect();

    let now_naive = ctx.now_utc.naive_utc();
    let day_str = data.day.format("%Y-%m-%d").to_string();

    // 收集所有块用于 lane 归并（交叉块自动分 lane）
    #[derive(Clone)]
    struct BlockItem {
        id: String,
        kind: &'static str, // "time_entry" | "planned_task" | "fixed_event"
        title: String,
        start: NaiveDateTime,
        end: NaiveDateTime,
        start_min: i32,
        dur_min: i32,
        color_rgb: u32,
        draggable: bool,
        running: bool,
    }

    let mut blocks: Vec<BlockItem> = Vec::new();
    for e in &data.entries {
        let end = e.end_.unwrap_or(now_naive);
        if let Some((sm, dur)) = clamp_day_minutes(e.start, end, data.day, tz_offset) {
            let (pname, pcol) = e
                .project_id
                .and_then(|pid| proj_meta.get(&pid).copied())
                .unwrap_or(("无标题工时", None));
            let label = if e.description.trim().is_empty() {
                pname.to_string()
            } else {
                e.description.clone()
            };
            let tags = extract_inline_tags(&e.description);
            let override_rgb = e.color.as_deref().and_then(parse_hex_rgb);
            let color_rgb = resolve_block_color(
                &data.color_prefs,
                override_rgb,
                TimelineBlockKind::Actual,
                &tags,
                pcol,
            );
            blocks.push(BlockItem {
                id: e.id.to_string(),
                kind: "time_entry",
                title: label,
                start: e.start,
                end,
                start_min: sm,
                dur_min: dur,
                color_rgb,
                draggable: e.end_.is_some(),
                running: e.end_.is_none(),
            });
        }
    }
    for t in &data.tasks {
        if let (Some(ss), Some(se)) = (t.scheduled_start, t.scheduled_end)
            && let Some((sm, dur)) = clamp_day_minutes(ss.naive_utc(), se.naive_utc(), data.day, tz_offset)
        {
            let pcol = t
                .project_id
                .and_then(|pid| proj_meta.get(&pid).and_then(|x| x.1));
            let tags = extract_inline_tags(&t.name);
            let color_rgb = resolve_block_color(
                &data.color_prefs,
                None,
                TimelineBlockKind::Planned,
                &tags,
                pcol,
            );
            blocks.push(BlockItem {
                id: t.id.to_string(),
                kind: "planned_task",
                title: format!(
                    "{}{}",
                    if t.schedule_pinned { "🔒 " } else { "" },
                    t.name
                ),
                start: ss.naive_utc(),
                end: se.naive_utc(),
                start_min: sm,
                dur_min: dur,
                color_rgb,
                draggable: true,
                running: false,
            });
        }
    }
    for f in &data.fixed {
        if let Some((sm, dur)) = clamp_day_minutes(f.start.naive_utc(), f.end.naive_utc(), data.day, tz_offset)
        {
            let tags = extract_inline_tags(&f.title);
            let color_rgb = resolve_block_color(
                &data.color_prefs,
                None,
                TimelineBlockKind::Fixed,
                &tags,
                None,
            );
            blocks.push(BlockItem {
                id: f.id.to_string(),
                kind: "fixed_event",
                title: f.title.clone(),
                start: f.start.naive_utc(),
                end: f.end.naive_utc(),
                start_min: sm,
                dur_min: dur,
                color_rgb,
                draggable: false,
                running: false,
            });
        }
    }

    let intervals: Vec<(usize, NaiveDateTime, NaiveDateTime)> = blocks
        .iter()
        .enumerate()
        .map(|(idx, b)| (idx, b.start, b.end))
        .collect();
    let lanes = assign_lanes(&intervals);
    let max_lane = lanes.values().copied().max().unwrap_or(0) + 1;
    let lane_w = 100.0 / (max_lane as f64);

    let mut hours_html = String::new();
    for h in 0..24 {
        hours_html.push_str(&format!("<div class=\"timeline-hour-label\">{h:02}:00</div>"));
    }

    let mut blocks_html = String::new();
    for (idx, b) in blocks.iter().enumerate() {
        let lane = lanes.get(&idx).copied().unwrap_or(0);
        let top = (b.start_min as f64 / 60.0) * PX_PER_HOUR;
        let height = ((b.dur_min as f64 / 60.0) * PX_PER_HOUR).max(18.0);
        let left = lane as f64 * lane_w;
        let cls = match b.kind {
            "time_entry" if b.running => "tl-block tl-block-actual tl-block-running",
            "time_entry" => "tl-block tl-block-actual",
            "planned_task" => "tl-block tl-block-planned",
            _ => "tl-block tl-block-fixed",
        };
        let handle = if b.draggable {
            "<div class=\"tl-resize-handle\"></div>"
        } else {
            ""
        };
        let hex = format_hex_rgb(b.color_rgb);
        let r = (b.color_rgb >> 16) & 0xFF;
        let g = (b.color_rgb >> 8) & 0xFF;
        let bl = b.color_rgb & 0xFF;
        let color_style = match b.kind {
            "time_entry" => {
                let luma = 0.299 * (r as f32) + 0.587 * (g as f32) + 0.114 * (bl as f32);
                let fg = if luma > 175.0 { "#141A26" } else { "#FFFFFF" };
                format!("background:{hex};color:{fg};border-color:{hex}")
            }
            _ => format!(
                "background:rgba({r},{g},{bl},0.16);border-left:3px solid {hex}"
            ),
        };
        blocks_html.push_str(&format!(
            "<div class=\"{cls}\" style=\"top:{top:.1}px;height:{height:.1}px;left:calc({left:.2}% + 2px);width:calc({lane_w:.2}% - 4px);{color_style}\" data-draggable=\"{drag}\" data-kind=\"{kind}\" data-id=\"{id}\" data-org-id=\"{org}\" data-start-min=\"{sm}\" data-dur-min=\"{dm}\" title=\"{title}\"><strong>{title}</strong> <span style=\"opacity:.85\">{dur}</span>{handle}</div>",
            drag = if b.draggable { "true" } else { "false" },
            kind = b.kind,
            id = esc(&b.id),
            org = esc(&ctx.org_id().to_string()),
            sm = b.start_min,
            dm = b.dur_min,
            title = esc(&b.title),
            dur = esc(&fmt_duration_mins(i64::from(b.dur_min))),
        ));
    }

    let now_loc = now_naive + tz_offset;
    let now_line = if data.day == now_loc.date() {
        let nm = (now_loc.hour() * 60 + now_loc.minute()) as f64;
        let top = (nm / 60.0) * PX_PER_HOUR;
        format!("<div class=\"tl-now-line\" style=\"top:{top:.1}px\" title=\"当前时刻\"></div>")
    } else {
        String::new()
    };

    let flash_html = data
        .flash_error
        .as_deref()
        .map(|msg| {
            format!(
                "<div class=\"alert alert-danger\" style=\"margin-bottom:8px\">{}</div>",
                esc(msg)
            )
        })
        .unwrap_or_default();

    let board = Html(format!(
        r#"{flash_html}<div class="pill-strip" style="margin-bottom:8px">
  <span class="badge badge-accent">实际工时（实心）</span>
  <span class="badge badge-info">计划块（半透明·可拖拽）</span>
  <span class="badge">固定日程（灰底）</span>
  <span class="muted">并行泳道：{max_lane}</span>
  <span class="spacer"></span>
  <form method="post" action="/web/timers/start" class="inline-form">
    <input type="text" name="description" placeholder="开始新计时器或补录…" style="width:180px">
    <input type="hidden" name="auto_timer_present" value="1">
    <label class="muted" style="display:inline-flex;align-items:center;gap:4px;font-size:12px;cursor:pointer;white-space:nowrap">
      <input type="checkbox" name="auto_timer" value="1" checked onchange="var f=this.form;if(f){{var d=this.checked;f.start_time.disabled=d;f.end_time.disabled=d;}}"> 自动计时
    </label>
    <input type="hidden" name="date" value="{day_str}">
    <input type="time" name="start_time" title="非自动计时时的开始时间" style="width:82px" disabled>
    <input type="time" name="end_time" title="非自动计时时的结束时间" style="width:82px" disabled>
    <button type="submit" class="btn btn-primary btn-sm">▶ 添加</button>
  </form>
</div>
<div class="timeline-board">
  <div class="timeline-hours">{hours_html}</div>
  <div id="timeline-canvas" class="timeline-canvas" data-day="{day_str}">{now_line}{blocks_html}</div>
</div>"#
    ));

    let day_switcher = Html(format!(
        "<form method=\"get\" action=\"/web/timeline\" class=\"inline-form\"><input type=\"date\" name=\"day\" value=\"{}\" onchange=\"this.form.submit()\"></form>",
        esc(&day_str)
    ));
    let main_card = card(
        &format!("时间轴 · {day_str}"),
        Some("支持 15 分钟栅格拖拽移动与底部缩放（锁定后排班不会覆盖）"),
        Some(&day_switcher),
        &board,
    );

    let main_html = Html(format!("<div class=\"stack-md\">{}</div>", main_card.0));

    // —— 右栏：今日面板 ——
    let mut running_rows = String::new();
    if ctx.running_timers.is_empty() {
        running_rows.push_str("<p class=\"muted\">暂无运行中计时器</p>");
    } else {
        for e in &ctx.running_timers {
            let secs = (now_naive - e.start).num_seconds().max(0);
            let title = if e.description.is_empty() {
                "计时中"
            } else {
                &e.description
            };
            running_rows.push_str(&format!(
                "<div class=\"item-row\"><div class=\"item-main\"><div class=\"item-title\">{}</div><div class=\"item-meta\"><span>{}</span></div></div><form method=\"post\" action=\"/web/timers/{}/stop\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-sm btn-danger\">■ 停止</button></form></div>",
                esc(title),
                esc(&fmt_duration_secs(secs)),
                esc(&e.id.to_string()),
            ));
        }
    }

    // 今日任务并集 & 逾期任务
    let mut today_tasks = Vec::new();
    let mut overdue_tasks = Vec::new();
    let mut today_est_mins = 0i64;
    for t in &data.tasks {
        let st = t.status_enum();
        if matches!(
            st,
            kejian_core::TaskStatus::Done | kejian_core::TaskStatus::Dropped
        ) {
            continue;
        }
        let due_date = t.due_at.map(|d| d.naive_utc().date());
        let sched_date = t.scheduled_start.map(|d| d.naive_utc().date());
        if let Some(d) = due_date
            && d < data.day
        {
            overdue_tasks.push(t);
            continue;
        }
        if due_date == Some(data.day) || sched_date == Some(data.day) {
            today_est_mins += i64::from(t.estimate_minutes.unwrap_or(0));
            today_tasks.push(t);
        }
    }

    let capacity_mins = i64::from(ctx.org.default_daily_capacity_minutes.max(60));
    let overload_banner = if today_est_mins > capacity_mins {
        crate::html::alert(
            &format!(
                "超载提醒：今日预估 {} 超过日容量 {}",
                fmt_duration_mins(today_est_mins),
                fmt_duration_mins(capacity_mins)
            ),
            "warn",
        )
        .0
    } else {
        String::new()
    };

    let stats_html = Html(format!(
        "<div class=\"kpi-row\">{}{}{}</div>{overload_banner}",
        kpi_card(
            "任务累计时长",
            &fmt_duration_secs(data.today_cumulative_secs),
            Some("并行各自累计"),
        )
        .0,
        kpi_card(
            "去重墙钟时长",
            &fmt_duration_secs(data.today_wall_secs),
            Some("重叠仅计一次"),
        )
        .0,
        kpi_card(
            "今日预估 / 容量",
            &format!(
                "{} / {}",
                fmt_duration_mins(today_est_mins),
                fmt_duration_mins(capacity_mins)
            ),
            None,
        )
        .0,
    ));

    let mut today_list = String::new();
    if today_tasks.is_empty() {
        today_list.push_str("<p class=\"muted\">今日暂无排定或截止任务</p>");
    } else {
        for t in today_tasks {
            today_list.push_str(&format!(
                "<div class=\"item-row\"><div class=\"item-main\"><div class=\"item-title\"><a href=\"/web/tasks?selected={id}\">{name}</a></div><div class=\"item-meta\"><span>预估 {est}</span></div></div><div class=\"item-actions\"><form method=\"post\" action=\"/web/timers/start\" class=\"inline-form\"><input type=\"hidden\" name=\"task_id\" value=\"{id}\"><input type=\"hidden\" name=\"description\" value=\"{name}\"><button type=\"submit\" class=\"btn btn-sm\">▶</button></form><form method=\"post\" action=\"/web/tasks/{id}/status\" class=\"inline-form\"><input type=\"hidden\" name=\"status\" value=\"done\"><button type=\"submit\" class=\"btn btn-sm btn-ok\">✓</button></form></div></div>",
                id = esc(&t.id.to_string()),
                name = esc(&t.name),
                est = esc(&fmt_duration_mins(i64::from(t.estimate_minutes.unwrap_or(0)))),
            ));
        }
    }

    let mut overdue_list = String::new();
    if overdue_tasks.is_empty() {
        overdue_list.push_str("<p class=\"muted\">无逾期任务</p>");
    } else {
        for t in overdue_tasks {
            let tomorrow = (data.day + chrono::Duration::days(1))
                .format("%Y-%m-%d")
                .to_string();
            overdue_list.push_str(&format!(
                "<div class=\"item-row overdue\"><div class=\"item-main\"><div class=\"item-title\">{name}</div><div class=\"item-meta\"><span class=\"text-danger\">逾期</span></div></div><div class=\"item-actions\"><form method=\"post\" action=\"/web/tasks/{id}/reschedule\" class=\"inline-form\"><input type=\"hidden\" name=\"due_date\" value=\"{tomorrow}\"><button type=\"submit\" class=\"btn btn-sm\">改期</button></form><form method=\"post\" action=\"/web/tasks/{id}/status\" class=\"inline-form\"><input type=\"hidden\" name=\"status\" value=\"done\"><button type=\"submit\" class=\"btn btn-sm btn-ok\">完成</button></form><form method=\"post\" action=\"/web/tasks/{id}/status\" class=\"inline-form\"><input type=\"hidden\" name=\"status\" value=\"dropped\"><button type=\"submit\" class=\"btn btn-sm btn-danger\">放弃</button></form></div></div>",
                id = esc(&t.id.to_string()),
                name = esc(&t.name),
                tomorrow = esc(&tomorrow),
            ));
        }
    }

    let policy_badge = if ctx.org.allow_multiple_running_timers && ctx.org.allow_overlapping_entries
    {
        badge("并行模式", "ok")
    } else {
        badge("严格互斥", "warn")
    };

    let fixed_form = Html(format!(
        r#"<form method="post" action="/web/fixed-events" class="stack-sm">
  <input type="text" name="title" placeholder="会议 / 固定日程标题" required>
  <div class="form-row">
    <input type="date" name="date" value="{day_str}" required style="flex:1">
    <input type="time" name="start_time" value="10:00" required style="width:92px">
    <input type="time" name="end_time" value="11:00" required style="width:92px">
  </div>
  <button type="submit" class="btn btn-sm">添加固定日程</button>
</form>"#
    ));

    let aside_html = Html(format!(
        "<div class=\"stack-md\">{}{}{}{}{}</div>",
        card("今日统计", Some("双口径实时聚合"), Some(&policy_badge), &stats_html).0,
        card(
            "运行中计时器",
            None,
            None,
            &Html(format!("<div class=\"item-list\">{running_rows}</div>")),
        )
        .0,
        card(
            "今日任务并集",
            None,
            None,
            &Html(format!("<div class=\"item-list\">{today_list}</div>")),
        )
        .0,
        card(
            "逾期处理",
            Some("改期 / 完成 / 放弃"),
            None,
            &Html(format!("<div class=\"item-list\">{overdue_list}</div>")),
        )
        .0,
        card("快速固定日程", None, None, &fixed_form).0,
    ));

    (main_html, aside_html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use kejian_core::entities::{members, organizations, users};

    #[test]
    fn renders_safe_hex_colors_auto_contrast_and_escapes_html() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let now_utc = chrono::Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let org_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let member_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();

        let ctx = ShellCtx {
            user: users::Model {
                id: user_id,
                name: "Tester".into(),
                email: "t@example.com".into(),
                pending_email: None,
                email_verified_at: None,
                password: None,
                two_factor_secret: None,
                two_factor_recovery_codes: None,
                two_factor_confirmed_at: None,
                remember_token: None,
                is_placeholder: false,
                current_team_id: Some(org_id),
                profile_photo_path: None,
                timezone: "UTC".into(),
                week_start: "monday".into(),
                created_at: None,
                updated_at: None,
            },
            org: organizations::Model {
                id: org_id,
                user_id,
                name: "Org".into(),
                personal_team: true,
                billable_rate: None,
                currency: "CNY".into(),
                employees_can_see_billable_rates: false,
                employees_can_manage_tasks: true,
                prevent_overlapping_time_entries: false,
                breaks_enabled: true,
                number_format: "point-comma".into(),
                currency_format: "symbol-before".into(),
                date_format: "Y-m-d".into(),
                interval_format: "hours-minutes".into(),
                time_format: "24h".into(),
                created_at: None,
                updated_at: None,
                sync_seq: 0,
                sync_version: 1,
                deleted_at: None,
                last_modified_by: None,
                last_device_id: None,
                allow_overlapping_entries: true,
                allow_multiple_running_timers: true,
                default_daily_capacity_minutes: 480,
                workday_start: "09:00".into(),
                workday_end: "18:00".into(),
                workdays_mask: 31,
            },
            member: members::Model {
                id: member_id,
                organization_id: org_id,
                user_id,
                role: Some("owner".into()),
                billable_rate: None,
                created_at: None,
                updated_at: None,
                sync_seq: 0,
                sync_version: 1,
                deleted_at: None,
                last_modified_by: None,
                last_device_id: None,
            },
            memberships: vec![],
            perms: vec![],
            running_timers: vec![],
            open_conflict_count: 0,
            tab: crate::views::ViewTab::Timeline,
            flash: None,
            device_id: "test".into(),
            now_utc,
        };

        let mut color_prefs = TimelineColorPrefs::default();
        color_prefs.set_tag_color("开发", 0x0D9488);
        color_prefs.planned_color = 0x7C3AED;
        color_prefs.fixed_color = 0xE11D48;

        let entry = time_entries::Model {
            id: Uuid::new_v4(),
            description: "<script>alert(1)</script> #开发".into(),
            start: day.and_hms_opt(9, 0, 0).unwrap(),
            end_: Some(day.and_hms_opt(10, 0, 0).unwrap()),
            billable_rate: None,
            billable: true,
            type_: "work".into(),
            tags: serde_json::json!([]),
            user_id,
            member_id,
            is_imported: false,
            still_active_email_sent_at: None,
            created_at: None,
            updated_at: None,
            organization_id: org_id,
            project_id: Some(proj_id),
            client_id: None,
            task_id: None,
            color: Some("#FACC15".into()),
            sync_seq: 1,
            sync_version: 1,
            deleted_at: None,
            last_modified_by: None,
            last_device_id: None,
        };
        let planned = tasks::Model {
            id: Uuid::new_v4(),
            name: "PlannedTask".into(),
            project_id: None,
            organization_id: org_id,
            done_at: None,
            estimated_time: None,
            spent_time: 0,
            status: "todo".into(),
            due_at: None,
            scheduled_start: Some(chrono::Utc.with_ymd_and_hms(2026, 12, 28, 11, 0, 0).unwrap()),
            scheduled_end: Some(chrono::Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap()),
            schedule_pinned: false,
            estimate_minutes: Some(60),
            remaining_minutes: Some(60),
            priority: 100,
            assignee_id: None,
            parent_id: None,
            order_key: None,
            recurrence_rule: None,
            difficulty: "normal".into(),
            created_at: None,
            updated_at: None,
            sync_seq: 1,
            sync_version: 1,
            deleted_at: None,
            last_modified_by: None,
            last_device_id: None,
        };
        let fe = fixed_events::Model {
            id: Uuid::new_v4(),
            organization_id: org_id,
            title: "Standup".into(),
            start: chrono::Utc.with_ymd_and_hms(2026, 12, 28, 13, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2026, 12, 28, 13, 30, 0).unwrap(),
            member_id: None,
            category: Some("meeting".into()),
            created_at: None,
            updated_at: None,
            sync_seq: 1,
            sync_version: 1,
            deleted_at: None,
            last_modified_by: None,
            last_device_id: None,
        };

        let (main_html, _) = render(
            &ctx,
            &TimelineData {
                day,
                entries: vec![entry],
                tasks: vec![planned],
                fixed: vec![fe],
                projects: vec![],
                color_prefs,
                today_cumulative_secs: 3600,
                today_wall_secs: 3600,
                flash_error: None,
            },
        );
        let html = main_html.0;
        assert!(
            html.contains("background:#FACC15;color:#141A26;border-color:#FACC15"),
            "bright yellow block must pick dark ink: {html}"
        );
        assert!(
            html.contains("background:rgba(124,58,237,0.16);border-left:3px solid #7C3AED"),
            "planned task must render purple tint: {html}"
        );
        assert!(
            html.contains("background:rgba(225,29,72,0.16);border-left:3px solid #E11D48"),
            "fixed event must render rose tint: {html}"
        );
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }
}
