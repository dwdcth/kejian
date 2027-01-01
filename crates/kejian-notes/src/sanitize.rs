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

use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use fdl_core::model::{Block, BlockKind, Marks, RichText, Table};
use kejian_core::error::KejianResult;

/// Markdown 渲染为安全 HTML 片段（无 `<html>`/`<body>` 包装）。
/// `title` 仅作 `parse_file` 的文件名（不渲染为标题行）。
pub fn markdown_to_safe_html(md: &str, title: &str) -> String {
    render_markdown_safe_themed(md, title, false)
}

/// 按明/暗主题将 Markdown 渲染为安全 HTML 片段。
pub fn render_markdown_safe_themed(md: &str, title: &str, dark: bool) -> String {
    let doc = fdl_core::markdown::parse_file(md, title, None);
    document_to_safe_html_themed(&doc, dark)
}

/// 带 `parse` 结果的变体（service 层复用同一文档模型时避免二次解析）。
pub fn document_to_safe_html(doc: &fdl_core::model::Document) -> String {
    document_to_safe_html_themed(doc, false)
}

/// 按明/暗主题将文档模型渲染为安全 HTML 片段（使图表按主题配色输出）。
pub fn document_to_safe_html_themed(doc: &fdl_core::model::Document, dark: bool) -> String {
    let mut w = HtmlWriter {
        dark,
        ..Default::default()
    };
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
    const ALLOWED_TAGS: [&str; 28] = [
        "p", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li", "pre", "code", "blockquote",
        "hr", "img", "a", "strong", "em", "del", "u", "table", "thead", "tbody", "tr", "span",
        "div", "figure", "figcaption",
    ];
    const ALLOWED_TAGS2: [&str; 3] = ["th", "td", "caption"];
    const ALLOWED_ATTRS: [&str; 10] = [
        "class", "rel", "href", "src", "alt", "width", "colspan", "rowspan", "data-lang",
        "data-diagram",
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
                // 单遍反转义 XML/HTML 实体后复验（防 `&amp;` 先替换引起双重解码）
                let decoded = decode_xml_entities(value);
                let allowed = if attr == "src" && name == "img" {
                    safe_url(&decoded).is_some() || is_safe_svg_data_uri(&decoded)
                } else {
                    safe_url(&decoded).is_some()
                };
                if !allowed {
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

/// 单遍解码常见 XML/HTML 字符实体（含十进制 `&#NN;` 与十六进制 `&#xHH;`），避免双重解码。
fn decode_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';')
            && semi <= 12
        {
            let ent = &after[..semi];
            let decoded = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// 剥除 XML 注释 `<!-- ... -->` 防止注释拆分标签绕过。
fn strip_xml_comments(s: &str) -> String {
    if !s.contains("<!--") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 4..].find("-->") {
            rest = &rest[start + 4 + end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// URL 白名单校验：http/https 显式 scheme，或无 scheme 的相对地址。
/// 拒绝：空、超长（>2048）、含控制字符、`//` / `/\` / `\/` / `\` 开头、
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
    if u.starts_with("//") || u.starts_with("/\\") || u.starts_with("\\/") || u.starts_with('\\') {
        return None;
    }
    Some(u.to_string())
}

fn check_svg_text_safe(svg: &str) -> bool {
    let lower = svg.to_ascii_lowercase();
    if !lower.contains("<svg") {
        return false;
    }
    for bad in [
        "<script",
        ":script",
        "<foreignobject",
        ":foreignobject",
        "<iframe",
        ":iframe",
        "<object",
        ":object",
        "<embed",
        ":embed",
        "<animate",
        ":animate",
        "<handler",
        ":handler",
        "javascript:",
        "vbscript:",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    // 禁止 `<set ...>`（需后接空白、`/` 或 `>` 避免误杀含 set 字样的文本）
    let b = lower.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'<' {
            let tail = &lower[i + 1..];
            let local = if let Some(col) = tail.find(':')
                && col <= 16
                && tail[..col].chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                &tail[col + 1..]
            } else {
                tail
            };
            if let Some(after_set) = local.strip_prefix("set")
                && after_set
                    .as_bytes()
                    .first()
                    .is_some_and(|c| c.is_ascii_whitespace() || *c == b'/' || *c == b'>')
            {
                return false;
            }
        }
    }
    // 禁止 `<style>` 中外链/动态表达式
    let mut style_rest = lower.as_str();
    while let Some(st) = style_rest.find("<style") {
        let after = &style_rest[st..];
        let end = after.find("</style>").unwrap_or(after.len());
        let body = &after[..end];
        if body.contains("url(")
            || body.contains("@import")
            || body.contains("expression(")
            || body.contains("behavior:")
            || body.contains("javascript:")
        {
            return false;
        }
        style_rest = if end < after.len() {
            &after[end + 8..]
        } else {
            ""
        };
    }
    // 禁止任何 `on* =` 事件属性（兼容空白/换行与 `/` 分隔，无尾部漏检）
    for i in 0..b.len() {
        if (b[i].is_ascii_whitespace() || b[i] == b'/')
            && i + 3 < b.len()
            && b[i + 1] == b'o'
            && b[i + 2] == b'n'
        {
            let mut j = i + 3;
            while j < b.len() && b[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > i + 3 {
                let mut k = j;
                while k < b.len() && b[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < b.len() && b[k] == b'=' {
                    return false;
                }
            }
        }
    }
    // 校验所有 `href=` / `xlink:href=`：仅放行页内锚点 `#...`，禁止外链与嵌套 `data:`/`javascript:`
    let mut attr_rest = lower.as_str();
    while let Some(hpos) = attr_rest.find("href") {
        let prev_ok = hpos == 0
            || attr_rest.as_bytes()[hpos - 1].is_ascii_whitespace()
            || attr_rest.as_bytes()[hpos - 1] == b':';
        let after_h = &attr_rest[hpos + 4..];
        if prev_ok {
            let trimmed_eq = after_h.trim_start();
            if let Some(after_eq) = trimmed_eq.strip_prefix('=') {
                let after_ws = after_eq.trim_start();
                let val_opt = if let Some(q) = after_ws.strip_prefix('"') {
                    q.find('"').map(|e| &q[..e])
                } else if let Some(q) = after_ws.strip_prefix('\'') {
                    q.find('\'').map(|e| &q[..e])
                } else {
                    None
                };
                if let Some(val) = val_opt {
                    let vt = val.trim();
                    if !vt.is_empty() && !vt.starts_with('#') {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
        attr_rest = after_h;
    }
    true
}

/// 校验受信任的 SVG Data URI（供纯 Rust 渲染的公式/图表/五线谱嵌入 `<img>`）。
///
/// 双视图检测（原始文本 + 去注释与实体解码文本），严禁脚本、事件处理器、
/// `<foreignObject>`、`animate`/`set`/`iframe`、`<style>` 外链或非锚点 `href`。
pub fn is_safe_svg_data_uri(raw: &str) -> bool {
    const PREFIX: &str = "data:image/svg+xml;base64,";
    let Some(b64) = raw.strip_prefix(PREFIX) else {
        return false;
    };
    if b64.is_empty() || b64.len() > 2 * 1024 * 1024 {
        return false;
    }
    if !b64
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
    {
        return false;
    }
    let Ok(bytes) = B64_STD.decode(b64) else {
        return false;
    };
    let Ok(svg) = std::str::from_utf8(&bytes) else {
        return false;
    };
    if !check_svg_text_safe(svg) {
        return false;
    }
    let unescaped = decode_xml_entities(&strip_xml_comments(svg));
    if unescaped != svg && !check_svg_text_safe(&unescaped) {
        return false;
    }
    true
}

/// 将受信任的 SVG 编码为 `data:image/svg+xml;base64,...`（内部经 [`is_safe_svg_data_uri`] 校验）。
pub fn svg_to_safe_data_uri(svg: &str) -> Option<String> {
    let uri = format!("data:image/svg+xml;base64,{}", B64_STD.encode(svg.as_bytes()));
    is_safe_svg_data_uri(&uri).then_some(uri)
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
    dark: bool,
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
                if b.align == fdl_core::model::Align::Center
                    && b.text.text == "\u{fffc}"
                    && b.text.runs.len() == 1
                    && let Some(src) = b.text.runs[0]
                        .marks
                        .inline
                        .as_ref()
                        .and_then(|i| i.equation())
                {
                    if let Ok(math) = crate::math_render::render_latex_svg(src, true, 16.0, [24, 24, 27])
                        && let Some(uri) = svg_to_safe_data_uri(&math.svg)
                    {
                        self.push(&format!(
                            "<div class=\"kejian-math-display\"><img class=\"kejian-math-img\" src=\"{uri}\" alt=\"{}\"></div>",
                            esc(src)
                        ));
                    } else {
                        self.push("<div class=\"kejian-math-display\"><code class=\"kejian-math\">");
                        self.text(src);
                        self.push("</code></div>");
                    }
                    self.children(b);
                    return;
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
            BlockKind::Code { raw, lang, .. } => {
                if *raw {
                    return; // raw HTML 块（<div>/<script> 源码）：整体剥除
                }
                if let Some(kind) = crate::diagram_render::detect_diagram_kind(lang) {
                    match crate::diagram_render::render_diagram_svg(kind, &b.text.text, self.dark, 780.0) {
                        Ok(diag) => {
                            if let Some(uri) = svg_to_safe_data_uri(&diag.svg) {
                                let slug = crate::diagram_render::diagram_kind_slug(kind);
                                let lbl = crate::diagram_render::diagram_kind_label(kind);
                                self.push(&format!(
                                    "<figure class=\"kejian-diagram\" data-diagram=\"{slug}\"><img class=\"kejian-diagram-img\" src=\"{uri}\" alt=\"{}\"></figure>",
                                    esc(lbl)
                                ));
                                return;
                            }
                        }
                        Err(err) => {
                            self.push(&format!(
                                "<pre class=\"kejian-code\" data-lang=\"{}\"><code class=\"hl-code\">",
                                esc(lang)
                            ));
                            self.push(&crate::code_highlight::highlight_code_to_safe_html(&b.text.text, lang));
                            self.push("</code></pre>");
                            self.push("<p class=\"kejian-diagram-err\">");
                            self.text(&err);
                            self.push("</p>");
                            return;
                        }
                    }
                }
                let resolved =
                    crate::code_highlight::resolve_effective_code_lang(lang, &b.text.text);
                self.push(&format!(
                    "<pre class=\"kejian-code\" data-lang=\"{}\"><code class=\"hl-code\">",
                    esc(if resolved.lang.is_empty() {
                        lang.as_str()
                    } else {
                        resolved.lang.as_str()
                    })
                ));
                self.push(&crate::code_highlight::highlight_code_to_safe_html(
                    &b.text.text,
                    &resolved.lang,
                ));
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
                    if let Ok(math) = crate::math_render::render_latex_svg(src, false, 14.0, [24, 24, 27])
                        && let Some(uri) = svg_to_safe_data_uri(&math.svg)
                    {
                        self.push(&format!(
                            "<span class=\"kejian-math-inline\"><img class=\"kejian-math-img\" src=\"{uri}\" alt=\"{}\"></span>",
                            esc(src)
                        ));
                    } else {
                        self.push("<code class=\"kejian-math\">");
                        self.text(src);
                        self.push("</code>");
                    }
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
        if text.contains("![") {
            let imgs = crate::image_store::find_inline_markdown_images(text);
            if imgs.is_empty() {
                self.text(text);
            } else {
                let mut cursor = 0usize;
                for img in imgs {
                    if img.byte_start > cursor {
                        self.text(&text[cursor..img.byte_start]);
                    }
                    if let Some(url) = safe_url(img.url) {
                        let w_attr = img
                            .width_hint
                            .filter(|w| w.is_finite() && *w >= 1.0)
                            .map(|w| {
                                format!(" width=\"{}\"", w.clamp(24.0, 1600.0).round() as u32)
                            })
                            .unwrap_or_default();
                        self.push(&format!(
                            "<img class=\"kejian-inline-img\" src=\"{}\" alt=\"{}\"{w_attr}>",
                            esc(&url),
                            esc(img.alt)
                        ));
                    } else if !img.alt.is_empty() {
                        self.text(img.alt);
                    }
                    cursor = img.byte_end;
                }
                if cursor < text.len() {
                    self.text(&text[cursor..]);
                }
            }
        } else {
            self.text(text);
        }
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
        assert!(safe_url("/\\evil.com").is_none());
        assert!(safe_url("\\/evil.com").is_none());
        assert!(safe_url("\\\\evil.com").is_none());
        assert!(safe_url("HTTPS://example.com").is_some());
        assert!(safe_url("a+b.c-d:x").is_none());
        assert!(safe_url("java\nscript:x").is_none());
        assert!(safe_url("a/b:c").is_some()); // 无合法 scheme 形态：按相对处理
    }

    #[test]
    fn img_width_and_svg_data_uri_defense_in_depth() {
        assert!(!is_safe_img_width("0"));
        assert!(is_safe_img_width("50%"));
        assert!(!is_safe_img_width("99999"));
        assert!(!is_safe_img_width("12px"));

        assert!(svg_to_safe_data_uri(r#"<svg><a xlink:href="&#106;avascript:alert(1)"/></svg>"#).is_none());
        assert!(svg_to_safe_data_uri(r#"<svg><set attributeName="href" to="&#106;avascript:x"/></svg>"#).is_none());
        assert!(svg_to_safe_data_uri(r#"<svg:svg><svg:script>alert(1)</svg:script></svg:svg>"#).is_none());
        assert!(svg_to_safe_data_uri("<svg onload\n=\"alert(1)\"></svg>").is_none());
        assert!(svg_to_safe_data_uri("<svg><style>text{background:url(https://evil.x)}</style></svg>").is_none());
        assert!(svg_to_safe_data_uri("<svg><image href=\"data:image/svg+xml;base64,PHN2Zz4=\"/></svg>").is_none());
        assert!(svg_to_safe_data_uri("<svg><a xlink:href=\"#ok\">ok</a></svg>").is_some());
        assert!(!is_safe_svg_data_uri(&format!(
            "data:image/svg+xml;base64,{}",
            "A".repeat(2 * 1024 * 1024 + 4)
        )));
        assert!(!is_safe_svg_data_uri("data:image/svg+xml,%3Csvg%3E%3C/svg%3E"));
        assert!(assert_no_active_payload("<a href=\"/\\evil.com\">x</a>").is_err());
        assert!(assert_no_active_payload("<img src=\"x\" alt=\"a&amp;lt;b\">").is_ok());
    }

    #[test]
    fn highlighted_code_math_mermaid_and_abc_pass_sanitizer() {
        let md = "```rust\npub enum AiError { Missing }\n```\n\n\
                  行内公式 $E = mc^2$ 测试\n\n\
                  $$\n\\frac{a+b}{2}\n$$\n\n\
                  ```mermaid\nflowchart LR\n  A[开始] --> B[结束]\n```\n\n\
                  ```abc\nX:1\nM:4/4\nL:1/4\nK:C\nC D E F |\n```\n";
        let html = markdown_to_safe_html(md, "rich");
        assert_no_active_payload(&html).expect("safe rich html");
        assert!(html.contains("hl-kw"), "code highlight missing");
        assert!(html.contains("data-diagram=\"mermaid\""), "mermaid figure missing");
        assert!(html.contains("data-diagram=\"abc\""), "abc staff figure missing");
        assert!(html.contains("data:image/svg+xml;base64,"), "svg data uri missing");

        // 独立单行 `$...$`（左对齐）必须输出行内公式；`$$...$$`（居中）必须输出块级公式
        let inline_only = markdown_to_safe_html(r"$\sum_{i=1}^n x_i^2$", "inline");
        assert!(
            inline_only.contains("kejian-math-inline"),
            "lone single-dollar equation must render inline, got: {inline_only}"
        );
        assert!(
            !inline_only.contains("kejian-math-display"),
            "lone single-dollar equation must not render as display block: {inline_only}"
        );
        let display_only = markdown_to_safe_html("$$\n\\sum_{i=1}^n x_i^2\n$$", "display");
        assert!(
            display_only.contains("kejian-math-display"),
            "$$ display equation must render as display block, got: {display_only}"
        );

        // 严格拒绝非 SVG 或含脚本的 data URI
        assert!(!is_safe_svg_data_uri("data:text/html;base64,PHNjcmlwdD48L3NjcmlwdD4="));
        assert!(svg_to_safe_data_uri("<svg><script>alert(1)</script></svg>").is_none());
        assert!(svg_to_safe_data_uri("<svg onload=\"x\"></svg>").is_none());
        assert!(svg_to_safe_data_uri("<svg><foreignObject/></svg>").is_none());
        assert!(assert_no_active_payload("<a href=\"data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=\">x</a>").is_err());
    }

    #[test]
    fn inline_markdown_images_render_safely_and_skip_code_spans() {
        let md = "![](/storage/local/org1/notes/a.webp)[https://example.com/u/demo](https://example.com/u/demo)\n\n\
                  危险 ![bad](javascript:alert(1)) 行内\n\n\
                  代码 `![a](/storage/local/org1/notes/a.webp)` 原样保留\n";
        let html = markdown_to_safe_html(md, "inline-img");
        assert_no_active_payload(&html).expect("safe inline image html");
        assert!(
            html.contains("<img class=\"kejian-inline-img\" src=\"/storage/local/org1/notes/a.webp\" alt=\"\">"),
            "missing inline webp img: {html}"
        );
        assert!(html.contains("https://example.com/u/demo"));
        assert!(!html.contains("javascript:alert"));
        assert!(
            html.contains("<code>![a](/storage/local/org1/notes/a.webp)</code>"),
            "code span must not render inline img: {html}"
        );
    }
}
