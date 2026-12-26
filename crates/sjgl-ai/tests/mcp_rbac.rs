use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;
use sjgl_ai::{McpServer, ToolRegistry};
use sjgl_core::backend::SjglBackend;
use sjgl_core::contracts::{RiskLevel, ToolContext};
use sjgl_core::db_enums::Role;
use sjgl_core::entities::tasks;
use sjgl_core::enums::{NoteFormat, NoteVisibility, TaskStatus};
use sjgl_notes::{NewNote, NotesService};
use sjgl_sync::conflict::record_conflict;

#[tokio::test]
async fn mcp_initialize_ping_and_tools_list_has_23_tools() {
    sjgl_ai::crypto::init_ephemeral_master_key();
    let backend = SjglBackend::connect_memory().await.expect("memory db");
    let (owner, org) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("owner");
    let ctx = ToolContext {
        organization_id: org.id,
        user_id: owner.id,
        db: backend.db().clone(),
    };
    let mcp = McpServer::new(ToolRegistry::with_default_tools());

    let init = mcp
        .handle_json_rpc(
            &ctx,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await
        .expect("init response");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    assert!(
        mcp.handle_json_rpc(
            &ctx,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await
        .is_none()
    );

    let ping = mcp
        .handle_json_rpc(&ctx, json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
        .await
        .expect("ping");
    assert_eq!(ping["result"], json!({}));

    let list = mcp
        .handle_json_rpc(
            &ctx,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        )
        .await
        .expect("tools/list");
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 23);

    let specs = mcp.registry().specs();
    assert_eq!(
        specs.iter().filter(|s| s.risk == RiskLevel::Read).count(),
        10
    );
    assert_eq!(
        specs.iter().filter(|s| s.risk == RiskLevel::WriteLow).count(),
        6
    );
    assert_eq!(
        specs.iter().filter(|s| s.risk == RiskLevel::WriteHigh).count(),
        7
    );
}

#[tokio::test]
async fn mcp_read_write_high_staging_forged_org_ignored_and_dag_guard() {
    sjgl_ai::crypto::init_ephemeral_master_key();
    let backend = SjglBackend::connect_memory().await.expect("memory db");
    let (alice, org_a) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("alice");
    let (_bob, org_b) = backend
        .bootstrap_local_user("Bob", "bob@example.com", "pw123456")
        .await
        .expect("bob");

    let task_a1 = backend
        .create_task(org_a.id, "OrgA Task 1", None, None, Some(60), TaskStatus::Todo, 1, None, None)
        .await
        .expect("task_a1");
    let task_a2 = backend
        .create_task(org_a.id, "OrgA Task 2", None, None, Some(60), TaskStatus::Todo, 1, None, None)
        .await
        .expect("task_a2");
    let _task_b = backend
        .create_task(org_b.id, "OrgB Secret Task", None, None, Some(60), TaskStatus::Todo, 1, None, None)
        .await
        .expect("task_b");

    // Pin task_a1 so apply_schedule must never move it.
    let mut am: tasks::ActiveModel = task_a1.clone().into();
    am = am.reset_all();
    am.schedule_pinned = Set(true);
    let pinned_start = Utc::now();
    am.scheduled_start = Set(Some(pinned_start));
    am.update(backend.db()).await.expect("pin task_a1");

    let ctx_a = ToolContext {
        organization_id: org_a.id,
        user_id: alice.id,
        db: backend.db().clone(),
    };
    let mcp = McpServer::new(ToolRegistry::with_default_tools());

    // Forged organization_id pointing to org_b must be completely ignored.
    let read_resp = mcp
        .handle_json_rpc(
            &ctx_a,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "list_tasks",
                    "arguments": { "organization_id": org_b.id }
                }
            }),
        )
        .await
        .expect("read resp");
    assert_eq!(read_resp["result"]["isError"], false);
    let list_text = read_resp["result"]["content"][0]["text"].as_str().expect("text");
    assert!(list_text.contains("OrgA Task 1"));
    assert!(!list_text.contains("OrgB Secret Task"));

    // WriteHigh without _confirmed stages pending_action and leaves DB untouched.
    let write_resp = mcp
        .handle_json_rpc(
            &ctx_a,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "update_task",
                    "arguments": { "task_id": task_a2.id, "name": "Should Not Apply" }
                }
            }),
        )
        .await
        .expect("write resp");
    assert_eq!(
        write_resp["result"]["structuredContent"]["status"],
        "pending_confirmation"
    );
    assert_eq!(
        backend
            .repos()
            .task_find_in_org(task_a2.id, org_a.id)
            .await
            .expect("query")
            .expect("exists")
            .name,
        "OrgA Task 2"
    );

    // WriteHigh MUST ignore client-supplied _confirmed:true and always stage a pending_action.
    let dep1 = mcp
        .handle_json_rpc(
            &ctx_a,
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "add_dependency",
                    "arguments": {
                        "_confirmed": true,
                        "predecessor_id": task_a1.id,
                        "successor_id": task_a2.id
                    }
                }
            }),
        )
        .await
        .expect("dep1");
    assert_eq!(dep1["result"]["isError"], false);
    assert_eq!(
        dep1["result"]["structuredContent"]["status"],
        "pending_confirmation",
        "client _confirmed:true must never bypass WriteHigh confirmation"
    );
    let dep1_pending_id = uuid::Uuid::parse_str(
        dep1["result"]["structuredContent"]["pending_action"]["id"]
            .as_str()
            .expect("pending id"),
    )
    .expect("uuid");
    let dep1_exec = sjgl_ai::pending::approve_pending(
        &ctx_a.db,
        None,
        ctx_a.organization_id,
        ctx_a.user_id,
        dep1_pending_id,
        "mcp-test",
    )
    .await
    .expect("approve dep1");
    assert_eq!(dep1_exec.action.status, "applied");

    // DAG cycle check on add_dependency rejects cyclic edge before even staging.
    let dep_cycle = mcp
        .handle_json_rpc(
            &ctx_a,
            json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "tools/call",
                "params": {
                    "name": "add_dependency",
                    "arguments": {
                        "_confirmed": true,
                        "predecessor_id": task_a2.id,
                        "successor_id": task_a1.id
                    }
                }
            }),
        )
        .await
        .expect("dep cycle");
    assert_eq!(dep_cycle["result"]["isError"], true);
    assert!(
        dep_cycle["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("成环"))
    );

    // apply_schedule also ignores _confirmed:true, stages pending, and protects schedule_pinned on approve.
    let sched_resp = mcp
        .handle_json_rpc(
            &ctx_a,
            json!({
                "jsonrpc": "2.0",
                "id": 14,
                "method": "tools/call",
                "params": {
                    "name": "apply_schedule",
                    "arguments": { "_confirmed": true }
                }
            }),
        )
        .await
        .expect("sched resp");
    assert_eq!(sched_resp["result"]["isError"], false);
    assert_eq!(
        sched_resp["result"]["structuredContent"]["status"],
        "pending_confirmation"
    );
    let sched_pending_id = uuid::Uuid::parse_str(
        sched_resp["result"]["structuredContent"]["pending_action"]["id"]
            .as_str()
            .expect("sched pending id"),
    )
    .expect("uuid");
    let sched_exec = sjgl_ai::pending::approve_pending(
        &ctx_a.db,
        None,
        ctx_a.organization_id,
        ctx_a.user_id,
        sched_pending_id,
        "mcp-test",
    )
    .await
    .expect("approve apply_schedule");
    assert_eq!(sched_exec.action.status, "applied");
    let after_pin = backend
        .repos()
        .task_find_in_org(task_a1.id, org_a.id)
        .await
        .expect("query")
        .expect("exists");
    assert!(after_pin.schedule_pinned);
    assert_eq!(after_pin.scheduled_start, Some(pinned_start));
}

