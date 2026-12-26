//! D13 笔记指令同步的异步 DB 收集器。
//!
//! `sjgl_notes::directives::EntitySink` 是同步 trait；为避免在 tokio 运行时内
//! 调用 `block_on`，本模块先同步收集新建/更新/解绑意图并分配确定性 UUID，
//! 随后在同一异步路径里经 `SjglBackend` / SeaORM 落库。

use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set, TransactionTrait};
use sjgl_core::backend::SjglBackend;
use sjgl_core::contracts::{AnchorId, DirectiveKind, Id, NoteDirective, SyncOp};
use sjgl_core::entities::{note_entity_refs, notes, tasks, time_entries};
use sjgl_core::short_syntax::ParseContext;
use sjgl_core::{SjglResult, TaskStatus};
use sjgl_notes::{CoreSyntaxAdapter, EntitySink, NotesService, SyncOutcome};
use sjgl_sync::SyncEventBus;
use sjgl_sync::change_log::{NewChange, insert_change_row};
use sjgl_sync::entities::upsert_snapshot;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum PendingNoteOp {
    CreateTask {
        id: Id,
        anchor: AnchorId,
        directive: NoteDirective,
    },
    UpdateTask {
        entity_id: Id,
        directive: NoteDirective,
    },
    CreateTimeEntry {
        id: Id,
        anchor: AnchorId,
        directive: NoteDirective,
    },
    UpdateTimeEntry {
        entity_id: Id,
        directive: NoteDirective,
    },
}

#[derive(Default)]
pub struct CollectingEntitySink {
    pub ops: Vec<PendingNoteOp>,
    pub unbound: Vec<(AnchorId, Id)>,
}

impl EntitySink for CollectingEntitySink {
    fn create_task(&mut self, anchor: &AnchorId, directive: &NoteDirective) -> SjglResult<Id> {
        let id = Uuid::new_v4();
        self.ops.push(PendingNoteOp::CreateTask {
            id,
            anchor: anchor.clone(),
            directive: directive.clone(),
        });
        Ok(id)
    }

    fn update_task(
        &mut self,
        _anchor: &AnchorId,
        entity_id: Id,
        directive: &NoteDirective,
    ) -> SjglResult<()> {
        self.ops.push(PendingNoteOp::UpdateTask {
            entity_id,
            directive: directive.clone(),
        });
        Ok(())
    }

    fn create_time_entry(
        &mut self,
        anchor: &AnchorId,
        directive: &NoteDirective,
    ) -> SjglResult<Id> {
        let id = Uuid::new_v4();
        self.ops.push(PendingNoteOp::CreateTimeEntry {
            id,
            anchor: anchor.clone(),
            directive: directive.clone(),
        });
        Ok(id)
    }

    fn update_time_entry(
        &mut self,
        _anchor: &AnchorId,
        entity_id: Id,
        directive: &NoteDirective,
    ) -> SjglResult<()> {
        self.ops.push(PendingNoteOp::UpdateTimeEntry {
            entity_id,
            directive: directive.clone(),
        });
        Ok(())
    }

    fn line_removed(&mut self, anchor: &AnchorId, entity_id: Id) -> SjglResult<()> {
        // D13 红线：删行仅软删解绑 ref，绝不物理删除历史任务/工时
        self.unbound.push((anchor.clone(), entity_id));
        Ok(())
    }

    fn write_note_body(&mut self, _body: &str) -> SjglResult<()> {
        Ok(())
    }
}

