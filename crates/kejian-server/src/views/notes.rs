//! `notes` 视图（D3 / D4 / D13）：
//! - 左：笔记列表 + 拼音/关键词搜索 + Markdown 源码编辑 + 安全实时预览双栏；
//! - D13：预览区**隐藏**行尾 `^t_<8hex>` / `^e_<8hex>` 锚点，渲染交互式 `▶` 开表 /
//!   `✓` 完成胶囊与 `@time` 工时胶囊；笔记级 `auto_extract_tasks` 开关；工具栏一键
//!   `"▶ 为当前笔记开表"`；
//! - 右：大纲 / `[[反向链接]]` / 关联任务与锚点 / 历史版本 diff 与恢复抽屉。

use std::collections::HashMap;

use chrono::{Offset, TimeZone, Utc};
use kejian_core::DirectiveKind;
use kejian_core::entities::{note_entity_refs, note_revisions, notes, tasks};
use kejian_core::short_syntax::ParseContext;
use kejian_notes::{CoreSyntaxAdapter, DiffKind, DocDiff, SearchHit, parse_note_directives};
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
    pub precomputed_preview: Option<TrustedHtml>,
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

/// 序列化 JSON 以安全内嵌进 `<script type="application/json">`，防止标签闭合逃逸。
fn json_for_script_tag(value: &serde_json::Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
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
        // 按 parent_note_id 构造无环文件夹树顺序（孤儿自动提升至根，文件夹优先）
        let by_id: HashMap<Uuid, &notes::Model> = data.list.iter().map(|n| (n.id, n)).collect();
        let mut children: HashMap<Option<Uuid>, Vec<&notes::Model>> = HashMap::new();
        for n in &data.list {
            let key = n.parent_note_id.filter(|pid| by_id.contains_key(pid));
            children.entry(key).or_default().push(n);
        }
        for kids in children.values_mut() {
            kids.sort_by(|a, b| {
                let fa = a.format == "folder";
                let fb = b.format == "folder";
                match (fa, fb) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    (true, true) => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                    (false, false) => b.pinned.cmp(&a.pinned),
                }
            });
        }
        fn push_tree(
            parent: Option<Uuid>,
            depth: usize,
            children: &HashMap<Option<Uuid>, Vec<&notes::Model>>,
            visited: &mut std::collections::HashSet<Uuid>,
            selected_id: Option<Uuid>,
            out: &mut String,
        ) {
            let Some(kids) = children.get(&parent) else {
                return;
            };
            for n in kids {
                if !visited.insert(n.id) {
                    continue;
                }
                let is_folder = n.format == "folder";
                let active = selected_id == Some(n.id);
                let pad_px = (depth.min(8)) * 14;
                if is_folder {
                    out.push_str(&format!(
                        "<div class=\"item-row note-tree-folder\" style=\"padding-left:{pad_px}px\"><div class=\"item-main\"><div class=\"item-title\">📁 {title}</div><div class=\"item-meta\">{b}</div></div></div>",
                        title = esc(&n.title),
                        b = badge("文件夹", "default").0,
                    ));
                } else {
                    let vis = if n.visibility == "org" {
                        badge("组织", "info").0
                    } else {
                        badge("私密", "default").0
                    };
                    out.push_str(&format!(
                        "<div class=\"item-row{cls}\" style=\"padding-left:{pad_px}px\"><div class=\"item-main\"><div class=\"item-title\"><a href=\"/web/notes?selected={id}\">{title}</a></div><div class=\"item-meta\">{vis}</div></div></div>",
                        cls = if active { " inbox" } else { "" },
                        id = esc(&n.id.to_string()),
                        title = esc(&n.title),
                    ));
                }
                push_tree(Some(n.id), depth + 1, children, visited, selected_id, out);
            }
        }
        let mut visited = std::collections::HashSet::new();
        let selected_id = data.selected.as_ref().map(|s| s.id);
        push_tree(None, 0, &children, &mut visited, selected_id, &mut list_items);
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
        let note_fmt = note.format_enum();
        let is_docxml = note_fmt == kejian_core::NoteFormat::Docxml
            || kejian_notes::engine::looks_like_docxml(&note.body);
        let md_view = kejian_notes::engine::doc_to_markdown(&note.body, &note.title, note_fmt);
        let preview = if let Some(pre) = &data.precomputed_preview {
            pre.clone()
        } else if is_docxml {
            let sess = kejian_notes::RichEditorSession::from_note_body(&note.body, &note.title, note_fmt);
            TrustedHtml::from_escaped_builder(kejian_notes::sanitize::document_to_safe_html(sess.doc()))
        } else {
            render_safe_note_preview(&md_view, &note.title)
        };
        let tz: chrono_tz::Tz = ctx.user.timezone.parse().unwrap_or(chrono_tz::UTC);
        let now_utc = Utc::now();
        let offset = tz.offset_from_utc_datetime(&now_utc.naive_utc()).fix();
        let today = now_utc.with_timezone(&tz).date_naive();
        let parse_ctx = ParseContext::new(today, now_utc, offset);
        let adapter = CoreSyntaxAdapter::new(&parse_ctx);
        let directives = parse_note_directives(&md_view, &adapter.syntax());

        // 锚点 → 关联实体映射
        let ref_by_anchor: HashMap<&str, &note_entity_refs::Model> = data
            .refs
            .iter()
            .map(|r| (r.anchor_id.as_str(), r))
            .collect();

        let mut d13_refs_map: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
        for r in &data.refs {
            let done = if r.entity_type == "task" {
                data.linked_tasks
                    .get(&r.entity_id)
                    .is_some_and(|t| t.status_enum() == kejian_core::TaskStatus::Done)
            } else {
                false
            };
            d13_refs_map.insert(
                r.anchor_id.clone(),
                serde_json::json!({
                    "entity_type": r.entity_type,
                    "entity_id": r.entity_id.to_string(),
                    "done": done,
                }),
            );
        }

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
                        .map(|t| t.status_enum() == kejian_core::TaskStatus::Done)
                        .unwrap_or(*done);
                    if let Some(ak) = anchor_key
                        && let Some(entry) = d13_refs_map.get_mut(ak)
                        && let Some(obj) = entry.as_object_mut()
                    {
                        obj.insert("done".to_string(), serde_json::Value::Bool(effective_done));
                    }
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
                "<div class=\"d13-controls\"><div class=\"card-subtitle\">已识别任务与工时指令（锚点已在预览区隐藏）</div>{d13_rows}</div>"
            )
        };

        let d13_refs_json = json_for_script_tag(&serde_json::Value::Object(d13_refs_map));
        let note_titles_json = json_for_script_tag(&serde_json::Value::Array(
            data.list
                .iter()
                .filter(|n| n.format != "folder")
                .map(|n| serde_json::Value::String(n.title.clone()))
                .collect(),
        ));
        let checked = if note.auto_extract_tasks { "checked" } else { "" };
        let fmt_badge = if is_docxml {
            badge("DocxXML", "accent").0
        } else {
            badge("Markdown", "default").0
        };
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
    {fmt_badge}
    <span class="spacer"></span>
    <form method="post" action="/web/notes/{nid}/delete" class="inline-form">
      <button type="submit" class="btn btn-danger btn-sm">删除</button>
    </form>
  </div>
  <div id="kejian-wysiwyg-root" class="wysiwyg-shell" data-mode="wysiwyg" data-org-id="{org}" data-note-id="{nid}" data-image-upload-url="/api/v1/organizations/{org}/notes/images" data-render-rich-url="/web/notes/render-rich" data-timer-url="/web/notes/{nid}/start-timer" data-task-status-url-template="/web/tasks/__ID__/status">
    <div class="wysiwyg-mode-bar">
      <button type="button" class="btn btn-sm is-active" data-editor-mode="wysiwyg" aria-pressed="true">所见即所得</button>
      <button type="button" class="btn btn-sm" data-editor-mode="source" aria-pressed="false">Markdown 源码双栏</button>
      <input type="file" id="kejian-img-file-input" accept="image/png,image/jpeg,image/gif,image/webp" hidden>
    </div>
    <div class="wysiwyg-stage">
      <div id="kejian-wysiwyg-toolbar" class="wysiwyg-toolbar" role="toolbar" aria-label="编辑器工具栏">
        <select data-cmd="block-type" aria-label="段落样式">
          <option value="p">正文</option>
          <option value="h1">标题 1</option>
          <option value="h2">标题 2</option>
          <option value="h3">标题 3</option>
          <option value="h4">标题 4</option>
          <option value="todo">待办</option>
          <option value="bullet">无序列表</option>
          <option value="ordered">有序列表</option>
          <option value="quote">引用</option>
          <option value="callout">提示框</option>
          <option value="code">代码块</option>
        </select>
        <span class="wysiwyg-tb-sep" aria-hidden="true"></span>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="bold" title="加粗 (Ctrl+B)" aria-label="加粗"><strong>B</strong></button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="italic" title="斜体 (Ctrl+I)" aria-label="斜体"><em>I</em></button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="underline" title="下划线 (Ctrl+U)" aria-label="下划线"><u>U</u></button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="strike" title="删除线" aria-label="删除线"><s>S</s></button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="code" title="行内代码" aria-label="行内代码">&lt;/&gt;</button>
        <span class="wysiwyg-tb-sep" aria-hidden="true"></span>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="undo" title="撤销 (Ctrl+Z)" aria-label="撤销">撤销</button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="redo" title="重做 (Ctrl+Y)" aria-label="重做">重做</button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="outdent" title="减少缩进" aria-label="减少缩进">反缩进</button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="indent" title="增加缩进" aria-label="增加缩进">缩进</button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="format-painter" title="格式刷" aria-label="格式刷">格式刷</button>
        <span class="wysiwyg-tb-sep" aria-hidden="true"></span>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="insert-table" title="插入表格" aria-label="插入表格">表格</button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="insert-time" title="插入工时" aria-label="插入工时">工时</button>
        <button type="button" class="btn btn-sm wysiwyg-tb-btn" data-cmd="insert-image" title="插入图片" aria-label="插入图片">图片</button>
        <span class="spacer"></span>
        <button type="button" class="btn btn-primary btn-sm wysiwyg-tb-btn" data-cmd="save" title="保存笔记 (Ctrl+S)" aria-label="保存笔记">保存</button>
      </div>
      <div id="kejian-wysiwyg-canvas" class="wysiwyg-canvas" aria-label="所见即所得笔记编辑器"></div>
      <div id="kejian-wysiwyg-bubble" class="wysiwyg-bubble hidden"></div>
      <div id="kejian-wysiwyg-slash" class="wysiwyg-slash hidden"></div>
      <div id="kejian-wysiwyg-wikilink" class="wysiwyg-slash hidden"></div>
      <div id="kejian-wysiwyg-block-menu" class="wysiwyg-block-menu hidden"></div>
      <div id="kejian-wysiwyg-status" class="wysiwyg-status-bar">字数 0 · 块 0 · 快捷：/ 命令 · [[ 双链 · Ctrl+1/2/3/0</div>
    </div>
    <script type="application/json" id="kejian-d13-refs">{d13_refs_json}</script>
    <script type="application/json" id="kejian-note-titles">{note_titles_json}</script>
    <div class="notes-split wysiwyg-source-pane">
      <form id="kejian-note-save-form" method="post" action="/web/notes/{nid}/save" class="stack-sm">
        <input type="text" name="title" value="{title}" required>
        <textarea id="kejian-note-body" name="body" rows="18" placeholder="支持 Markdown、[[双向链接]]、- [ ] 任务 +项目 #tag 30m、- @time 09:00-10:00 描述">{body}</textarea>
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
  </div>
</div>"#,
            nid = esc(&note.id.to_string()),
            org = esc(&ctx.org_id().to_string()),
            title = esc(&note.title),
            body = esc(&md_view),
            preview_html = preview.as_str(),
        )
    } else {
        "<p class=\"muted\">请从左侧选择一条笔记，或新建一条开始记录。</p>".to_string()
    };

    let main_html = card(
        "双链笔记（任务与工时双向联动）",
        Some("支持源码与安全预览双栏、拼音检索及块锚点幂等同步"),
        None,
        &Html(format!(
            "<div class=\"notes-layout\"><div>{sidebar}</div><div>{editor_pane}</div></div>"
        )),
    );

    // —— 右栏：大纲 / 反向链接 / 关联任务 / 历史版本 diff ——
    let aside_html = if let Some(note) = &data.selected {
        let doc = kejian_notes::engine::parse_note_document(&note.body, &note.title, note.format_enum());
        let items = kejian_notes::outline(&doc);
        let mut outline_html = String::new();
        if items.is_empty() {
            outline_html.push_str("<p class=\"muted\">暂无标题大纲</p>");
        } else {
            for (idx, it) in items.into_iter().enumerate() {
                let indent = (it.level.saturating_sub(1) as usize) * 12;
                outline_html.push_str(&format!(
                    "<a href=\"#outline-{idx}\" class=\"outline-jump\" data-outline-idx=\"{idx}\" style=\"display:block;padding-left:{indent}px;font-size:12px;text-decoration:none;color:inherit\">H{} · {}</a>",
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
                "历史版本与变更对比",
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
