//! D13 全套门禁（SPEC §5.2.1 M3 测试门禁）：围栏代码块忽略（含嵌套/缩进）、
//! `#nolink` 跳过、重复 parse+sync 幂等、`- [x]`↔done 双向回写、`@time`
//! 三种形态解析与项目继承、删行仅解绑不删 time_entry、多端同步锚点不撞。

mod common;

use chrono::NaiveDate;
use common::{test_syntax, task_done, MemSink};
use kejian_core::contracts::{
    AnchorId, DirectiveKind, EntityLineChange, EntityLineUpdate, TimeRange,
};
use kejian_notes::directives::{
    parse_note_directives, sync_note_directives, update_note_line_from_entity,
};
use uuid::Uuid;

fn note_id() -> Uuid {
    Uuid::from_u64_pair(0x1111_2222, 1)
}

// ---------------------------------------------------------------- 围栏与 #nolink

#[test]
fn fenced_code_blocks_are_strictly_ignored() {
    let md = "\
- [ ] 真实任务
```rust
- [ ] 围栏内任务
- @time 09:00-10:00 围栏内工时
```
~~~
* [x] 波浪围栏内
~~~
````md
```
- [ ] 四反引号内的嵌套三反引号
```
````
  ```
  - [ ] 缩进围栏内（列表项内）
  ```
- [x] 另一个真实任务";
    let d = parse_note_directives(md, &test_syntax());
    let titles: Vec<&str> = d.iter().map(|x| x.text.title.as_str()).collect();
    assert_eq!(titles, vec!["真实任务", "另一个真实任务"]);
    assert!(matches!(d[1].kind, DirectiveKind::Task { done: true }));
}

#[test]
fn unclosed_fence_swallows_rest_of_file() {
    let md = "- [ ] 前\n```\n- [ ] 之后全在围栏里";
    let d = parse_note_directives(md, &test_syntax());
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].text.title, "前");
}

#[test]
fn nolink_lines_are_skipped() {
    let md = "\
- [ ] 普通过日子清单 #nolink
- [x] 也带 #nolink 的
- @time 09:00-10:00 工时行别带 #nolink
- [ ] 正常任务";
    let d = parse_note_directives(md, &test_syntax());
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].text.title, "正常任务");
}

// ---------------------------------------------------------------- 幂等

#[test]
fn repeated_parse_and_sync_is_idempotent() {
    let syntax = test_syntax();
    let md = "- [ ] 任务A\n- [ ] 任务B\n- @time 09:00-10:30 晨会";
    let mut sink = MemSink::new();

    let out1 = sync_note_directives(note_id(), md, &[], &syntax, &mut sink).unwrap();
    assert_eq!(out1.created_tasks, 2);
    assert_eq!(out1.created_time_entries, 1);
    assert_eq!(out1.updated, 0);
    assert_eq!(out1.refs.len(), 3);
    // 锚点回写到行尾（^t_ / ^e_）
    assert!(out1.new_body.contains("任务A ^t_"));
    assert!(out1.new_body.contains("任务B ^t_"));
    assert!(out1.new_body.contains("晨会 ^e_"));
    assert_eq!(sink.tasks_created.len(), 2);
    assert_eq!(sink.entries_created.len(), 1);

    // 第 2 次：同一正文（带着刚回写的锚点）+ 刚落库的 refs
    let mut sink2 = MemSink::new();
    let out2 =
        sync_note_directives(note_id(), &out1.new_body, &out1.refs, &syntax, &mut sink2).unwrap();
    assert_eq!(out2.created_total(), 0, "不重复建实体");
    assert_eq!(out2.updated, 0, "行没变不触发实体更新");
    assert_eq!(out2.unbound, 0);
    assert_eq!(out2.new_body, out1.new_body, "正文不再变化（锚点不再追加）");
    assert_eq!(sink2.total_calls(), 0, "sink 零回调");
    assert_eq!(out2.refs, out1.refs);

    // 第 3 次同样稳定
    let mut sink3 = MemSink::new();
    let out3 =
        sync_note_directives(note_id(), &out2.new_body, &out2.refs, &syntax, &mut sink3).unwrap();
    assert_eq!(out3.new_body, out1.new_body);
    assert_eq!(sink3.total_calls(), 0);
}

