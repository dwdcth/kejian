//! `kejian-server` 集成与安全回归测试套件。
//!
//! 全部使用 `sqlite::memory:` 与 `std::env::temp_dir()` 隔离目录，绝不触碰真实 `~`。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use futures_util::StreamExt;
use sea_orm::DatabaseConnection;
use serde_json::{Value, json};
use kejian_core::db_enums::Role;
use kejian_core::entities::{organizations, users};
use kejian_core::repository::{LocalizationDefaults, Repositories};
use kejian_core::storage::{Storage, StorageDisk};
use kejian_core::{ChangeRecord, PushRequest, SyncEvent, SyncOp, TaskStatus};
use kejian_sync::{NewChange, SyncEventBus};
use tower::ServiceExt;
use uuid::Uuid;

use kejian_server::{ServerState, build_router};

struct TestApp {
    state: ServerState,
    storage_dir: PathBuf,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
    }
}

async fn setup_app() -> TestApp {
    kejian_ai::crypto::init_ephemeral_master_key();
    let db: DatabaseConnection = kejian_core::backend::KejianBackend::connect_memory()
        .await
        .expect("connect memory db")
        .db()
        .clone();

    let storage_dir = std::env::temp_dir().join(format!("kejian-srv-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(storage_dir.join("public")).unwrap();
    std::fs::create_dir_all(storage_dir.join("private")).unwrap();
    let storage = Arc::new(Storage {
        local_disk: StorageDisk::Local {
            root: storage_dir.clone(),
        },
        public_disk: StorageDisk::Local {
            root: storage_dir.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: storage_dir.join("private"),
        },
    });
    let bus = Arc::new(SyncEventBus::new());
    let state = ServerState::new(db, bus, storage, "test-server");
    TestApp { state, storage_dir }
}

async fn create_user_with_token(
    db: &DatabaseConnection,
    name: &str,
    email: &str,
) -> (users::Model, organizations::Model, String) {
    let repos = Repositories { db };
    let user = repos
        .register_user(name, email, "secret123", "UTC", "monday", true)
        .await
        .expect("register user");
    let token = repos.issue_token(&user, "test-token").await.expect("issue token");
    let org_id = user.current_team_id.expect("personal org");
    let org = repos.find_organization(org_id).await.expect("find org");
    (user, org, token)
}

async fn body_text(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn accept_content_negotiation_and_vary_header() {
    let app_ctx = setup_app().await;
    let app = build_router(app_ctx.state.clone());

    // 1. 浏览器 Accept: text/html → HTML + Vary: Accept
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(
                    header::ACCEPT,
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get(header::VARY).unwrap(), "Accept");
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(ct.starts_with("text/html"), "ct={ct}");

    // 2. ?format=json 强制 JSON + Vary: Accept
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/?format=json")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get(header::VARY).unwrap(), "Accept");
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(ct.starts_with("application/json"), "ct={ct}");

    // 3. curl Accept: */* 与 q 值偏好 JSON → JSON
    for accept in ["*/*", "application/json, text/html;q=0.5", "text/html;q=0"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ACCEPT, accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get(header::VARY).unwrap(), "Accept");
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.starts_with("application/json"), "accept={accept}, ct={ct}");
    }

    // 4. /api 恒 JSON，/web 恒 HTML
    let resp_api = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp_api
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );

    let resp_web = app
        .oneshot(
            Request::builder()
                .uri("/web")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp_web
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
}

#[tokio::test]
async fn xss_escaped_and_d13_anchor_hidden_with_pills() {
    let app_ctx = setup_app().await;
    let (user, org, token) =
        create_user_with_token(&app_ctx.state.db, "Alice", "alice@example.com").await;

    let backend = kejian_core::backend::KejianBackend::new(app_ctx.state.db.clone(), "test-srv");
    let _ = backend
        .create_task(
            org.id,
            "<script>alert(1)</script><img onerror=alert(2) src=x>",
            None,
            None,
            Some(30),
            TaskStatus::Todo,
            0,
            None,
            None,
        )
        .await
        .unwrap();

    let svc = kejian_notes::NotesService::new(app_ctx.state.db.clone());
    let note = svc
        .create_note(kejian_notes::NewNote {
            organization_id: org.id,
            author_id: user.id,
            visibility: kejian_core::NoteVisibility::Org,
            title: "XSS <script>bad()</script>".into(),
            format: kejian_core::NoteFormat::Markdown,
            body: "# 标题\n\n<script>alert(9)</script>\n\n[click](javascript:alert(3))\n\n- [ ] 写单测 30m ^t_abcd1234\n- @time 09:00-10:00 评审 ^e_11223344".into(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: Vec::new(),
            auto_extract_tasks: true,
            device_id: Some("test-srv".into()),
        })
        .await
        .unwrap();

    let app = build_router(app_ctx.state.clone());

    // 任务页面：XSS 原文被转义，不得出现未转义 <script>
    let tasks_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/web/tasks")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tasks_resp.status(), StatusCode::OK);
    let tasks_html = body_text(tasks_resp).await;
    assert!(!tasks_html.contains("<script>alert(1)</script>"));
    assert!(tasks_html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!tasks_html.contains("<img onerror="));

    // 笔记预览：白名单安全检查 + D13 锚点隐藏 + 胶囊渲染
    let preview = kejian_server::views::notes::render_safe_note_preview(&note.body, &note.title);
    kejian_notes::sanitize::assert_no_active_payload(preview.as_str()).expect("safe preview html");
    assert!(!preview.as_str().contains("^t_abcd1234"));
    assert!(!preview.as_str().contains("^e_11223344"));
    assert!(!preview.as_str().to_ascii_lowercase().contains("href=\"javascript:"));
    assert!(!preview.as_str().to_ascii_lowercase().contains("href='javascript:"));
    assert!(!preview.as_str().to_ascii_lowercase().contains("<script"));

    let notes_resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/web/notes?selected={}", note.id))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notes_resp.status(), StatusCode::OK);
    let notes_html = body_text(notes_resp).await;
    assert!(!notes_html.contains("<script>bad()</script>"));
    assert!(notes_html.contains("▶ 为当前笔记开表"));
    assert!(notes_html.contains("@time 1h"));
    assert!(notes_html.contains("d13-controls"));
}

#[tokio::test]
async fn zero_external_cdn_urls_in_embedded_assets_and_html() {
    let app_ctx = setup_app().await;
    let (_, _, token) =
        create_user_with_token(&app_ctx.state.db, "Bob", "bob@example.com").await;

    let app = build_router(app_ctx.state.clone());
    let login_resp = app
        .clone()
        .oneshot(Request::builder().uri("/web").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let login_html = body_text(login_resp).await;

    let ws_resp = app
        .oneshot(
            Request::builder()
                .uri("/web/timeline")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ws_html = body_text(ws_resp).await;

    // 仅允许 SVG xmlns 命名空间 http://www.w3.org/2000/svg
    let check_no_external_urls = |label: &str, text: &str| {
        let cleaned = text.replace("http://www.w3.org/2000/svg", "");
        assert!(
            !cleaned.contains("https://") && !cleaned.contains("http://"),
            "{label} contains external URL"
        );
    };

    check_no_external_urls("app.css", kejian_server::web::APP_CSS);
    check_no_external_urls("app.js", kejian_server::web::APP_JS);
    check_no_external_urls("editor.js", kejian_server::web::EDITOR_JS);
    check_no_external_urls("favicon.svg", kejian_server::web::FAVICON_SVG);
    check_no_external_urls("login_html", &login_html);
    check_no_external_urls("workspace_html", &ws_html);
}

#[tokio::test]
async fn sync_pull_ignores_forged_user_id_and_requires_auth() {
    let app_ctx = setup_app().await;
    let (alice, org, alice_token) =
        create_user_with_token(&app_ctx.state.db, "Alice", "alice2@example.com").await;
    let (bob, _, bob_token) =
        create_user_with_token(&app_ctx.state.db, "Bob", "bob2@example.com").await;
    Repositories { db: &app_ctx.state.db }
        .add_member(&bob, org.id, Role::Employee)
        .await
        .unwrap();

    // Alice 写入一条私密笔记变更
    let private_payload = json!({
        "title": "Alice Secret",
        "body": "top-secret-body",
        "visibility": "private",
        "author_id": alice.id,
    });
    let _ = kejian_sync::change_log::append_change(
        &app_ctx.state.db,
        None,
        NewChange {
            organization_id: org.id,
            entity_type: "note",
            entity_id: Uuid::new_v4(),
            op: SyncOp::Upsert,
            version: 1,
            device_id: "alice-dev",
            actor_user_id: Some(alice.id),
            payload: &private_payload,
        },
    )
    .await
    .unwrap();

    let app = build_router(app_ctx.state.clone());

    // 未认证 → 401（即使带 ?user_id=<alice>）
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/sync/pull?org_id={}&since_seq=0&user_id={}",
                    org.id, alice.id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Bob 伪造 ?user_id=<alice> → 仍不能拉取 Alice 私密笔记
    let bob_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/sync/pull?org_id={}&since_seq=0&user_id={}",
                    org.id, alice.id
                ))
                .header(header::AUTHORIZATION, format!("Bearer {bob_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_resp.status(), StatusCode::OK);
    let bob_body = body_text(bob_resp).await;
    assert!(!bob_body.contains("top-secret-body"));

    // Alice 自己可拉取
    let alice_resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/sync/pull?org_id={}&since_seq=0", org.id))
                .header(header::AUTHORIZATION, format!("Bearer {alice_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_resp.status(), StatusCode::OK);
    let alice_body = body_text(alice_resp).await;
    assert!(alice_body.contains("top-secret-body"));
}

#[tokio::test]
async fn cross_org_conflict_resolve_is_rejected() {
    let app_ctx = setup_app().await;
    let (_, org_a, _tok_a) =
        create_user_with_token(&app_ctx.state.db, "UserA", "a@example.com").await;
    let (_, org_b, tok_b) =
        create_user_with_token(&app_ctx.state.db, "UserB", "b@example.com").await;
    assert_ne!(org_a.id, org_b.id);

    let conflict = kejian_sync::record_conflict(
        &app_ctx.state.db,
        org_a.id,
        "task",
        Uuid::new_v4(),
        Some(&json!({"name": "base"})),
        &json!({"name": "local"}),
        &json!({"name": "remote"}),
        vec!["name".into()],
    )
    .await
    .unwrap();

    let app = build_router(app_ctx.state.clone());

    // UserB 未显式传 org_id（默认用自己的 org_b）→ 404 NotFound
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/sync/conflicts/{}/resolve", conflict.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"kind":"keep_local"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::NOT_FOUND);

    // UserB 显式伪造 org_a → 403 Forbidden
    let r2 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/sync/conflicts/{}/resolve", conflict.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"organization_id": org_a.id, "kind": "keep_local"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn storage_rejects_traversal_and_symlinks() {
    let app_ctx = setup_app().await;
    let (_, _, token) =
        create_user_with_token(&app_ctx.state.db, "Sec", "sec@example.com").await;

    // 正常文件可读
    std::fs::write(app_ctx.storage_dir.join("ok.txt"), b"hello-safe").unwrap();

    // Unix 符号链接（活链接 + 悬空链接）
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(
            "/etc/hostname",
            app_ctx.storage_dir.join("live-link.txt"),
        );
        let _ = std::os::unix::fs::symlink(
            "/tmp/definitely-missing-kejian-target",
            app_ctx.storage_dir.join("dangling-link.txt"),
        );
    }

    let app = build_router(app_ctx.state.clone());

    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/storage/local/ok.txt")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(body_text(ok_resp).await, "hello-safe");

    // 路径穿越被拒
    let trav = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/storage/local/../../etc/passwd")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!trav.status().is_success());

    // 符号链接与悬空符号链接均返回 403
    #[cfg(unix)]
    for name in ["live-link.txt", "dangling-link.txt"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/storage/local/{name}"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "name={name}");
    }
}

#[tokio::test]
async fn import_body_limit_allows_over_2mib() {
    let app_ctx = setup_app().await;
    let (_, org, token) =
        create_user_with_token(&app_ctx.state.db, "Imp", "imp@example.com").await;

    let app = build_router(app_ctx.state.clone());
    // 2.5 MiB 请求体：若未放宽默认 2 MiB 限制会返回 413 PAYLOAD_TOO_LARGE
    let big_body = vec![b'a'; 2 * 1024 * 1024 + 512 * 1024];
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/import?organization_id={}&kind=generic_projects&dry_run=true",
                    org.id
                ))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(big_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "DefaultBodyLimit must allow >2 MiB"
    );
}

#[tokio::test]
async fn sse_streams_authorized_org_events_only() {
    let app_ctx = setup_app().await;
    let (_, org_a, tok_a) =
        create_user_with_token(&app_ctx.state.db, "SseA", "ssea@example.com").await;
    let (_, org_b, _) =
        create_user_with_token(&app_ctx.state.db, "SseB", "sseb@example.com").await;

    let app = build_router(app_ctx.state.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/events")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let bus = app_ctx.state.bus.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        // 先广播未授权 org_b（必须被过滤）
        bus.publish(SyncEvent {
            organization_id: org_b.id,
            seq: 99,
            entity_type: "task".into(),
            entity_id: Uuid::new_v4(),
            op: SyncOp::Upsert,
        });
        // 再广播授权 org_a（必须送达）
        bus.publish(SyncEvent {
            organization_id: org_a.id,
            seq: 100,
            entity_type: "note".into(),
            entity_id: Uuid::new_v4(),
            op: SyncOp::Upsert,
        });
    });

    let mut stream = resp.into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("sse timeout")
        .expect("sse stream ended")
        .expect("sse chunk err");
    let text = String::from_utf8_lossy(&chunk);
    assert!(text.contains(&org_a.id.to_string()), "chunk={text}");
    assert!(!text.contains(&org_b.id.to_string()), "leaked org_b: {text}");
}

#[tokio::test]
async fn mcp_http_contract_and_rbac() {
    let app_ctx = setup_app().await;
    let (user_a, org_a, tok_a) =
        create_user_with_token(&app_ctx.state.db, "McpA", "mcpa@example.com").await;
    let org_b = Repositories { db: &app_ctx.state.db }
        .create_organization("Other", &user_a, false, None, &LocalizationDefaults::default())
        .await
        .unwrap();
    let _ = org_b;
    let (_, org_foreign, _) =
        create_user_with_token(&app_ctx.state.db, "Foreign", "foreign@example.com").await;

    let app = build_router(app_ctx.state.clone());

    // 1. 无 Bearer token → 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. tools/list 成功
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value = serde_json::from_str(&body_text(list_resp).await).unwrap();
    assert_eq!(list_json["result"]["tools"].as_array().unwrap().len(), 30);

    // 3. WriteHigh 工具 delete_task 被拦截成 pending_confirmation（先建真实任务）
    let task_a = kejian_core::backend::KejianBackend::new(app_ctx.state.db.clone(), "srv-test")
        .create_task(org_a.id, "ToDelete", None, None, None, TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let call_high = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {
                            "name": "delete_task",
                            "arguments": {
                                "organization_id": org_a.id,
                                "task_id": task_a.id,
                            }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let high_json: Value = serde_json::from_str(&body_text(call_high).await).unwrap();
    assert_eq!(high_json["result"]["isError"], false, "unexpected: {high_json}");
    assert_eq!(
        high_json["result"]["structuredContent"]["status"],
        "pending_confirmation",
        "unexpected: {high_json}"
    );

    // 4. 跨组织调用被 RBAC 拒绝
    let call_cross = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "tools/call",
                        "params": {
                            "name": "list_tasks",
                            "arguments": { "organization_id": org_foreign.id }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let cross_json: Value = serde_json::from_str(&body_text(call_cross).await).unwrap();
    assert!(cross_json.get("error").is_some(), "expected RBAC error: {cross_json}");

    // 5. PushRequest type import sanity check
    let _req = PushRequest {
        device_id: "d".into(),
        organization_id: org_a.id,
        changes: vec![ChangeRecord {
            seq: 0,
            organization_id: org_a.id,
            entity_type: "task".into(),
            entity_id: Uuid::new_v4(),
            op: SyncOp::Upsert,
            version: 0,
            changed_at: chrono::Utc::now(),
            device_id: "d".into(),
            actor_user_id: Some(user_a.id),
            payload_json: json!({"name": "t"}),
        }],
    };
}

#[tokio::test]
async fn api_token_never_echoed_and_revoked_by_id() {
    let app_ctx = setup_app().await;
    let (_, _, seed_tok) =
        create_user_with_token(&app_ctx.state.db, "Alice", "tok-alice@example.com").await;
    let app = build_router(app_ctx.state.clone());

    // 1. 签发 PAT，响应返回独立 id 与一次性 access_token
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {seed_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "ci-bot" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);
    let created: Value = serde_json::from_str(&body_text(create_resp).await).unwrap();
    let token_id = created["id"].as_str().expect("token id").to_string();
    let raw_token = created["access_token"].as_str().expect("access_token").to_string();
    assert_ne!(token_id, raw_token);

    // 2. 新令牌可正常鉴权
    let me_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {raw_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(me_ok.status(), StatusCode::OK);
    let list_body = body_text(me_ok).await;
    assert!(!list_body.contains(&raw_token), "list leaked raw token: {list_body}");
    assert!(list_body.contains(&token_id));

    // 3. Web 设置页也不得回显明文令牌或把明文放进吊销 URL
    let settings_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/web/settings")
                .header(header::AUTHORIZATION, format!("Bearer {seed_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(settings_resp.status(), StatusCode::OK);
    let settings_html = body_text(settings_resp).await;
    assert!(!settings_html.contains(&raw_token), "settings leaked raw token");
    assert!(settings_html.contains(&format!("/web/tokens/{token_id}/revoke")));

    // 4. token_id 绝不能当作 Bearer 凭证使用
    let id_as_bearer = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {token_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(id_as_bearer.status(), StatusCode::UNAUTHORIZED);

    // 5. 按公开 id 吊销后，原令牌立即返回 401
    let revoke_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/auth/tokens/{token_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {seed_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), StatusCode::OK);

    let after_revoke = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {raw_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sync_and_web_timer_enforce_own_rbac() {
    let app_ctx = setup_app().await;
    let repos = Repositories {
        db: &app_ctx.state.db,
    };
    let (alice, org, tok_alice) =
        create_user_with_token(&app_ctx.state.db, "Alice", "own-alice@example.com").await;
    let bob = repos
        .register_user("Bob", "own-bob@example.com", "secret123", "UTC", "monday", true)
        .await
        .unwrap();
    let _bob_member = repos
        .add_member(&bob, org.id, Role::Employee)
        .await
        .unwrap();
    // 让 Bob 的 active org 指向 Alice 所在组织（验证同组织 Employee 隔离）
    {
        use sea_orm::{ActiveModelTrait, Set};
        let mut am: users::ActiveModel = bob.clone().into();
        am = am.reset_all();
        am.current_team_id = Set(Some(org.id));
        am.update(&app_ctx.state.db).await.unwrap();
    }
    let tok_bob = repos.issue_token(&bob, "bob-tok").await.unwrap();
    let app = build_router(app_ctx.state.clone());

    // 1. Alice 通过 sync push 创建自己的 time_entry
    let entry_id = Uuid::new_v4();
    let push_alice = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sync/push")
                .header(header::AUTHORIZATION, format!("Bearer {tok_alice}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&PushRequest {
                        device_id: "alice-dev".into(),
                        organization_id: org.id,
                        changes: vec![ChangeRecord {
                            seq: 0,
                            organization_id: org.id,
                            entity_type: "time_entry".into(),
                            entity_id: entry_id,
                            op: SyncOp::Upsert,
                            version: 0,
                            changed_at: chrono::Utc::now(),
                            device_id: "alice-dev".into(),
                            actor_user_id: Some(alice.id),
                            payload_json: json!({
                                "description": "Alice secret work",
                                "user_id": alice.id,
                                "start": chrono::Utc::now().to_rfc3339(),
                                "billable": true
                            }),
                        }],
                    })
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(push_alice.status(), StatusCode::OK);
    let push_a_json: Value = serde_json::from_str(&body_text(push_alice).await).unwrap();
    assert_eq!(push_a_json["outcomes"][0]["result"]["kind"], "applied", "{push_a_json}");

    // 2. Bob（Employee）尝试篡改或删除 Alice 的 time_entry → 必须 Rejected
    for op in [SyncOp::Upsert, SyncOp::Delete] {
        let push_bob = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/sync/push")
                    .header(header::AUTHORIZATION, format!("Bearer {tok_bob}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_string(&PushRequest {
                            device_id: "bob-dev".into(),
                            organization_id: org.id,
                            changes: vec![ChangeRecord {
                                seq: 0,
                                organization_id: org.id,
                                entity_type: "time_entry".into(),
                                entity_id: entry_id,
                                op,
                                version: 1,
                                changed_at: chrono::Utc::now(),
                                device_id: "bob-dev".into(),
                                actor_user_id: Some(bob.id),
                                payload_json: json!({
                                    "description": "Tampered by Bob",
                                    "user_id": alice.id
                                }),
                            }],
                        })
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(push_bob.status(), StatusCode::OK);
        let j: Value = serde_json::from_str(&body_text(push_bob).await).unwrap();
        assert_eq!(
            j["outcomes"][0]["result"]["kind"],
            "rejected",
            "expected rejected for op={op:?}, got {j}"
        );
    }

    // 3. Bob（无 time-entries:view:all）pull 不得看到 Alice 的 time_entry
    let pull_bob = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/sync/pull?organization_id={}&since_seq=0", org.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_bob}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pull_bob.status(), StatusCode::OK);
    let pull_j: Value = serde_json::from_str(&body_text(pull_bob).await).unwrap();
    let changes = pull_j["changes"].as_array().expect("changes array");
    assert!(
        changes.iter().all(|c| c["entity_id"].as_str() != Some(&entry_id.to_string())),
        "employee pull leaked another member's time_entry: {pull_j}"
    );

    // 4. Bob 通过 POST /web/timers/{id}/stop 停止 Alice 运行中计时器 → 403
    let backend = kejian_core::backend::KejianBackend::new(app_ctx.state.db.clone(), "srv");
    let alice_member = repos
        .memberships_of_user(alice.id)
        .await
        .unwrap()
        .into_iter()
        .find(|(_, o)| o.id == org.id)
        .expect("alice membership")
        .0;
    let running = backend
        .start_timer(org.id, alice.id, alice_member.id, None, None, "Alice running", chrono::Utc::now(), vec![])
        .await
        .unwrap();
    let stop_bob = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/web/timers/{}/stop", running.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_bob}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stop_bob.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn csrf_blocks_cross_origin_cookie_post_and_allows_same_origin_or_bearer() {
    let app_ctx = setup_app().await;
    let (user, _, token) =
        create_user_with_token(&app_ctx.state.db, "Csrf", "csrf@example.com").await;
    let sid = kejian_server::auth_mw::create_db_session(
        &app_ctx.state.db,
        user.id,
        &axum::http::HeaderMap::new(),
    )
    .await
    .unwrap();
    let cookie = format!("{}={sid}", kejian_server::auth_mw::SESSION_COOKIE_NAME);
    let app = build_router(app_ctx.state.clone());

    // 1. Cookie POST + 跨站 Origin → 403
    let blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::COOKIE, &cookie)
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "https://evil.test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "evil" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);

    // 1b. Cookie POST 缺少 Origin/Referer/Sec-Fetch-Site → 403
    let missing_hdrs = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::COOKIE, &cookie)
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "missing" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_hdrs.status(), StatusCode::FORBIDDEN);

    // 1c. sync router Cookie POST + 跨站 Origin → 403
    let sync_blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sync/push")
                .header(header::COOKIE, &cookie)
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "https://evil.test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sync_blocked.status(), StatusCode::FORBIDDEN);

    // 2. Cookie POST + 同源 Origin → 200
    let same_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::COOKIE, &cookie)
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "http://127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "ok-same" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(same_origin.status(), StatusCode::OK);

    // 3. Bearer POST（即使带跨站 Origin）→ 200（浏览器不会自动附带 Bearer）
    let bearer_ok = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "https://cli.local")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "ok-bearer" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bearer_ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn rest_fk_validation_and_2fa_reauth() {
    let app_ctx = setup_app().await;
    let (_, org_a, tok_a) =
        create_user_with_token(&app_ctx.state.db, "FkA", "fka@example.com").await;
    let (user_b, org_b, _) =
        create_user_with_token(&app_ctx.state.db, "FkB", "fkb@example.com").await;

    let repos = Repositories {
        db: &app_ctx.state.db,
    };
    let member_b = repos
        .memberships_of_user(user_b.id)
        .await
        .unwrap()
        .into_iter()
        .find(|(_, o)| o.id == org_b.id)
        .unwrap()
        .0;
    let backend = kejian_core::backend::KejianBackend::new(app_ctx.state.db.clone(), "srv");
    let task_a = backend
        .create_task(org_a.id, "Task A", None, None, Some(30), TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let task_b = backend
        .create_task(org_b.id, "Task B", None, None, Some(30), TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();

    let app = build_router(app_ctx.state.clone());

    // 1. 跨组织 assignee_id → 400
    let bad_assignee = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/tasks", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "Bad", "assignee_id": member_b.id }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_assignee.status(), StatusCode::BAD_REQUEST);

    // 2. 跨组织 parent_id → 400
    let bad_parent = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/tasks", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "BadP", "parent_id": task_b.id }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_parent.status(), StatusCode::BAD_REQUEST);

    // 3. 跨组织 deps_create → 400
    let bad_dep = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/task-dependencies", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "predecessor_type": "task",
                        "predecessor_id": task_a.id,
                        "successor_type": "task",
                        "successor_id": task_b.id
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_dep.status(), StatusCode::BAD_REQUEST);

    // 4. 已启用 2FA：无密码/TOTP 停用返回 403，传正确密码停用返回 200
    let enable_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/2fa/enable")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(enable_resp.status(), StatusCode::OK);
    let en_json: Value = serde_json::from_str(&body_text(enable_resp).await).unwrap();
    let secret = en_json["secret"].as_str().expect("totp secret");
    let code = kejian_core::twofactor::totp(secret, chrono::Utc::now().timestamp() as u64);

    let confirm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/2fa/confirm")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "code": code }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(confirm_resp.status(), StatusCode::OK);

    let disable_no_reauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/auth/2fa")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disable_no_reauth.status(), StatusCode::FORBIDDEN);

    let disable_ok = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/auth/2fa")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "password": "secret123" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disable_ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn settings_allowlist_rejects_write_high_and_task_parent_cycle_rejected() {
    let app_ctx = setup_app().await;
    let (_, org, tok) =
        create_user_with_token(&app_ctx.state.db, "GuardUser", "guard@example.com").await;
    let backend = kejian_core::backend::KejianBackend::new(app_ctx.state.db.clone(), "srv");
    let task_a = backend
        .create_task(org.id, "Parent A", None, None, Some(30), TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let task_b = backend
        .create_task(org.id, "Child B", None, None, Some(30), TaskStatus::Todo, 0, None, None)
        .await
        .unwrap();
    let app = build_router(app_ctx.state.clone());

    // 1. ai.auto_allow_tools 拒绝 WriteHigh 与不存在工具，拒绝非法 setting key
    let long_key = "a".repeat(129);
    for bad_key in ["", "bad key!", long_key.as_str()] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "organization_id": org.id,
                            "key": bad_key,
                            "scope": "synced",
                            "value": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "key={bad_key:?}");
    }

    let bad_allow = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/settings")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "organization_id": org.id,
                        "key": "ai.auto_allow_tools",
                        "scope": "synced",
                        "value": ["start_timer", "update_task"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_allow.status(), StatusCode::BAD_REQUEST);

    let ok_allow = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/settings")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "organization_id": org.id,
                        "key": "ai.auto_allow_tools",
                        "scope": "synced",
                        "value": ["start_timer"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_allow.status(), StatusCode::OK);

    // 2. tasks_update 拒绝 parent_id 形成环（B -> A，再设 A -> B → 400）
    let set_b_parent = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/tasks/{}", org.id, task_b.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "parent_id": task_a.id }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(set_b_parent.status(), StatusCode::OK);

    let cycle_resp = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/tasks/{}", org.id, task_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "parent_id": task_b.id }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cycle_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn note_image_upload_validates_magic_bytes_and_org_isolation() {
    const MIN_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
        0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89,
        0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54,
        0x78, 0x9c, 0x63, 0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01,
        0x7a, 0x5e, 0xab, 0x3f,
        0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
        0xae, 0x42, 0x60, 0x82,
    ];

    let app_ctx = setup_app().await;
    let (_, org_a, tok_a) =
        create_user_with_token(&app_ctx.state.db, "ImgA", "img-a@example.com").await;
    let (_, _org_b, tok_b) =
        create_user_with_token(&app_ctx.state.db, "ImgB", "img-b@example.com").await;
    let app = build_router(app_ctx.state.clone());

    // 1. 合法 1x1 PNG 上传 → 201 Created
    let upload_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/notes/images", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(MIN_PNG))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload_resp.status(), StatusCode::CREATED);
    let uploaded: Value = serde_json::from_str(&body_text(upload_resp).await).unwrap();
    let url = uploaded["url"].as_str().expect("uploaded image url");
    let expected_prefix = format!("/storage/local/{}/notes/", org_a.id);
    assert!(url.starts_with(&expected_prefix), "url={url}");
    assert!(url.ends_with(".png"), "url={url}");
    assert_eq!(uploaded["mime"], "image/png");
    assert_eq!(uploaded["bytes"], MIN_PNG.len());

    // 2. Org A 成员读取 → 200 OK + image/png + nosniff
    let get_a = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url)
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_a.status(), StatusCode::OK);
    assert_eq!(get_a.headers().get(header::CONTENT_TYPE).unwrap(), "image/png");
    assert_eq!(
        get_a.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let fetched = to_bytes(get_a.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(&fetched[..], MIN_PNG);

    // 3. Org B 成员读取 → 403 Forbidden
    let get_b = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url)
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_b.status(), StatusCode::FORBIDDEN);

    // 4. SVG 上传被魔数校验拒绝 → 400 Bad Request
    let svg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/notes/images", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "image/svg+xml")
                .body(Body::from("<svg onload=alert(1)></svg>"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(svg_resp.status(), StatusCode::BAD_REQUEST);

    // 5. 空请求体被拒绝 → 400 Bad Request
    let empty_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/notes/images", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn notes_attachments_roundtrip_auth_and_safe_download_headers() {
    let app_ctx = setup_app().await;
    let (_, org_a, tok_a) =
        create_user_with_token(&app_ctx.state.db, "AttA", "att-a@example.com").await;
    let (_, _org_b, tok_b) =
        create_user_with_token(&app_ctx.state.db, "AttB", "att-b@example.com").await;
    let app = build_router(app_ctx.state.clone());

    let html_bytes = b"<!DOCTYPE html><script>alert(1)</script>";
    let put_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/organizations/{}/notes/attachments/evil_page.html",
                    org_a.id
                ))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::from(&html_bytes[..]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let uploaded: Value = serde_json::from_str(&body_text(put_resp).await).unwrap();
    let url = uploaded["url"].as_str().expect("attachment url");
    assert_eq!(
        url,
        format!("/storage/local/{}/attachments/evil_page.html", org_a.id)
    );
    assert_eq!(uploaded["mime"], "application/octet-stream");

    // 经 /api/v1/.../attachments/{filename} 读取必须强制下载且禁止 HTML 内联
    let get_api = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/organizations/{}/notes/attachments/evil_page.html",
                    org_a.id
                ))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_api.status(), StatusCode::OK);
    assert_eq!(
        get_api.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    assert_eq!(
        get_api.headers().get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment"
    );
    assert_eq!(
        get_api.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );

    // 经 /storage/local/{org}/attachments/... 读取同样强制下载且禁止 text/html
    let get_storage = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url)
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_storage.status(), StatusCode::OK);
    assert_eq!(
        get_storage.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    assert_eq!(
        get_storage
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap(),
        "attachment"
    );
    assert_eq!(
        get_storage
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );

    // 跨组织拒绝
    let get_b = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url)
                .header(header::AUTHORIZATION, format!("Bearer {tok_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_b.status(), StatusCode::FORBIDDEN);

    // PDF 附件经 /storage/local/.../attachments/ 也强制 attachment 下载
    let put_pdf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/organizations/{}/notes/attachments/doc1.pdf",
                    org_a.id
                ))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::from(&b"%PDF-1.4 ok"[..]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_pdf.status(), StatusCode::OK);
    let get_pdf = app
        .oneshot(
            Request::builder()
                .uri(format!("/storage/local/{}/attachments/doc1.pdf", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_pdf.status(), StatusCode::OK);
    assert_eq!(
        get_pdf.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/pdf"
    );
    assert_eq!(
        get_pdf.headers().get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment"
    );
}

#[tokio::test]
async fn p2_token_default_scopes_settings_validation_and_bulk_time_entry_color() {
    let app_ctx = setup_app().await;
    let (alice, org_a, tok_a) =
        create_user_with_token(&app_ctx.state.db, "P2Alice", "p2-alice@example.com").await;
    let (bob, _, _) =
        create_user_with_token(&app_ctx.state.db, "P2Bob", "p2-bob@example.com").await;
    let repos = Repositories {
        db: &app_ctx.state.db,
    };
    let alice_member = repos.membership_of_user(alice.id, org_a.id).await.unwrap().unwrap();
    let bob_member = repos.add_member(&bob, org_a.id, Role::Employee).await.unwrap();
    let app = build_router(app_ctx.state.clone());

    // 1. tokens_create 省略 scopes 默认仅授予 read；非法 scope 拒绝 400
    let tok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "ro-bot" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tok_resp.status(), StatusCode::OK);
    let created_tok: Value = serde_json::from_str(&body_text(tok_resp).await).unwrap();
    let tok_id = created_tok["id"].as_str().unwrap();
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let list_json: Value = serde_json::from_str(&body_text(list_resp).await).unwrap();
    let entry = list_json["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"].as_str() == Some(tok_id))
        .expect("token listed");
    let scopes_val: Value = match &entry["scopes"] {
        Value::String(s) => serde_json::from_str(s).expect("scopes JSON string"),
        other => other.clone(),
    };
    assert_eq!(scopes_val, json!(["read"]));

    let bad_scope = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "evil", "scopes": ["admin"] }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_scope.status(), StatusCode::BAD_REQUEST);

    // 2. settings_update 校验 timeline.color_prefs schema
    for bad_val in [
        json!("not-an-object"),
        json!({ "priority": "InvalidPriority" }),
        json!({ "unassigned_color": 0x1_000_000 }),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/settings")
                    .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "organization_id": org_a.id,
                            "key": "timeline.color_prefs",
                            "scope": "synced",
                            "value": bad_val,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "bad_val={bad_val}");
    }

    let ok_prefs = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/settings")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "organization_id": org_a.id,
                        "key": "timeline.color_prefs",
                        "scope": "synced",
                        "value": { "priority": "ProjectFirst", "tag_colors": { "dev": 0x2563EB } },
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_prefs.status(), StatusCode::OK);

    // 3. PUT /api/v1/organizations/{org_id}/time-entries 批量改色与跨用户 RBAC
    let backend = kejian_core::backend::KejianBackend::new(app_ctx.state.db.clone(), "p2-test");
    let now = chrono::Utc::now();
    let e1 = backend
        .create_time_entry(
            org_a.id,
            alice.id,
            alice_member.id,
            None,
            None,
            "E1",
            false,
            vec![],
            now - chrono::Duration::hours(2),
            Some(now - chrono::Duration::hours(1)),
        )
        .await
        .unwrap();
    let e2 = backend
        .create_time_entry(
            org_a.id,
            alice.id,
            alice_member.id,
            None,
            None,
            "E2",
            false,
            vec![],
            now - chrono::Duration::hours(1),
            Some(now),
        )
        .await
        .unwrap();
    let bob_tok = repos.issue_token(&bob, "bob-dev").await.unwrap();
    let bulk_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/time-entries", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "ids": [e1.id, e2.id],
                        "changes": { "color": "#16a34a" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bulk_ok.status(), StatusCode::OK);
    let bulk_json: Value = serde_json::from_str(&body_text(bulk_ok).await).unwrap();
    assert_eq!(bulk_json["updated"], 2);
    assert_eq!(bulk_json["data"][0]["color"], "#16A34A");
    assert_eq!(bulk_json["data"][1]["color"], "#16A34A");

    let bulk_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/time-entries", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {bob_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "ids": [e1.id],
                        "changes": { "color": "#ff0000" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bulk_forbidden.status(), StatusCode::FORBIDDEN);

    // 4. 默认 read-only PAT 可读/list MCP，但写/改/删 REST 与 MCP 写工具必须被拒
    let ro_raw = created_tok["access_token"].as_str().unwrap();
    let ro_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/tokens")
                .header(header::AUTHORIZATION, format!("Bearer {ro_raw}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_get.status(), StatusCode::OK);

    let ro_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/projects", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {ro_raw}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "name": "Denied" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_post.status(), StatusCode::FORBIDDEN);

    let ro_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/time-entries", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {ro_raw}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "ids": [e1.id], "changes": { "color": "#111111" } }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_put.status(), StatusCode::FORBIDDEN);

    let ro_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/organizations/{}/time-entries/{}", org_a.id, e1.id))
                .header(header::AUTHORIZATION, format!("Bearer {ro_raw}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_del.status(), StatusCode::FORBIDDEN);

    let ro_mcp_list = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {ro_raw}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_mcp_list.status(), StatusCode::OK);

    let ro_mcp_write = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {ro_raw}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": { "name": "start_timer", "arguments": { "description": "blocked" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_mcp_write.status(), StatusCode::OK);
    let ro_mcp_json: Value = serde_json::from_str(&body_text(ro_mcp_write).await).unwrap();
    assert_eq!(ro_mcp_json["error"]["code"], -32003);

    // 5. settings_update 落库应使用 parsed.normalized()（"#Dev" -> "dev"）
    let norm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/settings")
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "organization_id": org_a.id,
                        "key": "timeline.color_prefs",
                        "scope": "synced",
                        "value": { "priority": "TagFirst", "tag_colors": { "#Dev": 255 } },
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(norm_resp.status(), StatusCode::OK);
    let norm_json: Value = serde_json::from_str(&body_text(norm_resp).await).unwrap();
    assert_eq!(norm_json["data"]["value"]["tag_colors"]["dev"], 255);
    assert!(norm_json["data"]["value"]["tag_colors"].get("#Dev").is_none());

    // 6. 批量工时更新：重复 ID 去重；夹带不存在 ID 整批失败且不产生部分修改
    let dedup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/time-entries", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "ids": [e1.id, e1.id, e2.id],
                        "changes": { "color": "#0284c7" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dedup_resp.status(), StatusCode::OK);
    let dedup_json: Value = serde_json::from_str(&body_text(dedup_resp).await).unwrap();
    assert_eq!(dedup_json["updated"], 2);

    let partial_fail = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/organizations/{}/time-entries", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "ids": [e1.id, Uuid::new_v4()],
                        "changes": { "color": "#000000" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(partial_fail.status(), StatusCode::NOT_FOUND);
    let e1_after = repos.time_entry_find_in_org(e1.id, org_a.id).await.unwrap().unwrap();
    assert_eq!(e1_after.color.as_deref(), Some("#0284C7"));

    // 7. projects_delete 软删并发布 Delete 墓碑进 change_log
    let proj_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/organizations/{}/projects", org_a.id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "TempEmpty", "color": "#2563EB", "is_billable": false })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(proj_resp.status(), StatusCode::CREATED);
    let proj_json: Value = serde_json::from_str(&body_text(proj_resp).await).unwrap();
    let proj_id = Uuid::parse_str(proj_json["data"]["id"].as_str().unwrap()).unwrap();

    let del_proj_resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/organizations/{}/projects/{}", org_a.id, proj_id))
                .header(header::AUTHORIZATION, format!("Bearer {tok_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_proj_resp.status(), StatusCode::OK);
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let proj_row = kejian_core::entities::projects::Entity::find_by_id(proj_id)
        .one(&app_ctx.state.db)
        .await
        .unwrap()
        .expect("project row preserved as tombstone");
    assert!(proj_row.deleted_at.is_some());
    let logs = kejian_core::entities::change_log::Entity::find()
        .filter(kejian_core::entities::change_log::Column::OrganizationId.eq(org_a.id))
        .filter(kejian_core::entities::change_log::Column::EntityId.eq(proj_id))
        .all(&app_ctx.state.db)
        .await
        .unwrap();
    assert!(logs.iter().any(|l| l.op == "delete"));
    let _ = bob_member;
}

#[tokio::test]
async fn render_rich_endpoint_auth_csrf_limits_and_xss_safety() {
    let app_ctx = setup_app().await;
    let (_user, _org, token) =
        create_user_with_token(&app_ctx.state.db, "RichUser", "rich@example.com").await;
    let app = build_router(app_ctx.state.clone());

    // 1. 未登录返回 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/web/notes/render-rich")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "kind": "math", "source": "E=mc^2", "display": false }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Cookie 会话 + 跨站 Origin 返回 403
    let sid = kejian_server::auth_mw::create_db_session(
        &app_ctx.state.db,
        _user.id,
        &axum::http::HeaderMap::new(),
    )
    .await
    .unwrap();
    let csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/web/notes/render-rich")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, format!("kejian_session={sid}"))
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::from(
                    json!({ "kind": "math", "source": "E=mc^2" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csrf.status(), StatusCode::FORBIDDEN);

    // 3. 合法请求：math / mermaid / echarts / abc
    for (payload, expect_light) in [
        (json!({ "kind": "math", "source": "\\frac{a+b}{2}", "display": true }), false),
        (json!({ "kind": "diagram", "lang": "mermaid", "source": "flowchart LR\nA-->B" }), false),
        (
            json!({ "kind": "diagram", "lang": "echarts", "source": r#"{"xAxis":{"type":"category","data":["A","B"]},"yAxis":{"type":"value"},"series":[{"type":"bar","data":[1,2]}]}"# }),
            false,
        ),
        (
            json!({ "kind": "diagram", "lang": "abc", "source": "X:1\nM:4/4\nL:1/4\nK:C\nC D E F |" }),
            true,
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/web/notes/render-rich")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let j: Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(j["ok"], true, "unexpected err: {j}");
        assert_eq!(j["prefer_light_paper"].as_bool().unwrap_or(false), expect_light);
        let uri = j["data_uri"].as_str().expect("data_uri");
        assert!(kejian_notes::sanitize::is_safe_svg_data_uri(uri));
    }

    // 4. source 超限（math 16KB / mermaid 64KB）及未知 kind 返回 ok: false
    for payload in [
        json!({ "kind": "math", "source": "x".repeat(20 * 1024) }),
        json!({ "kind": "diagram", "lang": "mermaid", "source": "A-->B\n".repeat(12 * 1024) }),
        json!({ "kind": "diagram", "lang": "unknown-lang", "source": "abc" }),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/web/notes/render-rich")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let j: Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(j["ok"], false, "expected rejection for {payload}");
    }

    // 5. 请求体超过 192KB 返回 413 Payload Too Large
    let too_big = json!({ "kind": "diagram", "lang": "chart", "source": "a".repeat(220 * 1024) });
    let resp_413 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/web/notes/render-rich")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(too_big.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_413.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn web_reports_heatmap_and_timeline_auto_timer_checkbox() {
    let app_ctx = setup_app().await;
    let (_user, _org, token) =
        create_user_with_token(&app_ctx.state.db, "Heatmap User", "hm@example.test").await;
    let app = build_router(app_ctx.state.clone());

    for metric in ["combined", "time", "notes", "tasks"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/web/reports?metric={metric}"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let html = body_text(resp).await;
        assert!(html.contains("活动热力图（近一年"), "missing heatmap card for {metric}");
        assert!(
            html.contains("仅本人") || html.contains("全组织"),
            "missing heatmap scope label for {metric}"
        );
        assert!(
            html.contains(&format!(r#"data-metric="{metric}""#)),
            "missing data-metric={metric}"
        );
        assert!(html.contains("heatmap-cell"));
    }

    let tl_resp = app
        .oneshot(
            Request::builder()
                .uri("/web/timeline")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tl_resp.status(), StatusCode::OK);
    let tl_html = body_text(tl_resp).await;
    assert!(tl_html.contains(r#"name="auto_timer_present" value="1""#));
    assert!(tl_html.contains(r#"name="auto_timer" value="1" checked"#));
}

#[tokio::test]
async fn web_timer_start_respects_timezone_and_rejects_invalid_manual_bounds() {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};

    let app_ctx = setup_app().await;
    let (user, org, token) =
        create_user_with_token(&app_ctx.state.db, "TZ User", "tz@example.test").await;
    // 将用户时区设为 Asia/Shanghai (UTC+8)
    let mut u_am: kejian_core::entities::users::ActiveModel = user.into();
    u_am.timezone = Set("Asia/Shanghai".to_string());
    u_am.update(&app_ctx.state.db).await.unwrap();

    let app = build_router(app_ctx.state.clone());

    // 1. 合法手动补录：本地 09:00-10:30 应存为 UTC 01:00-02:30
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/web/timers/start")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "description=TZBackfill&auto_timer_present=1&date=2026-04-10&start_time=09%3A00&end_time=10%3A30",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        ok_resp.headers().get(header::LOCATION).unwrap(),
        "/web/timeline?day=2026-04-10"
    );
    let entries = kejian_core::entities::time_entries::Entity::find()
        .filter(kejian_core::entities::time_entries::Column::OrganizationId.eq(org.id))
        .all(&app_ctx.state.db)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].start,
        chrono::NaiveDate::from_ymd_opt(2026, 4, 10)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap()
    );
    assert_eq!(
        entries[0].end_,
        Some(
            chrono::NaiveDate::from_ymd_opt(2026, 4, 10)
                .unwrap()
                .and_hms_opt(2, 30, 0)
                .unwrap()
        )
    );

    // 2. 取消勾选自动计时但缺少 end_time → 重定向 err=bad_time，且不启动 live timer
    let bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/web/timers/start")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "description=BadManual&auto_timer_present=1&date=2026-04-10&start_time=09%3A00&end_time=",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::SEE_OTHER);
    assert!(
        bad_resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("err=bad_time")
    );

    // 3. 勾选自动计时且同时提交起止时间 → 重定向 err=conflict_auto_time，且不创建记录
    let conflict_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/web/timers/start")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "description=Conflict&auto_timer_present=1&auto_timer=1&date=2026-04-10&start_time=09%3A00&end_time=10%3A00",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict_resp.status(), StatusCode::SEE_OTHER);
    assert!(
        conflict_resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("err=conflict_auto_time")
    );

    let after_entries = kejian_core::entities::time_entries::Entity::find()
        .filter(kejian_core::entities::time_entries::Column::OrganizationId.eq(org.id))
        .all(&app_ctx.state.db)
        .await
        .unwrap();
    assert_eq!(after_entries.len(), 1, "invalid submissions must not create entries");
}

#[tokio::test]
async fn web_reports_percent_encodes_metric_links_and_assets_have_pinyin_and_dark_theme() {
    let app_ctx = setup_app().await;
    let (_user, _org, token) =
        create_user_with_token(&app_ctx.state.db, "Enc User", "enc@example.test").await;
    let app = build_router(app_ctx.state.clone());

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/web/reports?group=project&start=2026-01-01%26x%3D1")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_text(resp).await;
    assert!(
        html.contains("start=2026-01-01%26x%3D1"),
        "expected percent-encoded query param in metric tab href"
    );
    assert!(
        !html.contains("start=2026-01-01&amp;x=1"),
        "raw & must not leak into href query params"
    );

    let editor_js = include_str!("../web/editor.js");
    for initial in ["bt", "dm", "db", "bg", "yy", "fgx", "gs", "tp"] {
        let matched = editor_js
            .lines()
            .filter(|l| l.contains("keys:"))
            .any(|l| l.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == initial));
        assert!(
            matched,
            "editor.js SLASH_COMMANDS missing pinyin initial {initial:?}"
        );
    }
    assert!(
        editor_js.contains("tryRestoreTodoBrackets")
            && editor_js.contains("serializeInlineChildren(ed)")
            && editor_js.contains("todoPristine")
            && editor_js.contains("todoConsumeLeftOffset")
            && editor_js.contains("ev.key === \"Delete\"")
            && editor_js.contains("todoConsumeLeftUntil")
            && editor_js.contains("ev.key === \"ArrowLeft\""),
        "editor.js must restore todo brackets cleanly, preserve inline markup, escalate double-bracket wikilinks, and swallow auto-pair ArrowLeft"
    );
    let app_css = include_str!("../web/app.css");
    assert!(app_css.contains(r#":root:not([data-theme="light"])"#));
    assert!(app_css.contains(r#":root[data-theme="dark"]"#));
    assert!(app_css.contains("--hm-combined-1"));
}
