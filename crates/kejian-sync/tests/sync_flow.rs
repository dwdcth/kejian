//! `kejian-sync` 集成测试：双内存 SQLite 实例模拟两端（服务端 + 客户端），
//! 覆盖离线互改自动合并、同字段双改冲突、笔记正文行级 diff 与 Merge 裁决、
//! 墓碑传播、RBAC 拒绝、分页续拉、`sync_seq` 严格单调、事件广播、
//! 回环/HTTP 客户端与业务表物化回调。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::Utc;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DatabaseTransaction, DbBackend,
    EntityTrait, Statement,
};
use serde_json::{Map, Value, json};
use kejian_core::{
    ChangeRecord, ConflictPayload, EntityType, Id, PullResponse, PushOutcome, PushRequest,
    PushResult, Resolution, KejianError, KejianResult, SyncEvent, SyncOp,
};
use kejian_sync::change_log::{self, NewChange, append_change};
use kejian_sync::client::{
    HttpRequest, HttpResponse, HttpSyncClient, HttpTransport, LoopbackClient, SyncClient,
    apply_pulled, build_push_request, stage_local_edit,
};
use kejian_sync::conflict::{diff_for_ui, resolve_conflict, resolve_conflict_scoped};
use kejian_sync::engine::{ApplyContext, EntityApplier, push_changes};
use kejian_sync::entities::{self, ensure_sqlite_schema, sync_base_snapshots, sync_state, sync_conflicts};
use kejian_sync::events::SyncEventBus;
use uuid::Uuid;

const DEV_A: &str = "dev-a";
const DEV_B: &str = "dev-b";

// ---------------------------------------------------------------- 测试夹具

async fn mem_db() -> DatabaseConnection {
    let mut opt = ConnectOptions::new("sqlite::memory:");
    opt.max_connections(1).min_connections(1).sqlx_logging(false);
    let db = Database::connect(opt).await.expect("连接 sqlite::memory:");
    ensure_sqlite_schema(&db).await.expect("建表");
    db
}

fn allow_all(_user: Id, _entity_type: &str) -> KejianResult<()> {
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn make_change(
    org: Id,
    entity_type: &str,
    entity_id: Id,
    op: SyncOp,
    version: i64,
    payload: Value,
    actor: Id,
    device: &str,
) -> ChangeRecord {
    ChangeRecord {
        seq: 0,
        organization_id: org,
        entity_type: entity_type.to_owned(),
        entity_id,
        op,
        version,
        changed_at: Utc::now(),
        device_id: device.to_owned(),
        actor_user_id: Some(actor),
        payload_json: payload,
    }
}

fn req(org: Id, device: &str, changes: Vec<ChangeRecord>) -> PushRequest {
    PushRequest {
        device_id: device.to_owned(),
        organization_id: org,
        changes,
    }
}

async fn push_via_loopback(
    client: &LoopbackClient,
    request: PushRequest,
) -> Vec<PushOutcome> {
    client.push(request).await.expect("loopback push")
}

async fn pull_into_client(
    server_client: &LoopbackClient,
    client_db: &DatabaseConnection,
    org: Id,
    user: Id,
    device: &str,
    since_seq: i64,
) -> PullResponse {
    let resp = server_client
        .pull(org, since_seq, 100, Some(user))
        .await
        .expect("loopback pull");
    apply_pulled(client_db, org, &resp, true, device)
        .await
        .expect("apply_pulled");
    resp
}

fn expect_conflict(outcome: &PushOutcome) -> &ConflictPayload {
    match &outcome.result {
        PushResult::Conflict(payload) => payload,
        other => panic!("期望 Conflict，得到 {other:?}"),
    }
}

fn expect_rejected(outcome: &PushOutcome) -> &str {
    match &outcome.result {
        PushResult::Rejected(reason) => reason,
        other => panic!("期望 Rejected，得到 {other:?}"),
    }
}

async fn server_snapshot(
    db: &DatabaseConnection,
    org: Id,
    entity_id: Id,
) -> sync_base_snapshots::Model {
    entities::load_snapshot(db, org, entity_id)
        .await
        .expect("load_snapshot")
        .expect("snapshot 存在")
}

// ------------------------------------------------------------------ 测试 1

#[tokio::test]
async fn push_applies_and_sync_seq_is_strictly_monotonic() {
    let server = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let loopback = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();

    let mut seqs = Vec::new();
    for i in 0..6 {
        let id = Uuid::new_v4();
        let outcomes = push_via_loopback(
            &loopback,
            req(
                org,
                "dev-seed",
                vec![make_change(
                    org,
                    EntityType::Task.as_str(),
                    id,
                    SyncOp::Upsert,
                    0,
                    json!({"title": format!("t{i}")}),
                    user,
                    "dev-seed",
                )],
            ),
        )
        .await;
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(outcomes[0].result, PushResult::Applied));
        assert_eq!(outcomes[0].new_version, Some(1));
        seqs.push(outcomes[0].applied_seq.expect("Applied 必有 seq"));
    }
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "sync_seq 必须严格单调：{seqs:?}"
    );

    // 同一实体连续更新：版本递增、seq 递增
    let id = Uuid::new_v4();
    let o1 = push_via_loopback(
        &loopback,
        req(
            org,
            "dev-seed",
            vec![make_change(
                org,
                "task",
                id,
                SyncOp::Upsert,
                0,
                json!({"title": "v1"}),
                user,
                "dev-seed",
            )],
        ),
    )
    .await
    .remove(0);
    let o2 = push_via_loopback(
        &loopback,
        req(
            org,
            "dev-seed",
            vec![make_change(
                org,
                "task",
                id,
                SyncOp::Upsert,
                1,
                json!({"title": "v2"}),
                user,
                "dev-seed",
            )],
        ),
    )
    .await
    .remove(0);
    assert_eq!(o1.new_version, Some(1));
    assert_eq!(o2.new_version, Some(2));
    assert!(o2.applied_seq.unwrap() > o1.applied_seq.unwrap());

    // 拉取顺序与 seq 严格递增
    let resp = loopback.pull(org, 0, 100, Some(user)).await.unwrap();
    assert!(!resp.has_more);
    assert_eq!(resp.changes.len(), 8);
    assert!(resp.changes.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(resp.next_seq, resp.changes.last().unwrap().seq);
}

