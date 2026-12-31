//! 基于第三方纯 Rust 自然语言时间解析库 `whichtime-sys`（`chrono-node` MIT 移植）
//! 的中英双语自然语言时间解析引擎。
//!
//! 管线组合：
//! - 直接复用 `whichtime-sys` 内置的 ISO/斜杠日期、中英文常规日期/时刻/相对词解析器与 Refiner；
//! - 挂载 3 个轻量插件补齐 `whichtime-sys 0.1.0` 中文高频缺口：
//!   1. `ZhExtendedParser`：`3天后` / `半小时后` / `2小时前` / `下个月1号` / `月底` / `明早8点半` / `9点一刻`；
//!   2. `ZhForwardWeekdayParser`：修正 `whichtime-sys` 0.1.0 裸星期向过去回溯及 `下周X` 当天跳两周的语义；
//!   3. `BilingualRangeRefiner`：合并 `-`/`~`/`到`/`至`/`to` 连接的起止区间并继承日期与上下午。

use std::sync::OnceLock;

use chrono::{Datelike, Duration, Local, Months, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use regex::Regex;
use whichtime_sys::context::ParsingContext;
use whichtime_sys::parsers::{en, zh, Parser};
use whichtime_sys::refiners::{
    ForwardDateRefiner, MergeDateTimeRefiner, MergeWeekdayDateRefiner, OverlapRemovalRefiner,
    Refiner,
};
use whichtime_sys::{
    Component, Configuration, FastComponents, Locale, Meridiem, ParsedResult, WhichTime,
};

use crate::short_syntax::ParseContext;

/// 自然语言时间解析结果（本地墙钟口径，由调用方结合 `ParseContext::tz` 换算 UTC）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedNlTime {
    pub date: NaiveDate,
    pub start_time: Option<NaiveTime>,
    pub end_date: Option<NaiveDate>,
    pub end_time: Option<NaiveTime>,
    pub has_explicit_date: bool,
    pub has_explicit_time: bool,
    pub is_now: bool,
    pub matched_text: String,
    pub start_byte: usize,
    pub end_byte: usize,
}

impl ParsedNlTime {
    pub fn is_range(&self) -> bool {
        self.end_time.is_some()
    }
}

fn zh_engine() -> &'static WhichTime {
    static ENGINE: OnceLock<WhichTime> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let cfg = Configuration {
            parsers: vec![
                Box::new(en::ISOFormatParser),
                Box::new(en::SlashDateParser::new(false)),
                Box::new(ClockRangeParser),
                Box::new(zh::ZHStandardDateParser::new()),
                Box::new(ZhExtendedParser),
                Box::new(ZhForwardWeekdayParser),
                Box::new(zh::ZHTimeExpressionParser::new()),
                Box::new(zh::ZHCasualDateParser::new()),
                Box::new(zh::ZHTimeUnitWithinParser::new()),
                Box::new(en::TimeExpressionParser),
            ],
            refiners: vec![
                Box::new(MergeWeekdayDateRefiner),
                Box::new(OverlapRemovalRefiner),
                Box::new(MergeDateTimeRefiner),
                Box::new(BilingualRangeRefiner),
                Box::new(ForwardDateRefiner),
            ],
            locale: Locale::Zh,
        };
        WhichTime::with_configuration(cfg)
    })
}

fn en_engine() -> &'static WhichTime {
    static ENGINE: OnceLock<WhichTime> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let cfg = Configuration {
            parsers: vec![
                Box::new(en::ISOFormatParser),
                Box::new(en::SlashDateParser::new(false)),
                Box::new(ClockRangeParser),
                Box::new(en::MonthNameParser),
                Box::new(en::WeekdayParser),
                Box::new(en::TimeExpressionParser),
                Box::new(en::CasualDateParser),
                Box::new(en::CasualTimeParser),
                Box::new(en::TimeUnitLaterParser),
                Box::new(en::TimeUnitWithinParser),
                Box::new(en::RelativeDateParser),
            ],
            refiners: vec![
                Box::new(MergeWeekdayDateRefiner),
                Box::new(OverlapRemovalRefiner),
                Box::new(MergeDateTimeRefiner),
                Box::new(BilingualRangeRefiner),
                Box::new(ForwardDateRefiner),
            ],
            locale: Locale::En,
        };
        WhichTime::with_configuration(cfg)
    })
}

