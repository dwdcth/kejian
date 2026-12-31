//! QuickCapture Short Syntax 解析器（SPEC §6 顶栏全局快速录入 + D13 笔记
//! 任务行复用 + Super Productivity 风格快捷语法）。
//!
//! 语法（支持空白及中文标点分隔，标记符兼容中文全角标点 `＃＋！＠` 与全角冒号/
//! 连接号/波浪号）：
//! - `#tag` / `＃标签`：标签（可多个）；
//! - `+项目` / `＋项目`：项目名（支持中文逗号后直接书写，如 `编程，#rust +重构`）；
//! - `30m` / `1h` / `1h30m` / `1.5h` / `t30m` / `~30m` / `1:30`：估时（分钟）；
//! - `30m/1h` / `t30m/2h` / `~30m/1h`：已用/估时（Super Productivity 风格）；
//! - `p1` / `p2` / `p3` / `!1` / `!2` / `!3` / `!高` / `!中` / `!低` / `!!!` / `!!`：优先级（忽略 `p4`）；
//! - `^日期` / `!日期`：硬截止日期（如 `^周五` / `!月底`，自动避开 `^t_` / `^e_` 锚点）；
//! - `*每天` / `*工作日` / `*每周` / `*每周一三五` / `*每月` / `*每月1号`：重复规则（兼容 `@每天` / `@daily`）；
//! - `^top` / `!top` / `^置顶` / `!置顶`：置顶添加到清单顶部；
//! - ` // 备注正文` / ` :: 备注正文`：行内附加笔记（分隔符前须为空白，不误切 URL）；
//! - `@自然语言时间`（基于 `whichtime-sys`）：`@16:00` / `@今天` / `@明天下午3点` /
//!   `@下午2点到4点` / `@3天后` / `@半小时后` / `@下周三` / `@月底` / `@tomorrow 3pm` /
//!   `@2pm to 4pm` / `@14:00-15:30` / `@现在`；
//! - `@time HH:MM-HH:MM` / `@time YYYY-MM-DD HH:MM-HH:MM` / `@time @45m`：D13 兼容工时区间。

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveTime, TimeZone, Timelike, Utc,
};
use serde::{Deserialize, Serialize};

use crate::contracts::{NoteDirectiveText, TimeRange};

/// 解析上下文（"今天"与当前时刻参数化，便于测试）。
#[derive(Clone, Copy, Debug)]
pub struct ParseContext {
    /// "今天"（本地日期）。
    pub today: NaiveDate,
    /// 当前时刻（`@time @45m` 与相对自然语言时间的锚点）。
    pub now: DateTime<Utc>,
    /// 本地时区固定偏移（HH:MM 墙钟 → UTC 换算；东八区 =
    /// `FixedOffset::east_opt(8 * 3600)`）。
    pub tz: FixedOffset,
}

impl ParseContext {
    pub fn new(today: NaiveDate, now: DateTime<Utc>, tz: FixedOffset) -> Self {
        Self { today, now, tz }
    }

    /// UTC 上下文（`now` 取当前真实时刻）。
    pub fn utc(today: NaiveDate) -> Self {
        Self {
            today,
            now: Utc::now(),
            tz: FixedOffset::east_opt(0).expect("零偏移恒有效"),
        }
    }
}

/// 富快捷语法解析结果（向后兼容 [`NoteDirectiveText`]，并补充 Super Productivity 扩展字段）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuickParseResult {
    pub directive: NoteDirectiveText,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub scheduled_time: Option<NaiveTime>,
    pub is_now: bool,
    pub spent_minutes: Option<i32>,
    pub priority: Option<i32>,
    pub recurrence_rule: Option<String>,
    pub nl_time_label: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub add_to_top: bool,
}

/// 拆分任务行尾的附加笔记（支持空白后的 `//`、`::`、`：：` 等分隔符，绝不误切 URL `https://` 或时间 `16:00`）。
pub fn split_inline_note(text: &str) -> (&str, Option<String>) {
    let mut prev: Option<char> = None;
    for (idx, ch) in text.char_indices() {
        if prev.is_some_and(char::is_whitespace) {
            let rest = &text[idx..];
            for sep in ["//", "::", "：：", ":：", "：:"] {
                if let Some(rhs) = rest.strip_prefix(sep) {
                    let note = rhs.trim();
                    return (
                        &text[..idx],
                        (!note.is_empty()).then(|| note.to_string()),
                    );
                }
            }
        }
        prev = Some(ch);
    }
    (text, None)
}

/// 全角 → 半角归一（标记符、冒号、连接号）。
fn normalize_ascii(c: char) -> char {
    match c {
        '＃' => '#',
        '＋' => '+',
        '！' => '!',
        '＠' => '@',
        '＾' => '^',
        '～' => '~',
        '＊' => '*',
        '：' => ':',
        '－' | '—' | '–' => '-',
        other => other,
    }
}

fn normalize_token(token: &str) -> String {
    token.chars().map(normalize_ascii).collect()
}

fn is_fullwidth_marker(c: char) -> bool {
    matches!(c, '＃' | '＋' | '＠' | '！' | '＾' | '～' | '＊')
}

fn is_marker_char(c: char) -> bool {
    matches!(
        c,
        '#' | '＃' | '+' | '＋' | '@' | '＠' | '!' | '！' | '^' | '＾' | '~' | '～' | '*' | '＊'
    )
}

fn is_boundary_before_marker(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ',' | '，' | '、' | '；' | ';' | '（' | '(' | '【' | '[' | '{'
        )
}

fn is_tag_or_proj_terminator(c: char) -> bool {
    c.is_whitespace()
        || is_marker_char(c)
        || matches!(
            c,
            ',' | '，' | '。' | '；' | ';' | '、' | '）' | ')' | '】' | ']' | '}'
        )
}

