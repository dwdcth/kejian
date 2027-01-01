use std::io::{Cursor, Write};
use std::path::PathBuf;

use sea_orm::{
    ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend, EntityTrait,
    QueryFilter, Statement,
};
use kejian_core::backend::KejianBackend;
use kejian_core::entities::{projects, task_dependencies, tasks, time_entries};
use kejian_import::{ImportKind, ImportOptions, run_import_bytes, run_import_path};
use kejian_notes::entities::{note_links, note_revisions, notes};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, content) in files {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[tokio::test]
async fn pagico3_import_dry_run_inbox_cycle_skip_and_idempotency() {
    let tmp = TempDirGuard::new("kejian-test-pagico3");
    let db_path = tmp.path.join("pagico3.sqlite");
    let mut conn_opts = ConnectOptions::new(format!("sqlite://{}?mode=rwc", db_path.display()));
    conn_opts.max_connections(1).sqlx_logging(false);
    let src_db = Database::connect(conn_opts).await.unwrap();

    for sql in [
        "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT, color TEXT, code TEXT)",
        "CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT, project_id TEXT, status TEXT, estimate_minutes INTEGER, priority INTEGER)",
        "CREATE TABLE time_records (id TEXT PRIMARY KEY, task_id TEXT, project_id TEXT, description TEXT, start_at TEXT, duration_seconds INTEGER, billable INTEGER)",
        "CREATE TABLE project_edges (predecessor_id TEXT, successor_id TEXT, predecessor_type TEXT, successor_type TEXT, dep_type TEXT, lag_minutes INTEGER)",
        "INSERT INTO projects VALUES ('p1', 'Launch', '#11aa55', 'P-1')",
        "INSERT INTO tasks VALUES ('t_inbox', 'Loose thought', NULL, 'todo', 30, 1)",
        "INSERT INTO tasks VALUES ('t1', 'Spec', 'p1', 'done', 60, 2)",
        "INSERT INTO tasks VALUES ('t2', 'Build', 'p1', 'doing', 120, 3)",
        "INSERT INTO tasks VALUES ('t3', 'Ship', 'p1', 'todo', 45, 4)",
        "INSERT INTO time_records VALUES ('r1', 't1', 'p1', 'Drafted spec', '2025-04-01T09:00:00Z', 3600, 1)",
        "INSERT INTO project_edges VALUES ('t1', 't2', 'task', 'task', 'FS', 0)",
        "INSERT INTO project_edges VALUES ('t2', 't3', 'task', 'task', 'FS', 15)",
        // Cycle edge: t3 -> t1 closes t1 -> t2 -> t3 -> t1
        "INSERT INTO project_edges VALUES ('t3', 't1', 'task', 'task', 'FS', 0)",
    ] {
        src_db
            .execute(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await
            .unwrap();
    }
    src_db.close().await.unwrap();

    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Owner", "owner@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();

    // Dry run must write nothing
    let dry_opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: true,
        storage: None,
    };
    let dry = run_import_path(db, ImportKind::Pagico3, &db_path, &dry_opts)
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.projects_created, 1);
    assert_eq!(dry.tasks_created, 4);
    assert_eq!(dry.time_entries_created, 1);
    assert_eq!(dry.dependencies_created, 2);
    assert!(dry.warnings.iter().any(|w| w.contains("成环")));
    assert!(
        tasks::Entity::find()
            .filter(tasks::Column::OrganizationId.eq(org.id))
            .all(db)
            .await
            .unwrap()
            .is_empty()
    );

    // Real import from path
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };
    let res = run_import_path(db, ImportKind::Pagico3, &db_path, &opts)
        .await
        .unwrap();
    assert_eq!(res.projects_created, 1);
    assert_eq!(res.tasks_created, 4);
    assert_eq!(res.time_entries_created, 1);
    assert_eq!(res.dependencies_created, 2);
    assert!(res.warnings.iter().any(|w| w.contains("成环")));

    let all_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    assert!(
        all_tasks
            .iter()
            .any(|t| t.name == "Loose thought" && t.project_id.is_none()),
        "inbox semantics must be preserved"
    );
    let all_projects = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    assert_eq!(all_projects.len(), 1);
    let all_entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    assert_eq!(all_entries.len(), 1);
    assert_eq!(all_entries[0].get_duration_seconds(), Some(3600));
    let all_deps = task_dependencies::Entity::find()
        .filter(task_dependencies::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    assert_eq!(all_deps.len(), 2);

    // Second import via bytes must be idempotent
    let raw_bytes = std::fs::read(&db_path).unwrap();
    let res2 = run_import_bytes(db, ImportKind::Pagico3, &raw_bytes, &opts)
        .await
        .unwrap();
    assert_eq!(res2.projects_created, 0);
    assert_eq!(res2.tasks_created, 0);
    assert_eq!(res2.time_entries_created, 0);
    assert_eq!(res2.dependencies_created, 0);
    assert!(res2.skipped_existing >= 8);
}

