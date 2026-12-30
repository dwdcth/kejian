//! 集成测试共享构造器（纯内存，无 DB）。

use chrono::{NaiveDate, NaiveDateTime};
use kejian_sched::model::{MemberCapacity, SchedTask, ScheduleRequest};
use uuid::Uuid;

pub fn uid() -> Uuid {
    Uuid::new_v4()
}

/// 2026-01-05（周一）。
pub fn monday() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, 5).expect("2026-01-05 is a Monday")
}

/// 周一 + n 天。
#[allow(dead_code)]
pub fn day_offset(n: u64) -> NaiveDate {
    monday()
        .checked_add_days(chrono::Days::new(n))
        .expect("in range")
}

pub fn at(date: NaiveDate, hour: u32, min: u32) -> NaiveDateTime {
    date.and_hms_opt(hour, min, 0).expect("valid time")
}

/// 基础请求：Mon–Fri 09:00–18:00，起点周一 08:00。
pub fn req_base() -> ScheduleRequest {
    let mut r = ScheduleRequest::new(uid(), "测试组织");
    r.schedule_from = monday();
    r.now = at(monday(), 8, 0);
    r
}

pub fn member(id: Uuid, name: &str, capacity_minutes: i32) -> MemberCapacity {
    MemberCapacity {
        member_id: id,
        name: name.into(),
        daily_capacity_minutes: capacity_minutes,
    }
}

pub fn task_minutes(id: Uuid, title: &str, minutes: i32) -> SchedTask {
    let mut t = SchedTask::new(id, title);
    t.duration_minutes = Some(minutes);
    t.estimate_minutes = Some(minutes);
    t
}