/// 估时 token：`30m` / `1h` / `1h30m` / `1.5h` / `t30m` / `1:30`（分钟）。
/// 裸数字、带连接号的时间区间、非法字符均不识别。
pub fn parse_duration(token: &str) -> Option<i32> {
    let raw = normalize_token(token).to_ascii_lowercase();
    let t = raw.strip_prefix('t').unwrap_or(&raw);
    if t.is_empty()
        || !t
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':' || c == 'h' || c == 'm' || c == '.')
    {
        return None;
    }
    const MAX_DURATION_MINUTES: i64 = 60 * 24 * 365;
    // 1:30 形态（H:MM）。
    if let Some((h, m)) = t.split_once(':') {
        if h.is_empty() || m.len() != 2 || h.contains('.') || m.contains('.') {
            return None;
        }
        let h: i64 = h.parse().ok()?;
        let m: i64 = m.parse().ok()?;
        if !(0..=59).contains(&m) {
            return None;
        }
        let total = h.checked_mul(60)?.checked_add(m)?;
        return (0..=MAX_DURATION_MINUTES)
            .contains(&total)
            .then_some(total as i32);
    }
    // h/m 组合或小数形态（如 1.5h / 0.5h，必须至少出现一个单位，且无残留裸数字）。
    let mut minutes: i64 = 0;
    let mut number = String::new();
    let mut seen_unit = false;
    for c in t.chars() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
        } else if c == 'h' && !number.is_empty() {
            let add = if number.contains('.') {
                let hrs: f64 = number.parse().ok()?;
                let mins_f = hrs * 60.0;
                if !mins_f.is_finite() || mins_f < 0.0 || mins_f > MAX_DURATION_MINUTES as f64 {
                    return None;
                }
                mins_f.round() as i64
            } else {
                number.parse::<i64>().ok()?.checked_mul(60)?
            };
            minutes = minutes.checked_add(add)?;
            if minutes > MAX_DURATION_MINUTES {
                return None;
            }
            number.clear();
            seen_unit = true;
        } else if c == 'm' && !number.is_empty() {
            let add = if number.contains('.') {
                let ms: f64 = number.parse().ok()?;
                if !ms.is_finite() || ms < 0.0 || ms > MAX_DURATION_MINUTES as f64 {
                    return None;
                }
                ms.round() as i64
            } else {
                number.parse::<i64>().ok()?
            };
            minutes = minutes.checked_add(add)?;
            if minutes > MAX_DURATION_MINUTES {
                return None;
            }
            number.clear();
            seen_unit = true;
        } else {
            return None;
        }
    }
    if !number.is_empty() || !seen_unit || minutes > MAX_DURATION_MINUTES {
        return None;
    }
    Some(minutes as i32)
}

/// 日期词：`今天|明天|后天|YYYY-MM-DD|周X|星期X|礼拜X`。
pub fn parse_date_word(word: &str, today: NaiveDate) -> Option<NaiveDate> {
    let w = word.trim();
    match w {
        "今天" | "今日" => return Some(today),
        "明天" | "明日" => return Some(today + Duration::days(1)),
        "后天" => return Some(today + Duration::days(2)),
        _ => {}
    }
    if let Some(d) = parse_iso_date(w) {
        return Some(d);
    }
    let day = w
        .strip_prefix("周")
        .or_else(|| w.strip_prefix("星期"))
        .or_else(|| w.strip_prefix("礼拜"))?;
    let target = weekday_from_zh(day)?;
    let today_idx = today.weekday().num_days_from_monday() as i32; // 0=周一
    let delta = (target - today_idx + 7) % 7;
    Some(today + Duration::days(delta as i64))
}

fn weekday_from_zh(day: &str) -> Option<i32> {
    Some(match day {
        "一" | "1" | "壹" => 0,
        "二" | "2" | "贰" => 1,
        "三" | "3" | "叁" => 2,
        "四" | "4" | "肆" => 3,
        "五" | "5" | "伍" => 4,
        "六" | "6" | "陆" => 5,
        "日" | "天" | "7" | "七" | "柒" => 6,
        _ => return None,
    })
}

fn parse_iso_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let (h, m) = s.split_once(':')?;
    if h.is_empty() || m.len() != 2 {
        return None;
    }
    NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, 0)
}

/// `HH:MM-HH:MM` → 起止墙钟。
fn parse_time_pair(spec: &str) -> Option<(NaiveTime, NaiveTime)> {
    let normalized = normalize_token(spec);
    let (start_s, end_s) = normalized.split_once('-')?;
    Some((parse_hhmm(start_s)?, parse_hhmm(end_s)?))
}

fn local_dt_to_utc(date: NaiveDate, time: NaiveTime, tz: FixedOffset) -> DateTime<Utc> {
    let dt = date
        .and_hms_opt(time.hour(), time.minute(), time.second())
        .expect("合法本地时间");
    Utc.from_utc_datetime(&(dt - tz))
}

/// 本地墙钟区间 → UTC。结束 ≤ 开始按跨天（结束 +1 天）。
fn local_range_to_utc(
    date: NaiveDate,
    start: NaiveTime,
    end: NaiveTime,
    tz: FixedOffset,
) -> TimeRange {
    let start_dt = date
        .and_hms_opt(start.hour(), start.minute(), 0)
        .expect("parse_hhmm 已限定合法时分");
    let mut end_dt = date
        .and_hms_opt(end.hour(), end.minute(), 0)
        .expect("parse_hhmm 已限定合法时分");
    if end_dt <= start_dt {
        end_dt += Duration::days(1);
    }
    TimeRange {
        start: Utc.from_utc_datetime(&(start_dt - tz)),
        end: Utc.from_utc_datetime(&(end_dt - tz)),
    }
}

fn local_range_dates_to_utc(
    start_date: NaiveDate,
    start: NaiveTime,
    end_date: NaiveDate,
    end: NaiveTime,
    tz: FixedOffset,
) -> TimeRange {
    let start_dt = start_date
        .and_hms_opt(start.hour(), start.minute(), 0)
        .expect("合法起始时刻");
    let mut end_dt = end_date
        .and_hms_opt(end.hour(), end.minute(), 0)
        .expect("合法结束时刻");
    if end_dt <= start_dt {
        end_dt += Duration::days(1);
    }
    TimeRange {
        start: Utc.from_utc_datetime(&(start_dt - tz)),
        end: Utc.from_utc_datetime(&(end_dt - tz)),
    }
}