#[tokio::test]
async fn quiet_md_import_skips_symlinks_preserves_history_and_is_idempotent() {
    let lib = TempDirGuard::new("kejian-test-quiet");
    let outside = TempDirGuard::new("kejian-test-outside");
    let secret_file = outside.path.join("secret.md");
    std::fs::write(&secret_file, "# Secret\nShould never be imported").unwrap();

    let work_dir = lib.path.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(
        work_dir.join("spec.md"),
        "---\ntitle: Spec Note\ntags: [design, v1]\n---\n\nSee [[Target]]\n",
    )
    .unwrap();
    std::fs::write(lib.path.join("Target.md"), "# Target\nLinked target.\n").unwrap();

    // Metadata + history snapshot for work/spec.md
    let meta_dir = lib.path.join(".quiet").join("meta");
    let hist_dir = lib.path.join(".quiet").join("history").join("doc12345");
    std::fs::create_dir_all(&meta_dir).unwrap();
    std::fs::create_dir_all(&hist_dir).unwrap();
    std::fs::write(
        meta_dir.join("device1.json"),
        r#"{"items":{"doc12345":{"path":["work/spec.md",1710000000000]}}}"#,
    )
    .unwrap();
    std::fs::write(
        hist_dir.join("1710000000000-aabbccdd.md"),
        "Old draft content\n",
    )
    .unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret_file, lib.path.join("leak.md")).unwrap();

    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Writer", "writer@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();

    // Dry run
    let dry_opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: true,
        storage: None,
    };
    let dry = run_import_path(db, ImportKind::QuietMd, &lib.path, &dry_opts)
        .await
        .unwrap();
    assert!(dry.notes_created >= 3); // folder "work" + spec.md + Target.md
    assert!(dry.note_revisions_created >= 4); // initial revisions + history snapshot
    assert!(
        notes::Entity::find()
            .filter(notes::Column::OrganizationId.eq(org.id))
            .all(db)
            .await
            .unwrap()
            .is_empty()
    );

    // Real import
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };
    let res = run_import_path(db, ImportKind::QuietMd, &lib.path, &opts)
        .await
        .unwrap();
    assert_eq!(res.notes_created, 3);
    #[cfg(unix)]
    assert!(res.warnings.iter().any(|w| w.contains("符号链接")));

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    assert!(!all_notes.iter().any(|n| n.title == "secret" || n.body.contains("never be imported")));
    let spec_note = all_notes
        .iter()
        .find(|n| n.title == "Spec Note")
        .expect("spec note");
    assert!(spec_note.parent_note_id.is_some(), "nested folder hierarchy preserved");
    assert_eq!(spec_note.tags_list(), vec!["design", "v1"]);

    let revs = note_revisions::Entity::find()
        .filter(note_revisions::Column::NoteId.eq(spec_note.id))
        .all(db)
        .await
        .unwrap();
    assert!(
        revs.iter().any(|r| r.body.contains("Old draft content")),
        "history revision preserved"
    );

    // Idempotent second import
    let res2 = run_import_path(db, ImportKind::QuietMd, &lib.path, &opts)
        .await
        .unwrap();
    assert_eq!(res2.notes_created, 0);
    assert_eq!(res2.note_revisions_created, 0);
    assert!(res2.skipped_existing >= 4);

    // Invalid bytes rejected cleanly
    assert!(
        run_import_bytes(db, ImportKind::QuietMd, b"not a zip archive", &opts)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn siyuan_dir_and_zip_import_convert_refs_hierarchy_and_guard_zip_slip() {
    let dir = TempDirGuard::new("kejian-test-siyuan");
    let nb = dir.path.join("nb1");
    let meta = nb.join(".siyuan");
    let parent_id = "20250101120000-aaaaaaa";
    let child_id = "20250102120000-bbbbbbb";
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::create_dir_all(nb.join(parent_id)).unwrap();
    std::fs::write(meta.join("conf.json"), r#"{"name":"Knowledge"}"#).unwrap();

    let lang_b64 = encode_base64(b"rust");
    let parent_sy = serde_json::json!({
        "ID": parent_id,
        "Type": "NodeDocument",
        "Properties": {
            "id": parent_id,
            "title": "Architecture",
            "tags": "arch, core",
            "custom-owner": "team-a"
        },
        "Children": [
            {
                "Type": "NodeHeading",
                "HeadingLevel": 2,
                "Children": [{ "Type": "NodeText", "Data": "Overview" }]
            },
            {
                "Type": "NodeParagraph",
                "Children": [
                    { "Type": "NodeText", "Data": "Check " },
                    {
                        "Type": "NodeTextMark",
                        "TextMarkType": "block-ref",
                        "TextMarkBlockRefID": child_id,
                        "TextMarkTextContent": "Details"
                    },
                    { "Type": "NodeText", "Data": " and ((20250102120000-bbbbbbb \"Extra Anchor\"))." }
                ]
            },
            {
                "Type": "NodeList",
                "ListData": { "Typ": 3 },
                "Children": [
                    {
                        "Type": "NodeListItem",
                        "ListData": { "Typ": 3 },
                        "Children": [
                            { "Type": "NodeTaskListItemMarker", "TaskListItemChecked": true },
                            { "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "Done step" }] }
                        ]
                    }
                ]
            },
            {
                "Type": "NodeCodeBlock",
                "CodeBlockInfo": lang_b64,
                "Children": [
                    { "Type": "NodeCodeBlockCode", "Data": "fn main() {}\n" }
                ]
            },
            {
                "Type": "NodeTable",
                "Children": [
                    {
                        "Type": "NodeTableHead",
                        "Children": [{
                            "Type": "NodeTableRow",
                            "Children": [
                                { "Type": "NodeTableCell", "Children": [{ "Type": "NodeText", "Data": "Key" }] },
                                { "Type": "NodeTableCell", "Children": [{ "Type": "NodeText", "Data": "Val" }] }
                            ]
                        }]
                    },
                    {
                        "Type": "NodeTableRow",
                        "Children": [
                            { "Type": "NodeTableCell", "Children": [{ "Type": "NodeText", "Data": "A" }] },
                            { "Type": "NodeTableCell", "Children": [{ "Type": "NodeText", "Data": "1" }] }
                        ]
                    }
                ]
            }
        ]
    });
    let child_sy = serde_json::json!({
        "ID": child_id,
        "Type": "NodeDocument",
        "Properties": {
            "id": child_id,
            "title": "Details"
        },
        "Children": [
            {
                "Type": "NodeParagraph",
                "Children": [{ "Type": "NodeText", "Data": "Child document body." }]
            }
        ]
    });

    let parent_bytes = serde_json::to_vec(&parent_sy).unwrap();
    let child_bytes = serde_json::to_vec(&child_sy).unwrap();
    std::fs::write(nb.join(format!("{parent_id}.sy")), &parent_bytes).unwrap();
    std::fs::write(nb.join(parent_id).join(format!("{child_id}.sy")), &child_bytes).unwrap();

    // Directory import
    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("SyUser", "sy@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };
    let res = run_import_path(db, ImportKind::Siyuan, &dir.path, &opts)
        .await
        .unwrap();
    assert_eq!(res.notes_created, 3); // notebook folder + parent + child

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    let arch = all_notes
        .iter()
        .find(|n| n.title == "Architecture")
        .expect("Architecture note");
    let details = all_notes
        .iter()
        .find(|n| n.title == "Details")
        .expect("Details note");
    assert_eq!(details.parent_note_id, Some(arch.id));
    assert!(arch.parent_note_id.is_some(), "notebook folder parent set");
    assert_eq!(arch.tags_list(), vec!["arch", "core"]);
    assert!(arch.body.contains("[[Details]]"));
    assert!(arch.body.contains("[[Extra Anchor]]"));
    assert!(arch.body.contains("- [x] Done step"));
    assert!(arch.body.contains("```rust\nfn main() {}\n```"));
    assert!(arch.body.contains("| Key | Val |"));
    assert!(arch.body.contains("custom-owner"));

    // Wiki-link resolution populated note_links
    let links = note_links::Entity::find()
        .filter(note_links::Column::SourceNoteId.eq(arch.id))
        .all(db)
        .await
        .unwrap();
    assert!(links.iter().any(|l| l.target_note_id == Some(details.id)));

    // Idempotent re-import
    let res2 = run_import_path(db, ImportKind::Siyuan, &dir.path, &opts)
        .await
        .unwrap();
    assert_eq!(res2.notes_created, 0);
    assert_eq!(res2.skipped_existing, 3);

    // ZIP import into fresh DB
    let zip_bytes = make_zip(&[
        ("nb1/.siyuan/conf.json", br#"{"name":"Knowledge"}"#),
        (&format!("nb1/{parent_id}.sy"), &parent_bytes),
        (&format!("nb1/{parent_id}/{child_id}.sy"), &child_bytes),
    ]);
    let zip_backend = KejianBackend::connect_memory().await.unwrap();
    let (zu, zo) = zip_backend
        .bootstrap_local_user("ZipUser", "zu@example.com", "password123")
        .await
        .unwrap();
    let zres = run_import_bytes(
        zip_backend.db(),
        ImportKind::Siyuan,
        &zip_bytes,
        &ImportOptions {
            organization_id: zo.id,
            actor_user_id: zu.id,
            dry_run: false,
            storage: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(zres.notes_created, 3);

    // Zip Slip negative test
    let evil_zip = make_zip(&[("../escape.sy", &child_bytes)]);
    assert!(
        run_import_bytes(
            zip_backend.db(),
            ImportKind::Siyuan,
            &evil_zip,
            &ImportOptions {
                organization_id: zo.id,
                actor_user_id: zu.id,
                dry_run: false,
                storage: None,
            },
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn cross_org_email_never_contaminates_and_cjk_harvest_users_distinct() {
    use kejian_core::entities::members;

    let backend = KejianBackend::connect_memory().await.unwrap();
    let db = backend.db();
    let (alice, _org_a) = backend
        .bootstrap_local_user("Alice", "alice-real@example.com", "pw123456")
        .await
        .unwrap();
    let (bob, org_b) = backend
        .bootstrap_local_user("Bob", "bob-owner@example.com", "pw123456")
        .await
        .unwrap();

    // 1. Toggl CSV 携带 Org A 真实用户 Alice 的邮箱导入 Org B → 不得把 Alice 拉入 Org B
    let csv = concat!(
        "User,Email,Client,Project,Task,Description,Billable,Start date,Start time,End date,End time,Duration,Tags\n",
        "Alice Fake,alice-real@example.com,,ProjX,,Work,No,2026-01-01,09:00:00,2026-01-01,10:00:00,01:00:00,\n",
    );
    let _res = run_import_bytes(
        db,
        ImportKind::TogglTimeEntries,
        csv.as_bytes(),
        &ImportOptions {
            organization_id: org_b.id,
            actor_user_id: bob.id,
            dry_run: false,
            storage: None,
        },
    )
    .await
    .unwrap();
    let alice_in_b = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(org_b.id))
        .filter(members::Column::UserId.eq(alice.id))
        .one(db)
        .await
        .unwrap();
    assert!(
        alice_in_b.is_none(),
        "real user from org A must never be pulled into org B during import"
    );

    // 2. Harvest CSV 两个不同中文姓名（ASCII slug 均为空）→ 必须映射到 2 个独立成员
    let harvest = concat!(
        "Date,Hours,Client,Project,Task,Billable?,First Name,Last Name,Notes\n",
        "2026-01-02,1.5,C,P,T1,Yes,张,三,work1\n",
        "2026-01-02,2.0,C,P,T2,Yes,李,四,work2\n",
    );
    let hres = run_import_bytes(
        db,
        ImportKind::HarvestTimeEntries,
        harvest.as_bytes(),
        &ImportOptions {
            organization_id: org_b.id,
            actor_user_id: bob.id,
            dry_run: false,
            storage: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(hres.users_created, 2, "distinct CJK Harvest names must not collide");
    let entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org_b.id))
        .filter(time_entries::Column::Description.is_in(["work1", "work2"]))
        .all(db)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0].user_id, entries[1].user_id);
}

#[tokio::test]
async fn pagico3_soft_deleted_task_revives_on_reimport() {
    use sea_orm::{ActiveModelTrait, Set};

    let dir = TempDirGuard::new("kejian-pagico-revive");
    let db_path = dir.path.join("pagico.db");
    {
        let mut opts = ConnectOptions::new(format!("sqlite://{}?mode=rwc", db_path.display()));
        opts.max_connections(1);
        let src = Database::connect(opts).await.unwrap();
        for sql in [
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT, color TEXT, is_billable INTEGER, archived INTEGER);",
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, project_id TEXT, name TEXT, status TEXT, priority INTEGER, estimate_minutes INTEGER);",
            "INSERT INTO projects VALUES ('p1', 'Alpha', '#3B6EF5', 1, 0);",
            "INSERT INTO tasks VALUES ('t1', 'p1', 'Revive Me', 'todo', 10, 60);",
        ] {
            src.execute(Statement::from_string(DatabaseBackend::Sqlite, sql.to_string()))
                .await
                .unwrap();
        }
        src.close().await.unwrap();
    }

    let backend = KejianBackend::connect_memory().await.unwrap();
    let db = backend.db();
    let (user, org) = backend
        .bootstrap_local_user("PUser", "p-revive@example.com", "pw123456")
        .await
        .unwrap();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };

    let r1 = run_import_path(db, ImportKind::Pagico3, &db_path, &opts)
        .await
        .unwrap();
    assert_eq!(r1.tasks_created, 1);

    // 软删任务和项目
    let t = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(org.id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut tam: tasks::ActiveModel = t.clone().into();
    tam.deleted_at = Set(Some(chrono::Utc::now().naive_utc()));
    tam.update(db).await.unwrap();

    // 重导应复活原 deterministic ID 而不是主键冲突
    let r2 = run_import_path(db, ImportKind::Pagico3, &db_path, &opts)
        .await
        .unwrap();
    assert_eq!(r2.tasks_created, 1);
    let revived = tasks::Entity::find_by_id(t.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert!(revived.deleted_at.is_none());
}

#[tokio::test]
async fn siyuan_prose_parens_stay_literal_and_harvest_rejects_bad_hours() {
    use kejian_import::siyuan::convert_markdown_refs_and_ial;
    use std::collections::HashMap;

    let converted = convert_markdown_refs_and_ial(
        r#"普通注释 ((word)) 保持原样，引用 ((20260101120000-abcdefg "Anchor")) 转双链。"#,
        &HashMap::new(),
    );
    assert!(
        converted.contains("((word))"),
        "prose double-parens should stay literal: {converted}"
    );
    assert!(
        converted.contains("[[Anchor]]"),
        "block ref with anchor should convert: {converted}"
    );

    let backend = KejianBackend::connect_memory().await.unwrap();
    let db = backend.db();
    let (user, org) = backend
        .bootstrap_local_user("HUser", "h-bad@example.com", "pw123456")
        .await
        .unwrap();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };

    for bad_hours in ["-1.5", "NaN"] {
        let csv = format!(
            "Date,Client,Project,Project Code,Task,Notes,Hours,Billable?,Invoiced?,First Name,Last Name\n2026-01-01,C,P,PC,T,note,{bad_hours},Yes,No,A,B\n"
        );
        let err = run_import_bytes(db, ImportKind::HarvestTimeEntries, csv.as_bytes(), &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(err, kejian_core::KejianError::BadRequest(_)),
            "expected BadRequest for Hours={bad_hours}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn quiet_md_soft_deleted_note_is_not_revived_on_reimport() {
    use sea_orm::{ActiveModelTrait, Set};

    let dir = TempDirGuard::new("kejian-qmd-no-revive");
    let note_id = Uuid::new_v4();
    let note_path = dir.path.join("kept.md");
    std::fs::write(
        &note_path,
        format!("---\nid: {note_id}\ntitle: Keep Deleted\n---\n\noriginal body\n"),
    )
    .unwrap();

    let backend = KejianBackend::connect_memory().await.unwrap();
    let db = backend.db();
    let (user, org) = backend
        .bootstrap_local_user("QUser", "q-norevive@example.com", "pw123456")
        .await
        .unwrap();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };

    let r1 = run_import_path(db, ImportKind::QuietMd, &dir.path, &opts)
        .await
        .unwrap();
    assert_eq!(r1.notes_created, 1);

    let existing = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let note_id = existing.id;
    let mut am: notes::ActiveModel = existing.into();
    am.deleted_at = Set(Some(chrono::Utc::now().naive_utc()));
    am.update(db).await.unwrap();

    // dry_run 与真实重导均不得复活软删笔记
    let dry_opts = ImportOptions {
        dry_run: true,
        ..opts.clone()
    };
    let rd = run_import_path(db, ImportKind::QuietMd, &dir.path, &dry_opts)
        .await
        .unwrap();
    assert_eq!(rd.skipped_existing, 1);

    let r2 = run_import_path(db, ImportKind::QuietMd, &dir.path, &opts)
        .await
        .unwrap();
    assert_eq!(r2.skipped_existing, 1);

    let after = notes::Entity::find_by_id(note_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after.deleted_at.is_some(),
        "soft-deleted quiet_md note must stay deleted on reimport"
    );
}

#[test]
fn solidtime_parse_csv_decimal_supports_thousands_and_eu_comma() {
    use kejian_import::solidtime::parse_csv_decimal;

    assert_eq!(parse_csv_decimal("1,250"), Some(1250.0));
    assert_eq!(parse_csv_decimal("1,234.56"), Some(1234.56));
    assert_eq!(parse_csv_decimal("1.234,56"), Some(1234.56));
    assert_eq!(parse_csv_decimal("1,234,567"), Some(1234567.0));
    assert_eq!(parse_csv_decimal("0,50"), Some(0.5));
    assert_eq!(parse_csv_decimal("0,500"), Some(0.5));
    assert_eq!(parse_csv_decimal("1,5"), Some(1.5));
    assert_eq!(parse_csv_decimal("invalid"), None);
}

#[tokio::test]
async fn siyuan_is_default_import_kind() {
    assert_eq!(ImportKind::all()[0].kind, ImportKind::Siyuan);
    assert_eq!(ImportKind::all()[0].key, "siyuan");
}

#[tokio::test]
async fn siyuan_attribute_view_databases_import_from_dir_zip_and_standalone_json() {
    use kejian_notes::database::parse_inline_db;
    use kejian_notes::engine::parse_docxml;
    use kejian_notes::fdl_core::model::BlockKind;
    use kejian_notes::fdl_core::table::{FieldType, Rollup, Stat, Value as TVal, ViewKind};

    let setup_backend = || async {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (user, org) = backend
            .bootstrap_local_user("Owner", "owner@example.com", "password123")
            .await
            .unwrap();
        (backend, org, user)
    };
    let (backend, org, user) = setup_backend().await;
    let db = backend.db();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };

    let dir = TempDirGuard::new("kejian-test-siyuan-av");
    let root = &dir.path;
    let nb = root.join("nb");
    let av_dir = root.join("storage").join("av");
    std::fs::create_dir_all(nb.join(".siyuan")).unwrap();
    std::fs::create_dir_all(&av_dir).unwrap();
    std::fs::write(nb.join(".siyuan/conf.json"), r#"{"name":"数据库笔记本"}"#).unwrap();

    let av_a_id = "20250201100000-avaaaaa";
    let av_b_id = "20250201100001-avbbbbb";
    let doc_id = "20250202100000-docaaaa";
    let bound_id = "20250203100000-boundaa";
    let missing_av_id = "20250209100000-missing";

    // 子表 B（被 A 关联并汇总金额）
    let av_b = serde_json::json!({
        "id": av_b_id,
        "name": "成本明细",
        "keyIDs": ["kb1", "kb2"],
        "keyValues": [
            {
                "key": { "id": "kb1", "name": "事项", "type": "block" },
                "values": [
                    { "blockID": "rb1", "block": { "content": "服务器" } },
                    { "blockID": "rb2", "block": { "content": "设计" } }
                ]
            },
            {
                "key": { "id": "kb2", "name": "费用", "type": "number", "numberFormat": "CNY" },
                "values": [
                    { "blockID": "rb1", "number": { "content": 100.0, "isNotEmpty": true } },
                    { "blockID": "rb2", "number": { "content": 250.0, "isNotEmpty": true } }
                ]
            }
        ],
        "views": [{ "id": "vb1", "name": "明细表", "type": "table", "table": { "columns": [{ "id": "kb1" }, { "id": "kb2" }] } }]
    });

    // 主表 A（涵盖多种字段、日期区间、单选/多选、关联、汇总、看板视图、排序与统计）
    let av_a = serde_json::json!({
        "id": av_a_id,
        "name": "项目清单",
        "viewID": "va2",
        "keyIDs": ["k_blk", "k_txt", "k_num", "k_date", "k_sel", "k_msel", "k_chk", "k_url", "k_rel", "k_roll"],
        "keyValues": [
            {
                "key": { "id": "k_blk", "name": "项目名", "type": "block" },
                "values": [
                    { "blockID": "ra1", "isDetached": false, "block": { "id": bound_id, "content": "" } }
                ]
            },
            {
                "key": { "id": "k_txt", "name": "备注", "type": "text" },
                "values": [{ "blockID": "ra1", "text": { "content": "核心项目" } }]
            },
            {
                "key": { "id": "k_num", "name": "预算", "type": "number", "numberFormat": "CNY" },
                "values": [{ "blockID": "ra1", "number": { "content": 5000.0, "isNotEmpty": true } }]
            },
            {
                "key": { "id": "k_date", "name": "周期", "type": "date" },
                "values": [{
                    "blockID": "ra1",
                    "date": {
                        "content": 1738368000000_i64,
                        "content2": 1738454400000_i64,
                        "hasEndDate": true,
                        "isNotEmpty": true,
                        "isNotEmpty2": true,
                        "isNotTime": true
                    }
                }]
            },
            {
                "key": { "id": "k_sel", "name": "状态", "type": "select", "options": [{ "name": "进行中", "color": "3" }, { "name": "已完成", "color": "5" }] },
                "values": [{ "blockID": "ra1", "select": [{ "content": "进行中", "color": "3" }] }]
            },
            {
                "key": { "id": "k_msel", "name": "标签", "type": "mSelect", "options": [{ "name": "Rust", "color": "2" }] },
                "values": [{ "blockID": "ra1", "mSelect": [{ "content": "Rust", "color": "2" }] }]
            },
            {
                "key": { "id": "k_chk", "name": "验收", "type": "checkbox" },
                "values": [{ "blockID": "ra1", "checkbox": { "checked": true } }]
            },
            {
                "key": { "id": "k_url", "name": "网址", "type": "url" },
                "values": [{ "blockID": "ra1", "url": { "content": "https://example.com" } }]
            },
            {
                "key": { "id": "k_rel", "name": "明细", "type": "relation", "relation": { "avID": av_b_id, "isTwoWay": false } },
                "values": [{ "blockID": "ra1", "relation": { "blockIDs": ["rb1", "rb2"] } }]
            },
            {
                "key": { "id": "k_roll", "name": "总费用", "type": "rollup", "rollup": { "relationKeyID": "k_rel", "keyID": "kb2", "calc": { "operator": "Sum" } } },
                "values": []
            }
        ],
        "views": [
            {
                "id": "va1",
                "name": "主表格",
                "type": "table",
                "table": {
                    "columns": [
                        { "id": "k_blk", "width": "180px", "pin": true },
                        { "id": "k_num", "calc": { "operator": "Sum" } }
                    ]
                },
                "sorts": [{ "column": "k_num", "order": "DESC" }]
            },
            {
                "id": "va2",
                "name": "状态看板",
                "type": "kanban",
                "group": { "field": "k_sel" },
                "kanban": { "fields": [{ "id": "k_blk" }, { "id": "k_sel" }] }
            }
        ]
    });

    let bound_sy = serde_json::json!({
        "ID": bound_id,
        "Type": "NodeDocument",
        "Properties": { "id": bound_id, "title": "绑定文档标题" },
        "Children": [{ "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "说明" }] }]
    });

    let doc_sy = serde_json::json!({
        "ID": doc_id,
        "Type": "NodeDocument",
        "Properties": { "id": doc_id, "title": "项目总览" },
        "Children": [
            { "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "数据库前方段落" }] },
            { "Type": "NodeAttributeView", "AttributeViewID": av_a_id },
            { "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "数据库后方段落" }] },
            { "Type": "NodeAttributeView", "AttributeViewID": missing_av_id }
        ]
    });

    let av_a_bytes = serde_json::to_vec(&av_a).unwrap();
    let av_b_bytes = serde_json::to_vec(&av_b).unwrap();
    let bound_bytes = serde_json::to_vec(&bound_sy).unwrap();
    let doc_bytes = serde_json::to_vec(&doc_sy).unwrap();
    std::fs::write(av_dir.join(format!("{av_a_id}.json")), &av_a_bytes).unwrap();
    std::fs::write(av_dir.join(format!("{av_b_id}.json")), &av_b_bytes).unwrap();
    std::fs::write(nb.join(format!("{bound_id}.sy")), &bound_bytes).unwrap();
    std::fs::write(nb.join(format!("{doc_id}.sy")), &doc_bytes).unwrap();

    // 1. Dry-run 不写库
    let dry_opts = ImportOptions { dry_run: true, ..opts.clone() };
    let r_dry = run_import_path(db, ImportKind::Siyuan, root, &dry_opts).await.unwrap();
    assert!(r_dry.notes_created >= 3);
    let count_after_dry = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap()
        .len();
    assert_eq!(count_after_dry, 0, "dry_run must roll back");

    // 2. 目录导入：生成 docxml，保留段落顺序与双表关联/汇总/看板视图
    let r1 = run_import_path(db, ImportKind::Siyuan, root, &opts).await.unwrap();
    assert!(r1.notes_created >= 3);
    assert!(
        r1.warnings.iter().any(|w| w.contains(missing_av_id)),
        "expected warning for missing AV, got {:?}",
        r1.warnings
    );

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    let overview = all_notes.iter().find(|n| n.title == "项目总览").expect("overview note");
    assert_eq!(overview.format, "docxml");
    assert!(overview.body.contains("<kejian-db>"));
    assert!(overview.body.contains(missing_av_id));

    let parsed_doc = parse_docxml(&overview.body).expect("valid docxml");
    let kinds: Vec<&str> = parsed_doc
        .blocks
        .iter()
        .map(|b| match &b.kind {
            BlockKind::Raw { tag, .. } if kejian_notes::is_inline_db_tag(tag) => "db",
            BlockKind::Text => "text",
            _ => "other",
        })
        .collect();
    let first_txt = kinds.iter().position(|k| *k == "text").expect("text before db");
    let db_pos = kinds.iter().position(|k| *k == "db").expect("db block");
    let after_txt = kinds.iter().skip(db_pos + 1).any(|k| *k == "text");
    assert!(first_txt < db_pos && after_txt, "paragraph order preserved: {kinds:?}");

    let db_xml = parsed_doc
        .blocks
        .iter()
        .find_map(|b| match &b.kind {
            BlockKind::Raw { tag, xml } if kejian_notes::is_inline_db_tag(tag) => Some(xml.clone()),
            _ => None,
        })
        .expect("inline db xml");
    let base = parse_inline_db(&db_xml).expect("parse inline db");
    assert_eq!(base.tables.len(), 2, "related table B must be bundled");
    let t_a = &base.tables[0];
    let t_b = &base.tables[1];
    assert_eq!(t_a.name, "项目清单");
    assert_eq!(t_b.name, "成本明细");
    assert_eq!(t_a.views[0].kind, ViewKind::Kanban, "preferred viewID should be first");
    assert_eq!(t_a.views[1].kind, ViewKind::Grid);
    assert_eq!(t_a.views[1].opts.frozen, 1);
    assert_eq!(t_a.views[1].opts.sorts.len(), 1);
    assert!(t_a.views[1].opts.stats.values().any(|s| *s == Stat::Sum));

    // 主键回落绑定文档标题
    let f_blk = t_a.fields.iter().find(|f| f.name == "项目名").unwrap();
    assert_eq!(t_a.records[0].get(f_blk.id), &TVal::Text("绑定文档标题".into()));
    // 货币列
    let f_num = t_a.fields.iter().find(|f| f.name == "预算").unwrap();
    assert_eq!(f_num.ty, FieldType::Currency);
    assert_eq!(f_num.opts.currency, "¥");
    // 日期区间拆分
    assert!(t_a.fields.iter().any(|f| f.name == "周期（结束）"));
    // 关联 + 汇总重算（100 + 250 = 350）
    let f_rel = t_a.fields.iter().find(|f| f.name == "明细").unwrap();
    assert_eq!(f_rel.ty, FieldType::Link);
    let f_roll = t_a.fields.iter().find(|f| f.name == "总费用").unwrap();
    assert_eq!(f_roll.ty, FieldType::Lookup);
    assert_eq!(f_roll.opts.rollup, Rollup::Sum);
    assert_eq!(t_a.records[0].get(f_roll.id), &TVal::Number(350.0));

    // 3. 二次目录重导严格幂等
    let r2 = run_import_path(db, ImportKind::Siyuan, root, &opts).await.unwrap();
    assert_eq!(r2.notes_created, 0);
    assert_eq!(r2.note_revisions_created, 0);
    assert!(r2.skipped_existing >= 3);

    // 4. ZIP 导入到新组织
    let (backend_zip, org_zip, user_zip) = setup_backend().await;
    let db_zip = backend_zip.db();
    let zip_bytes = make_zip(&[
        ("nb/.siyuan/conf.json", "{\"name\":\"ZIP库\"}".as_bytes()),
        (&format!("storage/av/{av_a_id}.json"), &av_a_bytes),
        (&format!("storage/av/{av_b_id}.json"), &av_b_bytes),
        (&format!("nb/{bound_id}.sy"), &bound_bytes),
        (&format!("nb/{doc_id}.sy"), &doc_bytes),
    ]);
    let r_zip = run_import_bytes(
        db_zip,
        ImportKind::Siyuan,
        &zip_bytes,
        &ImportOptions { organization_id: org_zip.id, actor_user_id: user_zip.id, dry_run: false, storage: None },
    )
    .await
    .unwrap();
    assert!(r_zip.notes_created >= 3);

    // 5. 单独导入单个 av/*.json 文件（path 与 bytes 双路径）
    let (backend_solo, org_solo, user_solo) = setup_backend().await;
    let db_solo = backend_solo.db();
    let solo_opts = ImportOptions { organization_id: org_solo.id, actor_user_id: user_solo.id, dry_run: false, storage: None };
    let r_solo_path = run_import_path(db_solo, ImportKind::Siyuan, &av_dir.join(format!("{av_b_id}.json")), &solo_opts)
        .await
        .unwrap();
    assert_eq!(r_solo_path.notes_created, 1);
    let solo_note = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_solo.id))
        .one(db_solo)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(solo_note.format, "docxml");
    assert_eq!(solo_note.title, "成本明细");
    assert!(solo_note.body.contains("<kejian-db>"));

    let (backend_sb, org_sb, user_sb) = setup_backend().await;
    let db_sb = backend_sb.db();
    let r_solo_bytes = run_import_bytes(
        db_sb,
        ImportKind::Siyuan,
        &av_b_bytes,
        &ImportOptions { organization_id: org_sb.id, actor_user_id: user_sb.id, dry_run: false, storage: None },
    )
    .await
    .unwrap();
    assert_eq!(r_solo_bytes.notes_created, 1);
}

#[tokio::test]
async fn siyuan_workspace_data_dir_imports_notebooks_av_images_and_skips_noise() {
    use kejian_core::storage::{Storage, StorageDisk};
    use kejian_notes::database::parse_inline_db;
    use kejian_notes::engine::parse_docxml;
    use kejian_notes::fdl_core::model::BlockKind;
    use kejian_notes::fdl_core::table::Value as TVal;

    const PNG_1: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";
    const PNG_2: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x02\x00\x00\x00\x01\x08\x06\x00\x00\x00\xf4\"}\xd4\x00\x00\x00\x0cIDATx\x9cc```\x00\x00\x00\x04\x00\x01\xf6\x178U\x00\x00\x00\x00IEND\xaeB`\x82";

    let make_storage = |root: &std::path::Path| Storage {
        local_disk: StorageDisk::Local {
            root: root.to_path_buf(),
        },
        public_disk: StorageDisk::Local {
            root: root.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: root.join("private"),
        },
    };
    let setup_backend = || async {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (user, org) = backend
            .bootstrap_local_user("Owner", "owner@example.com", "password123")
            .await
            .unwrap();
        (backend, org, user)
    };

    let ws = TempDirGuard::new("kejian-test-siyuan-ws");
    let data = ws.path.join("data");
    let nb1 = data.join("20250301000001-boxaaaa");
    let nb2 = data.join("20250301000002-boxbbbb");
    let av_dir = data.join("storage").join("av");
    let assets_dir = data.join("assets");

    std::fs::create_dir_all(nb1.join(".siyuan")).unwrap();
    std::fs::create_dir_all(nb2.join(".siyuan")).unwrap();
    std::fs::create_dir_all(&av_dir).unwrap();
    std::fs::create_dir_all(&assets_dir).unwrap();
    // 顶层系统杂项目录与外层秘密文件
    std::fs::create_dir_all(data.join("plugins").join("demo")).unwrap();
    std::fs::create_dir_all(data.join("widgets").join("w")).unwrap();
    std::fs::create_dir_all(data.join("templates")).unwrap();
    std::fs::create_dir_all(data.join("history")).unwrap();
    std::fs::create_dir_all(data.join("temp")).unwrap();
    std::fs::write(data.join("plugins/demo/README.md"), "# Plugin Noise\n").unwrap();
    std::fs::write(data.join("widgets/w/README.md"), "# Widget Noise\n").unwrap();
    std::fs::write(data.join("templates/t.md"), "# Template Noise\n").unwrap();
    std::fs::write(data.join("history/h.sy"), r#"{"ID":"h1","Type":"NodeDocument","Properties":{"title":"History Noise"},"Children":[]}"#).unwrap();
    std::fs::write(data.join("temp/x.sy"), r#"{"ID":"t1","Type":"NodeDocument","Properties":{"title":"Temp Noise"},"Children":[]}"#).unwrap();
    std::fs::write(data.join("secret.png"), PNG_1).unwrap();

    // 资产文件：中文文件名、第二张 PNG、可光栅化 SVG、真正非图片 PDF
    std::fs::write(assets_dir.join("pic-中文.png"), PNG_1).unwrap();
    std::fs::write(assets_dir.join("pic2.png"), PNG_2).unwrap();
    std::fs::write(
        assets_dir.join("icon.svg"),
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#2563eb"/></svg>"##,
    )
    .unwrap();
    std::fs::write(assets_dir.join("doc.pdf"), b"%PDF-1.4\n%fake pdf\n").unwrap();

    std::fs::write(nb1.join(".siyuan/conf.json"), r#"{"name":"主笔记本"}"#).unwrap();
    std::fs::write(nb2.join(".siyuan/conf.json"), r#"{"name":"参考资料"}"#).unwrap();

    let parent_id = "20250302100000-parenta";
    let child_id = "20250302100001-childaa";
    let target_id = "20250302100002-targeta";
    let av_id = "20250303100000-avimage";

    let av_json = serde_json::json!({
        "id": av_id,
        "name": "素材表",
        "keyIDs": ["k1", "k2"],
        "keyValues": [
            {
                "key": { "id": "k1", "name": "名称", "type": "block" },
                "values": [{ "blockID": "r1", "block": { "content": "封面" } }]
            },
            {
                "key": { "id": "k2", "name": "附件", "type": "mAsset" },
                "values": [{ "blockID": "r1", "mAsset": [{ "type": "image", "name": "中文图", "content": "assets/pic-中文.png" }] }]
            }
        ],
        "views": [{ "id": "v1", "name": "表格", "type": "table", "table": { "columns": [{ "id": "k1" }, { "id": "k2" }] } }]
    });
    let av_bytes = serde_json::to_vec(&av_json).unwrap();
    std::fs::write(av_dir.join(format!("{av_id}.json")), &av_bytes).unwrap();

    let parent_sy = serde_json::json!({
        "ID": parent_id,
        "Type": "NodeDocument",
        "Properties": { "id": parent_id, "title": "总览文档" },
        "Children": [
            {
                "Type": "NodeParagraph",
                "Children": [
                    { "Type": "NodeText", "Data": "跨本引用 " },
                    { "Type": "NodeTextMark", "TextMarkType": "block-ref", "TextMarkBlockRefID": target_id, "TextMarkTextContent": "" }
                ]
            },
            {
                "Type": "NodeParagraph",
                "Children": [
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "中文图" },
                        { "Type": "NodeLinkDest", "Data": "assets/pic-%E4%B8%AD%E6%96%87.png" }
                    ]},
                    { "Type": "NodeText", "Data": " " },
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "缺失" },
                        { "Type": "NodeLinkDest", "Data": "assets/missing.png" }
                    ]},
                    { "Type": "NodeText", "Data": " " },
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "矢量" },
                        { "Type": "NodeLinkDest", "Data": "assets/icon.svg" }
                    ]},
                    { "Type": "NodeText", "Data": " " },
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "文档" },
                        { "Type": "NodeLinkDest", "Data": "assets/doc.pdf" }
                    ]},
                    { "Type": "NodeText", "Data": " " },
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "穿越" },
                        { "Type": "NodeLinkDest", "Data": "assets/../secret.png" }
                    ]}
                ]
            },
            { "Type": "NodeAttributeView", "AttributeViewID": av_id }
        ]
    });
    let child_sy = serde_json::json!({
        "ID": child_id,
        "Type": "NodeDocument",
        "Properties": { "id": child_id, "title": "子文档" },
        "Children": [{ "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "子文档正文" }] }]
    });
    let target_sy = serde_json::json!({
        "ID": target_id,
        "Type": "NodeDocument",
        "Properties": { "id": target_id, "title": "目标条目" },
        "Children": [{ "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "来自第二个笔记本" }] }]
    });
    let md_note = "正文引用图片 ![图2](assets/pic2.png \"说明\")，代码块内保持原样 `![x](assets/missing.png)`。\n";

    std::fs::create_dir_all(nb1.join(parent_id)).unwrap();
    let parent_bytes = serde_json::to_vec(&parent_sy).unwrap();
    let child_bytes = serde_json::to_vec(&child_sy).unwrap();
    let target_bytes = serde_json::to_vec(&target_sy).unwrap();
    std::fs::write(nb1.join(format!("{parent_id}.sy")), &parent_bytes).unwrap();
    std::fs::write(nb1.join(parent_id).join(format!("{child_id}.sy")), &child_bytes).unwrap();
    std::fs::write(nb1.join("md_doc.md"), md_note).unwrap();
    std::fs::write(nb2.join(format!("{target_id}.sy")), &target_bytes).unwrap();

    // 1. Dry-run：统计 3 张图片（2 PNG + 1 SVG），但数据库与存储目录均零写入
    let st_dir = TempDirGuard::new("kejian-test-siyuan-store");
    let storage = make_storage(&st_dir.path);
    let (backend, org, user) = setup_backend().await;
    let db = backend.db();
    let dry_opts = ImportOptions::new(org.id, user.id, true).with_storage(storage.clone());
    let r_dry = run_import_path(db, ImportKind::Siyuan, &data, &dry_opts).await.unwrap();
    assert_eq!(r_dry.notes_created, 6); // 2 个笔记本 + parent + child + md_doc + target
    assert_eq!(r_dry.images_imported, 3);
    assert_eq!(r_dry.attachments_imported, 1);
    assert!(notes::Entity::find().filter(notes::Column::OrganizationId.eq(org.id)).all(db).await.unwrap().is_empty());
    assert!(!st_dir.path.join(org.id.to_string()).exists(), "dry_run must not write image files");

    // 2. 正式导入 <workspace>/data
    let opts = ImportOptions::new(org.id, user.id, false).with_storage(storage.clone());
    let r1 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r1.notes_created, 6);
    assert_eq!(r1.images_imported, 3);
    assert_eq!(r1.attachments_imported, 1);
    assert!(r1.warnings.iter().any(|w| w.contains("missing.png")));
    assert!(!r1.warnings.iter().any(|w| w.contains("icon.svg")), "valid svg should transcode without warning: {:?}", r1.warnings);
    assert!(!r1.warnings.iter().any(|w| w.contains("doc.pdf")), "non-empty pdf should import as attachment without skip warning: {:?}", r1.warnings);

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    assert_eq!(all_notes.len(), 6);
    assert!(!all_notes.iter().any(|n| n.title.contains("Noise") || n.title == "README"));

    let overview = all_notes.iter().find(|n| n.title == "总览文档").unwrap();
    let child = all_notes.iter().find(|n| n.title == "子文档").unwrap();
    let md_imported = all_notes.iter().find(|n| n.title == "md_doc").unwrap();
    assert_eq!(child.parent_note_id, Some(overview.id));
    assert!(
        overview.body.contains("quiet-wiki:目标条目"),
        "cross-notebook ref resolved: {}",
        overview.body
    );
    let url_prefix = format!("/storage/local/{}/notes/siyuan-", org.id);
    assert!(overview.body.contains(&url_prefix), "NodeImage dest rewritten");
    assert!(overview.body.contains("assets/missing.png"), "missing image stays literal");
    assert!(!overview.body.contains("assets/icon.svg"), "svg should be rasterized and rewritten");
    assert!(!overview.body.contains("assets/doc.pdf"), "pdf should be imported as attachment");
    let att_prefix = format!("/storage/local/{}/attachments/siyuan-", org.id);
    assert!(overview.body.contains(&att_prefix), "pdf attachment url missing: {}", overview.body);
    assert!(overview.body.contains("📎 文档"), "pdf attachment link label missing: {}", overview.body);
    assert!(overview.body.contains("assets/../secret.png"), "traversal path untouched");
    assert!(md_imported.body.contains(&url_prefix), "markdown image rewritten: {}", md_imported.body);
    assert!(md_imported.body.contains("\"说明\""), "markdown image title preserved");
    assert!(md_imported.body.contains("`![x](assets/missing.png)`"), "code span untouched");

    // 校验存储文件内容与 AV 附件路径重写
    let parsed_doc = parse_docxml(&overview.body).unwrap();
    let db_xml = parsed_doc
        .blocks
        .iter()
        .find_map(|b| match &b.kind {
            BlockKind::Raw { tag, xml } if kejian_notes::is_inline_db_tag(tag) => Some(xml.clone()),
            _ => None,
        })
        .unwrap();
    let base = parse_inline_db(&db_xml).unwrap();
    let f_att = base.tables[0].fields.iter().find(|f| f.name == "附件").unwrap();
    let TVal::Files(atts) = base.tables[0].records[0].get(f_att.id) else {
        panic!("expected attachment files");
    };
    assert!(atts[0].path.starts_with(&url_prefix), "AV attachment rewritten: {}", atts[0].path);
    let rel1 = atts[0].path.strip_prefix("/storage/local/").unwrap();
    assert_eq!(storage.get("local", rel1).unwrap(), PNG_1);

    let notes_storage_dir = st_dir.path.join(org.id.to_string()).join("notes");
    let stored_files: Vec<_> = std::fs::read_dir(&notes_storage_dir).unwrap().flatten().collect();
    assert_eq!(stored_files.len(), 3);
    assert!(stored_files.iter().any(|e| std::fs::read(e.path()).unwrap() == PNG_2));
    assert!(stored_files.iter().all(|e| std::fs::read(e.path()).unwrap().starts_with(b"\x89PNG\r\n\x1a\n")));
    let att_storage_dir = st_dir.path.join(org.id.to_string()).join("attachments");
    let att_files: Vec<_> = std::fs::read_dir(&att_storage_dir).unwrap().flatten().collect();
    assert_eq!(att_files.len(), 1);
    assert!(att_files[0].file_name().to_string_lossy().ends_with(".pdf"));
    assert_eq!(std::fs::read(att_files[0].path()).unwrap(), b"%PDF-1.4\n%fake pdf\n");

    // 3. 幂等重导
    let r2 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r2.notes_created, 0);
    assert_eq!(r2.note_revisions_created, 0);
    assert_eq!(r2.images_imported, 0);
    assert_eq!(r2.attachments_imported, 0);
    assert_eq!(r2.skipped_existing, 6);

    // 4. 误选外层 <workspace> 根目录时自动定位 data/
    let ws_st_dir = TempDirGuard::new("kejian-test-siyuan-ws-root");
    let ws_storage = make_storage(&ws_st_dir.path);
    let (b_ws, org_ws, user_ws) = setup_backend().await;
    let r_ws = run_import_path(
        b_ws.db(),
        ImportKind::Siyuan,
        &ws.path,
        &ImportOptions::new(org_ws.id, user_ws.id, false).with_storage(ws_storage),
    )
    .await
    .unwrap();
    assert_eq!(r_ws.notes_created, 6);
    assert_eq!(r_ws.images_imported, 3);

    // 5. 直接选单本 data/<box> 目录时自动探测同级 ../storage/av 与 ../assets
    let nb_st_dir = TempDirGuard::new("kejian-test-siyuan-nb-only");
    let nb_storage = make_storage(&nb_st_dir.path);
    let (b_nb, org_nb, user_nb) = setup_backend().await;
    let r_nb = run_import_path(
        b_nb.db(),
        ImportKind::Siyuan,
        &nb1,
        &ImportOptions::new(org_nb.id, user_nb.id, false).with_storage(nb_storage),
    )
    .await
    .unwrap();
    assert_eq!(r_nb.notes_created, 4); // 主笔记本 + parent + child + md_doc
    assert_eq!(r_nb.images_imported, 3);
    let nb_overview = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_nb.id))
        .all(b_nb.db())
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.title == "总览文档")
        .unwrap();
    assert!(nb_overview.body.contains("<kejian-db>"));

    // 6. 含 assets/ 的 .sy.zip
    let zip_st_dir = TempDirGuard::new("kejian-test-siyuan-zip-assets");
    let zip_storage = make_storage(&zip_st_dir.path);
    let zip_bytes = make_zip(&[
        ("data/20250301000001-boxaaaa/.siyuan/conf.json", "{\"name\":\"ZIP笔记本\"}".as_bytes()),
        (&format!("data/20250301000001-boxaaaa/{parent_id}.sy"), &parent_bytes),
        (&format!("data/storage/av/{av_id}.json"), &av_bytes),
        ("data/assets/pic-中文.png", PNG_1),
        ("data/plugins/demo/README.md", b"# Zip Plugin Noise"),
    ]);
    let (b_zip, org_zip, user_zip) = setup_backend().await;
    let r_zip = run_import_bytes(
        b_zip.db(),
        ImportKind::Siyuan,
        &zip_bytes,
        &ImportOptions::new(org_zip.id, user_zip.id, false).with_storage(zip_storage.clone()),
    )
    .await
    .unwrap();
    assert_eq!(r_zip.notes_created, 2); // ZIP笔记本 + 总览文档
    assert_eq!(r_zip.images_imported, 1);
    let z_overview = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_zip.id))
        .all(b_zip.db())
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.title == "总览文档")
        .unwrap();
    assert!(z_overview.body.contains(&format!("/storage/local/{}/notes/siyuan-", org_zip.id)));
}