/// 保存笔记正文并执行 D13 指令提取/实体同步（异步无阻塞）。
#[allow(clippy::too_many_arguments)]
pub async fn save_note_with_d13(
    db: &DatabaseConnection,
    device_id: &str,
    org_id: Id,
    note_id: Id,
    new_body: &str,
    summary: &str,
    actor_user_id: Id,
    member_id: Id,
    timezone: &str,
) -> SjglResult<(notes::Model, SyncOutcome)> {
    let tz_val: chrono_tz::Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    let now_utc = Utc::now();
    let offset = {
        use chrono::Offset;
        use chrono::TimeZone;
        tz_val.offset_from_utc_datetime(&now_utc.naive_utc()).fix()
    };
    let today = now_utc.with_timezone(&tz_val).date_naive();
    let parse_ctx = ParseContext::new(today, now_utc, offset);
    let adapter = CoreSyntaxAdapter::new(&parse_ctx);
    let syntax = adapter.syntax();

    let svc = NotesService::new(db.clone());
    let mut sink = CollectingEntitySink::default();
    let (updated_note, outcome) = svc
        .save_body(
            org_id,
            note_id,
            new_body,
            summary,
            actor_user_id,
            Some(device_id),
            &syntax,
            &mut sink,
        )
        .await?;

    let backend = SjglBackend::new(db.clone(), device_id);
    let repos = backend.repos();
    let now_naive = now_utc.naive_utc();

    for op in sink.ops {
        match op {
            PendingNoteOp::CreateTask { id, directive, .. } => {
                let done = matches!(directive.kind, DirectiveKind::Task { done: true });
                let status = if done {
                    TaskStatus::Done
                } else {
                    TaskStatus::Todo
                };
                // 继承笔记关联项目；若指令写了 +项目 且匹配组织内项目名则优先使用
                let project_id = match directive.text.project.as_deref() {
                    Some(pname) => {
                        let (projs, _) = repos.project_list_page(org_id, "all", None, 200, 0).await?;
                        projs
                            .into_iter()
                            .find(|p| p.name.eq_ignore_ascii_case(pname))
                            .map(|p| p.id)
                            .or(updated_note.project_id)
                    }
                    None => updated_note.project_id,
                };
                let est = directive.text.estimate_minutes;
                let mut am = tasks::ActiveModel {
                    id: Set(id),
                    name: Set(directive.text.title.clone()),
                    project_id: Set(project_id),
                    organization_id: Set(org_id),
                    estimated_time: Set(est.map(|m| i64::from(m) * 60)),
                    estimate_minutes: Set(est),
                    remaining_minutes: Set(est),
                    status: Set(status.as_str().to_string()),
                    created_at: Set(Some(now_naive)),
                    updated_at: Set(Some(now_naive)),
                    last_modified_by: Set(Some(actor_user_id)),
                    last_device_id: Set(Some(device_id.to_string())),
                    ..Default::default()
                };
                am.set_status(status);
                let _ = repos.task_insert(am).await;
            }
            PendingNoteOp::UpdateTask {
                entity_id,
                directive,
            } => {
                if let Some(existing) = repos.task_find_in_org(entity_id, org_id).await? {
                    let done = matches!(directive.kind, DirectiveKind::Task { done: true });
                    let status = if done {
                        TaskStatus::Done
                    } else if existing.status_enum() == TaskStatus::Done {
                        TaskStatus::Todo
                    } else {
                        existing.status_enum()
                    };
                    let mut am: tasks::ActiveModel = existing.into();
                    am = am.reset_all();
                    if !directive.text.title.is_empty() {
                        am.name = Set(directive.text.title.clone());
                    }
                    am.set_status(status);
                    if let Some(est) = directive.text.estimate_minutes {
                        am.estimate_minutes = Set(Some(est));
                        am.estimated_time = Set(Some(i64::from(est) * 60));
                    }
                    am.updated_at = Set(Some(now_naive));
                    use sea_orm::ActiveModelTrait;
                    let _ = am.update(db).await;
                }
            }
            PendingNoteOp::CreateTimeEntry { id, directive, .. } => {
                let Some(range) = directive.text.time else {
                    continue;
                };
                let project_id = match directive.text.project.as_deref() {
                    Some(pname) => {
                        let (projs, _) = repos.project_list_page(org_id, "all", None, 200, 0).await?;
                        projs
                            .into_iter()
                            .find(|p| p.name.eq_ignore_ascii_case(pname))
                            .map(|p| p.id)
                            .or(updated_note.project_id)
                    }
                    None => updated_note.project_id,
                };
                let mut am = time_entries::ActiveModel {
                    id: Set(id),
                    description: Set(directive.text.title.clone()),
                    start: Set(range.start.naive_utc()),
                    end_: Set(Some(range.end.naive_utc())),
                    billable: Set(true),
                    type_: Set("work".into()),
                    tags: Set(serde_json::json!([])),
                    user_id: Set(actor_user_id),
                    member_id: Set(member_id),
                    is_imported: Set(false),
                    organization_id: Set(org_id),
                    project_id: Set(project_id),
                    task_id: Set(updated_note.task_id),
                    created_at: Set(Some(now_naive)),
                    updated_at: Set(Some(now_naive)),
                    last_modified_by: Set(Some(actor_user_id)),
                    last_device_id: Set(Some(device_id.to_string())),
                    ..Default::default()
                };
                am.apply_saving_rules();
                let _ = repos.insert_time_entry(am).await;
            }
            PendingNoteOp::UpdateTimeEntry {
                entity_id,
                directive,
            } => {
                if let Some(existing) = repos.time_entry_find_in_org(entity_id, org_id).await? {
                    let mut am: time_entries::ActiveModel = existing.into();
                    am = am.reset_all();
                    if !directive.text.title.is_empty() {
                        am.description = Set(directive.text.title.clone());
                    }
                    if let Some(range) = directive.text.time {
                        am.start = Set(range.start.naive_utc());
                        am.end_ = Set(Some(range.end.naive_utc()));
                    }
                    am.updated_at = Set(Some(now_naive));
                    let _ = repos.time_entry_update(am).await;
                }
            }
        }
    }

    Ok((updated_note, outcome))
}

