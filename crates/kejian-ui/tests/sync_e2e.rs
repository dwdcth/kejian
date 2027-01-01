//! 真实 TCP 端到端双向同步集成测试：
//! 启动真实 `axum` `kejian-server` + 独立临时 SQLite 库（Server + 桌面端 A + 桌面端 B），
//! 通过真实 `reqwest` HTTP 验证配对、推拉、业务表物化、墓碑软删、DocxXML 同步、
//! 离线 3-way 自动合并、同字段冲突在本地镜像并提交远端裁决收敛、分页 `has_more`、
//! 私密笔记隔离与错误态回写。

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use kejian_core::backend::KejianBackend;
use kejian_core::entities::{notes, projects, sync_conflicts, sync_state, tasks, time_entries};
use kejian_core::db_enums::Role;
use kejian_core::enums::NoteVisibility;
use kejian_core::short_syntax::ParseContext;
use kejian_core::storage::{Storage, StorageDisk};
use kejian_core::{AnchorId, ConflictStatus, Id, NoteDirective, NoteFormat, Resolution, KejianResult, TaskStatus};
use kejian_notes::directives::{CoreSyntaxAdapter, EntitySink};
use kejian_notes::service::{NewNote, NotesService};
use kejian_server::contracts::ServerState;
use kejian_sync::{diff_for_ui, SyncEventBus};
use kejian_ui::sync_engine::{
    pair_with_remote, resolve_conflict_remote_or_local, sync_once, sync_once_with_storage,
};
use tokio::net::TcpListener;
use uuid::Uuid;

struct NoopSink;

impl EntitySink for NoopSink {
    fn create_task(&mut self, _anchor: &AnchorId, _d: &NoteDirective) -> KejianResult<Id> {
        Ok(Uuid::new_v4())
    }
    fn update_task(&mut self, _anchor: &AnchorId, _id: Id, _d: &NoteDirective) -> KejianResult<()> {
        Ok(())
    }
    fn create_time_entry(&mut self, _anchor: &AnchorId, _d: &NoteDirective) -> KejianResult<Id> {
        Ok(Uuid::new_v4())
    }
    fn update_time_entry(
        &mut self,
        _anchor: &AnchorId,
        _id: Id,
        _d: &NoteDirective,
    ) -> KejianResult<()> {
        Ok(())
    }
    fn line_removed(&mut self, _anchor: &AnchorId, _id: Id) -> KejianResult<()> {
        Ok(())
    }
    fn write_note_body(&mut self, _body: &str) -> KejianResult<()> {
        Ok(())
    }
}

