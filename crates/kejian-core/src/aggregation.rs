//! 时间聚合（`solidtime/rust/src/aggregation.rs` 迁入 + kejian 双口径扩展）。
//!
//! - [`get_aggregated_time_entries`]：solidtime `AggregationService` 语义
//!   原样迁入（12 分组键、tag 展开、tag 双计守卫、gap 填充）——任务累计
//!   口径；
//! - [`get_dual_aggregated_time_entries`] / [`wall_clock_seconds`]：D9 双口径
//!   ——同一分组下同时输出 `task_cumulative_seconds`（任务累计：条目时长
//!   求和）与 `wall_clock_seconds`（去重墙钟：区间合并后的真实流逝时间，
//!   并行计时的重叠段只计一次）。

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use uuid::Uuid;

use crate::db_enums::WeekdayEnum;
use crate::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use crate::entities::time_entries::Model as TimeEntry;

#[derive(Clone, Debug, serde::Serialize)]
pub struct AggregatedEntry {
    pub key: Option<String>,
    pub seconds: i64,
    pub cost: Option<i64>,
    pub grouped_type: Option<String>,
    pub grouped_data: Option<Vec<AggregatedEntry>>,
}

/// 序列化顶层结果：PHP 根节点不带 `key`（只有分组子项带），无子组时也省
/// `grouped_type`/`grouped_data`。
pub fn top_level_value(entry: &AggregatedEntry) -> serde_json::Value {
    let mut v = serde_json::to_value(entry).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        o.remove("key");
        if entry.grouped_data.is_none() {
            o.remove("grouped_type");
            o.remove("grouped_data");
        }
    }
    v
}

/// 一条 (entry, tag-key) 行——tag 分组把条目按 tag 展开多行，无 tag 条目给
/// 单行 NULL-tag（PHP CROSS JOIN LATERAL 形态）。
struct Row {
    group1: Option<String>,
    group2: Option<String>,
    seconds: i64,
    rate: Option<i32>,
}

fn week_start_date(date: NaiveDate, week_start: WeekdayEnum) -> NaiveDate {
    // PHP startOfWeek(carbonWeekDay)：目标周最近一次出现（含当日）。
    let target = week_start.carbon_week_day() % 7; // Sunday=0..Saturday=6
    let current = date.weekday().num_days_from_sunday() as i64;
    let delta = (current - target as i64 + 7) % 7;
    date - Duration::days(delta)
}

fn group_key(
    group: AggType,
    entry: &TimeEntry,
    tag: Option<&Uuid>,
    tz: &Tz,
    week_start: WeekdayEnum,
) -> Option<String> {
    let local = tz.from_utc_datetime(&entry.start).date_naive();
    match group {
        AggType::Day => Some(local.format("%Y-%m-%d").to_string()),
        AggType::Week => Some(
            week_start_date(local, week_start)
                .format("%Y-%m-%d")
                .to_string(),
        ),
        AggType::Month => Some(local.format("%Y-%m").to_string()),
        AggType::Year => Some(local.format("%Y").to_string()),
        AggType::User => Some(entry.user_id.to_string()),
        AggType::Project => entry.project_id.map(|id| id.to_string()),
        AggType::Task => entry.task_id.map(|id| id.to_string()),
        AggType::Client => entry.client_id.map(|id| id.to_string()),
        AggType::Billable => Some(if entry.billable { "1" } else { "0" }.to_string()),
        AggType::Description => Some(entry.description.clone()),
        AggType::Type => Some(entry.type_.clone()),
        AggType::Tag => tag.map(|id| id.to_string()),
    }
}

