use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;
use kejian_ai::{McpServer, ToolRegistry};
use kejian_core::backend::KejianBackend;
use kejian_core::contracts::{RiskLevel, ToolContext};
use kejian_core::db_enums::Role;
use kejian_core::entities::tasks;
use kejian_core::enums::{NoteFormat, NoteVisibility, TaskStatus};
use kejian_notes::{NewNote, NotesService};
use kejian_sync::conflict::record_conflict;

#[tokio::test]
async fn mcp_initialize_ping_and_tools_list_matches_registry() {
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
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
    let specs = mcp.registry().specs();
    assert_eq!(tools.len(), specs.len());

    let listed_names: std::collections::BTreeSet<&str> = tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    let spec_names: std::collections::BTreeSet<&str> = specs.iter().map(|s| s.name).collect();
    assert_eq!(listed_names, spec_names);

    let read_n = specs.iter().filter(|s| s.risk == RiskLevel::Read).count();
    let low_n = specs.iter().filter(|s| s.risk == RiskLevel::WriteLow).count();
    let high_n = specs.iter().filter(|s| s.risk == RiskLevel::WriteHigh).count();
    assert_eq!(read_n + low_n + high_n, specs.len());
    assert!(read_n >= 10 && low_n >= 6 && high_n >= 7);
    for required in ["start_timer", "delete_task", "resolve_conflict"] {
        assert!(spec_names.contains(required), "missing core tool {required}");
    }
}