/// 当任务状态或工时在任务板/时间轴修改后，回写关联笔记正文行（D13 双向联动），
/// 并写入 `change_log` + `sync_base_snapshots` 广播 SSE 以防止同步丢更新。
pub async fn sync_entity_back_to_notes(
    db: &DatabaseConnection,
    org_id: Id,
    entity_type: &str,
    entity_id: Id,
    change: sjgl_core::EntityLineChange,
) -> SjglResult<usize> {
    sync_entity_back_to_notes_with_sync(db, None, "server", None, org_id, entity_type, entity_id, change).await
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_entity_back_to_notes_with_sync(
    db: &DatabaseConnection,
    bus: Option<&SyncEventBus>,
    device_id: &str,
    actor_user_id: Option<Id>,
    org_id: Id,
    entity_type: &str,
    entity_id: Id,
    change: sjgl_core::EntityLineChange,
) -> SjglResult<usize> {
    let refs = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org_id))
        .filter(note_entity_refs::Column::EntityType.eq(entity_type))
        .filter(note_entity_refs::Column::EntityId.eq(entity_id))
        .filter(note_entity_refs::Column::DeletedAt.is_null())
        .all(db)
        .await?;
    let mut updated_count = 0usize;
    for r in refs {
        let txn = db.begin().await?;
        let Some(note) = notes::Entity::find_by_id(r.note_id)
            .filter(notes::Column::OrganizationId.eq(org_id))
            .filter(notes::Column::DeletedAt.is_null())
            .one(&txn)
            .await?
        else {
            let _ = txn.rollback().await;
            continue;
        };
        let update = sjgl_core::EntityLineUpdate {
            anchor: AnchorId(r.anchor_id),
            entity_type: entity_type.to_string(),
            entity_id,
            change: change.clone(),
        };
        let next_body = sjgl_notes::update_note_line_from_entity(&note.body, &update);
        if next_body != note.body {
            let new_ver = note.sync_version + 1;
            let payload = serde_json::json!({
                "title": note.title,
                "body": next_body,
                "visibility": note.visibility,
                "author_id": note.author_id,
                "format": note.format,
                "project_id": note.project_id,
                "task_id": note.task_id,
                "time_entry_id": note.time_entry_id,
                "parent_note_id": note.parent_note_id,
                "auto_extract_tasks": note.auto_extract_tasks,
                "tags": note.tags_list(),
            });
            let mut am: notes::ActiveModel = note.clone().into();
            am = am.reset_all();
            am.body = Set(next_body.clone());
            am.body_plain = Set(sjgl_notes::engine::plain_text(&next_body, &note.title));
            am.updated_at = Set(Some(Utc::now().naive_utc()));
            am.sync_version = Set(new_ver);
            am.last_modified_by = Set(actor_user_id);
            am.last_device_id = Set(Some(device_id.to_string()));
            let saved = am.update(&txn).await?;
            let rec = insert_change_row(
                &txn,
                NewChange {
                    organization_id: org_id,
                    entity_type: "note",
                    entity_id: saved.id,
                    op: SyncOp::Upsert,
                    version: new_ver,
                    device_id,
                    actor_user_id,
                    payload: &payload,
                },
            )
            .await?;
            let mut seq_am: notes::ActiveModel = saved.into();
            seq_am = seq_am.reset_all();
            seq_am.sync_seq = Set(rec.seq);
            seq_am.update(&txn).await?;
            upsert_snapshot(&txn, org_id, "note", note.id, &payload, new_ver).await?;
            txn.commit().await?;
            if let Some(b) = bus {
                b.publish(sjgl_core::SyncEvent {
                    organization_id: org_id,
                    seq: rec.seq,
                    entity_type: "note".to_string(),
                    entity_id: note.id,
                    op: SyncOp::Upsert,
                });
            }
            updated_count += 1;
        } else {
            let _ = txn.rollback().await;
        }
    }
    Ok(updated_count)
}