/// 仅从紧邻 `@` / `!` 后的短语前缀解析自然语言时间（要求匹配从 byte 0 开始），
/// 遇到下一个语法符号 `#`/`+`/`@`/`!` 或换行前截断，避免误吞后续标签或项目。
pub fn parse_nl_at_prefix(expr: &str, ctx: &ParseContext) -> Option<ParsedNlTime> {
    let trimmed_offset = expr.len() - expr.trim_start().len();
    let tail = &expr[trimmed_offset..];
    if tail.is_empty() {
        return None;
    }
    let stop = tail
        .char_indices()
        .find(|(_, c)| {
            matches!(
                c,
                '#' | '＃' | '+' | '＋' | '@' | '＠' | '!' | '！' | '\n' | '\r'
            )
        })
        .map(|(i, _)| i)
        .unwrap_or(tail.len());
    let slice = tail[..stop].trim_end();
    if slice.is_empty() {
        return None;
    }

    // 规范化常用全角连接号/冒号，并同步维护 normalized 字节 → 原始 slice 字节映射表，防止多字节字符偏移错位 panic。
    let (normalized, norm_to_orig) = normalize_nl_slice_with_map(slice);

    let now_local_wall = (ctx.now + ctx.tz).time();
    let ref_naive = ctx.today.and_time(now_local_wall);
    let ref_local = Local
        .from_local_datetime(&ref_naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&ref_naive).latest())
        .or_else(|| Local.from_local_datetime(&(ref_naive + Duration::hours(1))).earliest())
        .unwrap_or_else(|| Utc.from_utc_datetime(&(ref_naive - ctx.tz)).with_timezone(&Local));

    let mut candidates = Vec::new();
    if let Ok(mut zh_res) = zh_engine().parse(&normalized, Some(ref_local)) {
        candidates.append(&mut zh_res);
    }
    if let Ok(mut en_res) = en_engine().parse(&normalized, Some(ref_local)) {
        candidates.append(&mut en_res);
    }
    let mut best: Option<&ParsedResult> = None;
    for r in &candidates {
        if r.index == 0 {
            let better = match best {
                None => true,
                Some(b) => (
                    r.end_index,
                    r.end.is_some(),
                    r.start.is_certain(Component::Hour),
                ) > (
                    b.end_index,
                    b.end.is_some(),
                    b.start.is_certain(Component::Hour),
                ),
            };
            if better {
                best = Some(r);
            }
        }
    }
    let hit = best?;

    // 校验结束边界：若匹配字符本身以 ASCII 字母/数字结尾，后面不能紧贴 ASCII 字母/数字（防 `@todayfoo` 误判）。
    if let (Some(last_ch), Some(next_ch)) = (
        hit.text.chars().next_back(),
        normalized.get(hit.end_index..).and_then(|s| s.chars().next()),
    ) && last_ch.is_ascii_alphanumeric()
        && next_ch.is_ascii_alphanumeric()
    {
        return None;
    }

    // 剥离尾部标点（如 `@明天，` 只消费 `明天`），并通过映射表换算回原始 slice 字节坐标。
    let orig_end = norm_to_orig_byte(&norm_to_orig, hit.end_index, slice.len());
    let raw_matched = slice.get(..orig_end).unwrap_or(slice);
    let stripped_len = raw_matched
        .trim_end_matches(|c: char| matches!(c, ',' | '，' | '。' | '；' | ';' | '、'))
        .len();
    let matched_text = slice[..stripped_len].to_string();

    let is_now = matches!(
        matched_text.trim().to_ascii_lowercase().as_str(),
        "现在" | "現在" | "此刻" | "马上" | "立即" | "而家" | "now"
    );

    let start_c = hit.start;
    let date = NaiveDate::from_ymd_opt(
        start_c.get(Component::Year).unwrap_or(ctx.today.year()),
        start_c.get(Component::Month).unwrap_or(ctx.today.month() as i32) as u32,
        start_c.get(Component::Day).unwrap_or(ctx.today.day() as i32) as u32,
    )?;

    let has_explicit_date = start_c.is_certain(Component::Year)
        || start_c.is_certain(Component::Month)
        || start_c.is_certain(Component::Day)
        || start_c.is_certain(Component::Weekday);
    let has_explicit_time =
        start_c.is_certain(Component::Hour) || start_c.is_certain(Component::Minute);

    let start_time = if has_explicit_time || is_now {
        let h = start_c.get(Component::Hour).unwrap_or(now_local_wall.hour() as i32);
        let m = start_c.get(Component::Minute).unwrap_or(0);
        let s = if is_now {
            now_local_wall.second() as i32
        } else {
            start_c.get(Component::Second).unwrap_or(0)
        };
        if (0..=23).contains(&h) && (0..=59).contains(&m) {
            NaiveTime::from_hms_opt(h as u32, m as u32, s.clamp(0, 59) as u32)
        } else {
            None
        }
    } else {
        None
    };

    let (end_date, end_time) = if let Some(end_c) = hit.end {
        let ed = NaiveDate::from_ymd_opt(
            end_c.get(Component::Year).unwrap_or(date.year()),
            end_c.get(Component::Month).unwrap_or(date.month() as i32) as u32,
            end_c.get(Component::Day).unwrap_or(date.day() as i32) as u32,
        );
        let eh = end_c.get(Component::Hour).unwrap_or(0);
        let em = end_c.get(Component::Minute).unwrap_or(0);
        let is_24h_end = eh == 24 && em == 0;
        let et = if is_24h_end {
            NaiveTime::from_hms_opt(0, 0, 0)
        } else if (0..=23).contains(&eh) && (0..=59).contains(&em) {
            NaiveTime::from_hms_opt(eh as u32, em as u32, 0)
        } else {
            None
        };
        if let (Some(mut ed_val), Some(et_val)) = (ed, et) {
            if is_24h_end {
                ed_val += Duration::days(1);
            } else if let Some(st_val) = start_time
                && ed_val == date
                && et_val <= st_val
            {
                ed_val += Duration::days(1);
            }
            (Some(ed_val), Some(et_val))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    Some(ParsedNlTime {
        date,
        start_time,
        end_date,
        end_time,
        has_explicit_date,
        has_explicit_time,
        is_now,
        matched_text,
        start_byte: trimmed_offset,
        end_byte: trimmed_offset + stripped_len,
    })
}

/// 将全角冒号/连接号/波浪号归一化为半角，同时返回 `normalized 字节偏移 -> 原始 slice 字节偏移` 映射表。
fn normalize_nl_slice_with_map(s: &str) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(s.len());
    let mut map = Vec::with_capacity(s.len() + 1);
    for (orig_byte, c) in s.char_indices() {
        map.push((out.len(), orig_byte));
        out.push(match c {
            '：' => ':',
            '－' | '—' | '–' => '-',
            '～' => '~',
            other => other,
        });
    }
    map.push((out.len(), s.len()));
    (out, map)
}

