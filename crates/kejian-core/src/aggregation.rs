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

fn bucket_key_for_date(
    group: AggType,
    local: NaiveDate,
    entry: &TimeEntry,
    tag: Option<&Uuid>,
    week_start: WeekdayEnum,
) -> Option<String> {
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

fn is_time_group(g: Option<AggType>) -> bool {
    matches!(
        g,
        Some(AggType::Day | AggType::Week | AggType::Month | AggType::Year)
    )
}

/// 将 UTC 区间 `[start_utc, end_utc)` 按指定时区的本地 00:00 切分为逐日片段
/// `(local_date, slice_start_utc_naive, slice_end_utc_naive)`。
/// 跨 DST 边界时采用 `.earliest()` 安全换算，并限制最大循环天数以防异常脏数据死循环。
pub fn split_interval_by_local_day(
    start_utc: NaiveDateTime,
    end_utc: NaiveDateTime,
    tz: &Tz,
) -> Vec<(NaiveDate, NaiveDateTime, NaiveDateTime)> {
    if end_utc <= start_utc {
        return Vec::new();
    }
    const MAX_DAYS: usize = 3660;
    let mut out = Vec::new();
    let mut cur = start_utc;
    while cur < end_utc && out.len() < MAX_DAYS {
        let local_date = tz.from_utc_datetime(&cur).date_naive();
        let next_date = local_date + Duration::days(1);
        let next_midnight_local = next_date.and_hms_opt(0, 0, 0).expect("00:00:00 valid");
        let next_midnight_utc = tz
            .from_local_datetime(&next_midnight_local)
            .earliest()
            .or_else(|| {
                // 夏季午夜跳变型时区（如 America/Havana 春季 00:00 不存在）向后探测有效时刻
                (1..=3).find_map(|h| {
                    tz.from_local_datetime(&(next_midnight_local + Duration::hours(h)))
                        .earliest()
                })
            })
            .map(|dt| dt.naive_utc())
            .filter(|&dt| dt > cur)
            .unwrap_or_else(|| cur + Duration::days(1));
        let slice_end = end_utc.min(next_midnight_utc);
        if slice_end > cur {
            out.push((local_date, cur, slice_end));
        }
        if slice_end <= cur {
            break;
        }
        cur = slice_end;
    }
    if cur < end_utc {
        tracing::warn!(
            start_utc = %start_utc,
            end_utc = %end_utc,
            stopped_at = %cur,
            max_days = MAX_DAYS,
            tz = %tz,
            "split_interval_by_local_day truncated interval at MAX_DAYS"
        );
    }
    out
}

/// 将 UTC 区间 `[start_utc, end_utc)` 按固定时区偏移（如 `chrono::Local`）切分为逐日片段
/// `(local_date, slice_start_utc_naive, slice_end_utc_naive)`。
pub fn split_interval_by_fixed_offset(
    start_utc: NaiveDateTime,
    end_utc: NaiveDateTime,
    offset: chrono::FixedOffset,
) -> Vec<(NaiveDate, NaiveDateTime, NaiveDateTime)> {
    if end_utc <= start_utc {
        return Vec::new();
    }
    const MAX_DAYS: usize = 3660;
    let mut out = Vec::new();
    let mut cur = start_utc;
    while cur < end_utc && out.len() < MAX_DAYS {
        let local_date = (cur + offset).date();
        let next_date = local_date + Duration::days(1);
        let next_midnight_utc =
            next_date.and_hms_opt(0, 0, 0).expect("00:00:00 valid") - offset;
        let slice_end = end_utc.min(next_midnight_utc);
        if slice_end > cur {
            out.push((local_date, cur, slice_end));
        }
        if slice_end <= cur {
            break;
        }
        cur = slice_end;
    }
    if cur < end_utc {
        tracing::warn!(
            start_utc = %start_utc,
            end_utc = %end_utc,
            stopped_at = %cur,
            max_days = MAX_DAYS,
            "split_interval_by_fixed_offset truncated interval at MAX_DAYS"
        );
    }
    out
}

/// PHP getAggregatedTimeEntries（任务累计口径；按时间分组时自动按本地 00:00 切分跨日区间）。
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
    let split_by_day = is_time_group(group1) || is_time_group(group2);

    let mut rows: Vec<Row> = Vec::new();
    for entry in entries {
        let end_value = entry.end_.unwrap_or_else(|| now.naive_utc());
        let total_secs = (end_value - entry.start).num_seconds().max(0);
        let slices: Vec<(NaiveDate, i64)> = if split_by_day && end_value > entry.start {
            split_interval_by_local_day(entry.start, end_value, &tz)
                .into_iter()
                .map(|(d, ss, se)| (d, (se - ss).num_seconds().max(0)))
                .collect()
        } else {
            vec![(tz.from_utc_datetime(&entry.start).date_naive(), total_secs)]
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
        for (local_date, seconds) in slices {
            for tag in &tags {
                rows.push(Row {
                    group1: group1.and_then(|g| {
                        bucket_key_for_date(g, local_date, entry, tag.as_ref(), week_start)
                    }),
                    group2: group2.and_then(|g| {
                        bucket_key_for_date(g, local_date, entry, tag.as_ref(), week_start)
                    }),
                    seconds,
                    rate: entry.billable_rate,
                });
            }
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
    let split_by_day = is_time_group(group1) || is_time_group(group2);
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
        let slices: Vec<(NaiveDate, (NaiveDateTime, NaiveDateTime))> =
            if split_by_day && e > s {
                split_interval_by_local_day(s, e, &tz)
                    .into_iter()
                    .map(|(d, ss, se)| (d, (ss, se)))
                    .collect()
            } else {
                vec![(tz.from_utc_datetime(&s).date_naive(), (s, e))]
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
        for (local_date, iv) in slices {
            for tag in &tags {
                rows.push(DualRow {
                    group1: group1.and_then(|g| {
                        bucket_key_for_date(g, local_date, entry, tag.as_ref(), week_start)
                    }),
                    group2: group2.and_then(|g| {
                        bucket_key_for_date(g, local_date, entry, tag.as_ref(), week_start)
                    }),
                    interval: iv,
                    rate: entry.billable_rate,
                });
            }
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

// ——— GitHub 风格活动热力图（工时 / 笔记 / 任务 / 综合）————————————

/// 活动热力图统计口径。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeatmapMetric {
    #[default]
    Combined,
    Time,
    Notes,
    Tasks,
}

impl HeatmapMetric {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Combined => "combined",
            Self::Time => "time",
            Self::Notes => "notes",
            Self::Tasks => "tasks",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "time" | "hours" | "工时" => Self::Time,
            "notes" | "note" | "笔记" => Self::Notes,
            "tasks" | "task" | "任务" => Self::Tasks,
            _ => Self::Combined,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Combined => "综合",
            Self::Time => "工时",
            Self::Notes => "笔记",
            Self::Tasks => "任务",
        }
    }
}

/// 活动热力图单日数据。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HeatmapDay {
    pub date: NaiveDate,
    /// 当日去重墙钟分钟数（跨午夜按本地日切分；有活动 >0s 至少记 1 分钟）。
    pub time_minutes: u32,
    /// 当日活跃笔记数（按 `(date, note_id)` 去重统计创建/修改/历史版本）。
    pub note_count: u32,
    /// 当日完成任务数。
    pub task_done_count: u32,
    /// 综合活跃分：工时每 30 分钟 1 分 + 笔记 * 2 + 完成任务 * 2。
    pub combined_score: u32,
}

/// 所选口径下的热力图汇总指标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeatmapSummary {
    pub active_days: usize,
    pub current_streak: usize,
    pub longest_streak: usize,
}

/// 近一年 GitHub 风格活动热力图数据快照（通常 53 周 × 7 天）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActivityHeatmap {
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub days: Vec<HeatmapDay>,
    pub total_time_minutes: u64,
    pub total_notes: u64,
    pub total_tasks_done: u64,
}

