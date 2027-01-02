//! 基于 `fdl_core::editor::core::Core` 的富文本块编辑器会话层。
//!
//! 职责边界：
//! - 持有 `Core`、D13 行尾锚点旁表（`BlockId -> "^t_..."/"^e_..."`）、
//!   变更版本号 `revision` 以及格式刷 `brush`；
//! - `from_markdown` 在导入时递归剥离非代码块末尾的 D13 锚点（保留样式
//!   `runs`），`to_markdown` 在导出时无损回附锚点并还原 `fdl_core` 对 `_`
//!   的 Markdown 转义（`^t\_<8hex>` → `^t_<8hex>`），保证与 D13 指令解析
//!   完全兼容且不改动 `upstream/`；
//! - 封装块类型转换、行内样式、格式刷、表格增删行列、图片块、`@time`
//!   工时块、斜杠菜单过滤与执行、UTF-8/字素安全光标与选区移动、
//!   撤销/重做及剪贴板操作。

use std::collections::{HashMap, HashSet};

use fdl_core::editor::core::{
    next_grapheme, next_word, prev_grapheme, prev_word, siblings_at, word_at, Brush, Core,
    EditKind, Pos, Selection, MAX_COLUMNS, TITLE,
};
use fdl_core::editor::table_ops::{CellSel, CellSelKind};
pub use fdl_core::model::{Align, Countdown};
use fdl_core::model::{
    Block, BlockId, BlockKind, ColorName, Cover, Document, Marks, RichText, Table, TableCell,
};

use crate::engine;

/// 当前光标所在分栏布局上下文（支持嵌套多栏识别）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridContext {
    pub grid_id: BlockId,
    pub col_id: BlockId,
    pub col_index: usize,
    pub col_count: usize,
    pub nesting_depth: usize,
    pub outermost_grid_id: BlockId,
}

/// 富文本工具栏与斜杠菜单暴露的简化块类型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RichBlockKind {
    Paragraph,
    Heading(u8),
    Bullet,
    Ordered,
    Todo,
    Quote,
    Callout,
    Code(String),
    Divider,
}

/// 斜杠菜单（`/`）支持的命令。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    Paragraph,
    Heading1,
    Heading2,
    Heading3,
    Todo,
    Bullet,
    Ordered,
    Toggle,
    Quote,
    Callout,
    Code,
    Mermaid,
    Graphviz,
    PlantUml,
    Svgbob,
    D2,
    Dbml,
    WaveDrom,
    ECharts,
    VegaLite,
    Chart,
    StaffMusic,
    Equation,
    InlineEquation,
    Database,
    Kanban,
    Table,
    Columns2,
    Columns3,
    Columns4,
    AddColumn,
    Toc,
    Divider,
    Countdown,
    TimeEntry,
    Image,
}

/// 斜杠菜单的一项定义。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashItem {
    pub cmd: SlashCommand,
    pub label: &'static str,
    pub shortcut: &'static str,
    pub keywords: &'static str,
    pub category: &'static str,
}

const SLASH_ITEMS: &[SlashItem] = &[
    SlashItem {
        cmd: SlashCommand::Paragraph,
        label: "正文",
        shortcut: "",
        keywords: "paragraph text p 正文 段落",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Heading1,
        label: "一级标题",
        shortcut: "# ",
        keywords: "h1 heading1 title 标题 一级标题",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Heading2,
        label: "二级标题",
        shortcut: "## ",
        keywords: "h2 heading2 标题 二级标题",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Heading3,
        label: "三级标题",
        shortcut: "### ",
        keywords: "h3 heading3 标题 三级标题",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Todo,
        label: "待办事项",
        shortcut: "[] ",
        keywords: "todo task checkbox check 待办 任务",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Bullet,
        label: "无序列表",
        shortcut: "- ",
        keywords: "bullet ul list 无序 列表",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Ordered,
        label: "有序列表",
        shortcut: "1. ",
        keywords: "ordered ol number list 有序 列表",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Toggle,
        label: "折叠列表",
        shortcut: "▸",
        keywords: "toggle collapse fold 折叠 折叠块",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Quote,
        label: "引用",
        shortcut: "> ",
        keywords: "quote blockquote 引用",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Callout,
        label: "提示框",
        shortcut: "",
        keywords: "callout tip note info 提示",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Code,
        label: "代码块",
        shortcut: "```",
        keywords: "code fence pre 代码 代码块",
        category: "基础块",
    },
    SlashItem {
        cmd: SlashCommand::Database,
        label: "内联数据库",
        shortcut: "/db",
        keywords: "db database notion table 数据库 多维表格 表格视图",
        category: "公式与数据库",
    },
    SlashItem {
        cmd: SlashCommand::Kanban,
        label: "看板数据库",
        shortcut: "/kanban",
        keywords: "kanban board database 看板 看板数据库",
        category: "公式与数据库",
    },
    SlashItem {
        cmd: SlashCommand::Equation,
        label: "块级公式",
        shortcut: "$$",
        keywords: "math latex formula equation 公式 数学 块级公式",
        category: "公式与数据库",
    },
    SlashItem {
        cmd: SlashCommand::InlineEquation,
        label: "行内公式",
        shortcut: "$",
        keywords: "inline math latex formula 行内公式",
        category: "公式与数据库",
    },
    SlashItem {
        cmd: SlashCommand::Mermaid,
        label: "Mermaid 图表",
        shortcut: "mermaid",
        keywords: "mermaid mmd flowchart sequence gantt mindmap 流程图 时序图 甘特图 思维导图 图表",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::Graphviz,
        label: "Graphviz 关系图",
        shortcut: "dot",
        keywords: "dot graphviz digraph 关系图 拓扑图 有向图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::PlantUml,
        label: "PlantUML 图表",
        shortcut: "puml",
        keywords: "plantuml puml uml sequence activity wbs 时序图 活动图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::Svgbob,
        label: "ASCII 矢量图",
        shortcut: "svgbob",
        keywords: "svgbob bob ascii 架构图 字符画 矢量图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::D2,
        label: "D2 架构图",
        shortcut: "d2",
        keywords: "d2 architecture diagram 架构图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::Dbml,
        label: "DBML 数据模型",
        shortcut: "dbml",
        keywords: "dbml er schema table database 数据模型 表结构",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::WaveDrom,
        label: "WaveDrom 波形图",
        shortcut: "wavedrom",
        keywords: "wavedrom wave timing register 波形 时序",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::ECharts,
        label: "ECharts 统计图",
        shortcut: "echarts",
        keywords: "echarts echart bar line pie radar 柱状图 折线图 饼图 雷达图 统计图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::VegaLite,
        label: "Vega-Lite 图表",
        shortcut: "vega-lite",
        keywords: "vega vegalite vl chart 统计图 分组图 散点图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::Chart,
        label: "通用统计图 (32种)",
        shortcut: "chart",
        keywords: "chart charts stats bar line pie gauge heatmap 统计图 仪表盘 热力图",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::StaffMusic,
        label: "五线谱 (ABC)",
        shortcut: "abc",
        keywords: "abc music score staff sheet 五线谱 乐谱 简谱 音符",
        category: "图表与乐谱",
    },
    SlashItem {
        cmd: SlashCommand::Table,
        label: "表格",
        shortcut: "",
        keywords: "table grid 表格",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Columns2,
        label: "两栏分栏",
        shortcut: "",
        keywords: "col columns grid 2col 分栏 两栏",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Columns3,
        label: "三栏分栏",
        shortcut: "3col",
        keywords: "col columns grid 3col 三栏 多栏 分栏",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Columns4,
        label: "四栏分栏",
        shortcut: "4col",
        keywords: "col columns grid 4col 四栏 多栏 分栏",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::AddColumn,
        label: "增加一栏",
        shortcut: "col+",
        keywords: "addcol column col+ 加栏 增加一栏 多栏",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Toc,
        label: "文档目录",
        shortcut: "/toc",
        keywords: "toc contents outline 目录 大纲",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Divider,
        label: "分割线",
        shortcut: "---",
        keywords: "hr divider rule line 分割线 分隔线",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Image,
        label: "图片",
        shortcut: "",
        keywords: "img image picture photo 图片",
        category: "排版与媒体",
    },
    SlashItem {
        cmd: SlashCommand::Countdown,
        label: "倒计时",
        shortcut: "/countdown",
        keywords: "countdown deadline timer 倒计时",
        category: "时间与任务",
    },
    SlashItem {
        cmd: SlashCommand::TimeEntry,
        label: "工时记录",
        shortcut: "@time",
        keywords: "time worklog timer @time 工时",
        category: "时间与任务",
    },
];

/// 按中英文标签、快捷前缀、关键词与拼音大小写不敏感过滤斜杠命令。
pub fn slash_items(query: &str) -> Vec<SlashItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return SLASH_ITEMS.to_vec();
    }
    let is_ascii_alpha = q.chars().all(|c| c.is_ascii_alphabetic());
    SLASH_ITEMS
        .iter()
        .copied()
        .filter(|item| {
            item.label.to_lowercase().contains(&q)
                || item.shortcut.to_lowercase().contains(&q)
                || item.keywords.to_lowercase().contains(&q)
                || (is_ascii_alpha
                    && (fdl_core::spell::matches(item.label, &q)
                        || item
                            .keywords
                            .split_whitespace()
                            .any(|kw| !kw.is_ascii() && fdl_core::spell::matches(kw, &q))))
        })
        .collect()
}