/// 相对时长区间（`@45m`）：now 锚定。
fn relative_range(minutes: i32, now: DateTime<Utc>) -> TimeRange {
    TimeRange {
        start: now,
        end: now + Duration::minutes(minutes as i64),
    }
}

fn parse_recurrence_prefix(tail: &str) -> Option<(String, usize)> {
    let lower = tail.to_ascii_lowercase();
    let end_if_boundary = |byte_len: usize| -> bool {
        tail.get(byte_len..)
            .and_then(|rest| rest.chars().next())
            .is_none_or(is_tag_or_proj_terminator)
    };

    for (kw, rule) in [
        ("每天", "daily"),
        ("每日", "daily"),
        ("工作日", "weekdays"),
        ("every day", "daily"),
        ("everyday", "daily"),
        ("every weekday", "weekdays"),
        ("weekdays", "weekdays"),
        ("daily", "daily"),
        ("weekly", "weekly:1"),
        ("monthly", "monthly:1"),
    ] {
        let matched_len = if kw.is_ascii() {
            lower.starts_with(kw).then_some(kw.len())
        } else {
            tail.starts_with(kw).then_some(kw.len())
        };
        if let Some(len) = matched_len
            && end_if_boundary(len)
        {
            return Some((rule.to_string(), len));
        }
    }

    // @每周一三五 / @每周一、三、五 / @每周五
    if let Some(rest) = tail.strip_prefix("每周") {
        let mut consumed = "每周".len();
        let mut days: Vec<u8> = Vec::new();
        for ch in rest.chars() {
            if is_tag_or_proj_terminator(ch) {
                if ch == '、' || ch == ',' || ch == '，' {
                    // 若逗号后紧跟另一个星期字符，继续消费
                    let next_after = &rest[consumed - "每周".len() + ch.len_utf8()..];
                    if next_after
                        .chars()
                        .next()
                        .is_some_and(|nc| matches!(nc, '一' | '二' | '三' | '四' | '五' | '六' | '日' | '天' | '1'..='7'))
                    {
                        consumed += ch.len_utf8();
                        continue;
                    }
                }
                break;
            }
            let day_num = match ch {
                '一' | '1' => Some(1u8),
                '二' | '2' => Some(2),
                '三' | '3' => Some(3),
                '四' | '4' => Some(4),
                '五' | '5' => Some(5),
                '六' | '6' => Some(6),
                '日' | '天' | '七' | '7' => Some(7),
                '和' | '与' | '及' | '·' => None,
                _ => {
                    days.clear();
                    break;
                }
            };
            if let Some(d) = day_num
                && !days.contains(&d)
            {
                days.push(d);
            }
            consumed += ch.len_utf8();
        }
        if !days.is_empty() && end_if_boundary(consumed) {
            days.sort_unstable();
            let joined = days
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(",");
            return Some((format!("weekly:{joined}"), consumed));
        }
    }

    // @每月1号 / @每月15日
    if let Some(rest) = tail.strip_prefix("每月") {
        let mut digits = String::new();
        let mut consumed = "每月".len();
        for ch in rest.chars() {
            if ch.is_ascii_digit() {
                digits.push(ch);
                consumed += ch.len_utf8();
            } else if ch == '号' || ch == '號' || ch == '日' {
                consumed += ch.len_utf8();
                break;
            } else {
                break;
            }
        }
        if let Ok(day) = digits.parse::<u32>()
            && (1..=31).contains(&day)
            && end_if_boundary(consumed)
        {
            return Some((format!("monthly:{day}"), consumed));
        }
    }

    if tail.starts_with("每周") && end_if_boundary("每周".len()) {
        return Some(("weekly:1".to_string(), "每周".len()));
    }
    if tail.starts_with("每月") && end_if_boundary("每月".len()) {
        return Some(("monthly:1".to_string(), "每月".len()));
    }

    // @every monday / @every friday
    if lower.starts_with("every ") {
        let after = &lower["every ".len()..];
        for (wd, num) in [
            ("monday", 1),
            ("mon", 1),
            ("tuesday", 2),
            ("tue", 2),
            ("wednesday", 3),
            ("wed", 3),
            ("thursday", 4),
            ("thu", 4),
            ("friday", 5),
            ("fri", 5),
            ("saturday", 6),
            ("sat", 6),
            ("sunday", 7),
            ("sun", 7),
        ] {
            if after.starts_with(wd) && end_if_boundary("every ".len() + wd.len()) {
                return Some((format!("weekly:{num}"), "every ".len() + wd.len()));
            }
        }
    }

    None
}

