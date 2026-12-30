//! QuickCapture Short Syntax 解析器（SPEC §6 顶栏全局快速录入 + D13 笔记
//! 任务行复用）。
//!
//! 语法（空格/全角空格分词，标记符兼容中文全角标点 `＃＋！＠` 与全角冒号/
//! 连接号）：
//! - `#tag` / `＃标签`：标签（可多个）；
//! - `+项目` / `＋项目`：项目名；
//! - `30m` / `1h` / `1h30m` / `1:30`：估时（分钟）；
//! - `@今天` / `@明天` / `@后天` / `@YYYY-MM-DD` / `@周X`（X=一..日 或 1..7，
//!   也支持 `星期X`/`礼拜X`）：日期；
//! - `!YYYY-MM-DD` / `!今天` / `!周五`：截止；
//! - `@time HH:MM-HH:MM` / `@time YYYY-MM-DD HH:MM-HH:MM` / `@time @45m`：
//!   工时区间（`@周X` + `@time` 组合时区间落在该日；结束 ≤ 开始按跨天）。
//!
//! 其余 token 归入标题。输出冻结契约 [`crate::contracts::NoteDirectiveText`]；
//! `date`/`deadline` 基于 `ParseContext::today` 参数化，测试可复现。
//! `@周X` 语义：今天即 X 则取今天，否则取下一个 X。

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};

use crate::contracts::{NoteDirectiveText, TimeRange};

/// 解析上下文（"今天"与当前时刻参数化，便于测试）。
#[derive(Clone, Copy, Debug)]
pub struct ParseContext {
    /// "今天"（本地日期）。
    pub today: NaiveDate,
    /// 当前时刻（`@time @45m` 等相对区间的锚点）。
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

/// 全角 → 半角归一（标记符、冒号、连接号）。
fn normalize_ascii(c: char) -> char {
    match c {
        '＃' => '#',
        '＋' => '+',
        '！' => '!',
        '＠' => '@',
        '：' => ':',
        '－' | '—' | '–' => '-',
        other => other,
    }
}

fn normalize_token(token: &str) -> String {
    token.chars().map(normalize_ascii).collect()
}

/// 估时 token：`30m` / `1h` / `1h30m` / `1:30`（分钟）。裸数字、带连接号的
/// 时间区间、非法字符均不识别。
pub fn parse_duration(token: &str) -> Option<i32> {
    // 先归一全角标点、再统一小写：`1H30M` 与 `1h30m` 同义（审查项：原实现
    // 先按小写字符集校验后 lowercase，大写单位被拒）。
    let t = normalize_token(token).to_ascii_lowercase();
    if t.is_empty()
        || !t
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':' || c == 'h' || c == 'm')
    {
        return None;
    }
    // 1:30 形态（H:MM）。
    if let Some((h, m)) = t.split_once(':') {
        if h.is_empty() || m.len() != 2 {
            return None;
        }
        let h: i32 = h.parse().ok()?;
        let m: i32 = m.parse().ok()?;
        return (m <= 59).then_some(h * 60 + m);
    }
    // h/m 组合形态（必须至少出现一个单位，且无残留裸数字）。
    let mut minutes: i32 = 0;
    let mut number = String::new();
    let mut seen_unit = false;
    for c in t.chars() {
        if c.is_ascii_digit() {
            number.push(c);
        } else if c == 'h' && !number.is_empty() {
            minutes += number.parse::<i32>().ok()? * 60;
            number.clear();
            seen_unit = true;
        } else if c == 'm' && !number.is_empty() {
            minutes += number.parse::<i32>().ok()?;
            number.clear();
            seen_unit = true;
        } else {
            return None;
        }
    }
    if !number.is_empty() || !seen_unit {
        return None;
    }
    Some(minutes)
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

/// 相对时长区间（`@45m`）：now 锚定。
fn relative_range(minutes: i32, now: DateTime<Utc>) -> TimeRange {
    TimeRange {
        start: now,
        end: now + Duration::minutes(minutes as i64),
    }
}

fn starts_with_ignore_case(s: &str, prefix: &[u8; 4]) -> bool {
    s.len() >= 4 && s.as_bytes()[..4].eq_ignore_ascii_case(prefix)
}

/// 解析一行 Short Syntax。`@time` 的区间/时长 token 会被一并消费。
pub fn parse(text: &str, ctx: &ParseContext) -> NoteDirectiveText {
    let mut out = NoteDirectiveText::default();
    let tokens: Vec<String> = text.split_whitespace().map(normalize_token).collect();
    let mut title_parts: Vec<String> = Vec::new();
    let mut date_hint: Option<NaiveDate> = None;

    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i].clone();
        i += 1;
        let mut chars = token.chars();
        let Some(marker) = chars.next() else { continue };
        let rest = chars.as_str();

