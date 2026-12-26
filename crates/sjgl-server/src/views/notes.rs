//! `notes` 视图（D3 / D4 / D13）：
//! - 左：笔记列表 + 拼音/关键词搜索 + Markdown 源码编辑 + 安全实时预览双栏；
//! - D13：预览区**隐藏**行尾 `^t_<8hex>` / `^e_<8hex>` 锚点，渲染交互式 `▶` 开表 /
//!   `✓` 完成胶囊与 `@time` 工时胶囊；笔记级 `auto_extract_tasks` 开关；工具栏一键
//!   `"▶ 为当前笔记开表"`；
//! - 右：大纲 / `[[反向链接]]` / 关联任务与锚点 / 历史版本 diff 与恢复抽屉。

use std::collections::HashMap;

use chrono::{Offset, TimeZone, Utc};
use sjgl_core::DirectiveKind;
use sjgl_core::entities::{note_entity_refs, note_revisions, notes, tasks};
use sjgl_core::short_syntax::ParseContext;
use sjgl_notes::{CoreSyntaxAdapter, DiffKind, DocDiff, SearchHit, parse_markdown, parse_note_directives};
use uuid::Uuid;

use crate::html::{Html, TrustedHtml, badge, card, esc, fmt_duration_mins};
use crate::views::ShellCtx;

pub struct NotesData {
    pub list: Vec<notes::Model>,
    pub search_query: String,
    pub search_hits: Option<Vec<SearchHit>>,
    pub selected: Option<notes::Model>,
    pub backlinks: Vec<notes::Model>,
    pub refs: Vec<note_entity_refs::Model>,
    pub linked_tasks: HashMap<Uuid, tasks::Model>,
    pub revisions: Vec<note_revisions::Model>,
    pub revision_diff: Option<DocDiff>,
}