/// PHP getAggregatedTimeEntries（任务累计口径）。
#[allow(clippy::too_many_arguments)]
pub fn get_aggregated_time_entries(
    entries: &[TimeEntry],
    now: DateTime<Utc>,
    group1: Option<AggType>,
    group2: Option<AggType>,
    timezone: &str,
    week_start: WeekdayEnum,
    fill_gaps_in_time_groups: bool,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    show_billable_rate: bool,
) -> AggregatedEntry {
    let tz: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);

    let mut rows: Vec<Row> = Vec::new();
    for entry in entries {
        let end_value = entry.end_.unwrap_or_else(|| now.naive_utc());
        let seconds = (end_value - entry.start).num_seconds().max(0);
        let tag_expanded = group1 == Some(AggType::Tag) || group2 == Some(AggType::Tag);
        let tags: Vec<Option<Uuid>> = if tag_expanded {
            let ids = entry.tags_uuids();
            if ids.is_empty() {
                vec![None]
            } else {
                ids.into_iter().map(Some).collect()
            }
        } else {
            vec![None]
        };
        for tag in tags {
            rows.push(Row {
                group1: group1.and_then(|g| group_key(g, entry, tag.as_ref(), &tz, week_start)),
                group2: group2.and_then(|g| group_key(g, entry, tag.as_ref(), &tz, week_start)),
                seconds,
                rate: entry.billable_rate,
            });
        }
    }

    let cost_of = |seconds: i64, rate: Option<i32>| -> i64 {
        // PHP: round(sum(epoch * (coalesce(billable_rate,0)::float/60/60)))
        let rate = rate.unwrap_or(0) as f64;
        (seconds as f64 * rate / 3600.0).round() as i64
    };

    let Some(group1) = group1 else {
        // 无分组：单行总计。
        let seconds: i64 = rows.iter().map(|r| r.seconds).sum();
        let cost: i64 = rows.iter().map(|r| cost_of(r.seconds, r.rate)).sum();
        return AggregatedEntry {
            key: None,
            seconds,
            cost: show_billable_rate.then_some(cost),
            grouped_type: None,
            grouped_data: None,
        };
    };

    // 一级桶（按 key 有序，等价 SQL GROUP BY + ORDER BY）。
    let mut order1: Vec<String> = Vec::new();
    let mut buckets: std::collections::BTreeMap<String, Vec<&Row>> =
        std::collections::BTreeMap::new();
    for row in &rows {
        let key = row.group1.clone().unwrap_or_default();
        if !buckets.contains_key(&key) {
            order1.push(key.clone());
        }
        buckets.entry(key).or_default().push(row);
    }
    order1.sort();

    let mut total_seconds = 0i64;
    let mut total_cost = 0i64;
    let mut data: Vec<AggregatedEntry> = Vec::new();

    for key1 in &order1 {
        let bucket = &buckets[key1];
        let (seconds, cost, grouped_data) = if group2.is_some() {
            let mut sub: std::collections::BTreeMap<String, Vec<&&Row>> =
                std::collections::BTreeMap::new();
            for row in bucket {
                let k = row.group2.clone().unwrap_or_default();
                sub.entry(k).or_default().push(row);
            }
            let mut seconds = 0i64;
            let mut cost = 0i64;
            let mut inner = Vec::new();
            for (k, rows_k) in &sub {
                let s: i64 = rows_k.iter().map(|r| r.seconds).sum();
                let c: i64 = rows_k.iter().map(|r| cost_of(r.seconds, r.rate)).sum();
                inner.push(AggregatedEntry {
                    key: (!k.is_empty()).then(|| k.clone()),
                    seconds: s,
                    cost: show_billable_rate.then_some(c),
                    grouped_type: None,
                    grouped_data: None,
                });
                seconds += s;
                cost += c;
            }
            (seconds, cost, Some(inner))
        } else {
            let s: i64 = bucket.iter().map(|r| r.seconds).sum();
            let c: i64 = bucket.iter().map(|r| cost_of(r.seconds, r.rate)).sum();
            (s, c, None)
        };
        data.push(AggregatedEntry {
            key: (!key1.is_empty()).then(|| key1.clone()),
            seconds,
            cost: show_billable_rate.then_some(cost),
            grouped_type: group2.map(|g| g.value().to_string()),
            grouped_data,
        });
        total_seconds += seconds;
        total_cost += cost;
    }

    // Tag 双计守卫：总计时按"未展开"的原始条目求和（tag 展开会让多 tag
    // 条目重复计入总数）。分组内的值保持 PHP 的展开语义。
    if group1 == AggType::Tag || group2 == Some(AggType::Tag) {
        let (raw_s, raw_c) = raw_entry_totals(entries, now, &cost_of);
        total_seconds = raw_s;
        total_cost = raw_c;
    }

    if fill_gaps_in_time_groups
        && let (Some(start), Some(end)) = (start, end)
    {
        data = fill_gaps_in_time_groups_impl(data, group1, group2, &tz, week_start, start, end);
    }

    AggregatedEntry {
        key: None,
        seconds: total_seconds,
        cost: show_billable_rate.then_some(total_cost),
        grouped_type: Some(group1.value().to_string()),
        grouped_data: Some(data),
    }
}

