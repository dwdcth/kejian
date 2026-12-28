//! 真实 TCP 端到端双向同步集成测试：
//! 启动真实 `axum` `sjgl-server` + 独立临时 SQLite 库（Server + 桌面端 A + 桌面端 B），
//! 通过真实 `reqwest` HTTP 验证配对、推拉、业务表物化、墓碑软删、DocxXML 同步、
//! 离线 3-way 自动合并、同字段冲突在本地镜像并提交远端裁决收敛、分页 `has_more`、
//! 私密笔记隔离与错误态回写。

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use sjgl_core::backend::SjglBackend;
use sjgl_core::entities::{notes, projects, sync_conflicts, sync_state, tasks, time_entries};
use sjgl_core::db_enums::Role;
use sjgl_core::enums::NoteVisibility;
use sjgl_core::short_syntax::ParseContext;
use sjgl_core::storage::{Storage, StorageDisk};
use sjgl_core::{AnchorId, ConflictStatus, Id, NoteDirective, NoteFormat, Resolution, SjglResult, TaskStatus};
use sjgl_notes::directives::{CoreSyntaxAdapter, EntitySink};
use sjgl_notes::service::{NewNote, NotesService};
use sjgl_server::contracts::ServerState;
use sjgl_sync::{diff_for_ui, SyncEventBus};
use sjgl_ui::sync_engine::{
    pair_with_remote, resolve_conflict_remote_or_local, sync_once, sync_once_with_storage,
};
use tokio::net::TcpListener;
use uuid::Uuid;

struct NoopSink;

impl EntitySink for NoopSink {
    fn create_task(&mut self, _anchor: &AnchorId, _d: &NoteDirective) -> SjglResult<Id> {
        Ok(Uuid::new_v4())
    }
    fn update_task(&mut self, _anchor: &AnchorId, _id: Id, _d: &NoteDirective) -> SjglResult<()> {
        Ok(())
    }
    fn create_time_entry(&mut self, _anchor: &AnchorId, _d: &NoteDirective) -> SjglResult<Id> {
        Ok(Uuid::new_v4())
    }
    fn update_time_entry(
        &mut self,
        _anchor: &AnchorId,
        _id: Id,
        _d: &NoteDirective,
    ) -> SjglResult<()> {
        Ok(())
    }
    fn line_removed(&mut self, _anchor: &AnchorId, _id: Id) -> SjglResult<()> {
        Ok(())
    }
    fn write_note_body(&mut self, _body: &str) -> SjglResult<()> {
        Ok(())
    }
}