/// 剥离行尾 D13 锚点 `^t_<8hex>` / `^e_<8hex>`，供预览区安全隐藏锚点。
pub fn strip_d13_anchors_for_preview(md: &str) -> String {
    let mut out_lines = Vec::new();
    for line in md.split('\n') {
        let trimmed = line.trim_end();
        let b = trimmed.as_bytes();
        let n = b.len();
        if n >= 11
            && b[n - 11] == b'^'
            && (b[n - 10] == b't' || b[n - 10] == b'e')
            && b[n - 9] == b'_'
            && b[n - 8..]
                .iter()
                .all(|&x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
        {
            let before = &trimmed[..n - 11];
            if before.chars().next_back().is_none_or(char::is_whitespace) {
                out_lines.push(before.trim_end().to_string());
                continue;
            }
        }
        out_lines.push(line.to_string());
    }
    out_lines.join("\n")
}

/// 将笔记正文渲染为安全预览 HTML（已剥离 D13 锚点并通过白名单 sanitizer）。
pub fn render_safe_note_preview(md: &str, title: &str) -> TrustedHtml {
    let cleaned = strip_d13_anchors_for_preview(md);
    TrustedHtml::from_sanitized_markdown(&cleaned, title)
}

pub fn render(ctx: &ShellCtx, data: &NotesData) -> (Html, Html) {
    // 左侧笔记列表与拼音搜索
    let mut list_items = String::new();
    if let Some(hits) = &data.search_hits {
        if hits.is_empty() {
            list_items.push_str("<p class=\"muted\">无匹配笔记</p>");
        } else {
            for h in hits {
                let active = data
                    .selected
                    .as_ref()
                    .is_some_and(|s| s.id == h.id);
                let py_badge = if h.pinyin {
                    badge("拼音", "info").0
                } else {
                    String::new()
                };
                list_items.push_str(&format!(
                    "<div class=\"item-row{cls}\"><div class=\"item-main\"><div class=\"item-title\"><a href=\"/web/notes?selected={id}\">{title}</a> {py_badge}</div><div class=\"item-meta\"><span>{snippet}</span></div></div></div>",
                    cls = if active { " inbox" } else { "" },
                    id = esc(&h.id.to_string()),
                    title = esc(&h.title),
                    snippet = esc(&h.snippet),
                ));
            }
        }
    } else if data.list.is_empty() {
        list_items.push_str("<p class=\"muted\">暂无笔记，先新建一条吧</p>");
    } else {
        for n in &data.list {
            let active = data
                .selected
                .as_ref()
                .is_some_and(|s| s.id == n.id);
            let vis = if n.visibility == "org" {
                badge("组织", "info").0
            } else {
                badge("私密", "default").0
            };
            list_items.push_str(&format!(
                "<div class=\"item-row{cls}\"><div class=\"item-main\"><div class=\"item-title\"><a href=\"/web/notes?selected={id}\">{title}</a></div><div class=\"item-meta\">{vis}</div></div></div>",
                cls = if active { " inbox" } else { "" },
                id = esc(&n.id.to_string()),
                title = esc(&n.title),
            ));
        }
    }

    let sidebar = format!(
        r#"<div class="stack-sm">
  <form method="get" action="/web/notes" class="form-row">
    <input type="search" name="q" value="{q}" placeholder="搜索/拼音首字母…" style="flex:1">
    <button type="submit" class="btn btn-sm">搜</button>
  </form>
  <form method="post" action="/web/notes" class="stack-sm">
    <input type="text" name="title" placeholder="新笔记标题…" required>
    <div class="form-row">
      <select name="visibility" style="flex:1">
        <option value="private">私密笔记</option>
        <option value="org">组织共享</option>
      </select>
      <button type="submit" class="btn btn-primary btn-sm">新建</button>
    </div>
  </form>
  <div class="item-list">{list_items}</div>
</div>"#,
        q = esc(&data.search_query),
    );

    // 编辑器 + 预览双栏
    let editor_pane = if let Some(note) = &data.selected {
        let preview = render_safe_note_preview(&note.body, &note.title);
        let tz: chrono_tz::Tz = ctx.user.timezone.parse().unwrap_or(chrono_tz::UTC);
        let now_utc = Utc::now();
        let offset = tz.offset_from_utc_datetime(&now_utc.naive_utc()).fix();
        let today = now_utc.with_timezone(&tz).date_naive();
        let parse_ctx = ParseContext::new(today, now_utc, offset);
        let adapter = CoreSyntaxAdapter::new(&parse_ctx);
        let directives = parse_note_directives(&note.body, &adapter.syntax());

        // 锚点 → 关联实体映射
        let ref_by_anchor: HashMap<&str, &note_entity_refs::Model> = data
            .refs
            .iter()
            .map(|r| (r.anchor_id.as_str(), r))
            .collect();

        // D13 交互胶囊区（渲染 ▶ 开表 / ✓ 完成 / @time 时长胶囊）
        let mut d13_rows = String::new();
        for d in &directives {
            let anchor_key = d.anchor.as_ref().map(|a| a.0.as_str());
            let linked_ref = anchor_key.and_then(|ak| ref_by_anchor.get(ak).copied());
            match &d.kind {
                DirectiveKind::Task { done } => {
                    let task_id = linked_ref
                        .filter(|r| r.entity_type == "task")
                        .map(|r| r.entity_id);
                    let effective_done = task_id
                        .and_then(|tid| data.linked_tasks.get(&tid))
                        .map(|t| t.status_enum() == sjgl_core::TaskStatus::Done)
                        .unwrap_or(*done);
                    let title_cls = if effective_done {
                        "d13-done"
                    } else {
                        ""
                    };
                    let est_pill = d
                        .text
                        .estimate_minutes
                        .map(|m| badge(&fmt_duration_mins(i64::from(m)), "info").0)
                        .unwrap_or_default();
                    let actions = if let Some(tid) = task_id {
                        let next = if effective_done { "todo" } else { "done" };
                        format!(
                            "<form method=\"post\" action=\"/web/tasks/{tid}/status\" class=\"inline-form\"><input type=\"hidden\" name=\"status\" value=\"{next}\"><input type=\"hidden\" name=\"return_note\" value=\"{nid}\"><button type=\"submit\" class=\"btn btn-sm btn-ok\" title=\"切换完成态\">✓</button></form><form method=\"post\" action=\"/web/notes/{nid}/start-timer\" class=\"inline-form\"><input type=\"hidden\" name=\"task_id\" value=\"{tid}\"><input type=\"hidden\" name=\"description\" value=\"{desc}\"><button type=\"submit\" class=\"btn btn-sm\" title=\"开始计时\">▶</button></form>",
                            nid = esc(&note.id.to_string()),
                            tid = esc(&tid.to_string()),
                            desc = esc(&d.text.title),
                        )
                    } else {
                        format!(
                            "<form method=\"post\" action=\"/web/notes/{nid}/start-timer\" class=\"inline-form\"><input type=\"hidden\" name=\"description\" value=\"{desc}\"><button type=\"submit\" class=\"btn btn-sm\" title=\"开始计时\">▶</button></form>",
                            nid = esc(&note.id.to_string()),
                            desc = esc(&d.text.title),
                        )
                    };
                    d13_rows.push_str(&format!(
                        "<div class=\"d13-line\">{actions}<span class=\"{title_cls}\" style=\"flex:1\">{}</span>{est_pill}</div>",
                        esc(&d.text.title),
                    ));
                }
                DirectiveKind::TimeEntry => {
                    let dur_label = d
                        .text
                        .time
                        .map(|r| {
                            let mins = (r.end - r.start).num_minutes().max(0);
                            format!("@time {}", fmt_duration_mins(mins))
                        })
                        .unwrap_or_else(|| "@time".into());
                    d13_rows.push_str(&format!(
                        "<div class=\"d13-line\">{}<span style=\"flex:1\">{}</span></div>",
                        badge(&dur_label, "accent").0,
                        esc(&d.text.title),
                    ));
                }
            }
        }
        let d13_panel = if d13_rows.is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"d13-controls\"><div class=\"card-subtitle\">D13 已识别指令（锚点已在预览区隐藏）</div>{d13_rows}</div>"
            )
        };

        let checked = if note.auto_extract_tasks { "checked" } else { "" };
        format!(
            r#"<div class="stack-sm">
  <div class="form-row">
    <form method="post" action="/web/notes/{nid}/start-timer" class="inline-form">
      <input type="hidden" name="description" value="{title}">
      <button type="submit" class="btn btn-primary btn-sm">▶ 为当前笔记开表</button>
    </form>
    <form method="post" action="/web/notes/{nid}/auto-extract" class="inline-form">
      <input type="hidden" name="present" value="1">
      <label class="inline-form" style="font-size:12px">
        <input type="checkbox" name="auto_extract_tasks" value="true" {checked} onchange="this.form.submit()"> 自动提取任务与工时
      </label>
    </form>
    <form method="post" action="/web/notes/{nid}/sync-directives" class="inline-form">
      <button type="submit" class="btn btn-sm">同步指令</button>
    </form>
    <span class="spacer"></span>
    <a class="btn btn-sm" href="/api/v1/organizations/{org}/notes/{nid}/export.md">导出 .md</a>
    <form method="post" action="/web/notes/{nid}/delete" class="inline-form">
      <button type="submit" class="btn btn-danger btn-sm">删除</button>
    </form>
  </div>
  <div class="notes-split">
    <form method="post" action="/web/notes/{nid}/save" class="stack-sm">
      <input type="text" name="title" value="{title}" required>
      <textarea name="body" rows="18" placeholder="支持 Markdown、[[双向链接]]、- [ ] 任务 +项目 #tag 30m、- @time 09:00-10:00 描述">{body}</textarea>
      <div class="form-row">
        <input type="text" name="summary" placeholder="修订摘要（可选）" style="flex:1">
        <button type="submit" class="btn btn-primary btn-sm">保存笔记</button>
      </div>
    </form>
    <div class="note-preview">
      <div class="card-subtitle" style="margin-bottom:8px">实时安全预览（已过滤脚本与危险协议）</div>
      <div class="note-preview-body">{preview_html}</div>
      {d13_panel}
    </div>
  </div>
</div>"#,
            nid = esc(&note.id.to_string()),
            org = esc(&ctx.org_id().to_string()),
            title = esc(&note.title),
            body = esc(&note.body),
            preview_html = preview.as_str(),
        )
    } else {
        "<p class=\"muted\">请从左侧选择一条笔记，或新建一条开始记录。</p>".to_string()
    };

    let main_html = card(
        "双链笔记（D13 双向任务/工时联动）",
        Some("支持 Markdown 源码 + 安全预览 + 拼音检索 + 块锚点幂等同步"),
        None,
        &Html(format!(
            "<div class=\"notes-layout\"><div>{sidebar}</div><div>{editor_pane}</div></div>"
        )),
    );

    // —— 右栏：大纲 / 反向链接 / 关联任务 / 历史版本 diff ——
    let aside_html = if let Some(note) = &data.selected {
        let doc = parse_markdown(&note.body, &note.title, None);
        let items = sjgl_notes::outline(&doc);
        let mut outline_html = String::new();
        if items.is_empty() {
            outline_html.push_str("<p class=\"muted\">暂无标题大纲</p>");
        } else {
            for it in items {
                let indent = (it.level.saturating_sub(1) as usize) * 12;
                outline_html.push_str(&format!(
                    "<div style=\"padding-left:{indent}px;font-size:12px\">H{} · {}</div>",
                    it.level,
                    esc(&it.text)
                ));
            }
        }

        let mut bl_html = String::new();
        if data.backlinks.is_empty() {
            bl_html.push_str("<p class=\"muted\">暂无 [[反向链接]]</p>");
        } else {
            for b in &data.backlinks {
                bl_html.push_str(&format!(
                    "<div class=\"item-row\"><a href=\"/web/notes?selected={}\">{}</a></div>",
                    esc(&b.id.to_string()),
                    esc(&b.title),
                ));
            }
        }

        let mut refs_html = String::new();
        if data.refs.is_empty() {
            refs_html.push_str("<p class=\"muted\">暂无锚点关联实体</p>");
        } else {
            for r in &data.refs {
                let link = if r.entity_type == "task" {
                    format!("/web/tasks?selected={}", esc(&r.entity_id.to_string()))
                } else {
                    "/web/timeline".to_string()
                };
                let label = data
                    .linked_tasks
                    .get(&r.entity_id)
                    .map(|t| t.name.as_str())
                    .unwrap_or(r.entity_type.as_str());
                refs_html.push_str(&format!(
                    "<div class=\"item-row\"><a href=\"{link}\">{}</a><span class=\"badge\">{}</span></div>",
                    esc(label),
                    esc(&r.entity_type),
                ));
            }
        }

        let mut rev_html = String::new();
        if data.revisions.is_empty() {
            rev_html.push_str("<p class=\"muted\">暂无历史修订</p>");
        } else {
            for r in data.revisions.iter().rev().take(12) {
                rev_html.push_str(&format!(
                    "<div class=\"item-row\"><div class=\"item-main\"><div class=\"item-title\">{}</div><div class=\"item-meta\"><span>{}</span></div></div><form method=\"post\" action=\"/web/notes/{}/revisions/{}/restore\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-sm\">恢复</button></form></div>",
                    esc(r.summary.as_deref().unwrap_or("修订")),
                    esc(&r.created_at.map(|d| d.format("%m-%d %H:%M").to_string()).unwrap_or_default()),
                    esc(&note.id.to_string()),
                    esc(&r.id.to_string()),
                ));
            }
        }
        let diff_html = data
            .revision_diff
            .as_ref()
            .map(|d| {
                let mut s = format!(
                    "<div class=\"card-subtitle\" style=\"margin-top:8px\">最新 diff：+{} / -{}</div><div class=\"stack-sm mono\" style=\"margin-top:4px;max-height:180px;overflow-y:auto\">",
                    d.added, d.removed
                );
                for l in d.lines.iter().take(60) {
                    let (cls, pfx) = match l.kind {
                        DiffKind::Added => ("diff-added", "+"),
                        DiffKind::Removed => ("diff-removed", "-"),
                        DiffKind::Same => ("", " "),
                    };
                    s.push_str(&format!("<div class=\"{cls}\">{pfx} {}</div>", esc(&l.text)));
                }
                s.push_str("</div>");
                s
            })
            .unwrap_or_default();

        Html(format!(
            "<div class=\"stack-md\">{}{}{}{}</div>",
            card("大纲", None, None, &Html(format!("<div class=\"stack-sm\">{outline_html}</div>"))).0,
            card("反向链接", None, None, &Html(format!("<div class=\"item-list\">{bl_html}</div>"))).0,
            card("关联任务 / 工时", None, None, &Html(format!("<div class=\"item-list\">{refs_html}</div>"))).0,
            card(
                "历史版本与 Diff",
                None,
                None,
                &Html(format!("<div class=\"item-list\">{rev_html}</div>{diff_html}")),
            )
            .0,
        ))
    } else {
        card(
            "笔记上下文",
            Some("大纲 / 反向链接 / 关联任务 / 历史版本"),
            None,
            &Html("<p class=\"muted\">选择笔记后显示</p>".to_string()),
        )
    };

    (main_html, aside_html)
}
