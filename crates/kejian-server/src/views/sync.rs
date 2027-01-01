//! `sync` 视图：左=同步状态/游标/冲突清单；右=并排 `base/local/remote` 三方 diff 裁决器
//! （字段级勾选保留 + 笔记正文手工合并 `<textarea>`）。

use kejian_core::entities::{sync_conflicts, sync_state};
use kejian_sync::ConflictDiffUi;

use crate::html::{Html, badge, card, data_table, esc, kpi_card};
use crate::views::ShellCtx;

pub struct SyncData {
    pub state: Option<sync_state::Model>,
    pub status: kejian_core::RemoteSyncStatus,
    pub conflicts: Vec<sync_conflicts::Model>,
    pub selected_diff: Option<ConflictDiffUi>,
    pub selected_raw: Option<sync_conflicts::Model>,
}

fn format_inventory_breakdown(
    notes: u64,
    tasks: u64,
    projects: u64,
    time_entries: u64,
    other: u64,
) -> String {
    let mut s = format!("笔记{notes}·任务{tasks}·项目{projects}·工时{time_entries}");
    if other > 0 {
        s.push_str(&format!("·其它{other}"));
    }
    s
}

pub fn render(ctx: &ShellCtx, data: &SyncData) -> (Html, Html) {
    let pulled = data.state.as_ref().map(|s| s.last_pulled_seq).unwrap_or(0);
    let pushed = data.state.as_ref().map(|s| s.last_pushed_seq).unwrap_or(0);
    let open_count = data
        .conflicts
        .iter()
        .filter(|c| c.status == "open")
        .count();
    let inv = &data.status.inventory;
    let inv_sub = format_inventory_breakdown(
        inv.notes,
        inv.tasks,
        inv.projects,
        inv.time_entries,
        inv.other,
    );
    let synced_sub = format!(
        "待推送 {} · 待拉取 {}",
        inv.pending_push, data.status.pending_pull_changes
    );
    let seq_sub = format!("拉取 {pulled} · 推送 {pushed}");
    let device_short: String = ctx.device_id.chars().take(12).collect();
    let device_sub = format!("设备 {device_short}");

    let status_kpis = format!(
        "<div class=\"kpi-row\" style=\"margin-bottom:10px\">{}{}{}{}</div>",
        kpi_card("远端总条数", &inv.total.to_string(), Some(&inv_sub)).0,
        kpi_card("已同步条数", &inv.synced.to_string(), Some(&synced_sub)).0,
        kpi_card("最新同步游标", &data.status.latest_seq.to_string(), Some(&seq_sub)).0,
        kpi_card("待裁决冲突", &open_count.to_string(), Some(&device_sub)).0,
    );

    let err_banner = data
        .state
        .as_ref()
        .and_then(|s| s.last_error.as_deref())
        .map(|e| crate::html::alert(&format!("最近同步错误：{e}"), "danger").0)
        .unwrap_or_default();

    let rows: Vec<Vec<Html>> = data
        .conflicts
        .iter()
        .map(|c| {
            let st_var = if c.status == "open" { "warn" } else { "ok" };
            let fields = c.conflict_fields().join(", ");
            vec![
                badge(&c.entity_type, "info"),
                Html::text(&fields),
                badge(&c.status, st_var),
                Html(format!(
                    "<a href=\"/web/sync?conflict={}\" class=\"btn btn-sm\">查看对比</a>",
                    esc(&c.id.to_string())
                )),
            ]
        })
        .collect();

    let main_html = Html(format!(
        "<div class=\"stack-md\">{}{}</div>",
        card("同步状态", Some("基于增量游标的双向推拉与实时联动"), None, &Html(format!("{status_kpis}{err_banner}"))).0,
        card("冲突列表", Some("同字段双边修改时保留三方快照，绝不静默丢数据"), None, &data_table(&["实体", "冲突字段", "状态", "操作"], &rows)).0,
    ));

    // —— 右栏：三方并排 diff 裁决器 ——
    let aside_html = if let (Some(diff), Some(raw)) = (&data.selected_diff, &data.selected_raw) {
        let mut diff_rows = String::new();
        for f in &diff.fields {
            let is_conflict = diff.conflict_fields.contains(&f.field);
            let cls = if is_conflict { "diff-conflict" } else { "" };
            let bv = serde_json::to_string(&f.base).unwrap_or_default();
            let lv = serde_json::to_string(&f.local).unwrap_or_default();
            let rv = serde_json::to_string(&f.remote).unwrap_or_default();
            diff_rows.push_str(&format!(
                "<tr class=\"{cls}\"><td class=\"mono\">{}</td><td class=\"mono\">{}</td><td class=\"mono\">{}<br><label><input type=\"radio\" name=\"pick_{}\" value=\"local\" checked> 保留本地</label></td><td class=\"mono\">{}<br><label><input type=\"radio\" name=\"pick_{}\" value=\"remote\"> 采用远端</label></td></tr>",
                esc(&f.field),
                esc(&bv),
                esc(&lv),
                esc(&f.field),
                esc(&rv),
                esc(&f.field),
            ));
        }

        let note_merge = if raw.entity_type == "note" {
            let init_body = raw
                .local_json
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            format!(
                "<div class=\"field\" style=\"margin-top:8px\"><label>笔记正文手工合并</label><textarea name=\"note_body\" rows=\"6\">{}</textarea></div>",
                esc(init_body),
            )
        } else {
            String::new()
        };

        let is_delete_conflict = diff.conflict_fields.iter().any(|f| f == "(delete)");

        let actions = if raw.status == "open" {
            if is_delete_conflict {
                let warn = crate::html::alert(
                    "检测到删除冲突，不支持字段级合并；请选择“全部保留本地”或“全部采用远端”。",
                    "warn",
                )
                .0;
                format!(
                    r#"<div class="stack-sm">
  {warn}
  <div class="form-row">
    <form method="post" action="/web/sync/conflicts/{id}/resolve" class="inline-form">
      <input type="hidden" name="kind" value="keep_local">
      <button type="submit" class="btn btn-sm">全部保留本地</button>
    </form>
    <form method="post" action="/web/sync/conflicts/{id}/resolve" class="inline-form">
      <input type="hidden" name="kind" value="keep_remote">
      <button type="submit" class="btn btn-sm">全部采用远端</button>
    </form>
  </div>
  <div class="table-wrap"><table class="data-table"><thead><tr><th>字段</th><th>基准</th><th>本机</th><th>远端</th></tr></thead><tbody>{diff_rows}</tbody></table></div>
</div>"#,
                    id = esc(&raw.id.to_string()),
                )
            } else {
                format!(
                    r#"<div class="stack-sm">
  <div class="form-row">
    <form method="post" action="/web/sync/conflicts/{id}/resolve" class="inline-form">
      <input type="hidden" name="kind" value="keep_local">
      <button type="submit" class="btn btn-sm">全部保留本地</button>
    </form>
    <form method="post" action="/web/sync/conflicts/{id}/resolve" class="inline-form">
      <input type="hidden" name="kind" value="keep_remote">
      <button type="submit" class="btn btn-sm">全部采用远端</button>
    </form>
  </div>
  <form method="post" action="/web/sync/conflicts/{id}/resolve" class="stack-sm">
    <input type="hidden" name="kind" value="merge">
    <div class="table-wrap"><table class="data-table"><thead><tr><th>字段</th><th>基准</th><th>本机</th><th>远端</th></tr></thead><tbody>{diff_rows}</tbody></table></div>
    {note_merge}
    <button type="submit" class="btn btn-primary btn-sm">应用合并结果</button>
  </form>
</div>"#,
                    id = esc(&raw.id.to_string()),
                )
            }
        } else {
            format!(
                "<p class=\"text-ok\">该冲突已裁决（{}）</p><div class=\"table-wrap\"><table class=\"data-table\"><thead><tr><th>字段</th><th>Base</th><th>Local</th><th>Remote</th></tr></thead><tbody>{diff_rows}</tbody></table></div>",
                esc(&raw.status),
            )
        };

        card(
            &format!("三方对比 · {}", diff.entity_type),
            Some(&format!("ID: {}", diff.entity_id)),
            Some(&badge(&diff.status, if raw.status == "open" { "warn" } else { "ok" })),
            &Html(actions),
        )
    } else {
        card(
            "冲突可视化裁决器",
            Some("从左侧列表选择任意冲突查看基准 / 本机 / 远端并排对比"),
            None,
            &Html("<p class=\"muted\">未选中冲突</p>".to_string()),
        )
    };

    (main_html, aside_html)
}
