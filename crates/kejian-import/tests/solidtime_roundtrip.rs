use std::collections::HashSet;
use std::io::{Cursor, Write};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use kejian_core::backend::KejianBackend;
use kejian_core::entities::{
    clients, members, project_members, projects, tags, tasks, time_entries,
};
use kejian_import::{
    ImportKind, ImportOptions, export_detailed_csv, export_solidtime_zip, run_import_bytes,
    zip_safe,
};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, content) in files {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn dt(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> NaiveDateTime {
    NaiveDateTime::new(
        NaiveDate::from_ymd_opt(y, m, d).unwrap(),
        NaiveTime::from_hms_opt(hh, mm, ss).unwrap(),
    )
}

#[tokio::test]
async fn solidtime_export_import_roundtrip_and_idempotency() {
    let src_backend = KejianBackend::connect_memory().await.unwrap();
    let (src_user, src_org) = src_backend
        .bootstrap_local_user("Alice", "alice@example.com", "password123")
        .await
        .unwrap();
    let src_db = src_backend.db();
    let src_member = members::Entity::find()
        .filter(members::Column::OrganizationId.eq(src_org.id))
        .filter(members::Column::UserId.eq(src_user.id))
        .one(src_db)
        .await
        .unwrap()
        .unwrap();

    let now = dt(2025, 3, 1, 8, 0, 0);
    let client = clients::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("Acme, \"Corp\"".into()),
        organization_id: Set(src_org.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    let tag = tags::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("backend".into()),
        organization_id: Set(src_org.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    let project = projects::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("Apollo".into()),
        color: Set("#42a5f5".into()),
        billable_rate: Set(Some(12000)),
        is_public: Set(true),
        client_id: Set(Some(client.id)),
        organization_id: Set(src_org.id),
        is_billable: Set(true),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    project_members::ActiveModel {
        id: Set(Uuid::new_v4()),
        billable_rate: Set(Some(15000)),
        project_id: Set(project.id),
        user_id: Set(src_user.id),
        member_id: Set(src_member.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    let proj_task = tasks::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("Design API".into()),
        project_id: Set(Some(project.id)),
        organization_id: Set(src_org.id),
        status: Set("todo".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    // Inbox task (project_id IS NULL)
    tasks::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("Inbox note".into()),
        project_id: Set(None),
        organization_id: Set(src_org.id),
        status: Set("todo".into()),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    // Work entry with tag and quotes in description
    time_entries::ActiveModel {
        id: Set(Uuid::new_v4()),
        description: Set("Implemented \"sync\", phase 1".into()),
        start: Set(dt(2025, 3, 1, 9, 0, 0)),
        end_: Set(Some(dt(2025, 3, 1, 10, 30, 0))),
        billable_rate: Set(Some(15000)),
        billable: Set(true),
        type_: Set("work".into()),
        tags: Set(serde_json::json!([tag.id])),
        user_id: Set(src_user.id),
        member_id: Set(src_member.id),
        is_imported: Set(false),
        organization_id: Set(src_org.id),
        project_id: Set(Some(project.id)),
        client_id: Set(Some(client.id)),
        task_id: Set(Some(proj_task.id)),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    // Break entry
    time_entries::ActiveModel {
        id: Set(Uuid::new_v4()),
        description: Set("Lunch".into()),
        start: Set(dt(2025, 3, 1, 12, 0, 0)),
        end_: Set(Some(dt(2025, 3, 1, 12, 45, 0))),
        billable: Set(false),
        type_: Set("break".into()),
        tags: Set(serde_json::json!([])),
        user_id: Set(src_user.id),
        member_id: Set(src_member.id),
        is_imported: Set(false),
        organization_id: Set(src_org.id),
        created_at: Set(Some(now)),
        updated_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(src_db)
    .await
    .unwrap();

    let zip_bytes = export_solidtime_zip(src_db, src_org.id).await.unwrap();
    let archive = ZipArchive::new(Cursor::new(&zip_bytes)).unwrap();
    let names: HashSet<String> = (0..archive.len())
        .map(|i| archive.name_for_index(i).unwrap().to_string())
        .collect();
    assert_eq!(names.len(), 10);
    for expected in [
        "organizations.csv",
        "organization_invitations.csv",
        "time_entries.csv",
        "clients.csv",
        "projects.csv",
        "project_members.csv",
        "members.csv",
        "tasks.csv",
        "tags.csv",
        "meta.json",
    ] {
        assert!(names.contains(expected), "missing {expected} in export ZIP");
    }

    // Export detailed CSV check
    let csv_out = export_detailed_csv(src_db, src_org.id).await.unwrap();
    assert!(csv_out.starts_with(
        "Description,Task,Project,Client,User,Start,End,Duration,Duration (decimal),Billable,Break,Tags"
    ));
    assert!(csv_out.contains("1:30:00"));
    assert!(csv_out.contains("1.50"));
    assert!(csv_out.contains("Lunch"));

    // Import into clean destination DB: dry-run first
    let dst_backend = KejianBackend::connect_memory().await.unwrap();
    let (dst_user, dst_org) = dst_backend
        .bootstrap_local_user("Bob", "bob@example.com", "password123")
        .await
        .unwrap();
    let dst_db = dst_backend.db();

    let dry_opts = ImportOptions {
        organization_id: dst_org.id,
        actor_user_id: dst_user.id,
        dry_run: true,
        storage: None,
    };
    let dry_sum = run_import_bytes(dst_db, ImportKind::Solidtime, &zip_bytes, &dry_opts)
        .await
        .unwrap();
    assert!(dry_sum.dry_run);
    assert_eq!(dry_sum.clients_created, 1);
    assert_eq!(dry_sum.projects_created, 1);
    assert_eq!(dry_sum.tasks_created, 2);
    assert_eq!(dry_sum.tags_created, 1);
    assert_eq!(dry_sum.time_entries_created, 2);
    assert!(
        clients::Entity::find()
            .filter(clients::Column::OrganizationId.eq(dst_org.id))
            .all(dst_db)
            .await
            .unwrap()
            .is_empty()
    );

    // Real import
    let opts = ImportOptions {
        organization_id: dst_org.id,
        actor_user_id: dst_user.id,
        dry_run: false,
        storage: None,
    };
    let sum = run_import_bytes(dst_db, ImportKind::Solidtime, &zip_bytes, &opts)
        .await
        .unwrap();
    assert_eq!(sum.clients_created, 1);
    assert_eq!(sum.projects_created, 1);
    assert_eq!(sum.tasks_created, 2);
    assert_eq!(sum.tags_created, 1);
    assert_eq!(sum.time_entries_created, 2);

    let dst_tasks = tasks::Entity::find()
        .filter(tasks::Column::OrganizationId.eq(dst_org.id))
        .all(dst_db)
        .await
        .unwrap();
    assert!(dst_tasks.iter().any(|t| t.name == "Inbox note" && t.project_id.is_none()));

    let dst_entries = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(dst_org.id))
        .all(dst_db)
        .await
        .unwrap();
    let work_entry = dst_entries
        .iter()
        .find(|e| e.type_ == "work")
        .expect("work entry");
    assert_eq!(work_entry.description, "Implemented \"sync\", phase 1");
    assert_eq!(work_entry.tags_uuids().len(), 1, "roundtrip must preserve tag");
    let dst_tag = tags::Entity::find()
        .filter(tags::Column::OrganizationId.eq(dst_org.id))
        .one(dst_db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(work_entry.tags_uuids()[0], dst_tag.id);
    assert!(dst_entries.iter().any(|e| e.type_ == "break" && !e.billable));

    // Second import must be idempotent
    let sum2 = run_import_bytes(dst_db, ImportKind::Solidtime, &zip_bytes, &opts)
        .await
        .unwrap();
    assert_eq!(sum2.clients_created, 0);
    assert_eq!(sum2.projects_created, 0);
    assert_eq!(sum2.tasks_created, 0);
    assert_eq!(sum2.tags_created, 0);
    assert_eq!(sum2.time_entries_created, 0);
    assert!(sum2.skipped_existing >= 6);
}

#[tokio::test]
async fn csv_and_toggl_json_importers() {
    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Importer", "importer@example.com", "password123")
        .await
        .unwrap();
    let db = backend.db();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };

    // generic_projects
    let gp = "name,client\nWebsite,Beta Client\n";
    let s = run_import_bytes(db, ImportKind::GenericProjects, gp.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.clients_created, 1);
    assert_eq!(s.projects_created, 1);

    // generic_time_entries
    let gte = "description,billable,client,project,tags,start,end,task,user_name,user_email\n\
               Kickoff,true,Beta Client,Website,\"planning,sync\",2025-02-01T09:00:00Z,2025-02-01T10:00:00Z,Setup,Dev,dev@example.com\n";
    let s = run_import_bytes(db, ImportKind::GenericTimeEntries, gte.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.time_entries_created, 1);
    assert_eq!(s.tags_created, 2);
    assert_eq!(s.tasks_created, 1);

    // toggl_time_entries CSV
    let tte = "User,Email,Client,Project,Task,Description,Billable,Start date,Start time,End date,End time,Tags\n\
               Dev,dev@example.com,TogglClient,TogglProj,Spec,Draft spec,Yes,2025-02-02,08:00:00,2025-02-02,09:30:00,\"docs, v1\"\n";
    let s = run_import_bytes(db, ImportKind::TogglTimeEntries, tte.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.time_entries_created, 1);
    assert_eq!(s.clients_created, 1);
    assert_eq!(s.projects_created, 1);

    // toggl_data_importer JSON ZIP
    let toggl_zip = make_zip(&[
        ("clients.json", br#"[{"id":10,"name":"TJ Client","archived":false}]"#),
        ("tags.json", br#"[{"name":"tj-tag"}]"#),
        ("workspace_users.json", br#"[{"uid":99,"name":"TJ User","email":"tj@example.com"}]"#),
        ("projects.json", br##"[{"id":20,"name":"TJ Proj","client_id":10,"color":"#ff5500","billable":true,"rate":80.5,"is_private":false}]"##),
        ("projects_users/20.json", br#"[{"user_id":99,"rate":95.0}]"#),
        ("tasks/20.json", br#"[{"id":30,"name":"TJ Task","active":true}]"#),
    ]);
    let s = run_import_bytes(db, ImportKind::TogglDataImporter, &toggl_zip, &opts)
        .await
        .unwrap();
    assert_eq!(s.clients_created, 1);
    assert_eq!(s.tags_created, 1);
    assert_eq!(s.users_created, 1);
    assert_eq!(s.projects_created, 1);
    assert_eq!(s.tasks_created, 1);

    // clockify_projects
    let cp = "Project,Client,Status,Visibility,Billability,Tasks,Billable Rate (USD),Estimated (h)\n\
              ClockProj,ClockClient,Active,Public,Yes,\"T1, T2\",100.5,4\n";
    let s = run_import_bytes(db, ImportKind::ClockifyProjects, cp.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.clients_created, 1);
    assert_eq!(s.projects_created, 1);
    assert_eq!(s.tasks_created, 2);

    // clockify_time_entries: AM/PM + break skip
    let cte = "Project,Client,Description,Task,User,Group,Email,Tags,Type,Billable,Start Date,Start Time,End Date,End Time\n\
               ClockProj,ClockClient,Afternoon work,T1,CUser,,cuser@example.com,clk,Regular,Yes,02/03/2025,02:15 PM,02/03/2025,03:45 PM\n\
               BreakProj,BreakClient,Coffee break,BreakTask,CUser,,cuser@example.com,brk,Break,Yes,02/03/2025,12:30 AM,02/03/2025,12:45 AM\n";
    let s = run_import_bytes(db, ImportKind::ClockifyTimeEntries, cte.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.time_entries_created, 2);
    // Break row must NOT have created BreakClient / BreakProj / BreakTask / brk
    assert!(
        clients::Entity::find()
            .filter(clients::Column::OrganizationId.eq(org.id))
            .filter(clients::Column::Name.eq("BreakClient"))
            .one(db)
            .await
            .unwrap()
            .is_none()
    );
    let break_entry = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org.id))
        .filter(time_entries::Column::Description.eq("Coffee break"))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(break_entry.type_, "break");
    assert!(!break_entry.billable);
    assert!(break_entry.project_id.is_none());
    assert_eq!(break_entry.start, dt(2025, 2, 3, 0, 30, 0));
    let work_clk = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org.id))
        .filter(time_entries::Column::Description.eq("Afternoon work"))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(work_clk.start, dt(2025, 2, 3, 14, 15, 0));
    assert_eq!(work_clk.end_, Some(dt(2025, 2, 3, 15, 45, 0)));

    // harvest_clients, harvest_projects (comma decimal), harvest_time_entries (comma decimal)
    let hc = "Client Name\nHarvestCo\n";
    let s = run_import_bytes(db, ImportKind::HarvestClients, hc.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.clients_created, 1);

    let hp = "Client,Project,Budget,Billable Hours\nHarvestCo,HarvProj,\"12,5\",\"5,0\"\n";
    let s = run_import_bytes(db, ImportKind::HarvestProjects, hp.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.projects_created, 1);
    let proj = projects::Entity::find()
        .filter(projects::Column::OrganizationId.eq(org.id))
        .filter(projects::Column::Name.eq("HarvProj"))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proj.estimated_time, Some(45_000));
    assert!(proj.is_billable);

    let hte = "Date,Hours,Client,Project,Task,Billable?,First Name,Last Name,Notes\n\
               2025-02-04,\"1,5\",HarvestCo,HarvProj,HarvTask,Yes,Jane,Doe,Audit\n";
    let s = run_import_bytes(db, ImportKind::HarvestTimeEntries, hte.as_bytes(), &opts)
        .await
        .unwrap();
    assert_eq!(s.time_entries_created, 1);
    let he = time_entries::Entity::find()
        .filter(time_entries::Column::OrganizationId.eq(org.id))
        .filter(time_entries::Column::Description.eq("Audit"))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(he.get_duration_seconds(), Some(5400));
}

#[tokio::test]
async fn zip_slip_symlink_and_bomb_are_rejected() {
    let backend = KejianBackend::connect_memory().await.unwrap();
    let (user, org) = backend
        .bootstrap_local_user("Sec", "sec@example.com", "password123")
        .await
        .unwrap();
    let opts = ImportOptions {
        organization_id: org.id,
        actor_user_id: user.id,
        dry_run: false,
        storage: None,
    };

    // ../evil.json
    let evil_parent = make_zip(&[("../evil.json", b"{}")]);
    assert!(
        run_import_bytes(backend.db(), ImportKind::Solidtime, &evil_parent, &opts)
            .await
            .is_err()
    );

    // /abs.json
    let evil_abs = make_zip(&[("/abs.json", b"{}")]);
    assert!(
        run_import_bytes(backend.db(), ImportKind::Solidtime, &evil_abs, &opts)
            .await
            .is_err()
    );

    // Windows drive path
    let evil_win = make_zip(&[("C:\\evil.json", b"{}")]);
    assert!(
        run_import_bytes(backend.db(), ImportKind::Solidtime, &evil_win, &opts)
            .await
            .is_err()
    );

    // Symlink entry inside ZIP
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let sym_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer
        .add_symlink("clients.csv", "/etc/passwd", sym_opts)
        .unwrap();
    let symlink_zip = writer.finish().unwrap().into_inner();
    assert!(
        run_import_bytes(backend.db(), ImportKind::Solidtime, &symlink_zip, &opts)
            .await
            .is_err()
    );

    // Oversized single entry (Zip bomb guard)
    let big_payload = vec![b'A'; 4096];
    let bomb_zip = make_zip(&[("big.json", &big_payload)]);
    let err = zip_safe::read_zip_entries_with_limits(&bomb_zip, 10, 1024, 10_000).unwrap_err();
    assert!(matches!(err, kejian_core::KejianError::BadRequest(_)));

    // Total size limit exceeded across multiple small entries
    let multi_zip = make_zip(&[("a.txt", &vec![b'x'; 700]), ("b.txt", &vec![b'y'; 700])]);
    let err2 = zip_safe::read_zip_entries_with_limits(&multi_zip, 10, 1000, 1000).unwrap_err();
    assert!(matches!(err2, kejian_core::KejianError::BadRequest(_)));
}
