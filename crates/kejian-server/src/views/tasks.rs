//! `tasks` 视图：左=收件箱（`project_id IS NULL`）置顶 + 按项目分组 + 行内录入；
//! 右=任务详情 / 依赖 / 工时 / 关联笔记。

use kejian_core::TaskStatus;
use kejian_core::entities::{notes, projects, task_dependencies, tasks, time_entries};

use crate::html::{Html, badge, card, esc, fmt_duration_mins, fmt_duration_secs, select_option};
use crate::views::ShellCtx;

pub struct TasksData {
    pub tasks: Vec<tasks::Model>,
    pub projects: Vec<projects::Model>,
    pub selected: Option<tasks::Model>,
    pub selected_deps: Vec<task_dependencies::Model>,
    pub selected_entries: Vec<time_entries::Model>,
    pub selected_notes: Vec<notes::Model>,
}

fn status_badge(status: TaskStatus) -> Html {
    match status {
        TaskStatus::Done => badge("已完成", "ok"),
        TaskStatus::Doing => badge("进行中", "accent"),
        TaskStatus::Dropped => badge("已放弃", "danger"),
        TaskStatus::Todo => badge("待办", "default"),
    }
}

fn render_task_row(t: &tasks::Model, is_inbox: bool) -> String {
    let st = t.status_enum();
    let cls = if st == TaskStatus::Done {
        "item-row done"
    } else if is_inbox {
        "item-row inbox"
    } else {
        "item-row"
    };
    let next_status = if st == TaskStatus::Done {
        "todo"
    } else {
        "done"
    };
    let due_html = t
        .due_at
        .map(|d| format!("<span>截止 {}</span>", esc(&d.format("%Y-%m-%d").to_string())))
        .unwrap_or_default();
    let est_html = t
        .estimate_minutes
        .map(|m| format!("<span>预估 {}</span>", esc(&fmt_duration_mins(i64::from(m)))))
        .unwrap_or_default();
    format!(
        "<div class=\"{cls}\"><div class=\"item-main\"><div class=\"item-title\"><a href=\"/web/tasks?selected={id}\">{name}</a></div><div class=\"item-meta\">{badge}{est_html}{due_html}</div></div><div class=\"item-actions\"><form method=\"post\" action=\"/web/timers/start\" class=\"inline-form\"><input type=\"hidden\" name=\"task_id\" value=\"{id}\"><input type=\"hidden\" name=\"description\" value=\"{name}\"><button type=\"submit\" class=\"btn btn-sm\" title=\"开始计时\">▶</button></form><form method=\"post\" action=\"/web/tasks/{id}/status\" class=\"inline-form\"><input type=\"hidden\" name=\"status\" value=\"{next}\"><button type=\"submit\" class=\"btn btn-sm btn-ok\">{toggle_lbl}</button></form></div></div>",
        id = esc(&t.id.to_string()),
        name = esc(&t.name),
        badge = status_badge(st).0,
        next = next_status,
        toggle_lbl = if st == TaskStatus::Done { "重开" } else { "✓" },
    )
}

