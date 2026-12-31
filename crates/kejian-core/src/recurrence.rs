//! 任务重复规则引擎（纯领域模块，零 IO）。
//!
//! 规范化字符串格式：
//! - `"daily"` — 每日
//! - `"weekdays"` — 工作日（周一至周五）
//! - `"weekly:1,3,5"` — 每周指定星期（1=周一 … 7=周日，升序去重）
//! - `"monthly:15"` — 每月指定日（1..=31，短月自动夹逼到月末）
//! - `"interval:3d"` — 每隔 N 天（1..=365）
//! - `"after_done:7d"` — 完成后 N 天（1..=365）

use chrono::{Datelike, Duration, NaiveDate, Weekday};

use crate::error::{KejianError, KejianResult};

/// 界面下拉预设选项（canonical 值, 中文标签）。
pub const PRESET_RECURRENCE_OPTIONS: &[(&str, &str)] = &[
    ("", "不重复"),
    ("daily", "每日"),
    ("weekdays", "工作日 (一至五)"),
    ("weekly:1,3,5", "每周一三五"),
    ("weekly:1", "每周一"),
    ("monthly:1", "每月1日"),
    ("interval:3d", "每3天"),
    ("after_done:7d", "完成后7天"),
];

/// 解析后的任务/习惯重复规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecurrenceRule {
    Daily,
    Weekdays,
    /// 1 = 周一 ..= 7 = 周日，非空、已升序去重。
    Weekly(Vec<u8>),
    /// 1..=31，短月自动夹逼至当月最后一天。
    Monthly(u8),
    /// 每隔 N 天（1..=365）。
    IntervalDays(u16),
    /// 完成后 N 天（1..=365）。
    AfterCompletionDays(u16),
}

impl RecurrenceRule {
    /// 解析规则字符串；空串或非法格式返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        if s.is_empty() {
            return None;
        }
        match s.as_str() {
            "daily" => return Some(Self::Daily),
            "weekdays" => return Some(Self::Weekdays),
            _ => {}
        }
        if let Some(rest) = s.strip_prefix("weekly:") {
            let mut days = Vec::new();
            for part in rest.split(',') {
                let d: u8 = part.trim().parse().ok()?;
                if !(1..=7).contains(&d) {
                    return None;
                }
                days.push(d);
            }
            if days.is_empty() {
                return None;
            }
            days.sort_unstable();
            days.dedup();
            return Some(Self::Weekly(days));
        }
        if let Some(rest) = s.strip_prefix("monthly:") {
            let d: u8 = rest.trim().parse().ok()?;
            if !(1..=31).contains(&d) {
                return None;
            }
            return Some(Self::Monthly(d));
        }
        if let Some(rest) = s.strip_prefix("interval:") {
            let num = rest.trim().strip_suffix('d').unwrap_or(rest.trim());
            let n: u16 = num.parse().ok()?;
            if !(1..=365).contains(&n) {
                return None;
            }
            return Some(Self::IntervalDays(n));
        }
        if let Some(rest) = s.strip_prefix("after_done:") {
            let num = rest.trim().strip_suffix('d').unwrap_or(rest.trim());
            let n: u16 = num.parse().ok()?;
            if !(1..=365).contains(&n) {
                return None;
            }
            return Some(Self::AfterCompletionDays(n));
        }
        None
    }

    /// 导出规范化存储字符串。
    pub fn as_canonical(&self) -> String {
        match self {
            Self::Daily => "daily".into(),
            Self::Weekdays => "weekdays".into(),
            Self::Weekly(days) => {
                let joined = days
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                format!("weekly:{joined}")
            }
            Self::Monthly(d) => format!("monthly:{d}"),
            Self::IntervalDays(n) => format!("interval:{n}d"),
            Self::AfterCompletionDays(n) => format!("after_done:{n}d"),
        }
    }

    /// 中文展示标签。
    pub fn label_zh(&self) -> String {
        match self {
            Self::Daily => "每日".into(),
            Self::Weekdays => "工作日".into(),
            Self::Weekly(days) => {
                let labels: Vec<&str> = days
                    .iter()
                    .map(|d| match d {
                        1 => "一",
                        2 => "二",
                        3 => "三",
                        4 => "四",
                        5 => "五",
                        6 => "六",
                        _ => "日",
                    })
                    .collect();
                format!("每周{}", labels.join("·"))
            }
            Self::Monthly(d) => format!("每月{d}日"),
            Self::IntervalDays(n) => format!("每{n}天"),
            Self::AfterCompletionDays(n) => format!("完成后{n}天"),
        }
    }

    /// 判断给定日期是否应执行该规则（用于功课到期判定；间隔/完成后规则默认每日提示）。
    pub fn is_due_on(&self, date: NaiveDate) -> bool {
        let wd = date.weekday().number_from_monday() as u8;
        match self {
            Self::Daily | Self::IntervalDays(_) | Self::AfterCompletionDays(_) => true,
            Self::Weekdays => (1..=5).contains(&wd),
            Self::Weekly(days) => days.binary_search(&wd).is_ok(),
            Self::Monthly(target) => {
                let last = days_in_month(date.year(), date.month());
                date.day() == (*target as u32).min(last)
            }
        }
    }

    /// 计算下一次应到期日期。
    /// - `anchor`: 原任务的计划/截止日期（若无则传 `completed_on`）；
    /// - `completed_on`: 实际完成日期（用于 `AfterCompletionDays`）。
    pub fn next_date(&self, anchor: NaiveDate, completed_on: NaiveDate) -> NaiveDate {
        let base = anchor.max(completed_on);
        match self {
            Self::Daily => base + Duration::days(1),
            Self::Weekdays => {
                let mut d = base + Duration::days(1);
                while matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
                    d += Duration::days(1);
                }
                d
            }
            Self::Weekly(days) => {
                let cur = base.weekday().number_from_monday() as u8;
                let delta = if let Some(&next_same_week) = days.iter().find(|&&wd| wd > cur) {
                    i64::from(next_same_week - cur)
                } else {
                    i64::from(7 - cur + days[0])
                };
                base + Duration::days(delta)
            }
            Self::Monthly(target) => {
                // 若本月夹逼后的目标日尚未到来（如月初提前完成当月15日任务），先落在当月而非跳到下月
                let clamped_this = (*target as u32).min(days_in_month(base.year(), base.month()));
                if base.day() < clamped_this {
                    return NaiveDate::from_ymd_opt(base.year(), base.month(), clamped_this)
                        .unwrap_or(base + Duration::days(30));
                }
                let (next_y, next_m) = if base.month() == 12 {
                    (base.year() + 1, 1)
                } else {
                    (base.year(), base.month() + 1)
                };
                let max_d = days_in_month(next_y, next_m);
                let clamped = (*target as u32).min(max_d);
                NaiveDate::from_ymd_opt(next_y, next_m, clamped)
                    .unwrap_or(base + Duration::days(30))
            }
            Self::IntervalDays(n) => base + Duration::days(i64::from(*n)),
            Self::AfterCompletionDays(n) => completed_on + Duration::days(i64::from(*n)),
        }
    }
}

