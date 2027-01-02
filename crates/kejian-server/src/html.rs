//! 类型化自动转义 HTML 构建器（防 XSS 红线）。
//!
//! - 所有动态文本一律经过 [`esc`]（转义 `& < > " '`）。
//! - [`Html`] 表示已经安全转义或由内部白名单构造器拼装的 HTML 片段。
//! - [`TrustedHtml`] 仅允许通过 [`TrustedHtml::from_sanitized_markdown`]
//!   （底层调用 `kejian_notes::sanitize::markdown_to_safe_html`）与本模块内部
//!   受控标签助手构造，严禁从原始用户输入直接构造。

use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

/// HTML 文本与属性值转义（`& < > " '`）。
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// RFC 3986 查询参数值百分号编码（保留 `A-Z a-z 0-9 - _ . ~`）。
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// 剥除危险控制字符后做 URL 属性校验（仅放行站内相对路径、`#` 锚点及 `http`/`https`）。
pub fn safe_href(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.starts_with("//") {
        return "#".to_string();
    }
    if let Some((scheme, _)) = trimmed.split_once(':') {
        let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c));
        if is_scheme && !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
            return "#".to_string();
        }
    }
    esc(trimmed)
}

/// 受控可信 HTML 片段（仅由白名单 sanitizer 或内部转义构建器生成）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedHtml(String);

impl TrustedHtml {
    /// 经 `kejian_notes::sanitize::markdown_to_safe_html` 白名单渲染的安全 HTML。
    pub fn from_sanitized_markdown(md: &str, title: &str) -> Self {
        Self(kejian_notes::sanitize::markdown_to_safe_html(md, title))
    }

    /// 经 `kejian_notes::sanitize::note_to_safe_html` 按格式（DocxXML / Markdown）渲染的安全 HTML。
    pub fn from_sanitized_note(
        body: &str,
        title: &str,
        format: kejian_core::NoteFormat,
    ) -> Self {
        Self(kejian_notes::sanitize::note_to_safe_html(body, title, format))
    }

    #[allow(dead_code)]
    pub(crate) fn from_escaped_builder(inner: String) -> Self {
        Self(inner)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

/// 已转义、可安全写入响应的 HTML 字符串。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Html(pub String);

impl Html {
    pub fn new() -> Self {
        Self(String::new())
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self(String::with_capacity(cap))
    }

    pub fn text(s: &str) -> Self {
        Self(esc(s))
    }

    pub fn push_text(&mut self, s: &str) -> &mut Self {
        self.0.push_str(&esc(s));
        self
    }

    pub fn push_trusted(&mut self, trusted: &TrustedHtml) -> &mut Self {
        self.0.push_str(trusted.as_str());
        self
    }

    pub fn push_html(&mut self, child: &Html) -> &mut Self {
        self.0.push_str(&child.0);
        self
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    pub fn into_trusted(self) -> TrustedHtml {
        TrustedHtml(self.0)
    }
}

impl IntoResponse for Html {
    fn into_response(self) -> Response {
        let mut resp = self.0.into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        resp.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        resp
    }
}

/// 基础标签包装（属性键值全部自动转义，tag 仅接受内部静态字面量）。
pub fn el(tag: &'static str, attrs: &[(&'static str, &str)], body: &Html) -> Html {
    let mut s = String::with_capacity(body.0.len() + 48);
    s.push('<');
    s.push_str(tag);
    for (k, v) in attrs {
        s.push(' ');
        s.push_str(k);
        s.push_str("=\"");
        s.push_str(&esc(v));
        s.push('"');
    }
    s.push('>');
    s.push_str(&body.0);
    s.push_str("</");
    s.push_str(tag);
    s.push('>');
    Html(s)
}

/// 文本标签包装（内容自动转义）。
pub fn el_text(tag: &'static str, attrs: &[(&'static str, &str)], text: &str) -> Html {
    el(tag, attrs, &Html::text(text))
}

/// 徽章组件。
pub fn badge(label: &str, variant: &str) -> Html {
    let cls = match variant {
        "accent" => "badge badge-accent",
        "ok" => "badge badge-ok",
        "warn" => "badge badge-warn",
        "danger" => "badge badge-danger",
        "info" => "badge badge-info",
        _ => "badge",
    };
    el_text("span", &[("class", cls)], label)
}

/// 卡片组件。
pub fn card(title: &str, subtitle: Option<&str>, right: Option<&Html>, body: &Html) -> Html {
    let mut head_left = String::new();
    head_left.push_str(&el_text("h2", &[("class", "card-title")], title).0);
    if let Some(sub) = subtitle {
        head_left.push_str(&el_text("p", &[("class", "card-subtitle")], sub).0);
    }
    let mut head = format!("<div>{head_left}</div>");
    if let Some(r) = right {
        head.push_str(&r.0);
    }
    let header = el("div", &[("class", "card-header")], &Html(head));
    let mut inner = String::with_capacity(header.0.len() + body.0.len());
    inner.push_str(&header.0);
    inner.push_str(&body.0);
    el("section", &[("class", "card")], &Html(inner))
}

/// 提示横幅。
pub fn alert(msg: &str, variant: &str) -> Html {
    let cls = match variant {
        "warn" => "alert alert-warn",
        "danger" => "alert alert-danger",
        "ok" => "alert alert-ok",
        "info" => "alert alert-info",
        _ => "alert",
    };
    el_text("div", &[("class", cls)], msg)
}

