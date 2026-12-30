//! 集成测试共用：Short Syntax 桩（Subagent 1 的正式实现接入前）、日期基准、
//! 内存版 `EntitySink`。
#![allow(dead_code)]

use chrono::{FixedOffset, NaiveDate};
use kejian_core::contracts::{DirectiveKind, Id, NoteDirective, NoteDirectiveText};
use kejian_core::error::KejianResult;
use kejian_notes::directives::{EntitySink, Syntax};
use std::sync::atomic::{AtomicU32, Ordering};
use uuid::Uuid;

/// Short Syntax 轻量桩：`+项目 #tag 30m @YYYY-MM-DD !YYYY-MM-DD`。
/// 生产实现见 `kejian-core::short_syntax`（Subagent 1）；此处仅为 D13 测试替身。
fn stub_short_syntax(s: &str) -> NoteDirectiveText {
    let mut t = NoteDirectiveText::default();
    let mut title: Vec<&str> = Vec::new();
    let minutes = |tok: &str| -> Option<i32> {
        let body = tok.strip_suffix('m')?;
        if let Some((h, m)) = body.split_once('h') {
            let (h, m): (i32, i32) = (h.parse().ok()?, m.parse().ok()?);
            Some(h * 60 + m)
        } else {
            body.parse().ok()
        }
    };
    for tok in s.split_whitespace() {
        if let Some(p) = tok.strip_prefix('+') {
            if !p.is_empty() {
                t.project = Some(p.to_string());
                continue;
            }
        }
        if let Some(tag) = tok.strip_prefix('#') {
            if !tag.is_empty() && tag != "nolink" {
                t.tags.push(tag.to_string());
                continue;
            }
        }
        if tok.starts_with('@') && !tok.starts_with("@time") {
            if let Ok(d) = NaiveDate::parse_from_str(&tok[1..], "%Y-%m-%d") {
                t.date = Some(d);
                continue;
            }
        }
        if let Some(d) = tok.strip_prefix('!') {
            if let Ok(date) = NaiveDate::parse_from_str(d, "%Y-%m-%d") {
                t.deadline = Some(date);
                continue;
            }
        }
        if let Some(m) = minutes(tok) {
            t.estimate_minutes = Some(m);
            continue;
        }
        title.push(tok);
    }
    t.title = title.join(" ");
    t
}

static STUB_PARSE: fn(&str) -> NoteDirectiveText = stub_short_syntax;

/// 固定日期/时刻基准（UTC）的测试语法上下文：today=2026-12-26、now=08:00Z。
pub fn test_syntax() -> Syntax<'static> {
    Syntax {
        parse_short_syntax: &STUB_PARSE,
        today: NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
        tz: FixedOffset::east_opt(0).unwrap(),
        now: "2026-12-26T08:00:00Z".parse().unwrap(),
    }
}

static NEXT_ENTITY: AtomicU32 = AtomicU32::new(1);

fn next_entity_id() -> Id {
    let n = u64::from(NEXT_ENTITY.fetch_add(1, Ordering::Relaxed));
    Uuid::from_u64_pair(0x0000_5a9e_1000_0000, n)
}

/// 内存 `EntitySink`：记录全部回调、生成确定性 entity_id。
/// 没有“删除实体”方法这一事实本身就是 D13 删行语义（仅解绑）的证明。
#[derive(Default)]
pub struct MemSink {
    pub tasks_created: Vec<(String, NoteDirective)>,
    pub tasks_updated: Vec<(String, Id, NoteDirective)>,
    pub entries_created: Vec<(String, NoteDirective)>,
    pub entries_updated: Vec<(String, Id, NoteDirective)>,
    pub removed: Vec<(String, Id)>,
    pub bodies: Vec<String>,
    /// `create_task` 依次返回的 entity_id（与 `tasks_created` 同序）。
    pub task_ids: Vec<Id>,
    /// `create_time_entry` 依次返回的 entity_id（与 `entries_created` 同序）。
    pub entry_ids: Vec<Id>,
}

impl MemSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn total_calls(&self) -> usize {
        self.tasks_created.len()
            + self.tasks_updated.len()
            + self.entries_created.len()
            + self.entries_updated.len()
            + self.removed.len()
            + self.bodies.len()
    }
}

impl EntitySink for MemSink {
    fn create_task(&mut self, anchor: &kejian_core::contracts::AnchorId, directive: &NoteDirective) -> KejianResult<Id> {
        self.tasks_created.push((anchor.0.clone(), directive.clone()));
        let id = next_entity_id();
        self.task_ids.push(id);
        Ok(id)
    }

    fn update_task(
        &mut self,
        anchor: &kejian_core::contracts::AnchorId,
        entity_id: Id,
        directive: &NoteDirective,
    ) -> KejianResult<()> {
        self.tasks_updated.push((anchor.0.clone(), entity_id, directive.clone()));
        Ok(())
    }

    fn create_time_entry(
        &mut self,
        anchor: &kejian_core::contracts::AnchorId,
        directive: &NoteDirective,
    ) -> KejianResult<Id> {
        self.entries_created.push((anchor.0.clone(), directive.clone()));
        let id = next_entity_id();
        self.entry_ids.push(id);
        Ok(id)
    }

    fn update_time_entry(
        &mut self,
        anchor: &kejian_core::contracts::AnchorId,
        entity_id: Id,
        directive: &NoteDirective,
    ) -> KejianResult<()> {
        self.entries_updated.push((anchor.0.clone(), entity_id, directive.clone()));
        Ok(())
    }

    fn line_removed(
        &mut self,
        anchor: &kejian_core::contracts::AnchorId,
        entity_id: Id,
    ) -> KejianResult<()> {
        self.removed.push((anchor.0.clone(), entity_id));
        Ok(())
    }

    fn write_note_body(&mut self, body: &str) -> KejianResult<()> {
        self.bodies.push(body.to_string());
        Ok(())
    }
}

/// 便捷：从 directive 里取任务 done 态（测试断言用）。
pub fn task_done(d: &NoteDirective) -> bool {
    matches!(d.kind, DirectiveKind::Task { done: true })
}