/// 判断某年某月有多少天（正确处理闰年 2 月 29 天）。
pub fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(30)
}

/// 校验并规范化外部传入的重复规则字段（空串视为 `None`）。
pub fn normalize_recurrence_rule(raw: Option<&str>) -> KejianResult<Option<String>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => RecurrenceRule::parse(s)
            .map(|r| Some(r.as_canonical()))
            .ok_or_else(|| {
                KejianError::BadRequest(format!(
                    "invalid recurrence_rule: {s} (expected daily|weekdays|weekly:1,3,5|monthly:15|interval:3d|after_done:7d)"
                ))
            }),
    }
}

/// 将存储规则串格式化为中文简短标签。
pub fn format_recurrence_label(raw: Option<&str>) -> Option<String> {
    raw.and_then(RecurrenceRule::parse).map(|r| r.label_zh())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_roundtrip_and_invalid_rejected() {
        for raw in [
            "daily",
            "weekdays",
            "weekly:5,1,3,1",
            "monthly:31",
            "interval:3d",
            "after_done:7d",
        ] {
            let parsed = RecurrenceRule::parse(raw).expect(raw);
            let canon = parsed.as_canonical();
            assert_eq!(RecurrenceRule::parse(&canon), Some(parsed));
        }
        assert_eq!(
            RecurrenceRule::parse("weekly:5,1,3,1").unwrap().as_canonical(),
            "weekly:1,3,5"
        );
        for bad in [
            "",
            "yearly",
            "weekly:0",
            "weekly:8",
            "weekly:",
            "monthly:0",
            "monthly:32",
            "interval:0d",
            "interval:366d",
            "after_done:0d",
        ] {
            assert_eq!(RecurrenceRule::parse(bad), None, "should reject {bad}");
        }
        assert!(normalize_recurrence_rule(Some("   ")).unwrap().is_none());
        assert!(normalize_recurrence_rule(Some("bad")).is_err());
    }

    #[test]
    fn weekdays_and_weekly_wrap_around() {
        let fri = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let mon = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        assert_eq!(RecurrenceRule::Weekdays.next_date(fri, fri), mon);

        let rule = RecurrenceRule::Weekly(vec![1, 3, 5]);
        assert_eq!(rule.next_date(fri, fri), mon);
        let wed = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(rule.next_date(mon, mon), wed);
        assert!(rule.is_due_on(fri));
        assert!(!rule.is_due_on(NaiveDate::from_ymd_opt(2026, 12, 26).unwrap()));
    }

    #[test]
    fn monthly_clamps_to_leap_and_non_leap_february() {
        let rule = RecurrenceRule::Monthly(31);
        let jan_2024 = NaiveDate::from_ymd_opt(2024, 1, 31).unwrap();
        assert_eq!(
            rule.next_date(jan_2024, jan_2024),
            NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
        );
        let jan_2026 = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        assert_eq!(
            rule.next_date(jan_2026, jan_2026),
            NaiveDate::from_ymd_opt(2026, 2, 28).unwrap()
        );
        assert!(rule.is_due_on(NaiveDate::from_ymd_opt(2026, 2, 28).unwrap()));
        assert!(!rule.is_due_on(NaiveDate::from_ymd_opt(2026, 2, 27).unwrap()));

        // 月初触发当月尚未到达的目标日（P1-1 回归）
        let m15 = RecurrenceRule::Monthly(15);
        let dec_1 = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert_eq!(
            m15.next_date(dec_1, dec_1),
            NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()
        );
        let dec_15 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        assert_eq!(
            m15.next_date(dec_15, dec_15),
            NaiveDate::from_ymd_opt(2027, 1, 15).unwrap()
        );
    }

    #[test]
    fn after_completion_uses_completed_date() {
        let rule = RecurrenceRule::AfterCompletionDays(7);
        let old_due = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let done_on = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        assert_eq!(
            rule.next_date(old_due, done_on),
            NaiveDate::from_ymd_opt(2026, 12, 17).unwrap()
        );
    }
}