#[test]
fn import_summary_legacy_json_defaults_images_imported_to_zero() {
    let legacy = r#"{
        "kind": "siyuan",
        "dry_run": false,
        "clients_created": 0,
        "projects_created": 0,
        "tasks_created": 0,
        "time_entries_created": 0,
        "tags_created": 0,
        "users_created": 0,
        "dependencies_created": 0,
        "notes_created": 3,
        "note_revisions_created": 3,
        "skipped_existing": 0,
        "warnings": []
    }"#;
    let parsed: kejian_import::ImportSummary = serde_json::from_str(legacy).unwrap();
    assert_eq!(parsed.notes_created, 3);
    assert_eq!(parsed.images_imported, 0);
    assert_eq!(parsed.attachments_imported, 0);
}

#[tokio::test]
async fn siyuan_notebook_assets_case_update_duplicates_and_edge_cases() {
    use kejian_core::storage::{Storage, StorageDisk};
    use kejian_notes::database::parse_inline_db;
    use kejian_notes::engine::parse_docxml;
    use kejian_notes::fdl_core::model::BlockKind;
    use kejian_notes::fdl_core::table::Value as TVal;

    const PNG_A: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";
    const PNG_B: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x02\x00\x00\x00\x01\x08\x06\x00\x00\x00\xf4\"}\xd4\x00\x00\x00\x0cIDATx\x9cc```\x00\x00\x00\x04\x00\x01\xf6\x178U\x00\x00\x00\x00IEND\xaeB`\x82";
    const PNG_C: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x03\x00\x00\x00\x01\x08\x06\x00\x00\x00\x91\xe6\xd2\x1b\x00\x00\x00\x0cIDATx\x9cc```d\x00\x00\x00\x05\x00\x01\xa9\xd3\x1d\x92\x00\x00\x00\x00IEND\xaeB`\x82";

    let make_storage = |root: &std::path::Path| Storage {
        local_disk: StorageDisk::Local {
            root: root.to_path_buf(),
        },
        public_disk: StorageDisk::Local {
            root: root.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: root.join("private"),
        },
    };
    let setup_backend = || async {
        let backend = KejianBackend::connect_memory().await.unwrap();
        let (user, org) = backend
            .bootstrap_local_user("Owner", "owner@example.com", "password123")
            .await
            .unwrap();
        (backend, org, user)
    };

    let ws = TempDirGuard::new("kejian-test-siyuan-edges");
    let data = ws.path.join("data");
    let nb1 = data.join("20250401000001-nboneaa");
    let nb2 = data.join("20250401000002-nbtwoaa");
    let av_dir = data.join("storage").join("av");

    std::fs::create_dir_all(nb1.join(".siyuan")).unwrap();
    std::fs::create_dir_all(nb1.join("assets")).unwrap();
    std::fs::create_dir_all(nb2.join(".siyuan")).unwrap();
    std::fs::create_dir_all(nb2.join("assets")).unwrap();
    std::fs::create_dir_all(&av_dir).unwrap();

    std::fs::write(nb1.join(".siyuan/conf.json"), r#"{"name":"笔记本甲"}"#).unwrap();
    std::fs::write(nb2.join(".siyuan/conf.json"), r#"{"name":"笔记本乙"}"#).unwrap();

    // 真实 data/<box>/assets/ 布局：两个笔记本同名但内容不同的 shared.png
    std::fs::write(nb1.join("assets/shared.png"), PNG_A).unwrap();
    std::fs::write(nb1.join("assets/pic2.png"), PNG_B).unwrap();
    std::fs::write(nb2.join("assets/shared.png"), PNG_C).unwrap();

    let av_main_id = "20250402100000-avmaina";
    let av_sub_id = "20250402100001-avsubaa";
    let av_unused_id = "20250402100002-avunuse";
    let doc1_id = "20250403100000-doconea";
    let doc2_id = "20250403100001-doctwoa";

    // 子表被主表 relation 引用，不得被误报为未引用
    let av_sub = serde_json::json!({
        "id": av_sub_id,
        "name": "关联子表",
        "keyIDs": ["ks1"],
        "keyValues": [{
            "key": { "id": "ks1", "name": "标题", "type": "block" },
            "values": [{ "blockID": "rs1", "block": { "content": "子行" } }]
        }],
        "views": [{ "id": "vs1", "name": "表", "type": "table", "table": { "columns": [{ "id": "ks1" }] } }]
    });
    // 主表含未知列类型、不支持的 relativeDate 组合与 mAsset
    let av_main = serde_json::json!({
        "id": av_main_id,
        "name": "主表",
        "keyIDs": ["km1", "km2", "km3", "km4", "km5"],
        "keyValues": [
            { "key": { "id": "km1", "name": "名", "type": "block" }, "values": [{ "blockID": "rm1", "block": { "content": "行1" } }] },
            { "key": { "id": "km2", "name": "子", "type": "relation", "relation": { "avID": av_sub_id } }, "values": [{ "blockID": "rm1", "relation": { "blockIDs": ["rs1"] } }] },
            { "key": { "id": "km3", "name": "未知列", "type": "customWidget" }, "values": [{ "blockID": "rm1" }] },
            { "key": { "id": "km4", "name": "日期", "type": "date" }, "values": [] },
            { "key": { "id": "km5", "name": "图", "type": "mAsset" }, "values": [{ "blockID": "rm1", "mAsset": [{ "type": "image", "name": "共享", "content": "assets/shared.png" }] }] }
        ],
        "views": [{
            "id": "vm1",
            "name": "表",
            "type": "table",
            "table": { "columns": [{ "id": "km1" }, { "id": "km5" }] },
            "filters": [{
                "column": "km4",
                "operator": "=",
                "relativeDate": { "count": 99, "unit": 9, "direction": 1 }
            }]
        }]
    });
    let av_unused = serde_json::json!({
        "id": av_unused_id,
        "name": "孤立表",
        "keyIDs": ["ku1"],
        "keyValues": [{ "key": { "id": "ku1", "name": "名", "type": "block" }, "values": [] }],
        "views": [{ "id": "vu1", "name": "表", "type": "table", "table": { "columns": [{ "id": "ku1" }] } }]
    });
    std::fs::write(av_dir.join(format!("{av_main_id}.json")), serde_json::to_vec(&av_main).unwrap()).unwrap();
    std::fs::write(av_dir.join(format!("{av_sub_id}.json")), serde_json::to_vec(&av_sub).unwrap()).unwrap();
    std::fs::write(av_dir.join(format!("{av_unused_id}.json")), serde_json::to_vec(&av_unused).unwrap()).unwrap();

    // nb1：引用 shared.png、大小写不同的 Assets/Pic2.PNG 及 av_main
    let doc1_sy = serde_json::json!({
        "ID": doc1_id,
        "Type": "NodeDocument",
        "Properties": { "id": doc1_id, "title": "甲文档" },
        "Children": [
            { "Type": "NodeParagraph", "Children": [
                { "Type": "NodeImage", "Children": [{ "Type": "NodeLinkText", "Data": "共享" }, { "Type": "NodeLinkDest", "Data": "assets/shared.png" }] },
                { "Type": "NodeImage", "Children": [{ "Type": "NodeLinkText", "Data": "大写" }, { "Type": "NodeLinkDest", "Data": "Assets/Pic2.PNG" }] }
            ]},
            { "Type": "NodeAttributeView", "AttributeViewID": av_main_id }
        ]
    });
    let doc2_sy = serde_json::json!({
        "ID": doc2_id,
        "Type": "NodeDocument",
        "Properties": { "id": doc2_id, "title": "乙文档" },
        "Children": [
            { "Type": "NodeParagraph", "Children": [
                { "Type": "NodeImage", "Children": [{ "Type": "NodeLinkText", "Data": "共享" }, { "Type": "NodeLinkDest", "Data": "assets/shared.png" }] }
            ]}
        ]
    });
    let dup_sy = serde_json::json!({
        "ID": "20250403100002-dupsy01",
        "Type": "NodeDocument",
        "Properties": { "id": "20250403100002-dupsy01", "title": "保留SY" },
        "Children": [{ "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "来自 sy" }] }]
    });

    let doc1_bytes = serde_json::to_vec(&doc1_sy).unwrap();
    let doc2_bytes = serde_json::to_vec(&doc2_sy).unwrap();
    std::fs::write(nb1.join(format!("{doc1_id}.sy")), &doc1_bytes).unwrap();
    std::fs::write(nb2.join(format!("{doc2_id}.sy")), &doc2_bytes).unwrap();
    // 同名冲突 dup.sy + dup.md 与损坏的 broken.sy
    std::fs::write(nb1.join("dup.sy"), serde_json::to_vec(&dup_sy).unwrap()).unwrap();
    std::fs::write(nb1.join("dup.md"), "来自 md\n").unwrap();
    std::fs::write(nb1.join("broken.sy"), "{not valid json").unwrap();

    // 1. storage: None 导入时保留原链接且 images_imported == 0
    let (b_no_st, org_no_st, user_no_st) = setup_backend().await;
    let r_no_st = run_import_path(
        b_no_st.db(),
        ImportKind::Siyuan,
        &data,
        &ImportOptions::new(org_no_st.id, user_no_st.id, false),
    )
    .await
    .unwrap();
    assert_eq!(r_no_st.images_imported, 0);
    let no_st_doc = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org_no_st.id))
        .all(b_no_st.db())
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.title == "甲文档")
        .unwrap();
    assert!(no_st_doc.body.contains("assets/shared.png"));

    // 2. 完整导入（含真实 data/<box>/assets/、大小写回退、dup 冲突、broken.sy、AV 告警）
    let st_dir = TempDirGuard::new("kejian-test-siyuan-edges-store");
    let storage = make_storage(&st_dir.path);
    let (backend, org, user) = setup_backend().await;
    let db = backend.db();
    let opts = ImportOptions::new(org.id, user.id, false).with_storage(storage.clone());
    let r1 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r1.images_imported, 3, "nb1 shared(A) + nb1 pic2(B) + nb2 shared(C)");
    assert!(r1.warnings.iter().any(|w| w.contains("重复文档") && w.contains("dup.md")));
    assert!(r1.warnings.iter().any(|w| w.contains("broken.sy")));
    assert!(!r1.warnings.iter().any(|w| w.contains("孤立表")), "empty unreferenced AV should now be imported: {:?}", r1.warnings);
    assert!(!r1.warnings.iter().any(|w| w.contains("关联子表")), "linked child AV must not warn: {:?}", r1.warnings);
    assert!(r1.warnings.iter().any(|w| w.contains("customWidget")));
    assert!(r1.warnings.iter().any(|w| w.contains("相对日期筛选组合")));

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    let orphan_folder = all_notes.iter().find(|n| n.title == "未引用思源数据库").expect("orphan folder created");
    let orphan_note = all_notes.iter().find(|n| n.title == "孤立表").expect("orphan AV imported");
    assert_eq!(orphan_note.parent_note_id, Some(orphan_folder.id));
    assert_eq!(orphan_note.format, "docxml");
    assert!(orphan_note.body.contains("<kejian-db>"));
    let dup_note = all_notes.iter().find(|n| n.title == "保留SY").expect(".sy must win over .md");
    assert!(dup_note.body.contains("来自 sy"));
    let d1 = all_notes.iter().find(|n| n.title == "甲文档").unwrap();
    let d2 = all_notes.iter().find(|n| n.title == "乙文档").unwrap();
    let prefix = format!("/storage/local/{}/notes/siyuan-", org.id);
    assert!(d1.body.contains(&prefix));
    assert!(!d1.body.contains("Assets/Pic2.PNG"), "case-insensitive pic2.png should rewrite: {}", d1.body);
    assert!(d2.body.contains(&prefix));

    // nb1 AV 与 nb2 文档的 shared.png 必须各自指向 PNG_A 与 PNG_C，互不覆盖
    let parsed_d1 = parse_docxml(&d1.body).unwrap();
    let db_xml = parsed_d1
        .blocks
        .iter()
        .find_map(|b| match &b.kind {
            BlockKind::Raw { tag, xml } if kejian_notes::is_inline_db_tag(tag) => Some(xml.clone()),
            _ => None,
        })
        .unwrap();
    let base = parse_inline_db(&db_xml).unwrap();
    let f_att = base.tables[0].fields.iter().find(|f| f.name == "图").unwrap();
    let TVal::Files(atts) = base.tables[0].records[0].get(f_att.id) else {
        panic!("expected attachment");
    };
    let rel_a = atts[0].path.strip_prefix("/storage/local/").unwrap();
    assert_eq!(storage.get("local", rel_a).unwrap(), PNG_A);
    let url_c_start = d2.body.find(&prefix).unwrap();
    let url_c_end = d2.body[url_c_start..].find(')').unwrap() + url_c_start;
    let rel_c = d2.body[url_c_start..url_c_end].strip_prefix("/storage/local/").unwrap();
    assert_ne!(rel_a, rel_c, "same filename across notebooks with distinct bytes must not collide");
    assert_eq!(storage.get("local", rel_c).unwrap(), PNG_C);

    // 3. 更新 nb2/assets/shared.png 内容后重导应刷新并计入 images_imported == 1
    std::fs::write(nb2.join("assets/shared.png"), PNG_B).unwrap();
    let r_upd = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r_upd.images_imported, 1);

    // 4. 单个 .md 导入自动探测同级 assets/
    let single_md_dir = TempDirGuard::new("kejian-test-siyuan-single-md");
    std::fs::create_dir_all(single_md_dir.path.join("assets")).unwrap();
    std::fs::write(single_md_dir.path.join("assets/solo.png"), PNG_A).unwrap();
    let solo_md = single_md_dir.path.join("solo.md");
    std::fs::write(&solo_md, "单篇导出 ![图](assets/solo.png)\n").unwrap();
    let md_st = TempDirGuard::new("kejian-test-siyuan-single-md-store");
    let (b_md, org_md, user_md) = setup_backend().await;
    let r_md = run_import_path(
        b_md.db(),
        ImportKind::Siyuan,
        &solo_md,
        &ImportOptions::new(org_md.id, user_md.id, false).with_storage(make_storage(&md_st.path)),
    )
    .await
    .unwrap();
    assert_eq!(r_md.notes_created, 1);
    assert_eq!(r_md.images_imported, 1);

    // 5. 根级 nb/ 布局的 .sy.zip（含 nb1/assets 与 nb2/assets）
    let zip_bytes = make_zip(&[
        ("nb1/.siyuan/conf.json", "{\"name\":\"ZIP甲\"}".as_bytes()),
        ("nb2/.siyuan/conf.json", "{\"name\":\"ZIP乙\"}".as_bytes()),
        (&format!("nb1/{doc1_id}.sy"), &doc1_bytes),
        (&format!("nb2/{doc2_id}.sy"), &doc2_bytes),
        ("nb1/assets/shared.png", PNG_A),
        ("nb1/assets/pic2.png", PNG_B),
        ("nb2/assets/shared.png", PNG_C),
        (&format!("storage/av/{av_main_id}.json"), &serde_json::to_vec(&av_main).unwrap()),
        (&format!("storage/av/{av_sub_id}.json"), &serde_json::to_vec(&av_sub).unwrap()),
    ]);
    let z_st = TempDirGuard::new("kejian-test-siyuan-root-zip-store");
    let (b_z, org_z, user_z) = setup_backend().await;
    let r_z = run_import_bytes(
        b_z.db(),
        ImportKind::Siyuan,
        &zip_bytes,
        &ImportOptions::new(org_z.id, user_z.id, false).with_storage(make_storage(&z_st.path)),
    )
    .await
    .unwrap();
    assert_eq!(r_z.images_imported, 3);
    assert!(r_z.warnings.iter().any(|w| w.contains("同名但内容不同")));
}

