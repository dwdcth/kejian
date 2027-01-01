//! NotesService 全流程（`sqlite::memory:` 临时库）：CRUD/可见性/软删过滤、
//! 修订 diff 与恢复、双链刷新与反向链接、拼音+关键词搜索、D13 端到端
//! （refs 落库/幂等/解绑软删/复活/auto_extract 开关）。

mod common;

use common::{test_syntax, MemSink};
use sea_orm::{ColumnTrait, ConnectOptions, Database, DatabaseConnection, EntityTrait, QueryFilter};
use kejian_core::enums::{NoteFormat, NoteVisibility};
use kejian_core::error::KejianError;
use kejian_notes::entities::{note_entity_refs, note_links, note_revisions};
use kejian_notes::service::{create_schema, NewNote, NotesService};
use uuid::Uuid;

async fn setup() -> (DatabaseConnection, NotesService, Uuid, Uuid, Uuid) {
    // sqlite 内存库按连接隔离：池固定 1 条连接，建表与查询共享同一库。
    let mut opt = ConnectOptions::new("sqlite::memory:");
    opt.max_connections(1);
    let db = Database::connect(opt).await.expect("connect memory sqlite");
    create_schema(&db).await.expect("create schema");
    let svc = NotesService::new(db.clone());
    (db, svc, Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4())
}

fn new_note(org: Uuid, author: Uuid, title: &str, body: &str) -> NewNote {
    NewNote {
        organization_id: org,
        author_id: author,
        visibility: NoteVisibility::Org,
        title: title.to_string(),
        format: NoteFormat::Markdown,
        body: body.to_string(),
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
async fn crud_visibility_soft_delete_and_restore() {
    let (_db, svc, org, alice, bob) = setup().await;

    let org_note = svc.create_note(new_note(org, alice, "公开笔记", "共享内容")).await.unwrap();
    let mut priv_input = new_note(org, alice, "私密笔记", "只有我能看");
    priv_input.visibility = NoteVisibility::Private;
    let priv_note = svc.create_note(priv_input).await.unwrap();

    // 可见性：bob 只看得到 org 笔记；alice 两条都可见
    let bob_list = svc.list_notes(org, bob, false).await.unwrap();
    assert_eq!(bob_list.len(), 1);
    assert_eq!(bob_list[0].id, org_note.id);
    let alice_list = svc.list_notes(org, alice, false).await.unwrap();
    assert_eq!(alice_list.len(), 2);

    // 跨 org 不可见
    let other_org = Uuid::new_v4();
    assert!(matches!(
        svc.get_note(other_org, org_note.id).await,
        Err(KejianError::NotFound(_))
    ));

    // update_meta：置顶 + 归档 + 标签
    let m = svc
        .update_meta(
            org,
            org_note.id,
            None,
            Some(true),
            Some(true),
            None,
            Some(vec!["工作".into()]),
        )
        .await
        .unwrap();
    assert!(m.pinned && m.archived);
    assert_eq!(m.tags_list(), vec!["工作"]);
    assert_eq!(m.sync_version, 2);

    // 归档默认不出现在 list（include_archived=true 才出）
    assert!(svc.list_notes(org, alice, false).await.unwrap().iter().all(|n| n.id != org_note.id));
    assert!(
        svc.list_notes(org, alice, true).await.unwrap().iter().any(|n| n.id == org_note.id)
    );

    // 软删：get/list 立即不可见
    svc.soft_delete_note(org, org_note.id).await.unwrap();
    assert!(matches!(svc.get_note(org, org_note.id).await, Err(KejianError::NotFound(_))));
    assert!(svc.list_notes(org, alice, true).await.unwrap().iter().all(|n| n.id != org_note.id));
    // 软删行仍在库里（墓碑）
    let raw = kejian_notes::entities::notes::Entity::find_by_id(org_note.id)
        .one(&_db)
        .await
        .unwrap()
        .unwrap();
    assert!(raw.deleted_at.is_some());

    // 恢复
    let restored = svc.restore_note(org, org_note.id).await.unwrap();
    assert!(restored.deleted_at.is_none());
    assert!(svc.get_note(org, org_note.id).await.is_ok());
    // 恢复不存在的墓碑 → NotFound
    assert!(matches!(svc.restore_note(org, priv_note.id).await, Err(KejianError::NotFound(_))));
}

#[tokio::test]
async fn revisions_diff_and_restore() {
    let (_db, svc, org, alice, _bob) = setup().await;
    let mut sink = MemSink::new();
    let syntax = test_syntax();

    let n = svc.create_note(new_note(org, alice, "版本笔记", "第一行\n第二行")).await.unwrap();
    // 创建即有一条初始修订
    let revs = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].body, "第一行\n第二行");

    let (v2, _) = svc
        .save_body(org, n.id, "第一行\n第二行改\n第三行", "第二次编辑", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    assert_eq!(v2.body, "第一行\n第二行改\n第三行");
    assert_eq!(v2.sync_version, 2);
    let revs = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[1].body, "第一行\n第二行", "修订保存的是修改前的旧正文");
    assert_eq!(revs[1].summary.as_deref(), Some("第二次编辑"));

    // diff：旧（v1）→ 新（v2）
    let diff = svc.revision_diff(org, n.id, revs[0].id, revs[1].id).await.unwrap();
    assert_eq!(diff.added, 0);
    assert_eq!(diff.removed, 0);
    assert!(diff.lines.iter().all(|l| l.kind == kejian_notes::DiffKind::Same));

    // 与当前正文的 diff 用 revision vs 再保存一次
    let (v3, _) = svc
        .save_body(org, n.id, "只有一行", "清空重写", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    assert_eq!(v3.body, "只有一行");
    let revs = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs.len(), 3);
    let diff = svc.revision_diff(org, n.id, revs[1].id, revs[2].id).await.unwrap();
    assert!(diff.added > 0 && diff.removed > 0, "有增有删：{diff:?}");

    // 恢复到第一版
    let restored = svc.restore_revision(org, n.id, revs[0].id, alice).await.unwrap();
    assert_eq!(restored.body, "第一行\n第二行");
    let revs = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs.len(), 4, "恢复前把当前正文存了快照");
    assert_eq!(revs[3].body, "只有一行");
    assert_eq!(revs[3].summary.as_deref(), Some("恢复前快照"));

    // 修订归属校验：错误 note_id → NotFound
    assert!(matches!(
        svc.revision_diff(org, Uuid::new_v4(), revs[0].id, revs[1].id).await,
        Err(KejianError::NotFound(_))
    ));
    // 修订表行数
    let count = note_revisions::Entity::find()
        .filter(note_revisions::Column::NoteId.eq(n.id))
        .all(&_db)
        .await
        .unwrap()
        .len();
    assert_eq!(count, 4);
}

