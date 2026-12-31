use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kejian_core::backend::KejianBackend;
use kejian_core::enums::{NoteFormat, NoteVisibility, TaskStatus};
use kejian_core::oauth::Passport;
use kejian_notes::{NewNote, NotesService};
use serde_json::{Value, json};
use tempfile::TempDir;

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn mcp_stdio_real_subprocess_zero_config_e2e() {
    let dir = TempDir::new().expect("temp dir");
    let db_path = dir.path().join("kejian.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let backend = KejianBackend::connect(&db_url, "seed-stdio")
        .await
        .expect("seed db");
    let (user, org) = backend
        .bootstrap_local_user("测试用户", "stdio@example.com", "pw123456")
        .await
        .expect("bootstrap user");
    let task = backend
        .create_task(
            org.id,
            "端到端验证任务",
            None,
            None,
            Some(30),
            TaskStatus::Todo,
            1,
            None,
            None,
        )
        .await
        .expect("seed task");
    let notes_svc = NotesService::new(backend.db().clone());
    notes_svc
        .create_note(NewNote {
            organization_id: org.id,
            author_id: user.id,
            visibility: NoteVisibility::Private,
            title: "端到端验证笔记".into(),
            format: NoteFormat::Markdown,
            body: "# 哨兵正文\n测试通过".into(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: Vec::new(),
            auto_extract_tasks: false,
            device_id: Some("seed-stdio".into()),
        })
        .await
        .expect("seed note");
    backend
        .repos()
        .upsert_setting(
            org.id,
            "synced",
            "ai.auto_allow_tools",
            json!(["create_task"]),
            None,
            Some("seed-stdio"),
        )
        .await
        .expect("seed allowlist");
    drop(notes_svc);
    drop(backend);

    // 零参数启动：自动从 KEJIAN_DATA_DIR/kejian.sqlite 发现默认用户与组织
    let bin = env!("CARGO_BIN_EXE_kejian-cli");
    let mut child = Command::new(bin)
        .arg("mcp-stdio")
        .env("KEJIAN_DATA_DIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kejian-cli mcp-stdio");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let mut send = |val: Value| {
        let mut line = serde_json::to_string(&val).expect("serialize");
        line.push('\n');
        stdin.write_all(line.as_bytes()).expect("write stdin");
        stdin.flush().expect("flush stdin");
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read stdout");
        assert!(n > 0, "unexpected EOF from kejian-cli mcp-stdio");
        serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("non-JSON stdout line ({e}): {line:?}"))
    };

    // 1. initialize 协商 2025-03-26
    send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26" }
    }));
    let init = recv();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "kejian-mcp");

    // 2. notifications/initialized 必须静默（不向 stdout 输出），紧随的 ping 必须是下一条回包
    send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
    send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    }));
    let ping = recv();
    assert_eq!(ping["id"], 2, "notification leaked output or broke framing: {ping}");
    assert_eq!(ping["result"], json!({}));

    // 3. resources/list 与 prompts/list 兼容空数组
    send(json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }));
    let res_list = recv();
    assert_eq!(res_list["result"]["resources"], json!([]));

    send(json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }));
    let prompt_list = recv();
    assert_eq!(prompt_list["result"]["prompts"], json!([]));

    // 4. tools/list 返回 30 个工具
    send(json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }));
    let list = recv();
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 30);

    // 5. list_tasks 读取哨兵任务
    send(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": { "name": "list_tasks", "arguments": {} }
    }));
    let tasks_resp = recv();
    assert_eq!(tasks_resp["result"]["isError"], false, "unexpected: {tasks_resp}");
    assert!(
        tasks_resp.to_string().contains("端到端验证任务"),
        "missing seeded task: {tasks_resp}"
    );

    // 6. 白名单 WriteLow 工具 create_task 在 stdio 下直接生效（不落待确认）
    send(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "create_task",
            "arguments": { "name": "MCP直创任务" }
        }
    }));
    let created_resp = recv();
    assert_eq!(created_resp["result"]["isError"], false, "unexpected: {created_resp}");
    assert_ne!(
        created_resp["result"]["structuredContent"]["status"],
        "pending_confirmation",
        "allowlisted create_task should run directly: {created_resp}"
    );

    // 7. WriteHigh 工具 delete_task 仍强制拦截为 pending_confirmation
    send(json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "tools/call",
        "params": {
            "name": "delete_task",
            "arguments": { "task_id": task.id }
        }
    }));
    let del_resp = recv();
    assert_eq!(del_resp["result"]["isError"], false, "unexpected: {del_resp}");
    assert_eq!(
        del_resp["result"]["structuredContent"]["status"],
        "pending_confirmation",
        "delete_task must stage pending_confirmation: {del_resp}"
    );

    drop(stdin);
    let status = child.wait().expect("wait exit");
    assert!(status.success(), "mcp-stdio exited with {status}");
}

