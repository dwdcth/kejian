//! `ai` 视图：左=对话流 + 长文本整理入口；右=可勾选 `PendingAction` 确认/拒绝卡片与工具风险矩阵。

use kejian_ai::contracts::ToolSpec;
use kejian_core::RiskLevel;
use kejian_core::contracts::PendingAction;
use kejian_core::entities::ai_messages;
use uuid::Uuid;

use crate::html::{Html, badge, card, esc};
use crate::views::ShellCtx;

pub struct AiData {
    pub session_id: Option<Uuid>,
    pub messages: Vec<ai_messages::Model>,
    pub pending: Vec<PendingAction>,
    pub tools: Vec<ToolSpec>,
}

pub fn render(_ctx: &ShellCtx, data: &AiData) -> (Html, Html) {
    let mut stream = String::new();
    if data.messages.is_empty() {
        stream.push_str("<div class=\"chat-msg assistant\">你好！我可以协助查询任务、总结工时、或把长文本整理成待确认的任务/笔记变更卡片。</div>");
    } else {
        for m in &data.messages {
            let cls = if m.role == "user" {
                "chat-msg user"
            } else {
                "chat-msg assistant"
            };
            stream.push_str(&format!(
                "<div class=\"{cls}\"><div class=\"muted\" style=\"font-size:10.5px;margin-bottom:2px\">{}</div>{}</div>",
                esc(&m.role),
                esc(&m.content),
            ));
        }
    }
    let sid_hidden = data
        .session_id
        .map(|s| format!("<input type=\"hidden\" name=\"session_id\" value=\"{}\">", esc(&s.to_string())))
        .unwrap_or_default();

    let main_body = format!(
        r#"<div class="stack-md">
  <div class="chat-stream">{stream}</div>
  <form method="post" action="/web/ai/chat" class="stack-sm">
    {sid_hidden}
    <textarea name="message" rows="4" placeholder="输入问题，或粘贴长文本并包含“整理”以生成待确认变更卡片…" required></textarea>
    <div class="form-row">
      <button type="submit" class="btn btn-primary btn-sm">发送对话</button>
      <span class="muted">读操作直通；写操作默认生成确认卡片（D8 分层确认）</span>
    </div>
  </form>
</div>"#
    );

    let main_html = card("AI 助手", Some("OpenAI-compatible + 统一 ToolRegistry（RBAC / org_id 隔离）"), None, &Html(main_body));

    // —— 右栏：PendingAction 确认/拒绝卡片 ——
    let mut pending_html = String::new();
    if data.pending.is_empty() {
        pending_html.push_str("<p class=\"muted\">暂无待确认变更卡片</p>");
    } else {
        for a in &data.pending {
            let status_v = match a.status.as_str() {
                "applied" => "ok",
                "rejected" => "danger",
                _ => "warn",
            };
            let args_s = serde_json::to_string_pretty(&a.args_json).unwrap_or_default();
            let controls = if a.status == "pending" {
                format!(
                    "<div class=\"form-row\" style=\"margin-top:6px\"><label class=\"inline-form\" style=\"font-size:11.5px\"><input type=\"checkbox\" checked disabled> 确认变更项</label><span class=\"spacer\"></span><form method=\"post\" action=\"/web/ai/pending/{id}/approve\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-ok btn-sm\">确认落库</button></form><form method=\"post\" action=\"/web/ai/pending/{id}/reject\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-danger btn-sm\">拒绝</button></form></div>",
                    id = esc(&a.id.to_string()),
                )
            } else {
                String::new()
            };
            pending_html.push_str(&format!(
                "<div class=\"card\" style=\"padding:10px\"><div class=\"form-row\"><strong>{}</strong><span class=\"spacer\"></span>{}</div><pre class=\"mono\" style=\"margin:6px 0;white-space:pre-wrap;word-break:break-all\">{}</pre>{controls}</div>",
                esc(&a.tool_name),
                badge(&a.status, status_v).0,
                esc(&args_s),
            ));
        }
    }

    let mut tools_html = String::new();
    for t in &data.tools {
        let (lbl, var) = match t.risk {
            RiskLevel::Read => ("Read", "info"),
            RiskLevel::WriteLow => ("WriteLow", "warn"),
            RiskLevel::WriteHigh => ("WriteHigh", "danger"),
        };
        tools_html.push_str(&format!(
            "<div class=\"item-row\"><div class=\"item-main\"><div class=\"mono\">{}</div><div class=\"item-meta\">{}</div></div>{}</div>",
            esc(t.name),
            esc(t.description),
            badge(lbl, var).0,
        ));
    }

    let aside_html = Html(format!(
        "<div class=\"stack-md\">{}{}</div>",
        card("待确认写操作卡片", Some("人工审批后写入并记审计"), None, &Html(format!("<div class=\"stack-sm\">{pending_html}</div>"))).0,
        card("工具风险分层", None, None, &Html(format!("<div class=\"item-list\">{tools_html}</div>"))).0,
    ));

    (main_html, aside_html)
}