        match marker {
            '#' if !rest.is_empty() => out.tags.push(rest.to_string()),
            '+' if !rest.is_empty() => out.project = Some(rest.to_string()),
            '!' if !rest.is_empty() => {
                out.deadline = parse_date_word(rest, ctx.today);
            }
            // —— @time 独立 token：吃后续的 [date] range / range / [@]duration ——
            '@' if rest.eq_ignore_ascii_case("time") => {
                let resolved = resolve_time_lookahead(&tokens, &mut i, &mut date_hint, ctx);
                match resolved {
                    Some(range) => out.time = Some(range),
                    None => title_parts.push(token),
                }
            }
            // —— @time 粘连形态：@time09:00-10:00 / @time@45m ——
            '@' if starts_with_ignore_case(rest, b"time") => {
                let tail = &rest[4..];
                let base_date = date_hint.unwrap_or(ctx.today);
                if let Some((s, e)) = parse_time_pair(tail) {
                    out.time = Some(local_range_to_utc(base_date, s, e, ctx.tz));
                } else if let Some(minutes) =
                    parse_duration(tail.strip_prefix('@').unwrap_or(tail))
                {
                    out.time = Some(relative_range(minutes, ctx.now));
                } else {
                    title_parts.push(token);
                }
            }
            // —— 日期词 ——
            '@' => {
                if rest.is_empty() {
                    title_parts.push(token);
                } else if let Some(d) = parse_date_word(rest, ctx.today) {
                    date_hint = Some(d);
                    out.date = Some(d);
                } else {
                    title_parts.push(token);
                }
            }
            _ => {
                if let Some(minutes) = parse_duration(&token) {
                    out.estimate_minutes = Some(minutes);
                } else {
                    title_parts.push(token);
                }
            }
        }
    }

    out.title = title_parts.join(" ").trim().to_string();
    out
}

/// `@time`（独立 token）后续解析。`i` 指向第一个未消费 token；成功时前进
/// 到已消费位置。`date_hint`：`@周X` 已给出的日期（显式日期前缀会覆盖）。
fn resolve_time_lookahead(
    tokens: &[String],
    i: &mut usize,
    date_hint: &mut Option<NaiveDate>,
    ctx: &ParseContext,
) -> Option<TimeRange> {
    // 形态 1：YYYY-MM-DD HH:MM-HH:MM（显式日期前缀，覆盖 date_hint）。
    if *i + 1 < tokens.len()
        && let Some(d) = parse_iso_date(&tokens[*i])
        && let Some((s, e)) = parse_time_pair(&tokens[*i + 1])
    {
        *date_hint = Some(d);
        *i += 2;
        return Some(local_range_to_utc(d, s, e, ctx.tz));
    }
    // 形态 2：HH:MM-HH:MM（落 @周X 或今天）。
    if *i < tokens.len()
        && let Some((s, e)) = parse_time_pair(&tokens[*i])
    {
        let date = date_hint.unwrap_or(ctx.today);
        *i += 1;
        return Some(local_range_to_utc(date, s, e, ctx.tz));
    }
    // 形态 3：[@]duration（now 锚定）。
    if *i < tokens.len() {
        let candidate = tokens[*i].strip_prefix('@').unwrap_or(&tokens[*i]);
        if let Some(minutes) = parse_duration(candidate) {
            *i += 1;
            return Some(relative_range(minutes, ctx.now));
        }
    }
    None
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
        // 东八区 09:00 = UTC 01:00。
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

        // 粘连形态。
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
}
