//! 并行计时策略（D9）：默认并行 vs solidtime 严格互斥 + lane 归并。

mod common;

use common::{seed, test_db, ts};
use sea_orm::ActiveModelTrait;
use kejian_core::entities::organizations;
use kejian_core::error::KejianError;
use kejian_core::backend::KejianBackend;

fn backend(db: sea_orm::DatabaseConnection) -> KejianBackend {
    KejianBackend::new(db, "dev-test")
}

#[tokio::test]
async fn permissive_default_allows_parallel_timers_and_lanes() {
    let db = test_db().await;
    let s = seed(&db, "parallel@example.test").await;
    let b = backend(db.clone());

    // 默认组织 = 全并行。
    let policy = b.timer_policy(s.org_id).await.unwrap();
    assert!(policy.allow_multiple_running_timers);
    assert!(policy.allow_overlapping_entries);

    // 两个并行计时器，时间还交叉。
    let t1_start = chrono::Utc::now() - chrono::Duration::minutes(60);
    let t1 = b
        .start_timer(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "写方案",
            // 相对时刻：lane 归并按 interval_at(now) 计算，固定 09:00Z 在
            // 真实 now 早于 09:00 UTC 时区间倒挂（时间敏感测试修复）。
            t1_start,
            vec![],
        )
        .await
        .unwrap();
    let t2 = b
        .start_timer(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "旁听会议",
            chrono::Utc::now() - chrono::Duration::minutes(30),
            vec![],
        )
        .await
        .unwrap();
    assert!(t1.end_.is_none() && t2.end_.is_none());

    // 时间轴 lane：交叉的两条分道。
    let (running, lanes) = b.running_timers_with_lanes(s.org_id, s.member_id).await.unwrap();
    assert_eq!(running.len(), 2);
    assert_ne!(lanes[&t1.id], lanes[&t2.id], "交叉计时器不同 lane");

    // 停表。
    let stopped = b
        .stop_timer(s.org_id, t1.id, Some(t1_start + chrono::Duration::minutes(75)))
        .await
        .unwrap();
    assert_eq!(stopped.get_duration_seconds(), Some(75 * 60));
}

#[tokio::test]
async fn strict_mode_keeps_solidtime_guards() {
    let db = test_db().await;
    let s = seed(&db, "strict@example.test").await;
    let b = backend(db.clone());

    // 切严格互斥。
    b.set_timer_policy(s.org_id, false, false).await.unwrap();
    let policy = b.timer_policy(s.org_id).await.unwrap();
    assert!(policy.is_strict());
    // 遗留列联动：prevent_overlapping_time_entries = true。
    let org = b.repos().find_organization(s.org_id).await.unwrap();
    assert!(org.prevent_overlapping_time_entries);

    // still-running 守卫。
    b.start_timer(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "first",
        ts("2026-12-26T09:00:00Z"),
        vec![],
    )
    .await
    .unwrap();
    let err = b
        .start_timer(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "second",
            ts("2026-12-26T09:05:00Z"),
            vec![],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, KejianError::PolicyDenied(m) if m.contains("time_entry_still_running")),
        "{err:?}"
    );
    assert_eq!(err.http_status(), 422);

    // 重叠守卫（都完成后）。
    let finished = b
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "done block",
            false,
            vec![],
            ts("2026-12-26T13:00:00Z"),
            Some(ts("2026-12-26T14:00:00Z")),
        )
        .await
        .unwrap();
    assert!(finished.end_.is_some());
    let err2 = b
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "overlap block",
            false,
            vec![],
            ts("2026-12-26T13:30:00Z"),
            Some(ts("2026-12-26T14:30:00Z")),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err2, KejianError::PolicyDenied(m) if m.contains("overlapping_time_entry")),
        "{err2:?}"
    );

    // 相接不算重叠（13-14 与 14-15 合法）。
    b.create_time_entry(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "adjacent block",
        false,
        vec![],
        ts("2026-12-26T14:00:00Z"),
        Some(ts("2026-12-26T15:00:00Z")),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn legacy_prevent_overlapping_keeps_strictness_on_import() {
    let db = test_db().await;
    let s = seed(&db, "legacy@example.test").await;

    // 模拟导入的 solidtime 组织：prevent=true 且新列保持默认 true——
    // 有效策略必须仍禁重叠（TimerPolicy::from_org 合取遗留列）。
    let mut org: organizations::ActiveModel = b_org(&db, s.org_id).await.into();
    org = org.reset_all();
    org.prevent_overlapping_time_entries = sea_orm::Set(true);
    org.update(&db).await.unwrap();

    let b = backend(db.clone());
    let policy = b.timer_policy(s.org_id).await.unwrap();
    assert!(!policy.allow_overlapping_entries, "遗留 prevent=true 压过新列默认");
    assert!(policy.allow_multiple_running_timers);

    b.create_time_entry(
        s.org_id,
        s.user_id,
        s.member_id,
        None,
        None,
        "a",
        false,
        vec![],
        ts("2026-12-26T09:00:00Z"),
        Some(ts("2026-12-26T10:00:00Z")),
    )
    .await
    .unwrap();
    let err = b
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "b",
            false,
            vec![],
            ts("2026-12-26T09:30:00Z"),
            Some(ts("2026-12-26T10:30:00Z")),
        )
        .await
        .unwrap_err();
    assert!(matches!(&err, KejianError::PolicyDenied(m) if m.contains("overlapping_time_entry")));
}

async fn b_org(db: &sea_orm::DatabaseConnection, org_id: uuid::Uuid) -> organizations::Model {
    use sea_orm::EntityTrait;
    organizations::Entity::find_by_id(org_id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn stop_timer_twice_is_rejected() {
    let db = test_db().await;
    let s = seed(&db, "stoptwice@example.test").await;
    let b = backend(db);

    let t = b
        .start_timer(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "once",
            // 相对时刻：stop_timer(None) 取真实 now，固定 09:00Z 会在
            // UTC 09:00 前跑时触发 end < start（时间敏感测试修复）。
            chrono::Utc::now() - chrono::Duration::minutes(30),
            vec![],
        )
        .await
        .unwrap();
    b.stop_timer(s.org_id, t.id, None).await.unwrap();
    let err = b.stop_timer(s.org_id, t.id, None).await.unwrap_err();
    assert!(
        matches!(&err, KejianError::PolicyDenied(m) if m.contains("time_entry_can_not_be_restarted")),
        "{err:?}"
    );
}