impl Default for ActivityHeatmap {
    fn default() -> Self {
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid date");
        Self {
            start_date: d,
            end_date: d,
            days: Vec::new(),
            total_time_minutes: 0,
            total_notes: 0,
            total_tasks_done: 0,
        }
    }
}

impl ActivityHeatmap {
    pub fn metric_value(day: &HeatmapDay, metric: HeatmapMetric) -> u32 {
        match metric {
            HeatmapMetric::Combined => day.combined_score,
            HeatmapMetric::Time => day.time_minutes,
            HeatmapMetric::Notes => day.note_count,
            HeatmapMetric::Tasks => day.task_done_count,
        }
    }

    /// 计算所选口径下每个日期对应的强度等级 `0..=4`（基于 P95 去极值自适应四档）。
    pub fn levels_for(&self, metric: HeatmapMetric) -> Vec<u8> {
        let vals: Vec<u32> = self
            .days
            .iter()
            .map(|d| Self::metric_value(d, metric))
            .collect();
        let mut nonzero: Vec<u32> = vals.iter().copied().filter(|&v| v > 0).collect();
        if nonzero.is_empty() {
            return vec![0; vals.len()];
        }
        nonzero.sort_unstable();
        let p95_idx = ((nonzero.len() - 1) * 95) / 100;
        let p95 = nonzero[p95_idx].max(1);
        vals.into_iter()
            .map(|v| {
                if v == 0 {
                    0
                } else if p95 <= 4 {
                    v.min(4) as u8
                } else {
                    let scaled = (v as f64 / p95 as f64 * 4.0).ceil() as i32;
                    scaled.clamp(1, 4) as u8
                }
            })
            .collect()
    }

