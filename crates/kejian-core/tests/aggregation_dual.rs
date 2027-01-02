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

#[tokio::test]
async fn overnight_rollover_splits_yesterday_and_continues_today_idempotently() {
    let db = test_db().await;
    let s = seed(&db, "overnight@example.test").await;
    let b = KejianBackend::new(db.clone(), "dev-test");
    let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();

    // 昨日 15:00 +08:00 = 2026-12-25 07:00 UTC
    b.start_timer(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "汉火语言",
        ts("2026-12-25T07:00:00Z"),
        vec![],
    )
    .await
    .unwrap();
    // 3 天前遗忘未关的陈旧计时（2026-12-23 10:00 +08:00 = 02:00 UTC）
    b.start_timer(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "陈旧计时",
        ts("2026-12-23T02:00:00Z"),
        vec![],
    )
    .await
    .unwrap();

    // 当前时刻：2026-12-26 10:00 +08:00 = 2026-12-26 02:00 UTC
    let now = ts("2026-12-26T02:00:00Z");
    let out1 = b
        .rollover_overnight_timers(s.org_id, s.member_id, offset, now)
        .await
        .unwrap();
    assert_eq!(out1.rolled_over_titles, vec!["汉火语言"]);
    assert_eq!(out1.capped_stale_titles, vec!["陈旧计时"]);

    // 二次调用完全幂等
    let out2 = b
        .rollover_overnight_timers(s.org_id, s.member_id, offset, now)
        .await
        .unwrap();
    assert!(out2.rolled_over_titles.is_empty());
    assert!(out2.capped_stale_titles.is_empty());

    let running = b
        .repos()
        .running_entries_of_member(s.org_id, s.member_id)
        .await
        .unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].description, "汉火语言");
    // 今日 00:00 +08:00 = 2026-12-25 16:00 UTC
    assert_eq!(
        running[0].start,
        ts("2026-12-25T16:00:00Z").naive_utc()
    );
}

#[tokio::test]
async fn cross_midnight_dual_aggregation_splits_by_local_day() {
    let db = test_db().await;
    let s = seed(&db, "crossday@example.test").await;
    let b = KejianBackend::new(db, "dev-test");

    // 东八区 2026-12-25 22:00 -> 2026-12-26 02:00（跨 00:00 共 4h，每天各 2h）
    b.create_time_entry(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "夜班",
        false,
        vec![],
        ts("2026-12-25T14:00:00Z"),
        Some(ts("2026-12-25T18:00:00Z")),
    )
    .await
    .unwrap();

    let dual = b
        .aggregate_dual(
            s.org_id,
            &TimeEntryFilter::default(),
            Some(AggType::Day),
            None,
            "Asia/Shanghai",
            WeekdayEnum::Monday,
            false,
        )
        .await
        .unwrap();
    let buckets = dual.grouped_data.unwrap();
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0].key.as_deref(), Some("2026-12-25"));
    assert_eq!(buckets[0].wall_clock_seconds, 2 * 3600);
    assert_eq!(buckets[1].key.as_deref(), Some("2026-12-26"));
    assert_eq!(buckets[1].wall_clock_seconds, 2 * 3600);
}

