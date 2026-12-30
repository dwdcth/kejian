//! 双口径聚合（D9）：任务累计 vs 去重墙钟（交叉区间、DB 驱动）。

mod common;

use chrono::{Datelike, Duration, TimeZone, Utc};
use common::{seed, test_db, ts};
use kejian_core::db_enums::WeekdayEnum;
use kejian_core::db_enums::time_entry_aggregation_type::TimeEntryAggregationType as AggType;
use kejian_core::requests::TimeEntryFilter;
use kejian_core::backend::KejianBackend;

#[tokio::test]
async fn dual_metrics_on_crossing_entries() {
    let db = test_db().await;
    let s = seed(&db, "dual@example.test").await;
    let b = KejianBackend::new(db, "dev-test");

    // 两条交叉：09-11 与 10-12（并行计时）。
    for (start, end) in [
        ("2026-12-26T09:00:00Z", "2026-12-26T11:00:00Z"),
        ("2026-12-26T10:00:00Z", "2026-12-26T12:00:00Z"),
    ] {
        b.create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "parallel work",
            false,
            vec![],
            ts(start),
            Some(ts(end)),
        )
        .await
        .unwrap();
    }

    let filter = TimeEntryFilter {
        start: Some(ts("2026-12-26T00:00:00Z")),
        end: Some(ts("2026-12-27T00:00:00Z")),
        ..Default::default()
    };
    let dual = b
        .aggregate_dual(
            s.org_id,
            &filter,
            Some(AggType::Day),
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
        )
        .await
        .unwrap();

    assert_eq!(dual.task_cumulative_seconds, 4 * 3600, "各算各的");
    assert_eq!(dual.wall_clock_seconds, 3 * 3600, "并集 09-12");
    let bucket = &dual.grouped_data.as_ref().unwrap()[0];
    assert_eq!(bucket.key.as_deref(), Some("2026-12-26"));
    assert_eq!(bucket.task_cumulative_seconds, 4 * 3600);
    assert_eq!(bucket.wall_clock_seconds, 3 * 3600);
}

#[tokio::test]
async fn dual_metrics_with_running_entry_clipped_at_now() {
    let db = test_db().await;
    let s = seed(&db, "running@example.test").await;
    let b = KejianBackend::new(db, "dev-test");

    // 一条完成 + 一条运行中（now 截断）。二者不交叉——**全部用相对时刻**
    // （曾用固定 08:00-09:00Z，在 UTC 07:00-10:00 之间跑会与
    // `now-1h..now` 重叠，时间敏感地翻车）。
    let now = Utc::now();
    let running_start = now - Duration::hours(1);
    let finished_start = now - Duration::hours(2);
    b.create_time_entry(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "finished",
        false,
        vec![],
        finished_start,
        Some(running_start),
    )
    .await
    .unwrap();
    b.start_timer(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "running",
        running_start,
        vec![],
    )
    .await
    .unwrap();

    let filter = TimeEntryFilter::default();
    let dual = b
        .aggregate_dual(
            s.org_id,
            &filter,
            None,
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
        )
        .await
        .unwrap();
    // 累计 = 墙钟（无交叉）：1h 完成 + 1h 运行中（聚合时刻比建条目晚几毫
    // 秒，允许小幅上浮）。
    assert!(dual.task_cumulative_seconds >= 2 * 3600);
    assert!(dual.task_cumulative_seconds <= 2 * 3600 + 10);
    assert_eq!(dual.wall_clock_seconds, dual.task_cumulative_seconds);
}