#[tokio::test]
async fn autosave_coalesces_revisions_within_60s_while_manual_save_always_snapshots() {
    let (_db, svc, org, alice, _bob) = setup().await;
    let syntax = test_syntax();
    let n = svc
        .create_note(new_note(org, alice, "自动保存笔记", "v0"))
        .await
        .unwrap();
    let mut sink = MemSink::new();

    // 第 1 次自动保存：应插入一条 "自动保存" 修订（总数 2：初始版本 + 自动保存）
    svc.save_body(org, n.id, "v1", "自动保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    let revs1 = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs1.len(), 2);
    assert_eq!(revs1[1].summary.as_deref(), Some("自动保存"));

    // 第 2 次自动保存（60s 内连续输入）：正文仍会更新，但合并跳过冗余修订（总数仍为 2）
    let (after_auto2, _) = svc
        .save_body(org, n.id, "v2", "自动保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    assert_eq!(after_auto2.body, "v2");
    let revs2 = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs2.len(), 2, "60s 内连续自动保存应合并修订");

    // 手动保存：无论间隔多久均必须保留独立快照（总数增至 3）
    svc.save_body(org, n.id, "v3", "桌面端保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    let revs3 = svc.list_revisions(org, n.id).await.unwrap();
    assert_eq!(revs3.len(), 3);
    assert_eq!(revs3[2].summary.as_deref(), Some("桌面端保存"));
}

#[tokio::test]
async fn wiki_links_refresh_and_backlinks() {
    let (db, svc, org, alice, _bob) = setup().await;

    let target = svc.create_note(new_note(org, alice, "项目笔记", "目标正文")).await.unwrap();
    let src = svc
        .create_note(new_note(
            org,
            alice,
            "会议纪要",
            "见 [[项目笔记]] 的细节，另见 [[项目笔记|别名]] 与 [[悬空链接]]。\n```\n[[代码块里不算]]\n```",
        ))
        .await
        .unwrap();

    // 创建时已刷新链接（去重后 2 个 target：项目笔记、悬空链接；代码块内不算）
    let links = note_links::Entity::find()
        .filter(note_links::Column::SourceNoteId.eq(src.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(links.len(), 2);
    let resolved: Vec<_> = links.iter().filter(|l| l.target_note_id == Some(target.id)).collect();
    assert_eq!(resolved.len(), 1, "[[项目笔记]] / [[项目笔记|别名]] 去重解析到同一个 target id");
    assert!(links.iter().any(|l| l.target_title.as_deref() == Some("悬空链接") && l.target_note_id.is_none()));

    // 反向链接面板
    let back = svc.backlinks(org, target.id).await.unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].id, src.id);

    // 正文改掉链接 → 重建后反链消失
    let mut sink = MemSink::new();
    svc.save_body(org, src.id, "不再链接任何笔记", "删链接", alice, None, &test_syntax(), &mut sink)
        .await
        .unwrap();
    assert!(svc.backlinks(org, target.id).await.unwrap().is_empty());
    let links = note_links::Entity::find()
        .filter(note_links::Column::SourceNoteId.eq(src.id))
        .all(&db)
        .await
        .unwrap();
    assert!(links.is_empty());

    // 手动 refresh 也幂等
    let mut sink2 = MemSink::new();
    svc.save_body(org, src.id, "重新 [[项目笔记]]", "再加链接", alice, None, &test_syntax(), &mut sink2)
        .await
        .unwrap();
    assert_eq!(svc.refresh_note_links(org, src.id).await.unwrap(), 1);
    assert_eq!(svc.backlinks(org, target.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn refresh_note_links_tx_clears_stale_skips_self_and_resolves() {
    use sea_orm::{ActiveModelTrait, TransactionTrait};
    let (db, svc, org, alice, _bob) = setup().await;

    let target = svc
        .create_note(new_note(org, alice, "目标笔记", "正文"))
        .await
        .unwrap();
    let src = svc
        .create_note(new_note(org, alice, "来源笔记", "见 [[目标笔记]] [[来源笔记]] [[悬空A]]"))
        .await
        .unwrap();

    // 自环被跳过，仅保留目标笔记（已解析）与悬空A（未解析）。
    let links = note_links::Entity::find()
        .filter(note_links::Column::SourceNoteId.eq(src.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(links.len(), 2);
    assert!(links.iter().any(|l| l.target_note_id == Some(target.id)));
    assert!(links
        .iter()
        .any(|l| l.target_title.as_deref() == Some("悬空A") && l.target_note_id.is_none()));
    assert!(links
        .iter()
        .all(|l| l.target_title.as_deref() != Some("来源笔记")));

    // 更新为无链接正文并直接调用 refresh_note_links_tx → 早退路径仍应清空旧链接。
    let mut am: kejian_notes::entities::notes::ActiveModel = src.clone().into();
    am.body = sea_orm::Set("纯文本不再包含链接".into());
    am.update(&db).await.unwrap();

    let tx = db.begin().await.unwrap();
    assert_eq!(
        NotesService::refresh_note_links_tx(&tx, org, src.id)
            .await
            .unwrap(),
        0
    );
    tx.commit().await.unwrap();

    let after = note_links::Entity::find()
        .filter(note_links::Column::SourceNoteId.eq(src.id))
        .all(&db)
        .await
        .unwrap();
    assert!(after.is_empty(), "早退路径应清除旧 note_links");
}

#[tokio::test]
async fn list_note_headers_search_ids_and_backlinks_mentions() {
    let (_db, svc, org, alice, bob) = setup().await;
    let target = svc
        .create_note(new_note(org, alice, "核心架构", "本文描述核心架构"))
        .await
        .unwrap();
    let linked = svc
        .create_note(new_note(
            org,
            alice,
            "周报",
            "本周推进 [[核心架构]] 落地，详情见下",
        ))
        .await
        .unwrap();
    let mentioned = svc
        .create_note(new_note(
            org,
            alice,
            "会议记录",
            "讨论了核心架构的并发模型，含特殊关键词 xyzzy_unique",
        ))
        .await
        .unwrap();
    let mut secret_in = new_note(org, alice, "私密草稿", "提到核心架构 xyzzy_unique");
    secret_in.visibility = NoteVisibility::Private;
    let _secret = svc.create_note(secret_in).await.unwrap();

    // 1. list_note_headers 返回可见元数据且不含正文
    let headers_alice = svc.list_note_headers(org, alice, false).await.unwrap();
    assert_eq!(headers_alice.len(), 4);
    assert!(headers_alice.iter().any(|h| h.id == target.id && h.title == "核心架构"));
    let headers_bob = svc.list_note_headers(org, bob, false).await.unwrap();
    assert_eq!(headers_bob.len(), 3, "bob 不应看到 alice 的私密草稿");

    // 2. search_note_ids_by_body 命中标题/正文且遵守可见性
    assert!(svc.search_note_ids_by_body(org, alice, "  ", 20).await.unwrap().is_empty());
    let hits_alice = svc
        .search_note_ids_by_body(org, alice, "xyzzy_unique", 20)
        .await
        .unwrap();
    assert_eq!(hits_alice.len(), 2);
    assert!(hits_alice.contains(&mentioned.id));
    let hits_bob = svc
        .search_note_ids_by_body(org, bob, "xyzzy_unique", 20)
        .await
        .unwrap();
    assert_eq!(hits_bob, vec![mentioned.id]);

    // 3. note_backlinks_and_mentions 分离已链接反链与未链接提及（排除私密对 bob 的泄露）
    let (bl_a, mn_a) = svc
        .note_backlinks_and_mentions(org, alice, target.id, &target.title, 20)
        .await
        .unwrap();
    assert_eq!(bl_a.len(), 1);
    assert_eq!(bl_a[0].0, linked.id);
    assert!(mn_a.iter().any(|(id, _, _)| *id == mentioned.id));
    assert!(mn_a.iter().all(|(id, _, _)| *id != linked.id));
    let (bl_b, mn_b) = svc
        .note_backlinks_and_mentions(org, bob, target.id, &target.title, 20)
        .await
        .unwrap();
    assert_eq!(bl_b.len(), 1);
    assert_eq!(mn_b.len(), 1);
    assert_eq!(mn_b[0].0, mentioned.id);
}

#[tokio::test]
async fn refresh_note_links_batch_tx_batches_resolves_and_clears() {
    use sea_orm::TransactionTrait;
    let (db, svc, org, alice, _bob) = setup().await;

    let target = svc
        .create_note(new_note(org, alice, "汇总页", "被引用"))
        .await
        .unwrap();
    // 构造超过 64 条的 wiki 链接，覆盖 insert_many(64) 分片边界。
    let many_links = (0..70)
        .map(|i| format!("[[悬空项{i}]]"))
        .collect::<Vec<_>>()
        .join(" ");
    let body_a = format!("引用 [[汇总页]] [[笔记A]] {many_links}");
    let body_b = "引用 [[汇总页]] 与 [[笔记B]]".to_string();
    let note_a = svc.create_note(new_note(org, alice, "笔记A", &body_a)).await.unwrap();
    let note_b = svc.create_note(new_note(org, alice, "笔记B", &body_b)).await.unwrap();

    let tx = db.begin().await.unwrap();
    let entries = vec![
        (note_a.id, note_a.title.as_str(), body_a.as_str()),
        (note_b.id, note_b.title.as_str(), body_b.as_str()),
    ];
    let count = NotesService::refresh_note_links_batch_tx(&tx, org, &entries)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // note_a: 汇总页 + 70 悬空（跳过自环 笔记A）= 71；note_b: 汇总页（跳过自环 笔记B）= 1。
    assert_eq!(count, 72);
    let back = svc.backlinks(org, target.id).await.unwrap();
    assert_eq!(back.len(), 2);

    let a_links = note_links::Entity::find()
        .filter(note_links::Column::SourceNoteId.eq(note_a.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(a_links.len(), 71);
    assert!(a_links
        .iter()
        .any(|l| l.target_title.as_deref() == Some("汇总页") && l.target_note_id == Some(target.id)));
    assert!(a_links
        .iter()
        .any(|l| l.target_title.as_deref() == Some("悬空项69") && l.target_note_id.is_none()));
    assert!(a_links
        .iter()
        .all(|l| l.target_title.as_deref() != Some("笔记A")));

    // 全部移除链接后批量刷新 → 全部旧记录被清空。
    let tx2 = db.begin().await.unwrap();
    let cleared = NotesService::refresh_note_links_batch_tx(
        &tx2,
        org,
        &[
            (note_a.id, note_a.title.as_str(), "无链接"),
            (note_b.id, note_b.title.as_str(), "无链接"),
        ],
    )
    .await
    .unwrap();
    tx2.commit().await.unwrap();
    assert_eq!(cleared, 0);
    assert!(svc.backlinks(org, target.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn search_pinyin_keyword_tag_and_visibility() {
    let (_db, svc, org, alice, bob) = setup().await;

    let mut n1 = new_note(org, alice, "读书笔记", "时间管理的思考\n番茄工作法");
    n1.tags = vec!["读书".into(), "效率".into()];
    let book = svc.create_note(n1).await.unwrap();
    let _plan = svc.create_note(new_note(org, alice, "2026 计划", "年度目标")).await.unwrap();
    let mut priv_note = new_note(org, alice, "私密日记", "读书心得");
    priv_note.visibility = NoteVisibility::Private;
    let secret = svc.create_note(priv_note).await.unwrap();

    // 拼音：biji → 读书笔记；dushu → 读书笔记
    let hits = svc.search_notes(org, alice, "biji", 10).await.unwrap();
    assert!(hits.iter().any(|h| h.id == book.id), "{hits:?}");
    let hits = svc.search_notes(org, alice, "dushu", 10).await.unwrap();
    assert!(hits.iter().any(|h| h.id == book.id));
    assert!(hits.iter().any(|h| h.pinyin), "拼音命中标记");

    // 中文关键词（标题/正文）
    assert!(svc.search_notes(org, alice, "番茄", 10).await.unwrap().iter().any(|h| h.id == book.id));
    // 英文数字标题
    assert!(svc.search_notes(org, alice, "2026", 10).await.unwrap().iter().any(|h| h.title.contains("2026")));
    // 含空白/标点的查询不 panic、无命中即空
    assert!(svc.search_notes(org, alice, "  ", 10).await.unwrap().is_empty());
    assert!(svc.search_notes(org, alice, "读书 番茄", 10).await.unwrap().iter().any(|h| h.id == book.id));

    // 标签搜索
    let hits = svc.search_notes(org, alice, "#效率", 10).await.unwrap();
    assert!(hits.iter().any(|h| h.id == book.id));

    // 无命中
    assert!(svc.search_notes(org, alice, "zzzz", 10).await.unwrap().is_empty());

    // 可见性：bob 搜不到 alice 的私密笔记（即便关键词命中）
    let hits = svc.search_notes(org, bob, "读书", 10).await.unwrap();
    assert!(hits.iter().all(|h| h.id != secret.id));
    assert!(hits.iter().any(|h| h.id == book.id), "org 公开笔记 bob 可见");

    // limit 生效
    let all = svc.search_notes(org, alice, "读书", 10).await.unwrap();
    let lim = svc.search_notes(org, alice, "读书", 1).await.unwrap();
    assert!(all.len() >= 1 && lim.len() <= 1);

    // 标签 + 关键词 必须取交集（不能是并集）
    let mut only_tag_note = new_note(org, alice, "普通清单", "买菜做饭");
    only_tag_note.tags = vec!["效率".into()];
    let only_tag = svc.create_note(only_tag_note).await.unwrap();
    let both_hits = svc.search_notes(org, alice, "#效率 番茄", 10).await.unwrap();
    assert!(both_hits.iter().any(|h| h.id == book.id));
    assert!(
        both_hits.iter().all(|h| h.id != only_tag.id),
        "tag + keyword must be AND, not OR: {both_hits:?}"
    );

    // 标签 + 拼音 必须取交集
    let tag_py_hits = svc.search_notes(org, alice, "#效率 dushu", 10).await.unwrap();
    assert!(tag_py_hits.iter().any(|h| h.id == book.id));
    assert!(tag_py_hits.iter().all(|h| h.id != only_tag.id));

    // 多词拼音 + 中拼混搜
    let multi_py = svc.search_notes(org, alice, "dushu biji", 10).await.unwrap();
    assert!(multi_py.iter().any(|h| h.id == book.id));
    let mixed_py = svc.search_notes(org, alice, "dushu 番茄", 10).await.unwrap();
    assert!(mixed_py.iter().any(|h| h.id == book.id));

    // 正文拼音有界补足（仅出现在正文，不在标题；注：茄在 pinyin 库首读为 jia，此处用时间验证）
    let body_py = svc.search_notes(org, alice, "shijian", 10).await.unwrap();
    assert!(
        body_py.iter().any(|h| h.id == book.id && h.pinyin),
        "body-only pinyin should match: {body_py:?}"
    );
}

#[tokio::test]
async fn d13_save_body_end_to_end_refs_and_idempotency() {
    let (db, svc, org, alice, _bob) = setup().await;
    let syntax = test_syntax();

    let note = svc
        .create_note(new_note(org, alice, "每日笔记", "初始正文"))
        .await
        .unwrap();
    let mut sink = MemSink::new();
    let md = "- [ ] 买牛奶 +生活 #采购 15m\n- @time 09:00-10:30 晨会\n- [x] 已完成的 ^t_00c0ffee";
    let (m, out) = svc
        .save_body(org, note.id, md, "加指令", alice, Some("dev-a"), &syntax, &mut sink)
        .await
        .unwrap();
    // 无锚任务行 1 个 + 带既有锚任务行 1 个（按锚绑定）；工时 1 个
    assert_eq!(out.created_tasks, 2, "无锚建 1 + 既有锚绑定 1");
    assert_eq!(out.created_time_entries, 1);
    assert_eq!(sink.tasks_created.len(), 2);
    assert_eq!(sink.entries_created.len(), 1);
    // 正文回写锚点落库
    assert!(m.body.contains("买牛奶 +生活 #采购 15m ^t_"), "{}", m.body);
    assert!(m.body.contains("晨会 ^e_"), "{}", m.body);
    assert!(m.body.contains("^t_00c0ffee"), "既有锚点保留");
    assert_eq!(m.last_device_id.as_deref(), Some("dev-a"));
    // refs 表 3 行（含既有锚绑定）
    let refs = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs.len(), 3);
    assert!(refs.iter().all(|r| r.active && r.note_id == note.id));
    let task_ref = refs
        .iter()
        .find(|r| r.anchor.0.starts_with("^t_") && r.anchor.0 != "^t_00c0ffee")
        .unwrap();
    assert_eq!(task_ref.entity_type, "task");
    assert_eq!(task_ref.entity_id, sink.task_ids[0], "ref 绑定到 sink 返回的实体 id");
    let entry_ref = refs.iter().find(|r| r.entity_type == "time_entry").unwrap();
    assert_eq!(entry_ref.entity_id, sink.entry_ids[0]);

    // 幂等：同正文再存一次 → 零新建零更新零解绑
    let mut sink2 = MemSink::new();
    let (m2, out2) = svc
        .save_body(org, note.id, &m.body, "无改动保存", alice, None, &syntax, &mut sink2)
        .await
        .unwrap();
    assert_eq!(out2.created_total(), 0);
    assert_eq!(out2.updated, 0);
    assert_eq!(out2.unbound, 0);
    assert_eq!(sink2.total_calls(), 0);
    assert_eq!(m2.body, m.body);
    assert!(m2.sync_version > m.sync_version, "保存仍推进版本");

    // 行内容变化：改标题 → update_task 回调（不新建）
    let edited = m.body.replace("买牛奶", "买酸奶");
    let mut sink3 = MemSink::new();
    let (m3, out3) = svc
        .save_body(org, note.id, &edited, "改任务标题", alice, None, &syntax, &mut sink3)
        .await
        .unwrap();
    assert_eq!(out3.created_total(), 0);
    assert_eq!(out3.updated, 1);
    assert_eq!(sink3.tasks_updated.len(), 1);
    assert_eq!(sink3.tasks_updated[0].2.text.title, "买酸奶");
    let refs = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs.iter().filter(|r| r.active).count(), 3);

    // done 翻转 `- [ ]` → `- [x]` → update
    let done_edit = m3.body.replace("[ ] 买酸奶", "[x] 买酸奶");
    let mut sink4 = MemSink::new();
    let (_, out4) = svc
        .save_body(org, note.id, &done_edit, "完成任务", alice, None, &syntax, &mut sink4)
        .await
        .unwrap();
    assert_eq!(out4.created_total(), 0);
    assert_eq!(sink4.tasks_updated.len(), 1);
    assert!(matches!(
        sink4.tasks_updated[0].2.kind,
        kejian_core::contracts::DirectiveKind::Task { done: true }
    ));

    // 删行：只解绑（ref 软删），实体不动
    let keep: String = done_edit
        .lines()
        .filter(|l| !l.contains("@time") && !l.contains("^t_00c0ffee"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut sink5 = MemSink::new();
    let (m5, out5) = svc
        .save_body(org, note.id, &keep, "删两行", alice, None, &syntax, &mut sink5)
        .await
        .unwrap();
    assert_eq!(out5.unbound, 2);
    assert_eq!(sink5.removed.len(), 2);
    assert!(sink5.tasks_updated.is_empty() && sink5.entries_updated.is_empty());
    let refs = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs.iter().filter(|r| r.active).count(), 1);
    assert_eq!(refs.iter().filter(|r| !r.active).count(), 2, "软删不物理删除 ref 行");
    assert_eq!(m5.body, keep, "删行不发生锚点回写");
    // 软删 row 在表里仍带原 anchor（唯一索引占位，防复用冲突）
    let all_ref_rows = note_entity_refs::Entity::find()
        .filter(note_entity_refs::Column::NoteId.eq(note.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(all_ref_rows.len(), 3);

    // 复活：把删掉的工时行贴回去（带原锚）→ 复活 ref 而非新建
    let deleted_time = refs
        .iter()
        .find(|r| !r.active && r.entity_type == "time_entry")
        .expect("工时 ref 已软删");
    let with_time_back = format!("{keep}\n- @time 09:00-10:30 晨会 {}", deleted_time.anchor.0);
    let mut sink6 = MemSink::new();
    let (_, out6) = svc
        .save_body(org, note.id, &with_time_back, "撤销删除", alice, None, &syntax, &mut sink6)
        .await
        .unwrap();
    assert_eq!(out6.created_total(), 0, "复活原绑定，不重复建 time_entry");
    assert_eq!(out6.updated, 1);
    assert_eq!(sink6.entries_updated.len(), 1);
    assert_eq!(sink6.entries_updated[0].1, deleted_time.entity_id, "复活的是原实体");
    let refs = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs.iter().filter(|r| r.active).count(), 2);
}

#[tokio::test]
async fn d13_auto_extract_off_skips_directives() {
    let (db, svc, org, alice, _bob) = setup().await;
    let mut input = new_note(org, alice, "关闭提取", "初始");
    input.auto_extract_tasks = false;
    let note = svc.create_note(input).await.unwrap();

    let mut sink = MemSink::new();
    let md = "- [ ] 不应建任务\n- @time 09:00-10:00 不应建工时";
    let (m, out) = svc
        .save_body(org, note.id, md, "关开关保存", alice, None, &test_syntax(), &mut sink)
        .await
        .unwrap();
    assert_eq!(out.created_total(), 0);
    assert_eq!(sink.total_calls(), 0);
    assert_eq!(m.body, md, "不开提取时不回写锚点");
    assert!(NotesService::load_ref_rows(&db, org).await.unwrap().is_empty());

    // 打开开关后再保存 → 正常提取
    svc.update_meta(org, note.id, None, None, None, Some(true), None).await.unwrap();
    let (m2, out2) = svc
        .save_body(org, note.id, md, "开开关保存", alice, None, &test_syntax(), &mut sink)
        .await
        .unwrap();
    assert_eq!(out2.created_total(), 2);
    assert!(m2.body.contains("^t_") && m2.body.contains("^e_"));
}

#[tokio::test]
async fn folder_move_cycle_guard_and_delete_reparents_children() {
    let (_db, svc, org, alice, _bob) = setup().await;

    let mut f_root = new_note(org, alice, "根目录文件夹", "");
    f_root.format = NoteFormat::Folder;
    f_root.auto_extract_tasks = false;
    let root = svc.create_note(f_root).await.unwrap();
    assert_eq!(root.format_enum(), NoteFormat::Folder);

    let mut f_sub = new_note(org, alice, "子文件夹", "");
    f_sub.format = NoteFormat::Folder;
    f_sub.auto_extract_tasks = false;
    let sub = svc.create_note(f_sub).await.unwrap();

    let moved_sub = svc.move_note(org, sub.id, Some(root.id)).await.unwrap();
    assert_eq!(moved_sub.parent_note_id, Some(root.id));

    let note = svc.create_note(new_note(org, alice, "设计文档", "正文")).await.unwrap();
    let moved_note = svc.move_note(org, note.id, Some(sub.id)).await.unwrap();
    assert_eq!(moved_note.parent_note_id, Some(sub.id));

    // Reject self move and ancestor->descendant cycle
    assert!(matches!(
        svc.move_note(org, root.id, Some(root.id)).await,
        Err(KejianError::BadRequest(_))
    ));
    assert!(matches!(
        svc.move_note(org, root.id, Some(sub.id)).await,
        Err(KejianError::BadRequest(_))
    ));

    // Deleting sub-folder reparents child note up to root instead of orphaning it
    svc.delete_note_or_folder(org, sub.id).await.unwrap();
    assert!(matches!(svc.get_note(org, sub.id).await, Err(KejianError::NotFound(_))));
    let after = svc.get_note(org, note.id).await.unwrap();
    assert_eq!(after.parent_note_id, Some(root.id));
}

#[tokio::test]
async fn docxml_save_body_d13_and_entity_writeback_are_lossless() {
    use kejian_core::contracts::{AnchorId, EntityLineChange, EntityLineUpdate};
    use kejian_notes::{
        doc_to_markdown, diff_note_bodies, export_note_md, parse_docxml, render_docxml,
        update_note_line_from_entity, DiffKind, RichEditorSession,
    };
    use kejian_notes::fdl_core::editor::core::{Pos, Selection};
    use kejian_notes::fdl_core::model::BlockKind;

    let (_db, svc, org, alice, _bob) = setup().await;
    let syntax = test_syntax();

    // 构造含折叠标题、文字颜色、荧光高亮、块背景、待办与 @time 的 DocxXML
    let mut sess = RichEditorSession::from_markdown(
        "# 排期标题\n\n彩色重点\n\n- [ ] 完成核心接口 +开发 30m\n- @time 09:00-10:00 评审\n",
        "DocxXML 测试",
    );
    let h1_id = sess.doc().blocks[0].id;
    let p_id = sess.doc().blocks[1].id;
    assert!(sess.toggle_fold(h1_id));
    sess.set_block_bg(p_id, Some("light-yellow"));
    sess.core_mut().sel = Selection {
        anchor: Pos::new(p_id, 0),
        head: Pos::new(p_id, sess.core().len_of(p_id)),
    };
    sess.set_text_color(Some("red"));
    sess.set_bg_color(Some("yellow"));
    let initial_xml = sess.to_docxml();

    let mut input = new_note(org, alice, "DocxXML 测试", &initial_xml);
    input.format = NoteFormat::Docxml;
    let note = svc.create_note(input).await.unwrap();
    assert_eq!(note.format_enum(), NoteFormat::Docxml);

    // 1. save_body 执行 D13 同步并回写 ^t_ / ^e_ 锚点，同时 100% 保留 XML 样式与折叠态
    let mut sink = MemSink::new();
    let (saved, out) = svc
        .save_body(
            org,
            note.id,
            &initial_xml,
            "D13 DocxXML 同步",
            alice,
            Some("dev-xml"),
            &syntax,
            &mut sink,
        )
        .await
        .unwrap();
    assert_eq!(saved.format_enum(), NoteFormat::Docxml);
    assert_eq!(out.created_tasks, 1);
    assert_eq!(out.created_time_entries, 1);
    assert!(saved.body.contains("^t_") && saved.body.contains("^e_"), "{}", saved.body);

    let parsed = parse_docxml(&saved.body).expect("valid docxml after save_body");
    assert!(parsed.blocks[0].folded, "heading fold state must survive save_body");
    assert_eq!(
        parsed.blocks[1].bg.as_ref().map(|c| c.0.as_str()),
        Some("light-yellow"),
        "block bg must survive save_body"
    );
    assert!(
        parsed.blocks[1]
            .text
            .runs
            .iter()
            .any(|r| r.marks.text_color.as_ref().map(|c| c.0.as_str()) == Some("red")),
        "inline text color must survive save_body"
    );
    assert!(
        parsed.blocks[1]
            .text
            .runs
            .iter()
            .any(|r| r.marks.bg_color.as_ref().map(|c| c.0.as_str()) == Some("yellow")),
        "inline highlight bg must survive save_body"
    );

    // 幂等再保存一次：零新建、零更新、零解绑
    let mut sink2 = MemSink::new();
    let (saved2, out2) = svc
        .save_body(org, note.id, &saved.body, "幂等保存", alice, None, &syntax, &mut sink2)
        .await
        .unwrap();
    assert_eq!(out2.created_total(), 0);
    assert_eq!(out2.updated, 0);
    assert_eq!(out2.unbound, 0);
    assert_eq!(saved2.body, saved.body);

    // 2. 实体侧完成态回写：翻转 Todo { done: true } 且无损保留其他块样式
    let refs = NotesService::load_ref_rows(&_db, org).await.unwrap();
    let task_ref = refs.iter().find(|r| r.entity_type == "task").unwrap();
    let task_anchor: AnchorId = task_ref.anchor.clone();
    let updated_xml = update_note_line_from_entity(
        &saved.body,
        &EntityLineUpdate {
            anchor: task_anchor,
            entity_type: task_ref.entity_type.clone(),
            entity_id: task_ref.entity_id,
            change: EntityLineChange::TaskDone { done: true },
        },
    );
    let reparsed_after = parse_docxml(&updated_xml).expect("valid docxml after writeback");
    assert!(reparsed_after.blocks[0].folded);
    assert_eq!(
        reparsed_after.blocks[1].bg.as_ref().map(|c| c.0.as_str()),
        Some("light-yellow")
    );
    assert!(reparsed_after.blocks.iter().any(|b| matches!(b.kind, BlockKind::Todo { done: true })));

    // 3. export_note_md 输出干净 Markdown（不含 <title> 标签）
    let exported = export_note_md(&saved);
    assert!(!exported.contains("<title"), "export_note_md leaked xml:\n{exported}");
    assert!(exported.contains("完成核心接口"), "got:\n{exported}");

    // 4. doc_to_markdown 与 diff_note_bodies 返回干净文本 diff（不暴露 XML 标签）
    let md_view = doc_to_markdown(&updated_xml, &saved.title, NoteFormat::Docxml);
    assert!(!md_view.contains("<title"), "doc_to_markdown leaked xml:\n{md_view}");
    let mut modified_doc = reparsed_after.clone();
    modified_doc.blocks[1].text = kejian_notes::fdl_core::model::RichText::plain("彩色重点已修改");
    let modified_xml = render_docxml(&modified_doc);
    let diff = diff_note_bodies(&saved.body, &modified_xml, NoteFormat::Docxml);
    assert!(diff.added > 0 && diff.removed > 0, "{diff:?}");
    assert!(
        diff.lines
            .iter()
            .filter(|l| l.kind != DiffKind::Same)
            .all(|l| !l.text.contains("<title") && !l.text.contains("<p ")),
        "diff leaked raw xml tags: {:?}",
        diff.lines
    );
}

#[tokio::test]
async fn docxml_markdown_interop_and_revision_restore_format() {
    use kejian_notes::{looks_like_docxml, parse_docxml};

    let (_db, svc, org, alice, _bob) = setup().await;
    let syntax = test_syntax();

    // Create a legacy Markdown note first
    let md_note = svc
        .create_note(new_note(org, alice, "互转笔记", "# 旧版标题\n\n纯 Markdown 内容\n"))
        .await
        .unwrap();
    assert_eq!(md_note.format_enum(), NoteFormat::Markdown);

    // Upgrade it by saving DocxXML with a D13 task
    let xml = kejian_notes::engine::markdown_to_docxml(
        "# 新版标题\n\n- [ ] 升级测试任务 +开发 20m\n",
        "互转笔记",
    );
    let mut sink1 = MemSink::new();
    let (upgraded, out1) = svc
        .save_body(org, md_note.id, &xml, "升级 DocxXML", alice, None, &syntax, &mut sink1)
        .await
        .unwrap();
    assert_eq!(upgraded.format_enum(), NoteFormat::Docxml);
    assert_eq!(out1.created_tasks, 1);
    assert!(looks_like_docxml(&upgraded.body));
    // Verify SuppressBodySink prevented leaking synthetic Markdown to EntitySink::write_note_body
    assert_eq!(sink1.bodies.len(), 1, "write_note_body should be called once with final XML");
    assert!(
        looks_like_docxml(&sink1.bodies[0]),
        "EntitySink received non-DocxXML body: {}",
        sink1.bodies[0]
    );

    // Saving plain Markdown onto a DocxXML note auto-converts cleanly to DocxXML
    let mut sink2 = MemSink::new();
    let (saved_md, _) = svc
        .save_body(
            org,
            md_note.id,
            "# Markdown 回写\n\n正文依然存为无损 XML\n",
            "Markdown 写入",
            alice,
            None,
            &syntax,
            &mut sink2,
        )
        .await
        .unwrap();
    assert_eq!(saved_md.format_enum(), NoteFormat::Docxml);
    assert!(parse_docxml(&saved_md.body).is_ok());

    // Malformed XML starting with <title> must still fail with BadRequest
    let mut sink3 = MemSink::new();
    let bad = svc
        .save_body(org, md_note.id, "<title>broken", "坏 XML", alice, None, &syntax, &mut sink3)
        .await
        .unwrap_err();
    assert!(matches!(bad, KejianError::BadRequest(_)));

    // Restoring the initial Markdown revision flips note.format back to markdown
    let revs = svc.list_revisions(org, md_note.id).await.unwrap();
    let initial_rev = revs
        .iter()
        .find(|r| !looks_like_docxml(&r.body))
        .expect("initial markdown revision");
    let restored = svc
        .restore_revision(org, md_note.id, initial_rev.id, alice)
        .await
        .unwrap();
    assert_eq!(restored.format_enum(), NoteFormat::Markdown);
    assert!(!looks_like_docxml(&restored.body));
}

#[tokio::test]
async fn autosave_revisions_dedup_within_60s_and_skip_identical_body() {
    let (_db, svc, org, alice, _bob) = setup().await;
    let syntax = test_syntax();
    let note = svc.create_note(new_note(org, alice, "去重测试", "v0")).await.unwrap();
    let mut sink = MemSink::new();

    // 创建即有 1 条初始修订（body = v0）；首次自动保存记录修订（总数 = 2）
    svc.save_body(org, note.id, "v1", "自动保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    let revs1 = svc.list_revisions(org, note.id).await.unwrap();
    assert_eq!(revs1.len(), 2);

    // 60 秒窗口内连续自动保存应合并去重（总数仍为 2）
    svc.save_body(org, note.id, "v2", "自动保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    let revs2 = svc.list_revisions(org, note.id).await.unwrap();
    assert_eq!(revs2.len(), 2);

    // 显式保存产生新修订（总数 = 3）；随后正文未变再次显式保存不重复存档
    svc.save_body(org, note.id, "v3", "手动保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    let revs3 = svc.list_revisions(org, note.id).await.unwrap();
    assert_eq!(revs3.len(), 3);

    svc.save_body(org, note.id, "v3", "再次保存", alice, None, &syntax, &mut sink)
        .await
        .unwrap();
    let revs4 = svc.list_revisions(org, note.id).await.unwrap();
    assert_eq!(revs4.len(), 3);
}

#[tokio::test]
async fn note_delete_restore_and_disable_auto_extract_manage_entity_refs() {
    let (db, svc, org, alice, _bob) = setup().await;
    let syntax = test_syntax();
    let note = svc
        .create_note(new_note(org, alice, "生命周期笔记", "初始"))
        .await
        .unwrap();
    let mut sink = MemSink::new();
    let (saved, out) = svc
        .save_body(
            org,
            note.id,
            "- [ ] 测试锚点回收 15m",
            "加待办",
            alice,
            None,
            &syntax,
            &mut sink,
        )
        .await
        .unwrap();
    assert_eq!(out.created_tasks, 1);
    let refs = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs.iter().filter(|r| r.active && r.note_id == note.id).count(), 1);
    assert!(saved.body.contains("^t_"));

    // 1. soft_delete_note 同步软删 note_entity_refs
    svc.soft_delete_note(org, note.id).await.unwrap();
    let refs_del = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs_del.iter().filter(|r| r.active && r.note_id == note.id).count(), 0);

    // 2. restore_note 复活未被其他活跃笔记占用的 refs
    let _ = svc.restore_note(org, note.id).await.unwrap();
    let refs_restored = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs_restored.iter().filter(|r| r.active && r.note_id == note.id).count(), 1);

    // 3. delete_note_or_folder 同样软删 refs
    svc.delete_note_or_folder(org, note.id).await.unwrap();
    let refs_del2 = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs_del2.iter().filter(|r| r.active && r.note_id == note.id).count(), 0);

    // 恢复后再关闭 auto_extract_tasks -> 立即软删活跃 refs
    let _ = svc.restore_note(org, note.id).await.unwrap();
    let _ = svc
        .update_meta(org, note.id, None, None, None, Some(false), None)
        .await
        .unwrap();
    let refs_off = NotesService::load_ref_rows(&db, org).await.unwrap();
    assert_eq!(refs_off.iter().filter(|r| r.active && r.note_id == note.id).count(), 0);
}

#[tokio::test]
async fn fts5_trigram_search_short_fallback_and_mentions_work() {
    let (_db, svc, org, alice, bob) = setup().await;
    let target = svc
        .create_note(new_note(org, alice, "刻简架构", "核心主题文档"))
        .await
        .unwrap();
    let short_target = svc
        .create_note(new_note(org, alice, "账单", "季度账单汇总"))
        .await
        .unwrap();
    let clash = svc
        .create_note(new_note(
            org,
            alice,
            "[教程3.0] 草履虫Clash",
            "这里讨论了 刻简架构 与 账单 的自动化流程",
        ))
        .await
        .unwrap();
    let linked = svc
        .create_note(new_note(
            org,
            alice,
            "已链接来源",
            "参考 [[刻简架构]] 以及 刻简架构",
        ))
        .await
        .unwrap();
    let _priv_bob = svc
        .create_note(NewNote {
            visibility: NoteVisibility::Private,
            ..new_note(org, bob, "私密草履虫", "刻简架构 私密内容")
        })
        .await
        .unwrap();

    // >=3 字 中文与特殊符号通过 FTS5 trigram 命中，且严格隔离他人私密笔记
    let hits_zh = svc
        .search_note_ids_by_body(org, alice, "草履虫", 20)
        .await
        .unwrap();
    assert_eq!(hits_zh, vec![clash.id]);
    let hits_sym = svc
        .search_note_ids_by_body(org, alice, "[教程3.0]", 20)
        .await
        .unwrap();
    assert_eq!(hits_sym, vec![clash.id]);

    // 1-2 字短词走 LIKE 回退仍精准命中
    let hits_short = svc
        .search_note_ids_by_body(org, alice, "账单", 20)
        .await
        .unwrap();
    assert!(hits_short.contains(&short_target.id));
    assert!(hits_short.contains(&clash.id));

    // 3+ 字与 2 字未链接提及命中，且排除已有双链来源与他人私密笔记
    let (bl, mn) = svc
        .note_backlinks_and_mentions(org, alice, target.id, &target.title, 20)
        .await
        .unwrap();
    assert_eq!(bl.len(), 1);
    assert_eq!(bl[0].0, linked.id);
    assert_eq!(mn.len(), 1);
    assert_eq!(mn[0].0, clash.id);

    let (_bl2, mn2) = svc
        .note_backlinks_and_mentions(org, alice, short_target.id, &short_target.title, 20)
        .await
        .unwrap();
    assert_eq!(mn2.len(), 1);
    assert_eq!(mn2[0].0, clash.id);

    // 更新标题 + 软删后 FTS5 触发器同步生效
    let _ = svc
        .update_meta(
            org,
            clash.id,
            Some("网络分流终极手册".into()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let hits_new = svc
        .search_note_ids_by_body(org, alice, "终极手册", 20)
        .await
        .unwrap();
    assert_eq!(hits_new, vec![clash.id]);
    svc.soft_delete_note(org, clash.id).await.unwrap();
    let hits_del = svc
        .search_note_ids_by_body(org, alice, "终极手册", 20)
        .await
        .unwrap();
    assert!(hits_del.is_empty());
}

#[tokio::test]
async fn search_note_ids_supports_multi_word_and_like_escape_bm25_and_tags() {
    let (_db, svc, org, alice, _bob) = setup().await;

    let mut tagged = new_note(org, alice, "网络配置", "草履虫 分流规则 详细说明");
    tagged.tags = vec!["网络".into()];
    let n_tagged = svc.create_note(tagged).await.unwrap();

    let n_body_only = svc
        .create_note(new_note(org, alice, "日常记录", "今天研究了草履虫 分流以及系统架构"))
        .await
        .unwrap();
    let n_title_boost = svc
        .create_note(new_note(org, alice, "草履虫分流指南", "普通说明文字"))
        .await
        .unwrap();
    let n_cross = svc
        .create_note(new_note(org, alice, "系统概览", "后台核心架构演进"))
        .await
        .unwrap();
    let n_pct = svc
        .create_note(new_note(org, alice, "折扣活动", "全场 50% 优惠"))
        .await
        .unwrap();
    let _n_500 = svc
        .create_note(new_note(org, alice, "数字测试", "一共 500 条数据"))
        .await
        .unwrap();
    let n_under = svc
        .create_note(new_note(org, alice, "命名规范", "变量使用 a_b 下划线"))
        .await
        .unwrap();
    let _n_axb = svc
        .create_note(new_note(org, alice, "数学笔记", "乘积 axb 形式"))
        .await
        .unwrap();

    // 多词 AND：>=3 字 + 2 字（不相邻、跨标题/正文）
    let mix = svc
        .search_note_ids_by_body(org, alice, "草履虫 分流", 20)
        .await
        .unwrap();
    assert!(mix.contains(&n_tagged.id));
    assert!(mix.contains(&n_body_only.id));
    assert!(mix.contains(&n_title_boost.id));
    // bm25 标题权重更高：标题含「草履虫」「分流」的应排在纯正文命中的前面
    let pos_title = mix.iter().position(|id| *id == n_title_boost.id).unwrap();
    let pos_body = mix.iter().position(|id| *id == n_body_only.id).unwrap();
    assert!(
        pos_title < pos_body,
        "title match should rank ahead of body-only match: {mix:?}"
    );

    // 两个 >=3 字多词 AND
    let two_long = svc
        .search_note_ids_by_body(org, alice, "草履虫 分流规则", 20)
        .await
        .unwrap();
    assert_eq!(two_long, vec![n_tagged.id]);

    // 两个 2 字短词 + 全角空格跨标题与正文 AND
    let two_short = svc
        .search_note_ids_by_body(org, alice, "系统\u{3000}架构", 20)
        .await
        .unwrap();
    assert!(two_short.contains(&n_cross.id));
    assert!(two_short.contains(&n_body_only.id));
    assert!(!two_short.contains(&n_title_boost.id));

    // LIKE 通配符字面转义：% 与 _ 不会误命中 500 / axb
    let pct_hits = svc
        .search_note_ids_by_body(org, alice, "50%", 20)
        .await
        .unwrap();
    assert_eq!(pct_hits, vec![n_pct.id]);
    let under_hits = svc
        .search_note_ids_by_body(org, alice, "a_b", 20)
        .await
        .unwrap();
    assert_eq!(under_hits, vec![n_under.id]);

    // #tag 关键词 联合过滤
    let tag_hits = svc
        .search_note_ids_by_body(org, alice, "#网络 草履虫", 20)
        .await
        .unwrap();
    assert_eq!(tag_hits, vec![n_tagged.id]);
}

#[tokio::test]
async fn rewrite_image_url_in_note_coalesces_revisions_and_bumps_sync_version() {
    let (_db, svc, org, alice, _bob) = setup().await;
    let url1 = "https://cdn.example.com/img/1.png";
    let url2 = "https://cdn.example.com/img/2.png";
    let loc1 = "/storage/local/org/notes/remote-aaaaaaaaaaaaaaaaaaaaaaaa.png";
    let loc2 = "/storage/local/org/notes/remote-bbbbbbbbbbbbbbbbbbbbbbbb.png";

    let body = format!(
        "图一\n![]({url1})\n\n图二\n![]({url2})\n\n[外链保留]({url1})\n\n```\n![]({url1})\n```\n"
    );
    let note = svc
        .create_note(new_note(org, alice, "外链图片落库测试", &body))
        .await
        .unwrap();
    let v0 = note.sync_version;

    // 首次改写插入一条「外链图片本地入库」修订
    let out1 = svc
        .rewrite_image_url_in_note(org, note.id, url1, loc1, alice, Some("dev-mac"))
        .await
        .unwrap()
        .expect("url1 should rewrite");
    assert!(out1.contains(&format!("![]({loc1})")));
    assert!(out1.contains(&format!("[外链保留]({url1})")));
    assert!(out1.contains(&format!("```\n![]({url1})\n```")));

    // 300 秒内第二次改写应合并到同一条修订快照，同时递增 sync_version
    let out2 = svc
        .rewrite_image_url_in_note(org, note.id, url2, loc2, alice, Some("dev-mac"))
        .await
        .unwrap()
        .expect("url2 should rewrite");
    assert!(out2.contains(&format!("![]({loc1})")));
    assert!(out2.contains(&format!("![]({loc2})")));

    // 再次改写同一 URL 无变化应返回 None
    assert_eq!(
        svc.rewrite_image_url_in_note(org, note.id, url1, loc1, alice, Some("dev-mac"))
            .await
            .unwrap(),
        None
    );

    let reloaded = svc.get_note(org, note.id).await.unwrap();
    assert_eq!(reloaded.sync_version, v0 + 2);
    assert_eq!(reloaded.sync_seq, 0);
    let revs = svc.list_revisions(org, note.id).await.unwrap();
    let ingest_revs = revs
        .iter()
        .filter(|r| r.summary.as_deref() == Some("外链图片本地入库"))
        .count();
    assert_eq!(ingest_revs, 1, "consecutive ingests must coalesce into 1 revision");
}
