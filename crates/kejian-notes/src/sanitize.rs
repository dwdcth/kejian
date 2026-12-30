//! Markdown → 安全 HTML（AGENTS.md 第 7 条 XSS/转义红线）。
//!
//! 路线：先用 `fdl_core::markdown::parse_file` 把 Markdown 解析为文档模型
//! （围栏、HTML 块、行内标记都由上游归一化），再按**元素白名单**重新渲染：
//! 只放行段落/标题/列表/加粗斜体删除线下划线/行内与围栏代码/引用/分割线/
//! 链接(http/https/相对)/图片(http/https/相对)/表格。所有文本节点强制
//! HTML 转义；`<script>`/`<style>`/`<iframe>`/raw HTML 块整体剥除；URL 仅
//! 放行 http、https 与无 scheme 的相对地址（拒绝 `javascript:`、`data:`、
//! `vbscript:`、protocol-relative `//`、含控制字符的 URL）。输出永远不会
//! 携带任何 `on*` 事件属性（渲染器根本不生成属性，除白名单 src/href/alt/
//! start/colspan/rowspan）。

use fdl_core::model::{Block, BlockKind, Marks, RichText, Table};
use kejian_core::error::KejianResult;

/// Markdown 渲染为安全 HTML 片段（无 `<html>`/`<body>` 包装）。
/// `title` 仅作 `parse_file` 的文件名（不渲染为标题行）。
pub fn markdown_to_safe_html(md: &str, title: &str) -> String {
    let doc = fdl_core::markdown::parse_file(md, title, None);
    let mut w = HtmlWriter::default();
    w.blocks(&doc.blocks);
    w.out
}

/// 带 `parse` 结果的变体（service 层复用同一文档模型时避免二次解析）。
pub fn document_to_safe_html(doc: &fdl_core::model::Document) -> String {
    let mut w = HtmlWriter::default();
    w.blocks(&doc.blocks);
    w.out
}

/// 按笔记格式（DocxXML 或 Markdown）渲染白名单安全 HTML。
pub fn note_to_safe_html(
    body: &str,
    title: &str,
    format: kejian_core::enums::NoteFormat,
) -> String {
    let doc = crate::engine::parse_note_document(body, title, format);
    document_to_safe_html(&doc)
}

