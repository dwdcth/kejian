use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use kejian_ai::contracts::{ChatRequest, UpsertProviderInput};
use kejian_ai::{
    AiService, ToolRegistry, approve_pending, reject_pending, upsert_provider,
};
use kejian_core::backend::KejianBackend;
use kejian_core::entities::{ai_pending_actions, audits, change_log};
use kejian_core::enums::TaskStatus;
use kejian_notes::NotesService;
use kejian_sync::SyncEventBus;
use tokio::net::TcpListener;

#[derive(Clone)]
struct MockState {
    replies: Arc<Mutex<VecDeque<Value>>>,
    seen_requests: Arc<Mutex<Vec<Value>>>,
}

async fn mock_chat_completions(
    State(state): State<MockState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.seen_requests.lock().expect("lock").push(body);
    let next = state
        .replies
        .lock()
        .expect("lock")
        .pop_front()
        .unwrap_or_else(|| {
            json!({
                "choices": [{
                    "message": { "role": "assistant", "content": "done" }
                }]
            })
        });
    Json(next)
}

async fn start_mock_server(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let state = MockState {
        replies: Arc::new(Mutex::new(VecDeque::from(replies))),
        seen_requests: seen.clone(),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), seen)
}

#[tokio::test]
async fn chat_executes_read_stages_write_high_and_handles_approve_reject() {
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let db = backend.db().clone();
    let (owner, org) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("owner");
    let task = backend
        .create_task(org.id, "Original Task", None, None, Some(60), TaskStatus::Todo, 1, None, None)
        .await
        .expect("task");

    let (base_url, seen) = start_mock_server(vec![
        // Turn 1: Read tool + WriteHigh tool.
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_read_1",
                            "type": "function",
                            "function": { "name": "list_tasks", "arguments": "{}" }
                        },
                        {
                            "id": "call_write_1",
                            "type": "function",
                            "function": {
                                "name": "update_task",
                                "arguments": serde_json::to_string(&json!({
                                    "task_id": task.id,
                                    "name": "Renamed By AI",
                                    "status": "doing"
                                })).expect("args")
                            }
                        }
                    ]
                }
            }]
        }),
        // Turn 2: Final assistant reply after observing tool outputs.
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "I listed your tasks and staged a rename awaiting confirmation."
                }
            }]
        }),
    ])
    .await;

    let provider = upsert_provider(
        &db,
        owner.id,
        UpsertProviderInput {
            id: None,
            organization_id: Some(org.id),
            name: "Mock".into(),
            base_url,
            model: "mock-1".into(),
            api_key: Some("sk-mock-key-123456".into()),
            enabled: true,
        },
        "test-dev",
    )
    .await
    .expect("provider");

    let bus = SyncEventBus::new();
    let registry = ToolRegistry::with_default_tools().with_device_id("test-dev");
    let svc = AiService::new();
    let resp = svc
        .chat(
            &db,
            Some(&bus),
            &registry,
            ChatRequest {
                organization_id: org.id,
                user_id: owner.id,
                session_id: None,
                provider_id: Some(provider.id),
                message: "Check tasks and rename Original Task".into(),
                auto_allow_tools: vec![],
            },
            "test-dev",
        )
        .await
        .expect("chat ok");

    assert_eq!(resp.executed_tools, vec!["list_tasks".to_string()]);
    assert_eq!(resp.pending_actions.len(), 1);
    assert_eq!(resp.pending_actions[0].tool_name, "update_task");
    assert_eq!(resp.pending_actions[0].status, "pending");

    // Verify synthetic pending_confirmation message reached the mock LLM on turn 2.
    let reqs = seen.lock().expect("lock").clone();
    assert_eq!(reqs.len(), 2);
    let turn2_msgs = reqs[1]["messages"].as_array().expect("messages");
    assert!(
        turn2_msgs
            .iter()
            .any(|m| m["role"] == "tool"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("pending_confirmation")))
    );

    // Task must remain unchanged before approval.
    let unchanged = backend
        .repos()
        .task_find_in_org(task.id, org.id)
        .await
        .expect("query")
        .expect("exists");
    assert_eq!(unchanged.name, "Original Task");
    assert_eq!(unchanged.status, "todo");

    // Approve applies the change, records audit + change_log, and blocks replay.
    let action_id = resp.pending_actions[0].id;
    let approved = approve_pending(&db, Some(&bus), org.id, owner.id, action_id, "test-dev")
        .await
        .expect("approve");
    assert_eq!(approved.action.status, "applied");

    let after = backend
        .repos()
        .task_find_in_org(task.id, org.id)
        .await
        .expect("query")
        .expect("exists");
    assert_eq!(after.name, "Renamed By AI");
    assert_eq!(after.status, "doing");

    assert!(approve_pending(&db, Some(&bus), org.id, owner.id, action_id, "test-dev").await.is_err());

    let audit_rows = audits::Entity::find()
        .filter(audits::Column::AuditableId.eq(action_id.to_string()))
        .all(&db)
        .await
        .expect("audits");
    assert!(!audit_rows.is_empty());

    let log_rows = change_log::Entity::find()
        .filter(change_log::Column::OrganizationId.eq(org.id))
        .all(&db)
        .await
        .expect("change_log");
    assert!(log_rows.iter().any(|r| r.entity_type == "ai_pending_action"));

    // Reject path leaves DB untouched.
    let (base_url_2, _) = start_mock_server(vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_del_1",
                        "type": "function",
                        "function": {
                            "name": "delete_task",
                            "arguments": serde_json::to_string(&json!({ "task_id": task.id })).expect("args")
                        }
                    }]
                }
            }]
        }),
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "Deletion staged." }
            }]
        }),
    ])
    .await;
    let p2 = upsert_provider(
        &db,
        owner.id,
        UpsertProviderInput {
            id: None,
            organization_id: Some(org.id),
            name: "Mock2".into(),
            base_url: base_url_2,
            model: "mock-2".into(),
            api_key: None,
            enabled: true,
        },
        "test-dev",
    )
    .await
    .expect("p2");
    let resp2 = svc
        .chat(
            &db,
            Some(&bus),
            &registry,
            ChatRequest {
                organization_id: org.id,
                user_id: owner.id,
                session_id: Some(resp.session_id),
                provider_id: Some(p2.id),
                message: "Delete the task".into(),
                auto_allow_tools: vec!["delete_task".into()], // WriteHigh MUST ignore allowlist!
            },
            "test-dev",
        )
        .await
        .expect("chat2");
    assert!(resp2.executed_tools.is_empty());
    assert_eq!(resp2.pending_actions.len(), 1);

    let rejected = reject_pending(
        &db,
        Some(&bus),
        org.id,
        owner.id,
        resp2.pending_actions[0].id,
        "test-dev",
    )
    .await
    .expect("reject");
    assert_eq!(rejected.status, "rejected");

    let still_alive = backend
        .repos()
        .task_find_in_org(task.id, org.id)
        .await
        .expect("query");
    assert!(still_alive.is_some(), "rejected delete_task must leave task intact");
}