// ------------------------------------------------------------------ 测试 2

#[tokio::test]
async fn offline_disjoint_field_edits_auto_merge() {
    let server = mem_db().await;
    let client_a = mem_db().await;
    let client_b = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());

    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();

    // B 在服务端创建笔记 v1
    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                EntityType::Note.as_str(),
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "orig", "body": "shared body", "visibility": "org"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(created.result, PushResult::Applied));
    let v1_seq = created.applied_seq.unwrap();

    // A / B 各自拉取到 v1
    pull_into_client(&server_client, &client_a, org, user, DEV_A, 0).await;
    pull_into_client(&server_client, &client_b, org, user, DEV_B, 0).await;

    // B 离线改 title 并先推（服务端 → v2）
    stage_local_edit(
        &client_b,
        org,
        EntityType::Note.as_str(),
        note_id,
        &json!({"title": "B 改的标题"}),
    )
    .await
    .unwrap();
    let b_req = build_push_request(&client_b, org, DEV_B, Some(user), &[note_id])
        .await
        .unwrap();
    assert_eq!(b_req.changes[0].version, 1, "push 载荷 version = base");
    let b_out = push_via_loopback(&server_client, b_req).await.remove(0);
    assert!(matches!(b_out.result, PushResult::Applied));
    assert_eq!(b_out.new_version, Some(2));

    // A 离线改 body 后推（base 仍是 v1，服务端已是 v2 → 3-way 自动合并）
    stage_local_edit(
        &client_a,
        org,
        EntityType::Note.as_str(),
        note_id,
        &json!({"body": "A 改的正文"}),
    )
    .await
    .unwrap();
    let a_req = build_push_request(&client_a, org, DEV_A, Some(user), &[note_id])
        .await
        .unwrap();
    assert_eq!(a_req.changes[0].version, 1);
    let a_out = push_via_loopback(&server_client, a_req).await.remove(0);
    assert!(
        matches!(a_out.result, PushResult::Merged),
        "不同字段各改各的应自动合并：{a_out:?}"
    );
    assert_eq!(a_out.new_version, Some(3));
    assert!(a_out.applied_seq.is_some());

    // 服务端快照同时拥有两边的修改
    let snap = server_snapshot(&server, org, note_id).await;
    assert_eq!(snap.payload_json["title"], "B 改的标题");
    assert_eq!(snap.payload_json["body"], "A 改的正文");
    assert_eq!(snap.sync_version, 3);

    // A 续拉：拿到 B 的 v2 与服务端的合并结果 v3，本地快照同步为合并态
    let resp = pull_into_client(&server_client, &client_a, org, user, DEV_A, v1_seq).await;
    assert_eq!(resp.changes.len(), 2);
    assert_eq!(resp.changes[1].version, 3);
    let a_snap = server_snapshot(&client_a, org, note_id).await;
    assert_eq!(a_snap.payload_json["title"], "B 改的标题");
    assert_eq!(a_snap.payload_json["body"], "A 改的正文");
    assert_eq!(a_snap.sync_version, 3);
}

// ------------------------------------------------------------------ 测试 3

#[tokio::test]
async fn body_disjoint_line_edits_auto_merge() {
    // 文本字段：同一正文不同行被两端修改 → 行级 3-way 自动合并（无冲突）
    let server = mem_db().await;
    let client_a = mem_db().await;
    let client_b = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();

    let base_body = "l1\nl2\nl3\nl4\nl5\n";
    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "t", "body": base_body, "visibility": "org"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(created.result, PushResult::Applied));
    let v1_seq = created.applied_seq.unwrap();
    pull_into_client(&server_client, &client_a, org, user, DEV_A, 0).await;
    pull_into_client(&server_client, &client_b, org, user, DEV_B, 0).await;

    // B 改第 4 行
    stage_local_edit(
        &client_b,
        org,
        "note",
        note_id,
        &json!({"body": "l1\nl2\nl3\nB4\nl5\n"}),
    )
    .await
    .unwrap();
    let b_out = push_via_loopback(
        &server_client,
        build_push_request(&client_b, org, DEV_B, Some(user), &[note_id])
            .await
            .unwrap(),
    )
    .await
    .remove(0);
    assert_eq!(b_out.new_version, Some(2));

    // A 改第 2 行（base 仍是 v1）
    stage_local_edit(
        &client_a,
        org,
        "note",
        note_id,
        &json!({"body": "l1\nA2\nl3\nl4\nl5\n"}),
    )
    .await
    .unwrap();
    let a_out = push_via_loopback(
        &server_client,
        build_push_request(&client_a, org, DEV_A, Some(user), &[note_id])
            .await
            .unwrap(),
    )
    .await
    .remove(0);
    assert!(
        matches!(a_out.result, PushResult::Merged),
        "不同行改动应行级自动合并：{a_out:?}"
    );
    assert_eq!(a_out.new_version, Some(3));

    let snap = server_snapshot(&server, org, note_id).await;
    assert_eq!(snap.payload_json["body"], "l1\nA2\nl3\nB4\nl5\n");

    // 拉回 A 端，确认本地也是合并结果
    pull_into_client(&server_client, &client_a, org, user, DEV_A, v1_seq).await;
    let a_snap = server_snapshot(&client_a, org, note_id).await;
    assert_eq!(a_snap.payload_json["body"], "l1\nA2\nl3\nB4\nl5\n");
    assert_eq!(a_snap.sync_version, 3);
}

// ------------------------------------------------------------------ 测试 4

