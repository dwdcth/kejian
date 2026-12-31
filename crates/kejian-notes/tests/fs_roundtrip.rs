//! `.md` 目录导出/导入往返（tempfile 临时目录，不触碰真实用户目录）：
//! 导出 → 导入到全新库 → 再导出，逐字节一致（忽略时间戳——frontmatter
//! 本就不含时间戳）；锚点、标签、关联 id、可见性、标记位全部保真。

mod common;

use common::{test_syntax, MemSink};
use sea_orm::{ConnectOptions, Database};
use kejian_core::enums::{NoteFormat, NoteVisibility};
use kejian_notes::fs_sync::{export_note_md, export_notes_to_dir, import_notes_from_dir, NoteFrontMatter};
use kejian_notes::service::{create_schema, NewNote, NotesService};
use std::collections::BTreeMap;
use std::path::Path;
use uuid::Uuid;

fn read_tree(dir: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
                out.insert(rel, std::fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

async fn fresh_service() -> (NotesService, Uuid, Uuid) {
    let mut opt = ConnectOptions::new("sqlite::memory:");
    opt.max_connections(1);
    let db = Database::connect(opt).await.expect("memory sqlite");
    create_schema(&db).await.expect("schema");
    let org = Uuid::new_v4();
    let user = Uuid::new_v4();
    (NotesService::new(db), org, user)
}

fn note_input(org: Uuid, author: Uuid, title: &str, body: &str) -> NewNote {
    NewNote {
        organization_id: org,
        author_id: author,
        visibility: NoteVisibility::Org,
        title: title.into(),
        format: NoteFormat::Markdown,
        body: body.into(),
        project_id: None,
        task_id: None,
        time_entry_id: None,
        parent_note_id: None,
        tags: Vec::new(),
        auto_extract_tasks: true,
        device_id: None,
    }
}

#[tokio::test]
async fn export_import_export_is_byte_identical() {
    let (svc, org, alice) = fresh_service().await;
    let syntax = test_syntax();

    // 三篇笔记：普通 + 带 D13 锚点/关联 + 私密/归档/置顶
    let default_task_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let mut n1 = note_input(org, alice, "每日 计划", "初始");
    n1.tags = vec!["工作".into(), "每日".into()];
    n1.project_id = Some(project_id);
    n1.task_id = Some(default_task_id);
    let a = svc.create_note(n1).await.unwrap();
    // 走一次 D13 保存，让正文带锚点
    let mut sink = MemSink::new();
    let (a, _) = svc
        .save_body(
            org,
            a.id,
            "- [ ] 写周报 +kejian #周报 ^t_abcd1234\n- @time 09:00-10:30 晨会 ^e_abcd5678\n\n[[另一篇 笔记]]",
            "加任务",
            alice,
            None,
            &syntax,
            &mut sink,
        )
        .await
        .unwrap();

    let b = svc
        .create_note(note_input(org, alice, "另一篇 笔记", "被链接的正文\n第二行"))
        .await
        .unwrap();

    let mut priv_in = note_input(org, alice, "私密备忘", "只有我能看");
    priv_in.visibility = NoteVisibility::Private;
    priv_in.auto_extract_tasks = false;
    let c = svc.create_note(priv_in).await.unwrap();
    svc.update_meta(org, c.id, None, Some(true), Some(true), None, None).await.unwrap();

    // 列出（含归档）导出到临时目录
    let all = svc.list_notes(org, alice, true).await.unwrap();
    assert_eq!(all.len(), 3);
    let dir1 = tempfile::tempdir().unwrap();
    assert_eq!(export_notes_to_dir(&all, dir1.path()).unwrap(), 3);

    // 目录里是 3 个 .md；文件名来自标题 slug
    let tree1 = read_tree(dir1.path());
    assert_eq!(tree1.len(), 3);
    assert!(tree1.keys().any(|k| k.ends_with(".md")));

    // 导入到全新库
    let imported = import_notes_from_dir(dir1.path()).unwrap();
    assert_eq!(imported.len(), 3);
    let (svc2, org2, alice2) = fresh_service().await;
    for i in &imported {
        svc2.upsert_imported_note(i, org2, alice2).await.unwrap();
    }
    let all2 = svc2.list_notes(org2, alice2, true).await.unwrap();
    assert_eq!(all2.len(), 3);

    // 再导出到目录 2，逐字节对比
    let dir2 = tempfile::tempdir().unwrap();
    export_notes_to_dir(&all2, dir2.path()).unwrap();
    let tree2 = read_tree(dir2.path());
    assert_eq!(tree1, tree2, "导出→导入→导出 必须逐字节一致");

    // 保真核对（从导入库断言）
    let a2 = all2.iter().find(|m| m.id == a.id).expect("id 经 frontmatter 保留");
    assert_eq!(a2.title, "每日 计划");
    assert_eq!(a2.tags_list(), vec!["工作", "每日"]);
    assert_eq!(a2.project_id, Some(project_id));
    assert_eq!(a2.task_id, Some(default_task_id));
    assert_eq!(a2.body, a.body, "正文（含行尾锚点与 wiki 链接）原样保留");
    assert!(a2.body.contains("^t_abcd1234") && a2.body.contains("^e_abcd5678"));
    let b2 = all2.iter().find(|m| m.id == b.id).unwrap();
    assert_eq!(b2.body, b.body);
    let c2 = all2.iter().find(|m| m.id == c.id).unwrap();
    assert_eq!(c2.visibility, "private");
    assert!(!c2.auto_extract_tasks);
    assert!(c2.pinned && c2.archived);

    // 同库幂等重导入（upsert 已有 kejian_id → 更新而非新建）
    let before = svc2.list_notes(org2, alice2, true).await.unwrap().len();
    for i in &imported {
        svc2.upsert_imported_note(i, org2, alice2).await.unwrap();
    }
    assert_eq!(svc2.list_notes(org2, alice2, true).await.unwrap().len(), before);
}

#[tokio::test]
async fn import_walks_subdirectories_and_handles_bare_md() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("子目录")).unwrap();
    std::fs::write(dir.path().join("顶层.md"), "# 顶层\n内容\n").unwrap();
    std::fs::write(dir.path().join("子目录/嵌套.md"), "# 嵌套\n内容\n").unwrap();
    std::fs::write(dir.path().join("忽略.txt"), "不是 markdown").unwrap();

    let imported = import_notes_from_dir(dir.path()).unwrap();
    assert_eq!(imported.len(), 2);
    let titles: Vec<&str> = imported.iter().map(|i| i.title.as_str()).collect();
    assert!(titles.contains(&"顶层") && titles.contains(&"嵌套"));
    // 无 frontmatter：保守默认 private + 开提取
    assert!(imported.iter().all(|i| i.meta.visibility == "private"));
    assert!(imported.iter().all(|i| i.meta.auto_extract_tasks));
}

