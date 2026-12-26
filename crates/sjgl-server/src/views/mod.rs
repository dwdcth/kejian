//! 8 个离线 HTMX 两栏视图的统一外壳与公共上下文。

pub mod ai;
pub mod notes;
pub mod reports;
pub mod schedule;
pub mod settings;
pub mod sync;
pub mod tasks;
pub mod timeline;

use sjgl_core::entities::{members, organizations, time_entries, users};
use uuid::Uuid;

use crate::html::{Html, badge, document_shell, esc, fmt_duration_secs, select_option};

/// 8 个主工作台模块标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    Timeline,
    Tasks,
    Schedule,
    Notes,
    Reports,
    Ai,
    Sync,
    Settings,
}

impl ViewTab {
    pub const ALL: [ViewTab; 8] = [
        Self::Timeline,
        Self::Tasks,
        Self::Schedule,
        Self::Notes,
        Self::Reports,
        Self::Ai,
        Self::Sync,
        Self::Settings,
    ];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Timeline => "timeline",
            Self::Tasks => "tasks",
            Self::Schedule => "schedule",
            Self::Notes => "notes",
            Self::Reports => "reports",
            Self::Ai => "ai",
            Self::Sync => "sync",
            Self::Settings => "settings",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Timeline => "时间轴",
            Self::Tasks => "任务与收件箱",
            Self::Schedule => "项目排班",
            Self::Notes => "笔记",
            Self::Reports => "报表",
            Self::Ai => "AI 助手",
            Self::Sync => "同步与冲突",
            Self::Settings => "团队与设置",
        }
    }

    pub fn parse(slug: &str) -> Self {
        match slug.trim().to_ascii_lowercase().as_str() {
            "tasks" => Self::Tasks,
            "schedule" => Self::Schedule,
            "notes" => Self::Notes,
            "reports" => Self::Reports,
            "ai" => Self::Ai,
            "sync" => Self::Sync,
            "settings" => Self::Settings,
            _ => Self::Timeline,
        }
    }
}

/// 每个 HTML 页面共享的渲染上下文。
pub struct ShellCtx {
    pub user: users::Model,
    pub org: organizations::Model,
    pub member: members::Model,
    pub memberships: Vec<(members::Model, organizations::Model)>,
    pub perms: Vec<String>,
    pub running_timers: Vec<time_entries::Model>,
    pub open_conflict_count: usize,
    pub tab: ViewTab,
    pub flash: Option<(String, String)>, // (variant, message)
    pub device_id: String,
    pub now_utc: chrono::DateTime<chrono::Utc>,
}

impl ShellCtx {
    pub fn has_perm(&self, perm: &str) -> bool {
        self.perms.iter().any(|p| p == perm)
    }

    pub fn org_id(&self) -> Uuid {
        self.org.id
    }
}