#[test]
fn activity_heatmap_splits_metrics_and_computes_streaks() {
    use chrono::NaiveDate;
    use kejian_core::aggregation::{build_activity_heatmap, ActivityHeatmap, HeatmapMetric};

    let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
    let yesterday = today - Duration::days(1);
    let note1 = uuid::Uuid::new_v4();

    // 跨午夜工时：昨天 23:00 -> 今天 01:00（各 60 分钟）
    let s = yesterday.and_hms_opt(23, 0, 0).unwrap() - offset;
    let e = today.and_hms_opt(1, 0, 0).unwrap() - offset;
    let hm = build_activity_heatmap(
        today,
        4,
        &[(s, e)],
        &[(today, note1), (today, note1)], // 同日同笔记去重为 1
        &[today, today],                   // 2 个完成任务
        offset,
    );
    let d_y = hm.find_day(yesterday).unwrap();
    let d_t = hm.find_day(today).unwrap();
    assert_eq!(d_y.time_minutes, 60);
    assert_eq!(d_y.note_count, 0);
    assert_eq!(d_t.time_minutes, 60);
    assert_eq!(d_t.note_count, 1);
    assert_eq!(d_t.task_done_count, 2);
    assert_eq!(ActivityHeatmap::metric_value(d_t, HeatmapMetric::Combined), 2 + 2 + 4);
    assert_eq!(hm.summary_for(HeatmapMetric::Time).current_streak, 2);
    assert_eq!(hm.summary_for(HeatmapMetric::Notes).active_days, 1);
    assert_eq!(hm.summary_for(HeatmapMetric::Tasks).active_days, 1);
    assert_eq!(hm.total_tasks_done, 2);
    assert_eq!(hm.total_notes, 1);
    assert_eq!(hm.total_time_minutes, 120);
}