#[tokio::test]
async fn same_field_double_edit_records_conflict_without_losing_data() {
    let server = mem_db().await;
    let client_a = mem_db().await;
    let client_b = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();

    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "orig", "body": "base body", "visibility": "org"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(created.result, PushResult::Applied));
    pull_into_client(&server_client, &client_a, org, user, DEV_A, 0).await;
    pull_into_client(&server_client, &client_b, org, user, DEV_B, 0).await;

    // B 改 title 并先推（v2）
    stage_local_edit(&client_b, org, "note", note_id, &json!({"title": "B title"}))
        .await
        .unwrap();
    let b_out = push_via_loopback(
        &server_client,
        build_push_request(&client_b, org, DEV_B, Some(user), &[note_id])
            .await
            .unwrap(),
    )
    .await
    .remove(0);
    assert_eq!(b_out.new_version, Some(2));

    // A 离线也改 title（base v1）→ 同字段双改 → Conflict
    stage_local_edit(&client_a, org, "note", note_id, &json!({"title": "A title"}))
        .await
        .unwrap();
    let a_out = push_via_loopback(
        &server_client,
        build_push_request(&client_a, org, DEV_A, Some(user), &[note_id])
            .await
            .unwrap(),
    )
    .await
    .remove(0);
    assert!(a_out.applied_seq.is_none());
    assert!(a_out.new_version.is_none());
    let payload = expect_conflict(&a_out).clone();
    assert_eq!(payload.status, "open");
    assert_eq!(payload.conflict_fields, vec!["title".to_string()]);
    assert_eq!(payload.base_json.as_ref().unwrap()["title"], "orig");
    assert_eq!(payload.local_json["title"], "A title");
    assert_eq!(payload.remote_json["title"], "B title");
    assert_eq!(payload.entity_type, "note");
    assert_eq!(payload.entity_id, note_id);

    // 冲突持久化在 sync_conflicts（open），且两侧数据都不丢：
    // 服务端保持 B 的版本，A 本地快照仍是 A 的编辑。
    let row = sync_conflicts::Entity::find_by_id(payload.id)
        .one(&server)
        .await
        .unwrap()
        .expect("sync_conflicts 行存在");
    assert_eq!(row.status, "open");
    assert_eq!(row.local_json["title"], "A title");
    assert_eq!(row.remote_json["title"], "B title");
    let srv_snap = server_snapshot(&server, org, note_id).await;
    assert_eq!(srv_snap.payload_json["title"], "B title");
    assert_eq!(srv_snap.sync_version, 2);
    let a_snap = server_snapshot(&client_a, org, note_id).await;
    assert_eq!(a_snap.payload_json["title"], "A title");

    // 冲突不占用 seq：change_log 仍只有 2 条
    let all = change_log::pull_changes(&server, org, 0, 100, Some(user))
        .await
        .unwrap();
    assert_eq!(all.changes.len(), 2);

    // diff_for_ui：字段三列 + 冲突字段清单
    let ui = diff_for_ui(&server, payload.id).await.unwrap();
    assert_eq!(ui.status, "open");
    assert_eq!(ui.conflict_fields, vec!["title".to_string()]);
    let title_field = ui
        .fields
        .iter()
        .find(|f| f.field == "title")
        .expect("title 字段 diff");
    assert_eq!(title_field.kind, "value");
    assert_eq!(title_field.base, json!("orig"));
    assert_eq!(title_field.local, json!("A title"));
    assert_eq!(title_field.remote, json!("B title"));
    assert!(title_field.text_hunks.is_none());

    // 重复推送同一冲突：幂等覆盖（同一 id，不产生重复 open 冲突）
    let again = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                1,
                json!({"title": "A title", "body": "base body", "visibility": "org"}),
                user,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    let again_payload = expect_conflict(&again);
    assert_eq!(again_payload.id, payload.id);
}

// ------------------------------------------------------------------ 测试 5

#[tokio::test]
async fn note_body_conflict_line_diff_and_merge_resolution() {
    let server = mem_db().await;
    let client_a = mem_db().await;
    let client_b = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();

    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({
                    "title": "会议纪要",
                    "body": "line1\nline2\nline3\nline4\nline5\n",
                    "visibility": "org",
                }),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(created.result, PushResult::Applied));
    pull_into_client(&server_client, &client_a, org, user, DEV_A, 0).await;
    pull_into_client(&server_client, &client_b, org, user, DEV_B, 0).await;

    // B 改第 3 行并推（v2）
    stage_local_edit(
        &client_b,
        org,
        "note",
        note_id,
        &json!({"body": "line1\nline2\nB3\nline4\nline5\n"}),
    )
    .await
    .unwrap();
    let b_out = push_via_loopback(
        &server_client,
        build_push_request(&client_b, org, DEV_B, Some(user), &[note_id])
            .await
            .unwrap(),
    )
    .await
    .remove(0);
    assert_eq!(b_out.new_version, Some(2));

    // A 也改第 3 行（base v1）→ 正文行级冲突
    stage_local_edit(
        &client_a,
        org,
        "note",
        note_id,
        &json!({"body": "line1\nline2\nA3\nline4\nline5\n"}),
    )
    .await
    .unwrap();
    let a_out = push_via_loopback(
        &server_client,
        build_push_request(&client_a, org, DEV_A, Some(user), &[note_id])
            .await
            .unwrap(),
    )
    .await
    .remove(0);
    let payload = expect_conflict(&a_out).clone();
    assert_eq!(payload.conflict_fields, vec!["body".to_string()]);

    // diff_for_ui：文本字段给出行级 hunks
    let ui = diff_for_ui(&server, payload.id).await.unwrap();
    let body_field = ui
        .fields
        .iter()
        .find(|f| f.field == "body")
        .expect("body 字段 diff");
    assert_eq!(body_field.kind, "text");
    let hunks = body_field.text_hunks.as_ref().expect("行级 hunks");
    assert!(
        hunks.iter().any(|h| {
            h.conflicted
                && h.base_lines == vec!["line3".to_string()]
                && h.local_lines == vec!["A3".to_string()]
                && h.remote_lines == vec!["B3".to_string()]
        }),
        "应存在 line3 冲突 hunk：{hunks:?}"
    );

    // Merge 裁决：手工合并正文 + 勾选字段覆盖
    let final_body = "line1\nline2\nA3 与 B3 合并\nline4\nline5\n";
    let mut fields = Map::new();
    fields.insert("title".to_owned(), json!("会议纪要（已合并）"));
    let resolved = resolve_conflict(
        &server,
        Some(&bus),
        payload.id,
        Resolution::Merge {
            fields,
            note_body: Some(final_body.to_owned()),
        },
        Some(user),
        "dev-merge",
        None,
    )
    .await
    .expect("resolve_conflict");
    assert_eq!(resolved.op, SyncOp::Upsert);
    assert_eq!(resolved.version, 3);
    assert_eq!(resolved.payload_json["body"], final_body);
    assert_eq!(resolved.payload_json["title"], "会议纪要（已合并）");

    // 裁决落库：快照 + 冲突状态
    let snap = server_snapshot(&server, org, note_id).await;
    assert_eq!(snap.payload_json["body"], final_body);
    assert_eq!(snap.sync_version, 3);
    let row = sync_conflicts::Entity::find_by_id(payload.id)
        .one(&server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "resolved_merged");
    assert_eq!(row.resolved_by, Some(user));
    assert!(row.resolved_at.is_some());

    // 已裁决冲突不可重复裁决
    let second = resolve_conflict(
        &server,
        Some(&bus),
        payload.id,
        Resolution::KeepRemote,
        Some(user),
        "dev-merge",
        None,
    )
    .await;
    assert!(matches!(second, Err(KejianError::BadRequest(_))));

    // A 端拉取到裁决后的最终态
    let resp = pull_into_client(&server_client, &client_a, org, user, DEV_A, 0).await;
    assert_eq!(resp.changes.last().unwrap().version, 3);
    assert_eq!(resp.changes.last().unwrap().payload_json["body"], final_body);
    let a_snap = server_snapshot(&client_a, org, note_id).await;
    assert_eq!(a_snap.payload_json["body"], final_body);
    assert_eq!(a_snap.sync_version, 3);
}

