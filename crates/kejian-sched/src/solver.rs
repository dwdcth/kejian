//! 调用 `utf8proj_solver`（CPM + 资源平衡）并透传诊断码。
//!
//! 策略：`CpmSolver::new()` 先取**未平衡** CPM 结果（拿到原始关键路径与
//! 过载信息），再显式调 `level_resources`——因为 `CpmSolver::with_leveling()`
//! 虽然内置平衡，但其 `schedule()` 只返回 leveled schedule、**丢弃全部
//! L001–L004 诊断**（0.9.1 `lib.rs` Step 11 只取 `result.leveled_schedule`）。
//! 显式两步走才能把可解释诊断码完整透传给 `SchedulePreview`。

use std::collections::HashMap;

use kejian_core::contracts::Id;
use kejian_core::error::{KejianError, KejianResult};
use utf8proj_core::{Schedule, ScheduleError, Scheduler as _, Severity as UpSeverity};
use utf8proj_solver::{detect_overallocations, level_resources, CpmSolver};

use crate::builder::{resolve_task_ids_in_message, BuiltProject};
use crate::model::{DiagnosticSeverity, ScheduleRequest, SchedDiagnostic};

/// 求解产物：日粒度 CPM/平衡结果（供预览展示与上层甘特图），分钟级
/// 精确放置由 [`crate::packer`] 完成。
pub struct SolveOutcome {
    /// 未平衡 CPM 排程（utf8proj 原始结果）。
    pub base_schedule: Schedule,
    /// 资源平衡后排程（延迟后 start/finish）。
    pub leveled_schedule: Schedule,
    /// 关键路径（任务 UUID 有序链，取平衡后结果）。
    pub critical_path: Vec<Id>,
    /// 透传 + 合成的诊断（原码保留：L001–L004/W004/E003…）。
    pub diagnostics: Vec<SchedDiagnostic>,
    /// 人类可读警告（过载区间、工期延长等）。
    pub warnings: Vec<String>,
    /// 每任务日粒度时差（分钟；`Schedule.slack` 汇总）。
    pub slack_minutes: HashMap<Id, i64>,
}

/// utf8proj 严重级别 → kejian 诊断级别。
fn map_severity(s: &UpSeverity) -> DiagnosticSeverity {
    match s {
        UpSeverity::Error => DiagnosticSeverity::Error,
        UpSeverity::Warning => DiagnosticSeverity::Warning,
        UpSeverity::Hint => DiagnosticSeverity::Hint,
        UpSeverity::Info => DiagnosticSeverity::Info,
    }
}

/// `ScheduleError` → `KejianError`（环依赖单独归类，供上层 400 语义）。
fn map_schedule_error(e: ScheduleError) -> KejianError {
    match e {
        ScheduleError::CircularDependency(msg) => KejianError::DependencyCycle(msg),
        ScheduleError::Infeasible(msg) | ScheduleError::ConstraintViolation(msg) => {
            KejianError::BadRequest(format!("排班不可行：{msg}"))
        }
        other => KejianError::Internal(format!("utf8proj 求解失败：{other}")),
    }
}

/// CPM + 资源平衡求解（纯读，无副作用）。
pub fn solve(_req: &ScheduleRequest, built: &BuiltProject) -> KejianResult<SolveOutcome> {
    let solver = CpmSolver::new();
    let base_schedule = solver
        .schedule(&built.project)
        .map_err(map_schedule_error)?;

    // 资源平衡（RFC-0003：确定性、结构化原因、保留原始排程）。
    let leveling = level_resources(&built.project, &base_schedule, &built.calendar);

    let mut diagnostics = Vec::new();
    let mut warnings = Vec::new();

    // 1) 原码透传：level_resources 产出的 L001/L002/L003/L004 等诊断。
    for d in &leveling.diagnostics {
        diagnostics.push(SchedDiagnostic {
            code: d.code.as_str().to_string(),
            severity: map_severity(&d.severity),
            message: d.message.clone(),
            task_ids: resolve_task_ids_in_message(&d.message, &built.key_to_id),
        });
    }

    // 2) 平衡前置过载（未平衡 CPM 下的资源冲突）→ 警告（成员可读名）。
    for (resource_id, period) in detect_overallocations(&built.project, &base_schedule) {
        let member = built
            .project
            .resources
            .iter()
            .find(|r| r.id == resource_id)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| resource_id.clone());
        warnings.push(format!(
            "成员「{member}」在 {start}..{end} 过载（峰值 {peak:.0}%）：任务 {tasks}",
            start = period.start,
            end = period.end,
            peak = period.peak_usage * 100.0,
            tasks = period
                .involved_tasks
                .iter()
                .map(|k| built
                    .key_to_id
                    .get(k)
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| k.clone()))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }

    // 3) 平衡使项目工期延长 → L003 若上游未产出则补一条摘要警告（幂等去重）。
    if leveling.project_extended {
        let msg = format!(
            "资源平衡使项目工期延长至 {}（+{} 工作日）",
            leveling.new_project_end, leveling.metrics.project_duration_increase
        );
        let already = diagnostics
            .iter()
            .any(|d| d.code == "L003");
        if !already {
            warnings.push(msg);
        }
    }

    // 4) 未解决的资源冲突（L002）补充结构化任务定位。
    for conflict in &leveling.unresolved_conflicts {
        let mut task_ids: Vec<Id> = conflict
            .period
            .involved_tasks
            .iter()
            .filter_map(|k| built.key_to_id.get(k).copied())
            .collect();
        task_ids.sort();
        if let Some(existing) = diagnostics
            .iter_mut()
            .find(|d| d.code == "L002" && d.task_ids.is_empty())
        {
            existing.task_ids = task_ids;
        }
    }

    // 5) 关键路径与逐任务时差（取平衡后结果）。
    let critical_path = leveling
        .leveled_schedule
        .critical_path
        .iter()
        .filter_map(|k| built.key_to_id.get(k).copied())
        .collect();
    let mut slack_minutes = HashMap::new();
    for (key, st) in &leveling.leveled_schedule.tasks {
        if let Some(id) = built.key_to_id.get(key) {
            slack_minutes.insert(*id, st.slack.minutes);
        }
    }

    // 6) 资源容量映射提示（成员日容量大于日历工作窗 → 装箱层允许并行）。
    for r in &built.project.resources {
        if r.capacity > 1.0 + f32::EPSILON {
            warnings.push(format!(
                "成员「{}」日容量超过日历工作窗（capacity={:.2}），装箱将允许并行任务",
                r.name, r.capacity
            ));
        }
    }

    Ok(SolveOutcome {
        base_schedule,
        leveled_schedule: leveling.leveled_schedule,
        critical_path,
        diagnostics,
        warnings,
        slack_minutes,
    })
}