fn norm_to_orig_byte(map: &[(usize, usize)], norm_idx: usize, orig_len: usize) -> usize {
    let pos = map.partition_point(|&(nb, _)| nb < norm_idx);
    map.get(pos).map_or(orig_len, |&(_, ob)| ob.min(orig_len))
}

fn parse_zh_num(raw: &str) -> Option<i32> {
    let s = raw.trim();
    if let Ok(n) = s.parse::<i32>() {
        return Some(n);
    }
    let digit = |c: char| -> Option<i32> {
        match c {
            '零' | '〇' => Some(0),
            '一' => Some(1),
            '二' | '两' | '兩' => Some(2),
            '三' => Some(3),
            '四' => Some(4),
            '五' => Some(5),
            '六' => Some(6),
            '七' => Some(7),
            '八' => Some(8),
            '九' => Some(9),
            _ => None,
        }
    };
    if s == "十" {
        return Some(10);
    }
    if let Some(rest) = s.strip_prefix('十') {
        let mut iter = rest.chars();
        let d = iter.next().and_then(digit)?;
        return iter.next().is_none().then_some(10 + d);
    }
    if let Some((tens, ones)) = s.split_once('十') {
        let t = if tens.is_empty() {
            1
        } else {
            let mut it = tens.chars();
            let d = it.next().and_then(digit)?;
            if it.next().is_some() {
                return None;
            }
            d
        };
        let o = if ones.is_empty() {
            0
        } else {
            let mut it = ones.chars();
            let d = it.next().and_then(digit)?;
            if it.next().is_some() {
                return None;
            }
            d
        };
        return Some(t * 10 + o);
    }
    let mut chars = s.chars();
    let d = chars.next().and_then(digit)?;
    chars.next().is_none().then_some(d)
}

fn month_last_day(year: i32, month: u32) -> u32 {
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    next.map(|d| (d - Duration::days(1)).day()).unwrap_or(28)
}

/// 扩展中文解析器：补齐 `whichtime-sys 0.1.0` 未覆盖的相对偏移、月底/下月与组合时刻。
struct ZhExtendedParser;