#[tokio::test]
async fn siyuan_transcodes_svg_avif_avis_and_bmp_to_png_idempotently() {
    use kejian_core::storage::{Storage, StorageDisk};

    const TINY_AVIF: &[u8] = &[
        0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x79, 0x70, 0x61, 0x76, 0x69, 0x66, 0x00, 0x00, 0x00, 0x00,
        0x61, 0x76, 0x69, 0x66, 0x6d, 0x69, 0x66, 0x31, 0x6d, 0x69, 0x61, 0x66, 0x4d, 0x41, 0x31, 0x41,
        0x00, 0x00, 0x00, 0xeb, 0x6d, 0x65, 0x74, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21,
        0x68, 0x64, 0x6c, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x69, 0x63, 0x74,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x0e, 0x70, 0x69, 0x74, 0x6d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1e, 0x69,
        0x6c, 0x6f, 0x63, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x01, 0x13, 0x00, 0x00, 0x00, 0x4a, 0x00, 0x00, 0x00, 0x28, 0x69, 0x69, 0x6e,
        0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1a, 0x69, 0x6e, 0x66, 0x65, 0x02,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x61, 0x76, 0x30, 0x31, 0x43, 0x6f, 0x6c, 0x6f, 0x72,
        0x00, 0x00, 0x00, 0x00, 0x6a, 0x69, 0x70, 0x72, 0x70, 0x00, 0x00, 0x00, 0x4b, 0x69, 0x70, 0x63,
        0x6f, 0x00, 0x00, 0x00, 0x14, 0x69, 0x73, 0x70, 0x65, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x10, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x70, 0x69, 0x78, 0x69, 0x00, 0x00, 0x00,
        0x00, 0x03, 0x08, 0x08, 0x08, 0x00, 0x00, 0x00, 0x0c, 0x61, 0x76, 0x31, 0x43, 0x81, 0x20, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x13, 0x63, 0x6f, 0x6c, 0x72, 0x6e, 0x63, 0x6c, 0x78, 0x00, 0x01, 0x00,
        0x02, 0x00, 0x06, 0x80, 0x00, 0x00, 0x00, 0x17, 0x69, 0x70, 0x6d, 0x61, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x04, 0x01, 0x02, 0x83, 0x04, 0x00, 0x00, 0x00, 0x52, 0x6d,
        0x64, 0x61, 0x74, 0x12, 0x00, 0x0a, 0x08, 0x38, 0x0c, 0xff, 0xda, 0x40, 0x40, 0x81, 0xa4, 0x32,
        0x3c, 0x17, 0x82, 0x63, 0x04, 0xc2, 0x49, 0x24, 0x93, 0x20, 0x80, 0x00, 0xc9, 0x63, 0xf0, 0x19,
        0x92, 0x4f, 0xef, 0x7a, 0x8b, 0x93, 0x00, 0x3f, 0x8b, 0x43, 0xf3, 0x10, 0x3b, 0xb1, 0xd2, 0x70,
        0x66, 0x37, 0xd3, 0xe0, 0x2e, 0x9f, 0x49, 0x14, 0x2f, 0xed, 0x39, 0x9c, 0xaf, 0xc7, 0xc4, 0x7f,
        0xc8, 0x6f, 0x83, 0xdd, 0xc1, 0x64, 0x99, 0x79, 0xa0, 0xa1, 0xc5, 0xd5, 0x58,
    ];
    // 2×2 24-bit BMP（小端，含行对齐 2 字节填充）
    const BMP_2X2: &[u8] = &[
        b'B', b'M', 70, 0, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0,
        40, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0, 24, 0,
        0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
        255, 0, 0, 0, 255, 0, 0, 0,
        0, 0, 255, 255, 255, 255, 0, 0,
    ];
    const BAD_AVIS: &[u8] = &[
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p',
        b'a', b'v', b'i', b's', 0, 0, 0, 0,
        b'a', b'v', b'i', b's', b'm', b'i', b'f', b'1',
        0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03, 0x04,
    ];

    let ws = TempDirGuard::new("kejian-test-siyuan-transcode");
    let data = ws.path.join("data");
    let nb = data.join("20250501000001-boxtcaa");
    let assets_dir = data.join("assets");
    std::fs::create_dir_all(nb.join(".siyuan")).unwrap();
    std::fs::create_dir_all(&assets_dir).unwrap();
    std::fs::write(nb.join(".siyuan/conf.json"), r#"{"name":"转码测试本"}"#).unwrap();
    std::fs::write(
        assets_dir.join("shape.svg"),
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><circle cx="12" cy="12" r="10" fill="#10b981"/></svg>"##,
    )
    .unwrap();
    std::fs::write(assets_dir.join("sample.avif"), TINY_AVIF).unwrap();
    std::fs::write(assets_dir.join("clip_q75.avis-20260420"), TINY_AVIF).unwrap();
    std::fs::write(assets_dir.join("tiny.bmp"), BMP_2X2).unwrap();
    std::fs::write(assets_dir.join("broken.avis"), BAD_AVIS).unwrap();
    std::fs::write(
        nb.join("gallery.md"),
        "![s](assets/shape.svg) ![a](assets/sample.avif) ![v](assets/clip_q75.avis-20260420) ![b](assets/tiny.bmp) ![bad](assets/broken.avis)\n",
    )
    .unwrap();

    let st_dir = TempDirGuard::new("kejian-test-siyuan-transcode-store");
    let storage = Storage {
        local_disk: StorageDisk::Local {
            root: st_dir.path.clone(),
        },
        public_disk: StorageDisk::Local {
            root: st_dir.path.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: st_dir.path.join("private"),
        },
    };
    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Owner", "owner@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();

    // Dry-run：统计 4 张可转码图片 + 1 个降级保存为通用附件的损坏 avis，存储目录零写入
    let dry = run_import_path(
        db,
        ImportKind::Siyuan,
        &data,
        &ImportOptions::new(org.id, user.id, true).with_storage(storage.clone()),
    )
    .await
    .unwrap();
    assert_eq!(dry.notes_created, 2);
    assert_eq!(dry.images_imported, 4);
    assert_eq!(dry.attachments_imported, 1);
    assert!(!dry.warnings.iter().any(|w| w.contains("转码图片失败")), "warnings={:?}", dry.warnings);
    assert!(!st_dir.path.join(org.id.to_string()).exists());

    // 正式导入
    let opts = ImportOptions::new(org.id, user.id, false).with_storage(storage.clone());
    let r1 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r1.notes_created, 2);
    assert_eq!(r1.images_imported, 4);
    assert_eq!(r1.attachments_imported, 1);
    assert!(!r1.warnings.iter().any(|w| w.contains("转码图片失败")), "warnings={:?}", r1.warnings);

    let note = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.title == "gallery")
        .unwrap();
    assert!(!note.body.contains("assets/shape.svg"));
    assert!(!note.body.contains("assets/sample.avif"));
    assert!(!note.body.contains("assets/clip_q75.avis-20260420"));
    assert!(!note.body.contains("assets/tiny.bmp"));
    assert!(!note.body.contains("assets/broken.avis"));
    assert!(note.body.contains(&format!("/storage/local/{}/attachments/siyuan-", org.id)));
    assert!(note.body.contains("📎 "));

    let notes_dir = st_dir.path.join(org.id.to_string()).join("notes");
    let files: Vec<_> = std::fs::read_dir(&notes_dir).unwrap().flatten().collect();
    assert_eq!(files.len(), 4);
    for f in files {
        let bytes = std::fs::read(f.path()).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "transcoded file must be valid PNG");
    }
    let att_dir = st_dir.path.join(org.id.to_string()).join("attachments");
    let att_files: Vec<_> = std::fs::read_dir(&att_dir).unwrap().flatten().collect();
    assert_eq!(att_files.len(), 1);
    assert!(att_files[0].file_name().to_string_lossy().ends_with(".avis"));

    // 二次导入完全幂等
    let r2 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r2.notes_created, 0);
    assert_eq!(r2.note_revisions_created, 0);
    assert_eq!(r2.images_imported, 0);
    assert_eq!(r2.attachments_imported, 0);
    assert_eq!(r2.skipped_existing, 2);
}