/// 渲染两栏式工作台外壳（顶部紧凑 Header + 100% 宽度 main + collapsible aside）。
pub fn render_workspace_shell(ctx: &ShellCtx, main_html: &Html, aside_html: &Html) -> Html {
    let mut org_opts = String::new();
    for (_, o) in &ctx.memberships {
        org_opts.push_str(&select_option(&o.id.to_string(), &o.name, o.id == ctx.org.id).0);
    }

    let mut nav_links = String::new();
    for tab in ViewTab::ALL {
        let cls = if tab == ctx.tab {
            "nav-tab active"
        } else {
            "nav-tab"
        };
        let extra = if tab == ViewTab::Sync && ctx.open_conflict_count > 0 {
            format!(
                " <span class=\"badge badge-warn\">{}</span>",
                ctx.open_conflict_count
            )
        } else {
            String::new()
        };
        nav_links.push_str(&format!(
            "<a class=\"{cls}\" href=\"/web/{slug}\">{label}{extra}</a>",
            slug = tab.slug(),
            label = esc(tab.label()),
        ));
    }

    let running_count = ctx.running_timers.len();
    let timer_pill = if running_count > 0 {
        let first_secs = ctx
            .running_timers
            .iter()
            .map(|e| (ctx.now_utc.naive_utc() - e.start).num_seconds().max(0))
            .sum::<i64>();
        format!(
            "<div class=\"inline-form\"><a class=\"badge badge-ok\" href=\"/web/timeline\">{} ⏱ {}</a><form method=\"post\" action=\"/web/timers/stop-all\" class=\"inline-form\"><button type=\"submit\" class=\"btn btn-sm btn-danger\">全停</button></form></div>",
            running_count,
            esc(&fmt_duration_secs(first_secs))
        )
    } else {
        badge("0 ⏱", "default").0
    };

    let sync_badge = if ctx.open_conflict_count > 0 {
        format!(
            "<a class=\"badge badge-warn\" href=\"/web/sync\">冲突 {}</a>",
            ctx.open_conflict_count
        )
    } else {
        "<span id=\"sse-status\" class=\"badge badge-info\">同步就绪</span>".to_string()
    };

    let flash_html = match &ctx.flash {
        Some((variant, msg)) => crate::html::alert(msg, variant).0,
        None => String::new(),
    };

    let body = Html(format!(
        r##"<div id="sjgl-app" hx-trigger="sjglSync from:body" hx-get="/web/{tab_slug}?partial=1" hx-target="#shell-grid" hx-swap="outerHTML">
<header class="topbar">
  <a class="brand" href="/web"><img src="/favicon.svg" alt="sjgl"><span>sjgl</span></a>
  <form method="post" action="/web/org/switch" class="org-switch-form">
    <select name="organization_id" class="org-select" aria-label="切换组织" onchange="this.form.submit()">{org_opts}</select>
  </form>
  <nav class="nav-tabs" aria-label="主导航">{nav_links}</nav>
  <form method="post" action="/web/quick-capture" class="quick-capture">
    <input type="text" name="text" placeholder="快速录入：任务 +项目 #tag 30m @今天 !明天" autocomplete="off" required>
    <button type="submit" class="btn btn-primary btn-sm">录入</button>
  </form>
  <div class="topbar-right">
    {timer_pill}
    {sync_badge}
    <button type="button" class="btn btn-sm" data-action="toggle-aside" title="折叠右栏">右栏</button>
    <button type="button" class="btn btn-sm" data-action="toggle-theme" title="切换浅色/深色主题">主题</button>
    <form method="post" action="/web/logout" class="inline-form">
      <span class="muted" style="font-size:11.5px;margin-right:4px">{user_name}</span>
      <button type="submit" class="btn btn-sm">退出</button>
    </form>
  </div>
</header>
{flash_html}
<div id="shell-grid" class="shell-grid">
  <main class="main-pane">{main_inner}</main>
  <aside class="context-panel">{aside_inner}</aside>
</div>
</div>"##,
        tab_slug = ctx.tab.slug(),
        user_name = esc(&ctx.user.name),
        main_inner = main_html.0,
        aside_inner = aside_html.0,
    ));

    document_shell(&format!("sjgl — {}", ctx.tab.label()), &body)
}

/// 仅返回两栏主体片段（供 HTMX SSE 触发局部刷新 `partial=1`）。
pub fn render_shell_grid_fragment(main_html: &Html, aside_html: &Html) -> Html {
    Html(format!(
        "<div id=\"shell-grid\" class=\"shell-grid\"><main class=\"main-pane\">{}</main><aside class=\"context-panel\">{}</aside></div>",
        main_html.0, aside_html.0
    ))
}

/// 登录 / 注册离线页（`GET /` 或 `GET /web` 未认证时渲染，200 OK）。
pub fn render_auth_page(flash_error: Option<&str>) -> Html {
    let err_html = flash_error
        .map(|m| crate::html::alert(m, "danger").0)
        .unwrap_or_default();
    let body = Html(format!(
        r#"<div class="auth-page">
  <div class="auth-card stack-md">
    <div class="card">
      <div class="card-header">
        <div class="brand"><img src="/favicon.svg" alt="sjgl"><span>sjgl 原生工作台</span></div>
        <button type="button" class="btn btn-sm" data-action="toggle-theme">主题</button>
      </div>
      <p class="card-subtitle">时间追踪 · 自动排班 · 双链笔记 · 增量同步 · AI/MCP（纯离线内嵌）</p>
      {err_html}
      <form method="post" action="/web/login" class="stack-sm" style="margin-top:12px">
        <div class="field"><label for="login-email">邮箱</label><input id="login-email" type="email" name="email" required placeholder="you@example.com"></div>
        <div class="field"><label for="login-pw">密码</label><input id="login-pw" type="password" name="password" required></div>
        <div class="field"><label for="login-totp">2FA 验证码（如已开启）</label><input id="login-totp" type="text" name="totp_code" placeholder="6 位动态码"></div>
        <button type="submit" class="btn btn-primary">登录</button>
      </form>
    </div>
    <div class="card">
      <h2 class="card-title" style="margin-bottom:8px">创建账号</h2>
      <form method="post" action="/web/register" class="stack-sm">
        <div class="field"><label for="reg-name">昵称</label><input id="reg-name" type="text" name="name" required></div>
        <div class="field"><label for="reg-email">邮箱</label><input id="reg-email" type="email" name="email" required></div>
        <div class="field"><label for="reg-pw">密码（≥6 位）</label><input id="reg-pw" type="password" name="password" minlength="6" required></div>
        <button type="submit" class="btn">注册并进入</button>
      </form>
    </div>
  </div>
</div>"#
    ));
    document_shell("sjgl — 登录", &body)
}