impl Parser for ZhExtendedParser {
    fn name(&self) -> &'static str {
        "ZhExtendedParser"
    }

    fn should_apply(&self, _context: &ParsingContext) -> bool {
        true
    }

    fn parse(&self, context: &ParsingContext) -> whichtime_sys::Result<Vec<ParsedResult>> {
        static RE_HALF_HOUR_REL: OnceLock<Regex> = OnceLock::new();
        static RE_REL_OFFSET: OnceLock<Regex> = OnceLock::new();
        static RE_MONTH_END: OnceLock<Regex> = OnceLock::new();
        static RE_NEXT_MONTH_DAY: OnceLock<Regex> = OnceLock::new();
        static RE_COMBO_TIME: OnceLock<Regex> = OnceLock::new();
        static RE_KE_TIME: OnceLock<Regex> = OnceLock::new();
        static RE_DA_HOUTIAN: OnceLock<Regex> = OnceLock::new();

        let text = context.text;
        let ref_dt = context.reference.instant;
        let ref_date = ref_dt.date_naive();
        let mut results = Vec::new();

        // 1. 半小时后 / 半小时前 / 半个小时后
        let re_half = RE_HALF_HOUR_REL
            .get_or_init(|| Regex::new(r"半(?:个)?小时(之后|以后|后|之前|前)").unwrap());
        for cap in re_half.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let dir = &cap[1];
            let target = if dir.contains('前') {
                ref_dt - Duration::minutes(30)
            } else {
                ref_dt + Duration::minutes(30)
            };
            let mut c = context.create_components();
            c.assign(Component::Year, target.year());
            c.assign(Component::Month, target.month() as i32);
            c.assign(Component::Day, target.day() as i32);
            c.assign(Component::Hour, target.hour() as i32);
            c.assign(Component::Minute, target.minute() as i32);
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 2. X分钟/小时/天/日/周/个月/年后|前
        let re_rel = RE_REL_OFFSET.get_or_init(|| {
            Regex::new(
                r"(?P<n>[0-9一二三四五六七八九十两兩]+)\s*(?P<unit>分钟|分|小时|钟头|天|日|周|星期|礼拜|个月|月|年)(?P<dir>之后|以后|后|之前|前)",
            )
            .unwrap()
        });
        for cap in re_rel.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let Some(n) = parse_zh_num(&cap["n"]) else {
                continue;
            };
            let signed = if cap["dir"].contains('前') { -n } else { n };
            let unit = &cap["unit"];
            let mut c = context.create_components();
            match unit {
                "分钟" | "分" => {
                    let target = ref_dt + Duration::minutes(i64::from(signed));
                    c.assign(Component::Year, target.year());
                    c.assign(Component::Month, target.month() as i32);
                    c.assign(Component::Day, target.day() as i32);
                    c.assign(Component::Hour, target.hour() as i32);
                    c.assign(Component::Minute, target.minute() as i32);
                }
                "小时" | "钟头" => {
                    let target = ref_dt + Duration::hours(i64::from(signed));
                    c.assign(Component::Year, target.year());
                    c.assign(Component::Month, target.month() as i32);
                    c.assign(Component::Day, target.day() as i32);
                    c.assign(Component::Hour, target.hour() as i32);
                    c.assign(Component::Minute, target.minute() as i32);
                }
                "天" | "日" => {
                    let target = ref_date + Duration::days(i64::from(signed));
                    c.assign(Component::Year, target.year());
                    c.assign(Component::Month, target.month() as i32);
                    c.assign(Component::Day, target.day() as i32);
                }
                "周" | "星期" | "礼拜" => {
                    let target = ref_date + Duration::weeks(i64::from(signed));
                    c.assign(Component::Year, target.year());
                    c.assign(Component::Month, target.month() as i32);
                    c.assign(Component::Day, target.day() as i32);
                }
                "个月" | "月" => {
                    let target = if signed >= 0 {
                        ref_date.checked_add_months(Months::new(signed as u32))
                    } else {
                        ref_date.checked_sub_months(Months::new((-signed) as u32))
                    }
                    .unwrap_or(ref_date);
                    c.assign(Component::Year, target.year());
                    c.assign(Component::Month, target.month() as i32);
                    c.assign(Component::Day, target.day() as i32);
                }
                "年" => {
                    let target = NaiveDate::from_ymd_opt(
                        ref_date.year() + signed,
                        ref_date.month(),
                        ref_date.day().min(month_last_day(ref_date.year() + signed, ref_date.month())),
                    )
                    .unwrap_or(ref_date);
                    c.assign(Component::Year, target.year());
                    c.assign(Component::Month, target.month() as i32);
                    c.assign(Component::Day, target.day() as i32);
                }
                _ => continue,
            }
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 3. 大后天
        let re_da = RE_DA_HOUTIAN.get_or_init(|| Regex::new(r"大后天").unwrap());
        for m in re_da.find_iter(text) {
            let target = ref_date + Duration::days(3);
            let mut c = context.create_components();
            c.assign(Component::Year, target.year());
            c.assign(Component::Month, target.month() as i32);
            c.assign(Component::Day, target.day() as i32);
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 4. 月底 / 本月底 / 下月底
        let re_me = RE_MONTH_END.get_or_init(|| Regex::new(r"(?P<mod>下个|下|本|这个|这)?月底").unwrap());
        for cap in re_me.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let base = match cap.name("mod").map(|x| x.as_str()) {
                Some("下") | Some("下个") => ref_date.checked_add_months(Months::new(1)).unwrap_or(ref_date),
                _ => ref_date,
            };
            let last = month_last_day(base.year(), base.month());
            let mut c = context.create_components();
            c.assign(Component::Year, base.year());
            c.assign(Component::Month, base.month() as i32);
            c.assign(Component::Day, last as i32);
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 5. 下个月1号 / 下月15日 / 本月20号
        let re_nmd = RE_NEXT_MONTH_DAY.get_or_init(|| {
            Regex::new(r"(?P<mod>下个|下|本|这个|这)月(?P<d>[0-9一二三四五六七八九十]+)(?:号|號|日)").unwrap()
        });
        for cap in re_nmd.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let Some(day) = parse_zh_num(&cap["d"]) else {
                continue;
            };
            let base = if cap["mod"].starts_with('下') {
                ref_date.checked_add_months(Months::new(1)).unwrap_or(ref_date)
            } else {
                ref_date
            };
            let max_d = month_last_day(base.year(), base.month()) as i32;
            if !(1..=max_d).contains(&day) {
                continue;
            }
            let mut c = context.create_components();
            c.assign(Component::Year, base.year());
            c.assign(Component::Month, base.month() as i32);
            c.assign(Component::Day, day);
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 6. 组合中文日期时刻：明早8点半 / 明天下午3点半 / 今天下午5点30分 / 明晚9点一刻 / 今晚8点半
        let re_combo = RE_COMBO_TIME.get_or_init(|| {
            Regex::new(
                r"(?P<day>大后天|后天|後天|明早|明晚|今晚|今早|今天|今日|明天|明日|昨天|昨日)(?P<period>早上|早晨|上午|中午|正午|下午|傍晚|晚上|晚间|晚間|凌晨)?(?P<h>[0-9一二三四五六七八九十两兩]+)(?:点|點)(?:(?P<half>半)|(?P<ke>[一二三123])刻|(?P<min>[0-9一二三四五六七八九十]+)分?)?",
            )
            .unwrap()
        });
        for cap in re_combo.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let day_kw = &cap["day"];
            let (date, implicit_period) = match day_kw {
                "今天" | "今日" => (ref_date, None),
                "今早" => (ref_date, Some("早上")),
                "今晚" => (ref_date, Some("晚上")),
                "明天" | "明日" => (ref_date + Duration::days(1), None),
                "明早" => (ref_date + Duration::days(1), Some("早上")),
                "明晚" => (ref_date + Duration::days(1), Some("晚上")),
                "后天" | "後天" => (ref_date + Duration::days(2), None),
                "大后天" => (ref_date + Duration::days(3), None),
                "昨天" | "昨日" => (ref_date - Duration::days(1), None),
                _ => continue,
            };
            let Some(mut hour) = parse_zh_num(&cap["h"]) else {
                continue;
            };
            let minute = if cap.name("half").is_some() {
                30
            } else if let Some(ke) = cap.name("ke") {
                match ke.as_str() {
                    "一" | "1" => 15,
                    "二" | "2" => 30,
                    "三" | "3" => 45,
                    _ => 0,
                }
            } else if let Some(mm) = cap.name("min") {
                match parse_zh_num(mm.as_str()) {
                    Some(v) => v,
                    None => continue,
                }
            } else {
                0
            };
            let period = cap.name("period").map(|p| p.as_str()).or(implicit_period);
            let mut meridiem: Option<Meridiem> = None;
            let mut date_adj = date;
            if let Some(p) = period {
                match p {
                    "晚上" | "晚间" | "晚間" => {
                        meridiem = Some(Meridiem::PM);
                        if hour == 12 {
                            hour = 0;
                            date_adj += Duration::days(1);
                        } else if hour < 12 {
                            hour += 12;
                        }
                    }
                    "下午" | "傍晚" => {
                        meridiem = Some(Meridiem::PM);
                        if hour < 12 {
                            hour += 12;
                        }
                    }
                    "中午" | "正午" => {
                        meridiem = Some(Meridiem::PM);
                        if hour < 11 {
                            hour += 12;
                        }
                    }
                    "早上" | "早晨" | "上午" | "凌晨" => {
                        meridiem = Some(Meridiem::AM);
                        if hour == 12 {
                            hour = 0;
                        }
                    }
                    _ => {}
                }
            }
            if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
                continue;
            }
            let mut c = context.create_components();
            c.assign(Component::Year, date_adj.year());
            c.assign(Component::Month, date_adj.month() as i32);
            c.assign(Component::Day, date_adj.day() as i32);
            c.assign(Component::Hour, hour);
            c.assign(Component::Minute, minute);
            if let Some(mer) = meridiem {
                c.assign(Component::Meridiem, mer as i32);
            }
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 7a. 独立 "晚上12点" / "晚间12点半" / "晚间十二点" -> 次日 00:xx（覆盖上游 ZHTimeExpressionParser 误判为正午 12:00）
        static RE_ZH_MIDNIGHT: OnceLock<Regex> = OnceLock::new();
        let re_mid = RE_ZH_MIDNIGHT.get_or_init(|| {
            Regex::new(r"(?:晚上|晚间|晚間)(?:12|十二)(?:点|點)(?:(?P<half>半)|(?P<ke>[一二三123])刻|(?P<min>[0-9一二三四五六七八九十]+)分?)?").unwrap()
        });
        for cap in re_mid.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let minute = if cap.name("half").is_some() {
                30
            } else if let Some(ke) = cap.name("ke") {
                match ke.as_str() {
                    "一" | "1" => 15,
                    "二" | "2" => 30,
                    "三" | "3" => 45,
                    _ => 0,
                }
            } else if let Some(mm) = cap.name("min") {
                match parse_zh_num(mm.as_str()) {
                    Some(v) if (0..=59).contains(&v) => v,
                    _ => continue,
                }
            } else {
                0
            };
            let next_day = ref_date + Duration::days(1);
            let mut c = context.create_components();
            c.assign(Component::Year, next_day.year());
            c.assign(Component::Month, next_day.month() as i32);
            c.assign(Component::Day, next_day.day() as i32);
            c.assign(Component::Hour, 0);
            c.assign(Component::Minute, minute);
            c.assign(Component::Meridiem, Meridiem::AM as i32);
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        // 7. 独立 X点Y刻（如 上午9点一刻 / 下午2点三刻 / 中午1点一刻 / 晚上12点一刻）
        let re_ke = RE_KE_TIME.get_or_init(|| {
            Regex::new(r"(?P<period>上午|下午|早上|晚上|凌晨|中午)?(?P<h>[0-9一二三四五六七八九十两兩]+)(?:点|點)(?P<ke>[一二三123])刻").unwrap()
        });
        for cap in re_ke.captures_iter(text) {
            let m = cap.get(0).unwrap();
            let Some(mut hour) = parse_zh_num(&cap["h"]) else {
                continue;
            };
            let minute = match &cap["ke"] {
                "一" | "1" => 15,
                "二" | "2" => 30,
                "三" | "3" => 45,
                _ => 0,
            };
            let mut meridiem: Option<Meridiem> = None;
            let mut roll_next_day = false;
            if let Some(p) = cap.name("period").map(|x| x.as_str()) {
                match p {
                    "晚上" => {
                        meridiem = Some(Meridiem::PM);
                        if hour == 12 {
                            hour = 0;
                            roll_next_day = true;
                        } else if hour < 12 {
                            hour += 12;
                        }
                    }
                    "下午" => {
                        meridiem = Some(Meridiem::PM);
                        if hour < 12 {
                            hour += 12;
                        }
                    }
                    "中午" => {
                        meridiem = Some(Meridiem::PM);
                        if hour < 11 {
                            hour += 12;
                        }
                    }
                    "上午" | "早上" | "凌晨" => {
                        meridiem = Some(Meridiem::AM);
                        if hour == 12 {
                            hour = 0;
                        }
                    }
                    _ => {}
                }
            }
            if !(0..=23).contains(&hour) {
                continue;
            }
            let mut c = context.create_components();
            if roll_next_day {
                let next_day = ref_date + Duration::days(1);
                c.assign(Component::Year, next_day.year());
                c.assign(Component::Month, next_day.month() as i32);
                c.assign(Component::Day, next_day.day() as i32);
            }
            c.assign(Component::Hour, hour);
            c.assign(Component::Minute, minute);
            if let Some(mer) = meridiem {
                c.assign(Component::Meridiem, mer as i32);
            }
            results.push(context.create_result(m.start(), m.end(), c, None));
        }

        Ok(results)
    }
}