// ------------------------------------------------------------------ 测试 6

#[tokio::test]
async fn tombstone_delete_propagates_via_pull() {
    let server = mem_db().await;
    let client_a = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();

    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "待删", "body": "content", "visibility": "org", "author_id": user.to_string()}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(created.result, PushResult::Applied));
    pull_into_client(&server_client, &client_a, org, user, DEV_A, 0).await;
    let a_before = server_snapshot(&client_a, org, note_id).await;
    assert_eq!(a_before.payload_json["title"], "待删");
    assert_eq!(a_before.sync_version, 1);

    // B 删除（墓碑软删）
    let deleted = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Delete,
                1,
                json!({}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(deleted.result, PushResult::Applied));
    assert_eq!(deleted.new_version, Some(2));

    let srv_snap = server_snapshot(&server, org, note_id).await;
    assert_eq!(srv_snap.payload_json["deleted"], true);
    assert_eq!(srv_snap.sync_version, 2);

    // A 拉取：收到 op=delete 的墓碑记录，本地快照也变墓碑
    let resp = pull_into_client(&server_client, &client_a, org, user, DEV_A, 1).await;
    assert_eq!(resp.changes.len(), 1);
    let tomb = &resp.changes[0];
    assert_eq!(tomb.op, SyncOp::Delete);
    assert_eq!(tomb.version, 2);
    assert_eq!(tomb.payload_json["deleted"], true);
    let a_after = server_snapshot(&client_a, org, note_id).await;
    assert_eq!(a_after.payload_json["deleted"], true);
    assert_eq!(a_after.sync_version, 2);

    // 墓碑已存在：重复删除被拒绝
    let dup = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Delete,
                2,
                json!({}),
                user,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    let reason = expect_rejected(&dup);
    assert!(reason.contains("墓碑"), "reason = {reason}");

    // 对墓碑化实体 upsert 被拒绝
    let revive = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                1,
                json!({"title": "想复活", "visibility": "org"}),
                user,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    let reason = expect_rejected(&revive);
    assert!(reason.contains("墓碑"), "reason = {reason}");
}

// ------------------------------------------------------------------ 测试 7

#[tokio::test]
async fn delete_vs_modify_conflict_and_keep_local_resolution() {
    let server = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let task_id = Uuid::new_v4();

    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Upsert,
                0,
                json!({"title": "t", "status": "todo"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert_eq!(created.new_version, Some(1));

    // B 修改 → v2
    let modified = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Upsert,
                1,
                json!({"title": "t", "status": "done"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    assert_eq!(modified.new_version, Some(2));

    // A 基于 v1 删除 → 删除 vs 修改冲突
    let del_conflict = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Delete,
                1,
                json!({}),
                user,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    let payload = expect_conflict(&del_conflict).clone();
    assert_eq!(payload.conflict_fields, vec!["(delete)".to_string()]);
    assert_eq!(payload.local_json["deleted"], true);
    assert_eq!(payload.remote_json["status"], "done");
    assert_eq!(payload.base_json.as_ref().unwrap()["status"], "todo");

    // KeepLocal 裁决：删除胜出 → 最终载荷为墓碑，日志 op = delete
    let resolved = resolve_conflict(
        &server,
        Some(&bus),
        payload.id,
        Resolution::KeepLocal,
        Some(user),
        DEV_A,
        None,
    )
    .await
    .unwrap();
    assert_eq!(resolved.op, SyncOp::Delete);
    assert_eq!(resolved.version, 3);
    let snap = server_snapshot(&server, org, task_id).await;
    assert_eq!(snap.payload_json["deleted"], true);
    assert_eq!(snap.sync_version, 3);
    let row = sync_conflicts::Entity::find_by_id(payload.id)
        .one(&server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "resolved_local");
}

// ------------------------------------------------------------------ 测试 8

#[tokio::test]
async fn rbac_callback_rejections() {
    let server = mem_db().await;
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();

    let deny_notes = |_user: Id, entity_type: &str| -> KejianResult<()> {
        if entity_type == EntityType::Note.as_str() {
            Err(KejianError::Forbidden("无笔记写权限".to_owned()))
        } else {
            Ok(())
        }
    };

    // 直接调引擎：note 被拒
    let note_id = Uuid::new_v4();
    let outcomes = push_changes(
        &server,
        None,
        &req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "x"}),
                user,
                DEV_A,
            )],
        ),
        &deny_notes,
        None,
    )
    .await
    .unwrap();
    let reason = expect_rejected(&outcomes[0]);
    assert!(reason.contains("越权"), "reason = {reason}");
    assert!(reason.contains("无笔记写权限"));

    // 被拒后不允许留痕：change_log 与快照均为空
    let all = change_log::pull_changes(&server, org, 0, 100, Some(user))
        .await
        .unwrap();
    assert!(all.changes.is_empty());
    assert!(entities::load_snapshot(&server, org, note_id).await.unwrap().is_none());

    // 其他实体类型放行
    let task_id = Uuid::new_v4();
    let ok = push_changes(
        &server,
        None,
        &req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Upsert,
                0,
                json!({"title": "ok"}),
                user,
                DEV_A,
            )],
        ),
        &deny_notes,
        None,
    )
    .await
    .unwrap();
    assert!(matches!(ok[0].result, PushResult::Applied));

    // LoopbackClient 注入 RBAC 同样生效
    let bus = Arc::new(SyncEventBus::new());
    let rbac: Arc<dyn Fn(Id, &str) -> KejianResult<()> + Send + Sync> = Arc::new(deny_notes);
    let client = LoopbackClient::new(server.clone(), bus).with_rbac(rbac);
    let out = client
        .push(req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                Uuid::new_v4(),
                SyncOp::Upsert,
                0,
                json!({"title": "y"}),
                user,
                DEV_A,
            )],
        ))
        .await
        .unwrap();
    assert!(matches!(out[0].result, PushResult::Rejected(_)));
}