#[test]
fn existing_anchor_forged_line_is_bound_once() {
    // 行尾带着 DB 里没有的锚点（他端已建 / 手写）：按锚点绑定一次，不重写行。
    let syntax = test_syntax();
    let md = "- [ ] 带锚任务 ^t_deadbeef";
    let mut sink = MemSink::new();
    let out = sync_note_directives(note_id(), md, &[], &syntax, &mut sink).unwrap();
    assert_eq!(out.created_tasks, 1);
    assert_eq!(out.new_body, md, "已有锚点的行不被改写");
    assert_eq!(out.refs[0].anchor.0, "^t_deadbeef");

    let mut sink2 = MemSink::new();
    let out2 = sync_note_directives(note_id(), &out.new_body, &out.refs, &syntax, &mut sink2).unwrap();
    assert_eq!(out2.created_total(), 0);
    assert_eq!(sink2.total_calls(), 0);
}

#[test]
fn anchor_collision_with_existing_is_regenerated() {
    // 锚点池冲突：通过反复 sync 大量新行，全部锚点唯一且不复用既有池。
    let syntax = test_syntax();
    let mut md = String::from("- [ ] 既有 ^t_00000000\n");
    for i in 0..20 {
        md.push_str(&format!("- [ ] 新任务{i}\n"));
    }
    let existing = vec![kejian_notes::directives::DirectiveRefRow {
        note_id: note_id(),
        anchor: AnchorId("^t_00000000".into()),
        entity_type: "task".into(),
        entity_id: Uuid::new_v4(),
        line_hash: "x".into(),
        active: true,
    }];
    let mut sink = MemSink::new();
    let out = sync_note_directives(note_id(), &md, &existing, &syntax, &mut sink).unwrap();
    let mut seen = std::collections::HashSet::new();
    for r in &out.refs {
        assert!(seen.insert(r.anchor.0.clone()), "锚点重复：{}", r.anchor.0);
    }
    let new_anchors: Vec<&str> = out
        .refs
        .iter()
        .map(|r| r.anchor.0.as_str())
        .filter(|a| *a != "^t_00000000")
        .collect();
    assert_eq!(new_anchors.len(), 20, "20 个新行各自生成锚点");
    assert!(new_anchors.iter().all(|a| *a != "^t_00000000"), "不得与 DB 既有锚点相撞");
    assert_eq!(out.created_tasks, 20);
}

// ---------------------------------------------------------------- 双向回写

#[test]
fn task_done_bidirectional_roundtrip() {
    let syntax = test_syntax();
    let md = "- [ ] 写周报";
    let mut sink = MemSink::new();
    let out = sync_note_directives(note_id(), md, &[], &syntax, &mut sink).unwrap();
    let anchor = out.refs[0].anchor.clone();
    let entity_id = out.refs[0].entity_id;
    assert!(out.new_body.contains(&anchor.0));

    // 笔记侧翻转 `- [ ]` → `- [x]`：sync 走 update（不重复建）
    let edited = out.new_body.replace("- [ ]", "- [x]");
    let mut sink2 = MemSink::new();
    let out2 =
        sync_note_directives(note_id(), &edited, &out.refs, &syntax, &mut sink2).unwrap();
    assert_eq!(out2.created_total(), 0);
    assert_eq!(out2.updated, 1);
    assert_eq!(sink2.tasks_updated.len(), 1);
    assert!(task_done(&sink2.tasks_updated[0].2), "实体收到 done=true");
    assert_eq!(sink2.tasks_updated[0].0, anchor.0);

    // 任务板侧翻转 done=true → done=false：update_note_line_from_entity 回写行
    let update = EntityLineUpdate {
        anchor: anchor.clone(),
        entity_type: "task".into(),
        entity_id,
        change: EntityLineChange::TaskDone { done: false },
    };
    let back = update_note_line_from_entity(&edited, &update);
    assert!(back.starts_with("- [ ] "), "行首标记翻转：{back}");
    assert!(back.contains(&anchor.0), "锚点保持不动");

    // 完成态未变时再回写是幂等的
    let again = update_note_line_from_entity(&back, &update);
    assert_eq!(again, back);

    // 回写后的行再 sync：与 DB 的 line_hash 比对（done 变回 false → 触发 update）
    let out3 = sync_note_directives(note_id(), &back, &out2.refs, &syntax, &mut sink2).unwrap();
    assert_eq!(out3.updated, 1);
    assert_eq!(out3.created_total(), 0);
    assert!(out3.refs[0].active);
}

