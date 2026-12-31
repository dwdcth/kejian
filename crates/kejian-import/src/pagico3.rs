//! Pagico3 v3 SQLite importer (strictly read-only via `sea_orm` `sqlite://...?mode=ro`,
//! zero `rusqlite` dependency).
//!
//! Imports:
//! - `projects` -> `projects`
//! - `tasks` -> `tasks` (preserving `project_id IS NULL` inbox semantics)
//! - `time_records` -> `time_entries`
//! - `project_edges` -> `task_dependencies` (with `kejian_core::dag::ensure_acyclic` cycle guard;
//!   cycle-forming edges are skipped with a warning rather than failing the import)

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
    DatabaseConnection, EntityTrait, QueryFilter, QueryResult, Set, Statement, TransactionTrait,
};
use kejian_core::backend::sqlite_glob_prefix;
use kejian_core::dag::{Edge, NodeRef, ensure_acyclic};
use kejian_core::entities::task_dependencies;
use kejian_core::{KejianError, KejianResult};
use uuid::Uuid;

use crate::contracts::{ImportKind, ImportOptions, ImportSummary};
use crate::util::{
    self, ImportIdMap, TempFileGuard, UpsertStatus, deterministic_id, find_actor_member,
    import_project, import_task, import_time_entry,
};

const DEFAULT_COLOR: &str = "#42a5f5";

/// Import a Pagico3 SQLite database supplied as raw bytes (writes to a guarded temp file,
/// opens read-only via `mode=ro`, and deletes the temp file on drop).
pub async fn import_bytes(
    db: &DatabaseConnection,
    bytes: &[u8],
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    if bytes.is_empty() {
        return Err(KejianError::BadRequest("Pagico3 SQLite 数据为空".into()));
    }
    let tmp = TempFileGuard::write_unique("kejian-pagico3-import", "sqlite", bytes)?;
    import_path(db, tmp.path(), opts).await
}

/// Import a Pagico3 SQLite database from a local file path (opened strictly read-only).
pub async fn import_path(
    db: &DatabaseConnection,
    path: &Path,
    opts: &ImportOptions,
) -> KejianResult<ImportSummary> {
    let uri = util::sqlite_readonly_uri(path)?;
    let mut connect_opts = ConnectOptions::new(uri);
    connect_opts.max_connections(1).sqlx_logging(false);
    let src = Database::connect(connect_opts).await.map_err(|e| {
        KejianError::BadRequest(format!("无法以只读模式打开 Pagico3 SQLite：{e}"))
    })?;

    let mut summary = ImportSummary::new(ImportKind::Pagico3, opts.dry_run);
    let tx = db.begin().await?;
    let res = import_from_source(&src, &tx, opts, &mut summary).await;
    let _ = src.close().await;

    match res {
        Ok(()) => {
            if opts.dry_run {
                tx.rollback().await?;
            } else {
                tx.commit().await?;
            }
            Ok(summary)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

async fn table_exists(src: &DatabaseConnection, table_name: &str) -> KejianResult<bool> {
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
        [table_name.into()],
    );
    Ok(src.query_one(stmt).await?.is_some())
}

async fn table_columns(src: &DatabaseConnection, table_name: &str) -> KejianResult<HashSet<String>> {
    // Callers only pass allowlisted static table names.
    let sql = format!("PRAGMA table_info(\"{table_name}\")");
    let rows = src
        .query_all(Statement::from_string(DatabaseBackend::Sqlite, sql))
        .await?;
    let mut cols = HashSet::new();
    for row in rows {
        if let Ok(name) = row.try_get::<String>("", "name") {
            cols.insert(name);
        }
    }
    Ok(cols)
}

/// Optional prefix lookup using SQLite `GLOB` (never `LIKE 'A-%'`).
#[allow(dead_code)]
async fn query_prefixed_ids(
    src: &DatabaseConnection,
    table_name: &str,
    col_name: &str,
    prefix: &str,
) -> KejianResult<Vec<String>> {
    let pattern = sqlite_glob_prefix(prefix);
    let sql = format!(
        "SELECT CAST(\"{col_name}\" AS TEXT) AS val FROM \"{table_name}\" WHERE CAST(\"{col_name}\" AS TEXT) GLOB ?"
    );
    let rows = src
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            sql,
            [pattern.into()],
        ))
        .await?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(Some(v)) = row.try_get::<Option<String>>("", "val") {
            out.push(v);
        }
    }
    Ok(out)
}