#[tokio::test]
async fn siyuan_rescues_nested_and_orphan_avs_svgz_and_spaced_filenames() {
    use kejian_core::storage::{Storage, StorageDisk};
    use kejian_notes::engine::parse_docxml;
    use kejian_notes::fdl_core::model::BlockKind;

    // 合法 gzip 压缩的 SVGZ（\x1f\x8b）
    const GZIP_SVG: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0x75, 0x8c,
        0x49, 0x0e, 0x80, 0x20, 0x10, 0xc0, 0xbe, 0x42, 0xc6, 0xbb, 0x43, 0x70,
        0x39, 0x18, 0xe0, 0x31, 0x2a, 0x02, 0x09, 0x2e, 0x81, 0x89, 0xe3, 0xf3,
        0x5d, 0xee, 0xde, 0x9a, 0xb4, 0xa9, 0x2e, 0xa7, 0x17, 0xd7, 0x9a, 0xb6,
        0x62, 0x20, 0x10, 0x1d, 0x03, 0x22, 0x33, 0xd7, 0xdc, 0xd4, 0x7b, 0xf6,
        0xa8, 0xa4, 0x94, 0xf8, 0x14, 0x20, 0x38, 0xce, 0x14, 0x0c, 0xa8, 0x16,
        0x44, 0x70, 0xd1, 0x07, 0xfa, 0xd8, 0xea, 0xec, 0x26, 0xfa, 0x91, 0x62,
        0x89, 0x29, 0x19, 0xa8, 0x54, 0xd7, 0x37, 0x6e, 0x04, 0xb4, 0xfa, 0x5d,
        0xd9, 0x1b, 0x81, 0x84, 0xc8, 0xe2, 0x72, 0x00, 0x00, 0x00,
    ];
    const PNG_1: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00\x00\x02\x00\x01\xe5'\xde\xfc\x00\x00\x00\x00IEND\xaeB`\x82";

    let ws = TempDirGuard::new("kejian-test-siyuan-rescue");
    let data = ws.path.join("data");
    let nb = data.join("20250601000001-boxrscu");
    let av_dir = data.join("storage").join("av");
    let assets_dir = data.join("assets");
    std::fs::create_dir_all(nb.join(".siyuan")).unwrap();
    std::fs::create_dir_all(&av_dir).unwrap();
    std::fs::create_dir_all(&assets_dir).unwrap();
    std::fs::write(nb.join(".siyuan/conf.json"), r#"{"name":"抢救测试本"}"#).unwrap();

    let av_list_id = "20250602100000-avlista";
    let av_quote_id = "20250602100001-avquota";
    let av_orphan_id = "20250602100002-avorpha";
    let av_empty_id = "20250602100003-avempty";

    let make_av = |id: &str, name: &str, has_row: bool| {
        let values = if has_row {
            serde_json::json!([{ "blockID": "r1", "block": { "content": format!("{name}-行1") } }])
        } else {
            serde_json::json!([])
        };
        serde_json::json!({
            "id": id,
            "name": name,
            "keyIDs": ["k1"],
            "keyValues": [{ "key": { "id": "k1", "name": "名称", "type": "block" }, "values": values }],
            "views": [{ "id": "v1", "name": "表格", "type": "table", "table": { "columns": [{ "id": "k1" }] } }]
        })
    };
    for (id, name, has_row) in [
        (av_list_id, "列表内表", true),
        (av_quote_id, "引用内表", true),
        (av_orphan_id, "作者", true),
        (av_empty_id, "空表", false),
    ] {
        std::fs::write(
            av_dir.join(format!("{id}.json")),
            serde_json::to_vec(&make_av(id, name, has_row)).unwrap(),
        )
        .unwrap();
    }

    // 资产：无 xmlns 的 HTML5 SVG、gzip 压缩 .svg、伪装 .gif 的 HTML 404、含空格日文 PNG
    std::fs::write(
        assets_dir.join("html5.svg"),
        br##"<svg width="20" height="20"><rect width="20" height="20" fill="#2563eb"/></svg>"##,
    )
    .unwrap();
    std::fs::write(assets_dir.join("packed.svg"), GZIP_SVG).unwrap();
    std::fs::write(
        assets_dir.join("fake.gif"),
        b"<!doctype html><html><body>404 Not Found</body></html>",
    )
    .unwrap();
    let jp_spaced = "CocosCreator2.1～3-20250606110415-14dlklp.0のエディタソースを 読もう.png";
    std::fs::write(assets_dir.join(jp_spaced), PNG_1).unwrap();

    let doc_id = "20250603100000-docnstd";
    let doc_sy = serde_json::json!({
        "ID": doc_id,
        "Type": "NodeDocument",
        "Properties": { "id": doc_id, "title": "嵌套与恢复" },
        "Children": [
            {
                "Type": "NodeList",
                "ListData": { "Typ": 0 },
                "Children": [
                    {
                        "Type": "NodeListItem",
                        "ListData": { "Typ": 0 },
                        "Children": [
                            { "Type": "NodeParagraph", "Children": [{ "Type": "NodeText", "Data": "含数据库项" }] },
                            { "Type": "NodeAttributeView", "AttributeViewID": av_list_id }
                        ]
                    }
                ]
            },
            {
                "Type": "NodeBlockquote",
                "Children": [
                    { "Type": "NodeAttributeView", "AttributeViewID": av_quote_id }
                ]
            },
            {
                "Type": "NodeParagraph",
                "Children": [
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "无命名空间" },
                        { "Type": "NodeLinkDest", "Data": "assets/html5.svg" }
                    ]},
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "压缩SVG" },
                        { "Type": "NodeLinkDest", "Data": "assets/packed.svg" }
                    ]},
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "失效图" },
                        { "Type": "NodeLinkDest", "Data": "assets/fake.gif" }
                    ]},
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "截断日文" },
                        { "Type": "NodeLinkDest", "Data": "assets/CocosCreator2.1～3-20250606110415-14dlklp.0のエディタソースを" }
                    ]}
                ]
            }
        ]
    });
    std::fs::write(nb.join(format!("{doc_id}.sy")), serde_json::to_vec(&doc_sy).unwrap()).unwrap();
    std::fs::write(
        nb.join("spaced_md.md"),
        format!("![日文图](assets/{jp_spaced})\n"),
    )
    .unwrap();

    let st_dir = TempDirGuard::new("kejian-test-siyuan-rescue-store");
    let storage = Storage {
        local_disk: StorageDisk::Local {
            root: st_dir.path.clone(),
        },
        public_disk: StorageDisk::Local {
            root: st_dir.path.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: st_dir.path.join("private"),
        },
    };
    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Owner", "owner@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();
    let opts = ImportOptions::new(org.id, user.id, false).with_storage(storage);

    let r1 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    // 抢救测试本 + 嵌套与恢复 + spaced_md + 未引用思源数据库文件夹 + 作者 + 空表
    assert_eq!(r1.notes_created, 6);
    // html5.svg + packed.svg + .sy 截断前缀命中的 jp_spaced + .md 全名命中的 jp_spaced = 4
    assert_eq!(r1.images_imported, 4);
    assert_eq!(r1.attachments_imported, 1, "fake.gif HTML should be downgraded and saved as attachment");
    assert!(!r1.warnings.iter().any(|w| w.contains("fake.gif")), "warnings={:?}", r1.warnings);
    assert!(!r1.warnings.iter().any(|w| w.contains("空表")), "empty AV should be imported without skip warning: {:?}", r1.warnings);
    assert!(!r1.warnings.iter().any(|w| w.contains("列表内表")));
    assert!(!r1.warnings.iter().any(|w| w.contains("引用内表")));
    assert!(!r1.warnings.iter().any(|w| w.contains("作者")));

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    let nested = all_notes.iter().find(|n| n.title == "嵌套与恢复").unwrap();
    assert_eq!(nested.format, "docxml");
    let parsed = parse_docxml(&nested.body).unwrap();
    let db_count = parsed
        .blocks
        .iter()
        .filter(|b| matches!(&b.kind, BlockKind::Raw { tag, .. } if kejian_notes::is_inline_db_tag(tag)))
        .count();
    assert_eq!(db_count, 2, "both list-nested and blockquote-nested AVs must be preserved");
    assert!(!nested.body.contains("assets/html5.svg"));
    assert!(!nested.body.contains("assets/packed.svg"));
    assert!(!nested.body.contains("assets/CocosCreator2.1～3-20250606110415-14dlklp.0のエディタソースを"));
    assert!(!nested.body.contains("assets/fake.gif"));
    assert!(nested.body.contains(&format!("/storage/local/{}/attachments/siyuan-", org.id)));
    assert!(nested.body.contains("📎 失效图"));

    let spaced_md = all_notes.iter().find(|n| n.title == "spaced_md").unwrap();
    assert!(spaced_md.body.contains(&format!("/storage/local/{}/notes/siyuan-", org.id)));

    let orphan_folder = all_notes.iter().find(|n| n.title == "未引用思源数据库").unwrap();
    let author_db = all_notes.iter().find(|n| n.title == "作者").unwrap();
    assert_eq!(author_db.parent_note_id, Some(orphan_folder.id));
    assert_eq!(author_db.format, "docxml");
    assert!(author_db.body.contains("<kejian-db>"));
    let empty_db = all_notes.iter().find(|n| n.title == "空表").unwrap();
    assert_eq!(empty_db.parent_note_id, Some(orphan_folder.id));
    assert_eq!(empty_db.format, "docxml");
    assert!(empty_db.body.contains("<kejian-db>"));

    // 二次重导完全幂等
    let r2 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r2.notes_created, 0);
    assert_eq!(r2.note_revisions_created, 0);
    assert_eq!(r2.images_imported, 0);
    assert_eq!(r2.attachments_imported, 0);
    assert_eq!(r2.skipped_existing, 6);
}

