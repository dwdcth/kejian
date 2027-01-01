//! `kejian-cli`：无头服务端与运维命令行入口（不依赖 `kejian-ui`，保持二进制精简）。
//!
//! 子命令：
//! - `serve`：启动 `kejian-server` HTTP + `/api/v1/*` + `/sync/*` + `/mcp` + `/events` + HTMX WebUI；
//! - `mcp-stdio`：以本地 SQLite 启动 MCP JSON-RPC 2.0 stdio 服务（`tracing` 强制输出到 `stderr`，保证 `stdout` 纯净）；
//! - `sync`：HTTP 增量同步（`push` / `pull` / `conflicts`）；
//! - `import`：执行全部 13 种数据导入器（支持 `--dry-run`）；
//! - `export`：导出 `solidtime-zip` / `csv` / `md-dir` / `proj`；
//! - `sched`：自动排班预览与应用（保护 `schedule_pinned` 锁定块）；
//! - `db-check`：校验迁移状态、`sqlite_version()` 与核心表行数。

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set, Statement,
};
use kejian_core::backend::KejianBackend;
use kejian_core::entities::{
    fixed_events, member_leaves, members, organizations, sync_conflicts, sync_state,
    task_dependencies, tasks, users,
};
use kejian_core::storage::Storage;
use kejian_core::{ConflictStatus, DepType, Id, KejianError, KejianResult, TaskStatus};
use kejian_import::{export_detailed_csv, export_solidtime_zip, run_import_path, ImportKind, ImportOptions};
use kejian_notes::fs_sync::export_notes_to_dir;
use kejian_notes::service::NotesService;
use kejian_sched::{
    export_proj, parse_dep_type, FixedEvent, LeaveInterval, MemberCapacity, SchedTask,
    ScheduleRequest, ScheduleStore, Scheduler, TaskDep, TaskScheduleChange, WorkCalendar,
};
use kejian_server::{serve, ServerState};
use kejian_sync::applier::CoreEntityApplier;
use kejian_sync::client::{
    apply_pulled_with_applier, build_push_request, HttpRequest, HttpResponse, HttpSyncClient,
    HttpTransport, SyncClient,
};
use kejian_sync::entities::sync_base_snapshots;
use kejian_sync::SyncEventBus;
use uuid::Uuid;

const MAX_PULL_PAGES: usize = 100;

#[derive(Parser, Debug)]
#[command(name = "kejian-cli", version, about = "刻简 (Kejian) 命令行工具（无头 Server / MCP / 同步 / 导入导出 / 排班）")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 启动 HTTP + HTMX WebUI + Sync + MCP 服务端（缺省使用桌面端默认 SQLite）
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        addr: SocketAddr,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// 启动 MCP JSON-RPC 2.0 stdio 服务（缺省自动发现桌面端本地库/用户/组织；日志走 stderr）
    McpStdio {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        org: Option<Id>,
        #[arg(long)]
        user: Option<Id>,
    },
    /// 与远端 kejian-server 执行增量双向同步
    Sync {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        org: Id,
        #[arg(long)]
        remote: String,
        #[arg(long)]
        token: String,
        #[command(subcommand)]
        action: SyncAction,
    },
    /// 从文件或目录导入数据（支持全部 13 种导入格式）
    Import {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        org: Id,
        #[arg(long)]
        user: Id,
        #[arg(long, default_value = "siyuan")]
        kind: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// 导出组织数据（solidtime-zip / csv / md-dir / proj）
    Export {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        org: Id,
        #[arg(long, value_enum)]
        format: ExportFormat,
        #[arg(long)]
        out: PathBuf,
    },
    /// 自动排班求解（preview / apply）
    Sched {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        org: Id,
        #[command(subcommand)]
        action: SchedAction,
    },
    /// 检查数据库迁移、SQLite 版本与核心表行数
    DbCheck {
        #[arg(long)]
        db: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum SyncAction {
    /// 推送本地快照到远端（可选指定实体 UUID；缺省推送全部未同步变更快照）
    Push {
        #[arg(long)]
        entity: Vec<Id>,
    },
    /// 从远端增量拉取变更并更新游标
    Pull {
        #[arg(long, default_value_t = 200)]
        limit: u64,
    },
    /// 列出本地待裁决冲突
    Conflicts,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum ExportFormat {
    SolidtimeZip,
    Csv,
    MdDir,
    Proj,
}

#[derive(Subcommand, Debug)]
enum SchedAction {
    /// 计算排班预览（纯计算，不改数据库）
    Preview,
    /// 应用排班预览到未锁定任务（保护 schedule_pinned）
    Apply,
}

fn db_url(path: &Path) -> String {
    if path.as_os_str() == ":memory:" {
        "sqlite::memory:".to_string()
    } else {
        format!("sqlite://{}?mode=rwc", path.display())
    }
}

async fn open_backend(path: &Path) -> KejianResult<KejianBackend> {
    if path.as_os_str() != ":memory:"
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let device_id = format!("cli-{}", Uuid::new_v4().simple());
    KejianBackend::connect(&db_url(path), &device_id).await
}

const MAX_SYNC_HTTP_BYTES: usize = 16 * 1024 * 1024;

fn bounded_sync_http_client() -> KejianResult<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| KejianError::Internal(format!("构造 HTTP 客户端失败：{e}")))
}

fn build_http_transport(
    client: reqwest::Client,
) -> Box<HttpTransport<'static>> {
    Box::new(move |req: HttpRequest| {
        let c = client.clone();
        Box::pin(async move {
            let mut builder = if req.method == "POST" {
                c.post(&req.url).body(req.body)
            } else {
                c.get(&req.url)
            };
            for (k, v) in req.headers {
                builder = builder.header(k, v);
            }
            let mut resp = builder
                .send()
                .await
                .map_err(|e| KejianError::Internal(format!("HTTP 请求失败：{e}")))?;
            let status = resp.status().as_u16();
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| KejianError::Internal(format!("读取响应体失败：{e}")))?
            {
                if body.len().saturating_add(chunk.len()) > MAX_SYNC_HTTP_BYTES {
                    return Err(KejianError::Internal("同步响应体超过 16 MiB 上限".into()));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(HttpResponse { status, body })
        })
    })
}

fn parse_hhmm_minutes(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':')?;
    Some(h.trim().parse::<u16>().ok()? * 60 + m.trim().parse::<u16>().ok()?)
}