/// 面向排班/任务场景的中文星期解析器（替代 `whichtime-sys 0.1.0` 会回溯过去的 `ZHWeekdayParser`）。
struct ZhForwardWeekdayParser;

impl Parser for ZhForwardWeekdayParser {
    fn name(&self) -> &'static str {
        "ZhForwardWeekdayParser"
    }

    fn should_apply(&self, context: &ParsingContext) -> bool {
        context.text.contains("周")
            || context.text.contains("週")
            || context.text.contains("星期")
            || context.text.contains("礼拜")
            || context.text.contains("禮拜")
    }

    fn parse(&self, context: &ParsingContext) -> whichtime_sys::Result<Vec<ParsedResult>> {
        static RE_WD: OnceLock<Regex> = OnceLock::new();
        let re = RE_WD.get_or_init(|| {
            Regex::new(
                r"(?P<mod>下个|下個|下|上个|上個|上|这个|這個|这|這|本)?(?:星期|礼拜|禮拜|周|週)(?P<d>[一二三四五六日天七1-7])",
            )
            .unwrap()
        });
        let text = context.text;
        let ref_date = context.reference.instant.date_naive();
        let today_mon = ref_date.weekday().num_days_from_monday() as i64; // 0=周一 .. 6=周日
        let monday_this_week = ref_date - Duration::days(today_mon);

        let mut results = Vec::new();
        for cap in re.captures_iter(text) {
            let m = cap.get(0).unwrap();
            // 排除如 "2周后" 中的数字前缀（除非匹配包含修饰词）
            if cap.name("mod").is_none()
                && let Some(prev) = text[..m.start()].chars().next_back()
                && prev.is_ascii_digit()
            {
                continue;
            }
            let target_mon = match &cap["d"] {
                "一" | "1" => 0i64,
                "二" | "2" => 1,
                "三" | "3" => 2,
                "四" | "4" => 3,
                "五" | "5" => 4,
                "六" | "6" => 5,
                "日" | "天" | "七" | "7" => 6,
                _ => continue,
            };
            let target_date = match cap.name("mod").map(|x| x.as_str()) {
                Some("下") | Some("下个") | Some("下個") => {
                    monday_this_week + Duration::days(7 + target_mon)
                }
                Some("上") | Some("上个") | Some("上個") => {
                    monday_this_week + Duration::days(target_mon - 7)
                }
                Some("这") | Some("這") | Some("这个") | Some("這個") | Some("本") => {
                    monday_this_week + Duration::days(target_mon)
                }
                _ => {
                    let delta = (target_mon - today_mon + 7) % 7;
                    ref_date + Duration::days(delta)
                }
            };
            let mut c = context.create_components();
            c.assign(Component::Year, target_date.year());
            c.assign(Component::Month, target_date.month() as i32);
            c.assign(Component::Day, target_date.day() as i32);
            c.assign(
                Component::Weekday,
                target_date.weekday().num_days_from_sunday() as i32,
            );
            results.push(context.create_result(m.start(), m.end(), c, None));
        }
        Ok(results)
    }
}