/// 数据表格。
pub fn data_table(headers: &[&str], rows: &[Vec<Html>]) -> Html {
    let mut thead = String::from("<thead><tr>");
    for h in headers {
        thead.push_str(&format!("<th>{}</th>", esc(h)));
    }
    thead.push_str("</tr></thead>");
    let mut tbody = String::from("<tbody>");
    if rows.is_empty() {
        tbody.push_str(&format!(
            "<tr><td colspan=\"{}\" class=\"muted\">暂无数据</td></tr>",
            headers.len().max(1)
        ));
    } else {
        for row in rows {
            tbody.push_str("<tr>");
            for cell in row {
                tbody.push_str("<td>");
                tbody.push_str(&cell.0);
                tbody.push_str("</td>");
            }
            tbody.push_str("</tr>");
        }
    }
    tbody.push_str("</tbody>");
    Html(format!(
        "<div class=\"table-wrap\"><table class=\"data-table\">{thead}{tbody}</table></div>"
    ))
}

/// KPI 指标卡。
pub fn kpi_card(label: &str, value: &str, extra: Option<&str>) -> Html {
    let mut inner = format!(
        "<div class=\"kpi-label\">{}</div><div class=\"kpi-value\">{}</div>",
        esc(label),
        esc(value)
    );
    if let Some(ex) = extra {
        inner.push_str(&format!("<div class=\"muted\">{}</div>", esc(ex)));
    }
    Html(format!("<div class=\"kpi-card\">{inner}</div>"))
}

/// `<option>` 助手。
pub fn select_option(value: &str, label: &str, selected: bool) -> Html {
    if selected {
        Html(format!(
            "<option value=\"{}\" selected>{}</option>",
            esc(value),
            esc(label)
        ))
    } else {
        Html(format!(
            "<option value=\"{}\">{}</option>",
            esc(value),
            esc(label)
        ))
    }
}

/// 隐藏 `<input>`。
pub fn hidden_input(name: &str, value: &str) -> Html {
    Html(format!(
        "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
        esc(name),
        esc(value)
    ))
}

/// 完整 HTML5 文档外壳（零外部资源，仅本地 `/assets/*` 与 `/favicon.svg`）。
pub fn document_shell(title: &str, body: &Html) -> Html {
    Html(format!(
        concat!(
            "<!DOCTYPE html><html lang=\"zh-CN\"><head>",
            "<meta charset=\"utf-8\">",
            "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">",
            "<meta name=\"htmx-config\" content='{{\"allowEval\":false,\"allowScriptTags\":false}}'>",
            "<title>{title}</title>",
            "<link rel=\"icon\" type=\"image/svg+xml\" href=\"/favicon.svg\">",
            "<link rel=\"stylesheet\" href=\"/assets/app.css\">",
            "<script src=\"/assets/htmx.min.js\"></script>",
            "<script src=\"/assets/app.js\" defer></script>",
            "<script src=\"/assets/editor.js\" defer></script>",
            "</head><body>{body}<div id=\"toast-bar\" class=\"toast-bar\"></div></body></html>"
        ),
        title = esc(title),
        body = body.0,
    ))
}

/// 格式化秒数为可读时长 `1h 23m`。
pub fn fmt_duration_secs(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let rem = s % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {rem:02}s")
    } else {
        format!("{rem}s")
    }
}

/// 格式化分钟数为可读时长。
pub fn fmt_duration_mins(mins: i64) -> String {
    let m = mins.max(0);
    let h = m / 60;
    let r = m % 60;
    if h > 0 && r > 0 {
        format!("{h}h {r}m")
    } else if h > 0 {
        format!("{h}h")
    } else {
        format!("{r}m")
    }
}

/// 格式化金额（分 → 元/标准小数）。
pub fn fmt_cost_cents(cost: i64, symbol: &str) -> String {
    let sign = if cost < 0 { "-" } else { "" };
    let abs = cost.unsigned_abs();
    format!("{sign}{symbol}{}.{:02}", abs / 100, abs % 100)
}

/// 模态框辅助（使用原生 `<details>` 无需 JS）。
pub fn modal_details(summary_label: &str, title: &str, body: &Html) -> Html {
    Html(format!(
        "<details class=\"card\"><summary class=\"btn btn-sm\">{}</summary><div class=\"stack-sm\" style=\"margin-top:10px\"><strong>{}</strong>{}</div></details>",
        esc(summary_label),
        esc(title),
        body.0
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_handles_all_special_chars() {
        let raw = r#"<script>alert("x" & 'y')</script>"#;
        let out = esc(raw);
        assert_eq!(
            out,
            "&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;"
        );
    }

    #[test]
    fn safe_href_blocks_dangerous_schemes() {
        assert_eq!(safe_href("javascript:alert(1)"), "#");
        assert_eq!(safe_href("DATA:text/html,x"), "#");
        assert_eq!(safe_href("//evil.example/x"), "#");
        assert_eq!(safe_href("/web/notes"), "/web/notes");
        assert_eq!(safe_href("https://example.com/a?b=1"), "https://example.com/a?b=1");
    }
}