fn pick_col<'a>(cols: &HashSet<String>, candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|c| cols.contains(*c))
}

fn select_cast_expr(col: Option<&str>, alias: &str) -> String {
    match col {
        Some(c) => format!("CAST(\"{c}\" AS TEXT) AS \"{alias}\""),
        None => format!("NULL AS \"{alias}\""),
    }
}

fn row_opt_str(row: &QueryResult, alias: &str) -> Option<String> {
    row.try_get::<Option<String>>("", alias)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_flex_bool(val: Option<&str>) -> bool {
    matches!(
        val.map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "done" | "completed" | "archived")
    )
}

fn parse_flex_datetime(raw: Option<&str>) -> Option<NaiveDateTime> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    // Unix timestamp (seconds or milliseconds).
    if s.chars().all(|c| c.is_ascii_digit() || c == '-')
        && let Ok(num) = s.parse::<i64>()
    {
        if num.abs() >= 1_000_000_000_000 {
            return DateTime::from_timestamp_millis(num).map(|dt| dt.naive_utc());
        }
        if num > 0 {
            return DateTime::from_timestamp(num, 0).map(|dt| dt.naive_utc());
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.naive_utc());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt);
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0);
    }
    None
}

fn parse_flex_utc(raw: Option<&str>) -> Option<DateTime<Utc>> {
    parse_flex_datetime(raw).map(|dt| dt.and_utc())
}

fn parse_flex_i64(raw: Option<&str>) -> Option<i64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<i64>()
        .ok()
        .or_else(|| s.parse::<f64>().ok().map(|f| f.round() as i64))
}

fn normalize_status(raw: Option<&str>, done_at: Option<NaiveDateTime>) -> &'static str {
    if let Some(s) = raw {
        match s.trim().to_ascii_lowercase().as_str() {
            "done" | "completed" | "closed" | "1" | "true" => return "done",
            "doing" | "in_progress" | "in-progress" | "active" => return "doing",
            "dropped" | "cancelled" | "canceled" => return "dropped",
            "todo" | "open" | "pending" | "0" | "false" => return "todo",
            _ => {}
        }
    }
    if done_at.is_some() { "done" } else { "todo" }
}

fn normalize_dep_type(raw: Option<&str>) -> &'static str {
    match raw
        .map(|s| s.trim().to_ascii_uppercase())
        .as_deref()
    {
        Some("SS") => "SS",
        Some("FF") => "FF",
        Some("SF") => "SF",
        _ => "FS",
    }
}

fn normalize_node_type(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("project" | "proj") => Some("project"),
        Some("task" | "todo" | "item") => Some("task"),
        _ => None,
    }
}