/// 显式解析 `HH:MM-HH:MM` / `HH:MM~HH:MM` / `HH:MM到HH:MM` 等双钟点区间（规避上游 `PATTERN_24H` 吞掉连字符导致漏匹配结束时间）。
struct ClockRangeParser;

impl Parser for ClockRangeParser {
    fn name(&self) -> &'static str {
        "ClockRangeParser"
    }

    fn should_apply(&self, context: &ParsingContext) -> bool {
        context.text.contains(':')
    }

    fn parse(&self, context: &ParsingContext) -> whichtime_sys::Result<Vec<ParsedResult>> {
        static RE_CLOCK_RANGE: OnceLock<Regex> = OnceLock::new();
        let re = RE_CLOCK_RANGE.get_or_init(|| {
            Regex::new(
                r"(?P<sh>\d{1,2}):(?P<sm>\d{2})\s*(?:[-–—~～到至]|(?i:to))\s*(?P<eh>\d{1,2}):(?P<em>\d{2})",
            )
            .expect("valid clock range regex")
        });
        let mut results = Vec::new();
        for cap in re.captures_iter(context.text) {
            let Some(m) = cap.get(0) else { continue };
            if m.start() > 0
                && context.text[..m.start()]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_digit() || c == ':')
            {
                continue;
            }
            if context.text[m.end()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || c == ':')
            {
                continue;
            }
            let (Ok(sh), Ok(sm), Ok(eh), Ok(em)) = (
                cap["sh"].parse::<i32>(),
                cap["sm"].parse::<i32>(),
                cap["eh"].parse::<i32>(),
                cap["em"].parse::<i32>(),
            ) else {
                continue;
            };
            if !(0..=23).contains(&sh)
                || !(0..=59).contains(&sm)
                || !(0..=24).contains(&eh)
                || !(0..=59).contains(&em)
                || (eh == 24 && em > 0)
            {
                continue;
            }
            let mut sc = context.create_components();
            sc.assign(Component::Hour, sh);
            sc.assign(Component::Minute, sm);
            let mut ec = context.create_components();
            ec.assign(Component::Hour, eh);
            ec.assign(Component::Minute, em);
            results.push(context.create_result(m.start(), m.end(), sc, Some(ec)));
        }
        Ok(results)
    }
}