// ------------------------------------------------------------------ 测试 9

#[tokio::test]
async fn pagination_continue_pull_with_since_seq_limit_has_more() {
    let server = mem_db().await;
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();

    // 直接 append 25 条 task 变更
    for i in 0..25 {
        let payload = json!({"title": format!("task-{i}")});
        append_change(
            &server,
            None,
            NewChange {
                organization_id: org,
                entity_type: "task",
                entity_id: Uuid::new_v4(),
                op: SyncOp::Upsert,
                version: 1,
                device_id: "seed",
                actor_user_id: Some(user),
                payload: &payload,
            },
        )
        .await
        .unwrap();
    }

    let mut collected: Vec<ChangeRecord> = Vec::new();
    let mut since = 0i64;
    let mut page_sizes = Vec::new();
    for _ in 0..10 {
        let resp = change_log::pull_changes(&server, org, since, 10, Some(user))
            .await
            .unwrap();
        page_sizes.push(resp.changes.len());
        let last_before = resp.changes.last().map(|c| c.seq);
        collected.extend(resp.changes.clone());
        assert_eq!(resp.next_seq, last_before.unwrap_or(since));
        if resp.has_more {
            assert_eq!(resp.changes.len(), 10);
            since = resp.next_seq;
        } else {
            break;
        }
    }
    assert_eq!(page_sizes, vec![10, 10, 5]);
    assert_eq!(collected.len(), 25);
    assert!(collected.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(collected[0].seq, 1);
    assert_eq!(collected[24].seq, 25);

    // 边界：limit 大于剩余量 → 一页拉完；超界 limit 被夹到 MAX_PULL_LIMIT
    let rest = change_log::pull_changes(&server, org, 20, 100, Some(user))
        .await
        .unwrap();
    assert_eq!(rest.changes.len(), 5);
    assert!(!rest.has_more);

    // since_seq 超过最大 seq → 空
    let empty = change_log::pull_changes(&server, org, 999, 10, Some(user))
        .await
        .unwrap();
    assert!(empty.changes.is_empty());
    assert!(!empty.has_more);
    assert_eq!(empty.next_seq, 999);
}

// ----------------------------------------------------------------- 测试 10

#[tokio::test]
async fn pull_filters_note_visibility_strictly() {
    let server = mem_db().await;
    let org = Uuid::new_v4();
    let author_a = Uuid::new_v4();
    let author_b = Uuid::new_v4();

    let org_note = Uuid::new_v4();
    let priv_a = Uuid::new_v4();
    let priv_b = Uuid::new_v4();

    let n1 = json!({"title": "组织可见", "visibility": "org", "author_id": author_a.to_string()});
    let n2 = json!({"title": "A 私有", "visibility": "private", "author_id": author_a.to_string()});
    let n3 = json!({"title": "B 私有", "visibility": "private", "author_id": author_b.to_string()});
    for (id, payload) in [(org_note, &n1), (priv_a, &n2), (priv_b, &n3)] {
        append_change(
            &server,
            None,
            NewChange {
                organization_id: org,
                entity_type: "note",
                entity_id: id,
                op: SyncOp::Upsert,
                version: 1,
                device_id: "seed",
                actor_user_id: None,
                payload,
            },
        )
        .await
        .unwrap();
    }

    // A 看到：组织可见 + 自己的私有；看不到 B 的私有
    let as_a = change_log::pull_changes(&server, org, 0, 100, Some(author_a))
        .await
        .unwrap();
    let ids_a: Vec<Id> = as_a.changes.iter().map(|c| c.entity_id).collect();
    assert_eq!(ids_a, vec![org_note, priv_a]);

    // B 看到：组织可见 + B 的私有
    let as_b = change_log::pull_changes(&server, org, 0, 100, Some(author_b))
        .await
        .unwrap();
    let ids_b: Vec<Id> = as_b.changes.iter().map(|c| c.entity_id).collect();
    assert_eq!(ids_b, vec![org_note, priv_b]);

    // 匿名（机器拉取）：仅组织可见
    let anon = change_log::pull_changes(&server, org, 0, 100, None)
        .await
        .unwrap();
    let ids_anon: Vec<Id> = anon.changes.iter().map(|c| c.entity_id).collect();
    assert_eq!(ids_anon, vec![org_note]);

    // 私有笔记墓碑对非作者同样不可见（载荷携带 visibility/author_id）
    let tomb = json!({"deleted": true, "visibility": "private", "author_id": author_b.to_string()});
    append_change(
        &server,
        None,
        NewChange {
            organization_id: org,
            entity_type: "note",
            entity_id: priv_b,
            op: SyncOp::Delete,
            version: 2,
            device_id: "seed",
            actor_user_id: None,
            payload: &tomb,
        },
    )
    .await
    .unwrap();
    let as_a2 = change_log::pull_changes(&server, org, 0, 100, Some(author_a))
        .await
        .unwrap();
    assert!(as_a2.changes.iter().all(|c| c.entity_id != priv_b));
    let as_b2 = change_log::pull_changes(&server, org, 0, 100, Some(author_b))
        .await
        .unwrap();
    assert!(
        as_b2
            .changes
            .iter()
            .any(|c| c.entity_id == priv_b && c.op == SyncOp::Delete)
    );

    // 不可见变更不占分页额度：limit=2 时 A 仍应拿到 2 条可见记录
    let page = change_log::pull_changes(&server, org, 0, 2, Some(author_a))
        .await
        .unwrap();
    assert_eq!(page.changes.len(), 2);
}

// ----------------------------------------------------------------- 测试 11

#[tokio::test]
async fn sync_events_broadcast_on_apply_but_not_on_conflict() {
    let server = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();

    let mut rx = bus.subscribe();

    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "v1", "visibility": "org"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    let seq = created.applied_seq.unwrap();
    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("事件超时")
        .expect("recv 事件");
    assert_eq!(
        ev,
        SyncEvent {
            organization_id: org,
            seq,
            entity_type: "note".to_owned(),
            entity_id: note_id,
            op: SyncOp::Upsert,
        }
    );
    assert_eq!(bus.published_count(), 1);

    // B 更新 → v2；A 基于 v1 改同字段 → 冲突（不产生 SyncEvent）
    let _ = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                1,
                json!({"title": "B", "visibility": "org"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await;
    let _ = rx.try_recv().expect("v2 事件");
    let conflict_out = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                1,
                json!({"title": "A", "visibility": "org"}),
                user,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(conflict_out.result, PushResult::Conflict(_)));
    assert!(rx.try_recv().is_err(), "冲突路径不应广播 SyncEvent");
    assert_eq!(bus.published_count(), 2);
}

// ----------------------------------------------------------------- 测试 12

#[tokio::test]
async fn entity_applier_materializes_business_table_atomically() {
    let server = mem_db().await;
    server
        .execute(Statement::from_string(
            DbBackend::Sqlite,
            "CREATE TABLE test_notes (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                sync_version INTEGER NOT NULL,
                sync_seq INTEGER NOT NULL,
                deleted INTEGER NOT NULL
            )"
            .to_owned(),
        ))
        .await
        .unwrap();

    struct NoteApplier;
    impl EntityApplier for NoteApplier {
        fn apply<'a>(
            &'a self,
            txn: &'a DatabaseTransaction,
            ctx: ApplyContext<'a>,
        ) -> Pin<Box<dyn Future<Output = KejianResult<()>> + Send + 'a>> {
            Box::pin(async move {
                let title = ctx
                    .payload
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let body = ctx
                    .payload
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let deleted: i64 = if ctx.op == SyncOp::Delete { 1 } else { 0 };
                let stmt = Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "INSERT OR REPLACE INTO test_notes (id, title, body, sync_version, sync_seq, deleted) VALUES (?, ?, ?, ?, ?, ?)",
                    [
                        ctx.entity_id.to_string().into(),
                        title.into(),
                        body.into(),
                        ctx.new_version.into(),
                        ctx.new_seq.into(),
                        deleted.into(),
                    ],
                );
                txn.execute(stmt).await?;
                Ok(())
            })
        }
    }

    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let note_id = Uuid::new_v4();
    let applier = NoteApplier;

    let outcomes = push_changes(
        &server,
        None,
        &req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                0,
                json!({"title": "落表标题", "body": "落表正文", "visibility": "org"}),
                user,
                DEV_A,
            )],
        ),
        &allow_all,
        Some(&applier),
    )
    .await
    .unwrap();
    assert!(matches!(outcomes[0].result, PushResult::Applied));
    let seq = outcomes[0].applied_seq.unwrap();

    let sql = format!("SELECT title, body, sync_version, sync_seq, deleted FROM test_notes WHERE id = '{}'", note_id);
    let qr = server
        .query_one(Statement::from_string(DbBackend::Sqlite, sql.clone()))
        .await
        .unwrap()
        .expect("test_notes 行已写入");
    assert_eq!(qr.try_get::<String>("", "title").unwrap(), "落表标题");
    assert_eq!(qr.try_get::<String>("", "body").unwrap(), "落表正文");
    assert_eq!(qr.try_get::<i64>("", "sync_version").unwrap(), 1);
    assert_eq!(qr.try_get::<i64>("", "sync_seq").unwrap(), seq);
    assert_eq!(qr.try_get::<i64>("", "deleted").unwrap(), 0);

    // 删除经 applier 软删标记
    let _ = push_changes(
        &server,
        None,
        &req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Delete,
                1,
                json!({}),
                user,
                DEV_A,
            )],
        ),
        &allow_all,
        Some(&applier),
    )
    .await
    .unwrap();
    let qr = server
        .query_one(Statement::from_string(DbBackend::Sqlite, sql))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(qr.try_get::<i64>("", "deleted").unwrap(), 1);
    assert_eq!(qr.try_get::<i64>("", "sync_version").unwrap(), 2);

    // applier 报错 → 同步事务整体回滚，不留 change_log / 快照幽灵
    struct FailingApplier;
    impl EntityApplier for FailingApplier {
        fn apply<'a>(
            &'a self,
            _txn: &'a DatabaseTransaction,
            _ctx: ApplyContext<'a>,
        ) -> Pin<Box<dyn Future<Output = KejianResult<()>> + Send + 'a>> {
            Box::pin(async move { Err(KejianError::Internal("业务表写入失败".to_owned())) })
        }
    }
    let ghost_id = Uuid::new_v4();
    let err = push_changes(
        &server,
        None,
        &req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                ghost_id,
                SyncOp::Upsert,
                0,
                json!({"title": "ghost", "visibility": "org"}),
                user,
                DEV_A,
            )],
        ),
        &allow_all,
        Some(&FailingApplier),
    )
    .await;
    assert!(matches!(err, Err(KejianError::Internal(_))));
    assert!(
        entities::load_snapshot(&server, org, ghost_id)
            .await
            .unwrap()
            .is_none()
    );
    let all = change_log::pull_changes(&server, org, 0, 100, Some(user))
        .await
        .unwrap();
    assert!(all.changes.iter().all(|c| c.entity_id != ghost_id));
}