#[tokio::test]
async fn frontmatter_contains_expected_keys_and_null() {
    let (svc, org, alice) = fresh_service().await;
    let n = svc.create_note(note_input(org, alice, "键检查", "正文")).await.unwrap();
    let md = export_note_md(&n);
    assert!(md.starts_with("---\n"));
    for key in [
        "kejian_id:",
        "title: 键检查",
        "visibility: org",
        "tags: []",
        "project_id: null",
        "pinned: false",
        "archived: false",
        "auto_extract_tasks: true",
    ] {
        assert!(md.contains(key), "缺少 {key}：\n{md}");
    }
    let fm = NoteFrontMatter::parse_yaml(fdl_core::markdown::front_yaml(
        fdl_core::markdown::front_matter(&md).0,
    ));
    assert_eq!(fm.id, Some(n.id));
    assert_eq!(fm.tags, Vec::<String>::new());
    assert!(fm.auto_extract_tasks);
}

#[tokio::test]
async fn export_preserves_attachment_relative_paths() {
    let (svc, org, alice) = fresh_service().await;
    let body = "![图](./assets/pic.png)\n\n见 [附件](files/report.pdf)";
    let n = svc.create_note(note_input(org, alice, "带附件", body)).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    export_notes_to_dir(std::slice::from_ref(&n), dir.path()).unwrap();
    let imported = import_notes_from_dir(dir.path()).unwrap();
    assert_eq!(imported[0].body.trim_end(), body, "附件相对路径原样保留");
}
