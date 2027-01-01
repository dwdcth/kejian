//! `settings` 视图：组织/成员/角色/邀请/API Token/2FA/13 种导入器上传表单（含 pagico3/quiet_md/siyuan + dry_run）/
//! 组织并行计时策略/AI 提供商（脱敏 hint + WriteLow 白名单）/明暗主题切换。

use kejian_ai::contracts::{LlmProviderView, ToolSpec};
use kejian_core::RiskLevel;
use kejian_core::entities::{members, oauth_access_tokens, organization_invitations, users};
use kejian_import::ImportKind;

use crate::html::{Html, badge, card, data_table, esc, select_option};
use crate::views::ShellCtx;

pub struct SettingsData {
    pub members: Vec<(members::Model, Option<users::Model>)>,
    pub invitations: Vec<organization_invitations::Model>,
    pub tokens: Vec<oauth_access_tokens::Model>,
    pub providers: Vec<LlmProviderView>,
    pub tools: Vec<ToolSpec>,
    pub allowlist: Vec<String>,
    pub twofa_enabled: bool,
    pub issued_token_once: Option<String>,
    pub twofa_setup_secret: Option<String>,
}

pub fn render(ctx: &ShellCtx, data: &SettingsData) -> (Html, Html) {
    // 1. 组织列表与新建
    let mut org_rows = Vec::new();
    for (m, o) in &ctx.memberships {
        org_rows.push(vec![
            Html::text(&o.name),
            badge(m.role.as_deref().unwrap_or("—"), "info"),
            Html::text(&o.currency),
            if o.id == ctx.org.id {
                badge("当前", "ok")
            } else {
                Html(format!(
                    "<form method=\"post\" action=\"/web/org/switch\" class=\"inline-form\"><input type=\"hidden\" name=\"organization_id\" value=\"{}\"><button type=\"submit\" class=\"btn btn-sm\">切换</button></form>",
                    esc(&o.id.to_string())
                ))
            },
        ]);
    }
    let org_card = card(
        "组织管理",
        None,
        None,
        &Html(format!(
            "<div class=\"stack-sm\">{}<form method=\"post\" action=\"/web/orgs\" class=\"form-row\"><input type=\"text\" name=\"name\" placeholder=\"新组织名称…\" required style=\"flex:1\"><button type=\"submit\" class=\"btn btn-sm\">创建组织</button></form></div>",
            data_table(&["名称", "角色", "货币", "状态"], &org_rows).0,
        )),
    );

    // 2. 成员与邀请
    let member_rows: Vec<Vec<Html>> = data
        .members
        .iter()
        .map(|(m, u)| {
            let role_zh = match m.role.as_deref().unwrap_or("") {
                "owner" => "所有者",
                "admin" => "管理员",
                "manager" => "经理",
                "employee" => "成员",
                "placeholder" => "占位成员",
                _ => "—",
            };
            vec![
                Html::text(u.as_ref().map(|x| x.name.as_str()).unwrap_or("—")),
                Html::text(u.as_ref().map(|x| x.email.as_str()).unwrap_or("—")),
                badge(role_zh, "default"),
            ]
        })
        .collect();
    let inv_rows: Vec<Vec<Html>> = data
        .invitations
        .iter()
        .map(|i| {
            let role_zh = match i.role.as_deref().unwrap_or("employee") {
                "owner" => "所有者",
                "admin" => "管理员",
                "manager" => "经理",
                _ => "成员",
            };
            vec![
                Html::text(&i.email),
                badge(role_zh, "info"),
            ]
        })
        .collect();
    let members_card = card(
        "成员与邀请",
        None,
        None,
        &Html(format!(
            "<div class=\"stack-sm\">{}{} <form method=\"post\" action=\"/web/invitations\" class=\"form-row\"><input type=\"email\" name=\"email\" placeholder=\"邀请邮箱…\" required style=\"flex:1\"><select name=\"role\" style=\"width:120px\"><option value=\"employee\">成员</option><option value=\"manager\">经理</option><option value=\"admin\">管理员</option></select><button type=\"submit\" class=\"btn btn-sm\">发送邀请</button></form></div>",
            data_table(&["成员", "邮箱", "角色"], &member_rows).0,
            if inv_rows.is_empty() {
                String::new()
            } else {
                data_table(&["待接受邀请", "角色"], &inv_rows).0
            },
        )),
    );

    // 3. API Token 与 2FA
    let issued_banner = data
        .issued_token_once
        .as_deref()
        .map(|tok| {
            format!(
                "<div class=\"alert alert-ok\"><div>新令牌仅显示一次，请立即复制：</div><div class=\"form-row\" style=\"margin-top:4px\"><code class=\"mono\">{}</code><button type=\"button\" class=\"btn btn-sm\" data-copy=\"{}\">复制</button></div></div>",
                esc(tok),
                esc(tok),
            )
        })
        .unwrap_or_default();
    let token_rows: Vec<Vec<Html>> = data
        .tokens
        .iter()
        .map(|t| {
            let hint = t.token_hint.as_deref().unwrap_or("…");
            vec![
                Html::text(t.name.as_deref().unwrap_or("token")),
                Html::text(hint),
                Html(format!(
                    "<form method=\"post\" action=\"/web/tokens/{}/revoke\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-danger btn-sm\">吊销</button></form>",
                    esc(&t.id)
                )),
            ]
        })
        .collect();
    let twofa_box = if let Some(sec) = &data.twofa_setup_secret {
        format!(
            "<div class=\"alert alert-info stack-sm\"><div>TOTP 密钥：<code class=\"mono\">{sec}</code></div><form method=\"post\" action=\"/web/2fa/confirm\" class=\"form-row\"><input type=\"text\" name=\"code\" placeholder=\"输入 6 位验证码\" required style=\"width:150px\"><button type=\"submit\" class=\"btn btn-primary btn-sm\">确认启用</button></form></div>",
            sec = esc(sec),
        )
    } else if data.twofa_enabled {
        "<div class=\"form-row\"><span class=\"badge badge-ok\">2FA 已启用</span><form method=\"post\" action=\"/web/2fa/disable\" class=\"form-row\"><input type=\"text\" name=\"code\" placeholder=\"6位验证码或密码\" required style=\"width:150px\"><button type=\"submit\" class=\"btn btn-danger btn-sm\">停用 2FA</button></form></div>".to_string()
    } else {
        "<form method=\"post\" action=\"/web/2fa/enable\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-sm\">启用 2FA (TOTP)</button></form>".to_string()
    };
    let sec_card = card(
        "API Token 与 2FA 安全",
        Some("用于 CLI、桌面端同步与 HTTP /mcp 鉴权"),
        None,
        &Html(format!(
            "<div class=\"stack-sm\">{issued_banner}<form method=\"post\" action=\"/web/tokens\" class=\"form-row\"><input type=\"text\" name=\"name\" placeholder=\"令牌用途（如 mcp-client）\" required style=\"flex:1\"><button type=\"submit\" class=\"btn btn-primary btn-sm\">签发令牌</button></form>{}{twofa_box}</div>",
            data_table(&["名称", "前缀（脱敏）", "操作"], &token_rows).0,
        )),
    );

    // 4. 全部 13 种导入器上传表单（含 pagico3 / quiet_md / siyuan + dry_run）
    let mut importer_opts = String::new();
    for desc in ImportKind::all() {
        importer_opts.push_str(
            &select_option(
                desc.key,
                &format!("{} — {}", desc.name, desc.description),
                desc.kind == ImportKind::all()[0].kind,
            )
            .0,
        );
    }
    let import_card = card(
        "数据导入与导出（13 种格式）",
        Some("支持多款常见工时与笔记软件数据导入，单次上限 128 MiB（更大思源目录建议使用桌面端或 CLI）；全部导出统一收口于此"),
        None,
        &Html(format!(
            r#"<div class="stack-sm">
  <form id="kejian-import-form" data-org-id="{org}" class="stack-sm">
    <div class="field"><label>导入格式</label><select name="kind">{importer_opts}</select></div>
    <div class="form-row">
      <input type="file" name="file" required style="flex:1">
      <label class="inline-form" style="font-size:12px"><input type="checkbox" name="dry_run" value="true" checked> 模拟预览（不写库）</label>
      <button type="submit" class="btn btn-primary btn-sm">上传导入</button>
    </div>
  </form>
  <div id="kejian-import-result" class="alert hidden"></div>
  <div class="form-row">
    <a class="btn btn-sm" href="/api/v1/export/backup.zip?organization_id={org}">导出完整备份 ZIP</a>
    <a class="btn btn-sm" href="/api/v1/export/detailed.csv?organization_id={org}">导出工时明细 CSV</a>
    <a class="btn btn-sm" href="/api/v1/organizations/{org}/schedule/export.proj">导出排班计划 (.proj)</a>
  </div>
</div>"#,
            org = esc(&ctx.org_id().to_string()),
        )),
    );

    let main_html = Html(format!(
        "<div class=\"stack-md\">{}{}{}{}</div>",
        org_card.0, members_card.0, sec_card.0, import_card.0
    ));

    // —— 右栏：并行计时策略 + AI 提供商（脱敏 hint）+ WriteLow 白名单 + 主题 ——
    let mul_chk = if ctx.org.allow_multiple_running_timers {
        "checked"
    } else {
        ""
    };
    let ov_chk = if ctx.org.allow_overlapping_entries {
        "checked"
    } else {
        ""
    };
    let policy_card = card(
        "组织计时与排班策略",
        Some("默认允许并行计时与交叉时间块；关闭则回退严格互斥模式"),
        None,
        &Html(format!(
            r#"<form method="post" action="/web/settings/policy" class="stack-sm">
  <label class="inline-form"><input type="checkbox" name="allow_multiple_running_timers" value="true" {mul_chk}> 允许多并行运行计时器</label>
  <label class="inline-form"><input type="checkbox" name="allow_overlapping_entries" value="true" {ov_chk}> 允许时间块重叠交叉</label>
  <div class="form-row">
    <div class="field" style="flex:1"><label>日容量(分)</label><input type="number" name="default_daily_capacity_minutes" value="{cap}" min="60" max="1440"></div>
    <div class="field" style="width:90px"><label>上班</label><input type="text" name="workday_start" value="{ws}"></div>
    <div class="field" style="width:90px"><label>下班</label><input type="text" name="workday_end" value="{we}"></div>
  </div>
  <button type="submit" class="btn btn-primary btn-sm">保存组织策略</button>
</form>"#,
            cap = ctx.org.default_daily_capacity_minutes,
            ws = esc(&ctx.org.workday_start),
            we = esc(&ctx.org.workday_end),
        )),
    );

    let mut prov_rows = Vec::new();
    for p in &data.providers {
        prov_rows.push(vec![
            Html::text(&p.name),
            Html::text(&p.model),
            Html::text(p.api_key_hint.as_deref().unwrap_or("未配置")),
            badge(if p.enabled { "启用" } else { "停用" }, if p.enabled { "ok" } else { "default" }),
        ]);
    }
    let prov_card = card(
        "AI 模型提供商（兼容 OpenAI 接口）",
        Some("密钥仅以脱敏片段显示，绝不返回明文"),
        None,
        &Html(format!(
            r#"<div class="stack-sm">{}<form method="post" action="/web/settings/ai-provider" class="stack-sm">
  <input type="text" name="name" placeholder="名称（如本地离线模型或云端接口）" required>
  <input type="text" name="base_url" placeholder="接口地址（如 http://127.0.0.1:11434/v1）" required>
  <input type="text" name="model" placeholder="模型名" required>
  <input type="password" name="api_key" placeholder="API 密钥（留空则无或保留旧密钥）">
  <button type="submit" class="btn btn-sm">保存提供商</button>
</form></div>"#,
            data_table(&["名称", "模型", "密钥片段", "状态"], &prov_rows).0,
        )),
    );

    let mut allow_checks = String::new();
    for t in &data.tools {
        if t.risk == RiskLevel::WriteLow {
            let ck = if data.allowlist.iter().any(|x| x == t.name) {
                "checked"
            } else {
                ""
            };
            allow_checks.push_str(&format!(
                "<label class=\"inline-form\" style=\"font-size:12px\"><input type=\"checkbox\" name=\"tools\" value=\"{}\" {ck}> <span class=\"mono\">{}</span></label>",
                esc(t.name),
                esc(t.name),
            ));
        }
    }
    let allow_card = card(
        "AI 低风险写入免确认白名单",
        Some("高风险写入工具恒需人工确认卡片"),
        None,
        &Html(format!(
            "<form method=\"post\" action=\"/web/settings/allowlist\" class=\"stack-sm\">{allow_checks}<button type=\"submit\" class=\"btn btn-sm\">保存白名单</button></form>"
        )),
    );

    let theme_card = card(
        "外观主题",
        Some("自动跟随系统深浅色偏好，支持本地手动切换"),
        None,
        &Html("<button type=\"button\" class=\"btn btn-sm\" data-action=\"toggle-theme\">切换浅色 / 深色主题</button>".to_string()),
    );

    let aside_html = Html(format!(
        "<div class=\"stack-md\">{}{}{}{}</div>",
        policy_card.0, prov_card.0, allow_card.0, theme_card.0
    ));

    (main_html, aside_html)
}