#[tokio::test]
async fn mcp_private_note_and_non_member_rbac() {
    sjgl_ai::crypto::init_ephemeral_master_key();
    let backend = SjglBackend::connect_memory().await.expect("memory db");
    let db = backend.db().clone();
    let (alice, org_a) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("alice");
    let bob = backend
        .repos()
        .register_user("Bob", "bob@example.com", "pw123456", "UTC", "monday", true)
        .await
        .expect("bob");
    backend
        .repos()
        .add_member(&bob, org_a.id, Role::Employee)
        .await
        .expect("bob member");
    let eve = backend
        .repos()
        .register_user("Eve", "eve@example.com", "pw123456", "UTC", "monday", true)
        .await
        .expect("eve");

    let notes_svc = NotesService::new(db.clone());
    let private_note = notes_svc
        .create_note(NewNote {
            organization_id: org_a.id,
            author_id: alice.id,
            visibility: NoteVisibility::Private,
            title: "Alice Private Diary".into(),
            format: NoteFormat::Markdown,
            body: "Top secret diary body".into(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some("dev-a".into()),
        })
        .await
        .expect("private note");

    let conflict = record_conflict(
        &db,
        org_a.id,
        "note",
        private_note.id,
        Some(&json!({ "visibility": "private", "author_id": alice.id, "body": "v0" })),
        &json!({ "visibility": "private", "author_id": alice.id, "body": "local" }),
        &json!({ "visibility": "private", "author_id": alice.id, "body": "remote" }),
        vec!["body".into()],
    )
    .await
    .expect("conflict");

    let mcp = McpServer::new(ToolRegistry::with_default_tools());
    let ctx_bob = ToolContext {
        organization_id: org_a.id,
        user_id: bob.id,
        db: db.clone(),
    };

    // Bob gets Forbidden on get_note for Alice's private note.
    let get_resp = mcp
        .handle_json_rpc(
            &ctx_bob,
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "get_note",
                    "arguments": { "note_id": private_note.id }
                }
            }),
        )
        .await
        .expect("get_note");
    assert_eq!(get_resp["result"]["isError"], true);
    assert_eq!(get_resp["result"]["structuredContent"]["http_status"], 403);

    // Bob does not see Alice's private note in search_notes.
    let search_resp = mcp
        .handle_json_rpc(
            &ctx_bob,
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "search_notes",
                    "arguments": { "query": "Diary" }
                }
            }),
        )
        .await
        .expect("search");
    assert!(
        search_resp["result"]["structuredContent"]["notes"]
            .as_array()
            .expect("notes")
            .is_empty()
    );

    // Bob cannot see or resolve Alice's private note conflict.
    let conflicts_resp = mcp
        .handle_json_rpc(
            &ctx_bob,
            json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": { "name": "list_sync_conflicts", "arguments": {} }
            }),
        )
        .await
        .expect("conflicts");
    assert!(
        conflicts_resp["result"]["structuredContent"]["conflicts"]
            .as_array()
            .expect("conflicts")
            .is_empty()
    );

    let resolve_resp = mcp
        .handle_json_rpc(
            &ctx_bob,
            json!({
                "jsonrpc": "2.0",
                "id": 23,
                "method": "tools/call",
                "params": {
                    "name": "resolve_conflict",
                    "arguments": {
                        "_confirmed": true,
                        "conflict_id": conflict.id,
                        "kind": "keep_local"
                    }
                }
            }),
        )
        .await
        .expect("resolve");
    assert_eq!(resolve_resp["result"]["isError"], true);
    assert_eq!(
        resolve_resp["result"]["structuredContent"]["http_status"],
        403
    );

    // Non-member Eve is rejected on both tools/list and tools/call.
    let ctx_eve = ToolContext {
        organization_id: org_a.id,
        user_id: eve.id,
        db,
    };
    let eve_list = mcp
        .handle_json_rpc(
            &ctx_eve,
            json!({ "jsonrpc": "2.0", "id": 24, "method": "tools/list" }),
        )
        .await
        .expect("eve list");
    assert_eq!(eve_list["error"]["code"], -32003);

    let eve_call = mcp
        .handle_json_rpc(
            &ctx_eve,
            json!({
                "jsonrpc": "2.0",
                "id": 25,
                "method": "tools/call",
                "params": { "name": "list_orgs", "arguments": {} }
            }),
        )
        .await
        .expect("eve call");
    assert_eq!(eve_call["error"]["code"], -32003);
}