fn raw_entry_totals(
    entries: &[TimeEntry],
    now: DateTime<Utc>,
    cost_of: &dyn Fn(i64, Option<i32>) -> i64,
) -> (i64, i64) {
    let mut seconds = 0i64;
    let mut cost = 0i64;
    for entry in entries {
        let end_value = entry.end_.unwrap_or_else(|| now.naive_utc());
        let s = (end_value - entry.start).num_seconds().max(0);
        seconds += s;
        cost += cost_of(s, entry.billable_rate);
    }
    (seconds, cost)
}

// ——— kejian 双口径（D9）———————————————————————————————————————

/// 双口径聚合条目：任务累计 vs 去重墙钟。
#[derive(Clone, Debug, serde::Serialize)]
pub struct DualAggregatedEntry {
    pub key: Option<String>,
    /// 任务累计口径：条目时长直接求和（并行计时各算各的）。
    pub task_cumulative_seconds: i64,
    /// 去重墙钟口径：区间合并后的并集时长（重叠段只计一次）。
    pub wall_clock_seconds: i64,
    pub cost: Option<i64>,
    pub grouped_type: Option<String>,
    pub grouped_data: Option<Vec<DualAggregatedEntry>>,
}

/// 区间合并（升序去重）：重叠/相接的区间并成一个。
pub fn merge_intervals(
    mut intervals: Vec<(NaiveDateTime, NaiveDateTime)>,
) -> Vec<(NaiveDateTime, NaiveDateTime)> {
    intervals.retain(|(s, e)| e > s);
    intervals.sort();
    let mut merged: Vec<(NaiveDateTime, NaiveDateTime)> = Vec::new();
    for (start, end) in intervals {
        match merged.last_mut() {
            Some((_, last_end)) if start <= *last_end => {
                if end > *last_end {
                    *last_end = end;
                }
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// 一组区间的去重墙钟秒数（运行中条目以 `now` 截断）。
pub fn wall_clock_seconds(intervals: &[(NaiveDateTime, NaiveDateTime)]) -> i64 {
    merge_intervals(intervals.to_vec())
        .iter()
        .map(|(s, e)| (*e - *s).num_seconds())
        .sum()
}

struct DualRow {
    group1: Option<String>,
    group2: Option<String>,
    interval: (NaiveDateTime, NaiveDateTime),
    rate: Option<i32>,
}

/// D9 双口径聚合：与 [`get_aggregated_time_entries`] 同参数，返回双秒数。
/// 分组内的 `task_cumulative_seconds` 保持 PHP 的 tag 展开语义；**总计**
/// 按未展开条目计算（tag 双计守卫）；`wall_clock_seconds` 天然免疫 tag
/// 展开（同一条目的重复区间合并后消失）。
#[allow(clippy::too_many_arguments)]
pub fn get_dual_aggregated_time_entries(
    entries: &[TimeEntry],
    now: DateTime<Utc>,
    group1: Option<AggType>,
    group2: Option<AggType>,
    timezone: &str,
    week_start: WeekdayEnum,
    show_billable_rate: bool,
) -> DualAggregatedEntry {
    let tz: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    let cost_of = |seconds: i64, rate: Option<i32>| -> i64 {
        let rate = rate.unwrap_or(0) as f64;
        (seconds as f64 * rate / 3600.0).round() as i64
    };

    let mut rows: Vec<DualRow> = Vec::new();
    for entry in entries {
        let end_value = entry.end_.unwrap_or_else(|| now.naive_utc());
        let (s, e) = if end_value < entry.start {
            (end_value, entry.start)
        } else {
            (entry.start, end_value)
        };
        let tag_expanded = group1 == Some(AggType::Tag) || group2 == Some(AggType::Tag);
        let tags: Vec<Option<Uuid>> = if tag_expanded {
            let ids = entry.tags_uuids();
            if ids.is_empty() {
                vec![None]
            } else {
                ids.into_iter().map(Some).collect()
            }
        } else {
            vec![None]
        };
        for tag in tags {
            rows.push(DualRow {
                group1: group1.and_then(|g| group_key(g, entry, tag.as_ref(), &tz, week_start)),
                group2: group2.and_then(|g| group_key(g, entry, tag.as_ref(), &tz, week_start)),
                interval: (s, e),
                rate: entry.billable_rate,
            });
        }
    }

    // 桶聚合 helper（nested fn：跨调用点复用引用生命周期）。
    fn bucketize(
        rows: &[&DualRow],
        cost_of: &dyn Fn(i64, Option<i32>) -> i64,
    ) -> (i64, i64, i64) {
        let cumulative: i64 = rows
            .iter()
            .map(|r| (r.interval.1 - r.interval.0).num_seconds().max(0))
            .sum();
        let wall =
            wall_clock_seconds(&rows.iter().map(|r| r.interval).collect::<Vec<_>>());
        let cost: i64 = rows
            .iter()
            .map(|r| cost_of((r.interval.1 - r.interval.0).num_seconds().max(0), r.rate))
            .sum();
        (cumulative, wall, cost)
    }

    let Some(group1) = group1 else {
        // 无分组总计：墙钟用未展开条目的并集。
        let raw_intervals: Vec<(NaiveDateTime, NaiveDateTime)> = entries
            .iter()
            .map(|e| {
                let ev = e.end_.unwrap_or_else(|| now.naive_utc());
                if ev < e.start {
                    (ev, e.start)
                } else {
                    (e.start, ev)
                }
            })
            .collect();
        let cumulative: i64 = raw_intervals
            .iter()
            .map(|(s, e)| (*e - *s).num_seconds().max(0))
            .sum();
        let cost: i64 = entries
            .iter()
            .map(|e| {
                let ev = e.end_.unwrap_or_else(|| now.naive_utc());
                cost_of((ev - e.start).num_seconds().max(0), e.billable_rate)
            })
            .sum();
        return DualAggregatedEntry {
            key: None,
            task_cumulative_seconds: cumulative,
            wall_clock_seconds: wall_clock_seconds(&raw_intervals),
            cost: show_billable_rate.then_some(cost),
            grouped_type: None,
            grouped_data: None,
        };
    };

    let mut buckets: std::collections::BTreeMap<String, Vec<&DualRow>> =
        std::collections::BTreeMap::new();
    for row in &rows {
        buckets
            .entry(row.group1.clone().unwrap_or_default())
            .or_default()
            .push(row);
    }

    let mut total_cum = 0i64;
    let mut total_cost = 0i64;
    let mut all_intervals: Vec<(NaiveDateTime, NaiveDateTime)> = Vec::new();
    let mut data: Vec<DualAggregatedEntry> = Vec::new();

    for (key1, bucket) in &buckets {
        // 一级桶墙钟 = 桶内全部区间并集（与子组无关）。
        let bucket_intervals: Vec<(NaiveDateTime, NaiveDateTime)> =
            bucket.iter().map(|r| r.interval).collect();
        let wall = wall_clock_seconds(&bucket_intervals);

        let (seconds, cost, grouped_data) = if group2.is_some() {
            let mut sub: std::collections::BTreeMap<String, Vec<&&DualRow>> =
                std::collections::BTreeMap::new();
            for row in bucket {
                sub.entry(row.group2.clone().unwrap_or_default())
                    .or_default()
                    .push(row);
            }
            let mut seconds = 0i64;
            let mut cost = 0i64;
            let mut inner = Vec::new();
            for (k, rows_k) in &sub {
                let sub_rows: Vec<&DualRow> = rows_k.iter().map(|r| **r).collect();
                let (s, w, c) = bucketize(&sub_rows, &cost_of);
                inner.push(DualAggregatedEntry {
                    key: (!k.is_empty()).then(|| k.clone()),
                    task_cumulative_seconds: s,
                    wall_clock_seconds: w,
                    cost: show_billable_rate.then_some(c),
                    grouped_type: None,
                    grouped_data: None,
                });
                seconds += s;
                cost += c;
            }
            (seconds, cost, Some(inner))
        } else {
            let (s, _w, c) = bucketize(bucket, &cost_of);
            (s, c, None)
        };
        data.push(DualAggregatedEntry {
            key: (!key1.is_empty()).then(|| key1.clone()),
            task_cumulative_seconds: seconds,
            wall_clock_seconds: wall,
            cost: show_billable_rate.then_some(cost),
            grouped_type: group2.map(|g| g.value().to_string()),
            grouped_data,
        });
        total_cum += seconds;
        total_cost += cost;
        all_intervals.extend(bucket.iter().map(|r| r.interval));
    }

    // tag 展开不影响墙钟总计；累计总计按未展开条目。
    if group1 == AggType::Tag || group2 == Some(AggType::Tag) {
        let (raw_s, raw_c) = raw_entry_totals(entries, now, &cost_of);
        total_cum = raw_s;
        total_cost = raw_c;
    }

    DualAggregatedEntry {
        key: None,
        task_cumulative_seconds: total_cum,
        wall_clock_seconds: wall_clock_seconds(&all_intervals),
        cost: show_billable_rate.then_some(total_cost),
        grouped_type: Some(group1.value().to_string()),
        grouped_data: Some(data),
    }
}

/// PHP fillGapsInTimeGroups：start/end 间（报表时区）每个时间槽一个桶，
/// 零填充；递归填充子组。
fn fill_gaps_in_time_groups_impl(
    data: Vec<AggregatedEntry>,
    group: AggType,
    sub_group: Option<AggType>,
    tz: &Tz,
    week_start: WeekdayEnum,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Vec<AggregatedEntry> {
    let interval = group.to_interval();
    let Some(interval) = interval else {
        // 非时间分组：只递归子组。
        return data
            .into_iter()
            .map(|mut item| {
                if let Some(sub) = sub_group
                    && let Some(inner) = item.grouped_data.take()
                {
                    item.grouped_data = Some(fill_gaps_in_time_groups_impl(
                        inner, sub, None, tz, week_start, start, end,
                    ));
                }
                item
            })
            .collect();
    };

    let slots = time_slots_between(start, end, tz, week_start, interval);
    let mut filled = Vec::new();
    for slot in &slots {
        let found = data
            .iter()
            .find(|item| item.key.as_deref() == Some(slot.as_str()))
            .cloned();
        match found {
            Some(mut found_set) => {
                if let Some(sub) = sub_group
                    && let Some(inner) = found_set.grouped_data.take()
                {
                    found_set.grouped_data = Some(fill_gaps_in_time_groups_impl(
                        inner, sub, None, tz, week_start, start, end,
                    ));
                }
                filled.push(found_set);
            }
            None => filled.push(AggregatedEntry {
                key: Some(slot.clone()),
                seconds: 0,
                cost: Some(0),
                grouped_type: sub_group.map(|g| g.value().to_string()),
                grouped_data: sub_group.map(|_| vec![]),
            }),
        }
    }
    filled
}

fn time_slots_between(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    tz: &Tz,
    week_start: WeekdayEnum,
    interval: crate::db_enums::time_entry_aggregation_type::TimeEntryAggregationTypeInterval,
) -> Vec<String> {
    use crate::db_enums::time_entry_aggregation_type::TimeEntryAggregationTypeInterval as I;
    if start > end {
        return vec![];
    }
    let mut slots = Vec::new();
    let end_local = end.with_timezone(tz).date_naive();
    let mut current = start.with_timezone(tz).date_naive();
    const MAX_FILL_GAPS_SLOTS: usize = 4096;
    match interval {
        I::Day => {
            while current < end_local && slots.len() < MAX_FILL_GAPS_SLOTS {
                slots.push(current.format("%Y-%m-%d").to_string());
                current += Duration::days(1);
            }
        }
        I::Week => {
            current = week_start_date(current, week_start);
            while current < end_local && slots.len() < MAX_FILL_GAPS_SLOTS {
                slots.push(current.format("%Y-%m-%d").to_string());
                current += Duration::weeks(1);
            }
        }
        I::Month => {
            while current < end_local && slots.len() < MAX_FILL_GAPS_SLOTS {
                slots.push(current.format("%Y-%m").to_string());
                let (y, m) = (current.year(), current.month());
                current = if m == 12 {
                    match NaiveDate::from_ymd_opt(y + 1, 1, 1) {
                        Some(d) => d,
                        None => break,
                    }
                } else {
                    match NaiveDate::from_ymd_opt(y, m + 1, 1) {
                        Some(d) => d,
                        None => break,
                    }
                };
            }
        }
        I::Year => {
            while current < end_local && slots.len() < MAX_FILL_GAPS_SLOTS {
                slots.push(current.format("%Y").to_string());
                current = match NaiveDate::from_ymd_opt(current.year() + 1, 1, 1) {
                    Some(d) => d,
                    None => break,
                };
            }
        }
    }
    slots
}

/// IntervalService::format for CSV exports: "H:MM:SS".
pub fn format_interval_hms(seconds: Option<i64>) -> String {
    match seconds {
        Some(secs) => {
            let h = secs / 3600;
            let m = (secs % 3600) / 60;
            let s = secs % 60;
            format!("{h}:{m:02}:{s:02}")
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::entity::prelude::*;

    fn entry(start: &str, end: Option<&str>) -> TimeEntry {
        let start = NaiveDateTime::parse_from_str(start, "%Y-%m-%dT%H:%M:%S").unwrap();
        let end_ = end
            .map(|e| NaiveDateTime::parse_from_str(e, "%Y-%m-%dT%H:%M:%S").unwrap());
        TimeEntry {
            id: Uuid::new_v4(),
            description: "d".into(),
            start,
            end_,
            billable_rate: None,
            billable: false,
            type_: "work".into(),
            tags: Json::Array(vec![]),
            user_id: Uuid::new_v4(),
            member_id: Uuid::new_v4(),
            is_imported: false,
            still_active_email_sent_at: None,
            created_at: None,
            updated_at: None,
            organization_id: Uuid::new_v4(),
            project_id: None,
            client_id: None,
            task_id: None,
            color: None,
            sync_seq: 0,
            sync_version: 0,
            deleted_at: None,
            last_modified_by: None,
            last_device_id: None,
        }
    }

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap()
    }

    #[test]
    fn merge_intervals_dedups_overlaps() {
        let merged = merge_intervals(vec![
            (
                NaiveDateTime::parse_from_str("2026-12-26T09:00:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-12-26T11:00:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
            ),
            (
                NaiveDateTime::parse_from_str("2026-12-26T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-12-26T10:30:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
            ),
            (
                NaiveDateTime::parse_from_str("2026-12-26T11:00:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
                NaiveDateTime::parse_from_str("2026-12-26T12:00:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
            ),
        ]);
        assert_eq!(merged.len(), 1, "交叉+相接全部并成一个");
        assert_eq!(
            (merged[0].1 - merged[0].0).num_seconds(),
            3 * 3600,
            "墙钟 3h（不是 3.5h）"
        );
    }

    #[test]
    fn dual_metrics_cross_intervals() {
        // 并行计时两条交叉：09-11 与 10-12 → 累计 4h，墙钟 3h。
        let entries = vec![
            entry("2026-12-26T09:00:00", Some("2026-12-26T11:00:00")),
            entry("2026-12-26T10:00:00", Some("2026-12-26T12:00:00")),
        ];
        let dual = get_dual_aggregated_time_entries(
            &entries,
            now(),
            None,
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
        );
        assert_eq!(dual.task_cumulative_seconds, 4 * 3600);
        assert_eq!(dual.wall_clock_seconds, 3 * 3600);

        // 分组口径：按天分组同样双值。
        let grouped = get_dual_aggregated_time_entries(
            &entries,
            now(),
            Some(AggType::Day),
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
        );
        let bucket = &grouped.grouped_data.as_ref().unwrap()[0];
        assert_eq!(bucket.key.as_deref(), Some("2026-12-26"));
        assert_eq!(bucket.task_cumulative_seconds, 4 * 3600);
        assert_eq!(bucket.wall_clock_seconds, 3 * 3600);
        assert_eq!(grouped.task_cumulative_seconds, 4 * 3600);
        assert_eq!(grouped.wall_clock_seconds, 3 * 3600);
    }

    #[test]
    fn cumulative_matches_solidtime_semantics() {
        // 两条完成 + 一条运行中（now 截断为 4h；其区间覆盖前两条）。
        let entries = vec![
            entry("2026-12-26T09:00:00", Some("2026-12-26T10:00:00")),
            entry("2026-12-26T09:30:00", Some("2026-12-26T09:45:00")),
            entry("2026-12-26T08:00:00", None), // 运行中 → now(12:00) 截断
        ];
        let agg = get_aggregated_time_entries(
            &entries,
            now(),
            Some(AggType::Day),
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
            None,
            None,
            false,
        );
        assert_eq!(agg.seconds, 3600 + 900 + 4 * 3600);
        let dual = get_dual_aggregated_time_entries(
            &entries,
            now(),
            Some(AggType::Day),
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
        );
        assert_eq!(dual.task_cumulative_seconds, agg.seconds);
        assert_eq!(dual.wall_clock_seconds, 4 * 3600, "子区间被并掉");
    }

    #[test]
    fn fill_gaps_zero_fills_time_slots() {
        let entries = vec![entry("2026-12-24T09:00:00", Some("2026-12-24T10:00:00"))];
        let agg = get_aggregated_time_entries(
            &entries,
            now(),
            Some(AggType::Day),
            None,
            "UTC",
            WeekdayEnum::Monday,
            true,
            Some(Utc.with_ymd_and_hms(2026, 12, 24, 0, 0, 0).unwrap()),
            Some(Utc.with_ymd_and_hms(2026, 12, 27, 0, 0, 0).unwrap()),
            false,
        );
        let data = agg.grouped_data.unwrap();
        assert_eq!(data.len(), 3, "三天槽位");
        assert_eq!(data[0].seconds, 3600);
        assert_eq!(data[1].seconds, 0);
        assert_eq!(data[2].seconds, 0);
    }

    #[test]
    fn hms_formatting() {
        assert_eq!(format_interval_hms(Some(3661)), "1:01:01");
        assert_eq!(format_interval_hms(None), "");
    }
}
