//! Scheduler 服务层测试：预览 diff（锁定任务缺席）与应用事务
//! （apply_changes + change_log、锁定块 PolicyDenied 保护）。

mod common;

use common::{at, member, monday, req_base, task_minutes, uid};
use kejian_core::error::KejianError;
use kejian_sched::model::{ScheduleRequest, ScheduleStore, TaskScheduleChange};
use kejian_sched::service::Scheduler;

/// 内存 mock store：记录 apply 与日志调用（事务语义由真实实现保证）。
struct MemStore {
    req: ScheduleRequest,
    applied: Vec<TaskScheduleChange>,
    logs: Vec<String>,
    deny_apply: bool,
}

impl MemStore {
    fn new(req: ScheduleRequest) -> Self {
        Self {
            req,
            applied: Vec::new(),
            logs: Vec::new(),
            deny_apply: false,
        }
    }
}

impl ScheduleStore for MemStore {
    fn load_request(
        &self,
        _org_id: uuid::Uuid,
    ) -> impl std::future::Future<Output = kejian_core::error::KejianResult<ScheduleRequest>> + Send
    {
        let snapshot = self.req.clone();
        async move { Ok(snapshot) }
    }

    fn apply_changes(
        &mut self,
        _org_id: uuid::Uuid,
        changes: &[TaskScheduleChange],
    ) -> impl std::future::Future<Output = kejian_core::error::KejianResult<()>> + Send {
        let changes = changes.to_vec();
        let deny = self.deny_apply;
        async move {
            if deny {
                return Err(KejianError::Internal("模拟写失败".into()));
            }
            self.applied = changes;
            Ok(())
        }
    }

    fn append_change_log(
        &mut self,
        _org_id: uuid::Uuid,
        changes: &[TaskScheduleChange],
        summary: &str,
    ) -> impl std::future::Future<Output = kejian_core::error::KejianResult<()>> + Send {
        let summary = summary.to_string();
        let n = changes.len();
        async move {
            self.logs.push(format!("{summary}（{n} 条）"));
            Ok(())
        }
    }
}

#[tokio::test]
async fn preview_then_apply_happy_path() {
    let (m, normal, pinned) = (uid(), uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut tn = task_minutes(normal, "普通任务", 120);
    tn.assignee = Some(m);
    tn.scheduled_start = Some(at(monday(), 14, 0)); // 旧计划块
    tn.scheduled_end = Some(at(monday(), 16, 0));
    let mut tp = task_minutes(pinned, "锁定任务", 60);
    tp.assignee = Some(m);
    tp.schedule_pinned = true;
    tp.scheduled_start = Some(at(monday(), 10, 0));
    tp.scheduled_end = Some(at(monday(), 11, 0));
    req.tasks = vec![tn, tp];

    // 预览：纯函数，不触碰 store。
    let preview = Scheduler::preview(&req).expect("preview ok");
    assert_eq!(preview.changes.len(), 1, "只有未锁定任务产生变更");
    let ch = &preview.changes[0];
    assert_eq!(ch.task_id, normal);
    assert_eq!(ch.old_start, Some(at(monday(), 14, 0)));
    assert_eq!(ch.old_end, Some(at(monday(), 16, 0)));
    // earliest-fit：锁定块 10:00-11:00 前后各排 1 小时（09:00-10:00 + 11:00-12:00）。
    assert_eq!(ch.new_start, Some(at(monday(), 9, 0)));
    assert_eq!(ch.new_end, Some(at(monday(), 12, 0)));
    assert_eq!(ch.assignee, Some(m));
    assert!(
        preview.changes.iter().all(|c| c.task_id != pinned),
        "预览绝不含锁定任务"
    );

    // 应用：store 落盘 + change_log。
    let mut store = MemStore::new(req.clone());
    let n = Scheduler::apply(&mut store, req.org_id, &preview)
        .await
        .expect("apply ok");
    assert_eq!(n, 1);
    assert_eq!(store.applied.len(), 1);
    assert_eq!(store.applied[0].task_id, normal);
    assert_eq!(store.applied[0].new_start, Some(at(monday(), 9, 0)));
    assert_eq!(store.logs.len(), 1);
    assert!(store.logs[0].contains("应用排班预览"));
}

#[tokio::test]
async fn apply_rejects_pinned_task_changes() {
    let (m, t) = (uid(), uid());
    let mut req = req_base();
    req.members = vec![member(m, "张三", 480)];
    let mut tn = task_minutes(t, "后变锁定", 60);
    tn.assignee = Some(m);
    req.tasks = vec![tn];

    // 预览时任务未锁定。
    let preview = Scheduler::preview(&req).expect("preview ok");
    assert_eq!(preview.changes.len(), 1);

    // 预览生成后，用户把该任务锁定（store 中的权威状态已更新）。
    let mut after = req.clone();
    after.tasks[0].schedule_pinned = true;
    let mut store = MemStore::new(after);

    match Scheduler::apply(&mut store, req.org_id, &preview).await {
        Err(KejianError::PolicyDenied(msg)) => {
            assert!(msg.contains("锁定"), "{msg}");
        }
        other => panic!("期望 PolicyDenied，实际 {other:?}"),
    }
    // 保护生效：未落任何变更、未写日志。
    assert!(store.applied.is_empty());
    assert!(store.logs.is_empty());
}

#[tokio::test]
async fn apply_with_empty_changes_is_noop_but_logged() {
    let req = req_base();
    let preview = Scheduler::preview(&req).expect("empty preview ok");
    assert!(preview.changes.is_empty());

    let mut store = MemStore::new(req.clone());
    let n = Scheduler::apply(&mut store, req.org_id, &preview)
        .await
        .expect("apply ok");
    assert_eq!(n, 0);
    assert!(store.applied.is_empty());
    assert_eq!(store.logs.len(), 1, "空应用仍留审计痕迹");
}