#[tokio::test]
async fn allowlisted_write_low_executes_immediately_while_non_allowlisted_stages() {
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let db = backend.db().clone();
    let (owner, org) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("owner");

    let (base_url, _) = start_mock_server(vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_low_allow",
                            "type": "function",
                            "function": {
                                "name": "create_task",
                                "arguments": r#"{"name":"Auto Task","estimate_minutes":30}"#
                            }
                        },
                        {
                            "id": "call_low_stage",
                            "type": "function",
                            "function": {
                                "name": "create_note",
                                "arguments": r#"{"title":"Staged Note","body":"hello"}"#
                            }
                        }
                    ]
                }
            }]
        }),
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "Created task; note awaits confirmation." }
            }]
        }),
    ])
    .await;

    let provider = upsert_provider(
        &db,
        owner.id,
        UpsertProviderInput {
            id: None,
            organization_id: Some(org.id),
            name: "MockAllow".into(),
            base_url,
            model: "mock-allow".into(),
            api_key: None,
            enabled: true,
        },
        "test-dev",
    )
    .await
    .expect("provider");

    let registry = ToolRegistry::with_default_tools().with_device_id("test-dev");
    let svc = AiService::new();
    let resp = svc
        .chat(
            &db,
            None,
            &registry,
            ChatRequest {
                organization_id: org.id,
                user_id: owner.id,
                session_id: None,
                provider_id: Some(provider.id),
                message: "Create task and note".into(),
                auto_allow_tools: vec!["create_task".into()],
            },
            "test-dev",
        )
        .await
        .expect("chat ok");

    assert_eq!(resp.executed_tools, vec!["create_task".to_string()]);
    assert_eq!(resp.pending_actions.len(), 1);
    assert_eq!(resp.pending_actions[0].tool_name, "create_note");

    let (org_tasks, total) = backend
        .repos()
        .task_list_page(org.id, None, false, "all", None, None, 20, 0)
        .await
        .expect("list tasks");
    assert_eq!(total, 1);
    assert_eq!(org_tasks[0].name, "Auto Task");

    let notes_svc = NotesService::new(db.clone());
    assert!(
        notes_svc
            .list_notes(org.id, owner.id, true)
            .await
            .expect("notes")
            .is_empty(),
        "non-allowlisted WriteLow must not execute before confirmation"
    );

    let staged_rows = ai_pending_actions::Entity::find()
        .filter(ai_pending_actions::Column::OrganizationId.eq(org.id))
        .all(&db)
        .await
        .expect("pending rows");
    assert_eq!(staged_rows.len(), 1);
}
