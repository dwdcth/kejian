//! `Scheduler`：预览（纯函数）与应用（锁定块保护 + store 事务写回）。

use std::collections::HashSet;

use kejian_core::contracts::Id;
use kejian_core::error::{KejianError, KejianResult};

use crate::builder::build_project;
use crate::model::{SchedulePreview, ScheduleRequest, ScheduleStore, TaskScheduleChange};
use crate::packer::pack;
use crate::solver::solve;

/// 排班服务门面（无状态；所有计算走自由函数，便于纯测）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Scheduler;

impl Scheduler {
    /// 生成排班预览（SPEC §5.3：纯函数，无副作用）。
    ///
    /// 流水线：builder（→ utf8proj Project）→ solver（CPM + 资源平衡 +
    /// 诊断透传；环依赖返回 [`KejianError::DependencyCycle`]）→ packer
    /// （15 分钟装箱）→ 汇总 `changes`/`warnings`/`diagnostics`/
    /// `critical_path`/`unscheduled`。
    pub fn preview(req: &ScheduleRequest) -> KejianResult<SchedulePreview> {
        let mut built = build_project(req);
        // CPM 层硬约束不可行（通常是 deadline 冲突导致负时差）不应让整个
        // 预览失败：摘除 deadline 约束重解，交由 Slot Packer 对不可行任务
        // 逐个分类进 `unscheduled`（容量不足/依赖过晚/日历排除）。
        let solved = match solve(req, &built) {
            Ok(s) => s,
            Err(KejianError::BadRequest(msg)) => {
                for t in built.project.tasks.iter_mut() {
                    t.constraints.clear();
                }
                let mut retried = solve(req, &built)?;
                retried.diagnostics.push(crate::model::SchedDiagnostic {
                    code: "E003".into(),
                    severity: crate::model::DiagnosticSeverity::Warning,
                    message: format!("CPM 硬约束不可行（{msg}），已摘除 deadline 约束重解"),
                    task_ids: Vec::new(),
                });
                retried.warnings.push(
                    "存在无法满足的硬截止（CPM 层不可行）：deadline 约束已忽略，相关任务将由装箱器按原因归入 unscheduled"
                        .into(),
                );
                retried
            }
            Err(e) => return Err(e),
        };

        let mut warnings = Vec::new();
        if !built.skipped_done.is_empty() {
            warnings.push(format!(
                "{} 个已完成/放弃任务未参与排班：{}",
                built.skipped_done.len(),
                built.skipped_done
                    .iter()
                    .map(|id| id.simple().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        // 剩余工期为 0 的跳过警告由 packer 统一产出（信息更全），此处不重复。
        warnings.extend(solved.warnings);

        let packed = pack(req);
        warnings.extend(packed.warnings);

        // 变更 diff：仅未锁定且成功落位的任务（锁定任务绝不出现在 changes）。
        let mut changes: Vec<TaskScheduleChange> = packed
            .placements
            .into_iter()
            .filter_map(|p| {
                let t = req.task(&p.task_id)?;
                if t.schedule_pinned {
                    return None; // 双保险：装箱器本就不产生锁定任务落位
                }
                Some(TaskScheduleChange {
                    task_id: p.task_id,
                    old_start: t.scheduled_start,
                    old_end: t.scheduled_end,
                    new_start: Some(p.start),
                    new_end: Some(p.end),
                    assignee: p.assignee,
                })
            })
            .collect();
        changes.sort_by(|a, b| a.task_id.cmp(&b.task_id));

        let unscheduled = packed.unscheduled;

        Ok(SchedulePreview {
            changes,
            warnings,
            diagnostics: solved.diagnostics,
            critical_path: solved.critical_path,
            unscheduled,
        })
    }

    /// 应用预览（SPEC §5.3：事务内更新未锁定任务并写入 change_log）。
    ///
    /// - **锁定块保护断言**：以 store 当前装载的请求为准（而非过期快照），
    ///   `changes` 里若含 `schedule_pinned` 任务直接返回
    ///   [`KejianError::PolicyDenied`]，绝不调用 `apply_changes`。
    /// - 无变更时为幂等 no-op（仍写一条空 change_log 以留审计痕迹）。
    /// - 返回应用的变更条数。
    pub async fn apply<S: ScheduleStore>(
        store: &mut S,
        org_id: Id,
        preview: &SchedulePreview,
    ) -> KejianResult<usize> {
        // 以权威数据为准做保护断言（防止预览生成后任务被锁定）。
        let current = store.load_request(org_id).await?;
        let pinned: HashSet<Id> = current
            .tasks
            .iter()
            .filter(|t| t.schedule_pinned)
            .map(|t| t.task_id)
            .collect();
        if let Some(hit) = preview.changes.iter().find(|c| pinned.contains(&c.task_id)) {
            return Err(KejianError::PolicyDenied(format!(
                "任务 {} 已被手动锁定（schedule_pinned），拒绝移动其计划块",
                hit.task_id.simple()
            )));
        }

        store.apply_changes(org_id, &preview.changes).await?;
        let summary = format!(
            "应用排班预览：{} 项变更、{} 项未排定、{} 条诊断",
            preview.changes.len(),
            preview.unscheduled.len(),
            preview.diagnostics.len()
        );
        store.append_change_log(org_id, &preview.changes, &summary).await?;
        Ok(preview.changes.len())
    }
}
