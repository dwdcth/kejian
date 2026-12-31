//! `.proj` DSL 文本导出（utf8proj 原生语法，自写序列化器）。
//!
//! 语法对齐 upstream `utf8proj-parser` native grammar（`grammar.pest`）：
//! - `project "名" { start: YYYY-MM-DD }`
//! - `calendar "org" { working_hours: HH:MM-HH:MM working_days: mon,tue,… }`
//! - `resource m_<hex> "名" { capacity: 0.89 }`
//! - `task t_<hex> "标题" { effort: 1.5h assign: m_<hex> priority: 700
//!    depends: t_<hex> FS +0.5h finish_no_later_than: 2026-02-01 }`
//!
//! 注意：
//! - 任务/资源 id 用 `t_`/`m_` + UUID simple（纯数字开头的裸 UUID 不是合法
//!   DSL identifier），与 builder 的键完全一致，可直接映射回业务 UUID。
//! - 工期/lag 只用 `h` 单位（`m` 单位在 upstream 两处解析实现里语义分裂：
//!   分钟 vs 月，避开）；`h` 支持小数（`0.25h`）。

use std::fmt::Write as _;

use chrono::NaiveDate;
use kejian_core::enums::{DepType, TaskStatus};

use crate::builder::{member_resource_id, task_key};
use crate::model::ScheduleRequest;

/// DSL 字符串转义（`"`/`\`/换行）。
fn escape_dsl_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// 分钟 → DSL 时长（小时小数，尾零裁剪；如 90 → `1.5h`，45 → `0.75h`）。
fn minutes_to_hours_dsl(minutes: i64) -> String {
    let hours = minutes as f64 / 60.0;
    let mut s = format!("{hours:.4}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    format!("{s}h")
}

/// 分钟数 → `HH:MM`。
fn minutes_hhmm(m: u16) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// 掩码位（bit0=周一 … bit6=周日）→ 星期缩写。
fn weekday_names(mask: u8) -> Vec<&'static str> {
    const NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, n)| *n)
        .collect()
}

/// 导出为 `.proj` DSL 文本（含全部任务、依赖、成员、日历；已完成任务以
/// 注释行保留线索，不进入求解语法——与 builder 的排除策略一致）。
pub fn export_proj(req: &ScheduleRequest) -> String {
    let mut out = String::with_capacity(4096);
    let _ = writeln!(
        out,
        "# 由 kejian-sched 导出（org {}，{} 生成参考时刻 {}）",
        req.org_id.simple(),
        req.timezone,
        req.now
    );
    let _ = writeln!(out, "# 任务 id 形如 t_<uuid-simple>，可映射回业务 UUID。");
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "project \"{}\" {{",
        escape_dsl_string(&req.org_name)
    );
    let _ = writeln!(out, "    start: {}", fmt_date(req.schedule_from));
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    let days = weekday_names(req.calendar.workdays_mask);
    let _ = writeln!(out, "calendar \"org\" {{");
    let _ = writeln!(
        out,
        "    working_hours: {}-{}",
        minutes_hhmm(req.calendar.workday_start),
        minutes_hhmm(req.calendar.workday_end)
    );
    let _ = writeln!(out, "    working_days: {}", days.join(","));
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    let span = req.calendar.workday_span_minutes().max(1) as f64;
    for m in &req.members {
        let capacity = (m.daily_capacity_minutes.max(0) as f64 / span) as f32;
        let _ = writeln!(
            out,
            "resource {} \"{}\" {{",
            member_resource_id(&m.member_id),
            escape_dsl_string(&m.name)
        );
        let _ = writeln!(out, "    capacity: {capacity:.3}");
        let _ = writeln!(out, "}}");
    }
    if !req.members.is_empty() {
        let _ = writeln!(out);
    }

    for t in &req.tasks {
        if matches!(t.status, TaskStatus::Done | TaskStatus::Dropped) {
            let _ = writeln!(
                out,
                "# 已{}：t_{}「{}」不参与排班",
                if t.status == TaskStatus::Done {
                    "完成"
                } else {
                    "放弃"
                },
                t.task_id.simple(),
                escape_dsl_string(&t.title)
            );
            continue;
        }
        let _ = writeln!(out, "task {} \"{}\" {{", task_key(&t.task_id), escape_dsl_string(&t.title));
        let _ = writeln!(
            out,
            "    effort: {}",
            minutes_to_hours_dsl(t.remaining_minutes().max(0) as i64)
        );
        if t.minutes_spent > 0 {
            let _ = writeln!(
                out,
                "    # 已记工时 {} 分钟（effort 为剩余量）",
                t.minutes_spent
            );
        }
        if let Some(a) = t.assignee {
            let _ = writeln!(out, "    assign: {}", member_resource_id(&a));
        }
        if t.priority != 500 {
            let _ = writeln!(out, "    priority: {}", t.priority.clamp(0, 1000));
        }
        if t.schedule_pinned {
            let _ = writeln!(out, "    # schedule_pinned（锁定块保护，重算不移动）");
            if let (Some(s), Some(e)) = (t.scheduled_start, t.scheduled_end) {
                let _ = writeln!(out, "    must_start_on: {}", fmt_date(s.date()));
                let _ = writeln!(out, "    # 锁定块：{s} .. {e}");
            }
        }
        if let Some(dl) = t.deadline {
            let _ = writeln!(out, "    finish_no_later_than: {}", fmt_date(dl));
        }
        if !t.deps.is_empty() {
            let deps: Vec<String> = t
                .deps
                .iter()
                .map(|d| {
                    let mut s = task_key(&d.predecessor_id);
                    match d.dep_type {
                        DepType::Fs => {} // FS 为默认，省略类型标注
                        DepType::Ss => s.push_str(" SS"),
                        DepType::Ff => s.push_str(" FF"),
                        DepType::Sf => s.push_str(" SF"),
                    }
                    if d.lag_minutes != 0 {
                        if d.lag_minutes > 0 {
                            let _ = write!(
                                s,
                                " +{}",
                                minutes_to_hours_dsl(d.lag_minutes as i64)
                            );
                        } else {
                            let _ = write!(
                                s,
                                " -{}",
                                minutes_to_hours_dsl((-d.lag_minutes) as i64)
                            );
                        }
                    }
                    s
                })
                .collect();
            let _ = writeln!(out, "    depends: {}", deps.join(", "));
        }
        let _ = writeln!(out, "}}");
        let _ = writeln!(out);
    }

    if !req.leaves.is_empty() || !req.fixed_events.is_empty() {
        let _ = writeln!(out, "# 请假与固定日程由 kejian Slot Packer 消费（DSL 无成员级日历表达）：");
        for lv in &req.leaves {
            let _ = writeln!(
                out,
                "#   leave m_{} {} .. {}{}",
                lv.member_id.simple(),
                lv.start,
                lv.end,
                lv.reason
                    .as_ref()
                    .map(|r| format!("（{r}）"))
                    .unwrap_or_default()
            );
        }
        for ev in &req.fixed_events {
            let who = ev
                .member_id
                .map(|m| format!("m_{}", m.simple()))
                .unwrap_or_else(|| "全员".into());
            let _ = writeln!(
                out,
                "#   fixed[{who}] \"{}\" {} .. {}",
                escape_dsl_string(&ev.title),
                ev.start,
                ev.end
            );
        }
    }

    out
}

fn fmt_date(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}