/// 剥离行尾 D13 锚点（与 `directives::strip_anchor` 规则严格一致）：
/// 必须为行尾 `^t_<8hex>` 或 `^e_<8hex>`（小写 hex），且锚点位于行首
/// 或前一个字符为空白。
fn strip_trailing_anchor(s: &str) -> (&str, Option<String>) {
    let t = s.trim_end();
    let b = t.as_bytes();
    let n = b.len();
    if n >= 11
        && b[n - 11] == b'^'
        && (b[n - 10] == b't' || b[n - 10] == b'e')
        && b[n - 9] == b'_'
        && b[n - 8..]
            .iter()
            .all(|&x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
    {
        let before = &t[..n - 11];
        if before.chars().next_back().is_none_or(char::is_whitespace) {
            return (before, Some(t[n - 11..].to_string()));
        }
    }
    (s, None)
}

/// 在围栏代码块之外还原 `fdl_core::markdown::export` 对 `_` 的转义，
/// 仅恢复存在于 `attached` 旁表中的行尾 D13 锚点（`^t\_<8hex>` → `^t_<8hex>`）。
fn unescape_attached_anchors(md: &str, attached: &HashSet<&str>) -> String {
    if attached.is_empty() {
        return md.to_string();
    }
    let outside: HashSet<usize> = crate::fence::lines_outside_fences(md)
        .into_iter()
        .map(|(idx, _)| idx)
        .collect();
    let mut lines: Vec<String> = md.split('\n').map(str::to_string).collect();
    for (idx, line) in lines.iter_mut().enumerate() {
        if !outside.contains(&idx) {
            continue;
        }
        let trimmed = line.trim_end();
        let b = trimmed.as_bytes();
        let n = b.len();
        // `^t\_` + 8 hex = 12 bytes
        if n >= 12
            && b[n - 12] == b'^'
            && (b[n - 11] == b't' || b[n - 11] == b'e')
            && b[n - 10] == b'\\'
            && b[n - 9] == b'_'
            && b[n - 8..]
                .iter()
                .all(|&x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
        {
            let before = &trimmed[..n - 12];
            if !before.chars().next_back().is_none_or(char::is_whitespace) {
                continue;
            }
            let kind = b[n - 11] as char;
            let hex = &trimmed[n - 8..];
            let candidate = format!("^{kind}_{hex}");
            if attached.contains(candidate.as_str()) {
                let tail = &line[trimmed.len()..];
                *line = format!("{before}{candidate}{tail}");
            }
        }
    }
    lines.join("\n")
}

/// 在围栏代码块之外还原 `fdl_core::markdown::export` 对有效 `[[目标]]` 双链的转义
/// （`\[\[...\]\]` → `[[...]]`），避免保存后丢失双链与反向链接扫描。
fn unescape_wikilinks(md: &str) -> String {
    if !md.contains(r"\[\[") {
        return md.to_string();
    }
    let outside: HashSet<usize> = crate::fence::lines_outside_fences(md)
        .into_iter()
        .map(|(idx, _)| idx)
        .collect();
    let mut lines: Vec<String> = md.split('\n').map(str::to_string).collect();
    for (idx, line) in lines.iter_mut().enumerate() {
        if !outside.contains(&idx) || !line.contains(r"\[\[") {
            continue;
        }
        let mut out = String::with_capacity(line.len());
        let mut rest = line.as_str();
        while let Some(open) = rest.find(r"\[\[") {
            out.push_str(&rest[..open]);
            let after_open = &rest[open + 4..];
            if let Some(close) = after_open.find(r"\]\]") {
                let inner = &after_open[..close];
                if !inner.trim().is_empty() && !inner.contains('\n') && !inner.contains(r"\[") {
                    out.push_str("[[");
                    out.push_str(inner);
                    out.push_str("]]");
                    rest = &after_open[close + 4..];
                    continue;
                }
            }
            out.push_str(r"\[\[");
            rest = after_open;
        }
        out.push_str(rest);
        *line = out;
    }
    lines.join("\n")
}

fn default_callout_kind() -> BlockKind {
    BlockKind::Callout {
        emoji: "💡".into(),
        bg: None,
        border: None,
        text_color: None,
        md: Some("tip".into()),
    }
}

fn looks_like_markdown_block(text: &str) -> bool {
    if text.contains('\n') || text.contains('\r') {
        return true;
    }
    let t = text.trim_start();
    if t.starts_with("```")
        || t.starts_with("~~~")
        || t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("+ ")
        || t.starts_with("> ")
        || t.starts_with("---")
        || t.starts_with("***")
        || t.starts_with('|')
    {
        return true;
    }
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && t.as_bytes().get(hashes) == Some(&b' ') {
        return true;
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && t[digits..].starts_with(". ")
}

fn math_boundary(c: Option<char>) -> bool {
    c.is_none_or(|c| c.is_whitespace() || c.is_ascii_punctuation() || !c.is_ascii())
}

fn is_escaped_byte(bytes: &[u8], idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = idx;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

/// 将非代码围栏内的 GitHub 风格行内公式 `` $`expr`$ `` 归一化为 `$expr$`。
fn normalize_gfm_inline_math(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("$`") {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut in_fence: Option<(char, usize)> = None;

    for chunk in text.split_inclusive('\n') {
        let trimmed_lead = chunk.trim_start();
        let fence_ch = trimmed_lead.chars().next();
        if let Some(fc) = fence_ch.filter(|c| *c == '`' || *c == '~') {
            let run = trimmed_lead.chars().take_while(|&c| c == fc).count();
            if run >= 3 {
                if let Some((cur_fc, cur_n)) = in_fence {
                    if cur_fc == fc && run >= cur_n && trimmed_lead[run..].trim().is_empty() {
                        in_fence = None;
                    }
                } else {
                    in_fence = Some((fc, run));
                }
                out.push_str(chunk);
                continue;
            }
        }
        if in_fence.is_some() {
            out.push_str(chunk);
            continue;
        }
        let bytes = chunk.as_bytes();
        let mut i = 0usize;
        while i < chunk.len() {
            if bytes[i] == b'$'
                && bytes.get(i + 1) == Some(&b'`')
                && !is_escaped_byte(bytes, i)
                && let Some(rel_end) = chunk[i + 2..].find("`$")
            {
                let inner = &chunk[i + 2..i + 2 + rel_end];
                if !inner.trim().is_empty()
                    && !inner.contains('\n')
                    && !inner.contains('\r')
                    && !inner.contains('`')
                    && !inner
                        .match_indices('$')
                        .any(|(k, _)| !is_escaped_byte(inner.as_bytes(), k))
                {
                    out.push('$');
                    out.push_str(inner);
                    out.push('$');
                    changed = true;
                    i += rel_end + 4;
                    continue;
                }
            }
            let ch = chunk[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    if changed {
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// 判断单行文本是否包含常见行内 Markdown / 行内公式语法，供粘贴时自动解析。
fn looks_like_inline_markdown(text: &str) -> bool {
    let bytes = text.as_bytes();
    // 1. GFM $`expr`$
    if text.contains("$`") && normalize_gfm_inline_math(text) != text {
        return true;
    }
    // 2. $$...$$ 或 $...$（非空、非纯金额、满足数学边界）
    for delim in ["$$", "$"] {
        let mut search = 0usize;
        while let Some(rel) = text[search..].find(delim) {
            let open = search + rel;
            if is_escaped_byte(bytes, open)
                || (delim == "$" && text[..open].ends_with('$'))
                || (delim == "$" && text[open + 1..].starts_with('$'))
            {
                search = open + delim.len();
                continue;
            }
            let prev = text[..open].chars().next_back();
            let body_start = open + delim.len();
            if let Some(rel_close) = text[body_start..].find(delim) {
                let close = body_start + rel_close;
                if !is_escaped_byte(bytes, close) {
                    let inner = &text[body_start..close];
                    let after = text[close + delim.len()..].chars().next();
                    let is_money = delim == "$" && fdl_core::paste::is_money(inner);
                    if !inner.trim().is_empty()
                        && !inner.starts_with(' ')
                        && !inner.starts_with('$')
                        && !inner.ends_with('$')
                        && !is_money
                        && math_boundary(prev)
                        && math_boundary(after)
                        && after != Some('$')
                    {
                        return true;
                    }
                }
            }
            search = body_start;
        }
    }
    // 3. 成对行内代码 `...`
    if let Some(a) = text.find('`')
        && let Some(rel_b) = text[a + 1..].find('`')
        && !text[a + 1..a + 1 + rel_b].is_empty()
    {
        return true;
    }
    // 4. 粗体 **...** / 删除线 ~~...~~
    for pair in ["**", "~~"] {
        if let Some(a) = text.find(pair)
            && let Some(rel_b) = text[a + pair.len()..].find(pair)
            && !text[a + pair.len()..a + pair.len() + rel_b].trim().is_empty()
        {
            return true;
        }
    }
    // 5. Markdown 链接 / 双链
    if (text.contains("](") && (text.contains("(http://") || text.contains("(https://")))
        || (text.contains("[[") && text.contains("]]"))
    {
        return true;
    }
    false
}

/// 记录刚由 `【】` / `[]` 等快捷语法转换而成的待办块，
/// 供紧接其后的 `Backspace` / `Delete` 还原原始括号、吞掉习惯性尾随空格，
/// 以及支持行首连按 `[` 升格为 `【【` 双链。
#[derive(Clone, Debug)]
struct TodoShortcutOrigin {
    block: BlockId,
    raw: String,
    consume_next_space: bool,
    pristine: bool,
}

/// 富文本块编辑会话（封装 `fdl_core::editor::core::Core` 与 D13 锚点旁表）。
pub struct RichEditorSession {
    core: Core,
    anchors: HashMap<BlockId, String>,
    revision: u64,
    brush: Option<Brush>,
    todo_shortcut_origin: Option<TodoShortcutOrigin>,
    suppressed_todo_block: Option<BlockId>,
    /// macOS 中文输入法自动配对 `【】` / `【【】】` 后紧随的单个合成 `Left` 键抑制窗口。
    consume_auto_pair_left_at: Option<(BlockId, usize, std::time::Instant)>,
}

impl RichEditorSession {
    /// 从 Markdown 文本创建编辑会话。
    ///
    /// 递归剥离所有非代码块末尾的 D13 锚点存入 `anchors` 旁表（保留样式
    /// `runs`）；保证 `doc.blocks` 非空并将光标置于首个正文文本单元偏移 0。
    pub fn from_markdown(md: &str, title: &str) -> Self {
        let doc = engine::parse_markdown(md, title, None);
        Self::from_document(doc)
    }

    /// 从 Quiet DocxXML 无损创建编辑会话（完整保留颜色、高亮、块背景、折叠态与图片宽度）。
    pub fn from_docxml(xml: &str, _title: &str) -> kejian_core::error::KejianResult<Self> {
        let doc = engine::parse_docxml(xml)?;
        Ok(Self::from_document(doc))
    }

    /// 按笔记格式自动路由加载 DocxXML 或 Markdown。
    pub fn from_note_body(body: &str, title: &str, format: kejian_core::enums::NoteFormat) -> Self {
        let doc = engine::parse_note_document(body, title, format);
        Self::from_document(doc)
    }

    fn from_document(mut doc: Document) -> Self {
        let mut anchors = HashMap::new();

        fn strip_blocks(blocks: &mut [Block], anchors: &mut HashMap<BlockId, String>) {
            for b in blocks {
                if b.kind.has_text() && !matches!(b.kind, BlockKind::Code { .. }) {
                    let (before, anchor) = strip_trailing_anchor(&b.text.text);
                    if let Some(anchor) = anchor {
                        let clean_end = before.trim_end().len();
                        b.text = b.text.slice(0..clean_end);
                        anchors.insert(b.id, anchor);
                    }
                }
                strip_blocks(&mut b.children, anchors);
                if let BlockKind::Table(t) = &mut b.kind {
                    for cell in t.rows.iter_mut().flatten() {
                        strip_blocks(&mut cell.blocks, anchors);
                    }
                }
            }
        }

        strip_blocks(&mut doc.blocks, &mut anchors);
        if doc.blocks.is_empty() {
            doc.blocks.push(Block::text(""));
        }

        let mut core = Core::new(doc);
        core.markdown = true;
        core.typing.md_shortcuts = true;
        let first_text = core
            .units()
            .into_iter()
            .find(|u| u.text && u.id != TITLE)
            .map(|u| u.id)
            .unwrap_or_else(|| core.doc.blocks[0].id);
        core.sel = Selection::caret(Pos::new(first_text, 0));

        Self {
            core,
            anchors,
            revision: 0,
            brush: None,
            todo_shortcut_origin: None,
            suppressed_todo_block: None,
            consume_auto_pair_left_at: None,
        }
    }

    /// 导出为 Markdown 文本，并将 `anchors` 旁表中的 D13 锚点无损回附到
    /// 对应文本块末尾。
    pub fn to_markdown(&self) -> String {
        let mut doc = self.core.doc.clone();
        let mut attached: HashSet<&str> = HashSet::new();

        fn restore_anchors<'a>(
            blocks: &mut [Block],
            anchors: &'a HashMap<BlockId, String>,
            attached: &mut HashSet<&'a str>,
        ) {
            for b in blocks {
                if b.kind.has_text()
                    && !matches!(b.kind, BlockKind::Code { .. })
                    && let Some(anchor) = anchors.get(&b.id)
                {
                    let trimmed = b.text.text.trim_end();
                    if !trimmed.ends_with(anchor.as_str()) {
                        let sep = if b.text.text.is_empty()
                            || b.text.text.ends_with(char::is_whitespace)
                        {
                            ""
                        } else {
                            " "
                        };
                        b.text.push(&format!("{sep}{anchor}"), Marks::default());
                    }
                    attached.insert(anchor.as_str());
                }
                restore_anchors(&mut b.children, anchors, attached);
                if let BlockKind::Table(t) = &mut b.kind {
                    for cell in t.rows.iter_mut().flatten() {
                        restore_anchors(&mut cell.blocks, anchors, attached);
                    }
                }
            }
        }

        restore_anchors(&mut doc.blocks, &self.anchors, &mut attached);
        let rendered = engine::render_markdown(&doc);
        let with_anchors = unescape_attached_anchors(&rendered, &attached);
        unescape_wikilinks(&with_anchors)
    }

    /// 无损导出为 Quiet DocxXML（完整保留文字颜色、荧光高亮、块背景、折叠态、表格列宽与图片宽度），
    /// 并把 `anchors` 旁表中的 D13 锚点回附到对应块末尾。
    pub fn to_docxml(&self) -> String {
        let mut doc = self.core.doc.clone();
        let mut attached: HashSet<&str> = HashSet::new();

        fn restore_anchors<'a>(
            blocks: &mut [Block],
            anchors: &'a HashMap<BlockId, String>,
            attached: &mut HashSet<&'a str>,
        ) {
            for b in blocks {
                if b.kind.has_text()
                    && !matches!(b.kind, BlockKind::Code { .. })
                    && let Some(anchor) = anchors.get(&b.id)
                {
                    let trimmed = b.text.text.trim_end();
                    if !trimmed.ends_with(anchor.as_str()) {
                        let sep = if b.text.text.is_empty()
                            || b.text.text.ends_with(char::is_whitespace)
                        {
                            ""
                        } else {
                            " "
                        };
                        b.text.push(&format!("{sep}{anchor}"), Marks::default());
                    }
                    attached.insert(anchor.as_str());
                }
                restore_anchors(&mut b.children, anchors, attached);
                if let BlockKind::Table(t) = &mut b.kind {
                    for cell in t.rows.iter_mut().flatten() {
                        restore_anchors(&mut cell.blocks, anchors, attached);
                    }
                }
            }
        }

        restore_anchors(&mut doc.blocks, &self.anchors, &mut attached);
        engine::render_docxml(&doc)
    }

    pub fn core(&self) -> &Core {
        &self.core
    }

    pub fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    pub fn doc(&self) -> &Document {
        &self.core.doc
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn anchor_of(&self, id: BlockId) -> Option<&str> {
        self.anchors.get(&id).map(String::as_str)
    }

    /// 识别 `Bullet`/`Text` 块中以 `@time ` 开头的工时指令，返回 `(token, rest)`。
    pub fn time_directive_of(&self, id: BlockId) -> Option<(String, String)> {
        let b = self.core.block(id)?;
        if !matches!(b.kind, BlockKind::Bullet | BlockKind::Text) {
            return None;
        }
        let trimmed = b.text.text.trim();
        let after = trimmed.strip_prefix("@time")?;
        if !after.chars().next()?.is_whitespace() {
            return None;
        }
        let payload = after.trim_start();
        if payload.is_empty() {
            return None;
        }
        match payload.find(char::is_whitespace) {
            Some(i) => Some((
                payload[..i].to_string(),
                payload[i..].trim_start().to_string(),
            )),
            None => Some((payload.to_string(), String::new())),
        }
    }

    pub fn current_block_id(&self) -> BlockId {
        self.core.sel.head.block
    }

    pub fn active_marks(&self) -> Marks {
        if let Some(m) = &self.core.pending_marks {
            return m.clone();
        }
        let (s, e) = self.core.ordered();
        if s == e {
            return self
                .core
                .text_of(s.block)
                .map(|t| t.marks_at(s.offset))
                .unwrap_or_default();
        }
        if let Some(t) = self.core.text_of(s.block) {
            let safe = t.text.floor_char_boundary(s.offset.min(t.len()));
            let off = t.text[safe..]
                .chars()
                .next()
                .map_or(safe, |c| safe + c.len_utf8());
            return t.marks_at(off);
        }
        Marks::default()
    }

    pub fn active_block_kind(&self) -> Option<RichBlockKind> {
        let id = self.current_block_id();
        if id == TITLE {
            return None;
        }
        let kind = self.core.kind_of(id)?;
        if matches!(kind, BlockKind::Text)
            && let Some(parent) = self.core.parent_of(id)
        {
            match parent.kind {
                BlockKind::Callout { .. } => return Some(RichBlockKind::Callout),
                BlockKind::Quote => return Some(RichBlockKind::Quote),
                _ => {}
            }
        }
        match kind {
            BlockKind::Text => Some(RichBlockKind::Paragraph),
            BlockKind::Heading { level, .. } => Some(RichBlockKind::Heading(*level)),
            BlockKind::Bullet => Some(RichBlockKind::Bullet),
            BlockKind::Ordered { .. } => Some(RichBlockKind::Ordered),
            BlockKind::Todo { .. } => Some(RichBlockKind::Todo),
            BlockKind::Quote => Some(RichBlockKind::Quote),
            BlockKind::Callout { .. } => Some(RichBlockKind::Callout),
            BlockKind::Code { lang, .. } => Some(RichBlockKind::Code(lang.clone())),
            BlockKind::Divider => Some(RichBlockKind::Divider),
            _ => None,
        }
    }

    pub fn has_brush(&self) -> bool {
        self.brush.is_some()
    }

    pub fn clear_brush(&mut self) {
        self.brush = None;
    }

    pub fn in_table(&self) -> bool {
        self.core.is_in_table(self.core.sel.head.block) || self.core.cell_sel.is_some()
    }

    pub fn has_selection(&self) -> bool {
        !self.core.sel.is_collapsed() || self.core.in_block_mode() || self.core.cell_sel.is_some()
    }

    // ---- 文本与快捷键编辑 ----

    pub fn insert_text(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        // 清理已失效的待办抑制标记（移到其他块，或原块文本已清空）
        if let Some(sup_id) = self.suppressed_todo_block {
            let cur_id = self.core.sel.head.block;
            let empty_now = self
                .core
                .text_of(sup_id)
                .is_none_or(|t| t.text.is_empty());
            if cur_id != sup_id || empty_now {
                self.suppressed_todo_block = None;
            }
        }
        // 行首刚由 `【】` 即时转为待办且尚未输入正文时，再次输入 `【` 或 `【】` 视为双链升格 `【【` / `【【|】】`
        if (s == "【" || s == "【】")
            && self.core.sel.is_collapsed()
            && self.core.sel.head.offset == 0
            && self.todo_shortcut_origin.as_ref().is_some_and(|o| {
                o.block == self.core.sel.head.block && o.raw == "【】" && o.pristine
            })
            && matches!(
                self.core.kind_of(self.core.sel.head.block),
                Some(BlockKind::Todo { .. })
            )
            && self
                .core
                .text_of(self.core.sel.head.block)
                .is_some_and(|t| t.text.is_empty())
        {
            let bid = self.core.sel.head.block;
            self.todo_shortcut_origin = None;
            self.core.turn_into(&[bid], BlockKind::Text);
            let full = if s == "【】" { "【【】】" } else { "【【" };
            self.core.replace_in_block(bid, 0..0, full);
            let caret_off = "【【".len();
            self.core.sel = Selection::caret(Pos::new(bid, caret_off));
            self.suppressed_todo_block = Some(bid);
            self.consume_auto_pair_left_at = (s == "【】")
                .then(|| (bid, caret_off, std::time::Instant::now()));
            self.bump();
            return;
        }
        // 紧接即时 `【】` 转换后的习惯性单个空格直接吞掉，避免待办文本开头多出空格，同时保留退格还原括号
        if let Some(origin) = self.todo_shortcut_origin.as_mut() {
            if origin.consume_next_space {
                let p = self.core.sel.head;
                let still_todo_start = self.core.sel.is_collapsed()
                    && p.block == origin.block
                    && p.offset == 0
                    && matches!(self.core.kind_of(p.block), Some(BlockKind::Todo { .. }));
                if still_todo_start && (s == " " || s == "\u{3000}") {
                    origin.consume_next_space = false;
                    self.bump();
                    return;
                }
                origin.consume_next_space = false;
                origin.pristine = false;
                self.consume_auto_pair_left_at = None;
            } else {
                if s != "\u{200b}" {
                    origin.pristine = false;
                    self.consume_auto_pair_left_at = None;
                }
                if s != "\u{200b}" && self.core.sel.head.block != origin.block {
                    self.todo_shortcut_origin = None;
                }
            }
        } else if s != "\u{200b}" {
            self.consume_auto_pair_left_at = None;
        }
        let had_dollar = s.contains('$');
        let had_space = s.contains(' ') || s.contains('\u{3000}');
        let had_close_cjk_bracket = s.contains('】');
        let had_cjk_inline = s.chars().any(|c| {
            matches!(
                c,
                '＊' | '～' | '｀' | '·' | '＝' | '=' | '￥' | '¥' | '】' | '）' | ']' | ')'
            )
        });
        let had_md_trigger =
            had_space || had_cjk_inline || s.chars().any(|c| matches!(c, '*' | '`' | '~' | '_' | '$'));
        self.core.insert_text(s);
        if had_close_cjk_bracket || had_space {
            let todo_instant = self.try_chinese_todo_instant(had_close_cjk_bracket);
            if !todo_instant && had_space {
                let todo_prefix_suppressed =
                    self.suppressed_todo_block == Some(self.core.sel.head.block)
                        && self.core.text_of(self.core.sel.head.block).is_some_and(|t| {
                            let end = t
                                .text
                                .floor_char_boundary(self.core.sel.head.offset.min(t.len()));
                            matches!(
                                &t.text[..end],
                                "[] "
                                    | "[ ] "
                                    | "[x] "
                                    | "[X] "
                                    | "【】 "
                                    | "【 】 "
                                    | "【x】 "
                                    | "【X】 "
                            )
                        });
                let block_converted = self.try_chinese_block_shortcut()
                    || (!todo_prefix_suppressed
                        && s.contains(' ')
                        && self.core.markdown_block_shortcut());
                if !block_converted && s.contains(' ') {
                    self.core.autolink();
                }
            }
        }
        let in_unclosed_math = !had_dollar && self.is_caret_in_unclosed_math();
        let has_emph_delim = s
            .chars()
            .any(|c| matches!(c, '*' | '_' | '~' | '＊' | '～'));
        if had_md_trigger || in_unclosed_math {
            let converted = if had_cjk_inline
                && !in_unclosed_math
                && self.try_normalize_chinese_wikilink_at_caret()
            {
                true
            } else if in_unclosed_math && has_emph_delim && !s.contains('`') {
                // 在未闭合 `$...$` 内输入 `*`/`_`/`~` 时跳过行内格式快捷转换，防止破坏公式
                false
            } else if self.core.markdown_inline_shortcut() {
                true
            } else if had_cjk_inline {
                self.try_chinese_inline_shortcut()
            } else {
                false
            };
            if had_dollar && !converted {
                self.try_convert_inline_equation_at_caret();
            }
        }
        self.bump();
    }

    /// 即时识别行首中文待办括号 `【】` / `【 】` / `【x】` / `【X】`（无需再按空格）：
    /// - 精确输入 `【】`：立即转为待办，并记录 `consume_next_space = true` 以吞掉习惯性尾随空格；
    /// - 携带尾随空格 `【】 ` 或 IME 一次提交 `【】买菜` / `【】 买菜`：同样立即转换并保留后续文字。
    fn try_chinese_todo_instant(&mut self, allow_with_trailing_text: bool) -> bool {
        if !self.core.typing.md_shortcuts || !self.core.sel.is_collapsed() {
            return false;
        }
        let p = self.core.sel.head;
        if p.block == TITLE
            || self.core.is_code(p.block)
            || self.suppressed_todo_block == Some(p.block)
            || !matches!(self.core.kind_of(p.block), Some(BlockKind::Text))
        {
            return false;
        }
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let prefix = &t.text[..end];
        const PATS: &[(&str, bool)] = &[
            ("【】", false),
            ("【 】", false),
            ("【x】", true),
            ("【X】", true),
        ];
        for &(raw, done) in PATS {
            let Some(rest) = prefix.strip_prefix(raw) else {
                continue;
            };
            let (strip_len, consume_next_space) = if rest.is_empty() {
                (raw.len(), true)
            } else if rest == " " || rest == "\u{3000}" {
                (raw.len() + rest.len(), false)
            } else if allow_with_trailing_text {
                let sp_len = if let Some(after_sp) = rest.strip_prefix(' ') {
                    let _ = after_sp;
                    ' '.len_utf8()
                } else if rest.starts_with('\u{3000}') {
                    '\u{3000}'.len_utf8()
                } else {
                    0
                };
                (raw.len() + sp_len, false)
            } else {
                continue;
            };
            self.core.replace_in_block(p.block, 0..strip_len, "");
            self.core.turn_into(&[p.block], BlockKind::Todo { done });
            let next_off = end.saturating_sub(strip_len);
            self.core.sel = Selection::caret(Pos::new(p.block, next_off));
            let pristine = end == strip_len;
            self.todo_shortcut_origin = Some(TodoShortcutOrigin {
                block: p.block,
                raw: raw.to_string(),
                consume_next_space,
                pristine,
            });
            self.consume_auto_pair_left_at = (raw == "【】" && consume_next_space)
                .then(|| (p.block, 0, std::time::Instant::now()));
            return true;
        }
        false
    }

    /// 紧跟在由括号快捷转换而成的待办行首按 `Backspace` / `Delete` 时，还原为普通文本并恢复原括号。
    /// 当 `is_forward_delete` 为 `true`（`Delete` 键）时，仅在待办行仍为空或未编辑（`pristine`）时还原，
    /// 避免用户输入正文后回到行首按 `Delete` 误撤销待办格式。
    fn try_restore_todo_brackets(&mut self, is_forward_delete: bool) -> bool {
        if !self.core.sel.is_collapsed() {
            return false;
        }
        let p = self.core.sel.head;
        if p.offset != 0 || !matches!(self.core.kind_of(p.block), Some(BlockKind::Todo { .. })) {
            return false;
        }
        let is_empty = self.core.text_of(p.block).is_some_and(|t| t.text.is_empty());
        let allowed = self.todo_shortcut_origin.as_ref().is_some_and(|o| {
            o.block == p.block && (!is_forward_delete || is_empty || o.pristine)
        });
        if !allowed {
            return false;
        }
        let origin = self.todo_shortcut_origin.take().expect("checked");
        self.consume_auto_pair_left_at = None;
        self.core.turn_into(&[p.block], BlockKind::Text);
        self.core.replace_in_block(p.block, 0..0, &origin.raw);
        self.core.sel = Selection::caret(Pos::new(p.block, origin.raw.len()));
        self.suppressed_todo_block = Some(p.block);
        true
    }

    /// 思源风格中文块级快捷语法（无需切换英文输入法；支持半角/全角空格触发）。
    fn try_chinese_block_shortcut(&mut self) -> bool {
        if !self.core.typing.md_shortcuts || !self.core.sel.is_collapsed() {
            return false;
        }
        let p = self.core.sel.head;
        if p.block == TITLE || self.core.is_code(p.block) || self.core.text_of(p.block).is_none() {
            return false;
        }
        let cur_kind = match self.core.kind_of(p.block) {
            Some(k) => k.clone(),
            None => return false,
        };
        let in_cell = self.core.is_in_table(p.block);
        let in_quote = self
            .core
            .parent_of(p.block)
            .is_some_and(|par| matches!(par.kind, BlockKind::Quote));
        let in_callout = self
            .core
            .parent_of(p.block)
            .is_some_and(|par| matches!(par.kind, BlockKind::Callout { .. }));
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let prefix = &t.text[..end];
        let body = match prefix
            .strip_suffix(' ')
            .or_else(|| prefix.strip_suffix('\u{3000}'))
        {
            Some(b) => b,
            None => return false,
        };

        // 分割线：——— / －－－ / ＊＊＊（原地替换，避免上方残留空段落）
        if !in_callout && matches!(body, "———" | "－－－" | "＊＊＊") {
            let tail = self.core.text_of(p.block).unwrap().slice(end..t.len());
            self.core.turn_into(&[p.block], BlockKind::Divider);
            if let Some(b) = self.core.block_mut(p.block) {
                b.text = RichText::default();
            }
            let next_id = self.core.ensure_paragraph_after(p.block);
            if !tail.is_empty()
                && let Some(nt) = self.core.text_mut(next_id)
            {
                *nt = tail;
            }
            self.core.sel = Selection::caret(Pos::new(next_id, 0));
            return true;
        }

        // 代码块：···lang / ｀｀｀lang
        if !in_callout
            && let Some(lang) = body
                .strip_prefix("···")
                .or_else(|| body.strip_prefix("｀｀｀"))
            && !lang.contains(char::is_whitespace)
        {
            let resolved = fdl_core::lang::resolve(lang.trim());
            self.core.replace_in_block(p.block, 0..end, "");
            if let Some(b) = self.core.block_mut(p.block) {
                b.text = RichText::plain(b.text.text.clone());
            }
            self.core.turn_into(&[p.block], BlockKind::code(resolved));
            self.core.sel = Selection::caret(Pos::new(p.block, 0));
            return true;
        }

        let target_kind: Option<BlockKind> = match body {
            "【】" | "【 】" | "[]" | "[ ]"
                if self.suppressed_todo_block != Some(p.block) =>
            {
                Some(BlockKind::Todo { done: false })
            }
            "【x】" | "【X】" | "[x]" | "[X]"
                if self.suppressed_todo_block != Some(p.block) =>
            {
                Some(BlockKind::Todo { done: true })
            }
            "》" | "＞" | ">" if !in_cell && !in_quote => Some(BlockKind::Quote),
            "－" | "—" | "——" | "＊" | "＋" => Some(BlockKind::Bullet),
            _ => None,
        };
        let target_kind = target_kind.or_else(|| {
            // 标题：＃..＃＃＃＃＃＃（支持与 # 混写）
            if !body.is_empty() && body.chars().all(|c| c == '#' || c == '＃') {
                let level = body.chars().count();
                if (1..=6).contains(&level) {
                    let lvl = level as u8;
                    if !matches!(cur_kind, BlockKind::Heading { level: l, .. } if l == lvl) {
                        return Some(BlockKind::Heading {
                            level: lvl,
                            seq_auto: false,
                        });
                    }
                }
                return None;
            }
            // 有序列表：1、 / 1。 / 1．
            let num = body
                .strip_suffix('、')
                .or_else(|| body.strip_suffix('。'))
                .or_else(|| body.strip_suffix('．'))?;
            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                let n: u32 = num.parse().ok()?;
                return Some(BlockKind::Ordered {
                    seq: (n != 1).then_some(n),
                });
            }
            None
        });

        let Some(kind) = target_kind else {
            return false;
        };
        let todo_raw = matches!(kind, BlockKind::Todo { .. }).then(|| body.to_string());
        self.core.replace_in_block(p.block, 0..end, "");
        self.core.turn_into(&[p.block], kind);
        self.core.sel = Selection::caret(Pos::new(p.block, 0));
        if let Some(raw) = todo_raw {
            self.todo_shortcut_origin = Some(TodoShortcutOrigin {
                block: p.block,
                raw,
                consume_next_space: false,
                pristine: true,
            });
            self.consume_auto_pair_left_at = None;
        }
        true
    }

    /// 完整输入 `【【目标】】` 或 `（（目标））` 时原地转为规范双链 `[[目标]]`。
    fn try_normalize_chinese_wikilink_at_caret(&mut self) -> bool {
        if !self.core.typing.md_shortcuts {
            return false;
        }
        let p = self.core.sel.head;
        if !self.core.sel.is_collapsed() || p.block == TITLE || self.core.is_code(p.block) {
            return false;
        }
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let before = &t.text[..end];
        for (open_pat, close_pat) in [("【【", "】】"), ("（（", "））")] {
            if let Some(inner_end_rel) = before.strip_suffix(close_pat)
                && let Some(open_rel) = inner_end_rel.rfind(open_pat)
            {
                let inner = &inner_end_rel[open_rel + open_pat.len()..];
                if !inner.trim().is_empty()
                    && !inner.contains('\n')
                    && !inner.contains(close_pat)
                    && inner.chars().count() <= 64
                {
                    let replacement = format!("[[{}]]", inner.trim());
                    let next_off = open_rel + replacement.len();
                    self.core.replace_in_block(p.block, open_rel..end, &replacement);
                    self.core.sel = Selection::caret(Pos::new(p.block, next_off));
                    return true;
                }
            }
        }
        false
    }

    /// 中文全角行内快捷语法：`＊＊粗体＊＊`、`～～删除线～～`、`｀代码｀`、`··代码··`、`==高亮==` / `＝＝高亮＝＝`、`￥公式￥`。
    fn try_chinese_inline_shortcut(&mut self) -> bool {
        if !self.core.typing.md_shortcuts || !self.core.sel.is_collapsed() {
            return false;
        }
        let p = self.core.sel.head;
        if p.block == TITLE || self.core.is_code(p.block) {
            return false;
        }
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let line_start = t.text[..end].rfind('\n').map_or(0, |i| i + 1);
        let before = &t.text[line_start..end];
        let after = &t.text[end..];

        // 1. 中文人民币符号行内公式：￥expr￥ / ¥expr¥（严格保护 ￥100 金额）
        for delim in ["￥", "¥"] {
            if let Some(inner_before) = before.strip_suffix(delim)
                && let Some(open_rel) = inner_before.rfind(delim)
            {
                let abs_open = line_start + open_rel;
                let inner = &inner_before[open_rel + delim.len()..];
                let is_pure_num = inner
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | ','));
                if !inner.trim().is_empty()
                    && !inner.starts_with(char::is_whitespace)
                    && !is_pure_num
                    && !fdl_core::paste::is_money(inner)
                    && !inner.contains(fdl_core::model::EQUATION)
                    && math_boundary(before[..open_rel].chars().next_back())
                    && math_boundary(after.chars().next())
                {
                    let clean_src = fdl_core::paste::markdown_equation_source(inner);
                    self.core.replace_in_block(p.block, abs_open..end, "");
                    let _ = self.core.insert_equation(&clean_src);
                    self.core.pending_marks = None;
                    return true;
                }
            }
        }

        // 2. 格式化规则
        type Setter = fn(&mut Marks);
        let rules: [(&str, Setter, bool); 6] = [
            ("＊＊", |m| m.bold = true, false),
            ("～～", |m| m.strike = true, false),
            ("··", |m| m.code = true, true),
            ("｀", |m| m.code = true, true),
            ("＝＝", |m| m.bg_color = Some(ColorName("yellow".into())), false),
            ("==", |m| m.bg_color = Some(ColorName("yellow".into())), false),
        ];

        for (delim, set, is_code_delim) in rules {
            let Some(inner_before) = before.strip_suffix(delim) else {
                continue;
            };
            let Some(open_rel) = inner_before.rfind(delim) else {
                continue;
            };
            let abs_open = line_start + open_rel;
            let inner = &inner_before[open_rel + delim.len()..];
            if inner.is_empty()
                || inner.starts_with(char::is_whitespace)
                || inner.starts_with(delim)
                || inner.ends_with(delim)
            {
                continue;
            }
            if before[..open_rel].ends_with(delim) {
                continue;
            }
            if !is_code_delim
                && t.slice(abs_open..end - delim.len())
                    .runs
                    .iter()
                    .any(|r| r.marks.code)
            {
                continue;
            }
            let mut core_inner = t.slice(abs_open + delim.len()..end - delim.len());
            if core_inner.runs.iter().all(|r| {
                let mut m = r.marks.clone();
                set(&mut m);
                m == r.marks
            }) {
                continue;
            }
            let len = core_inner.len();
            core_inner.update_marks(0..len, set);
            self.core.replace_in_block(p.block, abs_open..end, "");
            let cur_p = self.core.sel.head;
            if let Some(tm) = self.core.text_mut(cur_p.block) {
                tm.replace(cur_p.offset..cur_p.offset, &core_inner);
            }
            let new_end = cur_p.offset + len;
            self.core.sel = Selection::caret(Pos::new(cur_p.block, new_end));
            let mut m = self
                .core
                .text_of(cur_p.block)
                .map(|tt| tt.marks_at(new_end))
                .unwrap_or_default();
            m.bold = false;
            m.italic = false;
            m.underline = false;
            m.strike = false;
            m.code = false;
            m.bg_color = None;
            self.core.pending_marks = Some(m);
            return true;
        }
        false
    }

    /// 判断当前光标前（同行、排除行内代码与 `\$`）是否存在未闭合的 `$` 数学定界符。
    fn is_caret_in_unclosed_math(&self) -> bool {
        let p = self.core.sel.head;
        if !self.core.sel.is_collapsed() || p.block == TITLE || self.core.is_code(p.block) {
            return false;
        }
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let line_start = t.text[..end].rfind('\n').map_or(0, |i| i + 1);
        let bytes = t.text.as_bytes();
        let mut count = 0usize;
        let sliced = t.slice(line_start..end);
        for (range, marks) in sliced.spans() {
            if marks.code || marks.inline.is_some() {
                continue;
            }
            let abs_start = line_start + range.start;
            let seg = &t.text[abs_start..line_start + range.end];
            let mut i = 0usize;
            while i < seg.len() {
                if seg.as_bytes()[i] == b'$' && !is_escaped_byte(bytes, abs_start + i) {
                    count += 1;
                    // `$$` 视作单个定界符
                    if seg.as_bytes().get(i + 1) == Some(&b'$') {
                        i += 2;
                        continue;
                    }
                }
                let ch = seg[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
        }
        count % 2 == 1
    }

    /// 补充上游 `markdown_inline_shortcut` 未覆盖的两种实时行内公式场景：
    /// 1) GFM `` $`expr`$ ``；2) 紧贴中文/非 ASCII 字符的 `$expr$` / `$$expr$$`。
    fn try_convert_inline_equation_at_caret(&mut self) -> bool {
        let p = self.core.sel.head;
        if !self.core.sel.is_collapsed() || p.block == TITLE || self.core.is_code(p.block) {
            return false;
        }
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let line_start = t.text[..end].rfind('\n').map_or(0, |i| i + 1);
        let before = &t.text[line_start..end];
        let after = &t.text[end..];
        let bytes = t.text.as_bytes();

        // 模式 A：GFM $`expr`$（closing `$` 前紧邻完整行内代码 run，run 前紧邻裸 `$`）
        if before.ends_with('$') && end > line_start + 1 && !is_escaped_byte(bytes, end - 1) {
            let inner_end = end - 1;
            let sliced = t.slice(line_start..inner_end);
            let mut code_start_rel: Option<usize> = None;
            let mut has_inline = false;
            for (range, marks) in sliced.spans().collect::<Vec<_>>().into_iter().rev() {
                if marks.code {
                    if marks.inline.is_some() {
                        has_inline = true;
                        break;
                    }
                    code_start_rel = Some(range.start);
                } else {
                    break;
                }
            }
            if !has_inline
                && let Some(cs_rel) = code_start_rel
            {
                let code_start = line_start + cs_rel;
                if code_start > line_start
                    && t.text[line_start..code_start].ends_with('$')
                    && !is_escaped_byte(bytes, code_start - 1)
                    && !t.text[line_start..code_start - 1].ends_with('$')
                {
                    let abs_open = code_start - 1;
                    let src = t.text[code_start..inner_end].trim().to_string();
                    if !src.is_empty() && !src.contains(fdl_core::model::EQUATION) {
                        let clean_src = fdl_core::paste::markdown_equation_source(&src);
                        self.core.replace_in_block(p.block, abs_open..end, "");
                        let _ = self.core.insert_equation(&clean_src);
                        self.core.pending_marks = None;
                        return true;
                    }
                }
            }
        }

        // 模式 B：中文/任意非 ASCII 紧贴的 `$expr$` 或 `$$expr$$`
        for delim in ["$$", "$"] {
            if !before.ends_with(delim) {
                continue;
            }
            let inner_end_rel = before.len() - delim.len();
            let inner_end = line_start + inner_end_rel;
            if is_escaped_byte(bytes, inner_end) {
                continue;
            }
            let Some(open_rel) = before[..inner_end_rel].rfind(delim) else {
                continue;
            };
            let abs_open = line_start + open_rel;
            if is_escaped_byte(bytes, abs_open) {
                continue;
            }
            if delim == "$"
                && (before[..open_rel].ends_with('$')
                    || (open_rel + 1 <= inner_end_rel && before[open_rel + 1..].starts_with('$')))
            {
                continue;
            }
            let inner = &before[open_rel + delim.len()..inner_end_rel];
            if inner.trim().is_empty()
                || inner.starts_with(' ')
                || inner.starts_with('$')
                || inner.ends_with('$')
                || inner.contains(fdl_core::model::EQUATION)
                || (delim == "$" && fdl_core::paste::is_money(inner))
            {
                continue;
            }
            let prev = before[..open_rel].chars().next_back();
            let next = after.chars().next();
            if !math_boundary(prev) || !math_boundary(next) || next == Some('$') {
                continue;
            }
            if t.slice(abs_open..end)
                .runs
                .iter()
                .any(|r| r.marks.code || r.marks.inline.is_some())
            {
                continue;
            }
            let clean_src = fdl_core::paste::markdown_equation_source(inner);
            self.core.replace_in_block(p.block, abs_open..end, "");
            let _ = self.core.insert_equation(&clean_src);
            self.core.pending_marks = None;
            return true;
        }
        false
    }

    pub fn enter(&mut self) {
        self.todo_shortcut_origin = None;
        self.consume_auto_pair_left_at = None;
        if self.core.equation_on_leave() {
            self.bump();
        }
        if self.try_chinese_enter_shortcut() {
            self.bump();
            return;
        }
        if self.core.markdown_display_equation().is_none()
            && !self.core.markdown_enter_shortcut()
        {
            self.core.enter();
        }
        self.bump();
    }

    /// 中文 Enter 触发块级快捷：`￥￥`/`¥¥` 公式块、`···lang`/`｀｀｀lang` 代码块、`———`/`－－－`/`＊＊＊` 分割线。
    fn try_chinese_enter_shortcut(&mut self) -> bool {
        if !self.core.typing.md_shortcuts || !self.core.sel.is_collapsed() {
            return false;
        }
        let p = self.core.sel.head;
        if p.block == TITLE
            || self.core.is_code(p.block)
            || self.core.is_in_table(p.block)
            || self
                .core
                .parent_of(p.block)
                .is_some_and(|par| matches!(par.kind, BlockKind::Callout { .. }))
        {
            return false;
        }
        let Some(t) = self.core.text_of(p.block) else {
            return false;
        };
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        if end != t.len() {
            return false;
        }
        let text = t.text.as_str();
        if matches!(text, "￥￥" | "¥¥") {
            self.core.replace_in_block(p.block, 0..end, "");
            let _ = self.core.insert_equation("");
            if let Some(b) = self.core.block_mut(p.block) {
                b.align = Align::Center;
            }
            return true;
        }
        if matches!(text, "———" | "－－－" | "＊＊＊") {
            self.core.turn_into(&[p.block], BlockKind::Divider);
            if let Some(b) = self.core.block_mut(p.block) {
                b.text = RichText::default();
            }
            let next_id = self.core.ensure_paragraph_after(p.block);
            self.core.sel = Selection::caret(Pos::new(next_id, 0));
            return true;
        }
        if let Some(lang) = text
            .strip_prefix("···")
            .or_else(|| text.strip_prefix("｀｀｀"))
            && !lang.contains(char::is_whitespace)
        {
            let resolved = fdl_core::lang::resolve(lang.trim());
            self.core.replace_in_block(p.block, 0..end, "");
            if let Some(b) = self.core.block_mut(p.block) {
                b.text = RichText::plain("");
            }
            self.core.turn_into(&[p.block], BlockKind::code(resolved));
            self.core.sel = Selection::caret(Pos::new(p.block, 0));
            return true;
        }
        false
    }

    /// 块内软换行（Shift+Enter）。
    pub fn soft_line_break(&mut self) {
        self.core.insert_text("\n");
        self.bump();
    }

    /// 设置块水平对齐方式（`Left`/`Center`/`Right`/`Justify`）。
    pub fn set_block_align(&mut self, id: BlockId, align: Align) {
        self.core.set_align(&[id], align);
        self.bump();
    }

    /// 获取块当前水平对齐方式。
    pub fn block_align(&self, id: BlockId) -> Align {
        self.core.block(id).map_or(Align::Left, |b| b.align)
    }

    /// 插入多栏分栏布局（`cols` 自动钳制到 `2..=MAX_COLUMNS`），并保证其后总有可编辑段落。
    pub fn insert_columns(&mut self, cols: usize) {
        let n = cols.clamp(2, MAX_COLUMNS);
        let ratio = 1.0 / n as f32;
        let mut grid = Block::new(BlockKind::Grid, RichText::default());
        let grid_id = grid.id;
        let mut first_para_id = None;
        for _ in 0..n {
            let mut col = Block::new(BlockKind::Column { ratio }, RichText::default());
            let para = Block::text("");
            if first_para_id.is_none() {
                first_para_id = Some(para.id);
            }
            col.children.push(para);
            grid.children.push(col);
        }
        let cur = self.current_block_id();
        let replace_empty = self
            .core
            .block(cur)
            .is_some_and(|b| matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty());
        if replace_empty && self.core.doc.blocks.iter().any(|b| b.id == cur) {
            self.core.insert_after(cur, grid);
            self.core.delete_block(cur);
        } else {
            self.core.insert_block(grid);
        }
        // 确保多栏容器之后始终存在一个可点击/可跳出的段落
        self.core.ensure_paragraph_after(grid_id);
        if let Some(pid) = first_para_id {
            self.core.sel = Selection::caret(Pos::new(pid, 0));
        }
        self.bump();
    }

    /// 返回当前光标所在的分栏上下文（若存在嵌套多栏，返回最内层并标注 `nesting_depth`）。
    pub fn active_grid_info(&self) -> Option<GridContext> {
        let mut pairs: Vec<(BlockId, BlockId)> = Vec::new();
        let mut cur = self.current_block_id();
        while let Some(parent) = self.core.parent_of(cur) {
            let pid = parent.id;
            if matches!(parent.kind, BlockKind::Column { .. })
                && let Some(grid) = self.core.parent_of(pid)
                && matches!(grid.kind, BlockKind::Grid)
            {
                pairs.push((pid, grid.id));
            }
            cur = pid;
        }
        let &(col_id, grid_id) = pairs.first()?;
        let outermost_grid_id = pairs.last().map_or(grid_id, |p| p.1);
        let grid = self.core.block(grid_id)?;
        let col_count = grid.children.len();
        let col_index = grid.children.iter().position(|c| c.id == col_id)?;
        Some(GridContext {
            grid_id,
            col_id,
            col_index,
            col_count,
            nesting_depth: pairs.len(),
            outermost_grid_id,
        })
    }

    /// 在当前分栏布局中插入一栏（`after == true` 插在当前栏右侧，否则左侧）。
    pub fn add_column_in_active_grid(&mut self, after: bool) -> bool {
        let Some(info) = self.active_grid_info() else {
            return false;
        };
        let at = if after {
            info.col_index + 1
        } else {
            info.col_index
        };
        if self.core.add_column(info.grid_id, at).is_some() {
            self.bump();
            true
        } else {
            false
        }
    }

    /// 删除当前所在分栏（若仅剩 1 栏，底层自动拆解为普通块，并保持光标就近落位）。
    pub fn delete_active_column(&mut self) -> bool {
        fn first_text_id(blocks: &[Block]) -> Option<BlockId> {
            for b in blocks {
                if b.kind.has_text() {
                    return Some(b.id);
                }
                if let Some(id) = first_text_id(&b.children) {
                    return Some(id);
                }
            }
            None
        }
        let Some(info) = self.active_grid_info() else {
            return false;
        };
        let neighbor_idx = if info.col_index + 1 < info.col_count {
            info.col_index + 1
        } else {
            info.col_index.saturating_sub(1)
        };
        let fallback_focus = self
            .core
            .block(info.grid_id)
            .and_then(|g| g.children.get(neighbor_idx))
            .filter(|c| c.id != info.col_id)
            .and_then(|c| first_text_id(&c.children));
        self.core.delete_block(info.col_id);
        if let Some(g) = self.core.block(info.grid_id) {
            let n = g.children.len();
            if n >= 2 {
                let sum: f32 = self.core.column_ratios(info.grid_id).iter().sum();
                if (sum - 1.0).abs() > 0.01 && sum > 0.01 {
                    let norm: Vec<f32> = self
                        .core
                        .column_ratios(info.grid_id)
                        .into_iter()
                        .map(|r| r / sum)
                        .collect();
                    self.core.set_column_ratios(info.grid_id, &norm);
                }
            }
        }
        if let Some(fid) = fallback_focus
            && self.core.block(fid).is_some()
        {
            self.core.sel = Selection::caret(Pos::new(fid, 0));
        }
        self.bump();
        true
    }

    /// 将当前分栏布局调整为指定栏数（`2..=MAX_COLUMNS`），缩减时无损迁移多余栏内容至最后一保留栏。
    pub fn set_active_grid_columns(&mut self, target: usize) -> bool {
        let Some(info) = self.active_grid_info() else {
            return false;
        };
        let target = target.clamp(2, MAX_COLUMNS);
        if target == info.col_count {
            return false;
        }
        if target > info.col_count {
            let mut cur_len = info.col_count;
            while cur_len < target {
                if self.core.add_column(info.grid_id, cur_len).is_none() {
                    break;
                }
                cur_len += 1;
            }
            if let Some(g) = self.core.block(info.grid_id) {
                let n = g.children.len();
                if n > 0 {
                    let ratios = vec![1.0 / n as f32; n];
                    self.core.set_column_ratios(info.grid_id, &ratios);
                }
            }
            self.bump();
            return true;
        }

        // 缩减栏数：将多余栏的非空子块迁入保留的最后一栏，避免丢内容
        let cur_head = self.current_block_id();
        let mut focus_target = None;
        if let Some(g) = self.core.block_mut(info.grid_id) {
            if g.children.len() > target {
                let excess: Vec<Block> = g.children.drain(target..).collect();
                let mut carried: Vec<Block> = Vec::new();
                for col in excess {
                    for child in col.children {
                        let is_empty_p = matches!(child.kind, BlockKind::Text)
                            && child.text.is_empty()
                            && child.children.is_empty();
                        if !is_empty_p {
                            carried.push(child);
                        }
                    }
                }
                if let Some(keep) = g.children.last_mut() {
                    if !carried.is_empty() {
                        if keep.children.len() == 1
                            && matches!(keep.children[0].kind, BlockKind::Text)
                            && keep.children[0].text.is_empty()
                            && keep.children[0].children.is_empty()
                        {
                            keep.children.clear();
                        }
                        keep.children.extend(carried);
                    }
                    if keep.children.is_empty() {
                        keep.children.push(Block::text(""));
                    }
                    focus_target = keep.children.first().map(|b| b.id);
                }
            }
        }
        if let Some(g) = self.core.block(info.grid_id) {
            let n = g.children.len();
            if n > 0 {
                let ratios = vec![1.0 / n as f32; n];
                self.core.set_column_ratios(info.grid_id, &ratios);
            }
        }
        if self.core.block(cur_head).is_none()
            && let Some(fid) = focus_target
        {
            self.core.sel = Selection::caret(Pos::new(fid, 0));
        }
        self.bump();
        true
    }

    /// 将当前分栏布局的各栏宽度均分。
    pub fn equalize_active_grid_columns(&mut self) -> bool {
        let Some(info) = self.active_grid_info() else {
            return false;
        };
        if info.col_count == 0 {
            return false;
        }
        let ratios = vec![1.0 / info.col_count as f32; info.col_count];
        self.core.set_column_ratios(info.grid_id, &ratios);
        self.bump();
        true
    }

    /// 在当前分栏内左右切换光标到相邻栏的首个可编辑文本块。
    pub fn focus_adjacent_column(&mut self, delta: isize) -> bool {
        fn first_text_id(blocks: &[Block]) -> Option<BlockId> {
            for b in blocks {
                if b.kind.has_text() {
                    return Some(b.id);
                }
                if let Some(id) = first_text_id(&b.children) {
                    return Some(id);
                }
            }
            None
        }
        let Some(info) = self.active_grid_info() else {
            return false;
        };
        if info.col_count < 2 {
            return false;
        }
        let next_idx = ((info.col_index as isize + delta).rem_euclid(info.col_count as isize))
            as usize;
        let Some(target_col) = self
            .core
            .block(info.grid_id)
            .and_then(|g| g.children.get(next_idx))
        else {
            return false;
        };
        if let Some(tid) = first_text_id(&target_col.children) {
            self.core.sel = Selection::caret(Pos::new(tid, 0));
            self.bump();
            true
        } else {
            self.core.focus_column_end(target_col.id);
            self.bump();
            true
        }
    }

    /// 点击分栏空白区域时把光标落到该栏末尾空段落（必要时自动补建）。
    pub fn focus_column_end(&mut self, col_id: BlockId) {
        self.core.focus_column_end(col_id);
        self.bump();
    }

    /// 跳出当前容器块（表格 / 内层分栏 / 引用 / 提示框 / 代码块等），聚焦其后方的空段落（不存在则新建）。
    pub fn exit_container_block(&mut self) -> bool {
        let cur = self.current_block_id();
        let target = if let Some((table_id, _, _)) = self.core.cell_of(cur) {
            table_id
        } else if let Some(info) = self.active_grid_info() {
            info.grid_id
        } else if let Some(parent) = self.core.parent_of(cur) {
            parent.id
        } else {
            cur
        };

        let existing_empty_next = self
            .core
            .path(target)
            .and_then(|p| siblings_at(&self.core.doc.blocks, &p))
            .and_then(|(sibs, i)| sibs.get(i + 1))
            .filter(|b| {
                matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty()
            })
            .map(|b| b.id);
        if let Some(next_id) = existing_empty_next {
            self.core.sel = Selection::caret(Pos::new(next_id, 0));
        } else {
            let nid = self.core.insert_paragraph_after(target);
            self.core.sel = Selection::caret(Pos::new(nid, 0));
        }
        self.bump();
        true
    }

    /// 当用户点击文档最底部空白区且末块为容器/原子块时，确保并聚焦末尾空段落。
    pub fn ensure_trailing_paragraph_and_focus(&mut self) -> bool {
        let Some(last) = self.core.doc.blocks.last() else {
            return false;
        };
        let is_empty_p = matches!(last.kind, BlockKind::Text)
            && last.text.is_empty()
            && last.children.is_empty();
        let target_id = if is_empty_p {
            last.id
        } else {
            self.core.insert_paragraph_after(last.id)
        };
        self.core.sel = Selection::caret(Pos::new(target_id, 0));
        self.bump();
        true
    }

    /// 判断当前光标是否位于任意可跳出容器或代码块内（用于块菜单显示“跳出容器块”）。
    pub fn in_container_or_code(&self) -> bool {
        let cur = self.current_block_id();
        self.core.cell_of(cur).is_some()
            || self.active_grid_info().is_some()
            || self.core.parent_of(cur).is_some()
            || matches!(
                self.core.kind_of(cur),
                Some(BlockKind::Code { .. } | BlockKind::Quote | BlockKind::Callout { .. })
            )
    }

    /// 拖拽重排块到目标块之前或之后（拒绝自身与向自身子级拖放）。
    pub fn move_block_to(&mut self, src: BlockId, target: BlockId, after: bool) -> bool {
        if src == target {
            return false;
        }
        let (Some(src_path), Some(dst_path)) = (self.core.path(src), self.core.path(target)) else {
            return false;
        };
        if dst_path.starts_with(&src_path) {
            return false;
        }
        self.core.move_block(src, target, after);
        self.bump();
        true
    }

    /// 替换单个匹配区间（UTF-8 边界与长度校验）。
    pub fn replace_match(&mut self, bid: BlockId, range: std::ops::Range<usize>, with: &str) -> bool {
        let Some(blk) = self.core.block(bid) else {
            return false;
        };
        let len = blk.text.len();
        if range.start > range.end
            || range.end > len
            || !blk.text.text.is_char_boundary(range.start)
            || !blk.text.text.is_char_boundary(range.end)
        {
            return false;
        }
        self.core.replace_in_block(bid, range, with);
        self.bump();
        true
    }

    /// 插入折叠列表块（Notion Toggle List）。
    pub fn insert_toggle(&mut self) {
        let mut blk = Block::new(BlockKind::Bullet, RichText::plain("折叠标题"));
        blk.folded = true;
        blk.children.push(Block::text("在此填写折叠内容…"));
        let id = blk.id;
        let cur = self.current_block_id();
        let replace_empty = self
            .core
            .block(cur)
            .is_some_and(|b| matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty());
        if replace_empty && self.core.doc.blocks.iter().any(|b| b.id == cur) {
            self.core.insert_after(cur, blk);
            self.core.delete_block(cur);
        } else {
            self.core.insert_block(blk);
        }
        self.core.sel = Selection::caret(Pos::new(id, self.core.len_of(id)));
        self.bump();
    }

    /// 在当前位置插入行内 LaTeX 公式。
    pub fn insert_inline_equation(&mut self, latex: &str) -> Option<Pos> {
        let pos = self.core.insert_equation(latex)?;
        self.bump();
        Some(pos)
    }

    /// 插入居中块级 LaTeX 公式卡片。
    pub fn insert_display_equation(&mut self, latex: &str) -> Option<Pos> {
        let cur = self.current_block_id();
        let use_cur = self
            .core
            .block(cur)
            .is_some_and(|b| matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty());
        if !use_cur {
            let p = Block::text("");
            let pid = p.id;
            self.core.insert_after(cur, p);
            self.core.sel = Selection::caret(Pos::new(pid, 0));
        }
        let target_id = self.current_block_id();
        let pos = self.core.insert_equation(latex)?;
        self.core.set_align(&[target_id], Align::Center);
        self.bump();
        Some(pos)
    }

    pub fn equation_at(&self, pos: Pos) -> Option<String> {
        self.core.equation_source(pos)
    }

    pub fn set_equation_at(&mut self, pos: Pos, src: &str) {
        self.core.set_equation_source(pos, src);
        self.bump();
    }

    /// 删除指定位置的行内或块级公式对象（支持撤销）。
    pub fn delete_equation_at(&mut self, pos: Pos) -> bool {
        if self.core.equation_source(pos).is_none() {
            return false;
        }
        let end_off = pos.offset + '\u{fffc}'.len_utf8();
        let valid = self.core.block(pos.block).is_some_and(|b| {
            b.text.text.len() >= end_off
                && b.text.text.is_char_boundary(pos.offset)
                && b.text.text.is_char_boundary(end_off)
                && &b.text.text[pos.offset..end_off] == "\u{fffc}"
        });
        if !valid {
            return false;
        }
        self.core.sel = Selection {
            anchor: pos,
            head: Pos::new(pos.block, end_off),
        };
        self.core.backspace();
        self.ensure_body_caret();
        self.bump();
        true
    }

    /// 插入 Notion 风格内联数据库（默认含表格与看板双视图及实时公式列）。
    pub fn insert_database(&mut self, title: &str, start_kanban: bool) -> BlockId {
        let base = crate::database::default_notion_db(title, start_kanban);
        let Ok(xml) = crate::database::serialize_inline_db(&base) else {
            return self.current_block_id();
        };
        let blk = Block::new(
            BlockKind::Raw {
                tag: crate::database::INLINE_DB_TAG.into(),
                xml,
            },
            RichText::default(),
        );
        let id = blk.id;
        let cur = self.current_block_id();
        let replace_empty = self
            .core
            .block(cur)
            .is_some_and(|b| matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty());
        if replace_empty && self.core.doc.blocks.iter().any(|b| b.id == cur) {
            self.core.insert_after(cur, blk);
            self.core.delete_block(cur);
        } else {
            self.core.insert_block(blk);
        }
        self.core.ensure_paragraph_after(id);
        self.bump();
        id
    }

    pub fn inline_db(&self, block_id: BlockId) -> Option<crate::database::Base> {
        let blk = self.core.block(block_id)?;
        match &blk.kind {
            BlockKind::Raw { tag, xml } if crate::database::is_inline_db_tag(tag) => {
                crate::database::parse_inline_db(xml)
            }
            _ => None,
        }
    }

    pub fn update_inline_db(&mut self, block_id: BlockId, base: &crate::database::Base) -> bool {
        let Ok(xml) = crate::database::serialize_inline_db(base) else {
            return false;
        };
        let Some(blk) = self.core.block_mut(block_id) else {
            return false;
        };
        if !matches!(&blk.kind, BlockKind::Raw { tag, .. } if crate::database::is_inline_db_tag(tag))
        {
            return false;
        }
        blk.kind = BlockKind::Raw {
            tag: crate::database::INLINE_DB_TAG.into(),
            xml,
        };
        self.bump();
        true
    }

    /// 插入实时动态文档目录块（TOC）。
    pub fn insert_toc(&mut self) {
        let blk = Block::new(
            BlockKind::Raw {
                tag: crate::database::INLINE_TOC_TAG.into(),
                xml: format!("<{}/>", crate::database::INLINE_TOC_TAG),
            },
            RichText::default(),
        );
        let id = blk.id;
        let cur = self.current_block_id();
        let replace_empty = self
            .core
            .block(cur)
            .is_some_and(|b| matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty());
        if replace_empty && self.core.doc.blocks.iter().any(|b| b.id == cur) {
            self.core.insert_after(cur, blk);
            self.core.delete_block(cur);
        } else {
            self.core.insert_block(blk);
        }
        self.core.ensure_paragraph_after(id);
        self.bump();
    }

    /// 插入倒计时卡片块。
    pub fn insert_countdown(&mut self) {
        let mut cd = Countdown::default();
        let target_date = (chrono::Local::now() + chrono::Duration::days(7))
            .format("%Y-%m-%d")
            .to_string();
        cd.by_date = true;
        cd.date = target_date;
        cd.time = "18:00".into();
        cd.dhms = [7, 0, 0, 0];
        cd.duration = 7.0 * 86_400.0;
        let blk = Block::new(BlockKind::Countdown(cd), RichText::default());
        let id = blk.id;
        let cur = self.current_block_id();
        let replace_empty = self
            .core
            .block(cur)
            .is_some_and(|b| matches!(b.kind, BlockKind::Text) && b.text.is_empty() && b.children.is_empty());
        if replace_empty && self.core.doc.blocks.iter().any(|b| b.id == cur) {
            self.core.insert_after(cur, blk);
            self.core.delete_block(cur);
        } else {
            self.core.insert_block(blk);
        }
        self.core.ensure_paragraph_after(id);
        self.bump();
    }

    pub fn doc_icon(&self) -> Option<&str> {
        self.core.doc.icon.as_deref()
    }

    pub fn set_doc_icon(&mut self, icon: Option<&str>) {
        self.core.doc.icon = icon.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        self.bump();
    }

    pub fn doc_cover(&self) -> Option<&str> {
        self.core.doc.cover.as_ref().map(|c| c.src.as_str())
    }

    pub fn set_doc_cover(&mut self, cover: Option<&str>) {
        self.core.doc.cover = cover
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|src| Cover {
                src: src.to_string(),
                x: 0.0,
                y: 0.5,
            });
        self.bump();
    }

    /// 全文替换（字面量匹配，委托 `fdl_core::editor::find::replace_all`）。
    pub fn replace_all(&mut self, query: &str, with: &str) -> usize {
        if query.trim().is_empty() {
            return 0;
        }
        let n = fdl_core::editor::find::replace_all(&mut self.core, query, with, false).unwrap_or(0);
        if n > 0 {
            self.bump();
        }
        n
    }

    pub fn backspace(&mut self) {
        if self.try_restore_todo_brackets(false) {
            self.bump();
            return;
        }
        self.core.backspace();
        self.ensure_body_caret();
        self.bump();
    }

    pub fn delete_forward(&mut self) {
        if self.try_restore_todo_brackets(true) {
            self.bump();
            return;
        }
        self.core.delete_forward();
        self.ensure_body_caret();
        self.bump();
    }

    pub fn delete_word_back(&mut self) {
        if self.try_restore_todo_brackets(false) {
            self.bump();
            return;
        }
        self.core.delete_word_back();
        self.ensure_body_caret();
        self.bump();
    }

    pub fn indent(&mut self) {
        if self.in_table() {
            self.core.cell_step(true);
        } else {
            self.core.indent();
        }
        self.bump();
    }

    pub fn outdent(&mut self) {
        if self.in_table() {
            self.core.cell_step(false);
        } else {
            self.core.outdent();
        }
        self.bump();
    }

    // ---- 行内样式与格式刷 ----

    pub fn toggle_bold(&mut self) {
        self.core.toggle_mark(|m| m.bold, |m, v| m.bold = v);
        self.bump();
    }

    pub fn toggle_italic(&mut self) {
        self.core.toggle_mark(|m| m.italic, |m, v| m.italic = v);
        self.bump();
    }

    pub fn toggle_underline(&mut self) {
        self.core.toggle_mark(|m| m.underline, |m, v| m.underline = v);
        self.bump();
    }

    pub fn toggle_strike(&mut self) {
        self.core.toggle_mark(|m| m.strike, |m, v| m.strike = v);
        self.bump();
    }

    pub fn toggle_code(&mut self) {
        self.core.toggle_mark(|m| m.code, |m, v| m.code = v);
        self.bump();
    }

    fn apply_or_pending(&mut self, f: impl Fn(&mut Marks) + Copy) {
        if self.core.sel.is_collapsed() && self.core.extra.iter().all(Selection::is_collapsed) {
            let p = self.core.sel.head;
            let mut m = self.core.pending_marks.take().unwrap_or_else(|| {
                self.core
                    .text_of(p.block)
                    .map(|t| t.marks_at(p.offset))
                    .unwrap_or_default()
            });
            f(&mut m);
            self.core.pending_marks = Some(m);
        } else {
            self.core.apply_marks(f);
        }
        self.bump();
    }

    pub fn set_text_color(&mut self, color: Option<&str>) {
        self.apply_or_pending(|m| m.text_color = color.map(|c| ColorName(c.to_string())));
    }

    pub fn set_bg_color(&mut self, color: Option<&str>) {
        self.apply_or_pending(|m| m.bg_color = color.map(|c| ColorName(c.to_string())));
    }

    pub fn set_link(&mut self, url: Option<&str>) {
        let url = url.map(str::trim).filter(|s| !s.is_empty());
        self.apply_or_pending(|m| m.link = url.map(str::to_string));
    }

    /// 首次调用吸取当前格式并进入格式刷态（返回 `true`）；
    /// 再次调用将格式刷应用到当前选区/词语/块并退出格式刷态（返回 `false`）。
    pub fn pick_or_paint_format(&mut self) -> bool {
        if let Some(brush) = self.brush.take() {
            self.core.paint_format(&brush);
            self.bump();
            false
        } else {
            self.brush = self.core.pick_format();
            self.brush.is_some()
        }
    }

    // ---- 块转换与结构操作 ----

    pub fn turn_current_into(&mut self, kind: RichBlockKind) {
        let id = self.current_block_id();
        self.turn_block_into(id, kind);
    }

    pub fn turn_block_into(&mut self, id: BlockId, kind: RichBlockKind) {
        if id == TITLE {
            return;
        }
        self.todo_shortcut_origin = None;
        self.suppressed_todo_block = None;
        self.consume_auto_pair_left_at = None;
        if matches!(kind, RichBlockKind::Divider) {
            self.core.sel = Selection::caret(Pos::new(id, self.core.len_of(id)));
            let div_id = self
                .core
                .insert_block(Block::new(BlockKind::Divider, RichText::default()));
            let next_id = self.core.ensure_paragraph_after(div_id);
            self.core.sel = Selection::caret(Pos::new(next_id, 0));
            self.bump();
            return;
        }
        let target_kind = match kind {
            RichBlockKind::Paragraph => BlockKind::Text,
            RichBlockKind::Heading(level) => BlockKind::Heading {
                level: level.clamp(1, 6),
                seq_auto: false,
            },
            RichBlockKind::Bullet => BlockKind::Bullet,
            RichBlockKind::Ordered => BlockKind::Ordered { seq: None },
            RichBlockKind::Todo => BlockKind::Todo { done: false },
            RichBlockKind::Quote => BlockKind::Quote,
            RichBlockKind::Callout => default_callout_kind(),
            RichBlockKind::Code(lang) => BlockKind::code(lang),
            RichBlockKind::Divider => BlockKind::Divider,
        };
        self.core.turn_into(&[id], target_kind);
        self.bump();
    }

    pub fn toggle_todo(&mut self, id: BlockId) {
        self.core.toggle_todo(id);
        self.bump();
    }

    pub fn insert_table(&mut self, rows: usize, cols: usize) {
        let rows = rows.max(2);
        let cols = cols.max(2);
        let table = Table {
            col_widths: vec![Table::DEFAULT_WIDTH; cols],
            header_rows: 1,
            header_col: false,
            caption: None,
            rows: (0..rows)
                .map(|_| (0..cols).map(|_| TableCell::empty()).collect())
                .collect(),
            nowrap: Vec::new(),
        };
        let table_id = self
            .core
            .insert_block(Block::new(BlockKind::Table(table), RichText::default()));
        self.core.ensure_paragraph_after(table_id);
        self.core.cell_sel = None;
        self.core.block_sel = None;
        self.core.caret_in_cell(table_id, 0, 0);
        self.bump();
    }

    pub fn table_add_row(&mut self, below: bool) {
        let Some((table_id, r, _c)) = self.core.cell_of(self.core.sel.head.block) else {
            return;
        };
        let at = if below { r + 1 } else { r };
        self.core.table_insert(table_id, false, at);
        self.bump();
    }

    pub fn table_del_row(&mut self) {
        let Some((table_id, r, _c)) = self.core.cell_of(self.core.sel.head.block) else {
            return;
        };
        self.core.select_cells(CellSel {
            table: table_id,
            anchor: (r, 0),
            head: (r, 0),
            kind: CellSelKind::Rows,
        });
        self.core.table_delete_selected();
        self.ensure_body_caret();
        self.bump();
    }

    pub fn table_add_col(&mut self, right: bool) {
        let Some((table_id, _r, c)) = self.core.cell_of(self.core.sel.head.block) else {
            return;
        };
        let at = if right { c + 1 } else { c };
        self.core.table_insert(table_id, true, at);
        self.bump();
    }

    pub fn table_del_col(&mut self) {
        let Some((table_id, _r, c)) = self.core.cell_of(self.core.sel.head.block) else {
            return;
        };
        self.core.select_cells(CellSel {
            table: table_id,
            anchor: (0, c),
            head: (0, c),
            kind: CellSelKind::Cols,
        });
        self.core.table_delete_selected();
        self.ensure_body_caret();
        self.bump();
    }

    pub fn insert_image(&mut self, src: &str, caption: Option<&str>) {
        let mut img = Block::new(
            BlockKind::Image {
                src_kind: "src".into(),
                src: src.to_string(),
                width: None,
                height: None,
                caption: caption.map(str::to_string),
                crop: None,
                share: None,
            },
            RichText::default(),
        );
        // `Align::Center` exports standard `![alt](src)` instead of `<img align="left">`.
        img.align = fdl_core::model::Align::Center;
        let img_id = self.core.insert_block(img);
        let next_id = self.core.ensure_paragraph_after(img_id);
        self.core.sel = Selection::caret(Pos::new(next_id, 0));
        self.bump();
    }

    pub fn image_width_of(&self, block_id: BlockId) -> Option<f32> {
        let blk = self.core.block(block_id)?;
        match &blk.kind {
            BlockKind::Image { width, .. } => *width,
            _ => None,
        }
    }

    /// 设置图片块显示宽度（像素，夹取 `80.0..=1600.0` 并取整；`None` 恢复原始大小）。
    ///
    /// 直接通过 `self.core.block_mut` 更新（不能走 `turn_into`，后者对非文本块直接返回）。
    pub fn set_image_width(&mut self, block_id: BlockId, width: Option<f32>) -> bool {
        let Some(blk) = self.core.block_mut(block_id) else {
            return false;
        };
        let BlockKind::Image {
            width: w,
            height: h,
            share,
            ..
        } = &mut blk.kind
        else {
            return false;
        };
        *w = width.map(|v| v.clamp(80.0, 1600.0).round());
        *h = None;
        *share = None;
        blk.align = fdl_core::model::Align::Center;
        self.bump();
        true
    }

    /// 无损替换当前文档树中的图片 URL（覆盖独立图、行内图、子块与表格单元格，并同步修正光标偏移）。
    pub fn replace_image_url(&mut self, from_url: &str, to_url: &str) -> bool {
        if from_url.is_empty() || from_url == to_url {
            return false;
        }
        fn shift_pos(pos: &mut Pos, block_id: BlockId, us: usize, ue: usize, new_end: usize) {
            if pos.block != block_id {
                return;
            }
            if pos.offset >= ue {
                let old_len = ue - us;
                let new_len = new_end - us;
                pos.offset = pos.offset + new_len - old_len;
            } else if pos.offset > us {
                pos.offset = new_end;
            }
        }
        fn walk_blocks(
            blocks: &mut [Block],
            from_url: &str,
            to_url: &str,
            sel: &mut Selection,
        ) -> bool {
            let mut changed = false;
            for blk in blocks {
                match &mut blk.kind {
                    BlockKind::Image { src, .. } => {
                        if src == from_url {
                            *src = to_url.to_string();
                            changed = true;
                        }
                    }
                    BlockKind::Code { .. } => {}
                    BlockKind::Table(table) => {
                        for row in &mut table.rows {
                            for cell in row {
                                if walk_blocks(&mut cell.blocks, from_url, to_url, sel) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    _ => {
                        if blk.text.text.contains("![") {
                            let mut reps: Vec<(usize, usize, Marks)> = Vec::new();
                            for (range, marks) in blk.text.spans() {
                                if marks.code {
                                    continue;
                                }
                                let slice = &blk.text.text[range.clone()];
                                if !slice.contains("![") {
                                    continue;
                                }
                                for img in crate::image_store::find_inline_markdown_images(slice) {
                                    if img.url == from_url {
                                        reps.push((
                                            range.start + img.url_start,
                                            range.start + img.url_end,
                                            marks.clone(),
                                        ));
                                    }
                                }
                            }
                            if !reps.is_empty() {
                                for (us, ue, marks) in reps.into_iter().rev() {
                                    let mut ins = RichText::default();
                                    ins.push(to_url, marks);
                                    blk.text.replace(us..ue, &ins);
                                    let new_end = us + to_url.len();
                                    shift_pos(&mut sel.anchor, blk.id, us, ue, new_end);
                                    shift_pos(&mut sel.head, blk.id, us, ue, new_end);
                                }
                                changed = true;
                            }
                        }
                    }
                }
                if walk_blocks(&mut blk.children, from_url, to_url, sel) {
                    changed = true;
                }
            }
            changed
        }

        let sel = &mut self.core.sel;
        let changed = walk_blocks(&mut self.core.doc.blocks, from_url, to_url, sel);
        if changed {
            self.bump();
        }
        changed
    }

    pub fn insert_time_directive(&mut self, span: &str, desc: &str) {
        let span = span.trim();
        let span = if span.is_empty() { "@30m" } else { span };
        let desc = desc.trim();
        let line = if desc.is_empty() {
            format!("@time {span}")
        } else {
            format!("@time {span} {desc}")
        };
        let blk = Block::new(BlockKind::Bullet, RichText::plain(line));
        let id = self.core.insert_block(blk);
        self.core.caret_to_end_of(id);
        self.bump();
    }

    pub fn move_block_up(&mut self, id: BlockId) -> bool {
        let Some(path) = self.core.path(id) else {
            return false;
        };
        let Some((siblings, idx)) = siblings_at(&self.core.doc.blocks, &path) else {
            return false;
        };
        if idx == 0 {
            return false;
        }
        let target = siblings[idx - 1].id;
        self.core.move_block(id, target, false);
        self.bump();
        true
    }

    pub fn move_block_down(&mut self, id: BlockId) -> bool {
        let Some(path) = self.core.path(id) else {
            return false;
        };
        let Some((siblings, idx)) = siblings_at(&self.core.doc.blocks, &path) else {
            return false;
        };
        if idx + 1 >= siblings.len() {
            return false;
        }
        let target = siblings[idx + 1].id;
        self.core.move_block(id, target, true);
        self.bump();
        true
    }

    pub fn delete_block(&mut self, id: BlockId) {
        if id == TITLE {
            return;
        }
        // 保留 `self.anchors` 中对应条目以便撤销时无损恢复锚点；导出仅遍历活文档。
        self.core.delete_block(id);
        self.ensure_body_caret();
        self.bump();
    }

    pub fn duplicate_block(&mut self, id: BlockId) {
        if id == TITLE {
            return;
        }
        let Some(copy) = self.core.block(id).map(Block::fresh_ids) else {
            return;
        };
        let new_id = copy.id;
        self.core.checkpoint(EditKind::Other);
        self.core.break_coalescing();
        self.core.insert_after(id, copy);
        self.core.caret_to_end_of(new_id);
        self.bump();
    }

    pub fn insert_paragraph_below(&mut self, id: BlockId) {
        let next_id = self.core.insert_paragraph_after(id);
        self.core.sel = Selection::caret(Pos::new(next_id, 0));
        self.bump();
    }

    // ---- 光标导航与选区（UTF-8 字素安全） ----

    fn clamp_pos(&self, pos: Pos) -> Pos {
        match self.core.text_of(pos.block) {
            Some(t) => Pos::new(pos.block, t.text.floor_char_boundary(pos.offset.min(t.len()))),
            None => Pos::new(pos.block, 0),
        }
    }

    fn apply_head(&mut self, next: Pos, extend: bool) {
        self.core.clear_block_sel();
        self.core.cell_sel = None;
        self.core.pending_marks = None;
        let next = self.clamp_pos(next);
        if extend {
            self.core.sel.head = next;
        } else {
            self.core.sel = Selection::caret(next);
        }
    }

    fn ensure_body_caret(&mut self) {
        if self.core.doc.blocks.is_empty() {
            self.core.doc.blocks.push(Block::text(""));
        }
        if self.core.sel.head.block == TITLE {
            if let Some(u) = self.core.units().into_iter().find(|u| u.text && u.id != TITLE) {
                self.core.sel = Selection::caret(Pos::new(u.id, 0));
            }
        }
    }

    pub fn set_caret(&mut self, pos: Pos) {
        self.consume_auto_pair_left_at = None;
        if let Some(origin) = self.todo_shortcut_origin.as_mut() {
            origin.consume_next_space = false;
            if pos.block != origin.block {
                self.todo_shortcut_origin = None;
            }
        }
        self.apply_head(pos, false);
        if self.core.equation_on_leave() {
            self.bump();
        }
    }

    pub fn extend_selection_to(&mut self, pos: Pos) {
        self.apply_head(pos, true);
    }

    pub fn select_word_at(&mut self, pos: Pos) {
        self.core.clear_block_sel();
        self.core.cell_sel = None;
        self.core.pending_marks = None;
        if let Some(t) = self.core.text_of(pos.block) {
            let off = t.text.floor_char_boundary(pos.offset.min(t.len()));
            let range = word_at(&t.text, off);
            self.core.sel = Selection {
                anchor: Pos::new(pos.block, range.start),
                head: Pos::new(pos.block, range.end),
            };
        } else {
            self.core.sel = Selection::caret(Pos::new(pos.block, 0));
        }
    }

    pub fn move_caret_left(&mut self, extend: bool) {
        if !extend
            && self.core.sel.is_collapsed()
            && let Some((bid, off, ts)) = self.consume_auto_pair_left_at.take()
            && self.core.sel.head == Pos::new(bid, off)
            && ts.elapsed() <= std::time::Duration::from_millis(250)
        {
            // 吞掉 macOS/中文输入法自动配对 `【】` / `【【】】` 后紧随的单个合成左移键，避免光标错位
            return;
        }
        if !extend && !self.core.sel.is_collapsed() {
            let start = self.core.ordered().0;
            self.apply_head(start, false);
            if self.core.equation_on_leave() {
                self.bump();
            }
            return;
        }
        let head = self.clamp_pos(self.core.sel.head);
        if head.offset > 0
            && let Some(t) = self.core.text_of(head.block)
        {
            let next_off = prev_grapheme(&t.text, head.offset);
            self.apply_head(Pos::new(head.block, next_off), extend);
            if self.core.equation_on_leave() {
                self.bump();
            }
            return;
        }
        let units: Vec<_> = self
            .core
            .units()
            .into_iter()
            .filter(|u| u.id != TITLE)
            .collect();
        if let Some(idx) = units.iter().position(|u| u.id == head.block)
            && idx > 0
        {
            let cur_scope = units[idx].scope;
            let prev = units[idx - 1];
            if extend && prev.scope != cur_scope {
                return;
            }
            let off = if prev.text {
                self.core.len_of(prev.id)
            } else {
                0
            };
            self.apply_head(Pos::new(prev.id, off), extend);
            if self.core.equation_on_leave() {
                self.bump();
            }
        }
    }

    pub fn move_caret_right(&mut self, extend: bool) {
        self.consume_auto_pair_left_at = None;
        if !extend && !self.core.sel.is_collapsed() {
            let end = self.core.ordered().1;
            self.apply_head(end, false);
            if self.core.equation_on_leave() {
                self.bump();
            }
            return;
        }
        let head = self.clamp_pos(self.core.sel.head);
        if let Some(t) = self.core.text_of(head.block)
            && head.offset < t.len()
        {
            let next_off = next_grapheme(&t.text, head.offset);
            self.apply_head(Pos::new(head.block, next_off), extend);
            if self.core.equation_on_leave() {
                self.bump();
            }
            return;
        }
        let units: Vec<_> = self
            .core
            .units()
            .into_iter()
            .filter(|u| u.id != TITLE)
            .collect();
        if let Some(idx) = units.iter().position(|u| u.id == head.block)
            && idx + 1 < units.len()
        {
            let cur_scope = units[idx].scope;
            let next = units[idx + 1];
            if extend && next.scope != cur_scope {
                return;
            }
            self.apply_head(Pos::new(next.id, 0), extend);
            if self.core.equation_on_leave() {
                self.bump();
            }
        }
    }

    pub fn move_word_left(&mut self, extend: bool) {
        let head = self.clamp_pos(self.core.sel.head);
        if head.offset > 0
            && let Some(t) = self.core.text_of(head.block)
        {
            let next_off = prev_word(&t.text, head.offset);
            self.apply_head(Pos::new(head.block, next_off), extend);
            if self.core.equation_on_leave() {
                self.bump();
            }
            return;
        }
        self.move_caret_left(extend);
    }

    pub fn move_word_right(&mut self, extend: bool) {
        let head = self.clamp_pos(self.core.sel.head);
        if let Some(t) = self.core.text_of(head.block)
            && head.offset < t.len()
        {
            let next_off = next_word(&t.text, head.offset);
            self.apply_head(Pos::new(head.block, next_off), extend);
            if self.core.equation_on_leave() {
                self.bump();
            }
            return;
        }
        self.move_caret_right(extend);
    }

    pub fn move_home(&mut self, extend: bool) {
        let id = self.core.sel.head.block;
        self.apply_head(Pos::new(id, 0), extend);
        if self.core.equation_on_leave() {
            self.bump();
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        let id = self.core.sel.head.block;
        let len = self.core.len_of(id);
        self.apply_head(Pos::new(id, len), extend);
        if self.core.equation_on_leave() {
            self.bump();
        }
    }

    pub fn select_all(&mut self) {
        self.core.pending_marks = None;
        self.core.select_all();
    }

    // ---- 撤销/重做与剪贴板 ----

    pub fn undo(&mut self) -> bool {
        let changed = self.core.undo();
        if changed {
            self.todo_shortcut_origin = None;
            self.suppressed_todo_block = None;
            self.consume_auto_pair_left_at = None;
            self.core.pending_marks = None;
            self.ensure_body_caret();
            self.bump();
        }
        changed
    }

    pub fn redo(&mut self) -> bool {
        let changed = self.core.redo();
        if changed {
            self.todo_shortcut_origin = None;
            self.suppressed_todo_block = None;
            self.consume_auto_pair_left_at = None;
            self.core.pending_marks = None;
            self.ensure_body_caret();
            self.bump();
        }
        changed
    }

    pub fn copy_selection(&self) -> Option<String> {
        self.core.copied().map(|(text, _)| text)
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        let copied = self.copy_selection()?;
        if self.core.cell_sel.is_some() {
            self.core.table_clear_cells();
        } else if self.core.in_block_mode() {
            self.core.delete_selected_blocks();
        } else {
            self.core.delete_selection();
        }
        self.ensure_body_caret();
        self.bump();
        Some(copied)
    }

    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let in_plain_slot = self.core.sel.head.block == TITLE
            || self.core.is_code(self.core.sel.head.block);
        if !in_plain_slot && (looks_like_markdown_block(text) || looks_like_inline_markdown(text)) {
            let norm = normalize_gfm_inline_math(text);
            self.core.paste_markdown(&norm);
        } else {
            self.core.insert_text(text);
        }
        self.bump();
    }

    // ---- 斜杠菜单 ----

    /// 若当前处于折叠光标且非代码块内、行首或空白后输入了 `/<query>`、
    /// `、<query>`（中文顿号）或 `／<query>`（全角斜杠）
    /// （中间无空白且长度 <= 24 字符），返回 `(block_id, trigger_byte_offset, query)`。
    pub fn slash_query(&self) -> Option<(BlockId, usize, String)> {
        if !self.core.sel.is_collapsed()
            || self.core.in_block_mode()
            || self.core.cell_sel.is_some()
        {
            return None;
        }
        let p = self.core.sel.head;
        if p.block == TITLE || self.core.is_code(p.block) {
            return None;
        }
        let t = self.core.text_of(p.block)?;
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let before = &t.text[..end];
        let (slash_at, trigger_ch) = before
            .char_indices()
            .rev()
            .find(|&(_, c)| matches!(c, '/' | '、' | '／'))?;
        if !before[..slash_at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
        {
            return None;
        }
        let query = &before[slash_at + trigger_ch.len_utf8()..];
        if query.chars().any(|c| c.is_whitespace() || matches!(c, '/' | '、' | '／'))
            || query.chars().count() > 24
        {
            return None;
        }
        Some((p.block, slash_at, query.to_string()))
    }

    /// 移除当前 `/query` 并执行对应斜杠命令。
    ///
    /// 对 `SlashCommand::Image` 仅移除 `/query` 并返回 `true`，提示上层打开图片选择器。
    pub fn apply_slash_command(&mut self, cmd: SlashCommand) -> bool {
        if let Some((bid, slash_at, _)) = self.slash_query() {
            let end = self.core.sel.head.offset.min(self.core.len_of(bid));
            self.core.replace_in_block(bid, slash_at..end, "");
        }
        match cmd {
            SlashCommand::Image => {
                self.bump();
                true
            }
            SlashCommand::Paragraph => {
                self.turn_current_into(RichBlockKind::Paragraph);
                false
            }
            SlashCommand::Heading1 => {
                self.turn_current_into(RichBlockKind::Heading(1));
                false
            }
            SlashCommand::Heading2 => {
                self.turn_current_into(RichBlockKind::Heading(2));
                false
            }
            SlashCommand::Heading3 => {
                self.turn_current_into(RichBlockKind::Heading(3));
                false
            }
            SlashCommand::Todo => {
                self.turn_current_into(RichBlockKind::Todo);
                false
            }
            SlashCommand::Bullet => {
                self.turn_current_into(RichBlockKind::Bullet);
                false
            }
            SlashCommand::Ordered => {
                self.turn_current_into(RichBlockKind::Ordered);
                false
            }
            SlashCommand::Toggle => {
                self.insert_toggle();
                false
            }
            SlashCommand::Quote => {
                self.turn_current_into(RichBlockKind::Quote);
                false
            }
            SlashCommand::Callout => {
                self.turn_current_into(RichBlockKind::Callout);
                false
            }
            SlashCommand::Code => {
                self.turn_current_into(RichBlockKind::Code(String::new()));
                false
            }
            SlashCommand::Mermaid => {
                self.insert_code_template(
                    "mermaid",
                    "flowchart LR\n  A[开始] --> B{判断条件}\n  B -->|是| C[执行任务]\n  B -->|否| D[结束]",
                );
                false
            }
            SlashCommand::Graphviz => {
                self.insert_code_template(
                    "dot",
                    "digraph G {\n  rankdir=LR;\n  node [shape=box];\n  A [label=\"输入\"];\n  B [label=\"处理\"];\n  C [label=\"输出\"];\n  A -> B -> C;\n}",
                );
                false
            }
            SlashCommand::PlantUml => {
                self.insert_code_template(
                    "plantuml",
                    "@startuml\nAlice -> Bob: 发起请求\nBob --> Alice: 返回结果\n@enduml",
                );
                false
            }
            SlashCommand::Svgbob => {
                self.insert_code_template(
                    "svgbob",
                    "+--------+     +--------+\n| Client | --> | Server |\n+--------+     +--------+",
                );
                false
            }
            SlashCommand::D2 => {
                self.insert_code_template(
                    "d2",
                    "前端 -> 后端: API\n后端 -> 数据库: SQL",
                );
                false
            }
            SlashCommand::Dbml => {
                self.insert_code_template(
                    "dbml",
                    "Table notes {\n  id uuid [pk]\n  title varchar\n}\nTable tasks {\n  id uuid [pk]\n  note_id uuid [ref: > notes.id]\n}",
                );
                false
            }
            SlashCommand::WaveDrom => {
                self.insert_code_template(
                    "wavedrom",
                    "{\n  \"signal\": [\n    { \"name\": \"clk\", \"wave\": \"p......\" },\n    { \"name\": \"data\", \"wave\": \"x.34.5x\", \"data\": [\"A\", \"B\", \"C\"] }\n  ]\n}",
                );
                false
            }
            SlashCommand::ECharts => {
                self.insert_code_template(
                    "echarts",
                    "{\n  \"title\": { \"text\": \"本周工时统计\" },\n  \"xAxis\": { \"type\": \"category\", \"data\": [\"周一\", \"周二\", \"周三\", \"周四\", \"周五\"] },\n  \"yAxis\": { \"type\": \"value\" },\n  \"series\": [{ \"name\": \"小时\", \"type\": \"bar\", \"data\": [6.5, 8.0, 7.2, 6.8, 7.5] }]\n}",
                );
                false
            }
            SlashCommand::VegaLite => {
                self.insert_code_template(
                    "vega-lite",
                    "{\n  \"title\": \"模块耗时对比\",\n  \"data\": { \"values\": [\n    { \"模块\": \"笔记\", \"组\": \"本周\", \"耗时\": 4.2 },\n    { \"模块\": \"排班\", \"组\": \"本周\", \"耗时\": 3.1 },\n    { \"模块\": \"笔记\", \"组\": \"上周\", \"耗时\": 3.5 },\n    { \"模块\": \"排班\", \"组\": \"上周\", \"耗时\": 2.4 }\n  ]},\n  \"mark\": \"bar\",\n  \"encoding\": {\n    \"x\": { \"field\": \"模块\", \"type\": \"nominal\" },\n    \"y\": { \"field\": \"耗时\", \"type\": \"quantitative\" },\n    \"color\": { \"field\": \"组\", \"type\": \"nominal\" }\n  }\n}",
                );
                false
            }
            SlashCommand::Chart => {
                self.insert_code_template(
                    "chart",
                    "{\n  \"type\": \"gauge\",\n  \"title_text\": \"目标达成率\",\n  \"min\": 0,\n  \"max\": 100,\n  \"series_list\": [{ \"name\": \"完成度\", \"data\": [86] }]\n}",
                );
                false
            }
            SlashCommand::StaffMusic => {
                self.insert_code_template(
                    "abc",
                    "X:1\nT:小星星\nM:4/4\nL:1/4\nK:C\nC C G G | A A G2 | F F E E | D D C2 |",
                );
                false
            }
            SlashCommand::Equation => {
                let _ = self.insert_display_equation(r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}");
                false
            }
            SlashCommand::InlineEquation => {
                let _ = self.insert_inline_equation("E = mc^2");
                false
            }
            SlashCommand::Database => {
                self.insert_database("项目数据库", false);
                false
            }
            SlashCommand::Kanban => {
                self.insert_database("任务看板", true);
                false
            }
            SlashCommand::Table => {
                self.insert_table(3, 3);
                false
            }
            SlashCommand::Columns2 => {
                self.insert_columns(2);
                false
            }
            SlashCommand::Columns3 => {
                self.insert_columns(3);
                false
            }
            SlashCommand::Columns4 => {
                self.insert_columns(4);
                false
            }
            SlashCommand::AddColumn => {
                if !self.add_column_in_active_grid(true) {
                    self.insert_columns(2);
                }
                false
            }
            SlashCommand::Toc => {
                self.insert_toc();
                false
            }
            SlashCommand::Divider => {
                self.turn_current_into(RichBlockKind::Divider);
                false
            }
            SlashCommand::Countdown => {
                self.insert_countdown();
                false
            }
            SlashCommand::TimeEntry => {
                self.insert_time_directive("@30m", "");
                false
            }
        }
    }

    // ---- 思源对齐：双链补全 / 块折叠 / 块属性 / 大纲统计 / 文内查找 ----

    /// 若当前处于折叠光标且非代码块内、光标前存在未闭合的双链触发前缀：
    /// `[[`、`【【`、`【[`、`[【`、`（（`（思源风格中文支持；单 `【` 不触发），
    /// 返回 `(block_id, open_byte_offset, query)`。
    pub fn wikilink_query(&self) -> Option<(BlockId, usize, String)> {
        if !self.core.sel.is_collapsed()
            || self.core.in_block_mode()
            || self.core.cell_sel.is_some()
        {
            return None;
        }
        let p = self.core.sel.head;
        if p.block == TITLE || self.core.is_code(p.block) {
            return None;
        }
        let t = self.core.text_of(p.block)?;
        let end = t.text.floor_char_boundary(p.offset.min(t.len()));
        let before = &t.text[..end];
        const TRIGGERS: [(&str, &str); 5] = [
            ("[[", "]]"),
            ("【【", "】】"),
            ("【[", "】]"),
            ("[【", "]】"),
            ("（（", "））"),
        ];
        let (open_at, open_pat, close_pat) = TRIGGERS
            .iter()
            .filter_map(|&(op, cl)| before.rfind(op).map(|idx| (idx, op, cl)))
            .max_by_key(|&(idx, _, _)| idx)?;
        let query = &before[open_at + open_pat.len()..];
        if query.contains(close_pat)
            || query.contains("]]")
            || query.contains("】】")
            || query.contains("））")
            || query.contains('\n')
            || query.chars().count() > 64
        {
            return None;
        }
        Some((p.block, open_at, query.to_string()))
    }

    /// 用 `[[target_title]]` 替换当前未闭合的 `[[`/`【【`/`（（` 查询，
    /// 同时消费光标紧随其后的 IME 自动配对闭合括号，并将光标放在 `]]` 之后。
    pub fn apply_wikilink(&mut self, target_title: &str) -> bool {
        let Some((bid, open_at, _)) = self.wikilink_query() else {
            return false;
        };
        let mut end = self.core.sel.head.offset.min(self.core.len_of(bid));
        if let Some(t) = self.core.text_of(bid) {
            const WIKILINK_TRAILING_CLOSERS: &[&str] =
                &["】】", "】]", "]】", "））", "]]", "】", "）", "]"];
            let tail = &t.text[end..];
            if let Some(matched) = WIKILINK_TRAILING_CLOSERS
                .iter()
                .find(|&&c| tail.starts_with(c))
            {
                end += matched.len();
            }
        }
        let clean = target_title
            .replace(['[', ']', '【', '】', '\n', '\r'], "")
            .trim()
            .to_string();
        if clean.is_empty() {
            return false;
        }
        let replacement = format!("[[{clean}]]");
        let caret_off = open_at + replacement.len();
        self.core.replace_in_block(bid, open_at..end, &replacement);
        self.core.sel = Selection::caret(Pos::new(bid, caret_off));
        self.bump();
        true
    }

    /// 切换指定块（标题 / 列表项 / 引用 / 提示框 / 代码块）的折叠状态。
    pub fn toggle_fold(&mut self, id: BlockId) -> bool {
        let Some(blk) = self.core.block(id) else {
            return false;
        };
        let next = !blk.folded;
        if matches!(blk.kind, BlockKind::Code { .. }) {
            let changed = self.core.set_code_folded(id, next);
            if changed {
                self.bump();
            }
            return changed;
        }
        self.core.toggle_fold(id);
        self.bump();
        true
    }

    pub fn is_folded(&self, id: BlockId) -> bool {
        self.core.block(id).is_some_and(|b| b.folded)
    }

    /// 设置块级背景色（思源色板名或 `None` 清除）。
    pub fn set_block_bg(&mut self, id: BlockId, color: Option<&str>) {
        self.core
            .set_block_bg(&[id], color.map(|c| ColorName(c.to_string())));
        self.bump();
    }

    /// 修改代码块语言标签。
    pub fn set_code_lang(&mut self, id: BlockId, lang: &str) -> bool {
        let Some(blk) = self.core.block_mut(id) else {
            return false;
        };
        let BlockKind::Code { lang: cur, .. } = &mut blk.kind else {
            return false;
        };
        *cur = lang.trim().to_string();
        self.bump();
        true
    }

    /// 将当前块转换为指定语言的代码块并写入示例模板（供 `/mermaid`、`/abc` 等斜杠命令复用）。
    pub fn insert_code_template(&mut self, lang: &str, template: &str) {
        let cur = self.current_block_id();
        self.turn_block_into(cur, RichBlockKind::Code(lang.to_string()));
        let bid = self.current_block_id();
        if let Some(blk) = self.core.block_mut(bid) {
            blk.text = RichText::plain(template);
            let end = blk.text.len();
            self.core.sel = Selection::caret(Pos::new(bid, end));
        }
        self.bump();
    }

    /// 修改提示框（Callout）类型并联动更新 Emoji 图标。
    pub fn set_callout_type(&mut self, id: BlockId, md_type: &str) -> bool {
        let Some(blk) = self.core.block_mut(id) else {
            return false;
        };
        let BlockKind::Callout { md, emoji, .. } = &mut blk.kind else {
            return false;
        };
        let (norm, em) = match md_type.trim().to_ascii_lowercase().as_str() {
            "note" => ("note", "📝"),
            "warning" | "warn" => ("warning", "⚠️"),
            "important" | "imp" => ("important", "❗"),
            "caution" => ("caution", "🔥"),
            _ => ("tip", "💡"),
        };
        *md = Some(norm.to_string());
        *emoji = em.to_string();
        self.bump();
        true
    }

    /// 清除当前选区（或待输入）的全部行内格式与颜色。
    pub fn clear_inline_marks(&mut self) {
        self.apply_or_pending(|m| {
            *m = Marks::default();
        });
    }

    /// 实时文档大纲：按文档顺序返回 `(block_id, level, heading_plain_text)`。
    pub fn live_outline(&self) -> Vec<(BlockId, u8, String)> {
        fn walk(blocks: &[Block], out: &mut Vec<(BlockId, u8, String)>) {
            for b in blocks {
                if let BlockKind::Heading { level, .. } = b.kind {
                    out.push((b.id, level.clamp(1, 6), b.text.plain_text()));
                }
                walk(&b.children, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.core.doc.blocks, &mut out);
        out
    }

    /// 实时文档统计（字数 / 块数 / 待办完成度 / 双链数）。
    pub fn stats(&self) -> DocStats {
        fn walk(blocks: &[Block], st: &mut DocStats) {
            for b in blocks {
                st.blocks += 1;
                st.chars += b.text.text.chars().filter(|c| !c.is_whitespace()).count();
                if let BlockKind::Todo { done } = b.kind {
                    st.todos_total += 1;
                    if done {
                        st.todos_done += 1;
                    }
                }
                if !matches!(b.kind, BlockKind::Code { .. }) {
                    // 计入 fdl_core 已解析的 `quiet-wiki:` 双链 run
                    for (_, m) in b.text.spans() {
                        if m.link
                            .as_deref()
                            .is_some_and(|u| u.starts_with("quiet-wiki:"))
                        {
                            st.wikilinks += 1;
                        }
                    }
                    // 同时计入编辑中尚未重解析的字面量 `[[...]]`
                    let s = b.text.text.as_str();
                    let mut rest = s;
                    while let Some(a) = rest.find("[[") {
                        let after = &rest[a + 2..];
                        if let Some(e) = after.find("]]") {
                            if !after[..e].trim().is_empty() && !after[..e].contains('\n') {
                                st.wikilinks += 1;
                            }
                            rest = &after[e + 2..];
                        } else {
                            break;
                        }
                    }
                }
                walk(&b.children, st);
                if let BlockKind::Table(t) = &b.kind {
                    for cell in t.rows.iter().flatten() {
                        walk(&cell.blocks, st);
                    }
                }
            }
        }
        let mut st = DocStats::default();
        walk(&self.core.doc.blocks, &mut st);
        st
    }

    /// 文内不区分大小写查找，按文档顺序返回 `(block_id, byte_start, byte_end)`。
    pub fn find_matches(&self, query: &str) -> Vec<(BlockId, usize, usize)> {
        let q_lower = query.trim().to_lowercase();
        if q_lower.is_empty() {
            return Vec::new();
        }
        fn scan_text(bid: BlockId, text: &str, q_lower: &str, out: &mut Vec<(BlockId, usize, usize)>) {
            // 按字符逐一建立 lowercase 字节偏移映射，避免大小写变长导致越界 panic
            let mut lower = String::with_capacity(text.len());
            let mut map: Vec<(usize, usize)> = Vec::new();
            for (bi, ch) in text.char_indices() {
                let l_start = lower.len();
                for lc in ch.to_lowercase() {
                    lower.push(lc);
                }
                let l_end = lower.len();
                map.push((l_start, bi));
                let _ = l_end;
            }
            let total_orig = text.len();
            let mut offset = 0usize;
            while let Some(rel) = lower[offset..].find(q_lower) {
                let l_start = offset + rel;
                let l_end = l_start + q_lower.len();
                let i_start = map.partition_point(|(ls, _)| *ls < l_start);
                let o_start = map.get(i_start).map_or(total_orig, |(_, os)| *os);
                let i_end = map.partition_point(|(ls, _)| *ls < l_end);
                let o_end = map.get(i_end).map_or(total_orig, |(_, os)| *os);
                if o_start < o_end {
                    out.push((bid, o_start, o_end));
                }
                offset = l_end.max(offset + 1);
                while offset < lower.len() && !lower.is_char_boundary(offset) {
                    offset += 1;
                }
            }
        }
        fn walk(blocks: &[Block], q_lower: &str, out: &mut Vec<(BlockId, usize, usize)>) {
            for b in blocks {
                if b.id != TITLE && b.kind.has_text() {
                    scan_text(b.id, &b.text.text, q_lower, out);
                }
                walk(&b.children, q_lower, out);
                if let BlockKind::Table(t) = &b.kind {
                    for cell in t.rows.iter().flatten() {
                        walk(&cell.blocks, q_lower, out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.core.doc.blocks, &q_lower, &mut out);
        out
    }
}

/// 实时文档统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocStats {
    pub chars: usize,
    pub blocks: usize,
    pub todos_done: usize,
    pub todos_total: usize,
    pub wikilinks: usize,
}

#[cfg(test)]
mod rich_media_tests {
    use super::*;

    #[test]
    fn typing_inline_dollar_converts_to_equation() {
        let mut sess = RichEditorSession::from_markdown("", "测试");
        for ch in "$E = mc^2$".chars() {
            sess.insert_text(&ch.to_string());
        }
        let has_eq = sess.doc().blocks.iter().any(|b| {
            b.text
                .spans()
                .any(|(_, m)| m.inline.as_ref().and_then(fdl_core::model::Inline::equation) == Some("E = mc^2"))
        });
        assert!(has_eq, "expected inline equation run from $E = mc^2$");
    }

    #[test]
    fn slash_commands_insert_mermaid_and_abc_code_blocks() {
        let mut sess = RichEditorSession::from_markdown("", "测试");
        assert!(!sess.apply_slash_command(SlashCommand::Mermaid));
        let b0 = sess
            .doc()
            .blocks
            .iter()
            .find(|b| b.id != TITLE)
            .expect("mermaid block");
        assert!(matches!(&b0.kind, BlockKind::Code { lang, .. } if lang == "mermaid"));
        assert!(b0.text.text.contains("flowchart"));

        let mut sess2 = RichEditorSession::from_markdown("", "乐谱");
        assert!(!sess2.apply_slash_command(SlashCommand::StaffMusic));
        let b1 = sess2
            .doc()
            .blocks
            .iter()
            .find(|b| b.id != TITLE)
            .expect("abc block");
        assert!(matches!(&b1.kind, BlockKind::Code { lang, .. } if lang == "abc"));
        assert!(b1.text.text.contains("K:C"));
    }

    #[test]
    fn inline_equation_typing_paste_and_leave_work_cleanly() {
        fn has_eq(sess: &RichEditorSession, expected: &str) -> bool {
            sess.doc().blocks.iter().any(|b| {
                b.text.spans().any(|(_, m)| {
                    m.inline.as_ref().and_then(fdl_core::model::Inline::equation)
                        == Some(expected)
                })
            })
        }

        // 1. 中文紧贴 `$...$`
        let mut s1 = RichEditorSession::from_markdown("", "中文公式");
        for ch in r"公式$\sum_{i=1}^n x_i^2$".chars() {
            s1.insert_text(&ch.to_string());
        }
        assert!(has_eq(&s1, r"\sum_{i=1}^n x_i^2"), "cjk-adjacent inline equation failed");

        // 2. GFM $`...`$
        let mut s2 = RichEditorSession::from_markdown("", "GFM公式");
        for ch in r"$`\sum_{i=1}^n x_i^2`$".chars() {
            s2.insert_text(&ch.to_string());
        }
        assert!(has_eq(&s2, r"\sum_{i=1}^n x_i^2"), "gfm backtick inline equation failed");

        // 3. 未闭合 `$` 内含 `*` 不得被斜体吞掉
        let mut s3 = RichEditorSession::from_markdown("", "乘号");
        for ch in "$2*x*y$".chars() {
            s3.insert_text(&ch.to_string());
        }
        assert!(has_eq(&s3, "2*x*y"), "asterisk inside math must not italicize");

        // 4. 单行粘贴行内公式、GFM 公式与行内代码
        let mut s4 = RichEditorSession::from_markdown("", "粘贴公式");
        s4.paste_text(r"$\sum_{i=1}^n x_i^2$");
        assert!(has_eq(&s4, r"\sum_{i=1}^n x_i^2"), "paste single-line inline math failed");

        let mut s5 = RichEditorSession::from_markdown("", "粘贴GFM");
        s5.paste_text(r"$`\alpha+\beta`$");
        assert!(has_eq(&s5, r"\alpha+\beta"), "paste single-line GFM math failed");

        let mut s6 = RichEditorSession::from_markdown("", "粘贴代码");
        s6.paste_text("`fn main()`");
        let has_code_run = s6.doc().blocks.iter().any(|b| {
            b.text
                .spans()
                .any(|(r, m)| m.code && &b.text.text[r.clone()] == "fn main()")
        });
        assert!(has_code_run, "paste single-line inline code failed");

        // 5. 代码块内粘贴保持原样，不得转成公式
        let mut s7 = RichEditorSession::from_markdown("", "代码块粘贴");
        s7.turn_current_into(RichBlockKind::Code("rust".to_string()));
        s7.paste_text(r"$\sum_{i=1}^n x_i^2$");
        let code_blk = s7
            .doc()
            .blocks
            .iter()
            .find(|b| b.id != TITLE)
            .expect("code block");
        assert_eq!(code_blk.text.text, r"$\sum_{i=1}^n x_i^2$");
        assert!(!has_eq(&s7, r"\sum_{i=1}^n x_i^2"));

        // 6. 先输入 `$$` 再移入输入公式并离开（equation_on_leave）
        let mut s8 = RichEditorSession::from_markdown("", "离开转换");
        s8.insert_text("$");
        s8.insert_text("$");
        s8.move_caret_left(false);
        for ch in "x^2+1".chars() {
            s8.insert_text(&ch.to_string());
        }
        assert!(!has_eq(&s8, "x^2+1"), "should wait until caret leaves pair");
        s8.move_end(false);
        assert!(has_eq(&s8, "x^2+1"), "equation_on_leave should convert after leaving");
    }
}
