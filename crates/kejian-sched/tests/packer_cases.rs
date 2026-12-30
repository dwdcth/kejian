//! Slot Packer 测试：15 分钟对齐、已记工时扣减、fixed_events/请假避让、
//! 锁定块保护、同成员串行/容量并行、跨工作日切割、deadline 不可行分类。

mod common;

use common::{at, day_offset, member, monday, req_base, task_minutes, uid};
use kejian_core::enums::DepType;
use kejian_sched::model::{FixedEvent, LeaveInterval, TaskDep};
use kejian_sched::packer::pack;

fn minutes_between(a: chrono::NaiveDateTime, b: chrono::NaiveDateTime) -> i64 {
    (b - a).num_minutes()
}

fn placement_of(out: &kejian_sched::packer::PackerOutcome, id: uuid::Uuid) -> &kejian_sched::packer::Placement {
    out.placements
        .iter()
        .find(|p| p.task_id == id)
        .unwrap_or_else(|| panic!("task {id} not placed: {:?}", out.unscheduled))
}

#[test]
fn fifteen_min_alignment_and_spent_reduction() {
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    // 剩余 = 200 − 50 = 150 分钟（10 槽）。
    let mut task = task_minutes(t, "T", 200);
    task.minutes_spent = 50;
    task.assignee = Some(m);
    req.tasks = vec![task];

    let out = pack(&req);
    let p = placement_of(&out, t);
    assert_eq!(p.start, at(monday(), 9, 0));
    assert_eq!(p.end, at(monday(), 11, 30));
    let total: i64 = p
        .chunks
        .iter()
        .map(|(s, e)| minutes_between(*s, *e))
        .sum();
    assert_eq!(total, 150, "实排分钟 = 剩余 150");
    // 非 15 倍数工期向上取整：50 分钟 → 4 槽 = 60 分钟。
    let t2 = uid();
    let mut task2 = task_minutes(t2, "T2", 50);
    task2.assignee = Some(m);
    let mut req2 = req_base();
    req2.members = vec![member(m, "张三", 480)];
    req2.tasks = vec![task2];
    let out2 = pack(&req2);
    let p2 = placement_of(&out2, t2);
    assert_eq!(minutes_between(p2.start, p2.end), 60);
    assert_eq!(p2.start, at(monday(), 9, 0));
    assert_eq!(p2.end, at(monday(), 10, 0));
}

#[test]
fn fixed_event_is_avoided() {
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    req.fixed_events = vec![FixedEvent {
        member_id: Some(m),
        title: "站会".into(),
        start: at(monday(), 10, 0),
        end: at(monday(), 11, 0),
    }];
    let mut task = task_minutes(t, "T", 120);
    task.assignee = Some(m);
    req.tasks = vec![task];

    let out = pack(&req);
    let p = placement_of(&out, t);
    assert_eq!(
        p.chunks,
        vec![
            (at(monday(), 9, 0), at(monday(), 10, 0)),
            (at(monday(), 11, 0), at(monday(), 12, 0)),
        ],
        "应绕开 10:00-11:00 固定日程，切成两块"
    );
}

#[test]
fn leave_pushes_task_to_next_workday() {
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    req.leaves = vec![LeaveInterval {
        member_id: m,
        start: at(monday(), 0, 0),
        end: at(day_offset(1), 0, 0),
        reason: Some("年假".into()),
    }];
    let mut task = task_minutes(t, "T", 60);
    task.assignee = Some(m);
    req.tasks = vec![task];

    let out = pack(&req);
    let p = placement_of(&out, t);
    assert_eq!(p.start, at(day_offset(1), 9, 0), "周一全天请假 → 周二 09:00");
    assert_eq!(p.end, at(day_offset(1), 10, 0));
}

#[test]
fn cross_workday_split_18h_to_next_9h() {
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.now = at(monday(), 16, 0); // 周一 16:00 起排
    req.members = vec![member(m, "张三", 480)];
    let mut task = task_minutes(t, "T", 240);
    task.assignee = Some(m);
    req.tasks = vec![task];

    let out = pack(&req);
    let p = placement_of(&out, t);
    assert_eq!(
        p.chunks,
        vec![
            (at(monday(), 16, 0), at(monday(), 18, 0)),
            (at(day_offset(1), 9, 0), at(day_offset(1), 11, 0)),
        ],
        "18:00 截断 → 次日 09:00 续排"
    );
    assert_eq!(p.start, at(monday(), 16, 0));
    assert_eq!(p.end, at(day_offset(1), 11, 0));
}