#[tokio::test]
async fn cumulative_and_wall_clock_diverge_with_nesting() {
    let db = test_db().await;
    let s = seed(&db, "nested@example.test").await;
    let b = KejianBackend::new(db, "dev-test");

    // 三条：09-12、10-11（内含）、11:30-13。
    for (start, end) in [
        ("2026-12-26T09:00:00Z", "2026-12-26T12:00:00Z"),
        ("2026-12-26T10:00:00Z", "2026-12-26T11:00:00Z"),
        ("2026-12-26T11:30:00Z", "2026-12-26T13:00:00Z"),
    ] {
        b.create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "mix",
            false,
            vec![],
            ts(start),
            Some(ts(end)),
        )
        .await
        .unwrap();
    }

    let dual = b
        .aggregate_dual(
            s.org_id,
            &TimeEntryFilter::default(),
            Some(AggType::Day),
            Some(AggType::Billable),
            "UTC",
            WeekdayEnum::Monday,
            false,
        )
        .await
        .unwrap();
    // 累计 3+1+1.5 = 5.5h；墙钟 09-13 = 4h。
    assert_eq!(dual.task_cumulative_seconds, 5 * 3600 + 1800);
    assert_eq!(dual.wall_clock_seconds, 4 * 3600);

    // 子组同样成立（billable=0 桶）。
    let bucket = &dual.grouped_data.as_ref().unwrap()[0];
    let sub = &bucket.grouped_data.as_ref().unwrap()[0];
    assert_eq!(sub.key.as_deref(), Some("0"));
    assert_eq!(sub.task_cumulative_seconds, 5 * 3600 + 1800);
    assert_eq!(sub.wall_clock_seconds, 4 * 3600);
}

#[tokio::test]
async fn solidtime_cumulative_and_fill_gaps_parity() {
    let db = test_db().await;
    let s = seed(&db, "parity@example.test").await;
    let b = KejianBackend::new(db, "dev-test");

    for (day, start, end) in [
        ("2026-12-21", "09:00:00", "10:00:00"),
        ("2026-12-24", "09:00:00", "09:30:00"),
    ] {
        b.create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "week",
            false,
            vec![],
            ts(&format!("{day}T{start}Z")),
            Some(ts(&format!("{day}T{end}Z"))),
        )
        .await
        .unwrap();
    }

    let agg = b
        .aggregate(
            s.org_id,
            &TimeEntryFilter::default(),
            Some(AggType::Day),
            None,
            "UTC",
            WeekdayEnum::Monday,
            true,
            Some((ts("2026-12-21T00:00:00Z"), ts("2026-12-26T00:00:00Z"))),
            false,
        )
        .await
        .unwrap();
    assert_eq!(agg.seconds, 3600 + 1800);
    let data = agg.grouped_data.unwrap();
    assert_eq!(data.len(), 5, "五天槽位零填充");
    assert_eq!(data[0].key.as_deref(), Some("2026-12-21"));
    assert_eq!(data[0].seconds, 3600);
    assert_eq!(data[3].seconds, 1800);
    assert_eq!(data[1].seconds, 0);

    // 周分组（week_start=monday）：12-21 是周一，两桶并一。
    let week_agg = b
        .aggregate(
            s.org_id,
            &TimeEntryFilter::default(),
            Some(AggType::Week),
            None,
            "UTC",
            WeekdayEnum::Monday,
            false,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(week_agg.seconds, 3600 + 1800);
    let buckets = week_agg.grouped_data.unwrap();
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].key.as_deref(), Some("2026-12-21"));

    // 时区分组键：东八区下 UTC 09:00 = 当地 17:00，日期不变；UTC 16:00 =
    // 次日 00:00 → 落次日桶。
    let late = b
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "tz edge",
            false,
            vec![],
            ts("2026-12-26T16:00:00Z"),
            Some(ts("2026-12-26T17:00:00Z")),
        )
        .await
        .unwrap();
    let _ = late;
    let tz_agg = b
        .aggregate(
            s.org_id,
            &TimeEntryFilter::default(),
            Some(AggType::Day),
            None,
            "Asia/Shanghai",
            WeekdayEnum::Monday,
            false,
            None,
            false,
        )
        .await
        .unwrap();
    let keys: Vec<&str> = tz_agg
        .grouped_data
        .as_ref()
        .unwrap()
        .iter()
        .filter_map(|d| d.key.as_deref())
        .collect();
    assert!(keys.contains(&"2026-12-27"), "东八区 16:00Z 落次日: {keys:?}");

    // 日期边界完整性：chrono 侧确认 2026-12-26 是周六（测试数据的周分组
    // 假设自检）。
    let sat = Utc.with_ymd_and_hms(2026, 12, 26, 0, 0, 0).unwrap();
    assert_eq!(sat.weekday().num_days_from_monday(), 5);
}
