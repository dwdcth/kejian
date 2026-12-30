//! D13：`note_entity_refs` 的 `anchor_id` 组织内唯一性（DB 唯一索引 +
//! 锚点语义），删行软删解绑不动历史任务/工时。

mod common;

use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, EntityTrait, Set};
use kejian_core::entities::{note_entity_refs, notes, tasks};
use kejian_core::enums::TaskStatus;
use common::{seed, test_db};

async fn mk_note(db: &DatabaseConnection, org_id: uuid::Uuid, user_id: uuid::Uuid, title: &str) -> uuid::Uuid {
    let now = chrono::Utc::now().naive_utc();
    notes::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        organization_id: Set(org_id),
        author_id: Set(user_id),
        title: Set(title.into()),
        body: Set("- [ ] 任务行 ^t_abcd0001".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

async fn mk_ref(
    db: &DatabaseConnection,
    org_id: uuid::Uuid,
    note_id: uuid::Uuid,
    anchor: &str,
    entity_id: uuid::Uuid,
) -> Result<note_entity_refs::Model, sea_orm::DbErr> {
    let now = chrono::Utc::now().naive_utc();
    note_entity_refs::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        organization_id: Set(org_id),
        note_id: Set(note_id),
        anchor_id: Set(anchor.into()),
        entity_type: Set(if anchor.starts_with("^t_") { "task" } else { "time_entry" }.into()),
        entity_id: Set(entity_id),
        line_hash: Set(Some("deadbeef".into())),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await
}

#[tokio::test]
async fn anchor_is_unique_within_org_but_reusable_across_orgs() {
    let db = test_db().await;
    let s1 = seed(&db, "refs1@example.test").await;
    let s2 = seed(&db, "refs2@example.test").await;

    let note1 = mk_note(&db, s1.org_id, s1.user_id, "N1").await;
    let note1b = mk_note(&db, s1.org_id, s1.user_id, "N1b").await;
    let note2 = mk_note(&db, s2.org_id, s2.user_id, "N2").await;

    // 首次插入成功。
    let task_id = uuid::Uuid::new_v4();
    mk_ref(&db, s1.org_id, note1, "^t_abcd0001", task_id)
        .await
        .unwrap();

    // 同 org 同 anchor（即使不同笔记/不同实体）→ 唯一索引拒绝。
    let dup = mk_ref(&db, s1.org_id, note1b, "^t_abcd0001", uuid::Uuid::new_v4()).await;
    assert!(dup.is_err(), "org 内 anchor 必须唯一");
    // 同 anchor 不同形式（^e_ 前缀）合法。
    mk_ref(&db, s1.org_id, note1, "^e_abcd0001", uuid::Uuid::new_v4())
        .await
        .unwrap();

    // 另一个 org 用同一 anchor → 合法（唯一性仅 org 内）。
    mk_ref(&db, s2.org_id, note2, "^t_abcd0001", uuid::Uuid::new_v4())
        .await
        .unwrap();
}

#[tokio::test]
async fn anchor_helpers_and_soft_unbind_keeps_entity() {
    let db = test_db().await;
    let s = seed(&db, "refs3@example.test").await;

    let backend = kejian_core::backend::KejianBackend::new(db.clone(), "dev-test");
    let task = backend
        .create_task(s.org_id, "来自笔记", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let note = mk_note(&db, s.org_id, s.user_id, "N3").await;

    let r = mk_ref(&db, s.org_id, note, "^t_dead0001", task.id)
        .await
        .unwrap();
    let anchor = r.anchor();
    assert!(anchor.is_task());
    assert!(!anchor.is_time_entry());

    // 删行 = 软删解绑：ref 打墓碑，任务不动。
    use sea_orm::ActiveModelTrait;
    let mut active: note_entity_refs::ActiveModel = r.into();
    active = active.reset_all();
    active.deleted_at = Set(Some(chrono::Utc::now().naive_utc()));
    active.updated_at = Set(Some(chrono::Utc::now().naive_utc()));
    active.update(&db).await.unwrap();

    let task_row = tasks::Entity::find_by_id(task.id)
        .one(&db)
        .await
        .unwrap()
        .expect("历史任务不物理删");
    assert!(task_row.deleted_at.is_none());
    assert_eq!(task_row.name, "来自笔记");

    // 墓碑后同 anchor 可重新绑定（唯一索引不拦墓碑行 → 服务层过滤
    // deleted_at IS NULL 后按 (org, anchor) 复用行；这里验证插入新行
    // 会被索引拒绝——因此 D13 引擎必须复活墓碑行而不是新插）。
    let revive = mk_ref(&db, s.org_id, note, "^t_dead0001", task.id).await;
    assert!(
        revive.is_err(),
        "墓碑行仍占唯一键：D13 引擎复活墓碑行而非新插"
    );

    // 任务实体计数不受解绑影响。
    assert_eq!(tasks::Entity::find().count(&db).await.unwrap(), 1);
}