async fn load_schedule_request(db: &DatabaseConnection, org_id: Id) -> KejianResult<ScheduleRequest> {
    let backend = KejianBackend::new(db.clone(), "cli-sched");
    let org = backend.repos().find_organization(org_id).await?;
    let mut req = ScheduleRequest::new(org_id, org.name);
    req.calendar = WorkCalendar {
        workdays_mask: org.workdays_mask as u8,
        workday_start: parse_hhmm_minutes(&org.workday_start).unwrap_or(9 * 60),
        workday_end: parse_hhmm_minutes(&org.workday_end).unwrap_or(18 * 60),
    };
    req.schedule_from = Utc::now().date_naive();
    req.now = Utc::now().naive_utc();
    req.horizon_days = 30;

    let db_members = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(org_id))
        .filter(members::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    for m in db_members {
        let name = users::Entity::find_by_id(m.user_id)
            .one(db)
            .await?
            .map(|u| u.name)
            .unwrap_or_else(|| "成员".into());
        req.members.push(MemberCapacity {
            member_id: m.id,
            name,
            daily_capacity_minutes: org.default_daily_capacity_minutes,
        });
    }

    let deps = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org_id))
        .filter(task_dependencies::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut dep_map: BTreeMap<Id, Vec<TaskDep>> = BTreeMap::new();
    for d in deps {
        dep_map.entry(d.successor_id).or_default().push(TaskDep {
            predecessor_id: d.predecessor_id,
            dep_type: parse_dep_type(&d.dep_type).unwrap_or(DepType::Fs),
            lag_minutes: d.lag_minutes,
        });
    }

    let db_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org_id))
        .filter(tasks::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    for t in db_tasks {
        let status = t.status_enum();
        if matches!(status, TaskStatus::Done | TaskStatus::Dropped) {
            continue;
        }
        req.tasks.push(SchedTask {
            task_id: t.id,
            title: t.name,
            status,
            estimate_minutes: t.estimate_minutes,
            duration_minutes: t.estimate_minutes,
            minutes_spent: (t.spent_time / 60) as i32,
            priority: t.priority,
            deadline: t.due_at.map(|d| d.date_naive()),
            assignee: t.assignee_id,
            deps: dep_map.remove(&t.id).unwrap_or_default(),
            schedule_pinned: t.schedule_pinned,
            scheduled_start: t.scheduled_start.map(|d| d.naive_utc()),
            scheduled_end: t.scheduled_end.map(|d| d.naive_utc()),
        });
    }

    for lv in member_leaves::Entity::find()
        .filter(member_leaves::Column::OrganizationId.eq(org_id))
        .filter(member_leaves::Column::DeletedAt.is_null())
        .all(db)
        .await?
    {
        req.leaves.push(LeaveInterval {
            member_id: lv.member_id,
            start: lv.start.naive_utc(),
            end: lv.end.naive_utc(),
            reason: lv.reason,
        });
    }

    for fe in fixed_events::Entity::find()
        .filter(fixed_events::Column::OrganizationId.eq(org_id))
        .filter(fixed_events::Column::DeletedAt.is_null())
        .all(db)
        .await?
    {
        req.fixed_events.push(FixedEvent {
            member_id: fe.member_id,
            title: fe.title,
            start: fe.start.naive_utc(),
            end: fe.end.naive_utc(),
        });
    }
    Ok(req)
}