#[test]
fn same_member_serial_and_capacity_parallel() {
    // 容量 480（< 窗 540）→ 串行。
    let (m, p, q) = (uid(), uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut tp = task_minutes(p, "P", 120);
    tp.assignee = Some(m);
    tp.priority = 700;
    let mut tq = task_minutes(q, "Q", 120);
    tq.assignee = Some(m);
    req.tasks = vec![tp, tq];
    let out = pack(&req);
    let pp = placement_of(&out, p);
    let pq = placement_of(&out, q);
    assert_eq!(pp.start, at(monday(), 9, 0));
    assert_eq!(pq.start, at(monday(), 11, 0), "高优先级在前，串行衔接");

    // 容量 1080（2× 窗）→ 双车道并行。
    let (m2, r, s) = (uid(), uid(), uid());
    let mut req2 = req_base();
    req2.members = vec![member(m2, "王五", 1080)];
    let mut tr = task_minutes(r, "R", 120);
    tr.assignee = Some(m2);
    let mut ts = task_minutes(s, "S", 120);
    ts.assignee = Some(m2);
    req2.tasks = vec![tr, ts];
    let out2 = pack(&req2);
    let pr = placement_of(&out2, r);
    let ps = placement_of(&out2, s);
    assert_eq!(pr.start, ps.start, "容量 >100% 允许并行");
    assert!(pr.start >= at(monday(), 9, 0));
}

#[test]
fn pinned_block_is_never_moved_and_successor_respects_it() {
    let (m, pin, other) = (uid(), uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut pinned = task_minutes(pin, "锁定", 120);
    pinned.schedule_pinned = true;
    pinned.assignee = Some(m);
    pinned.scheduled_start = Some(at(monday(), 10, 0));
    pinned.scheduled_end = Some(at(monday(), 12, 0));
    let mut q = task_minutes(other, "Q", 60);
    q.assignee = Some(m);
    req.tasks = vec![pinned, q];

    let out = pack(&req);
    assert!(
        out.placements.iter().all(|p| p.task_id != pin),
        "锁定任务绝不产生新落位"
    );
    let pq = placement_of(&out, other);
    assert_eq!(pq.start, at(monday(), 9, 0), "避开锁定块 10:00-12:00");
    assert_eq!(pq.end, at(monday(), 10, 0));

    // 锁定任务的后继从锁定块结束时刻起排（FS）。
    let succ = uid();
    let mut ts = task_minutes(succ, "R", 60);
    ts.assignee = Some(m);
    ts.deps.push(TaskDep {
        predecessor_id: pin,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    req.tasks.push(ts);
    let out2 = pack(&req);
    let pr = placement_of(&out2, succ);
    assert_eq!(pr.start, at(monday(), 12, 0), "FS 后继 ≥ 锁定块结束");
    assert_eq!(pr.end, at(monday(), 13, 0));
}

#[test]
fn deadline_infeasible_classification() {
    // ① 日历排除：1080 分钟 vs 截止前 2 工作日 × 480 分钟 = 960。
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut task = task_minutes(t, "大任务", 1080);
    task.assignee = Some(m);
    task.deadline = Some(day_offset(1)); // 周二
    req.tasks = vec![task];
    let out = pack(&req);
    assert!(out.placements.is_empty());
    assert_eq!(out.unscheduled.len(), 1);
    assert!(out.unscheduled[0].1.contains("日历排除"), "{:?}", out.unscheduled);

    // ② 依赖过晚：前驱周二 17:00 完成，后继截止周一。
    let (p, s) = (uid(), uid());
    let mut req2 = req_base();
    req2.members = vec![member(m, "张三", 480)];
    let mut pred = task_minutes(p, "前驱", 960); // 两天
    pred.assignee = Some(m);
    let mut succ = task_minutes(s, "后继", 60);
    succ.assignee = Some(m);
    succ.deadline = Some(monday());
    succ.deps.push(TaskDep {
        predecessor_id: p,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    req2.tasks = vec![pred, succ];
    let out2 = pack(&req2);
    assert_eq!(out2.placements.len(), 1, "前驱可排");
    assert_eq!(out2.unscheduled.len(), 1);
    assert!(out2.unscheduled[0].0 == s);
    assert!(out2.unscheduled[0].1.contains("依赖过晚"), "{:?}", out2.unscheduled);

    // ③ 容量不足：全天锁定块占满周一，任务截止周一。
    let (m3, pin3, t3) = (uid(), uid(), uid());
    let mut req3 = req_base();
    req3.members = vec![member(m3, "赵六", 480)];
    let mut pinned = task_minutes(pin3, "占满", 540);
    pinned.schedule_pinned = true;
    pinned.assignee = Some(m3);
    pinned.scheduled_start = Some(at(monday(), 9, 0));
    pinned.scheduled_end = Some(at(monday(), 18, 0));
    let mut task3 = task_minutes(t3, "插不进", 60);
    task3.assignee = Some(m3);
    task3.deadline = Some(monday());
    req3.tasks = vec![pinned, task3];
    let out3 = pack(&req3);
    assert!(out3.unscheduled.iter().any(|(id, r)| *id == t3 && r.contains("容量不足")), "{:?}", out3.unscheduled);
}

#[test]
fn unassigned_task_uses_calendar_only() {
    let t = uid();
    let mut req = req_base();
    req.tasks = vec![task_minutes(t, "无主", 60)];
    let out = pack(&req);
    let p = placement_of(&out, t);
    assert_eq!(p.start, at(monday(), 9, 0));
    assert!(p.assignee.is_none());
}

#[test]
fn zero_remaining_task_is_skipped_with_warning() {
    let t = uid();
    let mut req = req_base();
    let mut task = task_minutes(t, "只差汇报", 120);
    task.minutes_spent = 120;
    req.tasks = vec![task];
    let out = pack(&req);
    assert!(out.placements.is_empty());
    assert!(out.warnings.iter().any(|w| w.contains("剩余工期为 0")));
    assert!(out.unscheduled.is_empty(), "跳过 ≠ 不可排：{:?}", out.unscheduled);
}

#[test]
fn fs_lag_minutes_are_exact() {
    let (m, p, s) = (uid(), uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut pred = task_minutes(p, "P", 60);
    pred.assignee = Some(m);
    let mut succ = task_minutes(s, "S", 30);
    succ.assignee = Some(m);
    succ.deps.push(TaskDep {
        predecessor_id: p,
        dep_type: DepType::Fs,
        lag_minutes: 45, // 分钟级 lag，日粒度 CPM 会截断、装箱层精确
    });
    req.tasks = vec![pred, succ];
    let out = pack(&req);
    let pp = placement_of(&out, p);
    let ps = placement_of(&out, s);
    assert_eq!(pp.start, at(monday(), 9, 0));
    assert_eq!(pp.end, at(monday(), 10, 0));
    assert_eq!(ps.start, at(monday(), 10, 45), "FS + 45 分钟 lag 精确生效");
}