/// 输出安全等级自检（测试与 CI 断言用）：结构化校验输出 HTML——
/// 每个标签名与属性名必须在白名单内（因而绝不可能出现 `on*` 事件属性），
/// 每个 `href`/`src` 属性值必须通过 [`safe_url`]。文本节点（已转义，
/// 不含 `<`）中的任意字样不受影响，不做脆弱的子串黑名单。
pub fn assert_no_active_payload(html: &str) -> KejianResult<()> {
    use kejian_core::error::KejianError;
    const ALLOWED_TAGS: [&str; 24] = [
        "p", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li", "pre", "code", "blockquote",
        "hr", "img", "a", "strong", "em", "del", "u", "table", "thead", "tbody", "tr",
    ];
    const ALLOWED_TAGS2: [&str; 3] = ["th", "td", "caption"];
    const ALLOWED_ATTRS: [&str; 8] = [
        "class", "rel", "href", "src", "alt", "width", "colspan", "rowspan",
    ];

    let bad = |msg: String| -> KejianResult<()> {
        Err(KejianError::Internal(format!("sanitize 自检失败：{msg}")))
    };
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        rest = &rest[i..];
        if let Some(r) = rest.strip_prefix("</") {
            let Some(j) = r.find('>') else { return bad("未闭合的结束标签".into()) };
            let name = r[..j].trim().to_ascii_lowercase();
            if !ALLOWED_TAGS.contains(&name.as_str()) && !ALLOWED_TAGS2.contains(&name.as_str()) {
                return bad(format!("非法结束标签 </{name}>"));
            }
            rest = &r[j + 1..];
            continue;
        }
        let Some(j) = rest.find('>') else { return bad("未闭合的开始标签".into()) };
        let inner = &rest[1..j];
        rest = &rest[j + 1..];
        // 标签名
        let name_end = inner
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(inner.len());
        let name = inner[..name_end].to_ascii_lowercase();
        if !ALLOWED_TAGS.contains(&name.as_str()) && !ALLOWED_TAGS2.contains(&name.as_str()) {
            return bad(format!("非法标签 <{name}>"));
        }
        // 属性：`name="value"`（值内的 `"` 已被 esc 成 `&quot;`，故可安全切分）
        let mut attrs = inner[name_end..].trim();
        while !attrs.is_empty() {
            let Some(eq) = attrs.find("=\"") else {
                return bad(format!("非法属性形态于 <{name}>：{attrs}"));
            };
            let attr = attrs[..eq].trim().to_ascii_lowercase();
            // 显式拒绝全部 `on*` 事件属性（即便未来有人误加进白名单也不放行）。
            if attr.starts_with("on") || !ALLOWED_ATTRS.contains(&attr.as_str()) {
                return bad(format!("非法属性 {attr} 于 <{name}>"));
            }
            let after = &attrs[eq + 2..];
            let Some(endq) = after.find('"') else {
                return bad(format!("属性 {attr} 未闭合引号"));
            };
            let value = &after[..endq];
            if attr == "href" || attr == "src" {
                // 反转义实体后按 safe_url 复验（esc 只转 & < > " '）。
                let decoded = value
                    .replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&#39;", "'");
                if safe_url(&decoded).is_none() {
                    return bad(format!("危险 URL 属性 {attr}=\"{value}\""));
                }
            }
            if attr == "width" && !is_safe_img_width(value) {
                return bad(format!("非法 width 属性值 \"{value}\""));
            }
            attrs = after[endq + 1..].trim();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// URL 白名单
// ---------------------------------------------------------------------------

fn is_safe_img_width(raw: &str) -> bool {
    let s = raw.trim();
    if let Some(pct) = s.strip_suffix('%') {
        return pct.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v));
    }
    s.parse::<u32>().is_ok_and(|v| (1..=4096).contains(&v))
}

/// URL 白名单校验：http/https 显式 scheme，或无 scheme 的相对地址。
/// 拒绝：空、超长（>2048）、含控制字符、`//` 开头（protocol-relative）、
/// 其它一切 scheme（javascript:/data:/vbscript:/file: …）。
fn safe_url(raw: &str) -> Option<String> {
    let u = raw.trim();
    if u.is_empty() || u.len() > 2048 || u.chars().any(char::is_control) {
        return None;
    }
    if let Some((scheme, _)) = u.split_once(':') {
        let looks_like_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c));
        if looks_like_scheme {
            return matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
                .then(|| u.to_string());
        }
    }
    if u.starts_with("//") {
        return None;
    }
    Some(u.to_string())
}

/// HTML 文本节点转义（含属性值安全：`"` 与 `'` 一并转义）。
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// ---------------------------------------------------------------------------
// 渲染器
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HtmlWriter {
    out: String,
}

impl HtmlWriter {
    fn push(&mut self, s: &str) {
        self.out.push_str(s);
    }