#[test]
fn update_line_from_entity_keeps_anchor_and_other_lines() {
    let md = "# 计划\n- [ ] 任务一 ^t_aaaabbbb\n- [ ] 任务二 ^t_ccccdddd\n";
    let update = EntityLineUpdate {
        anchor: AnchorId("^t_ccccdddd".into()),
        entity_type: "task".into(),
        entity_id: Uuid::new_v4(),
        change: EntityLineChange::TaskDone { done: true },
    };
    let out = update_note_line_from_entity(md, &update);
    assert!(out.contains("- [ ] 任务一 ^t_aaaabbbb"), "其他行不动");
    assert!(out.contains("- [x] 任务二 ^t_ccccdddd"), "目标行翻转且锚点不动");
    assert!(out.starts_with("# 计划\n"));

    // 未知锚点：原样返回（行已删的幂等场景）
    let missing = EntityLineUpdate {
        anchor: AnchorId("^t_ffffffff".into()),
        entity_type: "task".into(),
        entity_id: Uuid::new_v4(),
        change: EntityLineChange::TaskDone { done: true },
    };
    assert_eq!(update_note_line_from_entity(md, &missing), md);
}

#[test]
fn time_entry_duration_writeback_replaces_payload_keeps_anchor() {
    let md = "- @time @45m 深度工作 ^e_1234abcd\n- [ ] 别的行 ^t_aaaa0001";
    let update = EntityLineUpdate {
        anchor: AnchorId("^e_1234abcd".into()),
        entity_type: "time_entry".into(),
        entity_id: Uuid::new_v4(),
        change: EntityLineChange::TimeEntryDuration {
            range: TimeRange {
                start: "2026-12-26T14:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
                end: "2026-12-26T15:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
            },
            seconds: 5400,
        },
    };
    let out = update_note_line_from_entity(md, &update);
    assert_eq!(
        out,
        "- @time 14:00-15:30 深度工作 ^e_1234abcd\n- [ ] 别的行 ^t_aaaa0001"
    );
    // 停表后的行再 parse：time 区间为实际值、锚点仍在
    let d = parse_note_directives(&out, &test_syntax());
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].anchor.as_ref().unwrap().0, "^e_1234abcd");
    assert_eq!(d[0].text.time.unwrap().end, "2026-12-26T15:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
}

// ---------------------------------------------------------------- @time 三形态