fn scan_at_time_suffix(tail_after_at: &str, date_hint: &mut Option<NaiveDate>, ctx: &ParseContext) -> Option<(TimeRange, usize)> {
    let lower = tail_after_at.to_ascii_lowercase();
    if !lower.starts_with("time") {
        return None;
    }
    let after_time = &tail_after_at[4..];
    // 形态 A：粘连形态 @time09:00-10:00 / @time@45m
    if let Some(first_ch) = after_time.chars().next()
        && !first_ch.is_whitespace()
    {
        let tok_len = after_time
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, _)| i)
            .unwrap_or(after_time.len());
        let glued = &after_time[..tok_len];
        let base_date = date_hint.unwrap_or(ctx.today);
        if let Some((s, e)) = parse_time_pair(glued) {
            return Some((local_range_to_utc(base_date, s, e, ctx.tz), 4 + tok_len));
        }
        let dur_s = glued.strip_prefix('@').or_else(|| glued.strip_prefix('＠')).unwrap_or(glued);
        if let Some(mins) = parse_duration(dur_s) {
            return Some((relative_range(mins, ctx.now), 4 + tok_len));
        }
        return None;
    }

    // 形态 B：独立 @time token，前瞻 1~2 个空白分隔词
    let ws1_len = after_time.len() - after_time.trim_start().len();
    let rest1 = &after_time[ws1_len..];
    if rest1.is_empty() {
        return None;
    }
    let tok1_len = rest1
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(rest1.len());
    let tok1 = normalize_token(&rest1[..tok1_len]);

    // 1. YYYY-MM-DD HH:MM-HH:MM
    if let Some(d) = parse_iso_date(&tok1) {
        let after_tok1 = &rest1[tok1_len..];
        let ws2_len = after_tok1.len() - after_tok1.trim_start().len();
        let rest2 = &after_tok1[ws2_len..];
        let tok2_len = rest2
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, _)| i)
            .unwrap_or(rest2.len());
        if tok2_len > 0 {
            let tok2 = normalize_token(&rest2[..tok2_len]);
            if let Some((s, e)) = parse_time_pair(&tok2) {
                *date_hint = Some(d);
                return Some((
                    local_range_to_utc(d, s, e, ctx.tz),
                    4 + ws1_len + tok1_len + ws2_len + tok2_len,
                ));
            }
        }
    }

    // 2. HH:MM-HH:MM
    if let Some((s, e)) = parse_time_pair(&tok1) {
        let base_date = date_hint.unwrap_or(ctx.today);
        return Some((
            local_range_to_utc(base_date, s, e, ctx.tz),
            4 + ws1_len + tok1_len,
        ));
    }

    // 3. [@]duration
    let candidate = tok1.strip_prefix('@').unwrap_or(&tok1);
    if let Some(mins) = parse_duration(candidate) {
        return Some((relative_range(mins, ctx.now), 4 + ws1_len + tok1_len));
    }

    None
}

/// 内部扫描出的语法标记片段（供 `parse_rich` 与 `strip_project_and_time_for_entry` 共用）。
enum SpanKind {
    Tag,
    Project,
    Time,
    Deadline,
}