struct SeaOrmScheduleStore {
    db: DatabaseConnection,
    device_id: String,
}

impl ScheduleStore for SeaOrmScheduleStore {
    async fn load_request(&self, org_id: Id) -> KejianResult<ScheduleRequest> {
        load_schedule_request(&self.db, org_id).await
    }

    async fn apply_changes(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
    ) -> KejianResult<()> {
        for ch in changes {
            if let Some(model) = tasks::Entity::find_by_id(ch.task_id)
                .filter(tasks::Column::OrganizationId.eq(org_id))
                .one(&self.db)
                .await?
            {
                let mut am: tasks::ActiveModel = model.into();
                am.scheduled_start = Set(ch.new_start.map(|d| d.and_utc()));
                am.scheduled_end = Set(ch.new_end.map(|d| d.and_utc()));
                am.updated_at = Set(Some(Utc::now().naive_utc()));
                let _ = tasks::Entity::update(am).exec(&self.db).await?;
            }
        }
        Ok(())
    }

    async fn append_change_log(
        &mut self,
        org_id: Id,
        changes: &[TaskScheduleChange],
        summary: &str,
    ) -> KejianResult<()> {
        let backend = KejianBackend::new(self.db.clone(), &self.device_id);
        let payload = serde_json::json!({
            "summary": summary,
            "changes_count": changes.len(),
        });
        let _ = backend
            .repos()
            .append_change_log(
                org_id,
                "schedule",
                org_id,
                "upsert",
                0,
                &self.device_id,
                None,
                Some(payload),
            )
            .await?;
        Ok(())
    }
}