struct TestServer {
    _tmp: tempfile::TempDir,
    url: String,
    backend: SjglBackend,
    storage: Arc<Storage>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_test_server() -> TestServer {
    let tmp = tempfile::tempdir().expect("server tempdir");
    let db_path = tmp.path().join("server.sqlite");
    let storage_dir = tmp.path().join("storage");
    std::fs::create_dir_all(storage_dir.join("public")).expect("public dir");
    std::fs::create_dir_all(storage_dir.join("private")).expect("private dir");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let backend = SjglBackend::connect(&db_url, "server-e2e")
        .await
        .expect("server db connect");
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
    let state = ServerState::new(
        backend.db().clone(),
        Arc::new(SyncEventBus::new()),
        Arc::clone(&storage),
        "server-e2e",
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let app = sjgl_server::build_router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TestServer {
        _tmp: tmp,
        url: format!("http://{addr}"),
        backend,
        storage,
        handle,
    }
}

async fn connect_desktop(tmp: &tempfile::TempDir, name: &str, device_id: &str) -> SjglBackend {
    let db_path = tmp.path().join(format!("{name}.sqlite"));
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let backend = SjglBackend::connect(&db_url, device_id)
        .await
        .expect("desktop db connect");
    // 模拟桌面首次启动时的本地引导用户与随机组织
    let _ = backend
        .bootstrap_local_user("本地用户", "local@sjgl.local", "local-sjgl-pass")
        .await
        .expect("bootstrap local user");
    backend
}

#[tokio::test]
async fn e2e_dual_desktop_bidirectional_sync_and_tombstones() {
    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (alice, org) = srv
        .backend
        .bootstrap_local_user("Alice", "alice-e2e@example.com", "secret-pass")
        .await
        .expect("alice bootstrap");
    let token = repos.issue_token(&alice, "desktop-e2e").await.expect("token");

    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev_a = connect_desktop(&client_tmp, "dev_a", "desktop-a").await;
    let dev_b = connect_desktop(&client_tmp, "dev_b", "desktop-b").await;

    // 1. 双端从各自随机本地引导组织配对到服务端 Alice 组织
    let pair_a = pair_with_remote(dev_a.db(), dev_a.device_id(), &srv.url, &token, None)
        .await
        .expect("pair A");
    let pair_b = pair_with_remote(dev_b.db(), dev_b.device_id(), &srv.url, &token, None)
        .await
        .expect("pair B");
    assert_eq!(pair_a.org_id, org.id);
    assert_eq!(pair_b.org_id, org.id);
    assert_eq!(pair_a.user_id, alice.id);

    // 2. 桌面 A 新建项目、任务、工时（已停表 + 运行中）、文件夹、DocxXML 笔记
    let proj_id = Uuid::new_v4();
    let now = Utc::now().naive_utc();
    projects::ActiveModel {
        id: Set(proj_id),
        name: Set("同步核心工程".into()),
        color: Set("#0D9488".into()),
        is_public: Set(true),
        organization_id: Set(org.id),
        is_billable: Set(true),
        spent_time: Set(0),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        ..Default::default()
    }
    .insert(dev_a.db())
    .await
    .expect("insert project");

    let task = dev_a
        .create_task(
            org.id,
            "打通桌面双向同步",
            Some(proj_id),
            Some(3600),
            Some(60),
            TaskStatus::Todo,
            800,
            Some(pair_a.member_id),
            None,
        )
        .await
        .expect("create task");

    let start_t = Utc::now() - Duration::minutes(45);
    let stopped_entry = dev_a
        .create_time_entry(
            org.id,
            pair_a.user_id,
            pair_a.member_id,
            Some(proj_id),
            Some(task.id),
            "实测 HTTP 推拉",
            true,
            vec![],
            start_t,
            Some(Utc::now()),
        )
        .await
        .expect("create time entry");

    let running_entry = dev_a
        .start_timer(
            org.id,
            pair_a.user_id,
            pair_a.member_id,
            Some(proj_id),
            Some(task.id),
            "联调中计时",
            Utc::now(),
            vec![],
        )
        .await
        .expect("start running timer");

    let notes_a = NotesService::new(dev_a.db().clone());
    let folder = notes_a
        .create_note(NewNote {
            organization_id: org.id,
            author_id: pair_a.user_id,
            visibility: NoteVisibility::Org,
            title: "同步验证目录".into(),
            format: NoteFormat::Folder,
            body: String::new(),
            project_id: Some(proj_id),
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some(dev_a.device_id().into()),
        })
        .await
        .expect("create folder");

    let xml_body = sjgl_notes::engine::markdown_to_docxml(
        "# 端到端测试笔记\n\n第一行正文\n第二行正文",
        "端到端测试笔记",
    );
    let note = notes_a
        .create_note(NewNote {
            organization_id: org.id,
            author_id: pair_a.user_id,
            visibility: NoteVisibility::Org,
            title: "端到端测试笔记".into(),
            format: NoteFormat::Docxml,
            body: xml_body.clone(),
            project_id: Some(proj_id),
            task_id: Some(task.id),
            time_entry_id: None,
            parent_note_id: Some(folder.id),
            tags: vec!["sync".into(), "e2e".into()],
            auto_extract_tasks: false,
            device_id: Some(dev_a.device_id().into()),
        })
        .await
        .expect("create note");
    let _ = notes_a
        .update_meta(org.id, note.id, None, Some(true), None, None, None)
        .await
        .expect("pin note");

    // 3. A 推送 -> B 拉取并真实物化到本地业务表
    let sum_a = sync_once(
        dev_a.db(),
        dev_a.device_id(),
        org.id,
        pair_a.user_id,
        &srv.url,
        &token,
        200,
    )
    .await
    .expect("sync A push");
    assert_eq!(sum_a.pushed, 6);
    assert_eq!(sum_a.conflicts, 0);

    let st_a = sync_state::Entity::find_by_id(org.id)
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("sync_state A");
    assert_eq!(st_a.remote_url.as_deref(), Some(srv.url.as_str()));
    assert!(st_a.last_pushed_seq > 0);
    assert!(st_a.last_error.is_none());

    let sum_b = sync_once(
        dev_b.db(),
        dev_b.device_id(),
        org.id,
        pair_b.user_id,
        &srv.url,
        &token,
        200,
    )
    .await
    .expect("sync B pull");
    assert!(sum_b.pulled >= 6);

    let b_proj = projects::Entity::find_by_id(proj_id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("B materialized project");
    assert_eq!(b_proj.name, "同步核心工程");

    let b_task = tasks::Entity::find_by_id(task.id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("B materialized task");
    assert_eq!(b_task.name, "打通桌面双向同步");

    let b_running = time_entries::Entity::find_by_id(running_entry.id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("B materialized running entry");
    assert!(b_running.end_.is_none());

    let b_note = notes::Entity::find_by_id(note.id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("B materialized note");
    assert_eq!(b_note.format, "docxml");
    assert_eq!(b_note.parent_note_id, Some(folder.id));
    assert!(b_note.pinned);
    assert_eq!(b_note.body, xml_body);

    // 4. 桌面 B 修改任务状态、更新 DocxXML 正文、软删已停工时 -> 同步回桌面 A
    let _ = dev_b
        .set_task_status(org.id, task.id, TaskStatus::Done)
        .await
        .expect("B set done");
    let new_xml = sjgl_notes::engine::markdown_to_docxml(
        "# 端到端测试笔记\n\n第一行正文\n第二行正文（来自桌面 B）",
        "端到端测试笔记",
    );
    let local_now = chrono::Local::now();
    let ctx = ParseContext::new(local_now.date_naive(), Utc::now(), *local_now.offset());
    let adapter = CoreSyntaxAdapter::new(&ctx);
    let syntax = adapter.syntax();
    let mut sink = NoopSink;
    let _ = NotesService::new(dev_b.db().clone())
        .save_body(
            org.id,
            note.id,
            &new_xml,
            "B 编辑",
            pair_b.user_id,
            Some(dev_b.device_id()),
            &syntax,
            &mut sink,
        )
        .await
        .expect("B save note");
    dev_b
        .delete_time_entry(org.id, stopped_entry.id)
        .await
        .expect("B delete time entry");

    let sum_b2 = sync_once(
        dev_b.db(),
        dev_b.device_id(),
        org.id,
        pair_b.user_id,
        &srv.url,
        &token,
        200,
    )
    .await
    .expect("sync B push edits");
    assert_eq!(sum_b2.pushed, 3);
    assert_eq!(sum_b2.conflicts, 0);

    let _ = sync_once(
        dev_a.db(),
        dev_a.device_id(),
        org.id,
        pair_a.user_id,
        &srv.url,
        &token,
        200,
    )
    .await
    .expect("sync A pull edits");

    let a_task = tasks::Entity::find_by_id(task.id)
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("A task");
    assert_eq!(a_task.status_enum(), TaskStatus::Done);

    let a_note = notes::Entity::find_by_id(note.id)
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("A note");
    assert!(a_note.body.contains("来自桌面 B"));

    let a_deleted_entry = time_entries::Entity::find_by_id(stopped_entry.id)
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("A tombstone entry");
    assert!(a_deleted_entry.deleted_at.is_some());
}

#[tokio::test]
async fn e2e_offline_auto_merge_and_conflict_resolution_converges() {
    let srv = spawn_test_server().await;
    let (alice, org) = srv
        .backend
        .bootstrap_local_user("Alice", "alice-merge@example.com", "secret-pass")
        .await
        .expect("alice bootstrap");
    let token = srv
        .backend
        .repos()
        .issue_token(&alice, "merge-e2e")
        .await
        .expect("token");

    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev_a = connect_desktop(&client_tmp, "dev_a", "desktop-a").await;
    let dev_b = connect_desktop(&client_tmp, "dev_b", "desktop-b").await;
    let pair_a = pair_with_remote(dev_a.db(), dev_a.device_id(), &srv.url, &token, None)
        .await
        .unwrap();
    let pair_b = pair_with_remote(dev_b.db(), dev_b.device_id(), &srv.url, &token, None)
        .await
        .unwrap();

    // 基线：A 创建任务和笔记，双端同步一致
    let task = dev_a
        .create_task(
            org.id,
            "初始任务名",
            None,
            Some(1800),
            Some(30),
            TaskStatus::Todo,
            500,
            Some(pair_a.member_id),
            None,
        )
        .await
        .unwrap();
    let note = NotesService::new(dev_a.db().clone())
        .create_note(NewNote {
            organization_id: org.id,
            author_id: pair_a.user_id,
            visibility: NoteVisibility::Org,
            title: "共享设计文档".into(),
            format: NoteFormat::Markdown,
            body: "共同基线正文".into(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some(dev_a.device_id().into()),
        })
        .await
        .unwrap();
    sync_once(dev_a.db(), dev_a.device_id(), org.id, pair_a.user_id, &srv.url, &token, 200)
        .await
        .unwrap();
    sync_once(dev_b.db(), dev_b.device_id(), org.id, pair_b.user_id, &srv.url, &token, 200)
        .await
        .unwrap();

    // 1. 离线不同字段修改（A 改标题，B 改优先级）-> 零冲突自动 3-way 合并
    let ta = tasks::Entity::find_by_id(task.id).one(dev_a.db()).await.unwrap().unwrap();
    let mut am_a: tasks::ActiveModel = ta.into();
    am_a = am_a.reset_all();
    am_a.name = Set("A 改过的新标题".into());
    am_a.sync_seq = Set(0);
    am_a.update(dev_a.db()).await.unwrap();

    let tb = tasks::Entity::find_by_id(task.id).one(dev_b.db()).await.unwrap().unwrap();
    let mut am_b: tasks::ActiveModel = tb.into();
    am_b = am_b.reset_all();
    am_b.priority = Set(950);
    am_b.sync_seq = Set(0);
    am_b.update(dev_b.db()).await.unwrap();

    // 2. 离线同字段冲突（A 和 B 同时改笔记 title 和 body）
    let na = notes::Entity::find_by_id(note.id).one(dev_a.db()).await.unwrap().unwrap();
    let mut nm_a: notes::ActiveModel = na.into();
    nm_a = nm_a.reset_all();
    nm_a.title = Set("文档（A 版标题）".into());
    nm_a.body = Set("正文 A 版本内容".into());
    nm_a.sync_seq = Set(0);
    nm_a.update(dev_a.db()).await.unwrap();

    let nb = notes::Entity::find_by_id(note.id).one(dev_b.db()).await.unwrap().unwrap();
    let mut nm_b: notes::ActiveModel = nb.into();
    nm_b = nm_b.reset_all();
    nm_b.title = Set("文档（B 版标题）".into());
    nm_b.body = Set("正文 B 版本内容".into());
    nm_b.sync_seq = Set(0);
    nm_b.update(dev_b.db()).await.unwrap();

    let sum_a = sync_once(dev_a.db(), dev_a.device_id(), org.id, pair_a.user_id, &srv.url, &token, 200)
        .await
        .unwrap();
    assert_eq!(sum_a.conflicts, 0);

    let sum_b = sync_once(dev_b.db(), dev_b.device_id(), org.id, pair_b.user_id, &srv.url, &token, 200)
        .await
        .unwrap();
    assert_eq!(sum_b.merged, 1, "task disjoint fields should auto-merge");
    assert_eq!(sum_b.conflicts, 1, "note same-field edits should conflict");

    // 校验自动合并后的任务在 B 和 A 两端均包含双方改动
    let tb_after = tasks::Entity::find_by_id(task.id).one(dev_b.db()).await.unwrap().unwrap();
    assert_eq!(tb_after.name, "A 改过的新标题");
    assert_eq!(tb_after.priority, 950);

    // 校验服务端冲突已以相同 ID 镜像到桌面 B 本地，且 diff_for_ui 可读
    let srv_conflict = sync_conflicts::Entity::find()
        .filter(sync_conflicts::Column::OrganizationId.eq(org.id))
        .filter(sync_conflicts::Column::Status.eq(ConflictStatus::Open.as_str()))
        .one(srv.backend.db())
        .await
        .unwrap()
        .expect("server open conflict");
    let local_conflict = sync_conflicts::Entity::find_by_id(srv_conflict.id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("desktop B mirrored conflict with exact server id");
    assert_eq!(local_conflict.status, "open");
    let ui_diff = diff_for_ui(dev_b.db(), local_conflict.id).await.unwrap();
    assert!(ui_diff.fields.iter().any(|f| f.field == "title"));
    assert!(ui_diff.fields.iter().any(|f| f.field == "body"));

    // 桌面 B 发起 Merge 裁决 -> 提交远端并物化本地
    let mut fields = serde_json::Map::new();
    fields.insert(
        "title".into(),
        serde_json::Value::String("文档（双端合并终版）".into()),
    );
    let _ = resolve_conflict_remote_or_local(
        dev_b.db(),
        dev_b.device_id(),
        org.id,
        pair_b.user_id,
        srv_conflict.id,
        Resolution::Merge {
            fields,
            note_body: Some("正文 A + B 人工合并终版".into()),
        },
        Some(&srv.url),
        Some(&token),
    )
    .await
    .expect("remote resolve");

    // 桌面 A 再同步一次，三端完全收敛且零 open 冲突
    let _ = sync_once(dev_a.db(), dev_a.device_id(), org.id, pair_a.user_id, &srv.url, &token, 200)
        .await
        .unwrap();
    let _ = sync_once(dev_b.db(), dev_b.device_id(), org.id, pair_b.user_id, &srv.url, &token, 200)
        .await
        .unwrap();

    for (label, db) in [
        ("server", srv.backend.db()),
        ("dev_a", dev_a.db()),
        ("dev_b", dev_b.db()),
    ] {
        let open_n = sync_conflicts::Entity::find()
            .filter(sync_conflicts::Column::OrganizationId.eq(org.id))
            .filter(sync_conflicts::Column::Status.eq(ConflictStatus::Open.as_str()))
            .all(db)
            .await
            .unwrap()
            .len();
        assert_eq!(open_n, 0, "{label} should have 0 open conflicts");
        let n = notes::Entity::find_by_id(note.id)
            .one(db)
            .await
            .unwrap()
            .expect("merged note exists");
        assert_eq!(n.title, "文档（双端合并终版）", "{label} title");
        assert_eq!(n.body, "正文 A + B 人工合并终版", "{label} body");
        let tk = tasks::Entity::find_by_id(task.id)
            .one(db)
            .await
            .unwrap()
            .expect("merged task exists");
        assert_eq!(tk.name, "A 改过的新标题", "{label} task name");
        assert_eq!(tk.priority, 950, "{label} task priority");
    }
}

#[tokio::test]
async fn e2e_server_rest_to_desktop_pagination_and_private_isolation() {
    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (alice, org) = srv
        .backend
        .bootstrap_local_user("Alice", "alice-priv@example.com", "secret-pass")
        .await
        .unwrap();
    let alice_tok = repos.issue_token(&alice, "alice-dev").await.unwrap();

    let bob = repos
        .register_user("Bob", "bob-priv@example.com", "secret-pass", "UTC", "monday", true)
        .await
        .unwrap();
    let _ = repos.add_member(&bob, org.id, Role::Employee).await.unwrap();
    let bob_tok = repos.issue_token(&bob, "bob-dev").await.unwrap();

    // 模拟服务端 WebUI / REST 直接写业务表（sync_seq = 0）
    let now = Utc::now().naive_utc();
    let proj_id = Uuid::new_v4();
    projects::ActiveModel {
        id: Set(proj_id),
        name: Set("服务端直建项目".into()),
        color: Set("#7C3AED".into()),
        is_public: Set(true),
        organization_id: Set(org.id),
        is_billable: Set(false),
        spent_time: Set(0),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        ..Default::default()
    }
    .insert(srv.backend.db())
    .await
    .unwrap();

    let srv_task = srv
        .backend
        .create_task(
            org.id,
            "服务端直建任务",
            Some(proj_id),
            Some(1200),
            Some(20),
            TaskStatus::Todo,
            600,
            None,
            None,
        )
        .await
        .unwrap();

    let srv_notes = NotesService::new(srv.backend.db().clone());
    let shared_note = srv_notes
        .create_note(NewNote {
            organization_id: org.id,
            author_id: alice.id,
            visibility: NoteVisibility::Org,
            title: "团队共享周报".into(),
            format: NoteFormat::Markdown,
            body: "全体可见内容".into(),
            project_id: Some(proj_id),
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some("server-web".into()),
        })
        .await
        .unwrap();

    let secret_note = srv_notes
        .create_note(NewNote {
            organization_id: org.id,
            author_id: alice.id,
            visibility: NoteVisibility::Private,
            title: "Alice 私密日记".into(),
            format: NoteFormat::Markdown,
            body: "仅作者本人可见".into(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some("server-web".into()),
        })
        .await
        .unwrap();

    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev_alice = connect_desktop(&client_tmp, "alice", "desktop-alice").await;
    let dev_bob = connect_desktop(&client_tmp, "bob", "desktop-bob").await;
    let pair_alice = pair_with_remote(dev_alice.db(), dev_alice.device_id(), &srv.url, &alice_tok, Some(org.id))
        .await
        .unwrap();
    let pair_bob = pair_with_remote(dev_bob.db(), dev_bob.device_id(), &srv.url, &bob_tok, Some(org.id))
        .await
        .unwrap();
    assert_eq!(pair_alice.org_id, org.id);
    assert_eq!(pair_bob.org_id, org.id);

    // 刻意使用 pull_limit = 2 强迫触发多页 has_more 循环
    let sum_alice = sync_once(
        dev_alice.db(),
        dev_alice.device_id(),
        org.id,
        pair_alice.user_id,
        &srv.url,
        &alice_tok,
        2,
    )
    .await
    .unwrap();
    assert_eq!(sum_alice.pulled, 4);
    assert!(projects::Entity::find_by_id(proj_id).one(dev_alice.db()).await.unwrap().is_some());
    assert!(tasks::Entity::find_by_id(srv_task.id).one(dev_alice.db()).await.unwrap().is_some());
    assert!(notes::Entity::find_by_id(shared_note.id).one(dev_alice.db()).await.unwrap().is_some());
    assert!(notes::Entity::find_by_id(secret_note.id).one(dev_alice.db()).await.unwrap().is_some());

    // Bob 同样分页拉取：必须收到共享实体，绝不能收到 Alice 私密笔记
    let sum_bob = sync_once(
        dev_bob.db(),
        dev_bob.device_id(),
        org.id,
        pair_bob.user_id,
        &srv.url,
        &bob_tok,
        2,
    )
    .await
    .unwrap();
    assert_eq!(sum_bob.pulled, 3);
    assert!(projects::Entity::find_by_id(proj_id).one(dev_bob.db()).await.unwrap().is_some());
    assert!(tasks::Entity::find_by_id(srv_task.id).one(dev_bob.db()).await.unwrap().is_some());
    assert!(notes::Entity::find_by_id(shared_note.id).one(dev_bob.db()).await.unwrap().is_some());
    assert!(notes::Entity::find_by_id(secret_note.id).one(dev_bob.db()).await.unwrap().is_none());
}

#[tokio::test]
async fn e2e_invalid_token_records_sync_error() {
    let srv = spawn_test_server().await;
    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev = connect_desktop(&client_tmp, "dev_err", "desktop-err").await;
    let org_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();

    let res = sync_once(
        dev.db(),
        dev.device_id(),
        org_id,
        user_id,
        &srv.url,
        "invalid-bearer-token",
        200,
    )
    .await;
    assert!(res.is_err());

    let st = sync_state::Entity::find_by_id(org_id)
        .one(dev.db())
        .await
        .unwrap()
        .expect("sync_state should persist error");
    assert_eq!(st.remote_url.as_deref(), Some(srv.url.as_str()));
    assert!(st.last_error.is_some());
}

fn temp_local_storage(dir: &tempfile::TempDir, name: &str) -> Storage {
    let root = dir.path().join(name);
    Storage {
        local_disk: StorageDisk::Local { root: root.clone() },
        public_disk: StorageDisk::Local {
            root: root.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: root.join("private"),
        },
    }
}

#[tokio::test]
async fn e2e_note_image_bidirectional_sync_and_org_isolation() {
    const TEST_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";

    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (alice, org) = srv
        .backend
        .bootstrap_local_user("AliceImg", "alice-img@example.com", "secret-pass")
        .await
        .expect("alice bootstrap");
    let alice_tok = repos.issue_token(&alice, "img-a").await.expect("alice tok");

    let (outsider, _other_org) = srv
        .backend
        .bootstrap_local_user("Outsider", "outsider-img@example.com", "secret-pass")
        .await
        .expect("outsider bootstrap");
    let outsider_tok = repos
        .issue_token(&outsider, "img-outsider")
        .await
        .expect("outsider tok");

    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev_a = connect_desktop(&client_tmp, "img_dev_a", "desktop-img-a").await;
    let dev_b = connect_desktop(&client_tmp, "img_dev_b", "desktop-img-b").await;
    let storage_a = temp_local_storage(&client_tmp, "store_a");
    let storage_b = temp_local_storage(&client_tmp, "store_b");

    let pair_a = pair_with_remote(dev_a.db(), dev_a.device_id(), &srv.url, &alice_tok, None)
        .await
        .expect("pair A");
    let pair_b = pair_with_remote(dev_b.db(), dev_b.device_id(), &srv.url, &alice_tok, None)
        .await
        .expect("pair B");
    assert_eq!(pair_a.org_id, org.id);
    assert_eq!(pair_b.org_id, org.id);

    // 1. 桌面 A 保存本地 PNG 图片并写入 DocxXML 笔记正文
    let (img_url, _) = sjgl_notes::image_store::save_note_image(&storage_a, org.id, TEST_PNG)
        .expect("save image on dev A");
    let filename = img_url
        .rsplit('/')
        .next()
        .expect("filename from url")
        .to_string();
    let rel = format!("{}/notes/{filename}", org.id);

    let svc_a = NotesService::new(dev_a.db().clone());
    let md = format!("# 含图笔记\n\n![示意图]({img_url})\n");
    let body = sjgl_notes::engine::markdown_to_docxml(&md, "含图笔记");
    svc_a
        .create_note(NewNote {
            organization_id: org.id,
            author_id: pair_a.user_id,
            visibility: NoteVisibility::Org,
            title: "含图笔记".into(),
            format: NoteFormat::Docxml,
            body,
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some(dev_a.device_id().to_string()),
        })
        .await
        .expect("create image note on A");

    // 2. 桌面 A 同步推送：应上传 PNG 至服务端
    let sum_a = sync_once_with_storage(
        dev_a.db(),
        dev_a.device_id(),
        org.id,
        pair_a.user_id,
        &srv.url,
        &alice_tok,
        100,
        &storage_a,
    )
    .await
    .expect("sync A");
    assert_eq!(sum_a.images_uploaded, 1);
    assert_eq!(srv.storage.get("local", &rel).expect("server image"), TEST_PNG);

    // 3. 桌面 B（空本地存储）同步拉取：应自动下载匹配字节的 PNG
    let sum_b = sync_once_with_storage(
        dev_b.db(),
        dev_b.device_id(),
        org.id,
        pair_b.user_id,
        &srv.url,
        &alice_tok,
        100,
        &storage_b,
    )
    .await
    .expect("sync B");
    assert_eq!(sum_b.images_downloaded, 1);
    assert_eq!(storage_b.get("local", &rel).expect("dev B image"), TEST_PNG);

    // 4. 重复同步具备幂等性（不再重复下载）
    let sum_b2 = sync_once_with_storage(
        dev_b.db(),
        dev_b.device_id(),
        org.id,
        pair_b.user_id,
        &srv.url,
        &alice_tok,
        100,
        &storage_b,
    )
    .await
    .expect("sync B repeat");
    assert_eq!(sum_b2.images_downloaded, 0);

    // 5. 组织隔离校验：非本组织成员 GET / PUT 均返回 403
    let http = reqwest::Client::new();
    let img_endpoint = format!("{}/api/v1/organizations/{}/notes/images/{filename}", srv.url, org.id);
    let get_resp = http
        .get(&img_endpoint)
        .bearer_auth(&outsider_tok)
        .send()
        .await
        .expect("outsider GET");
    assert_eq!(get_resp.status().as_u16(), 403);
    let put_resp = http
        .put(&img_endpoint)
        .bearer_auth(&outsider_tok)
        .body(TEST_PNG.to_vec())
        .send()
        .await
        .expect("outsider PUT");
    assert_eq!(put_resp.status().as_u16(), 403);
}