    /// 计算活跃天数、当前连续天数（容忍今天尚无活动从昨天起算）与最长连续天数。
    pub fn summary_for(&self, metric: HeatmapMetric) -> HeatmapSummary {
        let mut active_days = 0usize;
        let mut longest = 0usize;
        let mut run = 0usize;
        for d in &self.days {
            if Self::metric_value(d, metric) > 0 {
                active_days += 1;
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        let mut current = 0usize;
        let mut iter = self.days.iter().rev();
        if let Some(last) = iter.next() {
            if Self::metric_value(last, metric) > 0 {
                current = 1;
                for d in iter {
                    if Self::metric_value(d, metric) > 0 {
                        current += 1;
                    } else {
                        break;
                    }
                }
            } else {
                // 今天尚未产生记录时，允许延续截至昨天的连续记录
                for d in iter {
                    if Self::metric_value(d, metric) > 0 {
                        current += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        HeatmapSummary {
            active_days,
            current_streak: current,
            longest_streak: longest,
        }
    }

    pub fn weeks(&self) -> usize {
        if self.days.is_empty() {
            0
        } else {
            (self.days.len() + 6) / 7
        }
    }

    pub fn find_day(&self, date: NaiveDate) -> Option<&HeatmapDay> {
        let idx = (date - self.start_date).num_days();
        if idx < 0 {
            return None;
        }
        self.days.get(idx as usize).filter(|d| d.date == date)
    }
}

/// 活动热力图专用条目区间换算：
/// 对 `end_` 为空且本地开始日期早于今日（遗忘未关闭的跨日运行中条目）按其开始当日 24:00 截断，
/// 避免管理员视图中被他人陈旧未关的计时器拉高中间所有空白天。
pub fn heatmap_entry_interval(
    start: NaiveDateTime,
    end_: Option<NaiveDateTime>,
    now_utc: NaiveDateTime,
    tz_offset: chrono::FixedOffset,
) -> (NaiveDateTime, NaiveDateTime) {
    if let Some(e) = end_ {
        return (start, e.max(start));
    }
    let start_local_date = (start + tz_offset).date();
    let today_local = (now_utc + tz_offset).date();
    if start_local_date < today_local {
        let cutoff = (start_local_date + Duration::days(1))
            .and_hms_opt(0, 0, 0)
            .expect("00:00:00 valid")
            - tz_offset;
        (start, cutoff.max(start))
    } else {
        (start, now_utc.max(start))
    }
}

/// 纯函数：从跨日原始工时区间、笔记活跃 `(日期, note_id)` 与已完成任务日期构建活动热力图。
pub fn build_activity_heatmap(
    end_date: NaiveDate,
    weeks: usize,
    time_intervals_utc: &[(NaiveDateTime, NaiveDateTime)],
    note_events: &[(NaiveDate, Uuid)],
    task_done_dates: &[NaiveDate],
    offset: chrono::FixedOffset,
) -> ActivityHeatmap {
    let weeks = weeks.clamp(1, 104);
    let total_span_days = ((weeks - 1) * 7) as i64;
    let raw_start = end_date - Duration::days(total_span_days);
    let start_date =
        raw_start - Duration::days(raw_start.weekday().num_days_from_monday() as i64);

    let mut time_by_day: std::collections::HashMap<NaiveDate, Vec<(NaiveDateTime, NaiveDateTime)>> =
        std::collections::HashMap::new();
    for &(s, e) in time_intervals_utc {
        if e <= s {
            continue;
        }
        for (d, ss, se) in split_interval_by_fixed_offset(s, e, offset) {
            if d >= start_date && d <= end_date {
                time_by_day.entry(d).or_default().push((ss, se));
            }
        }
    }

    let mut notes_by_day: std::collections::HashMap<NaiveDate, std::collections::HashSet<Uuid>> =
        std::collections::HashMap::new();
    for &(d, nid) in note_events {
        if d >= start_date && d <= end_date {
            notes_by_day.entry(d).or_default().insert(nid);
        }
    }

    let mut tasks_by_day: std::collections::HashMap<NaiveDate, u32> =
        std::collections::HashMap::new();
    for &d in task_done_dates {
        if d >= start_date && d <= end_date {
            *tasks_by_day.entry(d).or_default() += 1;
        }
    }

    let mut days = Vec::new();
    let mut total_time_minutes = 0u64;
    let mut total_notes = 0u64;
    let mut total_tasks_done = 0u64;
    let mut cur = start_date;
    while cur <= end_date {
        let wall_secs = time_by_day
            .get(&cur)
            .map(|ivs| wall_clock_seconds(ivs))
            .unwrap_or(0);
        let time_minutes = if wall_secs <= 0 {
            0
        } else {
            ((wall_secs + 59) / 60).max(1) as u32
        };
        let note_count = notes_by_day
            .get(&cur)
            .map(|s| s.len() as u32)
            .unwrap_or(0);
        let task_done_count = tasks_by_day.get(&cur).copied().unwrap_or(0);
        let time_pts = if time_minutes == 0 {
            0
        } else {
            (time_minutes + 29) / 30
        };
        let combined_score = time_pts
            .saturating_add(note_count.saturating_mul(2))
            .saturating_add(task_done_count.saturating_mul(2));
        total_time_minutes += u64::from(time_minutes);
        total_notes += u64::from(note_count);
        total_tasks_done += u64::from(task_done_count);
        days.push(HeatmapDay {
            date: cur,
            time_minutes,
            note_count,
            task_done_count,
            combined_score,
        });
        cur += Duration::days(1);
    }

    ActivityHeatmap {
        start_date,
        end_date,
        days,
        total_time_minutes,
        total_notes,
        total_tasks_done,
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