async fn run_db_check(backend: &KejianBackend) -> KejianResult<()> {
    let db = backend.db();
    let backend_kind = db.get_database_backend();
    let ver_stmt = Statement::from_string(backend_kind, "SELECT sqlite_version() AS ver");
    let sqlite_ver = db
        .query_one(ver_stmt)
        .await?
        .and_then(|row| row.try_get::<String>("", "ver").ok())
        .unwrap_or_else(|| "unknown".into());

    const TABLES: &[&str] = &[
        "users",
        "organizations",
        "members",
        "clients",
        "projects",
        "tasks",
        "task_dependencies",
        "time_entries",
        "notes",
        "note_revisions",
        "note_entity_refs",
        "change_log",
        "sync_conflicts",
        "ai_providers",
        "ai_pending_actions",
    ];

    let mut counts = serde_json::Map::new();
    for table in TABLES {
        let stmt = Statement::from_string(
            backend_kind,
            format!("SELECT COUNT(*) AS cnt FROM {table}"),
        );
        let cnt = db
            .query_one(stmt)
            .await?
            .and_then(|row| row.try_get::<i64>("", "cnt").ok())
            .unwrap_or(-1);
        counts.insert((*table).to_string(), serde_json::Value::from(cnt));
    }

    let report = serde_json::json!({
        "ok": true,
        "sqlite_version": sqlite_ver,
        "tables": counts,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn resolve_stdio_context(
    backend: &KejianBackend,
    org: Option<Id>,
    user: Option<Id>,
) -> KejianResult<(Id, Id)> {
    let resolved_user = if let Some(uid) = user {
        uid
    } else {
        let existing = users::Entity::find()
            .filter(users::Column::IsPlaceholder.eq(false))
            .one(backend.db())
            .await?;
        if let Some(u) = existing {
            u.id
        } else {
            let (u, o) = backend
                .bootstrap_local_user("本地用户", "local@kejian.local", "local-pass")
                .await?;
            return Ok((org.unwrap_or(o.id), u.id));
        }
    };
    let resolved_org = if let Some(oid) = org {
        oid
    } else {
        let memberships = backend.repos().memberships_of_user(resolved_user).await?;
        if let Some((_, o)) = memberships.into_iter().next() {
            o.id
        } else {
            let u = users::Entity::find_by_id(resolved_user)
                .one(backend.db())
                .await?
                .ok_or_else(|| KejianError::NotFound("未找到 MCP 对应的本地用户".into()))?;
            u.current_team_id
                .ok_or_else(|| KejianError::NotFound("该用户尚未加入任何工作空间".into()))?
        }
    };
    Ok((resolved_org, resolved_user))
}

async fn ensure_remote_org_context(
    db: &DatabaseConnection,
    device_id: &str,
    client: &HttpSyncClient<'_>,
    target_org: Id,
) -> KejianResult<()> {
    if organizations::Entity::find_by_id(target_org)
        .one(db)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let me = client.fetch_me().await?;
    if !me.organizations.iter().any(|m| m.organization.id == target_org) {
        return Err(KejianError::Forbidden(
            "目标组织不在当前访问令牌所属组织列表中".into(),
        ));
    }
    let now = Utc::now().naive_utc();
    let email_lower = me.user.email.to_lowercase();
    let colliding = users::Entity::find()
        .filter(users::Column::Email.eq(&email_lower))
        .filter(users::Column::IsPlaceholder.eq(false))
        .all(db)
        .await?;
    for old in colliding {
        if old.id != me.user.id {
            let mut am: users::ActiveModel = old.into();
            am = am.reset_all();
            let old_id = *am.id.as_ref();
            am.email = Set(format!("local-{}@kejian.local", old_id.simple()));
            am.updated_at = Set(Some(now));
            am.update(db).await?;
        }
    }
    if let Some(existing) = users::Entity::find_by_id(me.user.id).one(db).await? {
        let mut am: users::ActiveModel = existing.into();
        am = am.reset_all();
        am.name = Set(me.user.name.clone());
        am.email = Set(email_lower);
        am.current_team_id = Set(Some(target_org));
        am.email_verified_at = Set(Some(now));
        am.is_placeholder = Set(false);
        am.updated_at = Set(Some(now));
        am.update(db).await?;
    } else {
        users::ActiveModel {
            id: Set(me.user.id),
            name: Set(me.user.name.clone()),
            email: Set(email_lower),
            email_verified_at: Set(Some(now)),
            is_placeholder: Set(false),
            current_team_id: Set(Some(target_org)),
            timezone: Set(me.user.timezone.clone().unwrap_or_else(|| "UTC".into())),
            week_start: Set(me.user.week_start.clone().unwrap_or_else(|| "monday".into())),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db)
        .await?;
    }
    for ms in &me.organizations {
        let org = &ms.organization;
        if let Some(existing_org) = organizations::Entity::find_by_id(org.id).one(db).await? {
            let mut am: organizations::ActiveModel = existing_org.into();
            am = am.reset_all();
            am.name = Set(org.name.clone());
            if let Some(ref cur) = org.currency {
                am.currency = Set(cur.clone());
            }
            am.deleted_at = Set(None);
            am.updated_at = Set(Some(now));
            am.update(db).await?;
        } else {
            organizations::ActiveModel {
                id: Set(org.id),
                user_id: Set(me.user.id),
                name: Set(org.name.clone()),
                personal_team: Set(false),
                currency: Set(org.currency.clone().unwrap_or_else(|| "CNY".into())),
                employees_can_see_billable_rates: Set(true),
                employees_can_manage_tasks: Set(true),
                prevent_overlapping_time_entries: Set(false),
                breaks_enabled: Set(false),
                number_format: Set("1,000.00".into()),
                currency_format: Set("symbol_first".into()),
                date_format: Set("YYYY-MM-DD".into()),
                interval_format: Set("h:mm".into()),
                time_format: Set("24h".into()),
                allow_overlapping_entries: Set(true),
                allow_multiple_running_timers: Set(true),
                default_daily_capacity_minutes: Set(480),
                workday_start: Set("09:00".into()),
                workday_end: Set("18:00".into()),
                workdays_mask: Set(31),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(me.user.id)),
                last_device_id: Set(Some(device_id.to_owned())),
                ..Default::default()
            }
            .insert(db)
            .await?;
        }
        if let Some(existing_m) = members::Entity::find_by_id(ms.id).one(db).await? {
            let mut am: members::ActiveModel = existing_m.into();
            am = am.reset_all();
            am.organization_id = Set(org.id);
            am.user_id = Set(me.user.id);
            am.role = Set(ms.role.clone());
            am.deleted_at = Set(None);
            am.updated_at = Set(Some(now));
            am.update(db).await?;
        } else {
            members::ActiveModel {
                id: Set(ms.id),
                organization_id: Set(org.id),
                user_id: Set(me.user.id),
                role: Set(ms.role.clone().or_else(|| Some("employee".into()))),
                billable_rate: Set(None),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                sync_seq: Set(0),
                sync_version: Set(1),
                deleted_at: Set(None),
                last_modified_by: Set(Some(me.user.id)),
                last_device_id: Set(Some(device_id.to_owned())),
            }
            .insert(db)
            .await?;
        }
    }
    Ok(())
}

async fn run(cli: Cli) -> KejianResult<()> {
    match cli.command {
        Commands::Serve { addr, db } => {
            let db_path = db.unwrap_or_else(kejian_core::config::default_database_path);
            let backend = open_backend(&db_path).await?;
            let bus = Arc::new(SyncEventBus::new());
            let storage = Arc::new(Storage::default());
            let state = ServerState::new(backend.db().clone(), bus, storage, backend.device_id());
            tracing::info!(%addr, db = %db_path.display(), "启动 kejian-server");
            serve(state, addr).await?;
        }
        Commands::McpStdio { db, org, user } => {
            let db_path = db.unwrap_or_else(kejian_core::config::default_database_path);
            let backend = open_backend(&db_path).await?;
            let (org_id, user_id) = resolve_stdio_context(&backend, org, user).await?;
            let registry = kejian_ai::ToolRegistry::with_default_tools()
                .with_device_id(backend.device_id());
            let mut mcp = kejian_ai::McpServer::new(registry);
            if let Ok(Some(row)) = kejian_core::entities::settings::Entity::find()
                .filter(kejian_core::entities::settings::Column::Key.eq("ai.auto_allow_tools"))
                .filter(kejian_core::entities::settings::Column::Scope.eq("synced"))
                .filter(kejian_core::entities::settings::Column::OrganizationId.eq(org_id))
                .filter(kejian_core::entities::settings::Column::DeletedAt.is_null())
                .one(backend.db())
                .await
                && let Ok(allowed) = serde_json::from_value::<Vec<String>>(row.value_json)
            {
                mcp = mcp.with_auto_allow(allowed);
            }
            let ctx = kejian_core::contracts::ToolContext {
                organization_id: org_id,
                user_id,
                db: backend.db().clone(),
            };
            mcp.run_stdio(ctx).await?;
        }
        Commands::Sync {
            db,
            org,
            remote,
            token,
            action,
        } => {
            let backend = open_backend(&db).await?;
            let transport = build_http_transport(bounded_sync_http_client()?);
            let client = HttpSyncClient::new(remote, token, transport.as_ref());
            match action {
                SyncAction::Push { entity } => {
                    let entity_ids = if entity.is_empty() {
                        sync_base_snapshots::Entity::find()
                            .filter(sync_base_snapshots::Column::OrganizationId.eq(org))
                            .all(backend.db())
                            .await?
                            .into_iter()
                            .map(|s| s.entity_id)
                            .collect()
                    } else {
                        entity
                    };
                    if entity_ids.is_empty() {
                        println!("[]");
                    } else {
                        let req = build_push_request(
                            backend.db(),
                            org,
                            backend.device_id(),
                            None,
                            &entity_ids,
                        )
                        .await?;
                        let outcomes = client.push(req).await?;
                        println!("{}", serde_json::to_string_pretty(&outcomes)?);
                    }
                }
                SyncAction::Pull { limit } => {
                    ensure_remote_org_context(backend.db(), backend.device_id(), &client, org)
                        .await?;
                    let mut cursor = sync_state::Entity::find_by_id(org)
                        .one(backend.db())
                        .await?
                        .map(|s| s.last_pulled_seq)
                        .unwrap_or(0);
                    let applier = CoreEntityApplier::client();
                    let empty_conflicts = HashSet::new();
                    let effective_limit = limit.max(1);
                    let mut total_pulled = 0usize;
                    let mut last_has_more = false;
                    for _ in 0..MAX_PULL_PAGES {
                        let resp = client.pull(org, cursor, effective_limit, None).await?;
                        let batch = resp.changes.len();
                        let next_seq = resp.next_seq;
                        last_has_more = resp.has_more;
                        apply_pulled_with_applier(
                            backend.db(),
                            org,
                            &resp,
                            true,
                            backend.device_id(),
                            Some(&applier),
                            &empty_conflicts,
                        )
                        .await?;
                        total_pulled += batch;
                        if next_seq > cursor {
                            cursor = next_seq;
                        }
                        if !last_has_more || batch == 0 {
                            break;
                        }
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "pulled": total_pulled,
                            "next_seq": cursor,
                            "has_more": last_has_more,
                        }))?
                    );
                }
                SyncAction::Conflicts => {
                    let rows = sync_conflicts::Entity::find()
                        .filter(sync_conflicts::Column::OrganizationId.eq(org))
                        .filter(sync_conflicts::Column::Status.eq(ConflictStatus::Open.as_str()))
                        .all(backend.db())
                        .await?;
                    let list: Vec<_> = rows
                        .into_iter()
                        .map(|c| {
                            serde_json::json!({
                                "id": c.id,
                                "entity_type": c.entity_type,
                                "entity_id": c.entity_id,
                                "status": c.status,
                                "conflict_fields": c.conflict_fields(),
                            })
                        })
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&list)?);
                }
            }
        }
        Commands::Import {
            db,
            org,
            user,
            kind,
            path,
            dry_run,
        } => {
            let parsed_kind = ImportKind::parse(&kind).ok_or_else(|| {
                let valid: Vec<_> = ImportKind::all().iter().map(|d| d.key).collect();
                KejianError::BadRequest(format!("未知导入格式 {kind:?}，可选：{}", valid.join(", ")))
            })?;
            let backend = open_backend(&db).await?;
            let opts = ImportOptions {
                organization_id: org,
                actor_user_id: user,
                dry_run,
                storage: Some(Storage::default()),
            };
            let summary = run_import_path(backend.db(), parsed_kind, &path, &opts).await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Commands::Export {
            db,
            org,
            format,
            out,
        } => {
            let backend = open_backend(&db).await?;
            match format {
                ExportFormat::SolidtimeZip => {
                    let bytes = export_solidtime_zip(backend.db(), org).await?;
                    if let Some(p) = out.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    std::fs::write(&out, bytes)?;
                }
                ExportFormat::Csv => {
                    let csv = export_detailed_csv(backend.db(), org).await?;
                    if let Some(p) = out.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    std::fs::write(&out, csv)?;
                }
                ExportFormat::MdDir => {
                    let svc = NotesService::new(backend.db().clone());
                    let all = svc
                        .list_notes(org, Uuid::nil(), true)
                        .await?;
                    let n = export_notes_to_dir(&all, &out)?;
                    println!("{}", serde_json::json!({ "exported_notes": n, "out": out }));
                    return Ok(());
                }
                ExportFormat::Proj => {
                    let req = load_schedule_request(backend.db(), org).await?;
                    let dsl = export_proj(&req);
                    if let Some(p) = out.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    std::fs::write(&out, dsl)?;
                }
            }
            println!(
                "{}",
                serde_json::json!({ "ok": true, "out": out })
            );
        }
        Commands::Sched { db, org, action } => {
            let backend = open_backend(&db).await?;
            let req = load_schedule_request(backend.db(), org).await?;
            let preview = Scheduler::preview(&req)?;
            match action {
                SchedAction::Preview => {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                }
                SchedAction::Apply => {
                    let mut store = SeaOrmScheduleStore {
                        db: backend.db().clone(),
                        device_id: backend.device_id().to_string(),
                    };
                    let applied = Scheduler::apply(&mut store, org, &preview).await?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "applied": applied,
                            "unscheduled": preview.unscheduled.len(),
                            "diagnostics": preview.diagnostics.len(),
                        }))?
                    );
                }
            }
        }
        Commands::DbCheck { db } => {
            let backend = open_backend(&db).await?;
            run_db_check(&backend).await?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    // 日志强制输出 stderr，防止污染 mcp-stdio 的 JSON-RPC stdout。
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    if let Err(err) = run(cli).await {
        eprintln!("kejian-cli error: {err}");
        std::process::exit(1);
    }
}