struct TestServer {
    _tmp: tempfile::TempDir,
    url: String,
    backend: KejianBackend,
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
    let backend = KejianBackend::connect(&db_url, "server-e2e")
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
    let app = kejian_server::build_router(state);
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

async fn connect_desktop(tmp: &tempfile::TempDir, name: &str, device_id: &str) -> KejianBackend {
    let db_path = tmp.path().join(format!("{name}.sqlite"));
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
    let backend = KejianBackend::connect(&db_url, device_id)
        .await
        .expect("desktop db connect");
    // 模拟桌面首次启动时的本地引导用户与随机组织
    let _ = backend
        .bootstrap_local_user("本地用户", "local@kejian.local", "local-kejian-pass")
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

    let xml_body = kejian_notes::engine::markdown_to_docxml(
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
    let new_xml = kejian_notes::engine::markdown_to_docxml(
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
    let (img_url, _) = kejian_notes::image_store::save_note_image(&storage_a, org.id, TEST_PNG)
        .expect("save image on dev A");
    let filename = img_url
        .rsplit('/')
        .next()
        .expect("filename from url")
        .to_string();
    let rel = format!("{}/notes/{filename}", org.id);

    let svc_a = NotesService::new(dev_a.db().clone());
    let md = format!("# 含图笔记\n\n![示意图]({img_url})\n");
    let body = kejian_notes::engine::markdown_to_docxml(&md, "含图笔记");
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

#[tokio::test]
async fn e2e_timeline_colors_and_settings_bidirectional_sync() {
    use kejian_core::entities::settings;
    use kejian_core::timeline_colors::{
        synced_setting_id, TimelineColorPrefs, TimelineColorPriority, TIMELINE_COLOR_PREFS_KEY,
    };

    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (alice, org) = srv
        .backend
        .bootstrap_local_user("ColorAlice", "color-alice@example.com", "pw-color-123456")
        .await
        .expect("register alice");
    let token = repos
        .issue_token(&alice, "color-sync")
        .await
        .expect("token");

    let client_tmp = tempfile::tempdir().expect("client tmp");
    let dev_a = connect_desktop(&client_tmp, "color_a", "dev-color-a").await;
    let dev_b = connect_desktop(&client_tmp, "color_b", "dev-color-b").await;

    let pair_a = pair_with_remote(dev_a.db(), dev_a.device_id(), &srv.url, &token, None)
        .await
        .expect("pair a");
    let pair_b = pair_with_remote(dev_b.db(), dev_b.device_id(), &srv.url, &token, None)
        .await
        .expect("pair b");
    assert_eq!(pair_a.org_id, org.id);
    assert_eq!(pair_b.org_id, org.id);

    // 1. Device A creates a project + colored time entry + synced TimelineColorPrefs setting
    let proj_id = Uuid::new_v4();
    let now_naive = Utc::now().naive_utc();
    projects::ActiveModel {
        id: Set(proj_id),
        name: Set("配色同步项目".into()),
        color: Set("#0D9488".into()),
        billable_rate: Set(None),
        is_public: Set(true),
        client_id: Set(None),
        organization_id: Set(org.id),
        is_billable: Set(true),
        estimated_time: Set(None),
        spent_time: Set(0),
        archived_at: Set(None),
        created_at: Set(Some(now_naive)),
        updated_at: Set(Some(now_naive)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(pair_a.user_id)),
        last_device_id: Set(Some(dev_a.device_id().into())),
    }
    .insert(dev_a.db())
    .await
    .expect("insert project on A");

    let start = Utc::now() - Duration::minutes(60);
    let end = start + Duration::minutes(30);
    let entry_a = dev_a
        .create_time_entry_with_color(
            org.id,
            pair_a.user_id,
            pair_a.member_id,
            Some(proj_id),
            None,
            "独立颜色同步测试 #开发",
            true,
            vec![],
            start,
            Some(end),
            Some("#e11d48"),
        )
        .await
        .expect("create colored entry on A");
    assert_eq!(entry_a.color.as_deref(), Some("#E11D48"));

    let mut prefs_a = TimelineColorPrefs::default();
    prefs_a.priority = TimelineColorPriority::TagFirst;
    prefs_a.set_tag_color("开发", 0x7C3AED);
    prefs_a.fixed_color = 0x4F46E5;
    let setting_id = synced_setting_id(org.id, TIMELINE_COLOR_PREFS_KEY);
    settings::ActiveModel {
        id: Set(setting_id),
        key: Set(TIMELINE_COLOR_PREFS_KEY.into()),
        scope: Set("synced".into()),
        organization_id: Set(Some(org.id)),
        value_json: Set(serde_json::to_value(&prefs_a).unwrap()),
        created_at: Set(Some(now_naive)),
        updated_at: Set(Some(now_naive)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(pair_a.user_id)),
        last_device_id: Set(Some(dev_a.device_id().into())),
    }
    .insert(dev_a.db())
    .await
    .expect("insert color prefs setting on A");

    // Pre-insert a same-key scope="local" row on A to verify local rows never push or shadow synced prefs
    let local_setting_id = Uuid::new_v4();
    settings::ActiveModel {
        id: Set(local_setting_id),
        key: Set(TIMELINE_COLOR_PREFS_KEY.into()),
        scope: Set("local".into()),
        organization_id: Set(Some(org.id)),
        value_json: Set(serde_json::json!({ "priority": "ProjectFirst", "fixed_color": 0x111111 })),
        created_at: Set(Some(now_naive)),
        updated_at: Set(Some(now_naive)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(pair_a.user_id)),
        last_device_id: Set(Some(dev_a.device_id().into())),
    }
    .insert(dev_a.db())
    .await
    .expect("insert local same-key setting on A");

    // Pre-insert a legacy random-UUID synced setting row (+ stale base snapshot) on B
    // to confirm canonical UUIDv5 convergence also cleans up stale snapshot PKs
    let legacy_b_setting_id = Uuid::new_v4();
    settings::ActiveModel {
        id: Set(legacy_b_setting_id),
        key: Set(TIMELINE_COLOR_PREFS_KEY.into()),
        scope: Set("synced".into()),
        organization_id: Set(Some(org.id)),
        value_json: Set(serde_json::json!({ "priority": "TagFirst" })),
        created_at: Set(Some(now_naive)),
        updated_at: Set(Some(now_naive)),
        sync_seq: Set(1),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(pair_b.user_id)),
        last_device_id: Set(Some(dev_b.device_id().into())),
    }
    .insert(dev_b.db())
    .await
    .expect("insert legacy setting on B");
    kejian_sync::entities::upsert_snapshot(
        dev_b.db(),
        org.id,
        "setting",
        legacy_b_setting_id,
        &serde_json::json!({ "key": TIMELINE_COLOR_PREFS_KEY, "scope": "synced" }),
        1,
    )
    .await
    .expect("insert stale base snapshot on B");

    // Reject invalid hex upfront without corrupting stored entry color
    assert!(
        dev_a
            .set_time_entry_color(org.id, entry_a.id, Some("not-a-hex"))
            .await
            .is_err()
    );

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
    .expect("sync A push colors");
    assert_eq!(sum_a.conflicts, 0);
    assert!(sum_a.pushed >= 3);

    // 2. Device B pulls project.color, time_entries.color, and settings["timeline.color_prefs"]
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
    .expect("sync B pull colors");
    assert_eq!(sum_b.conflicts, 0);

    let proj_b = projects::Entity::find_by_id(proj_id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("proj B");
    assert_eq!(proj_b.color, "#0D9488");

    let entry_b = time_entries::Entity::find_by_id(entry_a.id)
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("entry B");
    assert_eq!(entry_b.color.as_deref(), Some("#E11D48"));

    let setting_b = settings::Entity::find()
        .filter(settings::Column::OrganizationId.eq(org.id))
        .filter(settings::Column::Key.eq(TIMELINE_COLOR_PREFS_KEY))
        .filter(settings::Column::Scope.eq("synced"))
        .one(dev_b.db())
        .await
        .unwrap()
        .expect("setting B");
    assert_eq!(
        setting_b.id, setting_id,
        "legacy random UUID setting must converge to canonical UUIDv5"
    );
    let stale_snap = kejian_sync::entities::load_snapshot(dev_b.db(), org.id, legacy_b_setting_id)
        .await
        .expect("query stale snapshot");
    assert!(
        stale_snap.is_none(),
        "stale base snapshot for legacy UUID must be cleaned up on canonical migration"
    );
    let server_local_rows = settings::Entity::find()
        .filter(settings::Column::OrganizationId.eq(org.id))
        .filter(settings::Column::Scope.eq("local"))
        .all(srv.backend.db())
        .await
        .expect("query server local settings");
    assert!(
        server_local_rows.is_empty(),
        "scope=local settings must never push to server"
    );
    let parsed_b: TimelineColorPrefs =
        serde_json::from_value(setting_b.value_json.clone()).expect("parse B prefs");
    assert_eq!(parsed_b, prefs_a);

    // 3. Device B clears entry.color to NULL and updates prefs -> pushes -> Device A converges
    dev_b
        .set_time_entry_color(org.id, entry_a.id, None)
        .await
        .expect("B clears entry color");
    let mut prefs_b = parsed_b;
    prefs_b.priority = TimelineColorPriority::ProjectFirst;
    prefs_b.set_tag_color("会议", 0xEA580C);
    let mut sm: settings::ActiveModel = setting_b.into();
    sm = sm.reset_all();
    sm.value_json = Set(serde_json::to_value(&prefs_b).unwrap());
    sm.updated_at = Set(Some(Utc::now().naive_utc()));
    sm.sync_seq = Set(0);
    sm.update(dev_b.db()).await.expect("B updates setting");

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
    .expect("sync B push clears");
    assert_eq!(sum_b2.conflicts, 0);

    let sum_a2 = sync_once(
        dev_a.db(),
        dev_a.device_id(),
        org.id,
        pair_a.user_id,
        &srv.url,
        &token,
        200,
    )
    .await
    .expect("sync A pull clears");
    assert_eq!(sum_a2.conflicts, 0);

    let entry_a_reloaded = time_entries::Entity::find_by_id(entry_a.id)
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("entry A reloaded");
    assert_eq!(entry_a_reloaded.color, None, "clearing color must sync back as NULL");

    let setting_a_reloaded = settings::Entity::find()
        .filter(settings::Column::OrganizationId.eq(org.id))
        .filter(settings::Column::Key.eq(TIMELINE_COLOR_PREFS_KEY))
        .filter(settings::Column::Scope.eq("synced"))
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("setting A reloaded");
    let parsed_a2: TimelineColorPrefs =
        serde_json::from_value(setting_a_reloaded.value_json).expect("parse A2 prefs");
    assert_eq!(parsed_a2, prefs_b);
}

#[tokio::test]
async fn d13_note_entity_refs_sync_prevents_duplicate_tasks_across_devices() {
    use kejian_core::entities::note_entity_refs;

    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (user, org) = srv
        .backend
        .bootstrap_local_user("D13Owner", "d13-sync@example.com", "secret-pass")
        .await
        .unwrap();
    let token = repos.issue_token(&user, "d13-dev").await.unwrap();

    let ta = tempfile::tempdir().expect("tempdir A");
    let tb = tempfile::tempdir().expect("tempdir B");
    let dev_a = connect_desktop(&ta, "desktop-a-d13.sqlite", "dev-a-d13").await;
    let dev_b = connect_desktop(&tb, "desktop-b-d13.sqlite", "dev-b-d13").await;
    let pair_a = pair_with_remote(dev_a.db(), dev_a.device_id(), &srv.url, &token, None)
        .await
        .expect("pair A");
    let pair_b = pair_with_remote(dev_b.db(), dev_b.device_id(), &srv.url, &token, None)
        .await
        .expect("pair B");

    // 1. Device A creates note and saves a D13 task line via NotesService + Buffering-like insert
    let svc_a = NotesService::new(dev_a.db().clone());
    let note_a = svc_a
        .create_note(NewNote {
            organization_id: org.id,
            author_id: pair_a.user_id,
            visibility: NoteVisibility::Org,
            title: "跨设备 D13".into(),
            format: NoteFormat::Markdown,
            body: String::new(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: true,
            device_id: Some(dev_a.device_id().into()),
        })
        .await
        .unwrap();
    let now_utc = Utc::now();
    let pctx = ParseContext::new(now_utc.date_naive(), now_utc, chrono::FixedOffset::east_opt(0).unwrap());
    let adapter = CoreSyntaxAdapter::new(&pctx);
    let syntax = adapter.syntax();

    struct CreatingSink(Vec<(Id, String)>);
    impl EntitySink for CreatingSink {
        fn create_task(&mut self, _anchor: &AnchorId, d: &NoteDirective) -> KejianResult<Id> {
            let id = Uuid::new_v4();
            self.0.push((id, d.text.title.clone()));
            Ok(id)
        }
        fn update_task(&mut self, _a: &AnchorId, _id: Id, _d: &NoteDirective) -> KejianResult<()> {
            Ok(())
        }
        fn create_time_entry(&mut self, _a: &AnchorId, _d: &NoteDirective) -> KejianResult<Id> {
            Ok(Uuid::new_v4())
        }
        fn update_time_entry(&mut self, _a: &AnchorId, _id: Id, _d: &NoteDirective) -> KejianResult<()> {
            Ok(())
        }
        fn line_removed(&mut self, _a: &AnchorId, _id: Id) -> KejianResult<()> {
            Ok(())
        }
        fn write_note_body(&mut self, _b: &str) -> KejianResult<()> {
            Ok(())
        }
    }

    let mut sink_a = CreatingSink(vec![]);
    let (saved_a, _) = svc_a
        .save_body(
            org.id,
            note_a.id,
            "- [ ] 跨设备任务",
            "initial",
            pair_a.user_id,
            Some(dev_a.device_id()),
            &syntax,
            &mut sink_a,
        )
        .await
        .unwrap();
    assert_eq!(sink_a.0.len(), 1);
    let (task_id, task_title) = sink_a.0.pop().unwrap();
    let now_naive = Utc::now().naive_utc();
    tasks::ActiveModel {
        id: Set(task_id),
        name: Set(task_title),
        organization_id: Set(org.id),
        status: Set(TaskStatus::Todo.as_str().into()),
        created_at: Set(Some(now_naive)),
        updated_at: Set(Some(now_naive)),
        sync_seq: Set(0),
        sync_version: Set(1),
        ..Default::default()
    }
    .insert(dev_a.db())
    .await
    .unwrap();

    // 2. Push A -> Pull B
    let sum_a = sync_once(dev_a.db(), dev_a.device_id(), org.id, pair_a.user_id, &srv.url, &token, 200)
        .await
        .expect("push A");
    assert_eq!(sum_a.conflicts, 0);
    let sum_b = sync_once(dev_b.db(), dev_b.device_id(), org.id, pair_b.user_id, &srv.url, &token, 200)
        .await
        .expect("pull B");
    assert_eq!(sum_b.conflicts, 0);

    let refs_b = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::OrganizationId.eq(org.id))
        .filter(note_entity_refs::Column::NoteId.eq(note_a.id))
        .filter(note_entity_refs::Column::DeletedAt.is_null())
        .all(dev_b.db())
        .await
        .unwrap();
    assert_eq!(refs_b.len(), 1, "B must receive note_entity_ref via sync");
    assert_eq!(refs_b[0].entity_id, task_id);
    assert_eq!(
        refs_b[0].id,
        kejian_core::note_entity_ref_id(org.id, &refs_b[0].anchor_id)
    );

    // 3. B re-saves the same note body with an edit -> MUST NOT create duplicate task
    let svc_b = NotesService::new(dev_b.db().clone());
    let mut sink_b = CreatingSink(vec![]);
    let edited_body = format!("{}\n补充说明", saved_a.body);
    let _ = svc_b
        .save_body(
            org.id,
            note_a.id,
            &edited_body,
            "edit on B",
            pair_b.user_id,
            Some(dev_b.device_id()),
            &syntax,
            &mut sink_b,
        )
        .await
        .unwrap();
    assert!(
        sink_b.0.is_empty(),
        "B must reuse synced note_entity_ref and never create duplicate task"
    );
    let task_count_b = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org.id))
        .filter(tasks::Column::DeletedAt.is_null())
        .all(dev_b.db())
        .await
        .unwrap()
        .len();
    assert_eq!(task_count_b, 1);

    // 4. B removes the directive line -> ref tombstone syncs back to A, task preserved
    let mut sink_b2 = CreatingSink(vec![]);
    let _ = svc_b
        .save_body(
            org.id,
            note_a.id,
            "只剩普通正文",
            "remove directive",
            pair_b.user_id,
            Some(dev_b.device_id()),
            &syntax,
            &mut sink_b2,
        )
        .await
        .unwrap();
    let _ = sync_once(dev_b.db(), dev_b.device_id(), org.id, pair_b.user_id, &srv.url, &token, 200)
        .await
        .expect("push B removal");
    let _ = sync_once(dev_a.db(), dev_a.device_id(), org.id, pair_a.user_id, &srv.url, &token, 200)
        .await
        .expect("pull A removal");

    let ref_a_after = note_entity_refs::Entity::find_by_id(refs_b[0].id)
        .one(dev_a.db())
        .await
        .unwrap()
        .expect("ref row still present on A as tombstone");
    assert!(ref_a_after.deleted_at.is_some(), "ref tombstone must sync back to A");
    assert!(
        tasks::Entity::find_by_id(task_id)
            .one(dev_a.db())
            .await
            .unwrap()
            .is_some_and(|t| t.deleted_at.is_none()),
        "historical task must be preserved when directive line is removed"
    );

    // 5. Private note ref is hidden from other org members during pull_changes_scoped
    let other_user = repos
        .register_user("Colleague", "colleague-d13@example.com", "secret-pass", "UTC", "monday", true)
        .await
        .unwrap();
    let _ = repos.add_member(&other_user, org.id, Role::Employee).await.unwrap();
    let priv_note = svc_a
        .create_note(NewNote {
            organization_id: org.id,
            author_id: pair_a.user_id,
            visibility: NoteVisibility::Private,
            title: "私密笔记".into(),
            format: NoteFormat::Markdown,
            body: String::new(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: true,
            device_id: Some(dev_a.device_id().into()),
        })
        .await
        .unwrap();
    let mut priv_sink = CreatingSink(vec![]);
    let _ = svc_a
        .save_body(
            org.id,
            priv_note.id,
            "- [ ] 私密待办",
            "priv",
            pair_a.user_id,
            Some(dev_a.device_id()),
            &syntax,
            &mut priv_sink,
        )
        .await
        .unwrap();
    let _ = sync_once(dev_a.db(), dev_a.device_id(), org.id, pair_a.user_id, &srv.url, &token, 200)
        .await
        .expect("push private note ref");
    let pulled_other = kejian_sync::change_log::pull_changes_scoped(
        srv.backend.db(),
        org.id,
        0,
        200,
        Some(other_user.id),
        false,
    )
    .await
    .unwrap();
    assert!(
        !pulled_other
            .changes
            .iter()
            .any(|c| c.entity_type == "note_entity_ref"
                && c.payload_json.get("note_id").and_then(|v| v.as_str())
                    == Some(&priv_note.id.to_string())),
        "private note_entity_ref must not leak to other org members"
    );
}

#[tokio::test]
async fn rbac_rejected_push_protects_local_edit_and_records_last_error() {
    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (owner, org) = srv
        .backend
        .bootstrap_local_user("Owner", "owner-rej@example.com", "secret-pass")
        .await
        .unwrap();
    let owner_tok = repos.issue_token(&owner, "owner-dev").await.unwrap();
    let emp = repos
        .register_user("Emp", "emp-rej@example.com", "secret-pass", "UTC", "monday", true)
        .await
        .unwrap();
    let _ = repos.add_member(&emp, org.id, Role::Employee).await.unwrap();
    let emp_tok = repos.issue_token(&emp, "emp-dev").await.unwrap();

    // Owner creates project and syncs to server
    let ta = tempfile::tempdir().unwrap();
    let tb = tempfile::tempdir().unwrap();
    let dev_owner = connect_desktop(&ta, "owner-rej.sqlite", "dev-owner-rej").await;
    let dev_emp = connect_desktop(&tb, "emp-rej.sqlite", "dev-emp-rej").await;
    let pair_owner = pair_with_remote(dev_owner.db(), dev_owner.device_id(), &srv.url, &owner_tok, None)
        .await
        .unwrap();
    let pair_emp = pair_with_remote(dev_emp.db(), dev_emp.device_id(), &srv.url, &emp_tok, None)
        .await
        .unwrap();

    let proj_id = Uuid::new_v4();
    let now = Utc::now().naive_utc();
    projects::ActiveModel {
        id: Set(proj_id),
        name: Set("服务端原名".into()),
        color: Set("#2563EB".into()),
        is_public: Set(true),
        is_billable: Set(false),
        spent_time: Set(0),
        organization_id: Set(org.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        ..Default::default()
    }
    .insert(dev_owner.db())
    .await
    .unwrap();
    sync_once(dev_owner.db(), dev_owner.device_id(), org.id, pair_owner.user_id, &srv.url, &owner_tok, 200)
        .await
        .unwrap();
    sync_once(dev_emp.db(), dev_emp.device_id(), org.id, pair_emp.user_id, &srv.url, &emp_tok, 200)
        .await
        .unwrap();

    // Owner updates project on server (v2)
    let p_owner = projects::Entity::find_by_id(proj_id).one(dev_owner.db()).await.unwrap().unwrap();
    let mut am_o: projects::ActiveModel = p_owner.into();
    am_o = am_o.reset_all();
    am_o.name = Set("Owner 最新名".into());
    am_o.sync_seq = Set(0);
    am_o.update(dev_owner.db()).await.unwrap();
    sync_once(dev_owner.db(), dev_owner.device_id(), org.id, pair_owner.user_id, &srv.url, &owner_tok, 200)
        .await
        .unwrap();

    // Employee edits project locally (no projects:update permission) -> push Rejected
    let p_emp = projects::Entity::find_by_id(proj_id).one(dev_emp.db()).await.unwrap().unwrap();
    let mut am_e: projects::ActiveModel = p_emp.into();
    am_e = am_e.reset_all();
    am_e.name = Set("Emp 本地未推修改".into());
    am_e.sync_seq = Set(0);
    am_e.update(dev_emp.db()).await.unwrap();

    let sum_emp = sync_once(dev_emp.db(), dev_emp.device_id(), org.id, pair_emp.user_id, &srv.url, &emp_tok, 200)
        .await
        .expect("sync returns summary with rejected count");
    assert_eq!(sum_emp.rejected, 1, "employee project edit must be rejected");

    let p_emp_after = projects::Entity::find_by_id(proj_id).one(dev_emp.db()).await.unwrap().unwrap();
    assert_eq!(
        p_emp_after.name, "Emp 本地未推修改",
        "rejected local edit must not be silently overwritten by same-round pull"
    );
    let st = sync_state::Entity::find_by_id(org.id).one(dev_emp.db()).await.unwrap().unwrap();
    assert!(
        st.last_error.as_deref().is_some_and(|e| e.contains("拒绝")),
        "sync_state.last_error should record rejection: {:?}",
        st.last_error
    );
}

#[tokio::test]
async fn push_applied_without_applied_seq_returns_error() {
    use axum::{Json, Router, routing::post};

    let mock_app = Router::new().route(
        "/api/v1/sync/push",
        post(|| async {
            Json(serde_json::json!({
                "outcomes": [{
                    "applied_seq": null,
                    "new_version": 1,
                    "result": { "kind": "applied" }
                }]
            }))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let dev = connect_desktop(&tmp, "missing-seq.sqlite", "dev-missing-seq").await;
    let (user, org) = dev
        .bootstrap_local_user("MockUser", "mock-seq@example.com", "pw123456")
        .await
        .unwrap();
    let now = Utc::now().naive_utc();
    projects::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("PendingPush".into()),
        color: Set("#2563EB".into()),
        is_public: Set(true),
        is_billable: Set(false),
        spent_time: Set(0),
        organization_id: Set(org.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        ..Default::default()
    }
    .insert(dev.db())
    .await
    .unwrap();

    let err = sync_once(dev.db(), dev.device_id(), org.id, user.id, &url, "mock-tok", 200)
        .await
        .expect_err("Applied with applied_seq=null must error");
    assert!(
        err.to_string().contains("applied_seq"),
        "unexpected error: {err}"
    );
    let st = sync_state::Entity::find_by_id(org.id)
        .one(dev.db())
        .await
        .unwrap()
        .expect("sync_state saved");
    assert!(
        st.last_error.as_deref().is_some_and(|e| e.contains("applied_seq")),
        "last_error missing applied_seq: {:?}",
        st.last_error
    );
    handle.abort();
}

#[tokio::test]
async fn e2e_sync_status_chunked_push_and_progress_reporting() {
    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (alice, org) = srv
        .backend
        .bootstrap_local_user("ProgressOwner", "progress-e2e@example.com", "secret-pass")
        .await
        .expect("bootstrap");
    let token = repos.issue_token(&alice, "prog-tok").await.expect("token");

    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev = connect_desktop(&client_tmp, "prog_dev", "desktop-prog").await;
    let pair = pair_with_remote(dev.db(), dev.device_id(), &srv.url, &token, None)
        .await
        .expect("pair");
    assert_eq!(pair.org_id, org.id);

    // 1. 服务端先创建 1 个项目 + 1 个任务，探测初始远端统计
    let now = Utc::now().naive_utc();
    let proj_id = Uuid::new_v4();
    projects::ActiveModel {
        id: Set(proj_id),
        name: Set("进度测试项目".into()),
        color: Set("#0D9488".into()),
        is_public: Set(true),
        is_billable: Set(false),
        spent_time: Set(0),
        organization_id: Set(org.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        sync_seq: Set(0),
        sync_version: Set(1),
        ..Default::default()
    }
    .insert(srv.backend.db())
    .await
    .expect("srv project");
    let _srv_task = srv
        .backend
        .create_task(
            org.id,
            "服务端前置任务",
            Some(proj_id),
            None,
            Some(20),
            TaskStatus::Todo,
            0,
            None,
            None,
        )
        .await
        .expect("srv task");
    kejian_sync::publish_dirty_server_entities(srv.backend.db(), None, org.id, "server-e2e")
        .await
        .expect("publish srv");

    let probed = kejian_ui::sync_engine::probe_sync_status(
        dev.db(),
        org.id,
        pair.user_id,
        &srv.url,
        &token,
    )
    .await
    .expect("probe before sync");
    assert_eq!(probed.remote_total, Some(2));
    assert_eq!(probed.remote_projects, Some(1));
    assert_eq!(probed.remote_tasks, Some(1));
    assert_eq!(probed.remote_pending, Some(2));
    assert_eq!(probed.local_total, 0);

    // 2. 本地创建 105 个任务，触发 >100 条分批推送
    for i in 0..105 {
        dev.create_task(
            org.id,
            &format!("批量任务 {i}"),
            None,
            None,
            Some(10),
            TaskStatus::Todo,
            0,
            None,
            None,
        )
        .await
        .expect("local task");
    }

    let events = Arc::new(std::sync::Mutex::new(Vec::<kejian_ui::state::SyncProgressVm>::new()));
    let events_cb = Arc::clone(&events);
    let cb: kejian_ui::sync_engine::SyncProgressCb = Arc::new(move |vm| {
        events_cb.lock().expect("lock").push(vm);
    });
    let storage = Storage {
        local_disk: StorageDisk::Local {
            root: client_tmp.path().join("storage"),
        },
        public_disk: StorageDisk::Local {
            root: client_tmp.path().join("public"),
        },
        private_disk: StorageDisk::Local {
            root: client_tmp.path().join("private"),
        },
    };
    let summary = kejian_ui::sync_engine::sync_once_with_progress(
        dev.db(),
        dev.device_id(),
        org.id,
        pair.user_id,
        &srv.url,
        &token,
        50,
        &storage,
        Some(cb),
    )
    .await
    .expect("sync with progress");
    assert_eq!(summary.pushed, 105);
    assert_eq!(summary.pulled, 107);

    let log = events.lock().expect("lock").clone();
    assert!(log.len() >= 4, "expected multiple progress events, got {}", log.len());
    // 校验推送进度单调不减且最终达到 105/105
    let mut prev_pushed = 0u64;
    for ev in &log {
        assert!(ev.pushed_done >= prev_pushed);
        prev_pushed = ev.pushed_done;
    }
    assert_eq!(prev_pushed, 105);
    let last = log.last().expect("final event");
    assert!(!last.active);
    assert_eq!(last.phase, kejian_ui::state::SyncPhase::Done);
    assert_eq!(last.local_total, 107);
    assert_eq!(last.local_synced, 107);
    assert_eq!(last.local_pending, 0);
    assert_eq!(last.remote_total, Some(107));
    assert_eq!(last.remote_pending, Some(0));
    assert!((last.progress_ratio(true) - 1.0).abs() < 1e-6);

    // 3. 验证 Offscreen 渲染同步进度面板（宽屏空闲 + 窄屏同步中）无 panic
    {
        let mut app = kejian_ui::app::KejianApp::for_demo(kejian_ui::state::Tab::SyncConflicts, false);
        app.sync_progress = last.clone();
        let mut target = cpui::Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(kejian_ui::theme::build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);

        app.sync_progress.active = true;
        app.sync_progress.phase = kejian_ui::state::SyncPhase::Pushing;
        app.sync_progress.phase_detail = "推送批次 1/2（100/105）".into();
        app.sync_progress.pushed_done = 100;
        app.sync_progress.pushed_total = 105;
        app.sync_progress.done_items = 100;
        app.sync_progress.total_items = 107;
        app.sync_progress.items_per_sec = 42.5;
        app.sync_progress.bytes_per_sec = 512.0 * 1024.0;
        app.sync_progress.eta_secs = Some(0.2);
        let mut narrow = cpui::Offscreen::new(900.0, 700.0, 1.0).expect("narrow offscreen");
        ctx.frame(&mut narrow, &mut app);
    }
}

#[tokio::test]
async fn e2e_publish_local_org_preserves_uuid_realigns_ownership_and_syncs() {
    use kejian_core::entities::{gamification_profiles, members, organizations};
    use kejian_core::repository::LocalizationDefaults;
    use kejian_sync::client::HttpSyncClient;
    use kejian_ui::sync_engine::{
        build_http_transport, inspect_remote_binding, publish_local_org_to_remote,
        sync_once_with_progress,
    };

    let srv = spawn_test_server().await;
    let repos = srv.backend.repos();
    let (alice, alice_default_org) = srv
        .backend
        .bootstrap_local_user("Alice", "alice-pub@example.com", "secret-pass")
        .await
        .expect("bootstrap alice");
    let (bob, _bob_org) = srv
        .backend
        .bootstrap_local_user("Bob", "bob-pub@example.com", "secret-pass")
        .await
        .expect("bootstrap bob");
    let alice_tok = repos
        .issue_token(&alice, "alice-pub-tok")
        .await
        .expect("alice token");
    let bob_tok = repos
        .issue_token(&bob, "bob-pub-tok")
        .await
        .expect("bob token");

    let client_tmp = tempfile::tempdir().expect("client tempdir");
    let dev = connect_desktop(&client_tmp, "pub_local_dev", "desktop-pub").await;
    let local_storage = temp_local_storage(&client_tmp, "pub_store");

    // 1. 本地创建未绑定空间「研发」，包含公开含图笔记、私密笔记、任务、工时与修为档案
    let (local_user, _local_default_org) = dev
        .bootstrap_local_user("本地用户", "local@kejian.local", "local-pass")
        .await
        .expect("local bootstrap");
    let local_org = dev
        .repos()
        .create_organization("研发", &local_user, false, Some("CNY"), &LocalizationDefaults::default())
        .await
        .expect("create local org");
    let local_member = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(local_org.id))
        .filter(members::Column::UserId.eq(local_user.id))
        .one(dev.db())
        .await
        .expect("query local member")
        .expect("local member exists");

    const TEST_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";
    let (img_url, _) = kejian_notes::image_store::save_note_image(&local_storage, local_org.id, TEST_PNG)
        .expect("save local image");
    let img_filename = img_url.rsplit('/').next().expect("img filename").to_string();
    let svc = NotesService::new(dev.db().clone());
    let org_note = svc
        .create_note(NewNote {
            organization_id: local_org.id,
            author_id: local_user.id,
            visibility: NoteVisibility::Org,
            title: "研发公开含图笔记".into(),
            format: NoteFormat::Docxml,
            body: kejian_notes::engine::markdown_to_docxml(
                &format!("# 研发公开含图笔记\n\n![图]({img_url})\n"),
                "研发公开含图笔记",
            ),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some(dev.device_id().into()),
        })
        .await
        .expect("create org note");
    let priv_note = svc
        .create_note(NewNote {
            organization_id: local_org.id,
            author_id: local_user.id,
            visibility: NoteVisibility::Private,
            title: "研发私密笔记".into(),
            format: NoteFormat::Markdown,
            body: "仅作者可见的私密内容".into(),
            project_id: None,
            task_id: None,
            time_entry_id: None,
            parent_note_id: None,
            tags: vec![],
            auto_extract_tasks: false,
            device_id: Some(dev.device_id().into()),
        })
        .await
        .expect("create private note");
    let local_task = dev
        .create_task(
            local_org.id,
            "研发核心任务",
            None,
            None,
            Some(60),
            TaskStatus::Todo,
            500,
            Some(local_member.id),
            None,
        )
        .await
        .expect("create local task");
    let now_utc = Utc::now();
    let local_entry = dev
        .start_timer(
            local_org.id,
            local_user.id,
            local_member.id,
            None,
            Some(local_task.id),
            "研发专注计时",
            now_utc - Duration::minutes(25),
            vec![],
        )
        .await
        .expect("start timer");
    dev.stop_timer(local_org.id, local_entry.id, Some(now_utc))
        .await
        .expect("stop timer");
    let now_naive = now_utc.naive_utc();
    let profile = gamification_profiles::ActiveModel {
        id: Set(Uuid::new_v4()),
        organization_id: Set(local_org.id),
        user_id: Set(local_user.id),
        enabled: Set(true),
        forgiving_mode: Set(true),
        level: Set(2),
        xp: Set(120),
        hp: Set(100),
        max_hp: Set(100),
        coins: Set(50),
        total_focus_xp_minutes: Set(25),
        streak_freeze_count: Set(1),
        last_settled_date: Set(None),
        created_at: Set(Some(now_naive)),
        updated_at: Set(Some(now_naive)),
        sync_seq: Set(0),
        sync_version: Set(1),
        deleted_at: Set(None),
        last_modified_by: Set(Some(local_user.id)),
        last_device_id: Set(Some(dev.device_id().into())),
    }
    .insert(dev.db())
    .await
    .expect("insert gamification profile");

    // 2. 只读探测：远端无「研发」，且返回 alice 的默认组织供显式选择
    let insp = inspect_remote_binding(dev.db(), local_org.id, local_user.id, &srv.url, &alice_tok)
        .await
        .expect("inspect binding");
    assert!(!insp.remote_has_current);
    assert_eq!(insp.local_org_name, "研发");
    assert_eq!(insp.local_item_count, 5);
    assert!(insp.remote_orgs.iter().any(|(id, _, _)| *id == alice_default_org.id));

    // 3. 发布「研发」至远端：保留 UUID/名称，并原子对齐本地归属至 alice
    let paired = publish_local_org_to_remote(
        dev.db(),
        dev.device_id(),
        local_org.id,
        &srv.url,
        &alice_tok,
    )
    .await
    .expect("publish local org");
    assert_eq!(paired.org_id, local_org.id);
    assert_eq!(paired.user_id, alice.id);
    assert_eq!(paired.org_name, "研发");

    let srv_org = organizations::Entity::find_by_id(local_org.id)
        .one(srv.backend.db())
        .await
        .expect("srv org query")
        .expect("srv org exists");
    assert_eq!(srv_org.name, "研发");
    assert_eq!(srv_org.user_id, alice.id);

    // 验证本地实体归属已对齐且旧本地成员已软删
    let org_note_after = notes::Entity::find_by_id(org_note.id)
        .one(dev.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(org_note_after.author_id, alice.id);
    let priv_note_after = notes::Entity::find_by_id(priv_note.id)
        .one(dev.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(priv_note_after.author_id, alice.id);
    let task_after = tasks::Entity::find_by_id(local_task.id)
        .one(dev.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task_after.assignee_id, Some(paired.member_id));
    let entry_after = time_entries::Entity::find_by_id(local_entry.id)
        .one(dev.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry_after.user_id, alice.id);
    assert_eq!(entry_after.member_id, paired.member_id);
    let gp_after = gamification_profiles::Entity::find_by_id(profile.id)
        .one(dev.db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gp_after.user_id, alice.id);
    let old_member_after = members::Entity::find_by_id(local_member.id)
        .one(dev.db())
        .await
        .unwrap()
        .unwrap();
    assert!(old_member_after.deleted_at.is_some());

    // 4. 幂等重试 OK；跨账号同 UUID 返回 Forbidden
    let transport = build_http_transport().expect("transport");
    let alice_client = HttpSyncClient::new(&srv.url, &alice_tok, transport.as_ref());
    alice_client
        .create_remote_organization(local_org.id, "研发", Some("CNY"))
        .await
        .expect("idempotent retry");
    let bob_client = HttpSyncClient::new(&srv.url, &bob_tok, transport.as_ref());
    let bob_err = bob_client
        .create_remote_organization(local_org.id, "抢占", Some("CNY"))
        .await
        .expect_err("cross account should fail");
    assert!(
        matches!(bob_err, kejian_core::KejianError::Forbidden(_)),
        "expected Forbidden, got {bob_err:?}"
    );

    // 5. 全量同步：零拒绝、零冲突，且公开/私密笔记、图片、任务、工时、修为档案均已上云
    let summary = sync_once_with_progress(
        dev.db(),
        dev.device_id(),
        local_org.id,
        alice.id,
        &srv.url,
        &alice_tok,
        50,
        &local_storage,
        None,
    )
    .await
    .expect("sync published org");
    assert_eq!(summary.rejected, 0);
    assert_eq!(summary.conflicts, 0);
    assert_eq!(summary.images_uploaded, 1);
    assert!(srv.storage.exists("local", &format!("{}/notes/{img_filename}", local_org.id)));
    assert!(
        notes::Entity::find_by_id(org_note.id)
            .one(srv.backend.db())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        notes::Entity::find_by_id(priv_note.id)
            .one(srv.backend.db())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        tasks::Entity::find_by_id(local_task.id)
            .one(srv.backend.db())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        time_entries::Entity::find_by_id(local_entry.id)
            .one(srv.backend.db())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        gamification_profiles::Entity::find_by_id(profile.id)
            .one(srv.backend.db())
            .await
            .unwrap()
            .is_some()
    );

    // 6. Offscreen 验证选择远端空间弹窗亮/暗双主题渲染无 panic
    for dark in [false, true] {
        let mut app = kejian_ui::app::KejianApp::for_demo(kejian_ui::state::Tab::SyncConflicts, dark);
        app.pending_sync_bind_choice = Some(kejian_ui::state::SyncBindChoiceVm {
            remote_url: srv.url.clone(),
            token: "tok".into(),
            remote_user_name: "Alice".into(),
            local_org_id: local_org.id,
            local_org_name: "研发".into(),
            local_item_count: 14267,
            remote_orgs: vec![kejian_ui::state::RemoteOrgChoiceVm {
                id: alice_default_org.id,
                name: "默认空间".into(),
                role: "owner".into(),
            }],
            sync_after_bind: true,
        });
        app.show_sync_bind_choice_modal = true;
        let mut target = cpui::Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(kejian_ui::theme::build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
    }
}