pub fn render(_ctx: &ShellCtx, data: &TasksData) -> (Html, Html) {
    let inbox_tasks: Vec<&tasks::Model> = data.tasks.iter().filter(|t| t.is_inbox()).collect();
    let mut inbox_html = String::new();
    if inbox_tasks.is_empty() {
        inbox_html.push_str("<p class=\"muted\">收件箱为空</p>");
    } else {
        for t in inbox_tasks {
            inbox_html.push_str(&render_task_row(t, true));
        }
    }

    let inbox_add = Html(format!(
        r#"<div class="stack-sm"><form method="post" action="/web/tasks" class="form-row"><input type="text" name="name" placeholder="新增收件箱任务…" required style="flex:1"><input type="number" name="estimate_minutes" placeholder="分钟" min="0" style="width:84px"><button type="submit" class="btn btn-primary btn-sm">加入收件箱</button></form><div class="item-list">{inbox_html}</div></div>"#
    ));
    let mut main_blocks = String::new();
    main_blocks.push_str(
        &card(
            "收件箱（未归属项目）",
            Some("project_id IS NULL，随时收集后归档到具体项目"),
            Some(&badge(&format!("{}", data.tasks.iter().filter(|t| t.is_inbox()).count()), "accent")),
            &inbox_add,
        )
        .0,
    );

    // 新建项目快捷栏
    main_blocks.push_str(
        &card(
            "项目管理",
            None,
            None,
            &Html(
                r##"<form method="post" action="/web/projects" class="form-row"><input type="text" name="name" placeholder="新项目名称…" required style="flex:1"><input type="text" name="color" value="#3B6EF5" style="width:92px"><label class="inline-form"><input type="checkbox" name="is_billable" value="true"> 可计费</label><button type="submit" class="btn btn-sm">创建项目</button></form>"##
                    .to_string(),
            ),
        )
        .0,
    );

    // 按项目分组
    for p in &data.projects {
        let p_tasks: Vec<&tasks::Model> = data
            .tasks
            .iter()
            .filter(|t| t.project_id == Some(p.id))
            .collect();
        let mut rows = String::new();
        if p_tasks.is_empty() {
            rows.push_str("<p class=\"muted\">暂无任务</p>");
        } else {
            for t in &p_tasks {
                rows.push_str(&render_task_row(t, false));
            }
        }
        let add_form = format!(
            "<div class=\"stack-sm\"><form method=\"post\" action=\"/web/tasks\" class=\"form-row\"><input type=\"hidden\" name=\"project_id\" value=\"{pid}\"><input type=\"text\" name=\"name\" placeholder=\"在此项目下添加任务…\" required style=\"flex:1\"><input type=\"number\" name=\"estimate_minutes\" placeholder=\"分钟\" min=\"0\" style=\"width:84px\"><input type=\"date\" name=\"due_date\" style=\"width:132px\"><button type=\"submit\" class=\"btn btn-sm\">添加</button></form><div class=\"item-list\">{rows}</div></div>",
            pid = esc(&p.id.to_string()),
        );
        main_blocks.push_str(
            &card(
                &p.name,
                Some(&format!("共 {} 项任务", p_tasks.len())),
                Some(&badge(if p.is_billable { "可计费" } else { "内部" }, "default")),
                &Html(add_form),
            )
            .0,
        );
    }

    let main_html = Html(format!("<div class=\"stack-md\">{main_blocks}</div>"));

    // —— 右栏：任务详情 / 依赖 / 工时 / 关联笔记 ——
    let aside_html = if let Some(sel) = &data.selected {
        let mut status_opts = String::new();
        for st in TaskStatus::ALL {
            status_opts.push_str(
                &select_option(st.as_str(), st.as_str(), sel.status_enum() == st).0,
            );
        }
        let due_val = sel
            .due_at
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let detail_form = format!(
            r#"<form method="post" action="/web/tasks/{id}/update" class="stack-sm">
  <div class="field"><label>标题</label><input type="text" name="name" value="{name}" required></div>
  <div class="form-row">
    <div class="field" style="flex:1"><label>状态</label><select name="status">{status_opts}</select></div>
    <div class="field" style="width:96px"><label>预估(分)</label><input type="number" name="estimate_minutes" value="{est}"></div>
  </div>
  <div class="form-row">
    <div class="field" style="flex:1"><label>截止日期</label><input type="date" name="due_date" value="{due}"></div>
    <div class="field" style="width:96px"><label>优先级</label><input type="number" name="priority" value="{prio}"></div>
  </div>
  <div class="form-row">
    <button type="submit" class="btn btn-primary btn-sm">保存变更</button>
    <span class="spacer"></span>
    <span class="muted">已记 {spent}</span>
  </div>
</form>
<div class="form-row" style="margin-top:8px">
  <form method="post" action="/web/timers/start" class="inline-form">
    <input type="hidden" name="task_id" value="{id}">
    <input type="hidden" name="description" value="{name}">
    <button type="submit" class="btn btn-ok btn-sm">▶ 开始计时</button>
  </form>
  <form method="post" action="/web/tasks/{id}/delete" class="inline-form">
    <button type="submit" class="btn btn-danger btn-sm">删除任务</button>
  </form>
</div>"#,
            id = esc(&sel.id.to_string()),
            name = esc(&sel.name),
            est = sel.estimate_minutes.unwrap_or(0),
            due = esc(&due_val),
            prio = sel.priority,
            spent = esc(&fmt_duration_secs(sel.spent_time)),
        );

        let mut deps_html = String::new();
        if data.selected_deps.is_empty() {
            deps_html.push_str("<p class=\"muted\">暂无前后置依赖</p>");
        } else {
            for d in &data.selected_deps {
                let is_pred = d.predecessor_id == sel.id;
                let other = if is_pred {
                    d.successor_id
                } else {
                    d.predecessor_id
                };
                let label = data
                    .tasks
                    .iter()
                    .find(|t| t.id == other)
                    .map(|t| t.name.as_str())
                    .unwrap_or("其他任务");
                deps_html.push_str(&format!(
                    "<div class=\"item-row\"><span class=\"mono\">{} {} · {}</span><form method=\"post\" action=\"/web/deps/{}/delete\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-sm btn-danger\">移除</button></form></div>",
                    if is_pred { "→ 后置" } else { "← 前置" },
                    esc(&d.dep_type),
                    esc(label),
                    esc(&d.id.to_string()),
                ));
            }
        }

        let mut entries_html = String::new();
        if data.selected_entries.is_empty() {
            entries_html.push_str("<p class=\"muted\">暂无工时记录</p>");
        } else {
            for e in &data.selected_entries {
                let dur = e
                    .get_duration_seconds()
                    .map(fmt_duration_secs)
                    .unwrap_or_else(|| "计时中".into());
                entries_html.push_str(&format!(
                    "<div class=\"item-row\"><span>{}</span><span class=\"mono\">{}</span></div>",
                    esc(&e.start.format("%m-%d %H:%M").to_string()),
                    esc(&dur),
                ));
            }
        }

        let mut notes_html = String::new();
        if data.selected_notes.is_empty() {
            notes_html.push_str("<p class=\"muted\">暂无关联笔记</p>");
        } else {
            for n in &data.selected_notes {
                notes_html.push_str(&format!(
                    "<div class=\"item-row\"><a href=\"/web/notes?selected={}\">{}</a></div>",
                    esc(&n.id.to_string()),
                    esc(&n.title),
                ));
            }
        }

        Html(format!(
            "<div class=\"stack-md\">{}{}{}{}</div>",
            card("任务详情", None, Some(&status_badge(sel.status_enum())), &Html(detail_form)).0,
            card("依赖关系", None, None, &Html(format!("<div class=\"item-list\">{deps_html}</div>"))).0,
            card("关联工时", None, None, &Html(format!("<div class=\"item-list\">{entries_html}</div>"))).0,
            card("关联笔记", None, None, &Html(format!("<div class=\"item-list\">{notes_html}</div>"))).0,
        ))
    } else {
        card(
            "任务详情",
            Some("点击左侧任意任务查看详情、依赖、工时与关联笔记"),
            None,
            &Html("<p class=\"muted\">尚未选中任务</p>".to_string()),
        )
    };

    (main_html, aside_html)
}