/// 合并中英文连接词（`-`/`–`/`—`/`~`/`到`/`至`/`to`）连接的起止时间区间，并智能继承日期与下午时段。
struct BilingualRangeRefiner;

impl Refiner for BilingualRangeRefiner {
    fn refine(&self, context: &ParsingContext, results: Vec<ParsedResult>) -> Vec<ParsedResult> {
        if results.len() < 2 {
            return results;
        }
        let mut out = Vec::with_capacity(results.len());
        let mut i = 0;
        while i < results.len() {
            let cur = &results[i];
            if i + 1 < results.len() && cur.end.is_none() {
                let nxt = &results[i + 1];
                if nxt.index >= cur.end_index && nxt.end.is_none() {
                    let gap = context.text[cur.end_index..nxt.index]
                        .trim()
                        .to_ascii_lowercase();
                    let is_conn = matches!(
                        gap.as_str(),
                        "-" | "–" | "—" | "~" | "～" | "到" | "至" | "to"
                    );
                    if is_conn {
                        let start_c = cur.start;
                        let mut end_c: FastComponents = nxt.start;

                        let cur_has_time =
                            start_c.is_certain(Component::Hour) || start_c.is_certain(Component::Minute);
                        let nxt_has_time =
                            end_c.is_certain(Component::Hour) || end_c.is_certain(Component::Minute);
                        let nxt_has_date = end_c.is_certain(Component::Year)
                            || end_c.is_certain(Component::Month)
                            || end_c.is_certain(Component::Day)
                            || end_c.is_certain(Component::Weekday);

                        if cur_has_time && nxt_has_time {
                            if !nxt_has_date {
                                if let Some(y) = start_c.get(Component::Year) {
                                    end_c.assign(Component::Year, y);
                                }
                                if let Some(m) = start_c.get(Component::Month) {
                                    end_c.assign(Component::Month, m);
                                }
                                if let Some(d) = start_c.get(Component::Day) {
                                    end_c.assign(Component::Day, d);
                                }
                            }
                            if let (Some(sh), Some(eh)) =
                                (start_c.get(Component::Hour), end_c.get(Component::Hour))
                                && sh >= 12
                                && eh < 12
                                && eh + 12 > sh
                                && !end_c.is_certain(Component::Meridiem)
                            {
                                end_c.assign(Component::Hour, eh + 12);
                            }
                            out.push(ParsedResult::new(
                                context.reference,
                                cur.index,
                                &context.text[cur.index..nxt.end_index],
                                start_c,
                                Some(end_c),
                            ));
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            out.push(cur.clone());
            i += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, TimeZone, Utc};

    fn ctx_sat_noon() -> ParseContext {
        // 2026-12-26 是周六，东八区 12:00（UTC 04:00）
        ParseContext::new(
            NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 26, 4, 0, 0).unwrap(),
            FixedOffset::east_opt(8 * 3600).unwrap(),
        )
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn parses_zh_casual_relative_and_combo_times() {
        let c = ctx_sat_noon();

        let p = parse_nl_at_prefix("今天", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 26));
        assert!(!p.has_explicit_time);

        let p = parse_nl_at_prefix("明天", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));

        let p = parse_nl_at_prefix("大后天", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 29));

        let p = parse_nl_at_prefix("3天后", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 29));

        let p = parse_nl_at_prefix("三天后", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 29));

        let p = parse_nl_at_prefix("半小时后", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 26));
        assert_eq!(p.start_time, Some(hm(12, 30)));

