//! builder 映射测试：FS/SS/FF/SF+lag、日历/容量映射、完成态排除。

mod common;

use common::{member, req_base, task_minutes, uid};
use kejian_core::enums::{DepType, TaskStatus};
use kejian_sched::builder::{build_project, member_resource_id, task_key};
use utf8proj_core::{DependencyType, Duration};

fn dep_of(built: &kejian_sched::builder::BuiltProject, task: uuid::Uuid, idx: usize) -> &utf8proj_core::Dependency {
    let t = built
        .project
        .get_task(&task_key(&task))
        .unwrap_or_else(|| panic!("task {task} missing in project"));
    &t.depends[idx]
}

#[test]
fn four_dep_types_and_lag_map_correctly() {
    let (a, b, c, d, e) = (uid(), uid(), uid(), uid(), uid());
    let mut req = req_base();
    let mut tb = task_minutes(b, "B", 480);
    tb.deps.push(kejian_sched::model::TaskDep {
        predecessor_id: a,
        dep_type: DepType::Fs,
        lag_minutes: 30,
    });
    let mut tc = task_minutes(c, "C", 480);
    tc.deps.push(kejian_sched::model::TaskDep {
        predecessor_id: a,
        dep_type: DepType::Ss,
        lag_minutes: -15,
    });
    let mut td = task_minutes(d, "D", 480);
    td.deps.push(kejian_sched::model::TaskDep {
        predecessor_id: a,
        dep_type: DepType::Ff,
        lag_minutes: 60,
    });
    let mut te = task_minutes(e, "E", 480);
    te.deps.push(kejian_sched::model::TaskDep {
        predecessor_id: a,
        dep_type: DepType::Sf,
        lag_minutes: 0,
    });
    req.tasks = vec![task_minutes(a, "A", 480), tb, tc, td, te];

    let built = build_project(&req);
    assert_eq!(built.project.tasks.len(), 5);

    let db = dep_of(&built, b, 0);
    assert_eq!(db.predecessor, task_key(&a));
    assert_eq!(db.dep_type, DependencyType::FinishToStart);
    assert_eq!(db.lag, Some(Duration::minutes(30)));

    let dc = dep_of(&built, c, 0);
    assert_eq!(dc.dep_type, DependencyType::StartToStart);
    assert_eq!(dc.lag, Some(Duration::minutes(-15)));

    let dd = dep_of(&built, d, 0);
    assert_eq!(dd.dep_type, DependencyType::FinishToFinish);
    assert_eq!(dd.lag, Some(Duration::minutes(60)));

    // lag = 0 → None（与上游 depends_on 缺省一致）。
    let de = dep_of(&built, e, 0);
    assert_eq!(de.dep_type, DependencyType::StartToFinish);
    assert_eq!(de.lag, None);
}

#[test]
fn calendar_mask_and_resource_capacity_map() {
    let (m, m2) = (uid(), uid());
    let mut req = req_base();
    // Mon/Wed/Fri（bit0/2/4）。
    req.calendar.workdays_mask = (1 << 0) | (1 << 2) | (1 << 4);
    req.calendar.workday_start = 9 * 60;
    req.calendar.workday_end = 18 * 60;
    req.members = vec![member(m, "张三", 480), member(m2, "并行者", 1080)];
    req.tasks = vec![task_minutes(uid(), "T", 120)];

    let built = build_project(&req);
    // bit0=Mon→1, bit2=Wed→3, bit4=Fri→5（utf8proj 周日=0 编码）。
    let mut days = built.calendar.working_days.clone();
    days.sort();
    assert_eq!(days, vec![1, 3, 5]);
    assert_eq!(built.calendar.working_hours.len(), 1);
    assert_eq!(built.calendar.working_hours[0].start, 9 * 60);
    assert_eq!(built.calendar.working_hours[0].end, 18 * 60);

    // 480/540 < 1 → 钳到 1.0（防 find_available_slot 挂死，分钟上限由
    // Slot Packer 压制）；1080/540 = 2.0 原样保留（并行车道）。
    let res = built
        .project
        .get_resource(&member_resource_id(&m))
        .expect("member resource exists");
    assert_eq!(res.capacity, 1.0);
    let res2 = built
        .project
        .get_resource(&member_resource_id(&m2))
        .expect("member2 resource exists");
    let expected2 = 1080.0f32 / 540.0;
    assert!((res2.capacity - expected2).abs() < 1e-5);

    // 指派映射。
    let mut t = task_minutes(uid(), "A", 60);
    t.assignee = Some(m);
    let mut req2 = req_base();
    req2.tasks = vec![t];
    let built2 = build_project(&req2);
    let pt = built2.project.get_task(&built2.id_to_key[&req2.tasks[0].task_id]).unwrap();
    assert_eq!(pt.assigned.len(), 1);
    assert_eq!(pt.assigned[0].resource_id, member_resource_id(&m));
    assert_eq!(pt.assigned[0].units, 1.0);
}

#[test]
fn done_tasks_and_their_edges_are_excluded() {
    let (a, b, c) = (uid(), uid(), uid());
    let mut req = req_base();
    let mut ta = task_minutes(a, "A", 480);
    ta.status = TaskStatus::Done;
    let mut tb = task_minutes(b, "B", 480);
    tb.deps.push(kejian_sched::model::TaskDep {
        predecessor_id: a,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    let mut tc = task_minutes(c, "C", 480);
    tc.status = TaskStatus::Dropped;
    req.tasks = vec![ta, tb, tc];

    let built = build_project(&req);
    assert_eq!(built.project.tasks.len(), 1);
    assert!(built.project.get_task(&task_key(&a)).is_none());
    assert!(built.project.get_task(&task_key(&c)).is_none());
    // 指向完成任务的边被移除。
    let pb = built.project.get_task(&task_key(&b)).unwrap();
    assert!(pb.depends.is_empty());
    assert_eq!(built.skipped_done, vec![a, c]);

    // 剩余工期扣减：480 计划 − 360 已记 = 120 剩余。
    let mut td = task_minutes(uid(), "D", 480);
    td.minutes_spent = 360;
    let mut req2 = req_base();
    req2.tasks = vec![td];
    let built2 = build_project(&req2);
    let pd = built2.project.tasks[0].clone();
    assert_eq!(pd.effort, Some(Duration::minutes(120)));
    assert_eq!(pd.explicit_remaining, Some(Duration::minutes(120)));
    assert_eq!(pd.complete, Some(75.0));
}