#[tokio::test]
async fn siyuan_imports_link_attachments_downgrades_non_image_and_skips_empty() {
    use kejian_core::storage::{Storage, StorageDisk};
    use kejian_notes::database::parse_inline_db;
    use kejian_notes::engine::parse_docxml;
    use kejian_notes::fdl_core::model::BlockKind;
    use kejian_notes::fdl_core::table::Value as TVal;

    let tmp = TempDirGuard::new("kejian-test-siyuan-attachments");
    let data = tmp.path.join("data");
    let nb = data.join("20250701120000-attbox1");
    let assets = data.join("assets");
    let av_dir = data.join("storage").join("av");
    std::fs::create_dir_all(nb.join(".siyuan")).unwrap();
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::create_dir_all(&av_dir).unwrap();

    std::fs::write(nb.join(".siyuan").join("conf.json"), r#"{"name":"附件本"}"#).unwrap();
    std::fs::write(assets.join("manual-20250701120001-aaaaaaa.pdf"), b"%PDF-1.4 manual").unwrap();
    std::fs::write(assets.join("report-20250701120002-bbbbbbb.docx"), b"PK\x03\x04docx").unwrap();
    std::fs::write(assets.join("sheet-20250701120003-ccccccc.xlsx"), b"PK\x03\x04xlsx").unwrap();
    std::fs::write(assets.join("guide.pdf"), b"%PDF-1.4 guide").unwrap();
    std::fs::write(assets.join("clip-20250701120004-ddddddd.html"), b"<html>403</html>").unwrap();
    std::fs::write(assets.join("empty-20250701120005-eeeeeee.bin"), b"").unwrap();
    std::fs::write(assets.join("avdoc-20250701120006-fffffff.pdf"), b"%PDF-1.4 av").unwrap();

    let av_json = serde_json::json!({
        "id": "20250701120010-attav01",
        "name": "资料库",
        "keyValues": [
            {
                "key": { "id": "k1", "name": "名称", "type": "block" },
                "values": [{ "id": "v1", "keyID": "k1", "blockID": "r1", "type": "block", "block": { "id": "r1", "content": "条目A" } }]
            },
            {
                "key": { "id": "k2", "name": "附件", "type": "mAsset" },
                "values": [{ "id": "v2", "keyID": "k2", "blockID": "r1", "type": "mAsset", "mAsset": [
                    { "type": "file", "name": "avdoc.pdf", "content": "assets/avdoc-20250701120006-fffffff.pdf" }
                ]}]
            }
        ],
        "views": [{ "id": "view1", "name": "表格", "type": "table" }]
    });
    std::fs::write(
        av_dir.join("20250701120010-attav01.json"),
        serde_json::to_vec(&av_json).unwrap(),
    )
    .unwrap();

    let sy_doc = serde_json::json!({
        "ID": "20250701120020-attdoc1",
        "Type": "NodeDocument",
        "Properties": { "id": "20250701120020-attdoc1", "title": "附件汇总" },
        "Children": [
            {
                "Type": "NodeParagraph",
                "Children": [
                    { "Type": "NodeTextMark", "TextMarkType": "a", "TextMarkAHref": "assets/manual-20250701120001-aaaaaaa.pdf", "TextMarkTextContent": "手册.pdf" },
                    { "Type": "NodeText", "Data": " " },
                    { "Type": "NodeTextMark", "TextMarkType": "a", "TextMarkAHref": "assets/report-20250701120002-bbbbbbb.docx", "TextMarkTextContent": "报告.docx" },
                    { "Type": "NodeText", "Data": " " },
                    { "Type": "NodeLink", "Children": [
                        { "Type": "NodeLinkText", "Data": "表格.xlsx" },
                        { "Type": "NodeLinkDest", "Data": "assets/sheet-20250701120003-ccccccc.xlsx" }
                    ]},
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "image.png" },
                        { "Type": "NodeLinkDest", "Data": "assets/clip-20250701120004-ddddddd.html" }
                    ]},
                    { "Type": "NodeImage", "Children": [
                        { "Type": "NodeLinkText", "Data": "空文件" },
                        { "Type": "NodeLinkDest", "Data": "assets/empty-20250701120005-eeeeeee.bin" }
                    ]}
                ]
            },
            {
                "Type": "NodeAttributeView",
                "AttributeViewID": "20250701120010-attav01"
            }
        ]
    });
    std::fs::write(
        nb.join("20250701120020-attdoc1.sy"),
        serde_json::to_vec(&sy_doc).unwrap(),
    )
    .unwrap();
    std::fs::write(
        nb.join("md_att.md"),
        "下载 [说明书](assets/guide.pdf) 与 `![ignore](assets/guide.pdf)`\n",
    )
    .unwrap();

    let st_dir = TempDirGuard::new("kejian-test-siyuan-att-store");
    let storage = Storage {
        local_disk: StorageDisk::Local {
            root: st_dir.path.clone(),
        },
        public_disk: StorageDisk::Local {
            root: st_dir.path.join("public"),
        },
        private_disk: StorageDisk::Local {
            root: st_dir.path.join("private"),
        },
    };
    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Owner", "owner@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();

    // Dry-run 统计 6 个非空附件且零落盘
    let dry_opts = ImportOptions::new(org.id, user.id, true).with_storage(storage.clone());
    let dry = run_import_path(db, ImportKind::Siyuan, &data, &dry_opts).await.unwrap();
    assert_eq!(dry.images_imported, 0);
    assert_eq!(dry.attachments_imported, 6);
    assert!(!st_dir.path.join(org.id.to_string()).exists());

    // 正式导入
    let opts = ImportOptions::new(org.id, user.id, false).with_storage(storage.clone());
    let r1 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r1.images_imported, 0);
    assert_eq!(r1.attachments_imported, 6);
    assert!(
        r1.warnings.iter().any(|w| w.contains("跳过空附件（0 字节）") && w.contains("empty-20250701120005-eeeeeee.bin")),
        "warnings={:?}",
        r1.warnings
    );

    let all_notes = notes::Entity::find()
        .filter(notes::Column::OrganizationId.eq(org.id))
        .all(db)
        .await
        .unwrap();
    let att_prefix = format!("/storage/local/{}/attachments/siyuan-", org.id);
    let doc = all_notes.iter().find(|n| n.title == "附件汇总").unwrap();
    assert!(!doc.body.contains("assets/manual-"), "pdf link rewritten: {}", doc.body);
    assert!(!doc.body.contains("assets/report-"), "docx link rewritten: {}", doc.body);
    assert!(!doc.body.contains("assets/sheet-"), "xlsx link rewritten: {}", doc.body);
    assert!(!doc.body.contains("assets/clip-"), "html image downgraded: {}", doc.body);
    assert!(doc.body.contains("📎 clip.html"), "generic alt replaced with friendly filename: {}", doc.body);
    assert!(doc.body.contains("assets/empty-"), "empty file stays literal");
    assert!(doc.body.contains(&att_prefix));

    // AV mAsset 附件已重写
    let parsed_doc = parse_docxml(&doc.body).unwrap();
    let db_xml = parsed_doc
        .blocks
        .iter()
        .find_map(|b| match &b.kind {
            BlockKind::Raw { tag, xml } if kejian_notes::is_inline_db_tag(tag) => Some(xml.clone()),
            _ => None,
        })
        .unwrap();
    let base = parse_inline_db(&db_xml).unwrap();
    let f_att = base.tables[0].fields.iter().find(|f| f.name == "附件").unwrap();
    let TVal::Files(atts) = base.tables[0].records[0].get(f_att.id) else {
        panic!("expected AV files");
    };
    assert!(atts[0].path.starts_with(&att_prefix));
    assert!(atts[0].path.ends_with(".pdf"));

    let md = all_notes.iter().find(|n| n.title == "md_att").unwrap();
    assert!(md.body.contains(&att_prefix), "md link rewritten: {}", md.body);
    assert!(md.body.contains("`![ignore](assets/guide.pdf)`"), "code span untouched");

    // 幂等重导
    let r2 = run_import_path(db, ImportKind::Siyuan, &data, &opts).await.unwrap();
    assert_eq!(r2.notes_created, 0);
    assert_eq!(r2.images_imported, 0);
    assert_eq!(r2.attachments_imported, 0);
    assert_eq!(r2.skipped_existing, 3);
}