        let p = parse_nl_at_prefix("30分钟前", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 26));
        assert_eq!(p.start_time, Some(hm(11, 30)));

        let p = parse_nl_at_prefix("下个月1号", &c).unwrap();
        assert_eq!(p.date, d(2027, 1, 1));

        let p = parse_nl_at_prefix("月底", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 31));

        let p = parse_nl_at_prefix("明早8点半", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));
        assert_eq!(p.start_time, Some(hm(8, 30)));

        let p = parse_nl_at_prefix("明天下午3点半", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));
        assert_eq!(p.start_time, Some(hm(15, 30)));

        let p = parse_nl_at_prefix("上午9点一刻", &c).unwrap();
        assert_eq!(p.start_time, Some(hm(9, 15)));

        let p = parse_nl_at_prefix("下午2点三刻", &c).unwrap();
        assert_eq!(p.start_time, Some(hm(14, 45)));

        let p = parse_nl_at_prefix("现在", &c).unwrap();
        assert!(p.is_now);
    }

    #[test]
    fn parses_zh_forward_weekdays_and_next_week() {
        // 2026-12-26 是周六（本周一 12/21，下周一 12/28）
        let c = ctx_sat_noon();
        assert_eq!(parse_nl_at_prefix("周五", &c).unwrap().date, d(2027, 1, 1));
        assert_eq!(parse_nl_at_prefix("周六", &c).unwrap().date, d(2026, 12, 26));
        assert_eq!(parse_nl_at_prefix("下周一", &c).unwrap().date, d(2026, 12, 28));
        assert_eq!(parse_nl_at_prefix("下周三", &c).unwrap().date, d(2026, 12, 30));

        // 2026-12-30 是周三：下周三必须落在 2027-01-06（+7天，而非 +14天）
        let wed = ParseContext::new(
            d(2026, 12, 30),
            Utc.with_ymd_and_hms(2026, 12, 30, 4, 0, 0).unwrap(),
            FixedOffset::east_opt(8 * 3600).unwrap(),
        );
        assert_eq!(parse_nl_at_prefix("下周三", &wed).unwrap().date, d(2027, 1, 6));
    }

    #[test]
    fn parses_bilingual_ranges_and_english_phrases() {
        let c = ctx_sat_noon();

        let p = parse_nl_at_prefix("明天下午2点到4点", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));
        assert_eq!(p.start_time, Some(hm(14, 0)));
        assert_eq!(p.end_date, Some(d(2026, 12, 27)));
        assert_eq!(p.end_time, Some(hm(16, 0)));

        let p = parse_nl_at_prefix("09:00-10:30 评审", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 26));
        assert_eq!(p.start_time, Some(hm(9, 0)));
        assert_eq!(p.end_time, Some(hm(10, 30)));
        assert_eq!(p.matched_text, "09:00-10:30");

        let p = parse_nl_at_prefix("tomorrow 3pm", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));
        assert_eq!(p.start_time, Some(hm(15, 0)));

        let p = parse_nl_at_prefix("tomorrow 2pm to 4pm", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));
        assert_eq!(p.start_time, Some(hm(14, 0)));
        assert_eq!(p.end_date, Some(d(2026, 12, 27)));
        assert_eq!(p.end_time, Some(hm(16, 0)));

        let p = parse_nl_at_prefix("next friday", &c).unwrap();
        assert_eq!(p.date, d(2027, 1, 1));

        let p = parse_nl_at_prefix("in 2 hours", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 26));
        assert_eq!(p.start_time, Some(hm(14, 0)));

        let p = parse_nl_at_prefix("明天 3pm", &c).unwrap();
        assert_eq!(p.date, d(2026, 12, 27));
        assert_eq!(p.start_time, Some(hm(15, 0)));

        let p = parse_nl_at_prefix("2pm to 4pm #rust", &c).unwrap();
        assert_eq!(p.start_time, Some(hm(14, 0)));
        assert_eq!(p.end_time, Some(hm(16, 0)));
        assert_eq!(p.matched_text, "2pm to 4pm");

        // 非时间前缀不得误匹配
        assert!(parse_nl_at_prefix("重构代码", &c).is_none());
        assert!(parse_nl_at_prefix("todayxyz", &c).is_none());
    }

    #[test]
    fn fullwidth_offsets_midnight_24h_noon_ke_and_overnight() {
        let c = ctx_sat_noon();

        // P0-1: 全角冒号时间区间不 panic 且精确消费
        let fw_range = parse_nl_at_prefix("9：00-10：00 评审", &c).unwrap();
        assert_eq!(fw_range.date, d(2026, 12, 26));
        assert_eq!(fw_range.start_time, Some(hm(9, 0)));
        assert_eq!(fw_range.end_time, Some(hm(10, 0)));
        assert_eq!(fw_range.matched_text, "9：00-10：00");

        let fw_single = parse_nl_at_prefix("8：30 晨会", &c).unwrap();
        assert_eq!(fw_single.start_time, Some(hm(8, 30)));
        assert_eq!(fw_single.matched_text, "8：30");

        // P1-12: 晚上12点 / 今晚12点 应为次日 00:00
        let mid1 = parse_nl_at_prefix("今晚12点", &c).unwrap();
        assert_eq!(mid1.date, d(2026, 12, 27));
        assert_eq!(mid1.start_time, Some(hm(0, 0)));

        let mid2 = parse_nl_at_prefix("晚上12点", &c).unwrap();
        assert_eq!(mid2.date, d(2026, 12, 27));
        assert_eq!(mid2.start_time, Some(hm(0, 0)));

        // P2-12: 09:00-24:00 结束于次日 00:00
        let end24 = parse_nl_at_prefix("09:00-24:00 值班", &c).unwrap();
        assert_eq!(end24.date, d(2026, 12, 26));
        assert_eq!(end24.start_time, Some(hm(9, 0)));
        assert_eq!(end24.end_date, Some(d(2026, 12, 27)));
        assert_eq!(end24.end_time, Some(hm(0, 0)));

        // P2-14: 中午1点一刻 应为 13:15
        let noon_ke = parse_nl_at_prefix("中午1点一刻", &c).unwrap();
        assert_eq!(noon_ke.start_time, Some(hm(13, 15)));

        // P2-17: 跨午夜 13:00-1:00 应为次日 01:00
        let over = parse_nl_at_prefix("13:00-1:00 维护", &c).unwrap();
        assert_eq!(over.start_time, Some(hm(13, 0)));
        assert_eq!(over.end_date, Some(d(2026, 12, 27)));
        assert_eq!(over.end_time, Some(hm(1, 0)));
    }
}
