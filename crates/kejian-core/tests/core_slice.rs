//! solidtime 核心测试迁入（服务层适配版）：标签 / 客户 / 项目 / 任务 /
//! 工时 CRUD 与守卫。原 HTTP 集成测试（tags_clients_slice /
//! projects_tasks_slice / time_entry_crud_aggregate 的守卫部分）改经
//! `Repositories`/`KejianBackend` 直调。

mod common;

use common::{add_member, seed, test_db, ts};
use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, EntityTrait, Set};
use kejian_core::entities::{projects, tags, tasks, time_entries};
use kejian_core::enums::TaskStatus;
use kejian_core::error::KejianError;
use kejian_core::repository::Repositories;
use kejian_core::backend::KejianBackend;
use kejian_core::KejianResult;

fn repos(db: &DatabaseConnection) -> Repositories<'_> {
    Repositories { db }
}

#[tokio::test]
async fn tags_crud_roundtrip() {
    let db = test_db().await;
    let s = seed(&db, "tags@example.test").await;
    let r = repos(&db);

    let tag = r.tag_insert("billable", s.org_id).await.unwrap();
    assert_eq!(tag.name, "billable");

    // 同名 → 唯一性冲突（服务层判重）。
    assert!(r.tag_name_exists("billable", s.org_id, None).await.unwrap());
    assert!(!r.tag_name_exists("invoiceable", s.org_id, None)
        .await
        .unwrap());

    r.tag_update_name(tag.id, "invoiceable").await.unwrap();
    let (list, total) = r.tag_list_page(s.org_id, 500, 0).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(list[0].name, "invoiceable");

    // in-use 守卫：被工时引用后不可删。
    let backend = KejianBackend::new(db.clone(), "dev-test");
    backend
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "with tag",
            false,
            vec![tag.id],
            ts("2026-12-20T09:00:00Z"),
            Some(ts("2026-12-20T10:00:00Z")),
        )
        .await
        .unwrap();
    assert!(r.tag_in_use(tag.id, s.org_id).await.unwrap());

    // 未引用的 tag 可删。
    let other = r.tag_insert("loose", s.org_id).await.unwrap();
    r.tag_delete(other.id).await.unwrap();
    assert!(tags::Entity::find_by_id(other.id).one(&db).await.unwrap().is_none());
}

#[tokio::test]
async fn clients_archive_and_in_use_guard() {
    let db = test_db().await;
    let s = seed(&db, "clients@example.test").await;
    let r = repos(&db);

    let client = r.client_insert("Acme", s.org_id).await.unwrap();
    assert!(!client.is_archived());

    // 归档。
    r.client_update(client.id, "Acme", Some(true)).await.unwrap();
    let updated = r.client_find_in_org(client.id, s.org_id).await.unwrap().unwrap();
    assert!(updated.is_archived());

    // 默认列表隐藏已归档。
    let (active, total) = r.client_list_page(s.org_id, "false", None, 500, 0).await.unwrap();
    assert_eq!((active.len(), total), (0, 0));
    let (_, total_all) = r.client_list_page(s.org_id, "all", None, 500, 0).await.unwrap();
    assert_eq!(total_all, 1);

    // in-use 守卫：挂上项目后删除路径拒绝。
    let project = projects::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        name: Set("P1".into()),
        color: Set("#123456".into()),
        client_id: Set(Some(client.id)),
        organization_id: Set(s.org_id),
        is_billable: Set(false),
        created_at: Set(Some(chrono::Utc::now().naive_utc())),
        updated_at: Set(Some(chrono::Utc::now().naive_utc())),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    assert!(r.client_in_use(client.id).await.unwrap());
    //（solidtime HTTP 层在这里返回 entity_still_in_use；服务层以 in_use
    //  布尔交给上层决定，删除由守卫通过后执行。）
    let _ = project;
}