// ----------------------------------------------------------------- 测试 13

#[tokio::test]
async fn sync_state_tracks_pull_cursor() {
    let server = mem_db().await;
    let client = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus);
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();

    for i in 0..3 {
        append_change(
            &server,
            None,
            NewChange {
                organization_id: org,
                entity_type: "task",
                entity_id: Uuid::new_v4(),
                op: SyncOp::Upsert,
                version: 1,
                device_id: "seed",
                actor_user_id: Some(user),
                payload: &json!({"title": format!("seed-{i}")}),
            },
        )
        .await
        .unwrap();
    }

    let resp = pull_into_client(&server_client, &client, org, user, DEV_A, 0).await;
    assert_eq!(resp.changes.len(), 3);
    let state = sync_state::Entity::find_by_id(org)
        .one(&client)
        .await
        .unwrap()
        .expect("sync_state 行已创建");
    assert_eq!(state.last_pulled_seq, resp.next_seq);
    assert_eq!(state.device_id, DEV_A);
    assert!(state.last_sync_at.is_some());
    assert!(state.last_error.is_none());

    // 错误记录与清除
    change_log::upsert_sync_state(&client, org, DEV_A, None, None, Some("网络抖动"))
        .await
        .unwrap();
    let state = sync_state::Entity::find_by_id(org)
        .one(&client)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.last_error.as_deref(), Some("网络抖动"));
    // 游标保持单调（pull 的 next_seq 不会回退）
    assert_eq!(state.last_pulled_seq, resp.next_seq);

    change_log::upsert_sync_state(&client, org, DEV_A, Some(resp.next_seq), Some(42), None)
        .await
        .unwrap();
    let state = sync_state::Entity::find_by_id(org)
        .one(&client)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.last_error.as_deref(), None);
    assert_eq!(state.last_pushed_seq, 42);

    // 本地镜像 change_log 也收到了这 3 条
    let local_log = change_log::pull_changes(&client, org, 0, 100, Some(user))
        .await
        .unwrap();
    assert_eq!(local_log.changes.len(), 3);
}

