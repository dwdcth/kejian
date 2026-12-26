use std::io::{Cursor, Write};
use std::path::PathBuf;

use sea_orm::{
    ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend, EntityTrait,
    QueryFilter, Statement,
};
use sjgl_core::backend::SjglBackend;
use sjgl_core::entities::{projects, task_dependencies, tasks, time_entries};
use sjgl_import::{ImportKind, ImportOptions, run_import_bytes, run_import_path};
use sjgl_notes::entities::{note_links, note_revisions, notes};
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
    let tmp = TempDirGuard::new("sjgl-test-pagico3");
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

    let backend = SjglBackend::connect_memory().await.unwrap();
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
    let lib = TempDirGuard::new("sjgl-test-quiet");
    let outside = TempDirGuard::new("sjgl-test-outside");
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

    let backend = SjglBackend::connect_memory().await.unwrap();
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
    let dir = TempDirGuard::new("sjgl-test-siyuan");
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
    let backend = SjglBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("SyUser", "sy@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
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
    let zip_backend = SjglBackend::connect_memory().await.unwrap();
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
            },
        )
        .await
        .is_err()
    );
}