#[tokio::test]
async fn projects_tasks_crud_guards_and_inbox() {
    let db = test_db().await;
    let s = seed(&db, "pt@example.test").await;
    let r = repos(&db);

    // 项目：同名同 client 冲突，不同 client 不冲突。
    let p1 = projects::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        name: Set("Website".into()),
        color: Set("#111111".into()),
        organization_id: Set(s.org_id),
        is_billable: Set(false),
        created_at: Set(Some(chrono::Utc::now().naive_utc())),
        updated_at: Set(Some(chrono::Utc::now().naive_utc())),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    assert!(r
        .project_name_exists("Website", s.org_id, None, None)
        .await
        .unwrap());
    let client = r.client_insert("Beta", s.org_id).await.unwrap();
    assert!(!r
        .project_name_exists("Website", s.org_id, Some(client.id), None)
        .await
        .unwrap());

    // 任务：项目内唯一。
    let backend = KejianBackend::new(db.clone(), "dev-test");
    let t1 = backend
        .create_task(s.org_id, "Design", Some(p1.id), None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let dup = backend
        .create_task(s.org_id, "Design", Some(p1.id), None, None, TaskStatus::Todo, 0, None, None)
        .await;
    assert!(matches!(dup, Err(KejianError::BadRequest(_))));

    // 收件箱：project_id IS NULL；同名不与项目内任务冲突。
    let inbox_task = backend
        .create_task(s.org_id, "Design", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    assert!(inbox_task.is_inbox());
    let (inbox_rows, inbox_total) = r
        .task_list_page(s.org_id, None, true, "all", None, None, 500, 0)
        .await
        .unwrap();
    assert_eq!(inbox_total, 1);
    assert_eq!(inbox_rows[0].id, inbox_task.id);

    // 状态流转：todo → done（done_at 联动）→ dropped（done_at 清空）。
    let done = backend
        .set_task_status(s.org_id, t1.id, TaskStatus::Done)
        .await
        .unwrap();
    assert_eq!(done.status, "done");
    assert!(done.done_at.is_some());
    let dropped = backend
        .set_task_status(s.org_id, t1.id, TaskStatus::Dropped)
        .await
        .unwrap();
    assert_eq!(dropped.status, "dropped");
    assert!(dropped.done_at.is_none());

    // done 过滤（status 语义）。
    let (_, done_total) = r
        .task_list_page(s.org_id, None, false, "true", None, None, 500, 0)
        .await
        .unwrap();
    assert_eq!(done_total, 0, "dropped 不算 done");
    let (_, doing_total) = r
        .task_list_page(s.org_id, None, false, "all", Some("doing"), None, 500, 0)
        .await
        .unwrap();
    assert_eq!(doing_total, 0);
}

#[tokio::test]
async fn time_entry_flow_with_guards() {
    let db = test_db().await;
    let s = seed(&db, "te@example.test").await;
    let backend = KejianBackend::new(db.clone(), "dev-test");

    // 完成条目。
    let entry = backend
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "original",
            true,
            vec![],
            ts("2026-12-20T10:00:00Z"),
            Some(ts("2026-12-20T11:00:00Z")),
        )
        .await
        .unwrap();

    // restart 守卫：完成条目清空 end → 拒绝。
    let err = backend
        .update_time_entry(
            s.org_id,
            entry.id,
            None,
            None,
            None,
            None,
            Some(None),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, KejianError::PolicyDenied(m) if m.contains("time_entry_can_not_be_restarted")),
        "{err:?}"
    );

    // 端点前的区间校验：end <= start。
    let err2 = backend
        .create_time_entry(
            s.org_id,
            s.user_id,
            s.member_id,
            None,
            None,
            "bad",
            false,
            vec![],
            ts("2026-12-20T12:00:00Z"),
            Some(ts("2026-12-20T11:00:00Z")),
        )
        .await
        .unwrap_err();
    assert!(matches!(err2, KejianError::BadRequest(_)));

    // 描述更新 + spent_time 重算。
    let updated = backend
        .update_time_entry(
            s.org_id,
            entry.id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("renamed".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(updated.description, "renamed");

    // 墓碑软删：列表不再可见，行仍在。
    backend.delete_time_entry(s.org_id, entry.id).await.unwrap();
    let r = repos(&db);
    assert!(r
        .time_entry_find_in_org(entry.id, s.org_id)
        .await
        .unwrap()
        .is_none());
    let row = time_entries::Entity::find_by_id(entry.id)
        .one(&db)
        .await
        .unwrap()
        .expect("行保留（墓碑）");
    assert!(row.deleted_at.is_some());

    // 未知成员 / 未知项目校验。
    let err3 = backend
        .create_time_entry(
            s.org_id,
            s.user_id,
            uuid::Uuid::new_v4(),
            None,
            None,
            "x",
            false,
            vec![],
            ts("2026-12-20T13:00:00Z"),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err3, KejianError::BadRequest(_)));
}

#[tokio::test]
async fn employee_visibility_and_permissions() {
    let db = test_db().await;
    let s = seed(&db, "perm@example.test").await;
    let r = repos(&db);

    let (emp_user, _emp_member) = add_member(&db, s.org_id, "emp@example.test", "employee").await;

    // 私有项目对 employee 不可见。
    let private_project = projects::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        name: Set("Secret".into()),
        color: Set("#222222".into()),
        organization_id: Set(s.org_id),
        is_billable: Set(false),
        is_public: Set(false),
        created_at: Set(Some(chrono::Utc::now().naive_utc())),
        updated_at: Set(Some(chrono::Utc::now().naive_utc())),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    assert!(!r
        .project_exists(private_project.id, s.org_id, Some(emp_user))
        .await
        .unwrap());
    assert!(r
        .project_exists(private_project.id, s.org_id, None)
        .await
        .unwrap());

    // RBAC：employee 不能删成员，owner 可以断言通过。
    let deny = kejian_core::auth::require(&db, emp_user, s.org_id, "members:delete")
        .await
        .unwrap_err();
    assert!(matches!(deny, KejianError::Forbidden(_)));
    let allow: KejianResult<()> =
        kejian_core::auth::require(&db, s.user_id, s.org_id, "members:delete").await;
    assert!(allow.is_ok());

    // 任务可见性：收件箱任务对成员可见（solidtime No-project 桶语义）。
    let backend = KejianBackend::new(db.clone(), "dev-test");
    backend
        .create_task(s.org_id, "Inbox item", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let (rows, total) = r
        .task_list_page(s.org_id, None, true, "all", None, Some(emp_user), 500, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert!(rows[0].is_inbox());

    // tasks 计数：inbox 1（clients 烟囱断言属于造过 client 的用例，此处未造）。
    assert_eq!(tasks::Entity::find().count(&db).await.unwrap(), 1);
}

#[tokio::test]
async fn backend_time_entry_writes_are_atomic_with_no_zero_version_change_log() {
    use sea_orm::Set;
    use kejian_core::entities::{change_log, projects};

    let db = test_db().await;
    let s = seed(&db, "atomic@example.com").await;
    let backend = KejianBackend::new(db.clone(), "dev-atomic");
    let now = chrono::Utc::now().naive_utc();
    let project_id = uuid::Uuid::new_v4();
    projects::ActiveModel {
        id: Set(project_id),
        name: Set("Atomic Proj".into()),
        color: Set("#3B82F6".into()),
        is_public: Set(true),
        is_billable: Set(false),
        spent_time: Set(0),
        organization_id: Set(s.org_id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let t0 = chrono::Utc::now() - chrono::Duration::hours(3);

    // 1. create_time_entry_with_color (3600s)
    let e1 = backend
        .create_time_entry_with_color(
            s.org_id,
            s.user_id,
            s.member_id,
            Some(project_id),
            None,
            "Atomic create",
            false,
            vec![],
            t0,
            Some(t0 + chrono::Duration::hours(1)),
            Some("#3B82F6"),
        )
        .await
        .unwrap();
    let p1 = projects::Entity::find_by_id(project_id).one(&db).await.unwrap().unwrap();
    assert_eq!(p1.spent_time, 3600);
    assert_eq!(e1.sync_seq, 0);
    assert_eq!(e1.sync_version, 1);

    // 2. update_time_entry_with_color (7200s)
    let e2 = backend
        .update_time_entry_with_color(
            s.org_id,
            e1.id,
            None,
            None,
            None,
            None,
            Some(Some(t0 + chrono::Duration::hours(2))),
            None,
            None,
            None,
            None,
            Some(Some("#10B981")),
        )
        .await
        .unwrap();
    let p2 = projects::Entity::find_by_id(project_id).one(&db).await.unwrap().unwrap();
    assert_eq!(p2.spent_time, 7200);
    assert_eq!(e2.sync_version, 2);

    // 3. set_time_entry_color bumps sync_version
    let e3 = backend
        .set_time_entry_color(s.org_id, e1.id, Some("#F59E0B"))
        .await
        .unwrap();
    assert_eq!(e3.sync_version, 3);
    assert_eq!(e3.sync_seq, 0);

    // 4. clear_all_time_entry_colors clears atomically and bumps sync_version
    let cleared = backend
        .clear_all_time_entry_colors(s.org_id, Some(s.member_id))
        .await
        .unwrap();
    assert_eq!(cleared, 1);
    let e4 = kejian_core::entities::time_entries::Entity::find_by_id(e1.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(e4.color, None);
    assert_eq!(e4.sync_version, 4);

    // 5. delete_time_entry recalculates spent_time back to 0
    backend.delete_time_entry(s.org_id, e1.id).await.unwrap();
    let p5 = projects::Entity::find_by_id(project_id).one(&db).await.unwrap().unwrap();
    assert_eq!(p5.spent_time, 0);

    // 6. Zero placeholder (version=0 or NULL payload) rows in change_log
    let bad_logs = change_log::Entity::find()
        .filter(change_log::Column::OrganizationId.eq(s.org_id))
        .all(&db)
        .await
        .unwrap();
    assert!(
        bad_logs
            .iter()
            .all(|l| l.version > 0 && !l.payload_json.is_null()),
        "backend must not emit version=0/null change_log placeholders: {bad_logs:?}"
    );
}

#[tokio::test]
async fn upsert_setting_is_idempotent_and_revives_soft_deleted_row() {
    use sea_orm::Set;
    use kejian_core::entities::settings;

    let db = test_db().await;
    let s = seed(&db, "upsert-setting@example.com").await;
    let r = repos(&db);

    let v1 = r
        .upsert_setting(
            s.org_id,
            "synced",
            "timeline.color_prefs",
            serde_json::json!({ "priority": "TagFirst" }),
            Some(s.user_id),
            Some("dev-1"),
        )
        .await
        .unwrap();
    assert_eq!(v1.sync_version, 1);
    assert_eq!(v1.id, kejian_core::timeline_colors::synced_setting_id(s.org_id, "timeline.color_prefs"));

    // 软删后再次 upsert 应原地复活而不是撞唯一索引
    let mut del_am: settings::ActiveModel = v1.clone().into();
    del_am.deleted_at = Set(Some(chrono::Utc::now().naive_utc()));
    del_am.update(&db).await.unwrap();

    let v2 = r
        .upsert_setting(
            s.org_id,
            "synced",
            "timeline.color_prefs",
            serde_json::json!({ "priority": "ProjectFirst" }),
            Some(s.user_id),
            Some("dev-2"),
        )
        .await
        .unwrap();
    assert_eq!(v2.id, v1.id);
    assert!(v2.deleted_at.is_none());
    assert_eq!(v2.sync_version, 2);
    assert_eq!(v2.sync_seq, 0);
    assert_eq!(v2.value_json["priority"], "ProjectFirst");
}