    /// 转义文本：`\u{fffc}`（行内对象占位符，公式源码已在 inline 分支展开）
    /// 丢弃，其余字符实体转义。
    fn text(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                '&' => self.out.push_str("&amp;"),
                '<' => self.out.push_str("&lt;"),
                '>' => self.out.push_str("&gt;"),
                '"' => self.out.push_str("&quot;"),
                '\'' => self.out.push_str("&#39;"),
                '\u{fffc}' => {}
                c => self.out.push(c),
            }
        }
    }

    /// 块序列：连续的同族列表块合并为一个 `<ul>`/`<ol>`。
    fn blocks(&mut self, blocks: &[Block]) {
        let mut i = 0;
        while i < blocks.len() {
            // 按族分组：连续 Ordered 合成 `<ol>`；连续 Bullet/Todo 合成
            // `<ul>`（族切换/非列表块即断开新组）。原实现漏了 Ordered 入口
            // 且把 Todo 与 Ordered 混组，有序列表会掉成 `<ul>` 或逐项断组。
            let ordered_family = matches!(&blocks[i].kind, BlockKind::Ordered { .. });
            let bullet_family = matches!(&blocks[i].kind, BlockKind::Bullet | BlockKind::Todo { .. });
            if ordered_family || bullet_family {
                let mut items: Vec<&Block> = Vec::new();
                while i < blocks.len()
                    && if ordered_family {
                        matches!(&blocks[i].kind, BlockKind::Ordered { .. })
                    } else {
                        matches!(&blocks[i].kind, BlockKind::Bullet | BlockKind::Todo { .. })
                    }
                {
                    items.push(&blocks[i]);
                    i += 1;
                }
                if ordered_family {
                    self.push("<ol>");
                } else {
                    self.push("<ul>");
                }
                for b in items {
                    match &b.kind {
                        BlockKind::Todo { done } => {
                            if *done {
                                self.push("<li class=\"kejian-done\">");
                            } else {
                                self.push("<li class=\"kejian-task\">");
                            }
                        }
                        _ => self.push("<li>"),
                    }
                    if !b.text.is_empty() {
                        self.inline(&b.text);
                    }
                    if !b.children.is_empty() {
                        self.blocks(&b.children);
                    }
                    self.push("</li>");
                }
                if ordered_family {
                    self.push("</ol>");
                } else {
                    self.push("</ul>");
                }
            } else {
                self.block(&blocks[i]);
                i += 1;
            }
        }
    }

    fn block(&mut self, b: &Block) {
        match &b.kind {
            BlockKind::Text => {
                if b.text.is_empty() && b.children.is_empty() {
                    return; // 空段落
                }
                self.push("<p>");
                self.inline(&b.text);
                self.children(b);
                self.push("</p>");
            }
            BlockKind::Heading { level, .. } => {
                let level = (*level).clamp(1, 6);
                self.push(&format!("<h{level}>"));
                self.inline(&b.text);
                self.children(b);
                self.push(&format!("</h{level}>"));
            }
            BlockKind::Bullet | BlockKind::Ordered { .. } | BlockKind::Todo { .. } => {
                // blocks() 已合并处理；防御性兜底。
                self.push("<ul><li>");
                self.inline(&b.text);
                self.children(b);
                self.push("</li></ul>");
            }
            BlockKind::Code { raw, .. } => {
                if *raw {
                    return; // raw HTML 块（<div>/<script> 源码）：整体剥除
                }
                self.push("<pre><code>");
                self.text(&b.text.text);
                self.push("</code></pre>");
            }
            BlockKind::Quote => {
                self.push("<blockquote>");
                self.inline(&b.text);
                self.children(b);
                self.push("</blockquote>");
            }
            BlockKind::Callout { .. } => {
                self.push("<blockquote class=\"kejian-callout\">");
                self.inline(&b.text);
                self.children(b);
                self.push("</blockquote>");
            }
            BlockKind::Divider => self.push("<hr>"),
            BlockKind::Image {
                src,
                caption,
                width,
                ..
            } => {
                let Some(url) = safe_url(src) else {
                    return; // 非白名单图片源：剥除
                };
                let alt = caption.clone().unwrap_or_default();
                let w_attr = width
                    .filter(|w| w.is_finite() && *w >= 1.0)
                    .map(|w| format!(" width=\"{}\"", w.clamp(80.0, 1600.0).round() as u32))
                    .unwrap_or_default();
                self.push(&format!(
                    "<img src=\"{}\" alt=\"{}\"{w_attr}>",
                    esc(&url),
                    esc(&alt)
                ));
            }
            BlockKind::Table(t) => self.table(t),
            // 容器：无包装，顺序渲染内容。
            BlockKind::Grid | BlockKind::Column { .. } => self.children(b),
            BlockKind::Countdown(c) => {
                self.push("<p>");
                let label = if !c.date.trim().is_empty() {
                    format!("倒计时 · 目标日期 {}", c.date.trim())
                } else if c.duration > 0.0 {
                    format!("倒计时 · {} 秒", c.duration.round() as u64)
                } else {
                    "倒计时".to_string()
                };
                self.text(&label);
                self.push("</p>");
            }
            BlockKind::Raw { tag, xml } if crate::database::is_inline_db_tag(tag) => {
                if let Some(base) = crate::database::parse_inline_db(xml)
                    && let Some(t) = base.tables.first()
                {
                    let view = t
                        .views
                        .iter()
                        .find(|v| v.kind == fdl_core::table_model::ViewKind::Grid)
                        .or_else(|| t.views.first());
                    self.push("<table>");
                    self.push("<caption>");
                    self.text(&t.name);
                    self.push("</caption>");
                    if let Some(v) = view {
                        let fields = t.visible_fields(v);
                        self.push("<thead><tr>");
                        for f in &fields {
                            self.push("<th>");
                            self.text(&f.name);
                            self.push("</th>");
                        }
                        self.push("</tr></thead><tbody>");
                        let res = fdl_core::table::query::run(&base, t, v);
                        for ri in res.records {
                            let rec = &t.records[ri];
                            self.push("<tr>");
                            for f in &fields {
                                let cell = fdl_core::table::field::display_in(&base, f, rec.get(f.id));
                                self.push("<td>");
                                self.text(&cell);
                                self.push("</td>");
                            }
                            self.push("</tr>");
                        }
                        self.push("</tbody>");
                    }
                    self.push("</table>");
                }
            }
            BlockKind::Raw { tag, .. } if crate::database::is_inline_toc_tag(tag) => {}
            // 不放行的块：自包含 HTML widget、嵌入、画板、数据表、
            // 文件附件、子页面列表、未知 Raw 元素——全部剥除（红线：宁可
            // 少显示，绝不放行未过滤标记）。
            BlockKind::Html(_)
            | BlockKind::Embed { .. }
            | BlockKind::Board(_)
            | BlockKind::DataTable(_)
            | BlockKind::File(_)
            | BlockKind::SubPageList
            | BlockKind::Raw { .. } => {}
        }
    }

    fn children(&mut self, b: &Block) {
        if !b.children.is_empty() {
            self.blocks(&b.children);
        }
    }

    fn table(&mut self, t: &Table) {
        self.push("<table>");
        if let Some(c) = &t.caption {
            self.push("<caption>");
            self.text(c);
            self.push("</caption>");
        }
        let mut in_tbody = false;
        for (ri, row) in t.rows.iter().enumerate() {
            if ri == 0 && t.header_rows > 0 {
                self.push("<thead>");
            } else if ri == t.header_rows {
                self.push("<tbody>");
                in_tbody = true;
            }
            self.push("<tr>");
            for cell in row {
                if cell.is_covered() {
                    continue; // 合并单元格覆盖的槽位
                }
                let tag = if ri < t.header_rows { "th" } else { "td" };
                self.push(&format!(
                    "<{tag} colspan=\"{}\" rowspan=\"{}\">",
                    cell.colspan.max(1),
                    cell.rowspan.max(1)
                ));
                if !cell.blocks.is_empty() {
                    self.blocks(&cell.blocks);
                }
                self.push(&format!("</{tag}>"));
            }
            self.push("</tr>");
            if t.header_rows > 0 && ri + 1 == t.header_rows {
                self.push("</thead>");
            }
        }
        if in_tbody {
            self.push("</tbody>");
        }
        self.push("</table>");
    }

    /// 行内内容：code > link > 加粗/斜体/删除线/下划线嵌套；行内对象
    /// （公式）展开为转义后的 LaTeX 源码，其余（按钮/文件/文档链接视图）
    /// 剥为空。
    fn inline(&mut self, t: &RichText) {
        for (range, marks) in t.spans() {
            let text = &t.text[range];
            if marks.inline.is_some() && text.chars().all(|c| c == '\u{fffc}') {
                if let Some(src) = marks.inline.as_ref().and_then(|i| i.equation()) {
                    self.push("<code class=\"kejian-math\">");
                    self.text(src);
                    self.push("</code>");
                }
                continue;
            }
            if marks.code {
                self.push("<code>");
                self.text(text);
                self.push("</code>");
                continue;
            }
            self.styled_text(text, marks);
        }
    }

    fn styled_text(&mut self, text: &str, marks: &Marks) {
        let mut open = String::new();
        let mut close = String::new();
        if let Some(href) = marks.link.as_deref().and_then(safe_url) {
            open.push_str(&format!("<a href=\"{}\" rel=\"noopener\">", esc(&href)));
            close.insert_str(0, "</a>");
        }
        if marks.bold {
            open.push_str("<strong>");
            close.insert_str(0, "</strong>");
        }
        if marks.italic {
            open.push_str("<em>");
            close.insert_str(0, "</em>");
        }
        if marks.strike {
            open.push_str("<del>");
            close.insert_str(0, "</del>");
        }
        if marks.underline {
            open.push_str("<u>");
            close.insert_str(0, "</u>");
        }
        self.push(&open);
        self.text(text);
        self.push(&close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_whitelist_render() {
        let html = markdown_to_safe_html("# 标题\n\n**粗** *斜* `码`\n\n> 引用\n\n- a\n- b\n", "t");
        assert!(html.contains("<h1>"));
        assert!(html.contains("<strong>"));
        assert!(html.contains("<em>"));
        assert!(html.contains("<code>"));
        assert!(html.contains("<blockquote>"));
        assert!(html.contains("<ul>"));
        assert!(html.contains("<li>a</li>"));
    }

    #[test]
    fn links_allowed_schemes() {
        let html = markdown_to_safe_html("[ok](https://e.com) [rel](./x.html) [frag](#s)", "t");
        assert!(html.contains("https://e.com"));
        assert!(html.contains("./x.html"));
        assert!(html.contains("#s"));
    }

    #[test]
    fn script_block_is_stripped() {
        let html = markdown_to_safe_html("前\n\n<script>alert(1)</script>\n\n后", "t");
        assert_no_active_payload(&html).unwrap();
        assert!(!html.contains("<script"));
    }

    #[test]
    fn javascript_link_is_neutralized() {
        let html = markdown_to_safe_html("[x](javascript:alert(1))", "t");
        assert_no_active_payload(&html).unwrap();
        assert!(!html.contains("<a "));
    }

    #[test]
    fn data_url_is_neutralized() {
        let html = markdown_to_safe_html("<a href=\"data:text/html,<script>\">d</a>", "t");
        assert_no_active_payload(&html).unwrap();
    }

    #[test]
    fn img_onerror_is_neutralized() {
        let html = markdown_to_safe_html("<img onerror=alert(1) src=x>", "t");
        assert_no_active_payload(&html).unwrap();
        assert!(!html.contains("<img onerror"));
        assert!(!html.contains("onerror=\""));
    }

    #[test]
    fn iframe_and_style_stripped() {
        let html = markdown_to_safe_html("<iframe src=\"https://e.com\"></iframe>\n\n<style>body{}</style>", "t");
        assert_no_active_payload(&html).unwrap();
    }

    #[test]
    fn fenced_code_is_escaped_not_executed() {
        let html = markdown_to_safe_html("```\n<script>alert(1)</script>\n```", "t");
        assert!(html.contains("&lt;script&gt;"));
        assert_no_active_payload(&html).unwrap();
    }

    #[test]
    fn image_http_ok_relative_ok() {
        let html = markdown_to_safe_html("![a](https://e.com/x.png) ![b](pic/y.png)", "t");
        assert!(html.contains("https://e.com/x.png"));
        assert!(html.contains("pic/y.png"));
    }

    #[test]
    fn safe_url_rules() {
        assert!(safe_url("https://a.b").is_some());
        assert!(safe_url("http://a.b/c?d=1").is_some());
        assert!(safe_url("./rel.md").is_some());
        assert!(safe_url("#anchor").is_some());
        assert!(safe_url("javascript:alert(1)").is_none());
        assert!(safe_url("JaVaScRiPt:alert(1)").is_none());
        assert!(safe_url("data:text/html,x").is_none());
        assert!(safe_url("vbscript:x").is_none());
        assert!(safe_url("file:///etc/passwd").is_none());
        assert!(safe_url("//evil.com").is_none());
        assert!(safe_url("java\nscript:x").is_none());
        assert!(safe_url("a/b:c").is_some()); // 无合法 scheme 形态：按相对处理
    }
}
