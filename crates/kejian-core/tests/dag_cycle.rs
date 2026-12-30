//! 依赖 DAG 环检测（DB 驱动）：写入前拒绝成环、自环、重复边；拓扑序。

mod common;

use common::{seed, test_db};
use kejian_core::dag::{NodeRef, topological_order};
use kejian_core::entities::projects;
use kejian_core::enums::{DepType, TaskStatus};
use kejian_core::error::KejianError;
use sea_orm::entity::prelude::*;
use sea_orm::Set;
use kejian_core::backend::KejianBackend;

async fn mk_project(db: &sea_orm::DatabaseConnection, org_id: uuid::Uuid, name: &str) -> uuid::Uuid {
    let now = chrono::Utc::now().naive_utc();
    projects::ActiveModel {
        id: Set(uuid::Uuid::new_v4()),
        name: Set(name.into()),
        color: Set("#333333".into()),
        organization_id: Set(org_id),
        is_billable: Set(false),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn cycle_write_is_rejected_with_path() {
    let db = test_db().await;
    let s = seed(&db, "dag@example.test").await;
    let b = KejianBackend::new(db.clone(), "dev-test");

    let a = b
        .create_task(s.org_id, "A", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let c = b
        .create_task(s.org_id, "C", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let p = mk_project(&db, s.org_id, "P").await;

    // A → C → P 合法链。
    b.add_dependency(
        s.org_id,
        NodeRef::task(a.id),
        NodeRef::task(c.id),
        DepType::Fs,
        0,
    )
    .await
    .unwrap();
    b.add_dependency(
        s.org_id,
        NodeRef::task(c.id),
        NodeRef::project(p),
        DepType::Ss,
        30,
    )
    .await
    .unwrap();
    assert_eq!(b.list_dependencies(s.org_id).await.unwrap().len(), 2);

    // P → A 闭环：DependencyCycle（含路径描述）。
    let err = b
        .add_dependency(s.org_id, NodeRef::project(p), NodeRef::task(a.id), DepType::Fs, 0)
        .await
        .unwrap_err();
    match &err {
        KejianError::DependencyCycle(desc) => {
            assert!(desc.contains(" -> "), "{desc}");
            assert!(desc.contains("task(") && desc.contains("project("), "{desc}");
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert_eq!(err.http_status(), 400);
    assert_eq!(
        b.list_dependencies(s.org_id).await.unwrap().len(),
        2,
        "成环边未落库"
    );

    // 删一条边后 P → A 变合法。
    let deps = b.list_dependencies(s.org_id).await.unwrap();
    let c_to_p = deps
        .iter()
        .find(|d| d.predecessor_node() == NodeRef::task(c.id))
        .unwrap();
    b.remove_dependency(s.org_id, c_to_p.id).await.unwrap();
    b.add_dependency(s.org_id, NodeRef::project(p), NodeRef::task(a.id), DepType::Fs, 0)
        .await
        .unwrap();
    assert_eq!(b.list_dependencies(s.org_id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn self_loop_and_duplicate_edge_rejected() {
    let db = test_db().await;
    let s = seed(&db, "dag2@example.test").await;
    let b = KejianBackend::new(db.clone(), "dev-test");

    let t1 = b
        .create_task(s.org_id, "T1", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let t2 = b
        .create_task(s.org_id, "T2", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();

    // 自环 → DependencyCycle。
    let self_loop = b
        .add_dependency(
            s.org_id,
            NodeRef::task(t1.id),
            NodeRef::task(t1.id),
            DepType::Fs,
            0,
        )
        .await
        .unwrap_err();
    assert!(matches!(self_loop, KejianError::DependencyCycle(_)));

    // 正常边 + 真重复边 → BadRequest。
    b.add_dependency(
        s.org_id,
        NodeRef::task(t1.id),
        NodeRef::task(t2.id),
        DepType::Fs,
        0,
    )
    .await
    .unwrap();
    let dup = b
        .add_dependency(
            s.org_id,
            NodeRef::task(t1.id),
            NodeRef::task(t2.id),
            DepType::Ss,
            5,
        )
        .await
        .unwrap_err();
    assert!(matches!(dup, KejianError::BadRequest(_)));
}

#[test]
fn pure_dag_helpers_topological_order() {
    let a = NodeRef::task(uuid::Uuid::from_u64_pair(1, 1));
    let b_ = NodeRef::task(uuid::Uuid::from_u64_pair(2, 2));
    let c = NodeRef::task(uuid::Uuid::from_u64_pair(3, 3));
    let edges = vec![
        kejian_core::dag::Edge::new(a.clone(), b_.clone()),
        kejian_core::dag::Edge::new(b_.clone(), c.clone()),
    ];
    assert_eq!(
        topological_order(&edges),
        Some(vec![a.clone(), b_.clone(), c.clone()])
    );
    // 加入回边 → 无拓扑序。
    let cyclic = {
        let mut e = edges.clone();
        e.push(kejian_core::dag::Edge::new(c.clone(), a.clone()));
        e
    };
    assert!(topological_order(&cyclic).is_none());
}
