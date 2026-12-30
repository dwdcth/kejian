//! solver 测试：CPM 关键路径、资源超载诊断透传（L001 等）、环依赖错误。

mod common;

use common::{member, req_base, task_minutes, uid};
use kejian_core::error::KejianError;
use kejian_core::enums::DepType;
use kejian_sched::builder::build_project;
use kejian_sched::model::{DiagnosticSeverity, TaskDep};
use kejian_sched::service::Scheduler;

#[test]
fn chain_critical_path_and_diagnostics_passthrough() {
    let (a, b, c) = (uid(), uid(), uid());
    let mut req = req_base();
    let mut tb = task_minutes(b, "B", 480);
    tb.deps.push(TaskDep {
        predecessor_id: a,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    let mut tc = task_minutes(c, "C", 480);
    tc.deps.push(TaskDep {
        predecessor_id: b,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    req.tasks = vec![task_minutes(a, "A", 480), tb, tc];

    let preview = Scheduler::preview(&req).expect("chain preview ok");
    let mut cp = preview.critical_path.clone();
    cp.sort();
    let mut want = vec![a, b, c];
    want.sort();
    assert_eq!(cp, want, "三日链全在关键路径上");
    // 三个任务都应装箱成功（周一/周二/周三 09:00 开始）。
    assert_eq!(preview.changes.len(), 3);
    assert!(preview.unscheduled.is_empty(), "{:?}", preview.unscheduled);
}

#[test]
fn overload_triggers_l001_passthrough_and_warning() {
    let m = uid();
    let mut req = req_base();
    req.members = vec![member(m, "李四", 480)]; // utf8proj 层容量钳为 1.0（串行）
    let mut x = task_minutes(uid(), "X", 480);
    x.assignee = Some(m);
    x.priority = 700;
    let mut y = task_minutes(uid(), "Y", 480);
    y.assignee = Some(m);
    y.priority = 400;
    req.tasks = vec![x, y];

    let built = build_project(&req);
    let solved = kejian_sched::solver::solve(&req, &built).expect("solve ok");

    // L001（超载通过延迟解决）透传，且 task_ids 反解回业务 UUID。
    let l001: Vec<_> = solved
        .diagnostics
        .iter()
        .filter(|d| d.code == "L001")
        .collect();
    assert!(!l001.is_empty(), "应有 L001 诊断：{:?}", solved.diagnostics);
    assert_eq!(l001[0].severity, DiagnosticSeverity::Hint);
    assert!(
        l001.iter().any(|d| !d.task_ids.is_empty()),
        "L001 应带任务定位：{l001:?}"
    );

    // 未平衡排程的过载警告（detect_overallocations 产出）。
    assert!(
        solved
            .warnings
            .iter()
            .any(|w| w.contains("过载") && w.contains("李四")),
        "{:?}",
        solved.warnings
    );

    // 平衡后同成员两任务不同日（或至少不同起点）。
    let preview = Scheduler::preview(&req).expect("preview ok");
    assert_eq!(preview.changes.len(), 2);
    let starts: Vec<_> = preview
        .changes
        .iter()
        .map(|c| (c.new_start, c.new_end))
        .collect();
    assert_ne!(starts[0], starts[1], "同成员两任务不得完全同块：{starts:?}");
    // 装箱层同成员串行：两个 8h 任务分居两天。
    assert!(starts.iter().all(|(s, e)| e > s));
}

#[test]
fn cycle_dependency_returns_dependency_cycle_error() {
    let (a, b) = (uid(), uid());
    let mut req = req_base();
    let mut ta = task_minutes(a, "A", 480);
    ta.deps.push(TaskDep {
        predecessor_id: b,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    let mut tb = task_minutes(b, "B", 480);
    tb.deps.push(TaskDep {
        predecessor_id: a,
        dep_type: DepType::Fs,
        lag_minutes: 0,
    });
    req.tasks = vec![ta, tb];

    match Scheduler::preview(&req) {
        Err(KejianError::DependencyCycle(_)) => {}
        other => panic!("期望 DependencyCycle，实际 {other:?}"),
    }
}

#[test]
fn infeasible_deadline_degrades_to_unscheduled_not_error() {
    // 1080 分钟（CPM 3 个工作日）vs 周二硬截止：CPM 层负时差不可行，
    // 预览不整体失败——摘除 deadline 重解，由装箱器归入 unscheduled。
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut task = task_minutes(t, "大任务", 1080);
    task.assignee = Some(m);
    task.deadline = Some(common::day_offset(1)); // 周二
    req.tasks = vec![task];

    let preview = Scheduler::preview(&req).expect("硬截止不可行不致预览失败");
    assert!(preview.changes.is_empty());
    assert_eq!(preview.unscheduled.len(), 1);
    assert_eq!(preview.unscheduled[0].0, t);
    assert!(
        preview.unscheduled[0].1.contains("日历排除"),
        "{:?}",
        preview.unscheduled
    );
    assert!(
        preview.diagnostics.iter().any(|d| d.code == "E003"),
        "{:?}",
        preview.diagnostics
    );
    assert!(preview
        .warnings
        .iter()
        .any(|w| w.contains("硬截止")));
}

#[test]
fn deadline_maps_to_finish_no_later_than_constraint() {
    let a = uid();
    let mut req = req_base();
    let mut t = task_minutes(a, "A", 480);
    t.deadline = Some(common::day_offset(2)); // 周三
    req.tasks = vec![t];

    let built = build_project(&req);
    let pt = built
        .project
        .get_task(&built.id_to_key[&a])
        .expect("task present");
    assert_eq!(pt.constraints.len(), 1);
    assert!(matches!(
        pt.constraints[0],
        utf8proj_core::TaskConstraint::FinishNoLaterThan(_)
    ));
}