async fn import_from_source<C: ConnectionTrait>(
    src: &DatabaseConnection,
    db: &C,
    opts: &ImportOptions,
    summary: &mut ImportSummary,
) -> KejianResult<()> {
    let org = opts.organization_id;
    let mut ids = ImportIdMap::default();
    let mut project_ext_map: HashMap<String, Uuid> = HashMap::new();
    let mut task_ext_map: HashMap<String, Uuid> = HashMap::new();

    // Verify source looks like a SQLite database with at least one Pagico3 table.
    let has_projects = table_exists(src, "projects").await?;
    let has_tasks = table_exists(src, "tasks").await?;
    let has_time_records = table_exists(src, "time_records").await?;
    let has_edges = table_exists(src, "project_edges").await?;
    if !has_projects && !has_tasks && !has_time_records && !has_edges {
        return Err(KejianError::BadRequest(
            "Pagico3 SQLite 中未发现 projects / tasks / time_records / project_edges 表".into(),
        ));
    }

    // 1. projects
    if has_projects {
        let cols = table_columns(src, "projects").await?;
        let id_col = pick_col(&cols, &["id", "project_id", "uuid"]);
        let name_col = pick_col(&cols, &["name", "title"]);
        let color_col = pick_col(&cols, &["color"]);
        let archived_col = pick_col(&cols, &["archived_at", "archived", "is_archived"]);
        let deleted_col = pick_col(&cols, &["deleted_at"]);
        let code_col = pick_col(&cols, &["code", "seq_key", "prefix_key"]);

        if let Some(code_c) = code_col {
            // Validate prefix lookup pattern obeys SQLite GLOB rule (propagate errors).
            let _prefixed = query_prefixed_ids(src, "projects", code_c, "P-").await?;
        }

        let sql = format!(
            "SELECT {}, {}, {}, {}, {} FROM \"projects\"",
            select_cast_expr(id_col, "id"),
            select_cast_expr(name_col, "name"),
            select_cast_expr(color_col, "color"),
            select_cast_expr(archived_col, "archived"),
            select_cast_expr(deleted_col, "deleted_at"),
        );
        let rows = src
            .query_all(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
        for row in rows {
            if row_opt_str(&row, "deleted_at").is_some() {
                continue;
            }
            let Some(ext_id) = row_opt_str(&row, "id") else {
                summary.warnings.push("projects 行缺少 id，已跳过".into());
                continue;
            };
            let name = row_opt_str(&row, "name").unwrap_or_else(|| format!("Project {ext_id}"));
            let color = row_opt_str(&row, "color").unwrap_or_else(|| DEFAULT_COLOR.to_string());
            let archived_raw = row_opt_str(&row, "archived");
            let archived = parse_flex_bool(archived_raw.as_deref())
                || parse_flex_datetime(archived_raw.as_deref()).is_some();
            let preferred_id = deterministic_id(org, "pagico3:project", &ext_id);

            let (pid, status) = import_project(
                db,
                &mut ids,
                org,
                &name,
                None,
                Some(&ext_id),
                &color,
                false,
                None,
                true,
                archived,
                None,
                Some(preferred_id),
            )
            .await?;
            project_ext_map.insert(ext_id, pid);
            match status {
                UpsertStatus::Created => summary.projects_created += 1,
                UpsertStatus::Existing => summary.skipped_existing += 1,
                UpsertStatus::Cached => {}
            }
        }
    }

    // 2. tasks (project_id IS NULL preserved as inbox!)
    if has_tasks {
        let cols = table_columns(src, "tasks").await?;
        let id_col = pick_col(&cols, &["id", "task_id", "uuid"]);
        let name_col = pick_col(&cols, &["name", "title"]);
        let proj_col = pick_col(&cols, &["project_id"]);
        let status_col = pick_col(&cols, &["status", "state"]);
        let done_col = pick_col(&cols, &["done_at", "completed_at"]);
        let is_done_col = pick_col(&cols, &["is_done", "completed", "done"]);
        let due_col = pick_col(&cols, &["due_at", "due_date", "deadline"]);
        let est_col = pick_col(&cols, &["estimate_minutes", "estimated_minutes"]);
        let prio_col = pick_col(&cols, &["priority"]);
        let deleted_col = pick_col(&cols, &["deleted_at"]);

        let sql = format!(
            "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM \"tasks\"",
            select_cast_expr(id_col, "id"),
            select_cast_expr(name_col, "name"),
            select_cast_expr(proj_col, "project_id"),
            select_cast_expr(status_col, "status"),
            select_cast_expr(done_col, "done_at"),
            select_cast_expr(is_done_col, "is_done"),
            select_cast_expr(due_col, "due_at"),
            select_cast_expr(est_col, "estimate_minutes"),
            select_cast_expr(prio_col, "priority"),
            select_cast_expr(deleted_col, "deleted_at"),
        );
        let rows = src
            .query_all(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
        for row in rows {
            if row_opt_str(&row, "deleted_at").is_some() {
                continue;
            }
            let Some(ext_id) = row_opt_str(&row, "id") else {
                summary.warnings.push("tasks 行缺少 id，已跳过".into());
                continue;
            };
            let name = row_opt_str(&row, "name").unwrap_or_else(|| format!("Task {ext_id}"));
            let project_id = match row_opt_str(&row, "project_id") {
                None => None, // Inbox task semantics preserved!
                Some(ext_pid) => match project_ext_map.get(&ext_pid).copied() {
                    Some(pid) => Some(pid),
                    None => {
                        summary.warnings.push(format!(
                            "任务 \"{name}\" 引用的项目 {ext_pid} 不存在，已保留在收件箱"
                        ));
                        None
                    }
                },
            };
            let mut done_at = parse_flex_datetime(row_opt_str(&row, "done_at").as_deref());
            let is_done = parse_flex_bool(row_opt_str(&row, "is_done").as_deref());
            let raw_status = row_opt_str(&row, "status");
            let status_str = normalize_status(
                raw_status.as_deref().or(if is_done { Some("done") } else { None }),
                done_at,
            );
            if status_str == "done" && done_at.is_none() {
                done_at = Some(Utc::now().naive_utc());
            }
            let due_at = parse_flex_utc(row_opt_str(&row, "due_at").as_deref());
            let estimate_minutes =
                parse_flex_i64(row_opt_str(&row, "estimate_minutes").as_deref())
                    .map(|v| v as i32);
            let priority = parse_flex_i64(row_opt_str(&row, "priority").as_deref())
                .unwrap_or(0) as i32;
            let preferred_id = deterministic_id(org, "pagico3:task", &ext_id);

            let (tid, status) = import_task(
                db,
                &mut ids,
                org,
                project_id,
                &name,
                Some(&ext_id),
                done_at,
                Some(status_str),
                due_at,
                estimate_minutes,
                priority,
                Some(preferred_id),
            )
            .await?;
            task_ext_map.insert(ext_id, tid);
            match status {
                UpsertStatus::Created => summary.tasks_created += 1,
                UpsertStatus::Existing => summary.skipped_existing += 1,
                UpsertStatus::Cached => {}
            }
        }
    }

    // 3. time_records
    if has_time_records {
        let cols = table_columns(src, "time_records").await?;
        let id_col = pick_col(&cols, &["id", "record_id", "uuid"]);
        let task_col = pick_col(&cols, &["task_id"]);
        let proj_col = pick_col(&cols, &["project_id"]);
        let desc_col = pick_col(&cols, &["description", "note", "notes", "title", "memo"]);
        let start_col = pick_col(&cols, &["start", "start_at", "started_at", "start_time"]);
        let end_col = pick_col(&cols, &["end", "end_at", "ended_at", "end_time"]);
        let dur_col = pick_col(&cols, &["duration_seconds", "duration", "seconds"]);
        let billable_col = pick_col(&cols, &["billable", "is_billable"]);
        let deleted_col = pick_col(&cols, &["deleted_at"]);

        let sql = format!(
            "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {} FROM \"time_records\"",
            select_cast_expr(id_col, "id"),
            select_cast_expr(task_col, "task_id"),
            select_cast_expr(proj_col, "project_id"),
            select_cast_expr(desc_col, "description"),
            select_cast_expr(start_col, "start"),
            select_cast_expr(end_col, "end"),
            select_cast_expr(dur_col, "duration"),
            select_cast_expr(billable_col, "billable"),
            select_cast_expr(deleted_col, "deleted_at"),
        );
        let rows = src
            .query_all(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;

        if !rows.is_empty() {
            let member = find_actor_member(db, org, opts.actor_user_id)
                .await?
                .ok_or_else(|| {
                    KejianError::BadRequest("当前操作用户在目标组织中不是有效成员".into())
                })?;

            for (idx, row) in rows.into_iter().enumerate() {
                if row_opt_str(&row, "deleted_at").is_some() {
                    continue;
                }
                let ext_id =
                    row_opt_str(&row, "id").unwrap_or_else(|| format!("row-{idx}"));
                let Some(start) = parse_flex_datetime(row_opt_str(&row, "start").as_deref()) else {
                    summary
                        .warnings
                        .push(format!("time_records({ext_id}) 缺少有效 start 时间，已跳过"));
                    continue;
                };
                let end = parse_flex_datetime(row_opt_str(&row, "end").as_deref()).or_else(|| {
                    parse_flex_i64(row_opt_str(&row, "duration").as_deref())
                        .filter(|&d| d >= 0)
                        .map(|secs| start + Duration::seconds(secs))
                });
                let project_id = row_opt_str(&row, "project_id")
                    .and_then(|p| project_ext_map.get(&p).copied());
                let task_id =
                    row_opt_str(&row, "task_id").and_then(|t| task_ext_map.get(&t).copied());
                let description = row_opt_str(&row, "description").unwrap_or_default();
                let billable = parse_flex_bool(row_opt_str(&row, "billable").as_deref());
                let preferred_id = deterministic_id(org, "pagico3:time_record", &ext_id);

                let (_, status) = import_time_entry(
                    db,
                    org,
                    opts.actor_user_id,
                    member.id,
                    project_id,
                    None,
                    task_id,
                    &description,
                    billable,
                    None,
                    Vec::new(),
                    start,
                    end,
                    "work",
                    Some(preferred_id),
                )
                .await?;
                match status {
                    UpsertStatus::Created => summary.time_entries_created += 1,
                    UpsertStatus::Existing => summary.skipped_existing += 1,
                    UpsertStatus::Cached => {}
                }
            }
        }
    }

    // 4. project_edges -> task_dependencies (DAG cycle check via kejian_core::dag::ensure_acyclic)
    if has_edges {
        let cols = table_columns(src, "project_edges").await?;
        let pred_col = pick_col(
            &cols,
            &[
                "predecessor_id",
                "from_id",
                "src_id",
                "source_id",
                "parent_id",
            ],
        );
        let succ_col = pick_col(
            &cols,
            &["successor_id", "to_id", "dst_id", "target_id", "child_id"],
        );
        let pred_type_col = pick_col(&cols, &["predecessor_type", "from_type", "src_type", "source_type"]);
        let succ_type_col = pick_col(&cols, &["successor_type", "to_type", "dst_type", "target_type"]);
        let dep_type_col = pick_col(&cols, &["dep_type", "edge_type", "type", "kind"]);
        let lag_col = pick_col(&cols, &["lag_minutes", "lag"]);
        let deleted_col = pick_col(&cols, &["deleted_at"]);

        if pred_col.is_none() || succ_col.is_none() {
            summary
                .warnings
                .push("project_edges 表缺少起止节点列，已跳过依赖导入".into());
        } else {
            let existing_models = task_dependencies::Entity::find()
                .filter(task_dependencies::Column::OrganizationId.eq(org))
                .filter(task_dependencies::Column::DeletedAt.is_null())
                .all(db)
                .await?;
            let mut existing_edges: Vec<Edge> = existing_models
                .iter()
                .map(|m| Edge::new(m.predecessor_node(), m.successor_node()))
                .collect();

            let sql = format!(
                "SELECT {}, {}, {}, {}, {}, {}, {} FROM \"project_edges\"",
                select_cast_expr(pred_col, "pred_id"),
                select_cast_expr(succ_col, "succ_id"),
                select_cast_expr(pred_type_col, "pred_type"),
                select_cast_expr(succ_type_col, "succ_type"),
                select_cast_expr(dep_type_col, "dep_type"),
                select_cast_expr(lag_col, "lag_minutes"),
                select_cast_expr(deleted_col, "deleted_at"),
            );
            let rows = src
                .query_all(Statement::from_string(DatabaseBackend::Sqlite, sql))
                .await?;

            for row in rows {
                if row_opt_str(&row, "deleted_at").is_some() {
                    continue;
                }
                let (Some(raw_pred), Some(raw_succ)) =
                    (row_opt_str(&row, "pred_id"), row_opt_str(&row, "succ_id"))
                else {
                    summary.warnings.push("project_edges 行缺少起止节点 id，已跳过".into());
                    continue;
                };

                let resolve_node = |raw_id: &str, raw_type: Option<&str>| -> Option<NodeRef> {
                    match normalize_node_type(raw_type) {
                        Some("task") => task_ext_map.get(raw_id).copied().map(NodeRef::task),
                        Some("project") => {
                            project_ext_map.get(raw_id).copied().map(NodeRef::project)
                        }
                        _ => task_ext_map
                            .get(raw_id)
                            .copied()
                            .map(NodeRef::task)
                            .or_else(|| project_ext_map.get(raw_id).copied().map(NodeRef::project)),
                    }
                };

                let pred_type_raw = row_opt_str(&row, "pred_type");
                let succ_type_raw = row_opt_str(&row, "succ_type");
                let (Some(pred_node), Some(succ_node)) = (
                    resolve_node(&raw_pred, pred_type_raw.as_deref()),
                    resolve_node(&raw_succ, succ_type_raw.as_deref()),
                ) else {
                    summary.warnings.push(format!(
                        "project_edges({raw_pred} -> {raw_succ}) 引用了未找到的节点，已跳过"
                    ));
                    continue;
                };

                // Idempotent duplicate edge check.
                if existing_edges
                    .iter()
                    .any(|e| e.predecessor == pred_node && e.successor == succ_node)
                {
                    summary.skipped_existing += 1;
                    continue;
                }

                let candidate = Edge::new(pred_node.clone(), succ_node.clone());
                if let Err(KejianError::DependencyCycle(desc)) =
                    ensure_acyclic(&existing_edges, &candidate)
                {
                    summary
                        .warnings
                        .push(format!("跳过成环依赖 ({raw_pred} -> {raw_succ})：{desc}"));
                    continue;
                }

                let dep_type = normalize_dep_type(row_opt_str(&row, "dep_type").as_deref());
                let lag_minutes = parse_flex_i64(row_opt_str(&row, "lag_minutes").as_deref())
                    .unwrap_or(0) as i32;
                let edge_key = format!(
                    "{}:{}->{}:{}:{}",
                    pred_node.entity_type, pred_node.id, succ_node.entity_type, succ_node.id, dep_type
                );
                let edge_id = deterministic_id(org, "pagico3:edge", &edge_key);
                let now = Utc::now().naive_utc();
                if let Some(existing) = task_dependencies::Entity::find_by_id(edge_id)
                    .filter(task_dependencies::Column::OrganizationId.eq(org))
                    .one(db)
                    .await?
                {
                    if existing.deleted_at.is_none() {
                        summary.skipped_existing += 1;
                        continue;
                    }
                    let mut am: task_dependencies::ActiveModel = existing.into();
                    am = am.reset_all();
                    am.dep_type = Set(dep_type.to_string());
                    am.lag_minutes = Set(lag_minutes);
                    am.deleted_at = Set(None);
                    am.updated_at = Set(Some(now));
                    am.update(db).await?;
                    existing_edges.push(candidate);
                    summary.dependencies_created += 1;
                    continue;
                }
                task_dependencies::ActiveModel {
                    id: Set(edge_id),
                    organization_id: Set(org),
                    predecessor_type: Set(pred_node.entity_type.clone()),
                    predecessor_id: Set(pred_node.id),
                    successor_type: Set(succ_node.entity_type.clone()),
                    successor_id: Set(succ_node.id),
                    dep_type: Set(dep_type.to_string()),
                    lag_minutes: Set(lag_minutes),
                    created_at: Set(Some(now)),
                    updated_at: Set(Some(now)),
                    ..Default::default()
                }
                .insert(db)
                .await?;
                existing_edges.push(candidate);
                summary.dependencies_created += 1;
            }
        }
    }

    Ok(())
}
