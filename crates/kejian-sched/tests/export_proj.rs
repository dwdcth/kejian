//! `.proj` DSL 导出测试：任务/依赖/成员/日历全覆盖、标识符合法、转义、
//! 时长格式（只用 `h` 单位避开 upstream `m` 歧义）。

mod common;

use common::{member, req_base, task_minutes, uid};
use kejian_core::enums::{DepType, TaskStatus};
use kejian_sched::export::export_proj;
use kejian_sched::model::TaskDep;

/// 从导出文本提取全部任务 id（`task <id> "` 行）。
fn task_ids_in(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix("task "))
        .filter_map(|l| l.split_whitespace().next())
        .map(|s| s.to_string())
        .collect()
}

#[test]
fn export_contains_all_tasks_deps_members_calendar() {
    let (m, a, b, c, done) = (uid(), uid(), uid(), uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut ta = task_minutes(a, "分析\"需求\"", 90);
    ta.assignee = Some(m);
    ta.deadline = Some(common::day_offset(2));
    let mut tb = task_minutes(b, "开发", 480);
    tb.assignee = Some(m);
    tb.priority = 700;
    tb.deps.push(TaskDep {
        predecessor_id: a,
        dep_type: DepType::Ss,
        lag_minutes: 90, // +1.5h
    });
    let mut tc = task_minutes(c, "联调", 240);
    tc.deps.push(TaskDep {
        predecessor_id: b,
        dep_type: DepType::Fs,
        lag_minutes: -15, // -0.25h
    });
    tc.deps.push(TaskDep {
        predecessor_id: a,
        dep_type: DepType::Ff,
        lag_minutes: 0,
    });
    let mut td = task_minutes(done, "已完结", 60);
    td.status = TaskStatus::Done;
    req.tasks = vec![ta, tb, tc, td];

    let text = export_proj(&req);

    // 日历与成员。
    assert!(text.contains("working_hours: 09:00-18:00"), "{text}");
    assert!(text.contains("working_days: mon,tue,wed,thu,fri"), "{text}");
    assert!(
        text.contains(&format!("resource m_{} \"张三\"", m.simple())),
        "{text}"
    );

    // 全部活跃任务（done 只留注释行，不进语法）。
    let ids = task_ids_in(&text);
    let mut want = vec![
        format!("t_{}", a.simple()),
        format!("t_{}", b.simple()),
        format!("t_{}", c.simple()),
    ];
    want.sort();
    let mut got = ids.clone();
    got.sort();
    assert_eq!(got, want, "{text}");

    // 依赖：类型 + lag 小数形态；FS 省略类型；lag 0 省略。
    assert!(
        text.contains(&format!("depends: t_{} SS +1.5h", a.simple())),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "depends: t_{} -0.25h, t_{} FF",
            b.simple(),
            a.simple()
        )),
        "{text}"
    );

    // 标题引号转义 + 截止约束 + 优先级。
    assert!(text.contains("分析\\\"需求\\\""), "{text}");
    assert!(
        text.contains(&format!("finish_no_later_than: {}", common::day_offset(2))),
        "{text}"
    );
    assert!(text.contains("priority: 700"), "{text}");

    // 剩余工期（effort）为剩余分钟的小时形态。
    assert!(text.contains("effort: 1.5h"), "{text}");
    assert!(text.contains("effort: 8h"), "{text}");

    // 完成任务注释保留线索。
    assert!(text.contains("# 已完成："), "{text}");

    // 标识符合法（DSL identifier：字母/下划线开头，后接字母数字/_/-）。
    for id in ids {
        assert!(id.starts_with("t_"));
        assert!(
            id.len() == 34 && id[2..].chars().all(|c| c.is_ascii_hexdigit()),
            "非法标识符 {id}"
        );
    }
}

#[test]
fn export_hours_format_trims_zeros() {
    // 通过 effort 行验证分钟→小时格式：30 → 0.5h；15 → 0.25h；45 → 0.75h。
    let t = uid();
    let mut req = req_base();
    req.tasks = vec![task_minutes(t, "T", 30)];
    assert!(export_proj(&req).contains("effort: 0.5h"));

    let mut req2 = req_base();
    req2.tasks = vec![task_minutes(uid(), "T", 15)];
    assert!(export_proj(&req2).contains("effort: 0.25h"));

    let mut req3 = req_base();
    req3.tasks = vec![task_minutes(uid(), "T", 45)];
    assert!(export_proj(&req3).contains("effort: 0.75h"));
}

#[test]
fn export_pinned_and_leaves_annotations() {
    let (m, p) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "李四", 480)];
    let mut tp = task_minutes(p, "锁", 60);
    tp.schedule_pinned = true;
    tp.assignee = Some(m);
    tp.scheduled_start = Some(common::at(common::monday(), 10, 0));
    tp.scheduled_end = Some(common::at(common::monday(), 11, 0));
    req.tasks = vec![tp];
    req.leaves = vec![kejian_sched::model::LeaveInterval {
        member_id: m,
        start: common::at(common::day_offset(2), 0, 0),
        end: common::at(common::day_offset(3), 0, 0),
        reason: Some("年假".into()),
    }];

    let text = export_proj(&req);
    assert!(text.contains("schedule_pinned"), "{text}");
    assert!(text.contains("leave m_"), "{text}");
    assert!(text.contains("年假"), "{text}");
}