#[test]
fn time_entry_three_forms_and_project_inheritance() {
    let md = "\
- @time 09:00-10:30 +kejian #会议 晨会
- @time 2026-12-27 22:00-23:30 +kejian 夜班
- @time @1h30m +kejian #深度 写方案";
    let d = parse_note_directives(md, &test_syntax());
    assert_eq!(d.len(), 3);

    // 形态 1：HH:MM-HH:MM（当天 = today 基准 2026-12-26）
    let r0 = d[0].text.time.unwrap();
    assert_eq!(r0.start, "2026-12-26T09:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(r0.end, "2026-12-26T10:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(d[0].text.title, "晨会");
    assert_eq!(d[0].text.project.as_deref(), Some("kejian"));
    assert_eq!(d[0].text.tags, vec!["会议"]);

    // 形态 2：YYYY-MM-DD HH:MM-HH:MM
    let r1 = d[1].text.time.unwrap();
    assert_eq!(r1.start, "2026-12-27T22:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(r1.end, "2026-12-27T23:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(d[1].text.date, Some(NaiveDate::from_ymd_opt(2026, 12, 27).unwrap()));
    assert_eq!(d[1].text.project.as_deref(), Some("kejian"));

    // 形态 3：@1h30m → 相对区间 now..now+90m（与 kejian-core short_syntax 对齐）
    let r2 = d[2].text.time.unwrap();
    assert_eq!(r2.start, "2026-12-26T08:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(r2.end, "2026-12-26T09:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(d[2].text.title, "写方案");

    // 项目继承：行内无 +项目 时 text.project = None，sink 实现方继承笔记的
    // project_id/task_id（SPEC §5.2.1：未显式 +项目 时继承笔记关联）。
    let inherited = parse_note_directives("- [ ] 无项目任务 #工作 30m", &test_syntax());
    assert_eq!(inherited[0].text.project, None, "行内无 +项目 → 交给 sink 继承笔记 project_id");
    assert_eq!(inherited[0].text.tags, vec!["工作"]);
    assert_eq!(inherited[0].text.estimate_minutes, Some(30));

    // sink 侧观察到的 directive 携带同样的项目/标签信息
    let mut sink = MemSink::new();
    let out = sync_note_directives(note_id(), md, &[], &test_syntax(), &mut sink).unwrap();
    assert_eq!(out.created_time_entries, 3);
    assert_eq!(sink.entries_created[0].1.text.project.as_deref(), Some("kejian"));
    let entry3 = sink.entries_created[2].1.text.time.unwrap();
    assert_eq!(entry3.end, "2026-12-26T09:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
}

#[test]
fn bridge_with_kejian_core_short_syntax() {
    use chrono::{FixedOffset, TimeZone, Utc};
    use kejian_core::short_syntax::ParseContext;
    use kejian_notes::directives::CoreSyntaxAdapter;

    let ctx = ParseContext::new(
        NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
        Utc.with_ymd_and_hms(2026, 12, 26, 8, 0, 0).unwrap(),
        FixedOffset::east_opt(8 * 3600).unwrap(),
    );
    let adapter = CoreSyntaxAdapter::new(&ctx);
    let syntax = adapter.syntax();
    let md = "\
- [ ] 写周报 +kejian #工作 1h30m @明天 !2026-12-30
- @time 09:00-10:30 #会议 晨会
- @time @45m 深度工作";
    let d = parse_note_directives(md, &syntax);
    assert_eq!(d.len(), 3);

    // 任务行：Short Syntax（kejian-core）全字段
    let t = &d[0].text;
    assert_eq!(t.project.as_deref(), Some("kejian"));
    assert_eq!(t.tags, vec!["工作"]);
    assert_eq!(t.estimate_minutes, Some(90));
    assert_eq!(t.date, Some(NaiveDate::from_ymd_opt(2026, 12, 27).unwrap()));
    assert_eq!(t.deadline, Some(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap()));
    assert_eq!(t.title, "写周报");

    // 工时行：东八区 09:00-10:30 墙钟 → 01:00-02:30 UTC
    let r = d[1].text.time.unwrap();
    assert_eq!(r.start, "2026-12-26T01:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(r.end, "2026-12-26T02:30:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(d[1].text.tags, vec!["会议"]);
    assert_eq!(d[1].text.title, "晨会");

    // @45m：相对区间 now..now+45m
    let r3 = d[2].text.time.unwrap();
    assert_eq!(r3.start, "2026-12-26T08:00:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(r3.end, "2026-12-26T08:45:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    assert_eq!(d[2].text.title, "深度工作");
}

#[test]
fn time_entry_line_requires_time_keyword() {
    // 普通 @time 文本不是工时行；`- 09:00-10:00` 也不是。
    let md = "- 不是工时 @time 后面没有载荷\n- 09:00-10:00 普通列表\n* @time 08:00-09:00 星号工时";
    let d = parse_note_directives(md, &test_syntax());
    assert_eq!(d.len(), 1);
    assert!(matches!(d[0].kind, DirectiveKind::TimeEntry));
    assert_eq!(d[0].text.title, "星号工时");
}

// ---------------------------------------------------------------- 删行仅解绑

#[test]
fn deleting_lines_only_unbinds_never_deletes_entities() {
    let syntax = test_syntax();
    let md = "- [ ] 保留任务\n- @time 09:00-10:00 记录工时\n- [ ] 将被删";
    let mut sink = MemSink::new();
    let out1 = sync_note_directives(note_id(), md, &[], &syntax, &mut sink).unwrap();
    assert_eq!(out1.refs.len(), 3);
    let time_ref = out1.refs.iter().find(|r| r.entity_type == "time_entry").unwrap().clone();
    let keep_task = out1.refs.iter().find(|r| r.anchor.0.starts_with("^t_")).unwrap().clone();

    // 用户删掉工时行与“将被删”行，只留第一行
    let new_md = format!("- [ ] 保留任务 {}", keep_task.anchor.0);
    let mut sink2 = MemSink::new();
    let out2 = sync_note_directives(note_id(), &new_md, &out1.refs, &syntax, &mut sink2).unwrap();
    assert_eq!(out2.created_total(), 0);
    assert_eq!(out2.unbound, 2, "删掉的工时行+任务行都只解绑");
    assert_eq!(sink2.removed.len(), 2);
    assert!(
        sink2.removed.iter().any(|(a, id)| a == &time_ref.anchor.0 && *id == time_ref.entity_id),
        "time_entry 只收到 line_removed（解绑），EntitySink 根本没有删除实体的通道"
    );
    // 保留的 ref 仍在 outcome.refs 中；被解绑的不在（service 据此软删 ref 行）
    assert_eq!(out2.refs.len(), 1);
    assert_eq!(out2.refs[0].anchor, keep_task.anchor);

    // 合并/重放：三个绑定都还在 DB（active）时重放完整正文 → 零新建零解绑
    let mut sink3 = MemSink::new();
    let out3 = sync_note_directives(note_id(), &out1.new_body, &out1.refs, &syntax, &mut sink3).unwrap();
    assert_eq!(out3.created_total(), 0, "已有绑定重放不重复建");
    assert_eq!(out3.unbound, 0);
}

#[test]
fn soft_deleted_ref_is_revived_on_return() {
    let syntax = test_syntax();
    let md = "- [ ] 任务";
    let mut sink = MemSink::new();
    let out1 = sync_note_directives(note_id(), md, &[], &syntax, &mut sink).unwrap();
    // 模拟 service：删行后 ref 软删（active=false），实体仍在
    let mut soft_deleted = out1.refs.clone();
    soft_deleted[0].active = false;

    let mut sink2 = MemSink::new();
    let out2 = sync_note_directives(note_id(), &out1.new_body, &soft_deleted, &syntax, &mut sink2).unwrap();
    assert_eq!(out2.created_total(), 0, "软删锚点行回来不重建");
    assert_eq!(out2.updated, 1, "复活触发一次实体更新（行状态对齐）");
    assert!(out2.refs[0].active);
    assert_eq!(out2.refs[0].entity_id, out1.refs[0].entity_id);
    assert_eq!(sink2.tasks_updated[0].1, out1.refs[0].entity_id);
    assert_eq!(out2.unbound, 0);
}

// ---------------------------------------------------------------- 多端同步锚点不撞

#[test]
fn two_clients_same_line_get_distinct_anchors_and_merge_by_anchor() {
    let syntax = test_syntax();
    let md = "- [ ] 同标题任务\n- @time 09:00-10:00 同名工时";

    // 客户端 A / B 各自离线同步同一初始正文（各生成各自的锚点）
    let mut sink_a = MemSink::new();
    let mut sink_b = MemSink::new();
    let out_a = sync_note_directives(note_id(), md, &[], &syntax, &mut sink_a).unwrap();
    let out_b = sync_note_directives(note_id(), md, &[], &syntax, &mut sink_b).unwrap();
    let anchors_a: Vec<&str> = out_a.refs.iter().map(|r| r.anchor.0.as_str()).collect();
    let anchors_b: Vec<&str> = out_b.refs.iter().map(|r| r.anchor.0.as_str()).collect();
    for (a, b) in anchors_a.iter().zip(anchors_b.iter()) {
        assert_ne!(a, b, "两端独立生成的锚点不相同（随机 8 hex）");
    }

    // 合并侧：DB 先后收下 A、B 的 refs（按 anchor 幂等去重），再从 B 的正文收敛
    let mut merged_refs = out_a.refs.clone();
    merged_refs.extend(out_b.refs.clone());
    let mut sink_m = MemSink::new();
    let out_m = sync_note_directives(note_id(), &out_b.new_body, &merged_refs, &syntax, &mut sink_m)
        .unwrap();
    assert_eq!(out_m.created_total(), 0, "B 的锚点在 DB 已有 → 不重复建实体");
    assert_eq!(out_m.updated, 0);
    assert_eq!(out_m.unbound, 2, "A 的锚点行不在 B 的正文里 → 解绑 A 的绑定");
    assert_eq!(out_m.refs.len(), 2);
    assert!(out_m.refs.iter().all(|r| r.entity_id == out_b.refs.iter().find(|x| x.anchor == r.anchor).unwrap().entity_id));

    // 合并后的 DB 状态重放（同一 anchor 重复合并）仍幂等。
    // 注意：重放的 refs 必须取**合并后的 out_m.refs**（A 已解绑、DB 只余
    // B 的两条）——传合并前的 merged_refs 会让 A 的失联锚点再次触发解绑
    // 回调（首次合并已解绑过），不是幂等性失败而是测试输入错。
    let mut sink_r = MemSink::new();
    let out_r =
        sync_note_directives(note_id(), &out_m.new_body, &out_m.refs, &syntax, &mut sink_r).unwrap();
    assert_eq!(out_r.created_total(), 0);
    assert_eq!(out_r.updated, 0);
    assert_eq!(sink_r.total_calls(), 0);
}

#[test]
fn chinese_fullwidth_brackets_and_at_time_directives() {
    let md = "\
- 【】 中文待办
- 【 】 全角空格待办
- 【x】 已完成中文待办
- ＠time 09:00-10:00 晨会";
    let d = parse_note_directives(md, &test_syntax());
    assert_eq!(d.len(), 4);
    assert!(matches!(d[0].kind, DirectiveKind::Task { done: false }));
    assert_eq!(d[0].text.title, "中文待办");
    assert!(matches!(d[1].kind, DirectiveKind::Task { done: false }));
    assert_eq!(d[1].text.title, "全角空格待办");
    assert!(matches!(d[2].kind, DirectiveKind::Task { done: true }));
    assert_eq!(d[2].text.title, "已完成中文待办");
    assert!(matches!(d[3].kind, DirectiveKind::TimeEntry));
    assert_eq!(d[3].text.title, "晨会");
    assert!(d[3].text.time.is_some());
}