#[tokio::test]
async fn mcp_read_write_high_staging_forged_org_ignored_and_dag_guard() {
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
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
    let dep1_exec = kejian_ai::pending::approve_pending(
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
    let sched_exec = kejian_ai::pending::approve_pending(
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
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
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

#[tokio::test]
async fn mcp_docxml_append_update_and_get_are_lossless() {
    use kejian_notes::fdl_core::editor::core::{Pos, Selection};
    use kejian_notes::{looks_like_docxml, parse_docxml, RichEditorSession};

    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let db = backend.db().clone();
    let (alice, org_a) = backend
        .bootstrap_local_user("Alice", "alice@example.com", "pw123456")
        .await
        .expect("alice");

    // 构造含折叠标题与文字颜色的 DocxXML 笔记
    let mut sess = RichEditorSession::from_markdown("# 折叠节\n\n重点颜色内容\n", "MCP 无损笔记");
    let h1_id = sess.doc().blocks[0].id;
    let p_id = sess.doc().blocks[1].id;
    assert!(sess.toggle_fold(h1_id));
    sess.core_mut().sel = Selection {
        anchor: Pos::new(p_id, 0),
        head: Pos::new(p_id, sess.core().len_of(p_id)),
    };
    sess.set_text_color(Some("red"));
    let xml = sess.to_docxml();

    let notes_svc = NotesService::new(db.clone());
    let note = notes_svc
        .create_note(NewNote {
            organization_id: org_a.id,
            author_id: alice.id,
            visibility: NoteVisibility::Org,
            title: "MCP 无损笔记".into(),
            format: NoteFormat::Docxml,
            body: xml,
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some("dev-a".into()),
        })
        .await
        .expect("create docxml note");

    let mcp = McpServer::new(ToolRegistry::with_default_tools());
    let ctx_alice = ToolContext {
        organization_id: org_a.id,
        user_id: alice.id,
        db: db.clone(),
    };

    // 1. append_note 应保持 DocxXML 结构合法并无损保留已有折叠态与文字颜色
    let app_resp = mcp
        .handle_json_rpc(
            &ctx_alice,
            json!({
                "jsonrpc": "2.0",
                "id": 30,
                "method": "tools/call",
                "params": {
                    "name": "append_note",
                    "arguments": {
                        "note_id": note.id,
                        "text": "追加的新段落"
                    }
                }
            }),
        )
        .await
        .expect("append_note");
    assert_eq!(app_resp["result"]["isError"], false, "{app_resp:?}");
    let app_pending_id = uuid::Uuid::parse_str(
        app_resp["result"]["structuredContent"]["pending_action"]["id"]
            .as_str()
            .expect("append pending id"),
    )
    .expect("uuid");
    let app_exec = kejian_ai::pending::approve_pending(
        &db,
        None,
        org_a.id,
        alice.id,
        app_pending_id,
        "mcp-test",
    )
    .await
    .expect("approve append_note");
    assert_eq!(app_exec.action.status, "applied");
    let appended_note = notes_svc.get_note(org_a.id, note.id).await.unwrap();
    let appended_body = appended_note.body.as_str();
    assert!(looks_like_docxml(appended_body), "got: {appended_body}");
    let parsed = parse_docxml(appended_body).expect("valid docxml after append");
    assert!(parsed.blocks[0].folded, "fold state lost after append_note");
    assert!(
        parsed.blocks[1]
            .text
            .runs
            .iter()
            .any(|r| r.marks.text_color.as_ref().map(|c| c.0.as_str()) == Some("red")),
        "text color lost after append_note"
    );
    assert!(
        parsed.blocks.iter().any(|b| b.text.text.contains("追加的新段落")),
        "appended paragraph missing"
    );

    // 2. get_note 应返回可读的 body_markdown（无 <title> XML 标签）
    let get_resp = mcp
        .handle_json_rpc(
            &ctx_alice,
            json!({
                "jsonrpc": "2.0",
                "id": 31,
                "method": "tools/call",
                "params": {
                    "name": "get_note",
                    "arguments": { "note_id": note.id }
                }
            }),
        )
        .await
        .expect("get_note");
    assert_eq!(get_resp["result"]["isError"], false);
    let md_view = get_resp["result"]["structuredContent"]["body_markdown"]
        .as_str()
        .expect("body_markdown field missing on docxml note");
    assert!(!md_view.contains("<title"), "body_markdown leaked xml: {md_view}");
    assert!(md_view.contains("追加的新段落"));

    // 3. update_note 传入 Markdown 时，DocxXML 笔记应自动转回合法 DocxXML 且维持 format="docxml"
    let upd_resp = mcp
        .handle_json_rpc(
            &ctx_alice,
            json!({
                "jsonrpc": "2.0",
                "id": 32,
                "method": "tools/call",
                "params": {
                    "name": "update_note",
                    "arguments": {
                        "_confirmed": true,
                        "note_id": note.id,
                        "body": "# 更新后标题\n\n通过 MCP 写入 Markdown\n"
                    }
                }
            }),
        )
        .await
        .expect("update_note");
    assert_eq!(upd_resp["result"]["isError"], false);
    let upd_pending_id = uuid::Uuid::parse_str(
        upd_resp["result"]["structuredContent"]["pending_action"]["id"]
            .as_str()
            .expect("pending id"),
    )
    .expect("uuid");
    let upd_exec = kejian_ai::pending::approve_pending(
        &db,
        None,
        org_a.id,
        alice.id,
        upd_pending_id,
        "mcp-test",
    )
    .await
    .expect("approve update_note");
    assert_eq!(upd_exec.action.status, "applied");
    let after = notes_svc.get_note(org_a.id, note.id).await.unwrap();
    assert_eq!(after.format_enum(), NoteFormat::Docxml);
    assert!(parse_docxml(&after.body).is_ok());
}

#[tokio::test]
async fn mcp_gamification_tools_and_plan_approval_flow() {
    kejian_ai::crypto::init_ephemeral_master_key();
    let backend = KejianBackend::connect_memory().await.expect("memory db");
    let (alice, org) = backend
        .bootstrap_local_user("Alice", "alice-gam-mcp@example.com", "pw123456")
        .await
        .expect("alice");
    let ctx = ToolContext {
        organization_id: org.id,
        user_id: alice.id,
        db: backend.db().clone(),
    };
    let mcp = McpServer::new(ToolRegistry::with_default_tools())
        .with_auto_allow(["create_habit", "checkin_habit"]);
    let h_resp = mcp
        .handle_json_rpc(
            &ctx,
            json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": {
                    "name": "create_habit",
                    "arguments": { "title": "晨读古文", "kind": "positive", "cadence_rule": "daily", "difficulty": "normal" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(h_resp["result"]["isError"], false);
    let hid = h_resp["result"]["structuredContent"]["id"].as_str().unwrap().to_string();

    let ck_resp = mcp
        .handle_json_rpc(
            &ctx,
            json!({
                "jsonrpc": "2.0",
                "id": 101,
                "method": "tools/call",
                "params": {
                    "name": "checkin_habit",
                    "arguments": { "habit_id": hid, "direction": "pos" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(ck_resp["result"]["isError"], false);
    assert_eq!(ck_resp["result"]["structuredContent"]["profile"]["xp"], 14);

    // 2. plan_gamified_goals (WriteHigh -> pending_confirmation -> approve)
    let plan_resp = mcp
        .handle_json_rpc(
            &ctx,
            json!({
                "jsonrpc": "2.0",
                "id": 102,
                "method": "tools/call",
                "params": {
                    "name": "plan_gamified_goals",
                    "arguments": {
                        "goal_summary": "Rust 异步精进",
                        "tasks": [{ "title": "每日精读 Tokio", "recurrence_rule": "weekdays", "difficulty": "hard", "estimate_minutes": 45 }],
                        "habits": [{ "title": "记录学习简注", "kind": "positive", "cadence_rule": "daily", "difficulty": "easy" }],
                        "rewards": [{ "title": "品茗小憩", "description": "歇息一刻", "cost_coins": 20 }]
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(plan_resp["result"]["isError"], false);
    assert_eq!(plan_resp["result"]["structuredContent"]["status"], "pending_confirmation");
    let pid = uuid::Uuid::parse_str(
        plan_resp["result"]["structuredContent"]["pending_action"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let approved = kejian_ai::pending::approve_pending(
        backend.db(),
        None,
        org.id,
        alice.id,
        pid,
        "mcp-test",
    )
    .await
    .unwrap();
    assert_eq!(approved.action.status, "applied");
    let habits = backend.list_habits(org.id, alice.id, false).await.unwrap();
    assert_eq!(habits.len(), 2);
    let rewards = backend.list_rewards(org.id, alice.id, false).await.unwrap();
    assert_eq!(rewards.len(), 1);
}