#[tokio::test]
async fn mcp_http_real_tcp_serve_e2e() {
    let dir = TempDir::new().expect("temp dir");
    let db_path = dir.path().join("http_mcp.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let backend = KejianBackend::connect(&db_url, "seed-http")
        .await
        .expect("seed db");
    let (user, org) = backend
        .bootstrap_local_user("HTTP测试", "http@example.com", "pw123456")
        .await
        .expect("bootstrap user");
    let task = backend
        .create_task(
            org.id,
            "HTTP端到端任务",
            None,
            None,
            Some(25),
            TaskStatus::Todo,
            1,
            None,
            None,
        )
        .await
        .expect("seed task");
    let issued = Passport { db: backend.db() }
        .create_personal_access_token(
            user.id,
            "e2e-http",
            &["read".into(), "create".into(), "update".into(), "delete".into()],
        )
        .await
        .expect("issue token");
    let token = issued.access_token;
    drop(backend);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}/mcp");

    let bin = env!("CARGO_BIN_EXE_kejian-cli");
    let child = Command::new(bin)
        .args(["serve", "--addr", &addr, "--db"])
        .arg(&db_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kejian-cli serve");
    let _guard = KillOnDrop(child);

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("reqwest client");

    // 等待端口就绪（无 Bearer 访问 /mcp 返回 401 即代表路由就绪）
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(resp) = client
            .post(&url)
            .json(&json!({"jsonrpc":"2.0","id":0,"method":"ping"}))
            .send()
            .await
        {
            assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "kejian-cli serve did not become ready on {url}");

    // 1. initialize 协商 2025-03-26
    let init_resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }))
        .send()
        .await
        .expect("initialize");
    assert_eq!(init_resp.status(), reqwest::StatusCode::OK);
    let init_json: Value = init_resp.json().await.expect("init json");
    assert_eq!(init_json["result"]["protocolVersion"], "2025-03-26");

    // 2. notifications/initialized 必须返回 202 Accepted 空体
    let notif_resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .expect("notifications/initialized");
    assert_eq!(notif_resp.status(), reqwest::StatusCode::ACCEPTED);
    let notif_bytes = notif_resp.bytes().await.expect("notif bytes");
    assert!(notif_bytes.is_empty(), "expected empty 202 body, got {notif_bytes:?}");

    // 3. tools/list == 30
    let list_resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .send()
        .await
        .expect("tools/list");
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
    let list_json: Value = list_resp.json().await.expect("list json");
    assert_eq!(list_json["result"]["tools"].as_array().unwrap().len(), 30);

    // 4. list_tasks 返回真实任务
    let tasks_resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "list_tasks", "arguments": {} }
        }))
        .send()
        .await
        .expect("list_tasks");
    assert_eq!(tasks_resp.status(), reqwest::StatusCode::OK);
    let tasks_json: Value = tasks_resp.json().await.expect("tasks json");
    assert!(
        tasks_json.to_string().contains("HTTP端到端任务"),
        "missing seeded HTTP task: {tasks_json}"
    );

    // 5. delete_task 强制 pending_confirmation
    let del_resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "delete_task",
                "arguments": { "task_id": task.id }
            }
        }))
        .send()
        .await
        .expect("delete_task");
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    let del_json: Value = del_resp.json().await.expect("del json");
    assert_eq!(
        del_json["result"]["structuredContent"]["status"],
        "pending_confirmation"
    );

    // 6. DELETE /mcp 清理会话返回 204 No Content
    let close_resp = client
        .delete(&url)
        .bearer_auth(&token)
        .send()
        .await
        .expect("DELETE /mcp");
    assert_eq!(close_resp.status(), reqwest::StatusCode::NO_CONTENT);
}