// ----------------------------------------------------------------- 测试 14

#[tokio::test]
async fn http_sync_client_with_mock_transport() {
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();

    let transport = |req: HttpRequest| -> Pin<Box<dyn Future<Output = KejianResult<HttpResponse>> + Send>> {
        Box::pin(async move {
            if req.url.contains("denied") {
                return Ok(HttpResponse {
                    status: 403,
                    body: b"rbac denied".to_vec(),
                });
            }
            for (k, v) in &req.headers {
                if k == "Authorization" {
                    assert_eq!(v, "Bearer tok-123");
                }
            }
            if req.method == "POST" && req.url.ends_with("/api/v1/sync/push") {
                let parsed: PushRequest =
                    serde_json::from_slice(&req.body).expect("push 请求体是 PushRequest");
                assert_eq!(parsed.organization_id, org);
                assert_eq!(parsed.device_id, "dev-http");
                Ok(HttpResponse {
                    status: 200,
                    body: br#"[{"applied_seq":7,"new_version":2,"result":{"kind":"applied"}}]"#.to_vec(),
                })
            } else if req.method == "GET" && req.url.contains("/api/v1/sync/pull") {
                assert!(req.url.contains(&format!("org_id={org}")));
                assert!(req.url.contains("since_seq=5"));
                assert!(req.url.contains("limit=20"));
                // 审查 P0（IDOR）：HTTP 侧身份只能来自 Bearer Token，
                // URL 绝不携带 user_id。
                assert!(!req.url.contains("user_id="));
                let _ = &user;
                Ok(HttpResponse {
                    status: 200,
                    body: br#"{"changes":[],"next_seq":5,"has_more":false}"#.to_vec(),
                })
            } else {
                Ok(HttpResponse {
                    status: 500,
                    body: b"unexpected".to_vec(),
                })
            }
        })
    };
    let transport_ref: &HttpTransport<'_> = &transport;
    let client = HttpSyncClient::new("http://sync.local/", "tok-123", transport_ref);

    let outcomes = client
        .push(PushRequest {
            device_id: "dev-http".to_owned(),
            organization_id: org,
            changes: vec![],
        })
        .await
        .expect("http push");
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(outcomes[0].result, PushResult::Applied));
    assert_eq!(outcomes[0].applied_seq, Some(7));
    assert_eq!(outcomes[0].new_version, Some(2));

    let pull = client.pull(org, 5, 20, Some(user)).await.expect("http pull");
    assert!(pull.changes.is_empty());
    assert_eq!(pull.next_seq, 5);
    assert!(!pull.has_more);

    // 非 2xx → 语义化错误
    let denied = HttpSyncClient::new("http://sync.local/denied", "tok-123", transport_ref);
    let err = denied.pull(org, 0, 10, None).await.unwrap_err();
    assert!(matches!(err, KejianError::Forbidden(_)));
}


// ---------------------------------------------------------------- 审查 #12 加固