fn parse_internal(text: &str, ctx: &ParseContext, strip_mask: Option<&mut Vec<(usize, usize, SpanKind)>>) -> QuickParseResult {
    let mut res = QuickParseResult::default();
    let (body, inline_note) = split_inline_note(text);
    res.note = inline_note;
    let mut title_parts: Vec<String> = Vec::new();
    let mut date_hint: Option<NaiveDate> = None;
    let mut spans: Vec<(usize, usize, SpanKind)> = Vec::new();

    let mut pos = 0usize;
    let bytes_len = body.len();
    let text = body;

    while pos < bytes_len {
        let ch = text[pos..].chars().next().unwrap();
        if ch.is_whitespace() {
            pos += ch.len_utf8();
            continue;
        }

        let prev_char = text[..pos].chars().next_back();
        let prev_is_boundary = pos == 0
            || prev_char.is_some_and(is_boundary_before_marker)
            || (is_fullwidth_marker(ch)
                && prev_char.is_some_and(|pc| {
                    !pc.is_ascii_alphanumeric() && normalize_ascii(pc) != normalize_ascii(ch)
                }));

        if prev_is_boundary && is_marker_char(ch) {
            let marker = normalize_ascii(ch);
            let after_marker = pos + ch.len_utf8();
            let tail = &text[after_marker..];

            match marker {
                '#' => {
                    let tok_len = tail
                        .char_indices()
                        .find(|(_, c)| is_tag_or_proj_terminator(*c))
                        .map(|(i, _)| i)
                        .unwrap_or(tail.len());
                    let tok = &tail[..tok_len];
                    if tok_len > 0 && !tok.chars().all(|c| c.is_ascii_digit()) {
                        let tag = tok.to_string();
                        res.directive.tags.push(tag);
                        spans.push((pos, after_marker + tok_len, SpanKind::Tag));
                        pos = after_marker + tok_len;
                        continue;
                    }
                }
                '+' => {
                    let tok_len = tail
                        .char_indices()
                        .find(|(_, c)| is_tag_or_proj_terminator(*c))
                        .map(|(i, _)| i)
                        .unwrap_or(tail.len());
                    let tok = &tail[..tok_len];
                    if tok_len > 0
                        && !tail.starts_with('+')
                        && !tail.starts_with('＋')
                        && !tok.chars().all(|c| c.is_ascii_digit())
                    {
                        let proj = tok.to_string();
                        res.directive.project = Some(proj);
                        spans.push((pos, after_marker + tok_len, SpanKind::Project));
                        pos = after_marker + tok_len;
                        continue;
                    }
                }
                '!' => {
                    let mut excl_count = 1usize;
                    let mut end_excl = after_marker;
                    while end_excl < bytes_len
                        && let Some(nc) = text[end_excl..].chars().next()
                        && matches!(nc, '!' | '！')
                    {
                        excl_count += 1;
                        end_excl += nc.len_utf8();
                    }
                    let next_is_term = text[end_excl..]
                        .chars()
                        .next()
                        .is_none_or(is_tag_or_proj_terminator);
                    if excl_count == 3 && next_is_term {
                        res.priority = Some(900);
                        pos = end_excl;
                        continue;
                    }
                    if excl_count == 2 && next_is_term {
                        res.priority = Some(650);
                        pos = end_excl;
                        continue;
                    }
                    if excl_count == 1 {
                        let tok_len = tail
                            .char_indices()
                            .find(|(_, c)| is_tag_or_proj_terminator(*c))
                            .map(|(i, _)| i)
                            .unwrap_or(tail.len());
                        if tok_len > 0 {
                            let norm = normalize_token(&tail[..tok_len]);
                            let lower = norm.to_ascii_lowercase();
                            match lower.as_str() {
                                "1" | "高" | "高优" | "high" | "h" => {
                                    res.priority = Some(900);
                                    pos = after_marker + tok_len;
                                    continue;
                                }
                                "2" | "中" | "中优" | "med" | "medium" | "m" => {
                                    res.priority = Some(650);
                                    pos = after_marker + tok_len;
                                    continue;
                                }
                                "3" | "低" | "低优" | "low" | "l" => {
                                    res.priority = Some(350);
                                    pos = after_marker + tok_len;
                                    continue;
                                }
                                "top" | "置顶" => {
                                    res.add_to_top = true;
                                    pos = after_marker + tok_len;
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        if let Some(nl) = crate::nl_time::parse_nl_at_prefix(tail, ctx) {
                            res.directive.deadline = Some(nl.date);
                            spans.push((pos, after_marker + nl.end_byte, SpanKind::Deadline));
                            pos = after_marker + nl.end_byte;
                            continue;
                        }
                        if tok_len > 0 {
                            let norm = normalize_token(&tail[..tok_len]);
                            if let Some(d) = parse_date_word(&norm, ctx.today) {
                                res.directive.deadline = Some(d);
                                spans.push((pos, after_marker + tok_len, SpanKind::Deadline));
                                pos = after_marker + tok_len;
                                continue;
                            }
                        }
                    }
                }
                '^' => {
                    // 避开 D13 锚点 ^t_xxx / ^e_xxx
                    if !tail.starts_with("t_") && !tail.starts_with("e_") {
                        let tok_len = tail
                            .char_indices()
                            .find(|(_, c)| is_tag_or_proj_terminator(*c))
                            .map(|(i, _)| i)
                            .unwrap_or(tail.len());
                        if tok_len > 0 {
                            let norm = normalize_token(&tail[..tok_len]);
                            let lower = norm.to_ascii_lowercase();
                            if matches!(lower.as_str(), "top" | "置顶") {
                                res.add_to_top = true;
                                pos = after_marker + tok_len;
                                continue;
                            }
                        }
                        if !tail.starts_with(char::is_whitespace)
                            && let Some(nl) = crate::nl_time::parse_nl_at_prefix(tail, ctx)
                        {
                            res.directive.deadline = Some(nl.date);
                            spans.push((pos, after_marker + nl.end_byte, SpanKind::Deadline));
                            pos = after_marker + nl.end_byte;
                            continue;
                        }
                        if tok_len > 0 {
                            let norm = normalize_token(&tail[..tok_len]);
                            if let Some(d) = parse_date_word(&norm, ctx.today) {
                                res.directive.deadline = Some(d);
                                spans.push((pos, after_marker + tok_len, SpanKind::Deadline));
                                pos = after_marker + tok_len;
                                continue;
                            }
                        }
                    }
                }
                '~' => {
                    let tok_len = tail
                        .char_indices()
                        .find(|(_, c)| is_tag_or_proj_terminator(*c))
                        .map(|(i, _)| i)
                        .unwrap_or(tail.len());
                    if tok_len > 0 {
                        let norm = normalize_token(&tail[..tok_len]);
                        if let Some((a, b)) = norm.split_once('/')
                            && !a.is_empty()
                            && !b.is_empty()
                            && let (Some(spent), Some(est)) = (parse_duration(a), parse_duration(b))
                        {
                            res.spent_minutes = Some(spent);
                            res.directive.estimate_minutes = Some(est);
                            pos = after_marker + tok_len;
                            continue;
                        }
                        if let Some(mins) = parse_duration(&norm) {
                            res.directive.estimate_minutes = Some(mins);
                            pos = after_marker + tok_len;
                            continue;
                        }
                    }
                }
                '*' => {
                    if let Some((rule, consumed)) = parse_recurrence_prefix(tail) {
                        res.recurrence_rule = Some(rule);
                        spans.push((pos, after_marker + consumed, SpanKind::Time));
                        pos = after_marker + consumed;
                        continue;
                    }
                }
                '@' => {
                    // 1. D13 兼容 @time ...
                    if let Some((range, consumed)) = scan_at_time_suffix(tail, &mut date_hint, ctx) {
                        res.directive.time = Some(range);
                        spans.push((pos, after_marker + consumed, SpanKind::Time));
                        pos = after_marker + consumed;
                        continue;
                    }
                    // 2. 重复规则 @每天 / @工作日 / @每周一三五 / @daily / @every friday
                    if let Some((rule, consumed)) = parse_recurrence_prefix(tail) {
                        res.recurrence_rule = Some(rule);
                        spans.push((pos, after_marker + consumed, SpanKind::Time));
                        pos = after_marker + consumed;
                        continue;
                    }
                    // 3. whichtime-sys 自然语言时间（含中英文日期、时刻、相对偏移与区间）
                    if !tail.starts_with(char::is_whitespace)
                        && let Some(nl) = crate::nl_time::parse_nl_at_prefix(tail, ctx)
                    {
                        if nl.is_now {
                            res.is_now = true;
                            res.directive.date = Some(nl.date);
                            res.scheduled_time = nl.start_time;
                            res.scheduled_at = Some(ctx.now);
                            date_hint = Some(nl.date);
                        } else if let (Some(st), Some(et)) = (nl.start_time, nl.end_time) {
                            let start_date = if nl.has_explicit_date {
                                nl.date
                            } else {
                                date_hint.unwrap_or(nl.date)
                            };
                            let day_span = nl
                                .end_date
                                .map(|ed| (ed - nl.date).num_days())
                                .unwrap_or(0);
                            let end_date = start_date + Duration::days(day_span);
                            res.directive.date = Some(start_date);
                            res.directive.time =
                                Some(local_range_dates_to_utc(start_date, st, end_date, et, ctx.tz));
                            res.scheduled_time = Some(st);
                            date_hint = Some(start_date);
                        } else if nl.has_explicit_time
                            && let Some(st) = nl.start_time
                        {
                            let base_date = if nl.has_explicit_date {
                                nl.date
                            } else {
                                date_hint.unwrap_or(nl.date)
                            };
                            res.directive.date = Some(base_date);
                            res.scheduled_time = Some(st);
                            res.scheduled_at = Some(local_dt_to_utc(base_date, st, ctx.tz));
                            date_hint = Some(base_date);
                        } else if nl.has_explicit_date {
                            res.directive.date = Some(nl.date);
                            date_hint = Some(nl.date);
                            if let Some(st) = res.scheduled_time {
                                res.scheduled_at = Some(local_dt_to_utc(nl.date, st, ctx.tz));
                            }
                        }
                        spans.push((pos, after_marker + nl.end_byte, SpanKind::Time));
                        pos = after_marker + nl.end_byte;
                        continue;
                    }
                    // 4. 兜底单 token 日期词（如全角或紧跟非空标点）
                    let tok_len = tail
                        .char_indices()
                        .find(|(_, c)| is_tag_or_proj_terminator(*c))
                        .map(|(i, _)| i)
                        .unwrap_or(tail.len());
                    if tok_len > 0 {
                        let norm = normalize_token(&tail[..tok_len]);
                        if let Some(d) = parse_date_word(&norm, ctx.today) {
                            date_hint = Some(d);
                            res.directive.date = Some(d);
                            spans.push((pos, after_marker + tok_len, SpanKind::Time));
                            pos = after_marker + tok_len;
                            continue;
                        }
                    }
                }
                _ => {}
            }
        }

        // 读取普通词（遇空白或边界后紧跟的新标记符停止）
        let start = pos;
        pos += ch.len_utf8();
        while pos < bytes_len {
            let nc = text[pos..].chars().next().unwrap();
            if nc.is_whitespace() {
                break;
            }
            if is_marker_char(nc) {
                let pc = text[..pos].chars().next_back();
                let next_after_nc = text[pos + nc.len_utf8()..].chars().next();
                let trailing_punct = nc == '！'
                    && next_after_nc.is_none_or(|c| c.is_whitespace());
                let is_b = !trailing_punct
                    && (pc.is_some_and(is_boundary_before_marker)
                        || (is_fullwidth_marker(nc)
                            && pc.is_some_and(|prev| {
                                !prev.is_ascii_alphanumeric()
                                    && normalize_ascii(prev) != normalize_ascii(nc)
                            })));
                if is_b {
                    break;
                }
            }
            pos += nc.len_utf8();
        }
        let raw_word = &text[start..pos];
        let norm_word = normalize_token(raw_word);
        let lower = norm_word.to_ascii_lowercase();

        // Super Productivity 优先级标记 p1/p2/p3（忽略 p4）
        if matches!(lower.as_str(), "p1" | "p2" | "p3") {
            res.priority = Some(match lower.as_str() {
                "p1" => 900,
                "p2" => 650,
                _ => 350,
            });
            continue;
        }
        // 已用/估时比值 30m/1h 或 t30m/2h
        if let Some((a, b)) = norm_word.split_once('/')
            && !a.is_empty()
            && !b.is_empty()
            && let (Some(spent), Some(est)) = (parse_duration(a), parse_duration(b))
        {
            res.spent_minutes = Some(spent);
            res.directive.estimate_minutes = Some(est);
            continue;
        }
        // 单独估时 token
        if let Some(mins) = parse_duration(&norm_word) {
            res.directive.estimate_minutes = Some(mins);
            continue;
        }
        title_parts.push(raw_word.to_string());
    }

    res.directive.title = title_parts.join(" ").trim().to_string();
    res.nl_time_label = if res.is_now {
        Some("现在".into())
    } else if let Some(range) = res.directive.time {
        let s = (range.start + ctx.tz).format("%m/%d %H:%M");
        let e = (range.end + ctx.tz).format("%H:%M");
        Some(format!("{s}–{e}"))
    } else if let (Some(d), Some(st)) = (res.directive.date, res.scheduled_time) {
        Some(format!("{} {}", d.format("%m/%d"), st.format("%H:%M")))
    } else if let Some(d) = res.directive.date {
        Some(d.format("%m/%d").to_string())
    } else {
        None
    };

    if let Some(out_spans) = strip_mask {
        *out_spans = spans;
    }
    res
}

/// 完整解析一行 Super Productivity 风格快捷语法（含自然语言时间、优先级、已用/估时与重复规则）。
pub fn parse_rich(text: &str, ctx: &ParseContext) -> QuickParseResult {
    parse_internal(text, ctx, None)
}

/// 解析一行 Short Syntax（兼容既有 frozen 契约 [`NoteDirectiveText`]）。
pub fn parse(text: &str, ctx: &ParseContext) -> NoteDirectiveText {
    parse_rich(text, ctx).directive
}

/// 专用于时间记录保存：保留 `#标签`（供时间轴高亮与标签着色），仅剥离已被解析消费的
/// `+项目` 与 `@时间` 语法段。
pub fn strip_project_and_time_for_entry(text: &str, ctx: &ParseContext) -> String {
    let mut spans = Vec::new();
    let _ = parse_internal(text, ctx, Some(&mut spans));
    let mut remove: Vec<(usize, usize)> = spans
        .into_iter()
        .filter_map(|(s, e, k)| matches!(k, SpanKind::Project | SpanKind::Time).then_some((s, e)))
        .collect();
    if remove.is_empty() {
        return text.trim().to_string();
    }
    remove.sort_by_key(|r| r.0);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (s, e) in remove {
        if s >= cursor {
            out.push_str(&text[cursor..s]);
            cursor = e.max(cursor);
        }
    }
    out.push_str(&text[cursor..]);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 反向格式化：分钟 → `1h30m`（UI 回显/测试对拍）。
pub fn format_duration(minutes: i32) -> String {
    if minutes <= 0 {
        return format!("{minutes}m");
    }
    let (h, m) = (minutes / 60, minutes % 60);
    match (h, m) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(today: NaiveDate) -> ParseContext {
        ParseContext::new(
            today,
            Utc.with_ymd_and_hms(2026, 12, 26, 8, 0, 0).unwrap(),
            FixedOffset::east_opt(8 * 3600).unwrap(),
        )
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn local_date_of(range: TimeRange, ctx: &ParseContext) -> NaiveDate {
        (range.start + ctx.tz).date_naive()
    }

    #[test]
    fn durations_all_forms() {
        assert_eq!(parse_duration("30m"), Some(30));
        assert_eq!(parse_duration("1h"), Some(60));
        assert_eq!(parse_duration("1h30m"), Some(90));
        assert_eq!(parse_duration("1.5h"), Some(90));
        assert_eq!(parse_duration("t45m"), Some(45));
        assert_eq!(parse_duration("2:00"), Some(120));
        assert_eq!(parse_duration("1:30"), Some(90));
        assert_eq!(parse_duration("45"), None, "裸数字不算估时");
        assert_eq!(parse_duration("09:00-10:00"), None);
        assert_eq!(parse_duration("1x"), None);
        assert_eq!(parse_duration("1:5"), None, "分钟必须两位");
        assert_eq!(format_duration(90), "1h30m");
        assert_eq!(format_duration(60), "1h");
        assert_eq!(format_duration(45), "45m");
    }

    #[test]
    fn date_words_anchor_on_today() {
        // 2026-12-26 是周六。
        let today = date(2026, 12, 26);
        assert_eq!(parse_date_word("今天", today), Some(today));
        assert_eq!(parse_date_word("明天", today), Some(date(2026, 12, 27)));
        assert_eq!(parse_date_word("后天", today), Some(date(2026, 12, 28)));
        assert_eq!(parse_date_word("周六", today), Some(today));
        assert_eq!(parse_date_word("星期六", today), Some(today));
        assert_eq!(parse_date_word("礼拜一", today), Some(date(2026, 12, 28)));
        assert_eq!(parse_date_word("周一", today), Some(date(2026, 12, 28)));
        assert_eq!(parse_date_word("周五", today), Some(date(2027, 1, 1)));
        assert_eq!(parse_date_word("周3", today), Some(date(2026, 12, 30)));
        assert_eq!(
            parse_date_word("2026-12-31", today),
            Some(date(2026, 12, 31))
        );
        assert_eq!(parse_date_word("上周一", today), None);
    }

    #[test]
    fn full_line_parse_with_cjk_punctuation() {
        let c = ctx(date(2026, 12, 26));
        let out = parse("写周报 ＋内部工具 ＃工作 ＃urgent 1h30m ＠明天 ！周五", &c);
        assert_eq!(out.title, "写周报");
        assert_eq!(out.project.as_deref(), Some("内部工具"));
        assert_eq!(out.tags, vec!["工作", "urgent"]);
        assert_eq!(out.estimate_minutes, Some(90));
        assert_eq!(out.date, Some(date(2026, 12, 27)));
        assert_eq!(out.deadline, Some(date(2027, 1, 1)));
        assert!(out.time.is_none());
    }

    #[test]
    fn time_range_today_and_explicit_date() {
        let c = ctx(date(2026, 12, 26));
        let out = parse("评审会 @time 09:00-10:30", &c);
        assert_eq!(out.title, "评审会");
        let range = out.time.expect("range");
        assert_eq!(range.start.to_rfc3339(), "2026-12-26T01:00:00+00:00");
        assert_eq!(range.end.to_rfc3339(), "2026-12-26T02:30:00+00:00");

        let out2 = parse("评审会 @time 2026-12-27 09:00-10:00", &c);
        let range2 = out2.time.unwrap();
        assert_eq!(local_date_of(range2, &c), date(2026, 12, 27));
        assert_eq!(out2.title, "评审会", "日期+区间 token 均被消费");
    }

    #[test]
    fn time_range_overnight_and_duration_form() {
        let c = ctx(date(2026, 12, 26));
        let out = parse("值班 @time 22:00-02:00", &c);
        let range = out.time.unwrap();
        assert_eq!(
            (range.end - range.start).num_minutes(),
            4 * 60,
            "结束≤开始按跨天"
        );

        let out2 = parse("编码 @time @45m 备注", &c);
        assert_eq!(out2.title, "编码 备注", "时长 token 前后的正文都不吞");
        let range2 = out2.time.unwrap();
        assert_eq!((range2.end - range2.start).num_minutes(), 45);
        assert_eq!(range2.start, c.now);

        let out3 = parse("编码 @time09:00-10:00", &c);
        assert_eq!(
            (out3.time.unwrap().end - out3.time.clone().unwrap().start).num_minutes(),
            60
        );
    }

    #[test]
    fn date_word_combines_with_time() {
        let c = ctx(date(2026, 12, 26));
        let out = parse("上线检查 @明天 @time 09:00-09:15", &c);
        let range = out.time.unwrap();
        assert_eq!(local_date_of(range, &c), date(2026, 12, 27));
        assert_eq!(out.title, "上线检查");
        assert_eq!(out.date, Some(date(2026, 12, 27)));
    }

    #[test]
    fn unknown_marker_tokens_fall_back_to_title() {
        let c = ctx(date(2026, 12, 26));
        let out = parse("@ 和 # 单独标记 ! 保留", &c);
        assert_eq!(out.title, "@ 和 # 单独标记 ! 保留");
        assert!(out.tags.is_empty());
        assert!(out.deadline.is_none());
    }

    #[test]
    fn super_productivity_syntax_and_cjk_comma_boundaries() {
        let c = ctx(date(2026, 12, 26));

        // 截图原句：中文逗号后紧跟 #rust +重构
        let r = parse_rich("编程，#rust +重构", &c);
        assert_eq!(r.directive.tags, vec!["rust"]);
        assert_eq!(r.directive.project.as_deref(), Some("重构"));

        // 保护 C++ 和邮箱不被误识别
        let safe = parse_rich("学 C++ 联系 alice@example.com", &c);
        assert!(safe.directive.project.is_none());
        assert!(safe.directive.date.is_none());

        // 完整 Super Productivity 语法：已用/估时 + 优先级 + 重复 + 自然语言时间 + 截止
        let full = parse_rich(
            "重构同步模块 +刻简 #开发 30m/1h30m p1 @明天下午3点 !月底",
            &c,
        );
        assert_eq!(full.directive.title, "重构同步模块");
        assert_eq!(full.directive.project.as_deref(), Some("刻简"));
        assert_eq!(full.directive.tags, vec!["开发"]);
        assert_eq!(full.spent_minutes, Some(30));
        assert_eq!(full.directive.estimate_minutes, Some(90));
        assert_eq!(full.priority, Some(900));
        assert_eq!(full.directive.date, Some(date(2026, 12, 27)));
        assert_eq!(full.scheduled_time, Some(NaiveTime::from_hms_opt(15, 0, 0).unwrap()));
        assert_eq!(full.directive.deadline, Some(date(2026, 12, 31)));

        // @ 自然语言时间区间
        let rng = parse_rich("代码评审 +刻简 #rust @明天下午2点到4点", &c);
        assert_eq!(rng.directive.project.as_deref(), Some("刻简"));
        assert_eq!(rng.directive.tags, vec!["rust"]);
        let t = rng.directive.time.expect("range");
        assert_eq!((t.end - t.start).num_minutes(), 120);
        assert_eq!(local_date_of(t, &c), date(2026, 12, 27));
        assert_eq!(
            strip_project_and_time_for_entry("代码评审 +刻简 #rust @明天下午2点到4点", &c),
            "代码评审 #rust"
        );

        // @重复规则
        let rec = parse_rich("晨读 @每周一三五 p2", &c);
        assert_eq!(rec.recurrence_rule.as_deref(), Some("weekly:1,3,5"));
        assert_eq!(rec.priority, Some(650));

        // 忽略 p4
        let p4 = parse_rich("普通事项 p4", &c);
        assert!(p4.priority.is_none());
    }

    #[test]
    fn super_productivity_symbols_note_and_guards() {
        let c = ctx(date(2026, 12, 26));

        // 截图原句
        let shot = parse_rich("任务标题 #tag @16:00", &c);
        assert_eq!(shot.directive.title, "任务标题");
        assert_eq!(shot.directive.tags, vec!["tag"]);
        assert_eq!(shot.scheduled_time, Some(NaiveTime::from_hms_opt(16, 0, 0).unwrap()));
        assert_eq!(shot.directive.date, Some(date(2026, 12, 26)));

        // 全符号组合：+项目 ^截止 !优先级 ~估时 *重复 // 备注
        let combo = parse_rich("重构同步 +刻简 ^周五 !1 ~45m *工作日 // 记得补压测用例", &c);
        assert_eq!(combo.directive.title, "重构同步");
        assert_eq!(combo.directive.project.as_deref(), Some("刻简"));
        assert_eq!(combo.directive.deadline, Some(date(2027, 1, 1)));
        assert_eq!(combo.priority, Some(900));
        assert_eq!(combo.directive.estimate_minutes, Some(45));
        assert_eq!(combo.recurrence_rule.as_deref(), Some("weekdays"));
        assert_eq!(combo.note.as_deref(), Some("记得补压测用例"));

        // 裸 *每周 / *每月 与 ~已用/估时 及全角符号
        let bare = parse_rich("周报 *每周 ～30m/1h ！高", &c);
        assert_eq!(bare.recurrence_rule.as_deref(), Some("weekly:1"));
        assert_eq!(bare.spent_minutes, Some(30));
        assert_eq!(bare.directive.estimate_minutes, Some(60));
        assert_eq!(bare.priority, Some(900));

        let monthly = parse_rich("账单核对 *每月", &c);
        assert_eq!(monthly.recurrence_rule.as_deref(), Some("monthly:1"));

        // !!! + ^top + :: 备注
        let urgent = parse_rich("紧急修复 !!! ^top :: 需要立刻验证", &c);
        assert_eq!(urgent.directive.title, "紧急修复");
        assert_eq!(urgent.priority, Some(900));
        assert!(urgent.add_to_top);
        assert_eq!(urgent.note.as_deref(), Some("需要立刻验证"));

        // !! 中优 + !置顶
        let med = parse_rich("补充文档 !! !置顶", &c);
        assert_eq!(med.priority, Some(650));
        assert!(med.add_to_top);

        // URL 中的 // 不得被误拆成备注
        let url = parse_rich("检查 https://api.kejian.local/v1 +刻简", &c);
        assert!(url.note.is_none());
        assert_eq!(url.directive.project.as_deref(), Some("刻简"));
        assert!(url.directive.title.contains("https://api.kejian.local/v1"));

        // 句尾感叹号不得误判为优先级，且保留全角标点原貌
        let exclaim = parse_rich("完成任务！", &c);
        assert!(exclaim.priority.is_none());
        assert_eq!(exclaim.directive.title, "完成任务！");

        // D13 锚点 ^t_xxx 不得误判为截止或置顶
        let anchor = parse_rich("待办 ^t_abc12345", &c);
        assert!(anchor.directive.deadline.is_none());
        assert!(!anchor.add_to_top);
        assert!(anchor.directive.title.contains("^t_abc12345"));

        // P1-11: parse_duration 溢出防护
        assert_eq!(parse_duration("35791395:00"), None);
        assert_eq!(parse_duration("35791395h"), None);

        // P1-10: 全角标记紧跟中文与 UI 自动补全边界对齐
        let fw = parse_rich("整理＋刻简", &c);
        assert_eq!(fw.directive.title, "整理");
        assert_eq!(fw.directive.project.as_deref(), Some("刻简"));

        // P2-18: 纯数字 +电话 / #数字 不误判为项目或标签
        let phone = parse_rich("+8613800138000 #12345 联系客户", &c);
        assert!(phone.directive.project.is_none());
        assert!(phone.directive.tags.is_empty());
        assert_eq!(phone.directive.title, "+8613800138000 #12345 联系客户");

        // P0-1 连锁路径: !9：00 / ^9：00 全角时间截止前缀不 panic
        let dl = parse_rich("提交报告 ^9：00", &c);
        assert_eq!(dl.directive.deadline, Some(date(2026, 12, 26)));
        let dl2 = parse_rich("提交报告 !9：00", &c);
        assert_eq!(dl2.directive.deadline, Some(date(2026, 12, 26)));
        let rng = parse_rich("评审 @9：00-10：00", &c);
        assert!(rng.directive.time.is_some());
    }
}