#[tokio::test]
async fn rollover_overnight_timers_is_concurrency_safe_and_deterministic() {
    use chrono::NaiveDate;
    let db = test_db().await;
    let s = seed(&db, "rollover-race@example.test").await;
    let b = KejianBackend::new(db, "dev-test");
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let day1_start = Utc.with_ymd_and_hms(2026, 12, 25, 14, 0, 0).unwrap(); // 本地 22:00
    let day2_now = Utc.with_ymd_and_hms(2026, 12, 26, 1, 30, 0).unwrap(); // 本地 09:30
    let task = b
        .create_task(s.org_id, "并发过夜", None, None, None, kejian_core::TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let orig = b
        .start_timer(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            Some(task.id),
            "过夜并发任务",
            day1_start,
            vec![],
        )
        .await
        .unwrap();

    // 模拟双标签页 / 并发请求同时触发结转
    let (r1, r2) = tokio::join!(
        b.rollover_overnight_timers(s.org_id, s.member_id, tz, day2_now),
        b.rollover_overnight_timers(s.org_id, s.member_id, tz, day2_now),
    );
    let (o1, o2) = (r1.unwrap(), r2.unwrap());
    assert_eq!(
        o1.rolled_over_titles.len() + o2.rolled_over_titles.len(),
        1,
        "only one concurrent rollover should insert continuation"
    );

    let running = b
        .repos()
        .running_entries_of_member(s.org_id, s.member_id)
        .await
        .unwrap();
    assert_eq!(running.len(), 1, "must not duplicate running continuation");
    let cutoff_utc = NaiveDate::from_ymd_opt(2026, 12, 26)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        - tz;
    let expected_id = KejianBackend::rollover_continuation_id(s.org_id, s.member_id, orig.id, cutoff_utc);
    assert_eq!(running[0].id, expected_id);
    assert_eq!(running[0].start, cutoff_utc);
    assert_eq!(orig.sync_version, 1);

    let closed = b
        .repos()
        .time_entry_find_in_org(orig.id, s.org_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.end_, Some(cutoff_utc));
    assert_eq!(closed.sync_version, 2);
}

#[tokio::test]
async fn rollover_caps_multiday_stale_timer_and_recalcs_spent_time() {
    use chrono::NaiveDate;
    let db = test_db().await;
    let s = seed(&db, "rollover-stale@example.test").await;
    let b = KejianBackend::new(db, "dev-test");
    let tz = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let day1_start = Utc.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap(); // 本地 22:00
    let now = Utc.with_ymd_and_hms(2026, 12, 26, 2, 0, 0).unwrap();
    let task = b
        .create_task(s.org_id, "遗忘任务", None, None, None, kejian_core::TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let orig = b
        .start_timer(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            Some(task.id),
            "遗忘计时",
            day1_start,
            vec![],
        )
        .await
        .unwrap();

    let out = b
        .rollover_overnight_timers(s.org_id, s.member_id, tz, now)
        .await
        .unwrap();
    assert!(out.rolled_over_titles.is_empty());
    assert_eq!(out.capped_stale_titles, vec!["遗忘计时".to_string()]);
    assert!(
        b.repos()
            .running_entries_of_member(s.org_id, s.member_id)
            .await
            .unwrap()
            .is_empty()
    );
    let closed = b
        .repos()
        .time_entry_find_in_org(orig.id, s.org_id)
        .await
        .unwrap()
        .unwrap();
    let expected_end = NaiveDate::from_ymd_opt(2026, 12, 21)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        - tz;
    assert_eq!(closed.end_, Some(expected_end));
    let refreshed_task = b
        .repos()
        .task_find_in_org(task.id, s.org_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refreshed_task.spent_time, 2 * 3600);
}

#[test]
fn heatmap_entry_interval_caps_stale_running_and_levels_p95_small() {
    use chrono::NaiveDate;
    use kejian_core::aggregation::{build_activity_heatmap, heatmap_entry_interval, HeatmapMetric};

    let offset = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let start = NaiveDate::from_ymd_opt(2026, 12, 20)
        .unwrap()
        .and_hms_opt(22, 0, 0)
        .unwrap()
        - offset;
    let now = NaiveDate::from_ymd_opt(2026, 12, 26)
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        - offset;
    let (s, e) = heatmap_entry_interval(start, None, now, offset);
    assert_eq!(s, start);
    assert_eq!(
        e,
        NaiveDate::from_ymd_opt(2026, 12, 21)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            - offset
    );

    // p95 <= 4 分支：各天完成任务数 0/1/2/3/4 → 线性映射到等级 0/1/2/3/4
    let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
    let mut done_dates = Vec::new();
    for (ago, count) in [(0, 4), (1, 3), (2, 2), (3, 1)] {
        for _ in 0..count {
            done_dates.push(today - Duration::days(ago));
        }
    }
    let hm = build_activity_heatmap(today, 2, &[], &[], &done_dates, offset);
    let levels = hm.levels_for(HeatmapMetric::Tasks);
    let level_of = |d: NaiveDate| {
        let idx = hm.days.iter().position(|x| x.date == d).unwrap();
        levels[idx]
    };
    assert_eq!(level_of(today), 4);
    assert_eq!(level_of(today - Duration::days(1)), 3);
    assert_eq!(level_of(today - Duration::days(2)), 2);
    assert_eq!(level_of(today - Duration::days(3)), 1);
    assert_eq!(level_of(today - Duration::days(4)), 0);
}

#[test]
fn split_interval_handles_midnight_dst_gap() {
    use chrono::NaiveDate;
    use kejian_core::aggregation::split_interval_by_local_day;
    let tz: chrono_tz::Tz = "America/Havana".parse().unwrap();
    // 2026-03-08 00:00 在 America/Havana 春季 DST 跳变到 01:00
    let start_utc = NaiveDate::from_ymd_opt(2026, 3, 7)
        .unwrap()
        .and_hms_opt(23, 0, 0)
        .unwrap()
        + Duration::hours(5); // 2026-03-07 23:00 CST (UTC-5) = 2026-03-08 04:00 UTC
    let end_utc = start_utc + Duration::hours(3); // 跨过午夜跳变进入 2026-03-08 03:00 CDT
    let slices = split_interval_by_local_day(start_utc, end_utc, &tz);
    assert_eq!(slices.len(), 2, "expected exact 2 local-day slices: {slices:?}");
    assert_eq!(slices[0].0, NaiveDate::from_ymd_opt(2026, 3, 7).unwrap());
    assert_eq!((slices[0].2 - slices[0].1).num_hours(), 1);
    assert_eq!(slices[1].0, NaiveDate::from_ymd_opt(2026, 3, 8).unwrap());
    assert_eq!((slices[1].2 - slices[1].1).num_hours(), 2);
}