/// 造一对同字段冲突的 note（返回 server、conflict payload、作者 user）。
async fn seed_note_conflict(
    server: &DatabaseConnection,
    visibility: &str,
    author: Uuid,
    actor_b: Uuid,
) -> kejian_core::ConflictPayload {
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus.clone());
    let org = Uuid::new_v4();
    let note_id = Uuid::new_v4();
    let payload0 = json!({"title": "orig", "body": "base", "visibility": visibility, "author_id": author});
    let created = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(org, "note", note_id, SyncOp::Upsert, 0, payload0.clone(), author, DEV_B)],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(created.result, PushResult::Applied));

    // 第二端（actor_b）抢改 title 成功（v2），作者端离线改 title（base v1）→ 冲突
    let v2 = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                1,
                json!({"title": "theirs", "body": "base", "visibility": visibility, "author_id": author}),
                actor_b,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    assert!(matches!(v2.result, PushResult::Applied), "{:?}", v2.result);
    let conflict = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "note",
                note_id,
                SyncOp::Upsert,
                1,
                json!({"title": "mine", "body": "base", "visibility": visibility, "author_id": author}),
                author,
                DEV_B,
            )],
        ),
    )
    .await
    .remove(0);
    expect_conflict(&conflict).clone()
}

#[tokio::test]
async fn resolve_scoped_rejects_foreign_org_and_private_non_author() {
    let server = mem_db().await;
    let author = Uuid::new_v4();
    let stranger = Uuid::new_v4();
    let payload = seed_note_conflict(&server, "private", author, author).await;
    let org = payload.organization_id;
    let foreign_org = Uuid::new_v4();

    // 跨组织裁决 → NotFound（不泄露存在性）。
    let err = resolve_conflict_scoped(
        &server,
        None,
        payload.id,
        foreign_org,
        Resolution::KeepLocal,
        Some(author),
        "dev-x",
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, KejianError::NotFound(_)), "{err:?}");

    // 正确的组织、但非作者裁决 private 笔记冲突 → Forbidden。
    let err = resolve_conflict_scoped(
        &server,
        None,
        payload.id,
        org,
        Resolution::KeepRemote,
        Some(stranger),
        "dev-x",
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, KejianError::Forbidden(_)), "{err:?}");
    // 无身份（None）同样拒绝。
    let err = resolve_conflict_scoped(
        &server,
        None,
        payload.id,
        org,
        Resolution::KeepRemote,
        None,
        "dev-x",
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, KejianError::Forbidden(_)), "{err:?}");

    // 作者本人 + 正确组织 → 正常裁决。
    let done = resolve_conflict_scoped(
        &server,
        None,
        payload.id,
        org,
        Resolution::KeepLocal,
        Some(author),
        "dev-x",
        None,
    )
    .await
    .unwrap();
    assert_eq!(done.payload_json["title"], "mine");
    assert_eq!(done.op, SyncOp::Upsert);
}

#[tokio::test]
async fn merge_resolution_cannot_overwrite_immutable_identity_fields() {
    let server = mem_db().await;
    let author = Uuid::new_v4();
    // org 公开笔记：任何 org 成员可裁决，但 Merge 仍不得篡改不可变键。
    let payload = seed_note_conflict(&server, "org", author, author).await;
    let fake_id = Uuid::new_v4();
    let fake_org = Uuid::new_v4();
    let mut fields = Map::new();
    fields.insert("id".into(), json!(fake_id));
    fields.insert("organization_id".into(), json!(fake_org));
    fields.insert("author_id".into(), json!(stranger_id()));
    fields.insert("sync_seq".into(), json!(999_999));
    fields.insert("title".into(), json!("merged title"));
    let done = resolve_conflict(
        &server,
        None,
        payload.id,
        Resolution::Merge { fields, note_body: None },
        Some(author),
        "dev-merge",
        None,
    )
    .await
    .unwrap();
    assert_eq!(done.entity_id, payload.entity_id, "实体 id 不可被伪造");
    assert_eq!(done.organization_id, payload.organization_id, "org 不可被改写");
    assert_ne!(done.payload_json["id"], json!(fake_id), "payload.id 不被覆盖");
    assert_ne!(done.payload_json["organization_id"], json!(fake_org));
    assert_eq!(done.payload_json["author_id"], json!(author), "author 保持原值");
    assert!(done.payload_json.get("sync_seq").is_none(), "sync_seq 不进 payload");
    assert_eq!(done.payload_json["title"], "merged title", "合法字段照常合并");
}

fn stranger_id() -> Uuid {
    Uuid::new_v4()
}

#[tokio::test]
async fn delete_conflict_rejects_merge_and_emits_delete_diff_field() {
    let server = mem_db().await;
    let bus = Arc::new(SyncEventBus::new());
    let server_client = LoopbackClient::new(server.clone(), bus);
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    let task_id = Uuid::new_v4();

    push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Upsert,
                0,
                json!({"title": "t", "status": "todo"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await;
    push_via_loopback(
        &server_client,
        req(
            org,
            DEV_B,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Upsert,
                1,
                json!({"title": "t", "status": "done"}),
                user,
                DEV_B,
            )],
        ),
    )
    .await;
    let del_conflict = push_via_loopback(
        &server_client,
        req(
            org,
            DEV_A,
            vec![make_change(
                org,
                "task",
                task_id,
                SyncOp::Delete,
                1,
                json!({}),
                user,
                DEV_A,
            )],
        ),
    )
    .await
    .remove(0);
    let payload = expect_conflict(&del_conflict).clone();

    let diff = diff_for_ui(&server, payload.id).await.unwrap();
    let first = diff.fields.first().expect("delete diff field should be prepended");
    assert_eq!(first.field, "(delete)");
    assert_eq!(first.kind, "delete");

    let mut fields = Map::new();
    fields.insert("status".into(), json!("merged"));
    let err = resolve_conflict_scoped(
        &server,
        None,
        payload.id,
        org,
        Resolution::Merge {
            fields,
            note_body: None,
        },
        Some(user),
        DEV_A,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, KejianError::BadRequest(_)), "{err:?}");
}
