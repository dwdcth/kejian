//! Super Productivity 风格快捷语法实时预览条与 `#标签` / `+项目` / `@时间` 自动补全组件。
//!
//! 可复用于：
//! 1. 时间记录弹窗（描述框）
//! 2. 工作台快速添加任务栏
//! 3. 时间轴顶栏快速开表栏
//! 4. 全局命令面板（`⌘K`）

use cpui::{Color, IconName, Style, Tone, Ui};
use kejian_core::short_syntax::{parse_rich, ParseContext, QuickParseResult};
use kejian_core::Id;

use crate::state::ProjectVm;
use crate::theme::inner_card_style;

/// 输入框末尾正在键入的快捷语法触发器。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveTrigger {
    Tag {
        prefix: String,
        token_start: usize,
    },
    Project {
        prefix: String,
        token_start: usize,
    },
    Time {
        prefix: String,
        token_start: usize,
    },
    DeadlineOrPriority {
        prefix: String,
        token_start: usize,
        marker: char,
    },
    Estimate {
        prefix: String,
        token_start: usize,
    },
    Recurrence {
        prefix: String,
        token_start: usize,
    },
}

/// 自动补全弹窗交互返回值（由调用方在闭包外统一应用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutocompleteOutcome {
    pub completed: bool,
    pub selected_project_id: Option<Id>,
    pub create_project_name: Option<String>,
    pub refocus_input: bool,
}

fn is_boundary_before_marker(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ',' | '，' | '、' | '；' | ';' | '（' | '(' | '【' | '[' | '{'
        )
}

fn normalize_marker(c: char) -> Option<char> {
    match c {
        '#' | '＃' => Some('#'),
        '+' | '＋' => Some('+'),
        '@' | '＠' => Some('@'),
        '!' | '！' => Some('!'),
        '^' | '＾' => Some('^'),
        '~' | '～' => Some('~'),
        '*' | '＊' => Some('*'),
        _ => None,
    }
}

fn build_trigger(marker: char, prefix: String, token_start: usize) -> Option<ActiveTrigger> {
    if marker == '+' && (prefix.starts_with('+') || prefix.starts_with('＋')) {
        return None;
    }
    if marker == '^' && (prefix.starts_with("t_") || prefix.starts_with("e_")) {
        return None;
    }
    Some(match marker {
        '#' => ActiveTrigger::Tag {
            prefix,
            token_start,
        },
        '+' => ActiveTrigger::Project {
            prefix,
            token_start,
        },
        '@' => ActiveTrigger::Time {
            prefix,
            token_start,
        },
        '!' | '^' => ActiveTrigger::DeadlineOrPriority {
            prefix,
            token_start,
            marker,
        },
        '~' => ActiveTrigger::Estimate {
            prefix,
            token_start,
        },
        '*' => ActiveTrigger::Recurrence {
            prefix,
            token_start,
        },
        _ => return None,
    })
}

/// 从输入末尾检测正在键入的 `#` / `+` / `@` / `!` / `^` / `~` / `*` 补全触发器（支持中文逗号与全角符号，排除邮箱/URL/`C++`/D13 锚点）。
pub fn detect_active_trigger(input: &str) -> Option<ActiveTrigger> {
    let bytes = input.len();
    if bytes == 0 {
        return None;
    }
    // 若已进入行内备注（` // ` / ` :: `），不再触发任务元数据补全。
    if kejian_core::short_syntax::split_inline_note(input).1.is_some()
        || input.ends_with(" //")
        || input.ends_with(" ::")
        || input.ends_with(" ：：")
    {
        return None;
    }
    // 向前回扫当前 token 直到空白或常见分隔标点。
    let mut scan = bytes;
    while scan > 0 {
        let ch = input[..scan].chars().next_back()?;
        if ch.is_whitespace()
            || matches!(
                ch,
                ',' | '，' | '、' | '；' | ';' | '（' | '(' | '【' | '[' | '{' | '）' | ')' | '】' | ']' | '}' | '。'
            )
        {
            break;
        }
        scan -= ch.len_utf8();
    }
    let token = &input[scan..];
    if let Some(first) = token.chars().next()
        && let Some(marker) = normalize_marker(first)
    {
        let prev_ok = scan == 0
            || input[..scan]
                .chars()
                .next_back()
                .is_some_and(is_boundary_before_marker);
        if prev_ok {
            let prefix = token[first.len_utf8()..].to_string();
            return build_trigger(marker, prefix, scan);
        }
    }
    // 支持全角标记符（＃/＋/＠/！/＾/～/＊）紧跟中文字符书写（如 `"整理＋刻"`），避免误伤邮箱、`C++` 与 URL。
    if let Some((rel_idx, fw)) = token
        .char_indices()
        .rev()
        .find(|(_, c)| matches!(c, '＃' | '＋' | '＠' | '！' | '＾' | '～' | '＊'))
    {
        let abs_idx = scan + rel_idx;
        let marker = normalize_marker(fw)?;
        let prev_ok = input[..abs_idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && normalize_marker(c) != Some(marker));
        if prev_ok {
            let prefix = token[rel_idx + fw.len_utf8()..].to_string();
            return build_trigger(marker, prefix, abs_idx);
        }
    }
    None
}

/// 将 `token_start..` 替换为 `replacement` 并补尾随空格（保留原位置全角标记，避免 `"整理+刻简"` 丢失词边界）。
pub fn apply_completion(input: &mut String, token_start: usize, replacement: &str) {
    if token_start <= input.len() && input.is_char_boundary(token_start) {
        let orig_marker = input[token_start..].chars().next();
        input.truncate(token_start);
        if let (Some(om), Some(rm)) = (orig_marker, replacement.chars().next())
            && matches!(om, '＃' | '＋' | '＠' | '！' | '＾' | '～' | '＊')
            && normalize_marker(om) == normalize_marker(rm)
        {
            input.push(om);
            input.push_str(&replacement[rm.len_utf8()..]);
        } else {
            input.push_str(replacement);
        }
        input.push(' ');
    }
}

/// 项目匹配：精确大小写无关优先，其次 ≥2 字符唯一前缀匹配（与后端 `resolve_or_create_project` 一致）。
pub fn match_project<'a>(projects: &'a [ProjectVm], query: &str) -> Option<&'a ProjectVm> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    if let Some(exact) = projects.iter().find(|p| p.name.eq_ignore_ascii_case(q)) {
        return Some(exact);
    }
    if q.chars().count() >= 2 {
        let lower = q.to_lowercase();
        let hits: Vec<&ProjectVm> = projects
            .iter()
            .filter(|p| p.name.to_lowercase().starts_with(&lower))
            .collect();
        if hits.len() == 1 {
            return Some(hits[0]);
        }
    }
    None
}

/// 构造当前本地时间的 `ParseContext`。
pub fn local_parse_context() -> ParseContext {
    let local_now = chrono::Local::now();
    ParseContext::new(
        local_now.date_naive(),
        chrono::Utc::now(),
        *local_now.offset(),
    )
}

/// 汇总现有配色规则、时间块、任务与笔记中的去重标签列表。
pub fn collect_known_tags_from_snap(snap: &crate::state::WorkspaceSnapshot) -> Vec<String> {
    let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for k in snap.timeline_color_prefs.tag_colors.keys() {
        let nk = crate::state::TimelineColorPrefs::normalize_tag_key(k);
        if !nk.is_empty() {
            map.entry(nk.clone()).or_insert(nk);
        }
    }
    for b in &snap.timeline_blocks {
        for tg in &b.tags {
            let nk = crate::state::TimelineColorPrefs::normalize_tag_key(tg);
            if !nk.is_empty() {
                map.entry(nk).or_insert_with(|| tg.clone());
            }
        }
    }
    for tk in &snap.tasks {
        for tg in &tk.tags {
            let nk = crate::state::TimelineColorPrefs::normalize_tag_key(tg);
            if !nk.is_empty() {
                map.entry(nk).or_insert_with(|| tg.clone());
            }
        }
    }
    for n in &snap.notes {
        for tg in &n.tags {
            let nk = crate::state::TimelineColorPrefs::normalize_tag_key(tg);
            if !nk.is_empty() {
                map.entry(nk).or_insert_with(|| tg.clone());
            }
        }
    }
    map.into_values().collect()
}

const PRIORITY_SUGGESTIONS: &[(&str, &str)] = &[
    ("!1", "高优"),
    ("!2", "中优"),
    ("!3", "低优"),
];

const DEADLINE_SUGGESTIONS: &[(&str, &str)] = &[
    ("今天", "当日截止"),
    ("明天", "次日截止"),
    ("周五", "本周五"),
    ("下周一", "下周"),
    ("月底", "月末"),
];

const ESTIMATE_SUGGESTIONS: &[(&str, &str)] = &[
    ("15m", "15分钟"),
    ("30m", "半小时"),
    ("45m", "45分钟"),
    ("1h", "1小时"),
    ("1.5h", "1.5小时"),
    ("2h", "2小时"),
    ("4h", "半天"),
];

const RECURRENCE_SUGGESTIONS: &[(&str, &str)] = &[
    ("每天", "每日重复"),
    ("工作日", "周一至五"),
    ("每周", "每周重复"),
    ("每周一三五", "隔日"),
    ("每月", "每月重复"),
    ("每月1号", "月初"),
];

/// 高频自然语言时间与重复规则快捷建议。
const NL_TIME_SUGGESTIONS: &[(&str, &str)] = &[
    ("今天", "当日"),
    ("明天", "次日"),
    ("后天", "+2天"),
    ("现在", "立即开始"),
    ("明天下午3点", "定时"),
    ("下午2点到4点", "时间段"),
    ("下周一", "下周"),
    ("3天后", "相对"),
    ("半小时后", "相对"),
    ("月底", "月末"),
    ("每天", "重复"),
    ("工作日", "重复"),
    ("每周一三五", "重复"),
];

/// 通过 CPUI 文本请求原子替换当前补全段并追加单个尾随空格，同时把光标移至空格后并保持聚焦。
fn commit_completion(
    ui: &mut Ui<'_>,
    input_resp: &cpui::Response,
    input: &str,
    token_start: usize,
    caret_end: usize,
    token: &str,
) {
    if token_start <= caret_end
        && caret_end <= input.len()
        && input.is_char_boundary(token_start)
        && input.is_char_boundary(caret_end)
    {
        let replace_end = if input[caret_end..].starts_with(' ') {
            caret_end + 1
        } else {
            caret_end
        };
        let rendered = if let (Some(om), Some(rm)) = (
            input[token_start..].chars().next(),
            token.chars().next(),
        ) && matches!(om, '＃' | '＋' | '＠' | '！' | '＾' | '～' | '＊')
            && normalize_marker(om) == normalize_marker(rm)
        {
            format!("{om}{} ", &token[rm.len_utf8()..])
        } else {
            format!("{token} ")
        };
        ui.replace_text(input_resp, token_start..replace_end, &rendered);
        ui.focus(input_resp);
    }
}

/// 渲染紧凑的 `#标签` / `+项目` / `@时间` 自动补全候选条（无外层弹窗干扰）。
pub fn render_autocomplete_popup(
    ui: &mut Ui<'_>,
    id_prefix: &str,
    input_resp: &cpui::Response,
    input: &str,
    projects: &[ProjectVm],
    known_tags: &[String],
    allow_tab_accept: bool,
    ctx: &ParseContext,
) -> AutocompleteOutcome {
    let mut out = AutocompleteOutcome::default();
    let input_focused = input_resp.focused();
    let caret_end = ui
        .text_selection(input_resp)
        .map(|s| s.caret.min(input.len()))
        .filter(|&c| input.is_char_boundary(c))
        .unwrap_or(input.len());
    let Some(trigger) = detect_active_trigger(&input[..caret_end]) else {
        return out;
    };

    let t = ui.theme();
    let border = t.border;
    let tab_pressed = allow_tab_accept && input_focused && ui.key_pressed(cpui::Key::Tab);
    let enter_pressed = allow_tab_accept && input_focused && ui.key_pressed(cpui::Key::Enter);
    let accept_pressed = tab_pressed || enter_pressed;
    let consume_accept = |ui: &mut Ui<'_>| {
        if tab_pressed {
            ui.take_key(cpui::Key::Tab);
        }
        if enter_pressed {
            ui.take_key(cpui::Key::Enter);
        }
    };

    match trigger {
        ActiveTrigger::Project {
            prefix,
            token_start,
        } => {
            let q = prefix.trim();
            let q_lower = q.to_lowercase();
            let matches: Vec<&ProjectVm> = projects
                .iter()
                .filter(|p| q_lower.is_empty() || p.name.to_lowercase().contains(&q_lower))
                .take(6)
                .collect();
            let exact_exists = !q.is_empty()
                && projects.iter().any(|p| p.name.eq_ignore_ascii_case(q));

            if accept_pressed {
                if let Some(first) = matches.first() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("+{}", first.name),
                    );
                    out.completed = true;
                    out.selected_project_id = Some(first.id);
                    out.refocus_input = true;
                    return out;
                } else if !q.is_empty() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("+{q}"),
                    );
                    out.completed = true;
                    out.create_project_name = Some(q.to_string());
                    out.refocus_input = true;
                    return out;
                } else if tab_pressed {
                    ui.take_key(cpui::Key::Tab);
                    return out;
                }
            }

            let mut pick_proj: Option<(Id, String)> = None;
            let mut pick_create: Option<String> = None;
            ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Folder).size(12).text_color(t.accent);
                    ui.text("项目补全（点击或按 Tab 补全）").text_size(11).muted();
                });
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    for p in &matches {
                        let pcol = Color::hex(p.color);
                        ui.key(format!("{id_prefix}-proj-{}", p.id), |ui| {
                            let ((), resp) = ui
                                .container(
                                    Style::row()
                                        .px(7)
                                        .py(3)
                                        .gap(5)
                                        .items_center()
                                        .rounded(t.radius_sm)
                                        .bg(t.surface)
                                        .border(1, border),
                                )
                                .children_with_response(|ui| {
                                    ui.container(Style::row().w(8).h(8).rounded(4).bg(pcol))
                                        .children(|_| {});
                                    ui.text(format!("+{}", p.name)).text_sm().font_medium();
                                });
                            if resp.clicked() {
                                pick_proj = Some((p.id, p.name.clone()));
                            }
                        });
                    }
                    if !q.is_empty() && !exact_exists {
                        ui.key(format!("{id_prefix}-proj-new"), |ui| {
                            if ui
                                .button(format!("+ 新建项目「{q}」"))
                                .primary()
                                .small()
                                .clicked()
                            {
                                pick_create = Some(q.to_string());
                            }
                        });
                    }
                });
            });
            if let Some((pid, pname)) = pick_proj {
                commit_completion(
                    ui,
                    input_resp,
                    input,
                    token_start,
                    caret_end,
                    &format!("+{pname}"),
                );
                out.completed = true;
                out.selected_project_id = Some(pid);
                out.refocus_input = true;
            } else if let Some(new_name) = pick_create {
                commit_completion(
                    ui,
                    input_resp,
                    input,
                    token_start,
                    caret_end,
                    &format!("+{new_name}"),
                );
                out.create_project_name = Some(new_name);
                out.completed = true;
                out.refocus_input = true;
            }
        }
        ActiveTrigger::Tag {
            prefix,
            token_start,
        } => {
            let q = prefix.trim();
            let q_lower = q.to_lowercase();
            let matches: Vec<&String> = known_tags
                .iter()
                .filter(|tg| q_lower.is_empty() || tg.to_lowercase().contains(&q_lower))
                .take(8)
                .collect();
            if matches.is_empty() && q.is_empty() {
                return out;
            }

            if accept_pressed {
                if let Some(first) = matches.first() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("#{first}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if !q.is_empty() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("#{q}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if tab_pressed {
                    ui.take_key(cpui::Key::Tab);
                    return out;
                }
            }

            let mut pick_tag: Option<String> = None;
            ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("标签补全（点击或按 Tab 补全）").text_size(11).muted();
                });
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    for tg in &matches {
                        ui.key(format!("{id_prefix}-tag-{tg}"), |ui| {
                            if ui.button(format!("#{tg}")).outline().small().clicked() {
                                pick_tag = Some((*tg).clone());
                            }
                        });
                    }
                    if !q.is_empty() && !matches.iter().any(|x| x.eq_ignore_ascii_case(q)) {
                        ui.badge(format!("新标签：#{q}")).tone(Tone::Warning);
                    }
                });
            });
            if let Some(tg) = pick_tag {
                commit_completion(
                    ui,
                    input_resp,
                    input,
                    token_start,
                    caret_end,
                    &format!("#{tg}"),
                );
                out.completed = true;
                out.refocus_input = true;
            }
        }
        ActiveTrigger::Time {
            prefix,
            token_start,
        } => {
            let q = prefix.trim();
            let q_lower = q.to_lowercase();
            let live_parsed = if !q.is_empty() {
                let probe = parse_rich(&format!("@{q}"), ctx);
                probe
                    .nl_time_label
                    .or_else(|| {
                        probe
                            .recurrence_rule
                            .as_deref()
                            .and_then(|r| kejian_core::recurrence::format_recurrence_label(Some(r)))
                            .map(|lbl| format!("重复：{lbl}"))
                    })
            } else {
                None
            };
            let matches: Vec<(&str, &str)> = NL_TIME_SUGGESTIONS
                .iter()
                .copied()
                .filter(|(kw, _)| q_lower.is_empty() || kw.to_lowercase().contains(&q_lower))
                .take(8)
                .collect();

            if accept_pressed {
                if let Some((first, _)) = matches.first() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("@{first}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if live_parsed.is_some() && !q.is_empty() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("@{q}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if tab_pressed {
                    ui.take_key(cpui::Key::Tab);
                    return out;
                }
            }

            let mut pick_time: Option<&'static str> = None;
            ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        ui.text("自然语言时间（支持中英文，如 @明天下午3点 / @2pm to 4pm）")
                            .text_size(11)
                            .muted()
                            .truncate();
                        if let Some(ref preview) = live_parsed {
                            ui.badge(format!("→ {preview}")).tone(Tone::Success);
                        }
                    });
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    for (kw, hint) in &matches {
                        ui.key(format!("{id_prefix}-tm-{kw}"), |ui| {
                            if ui
                                .button(format!("@{kw} · {hint}"))
                                .outline()
                                .small()
                                .clicked()
                            {
                                pick_time = Some(*kw);
                            }
                        });
                    }
                });
            });
            if let Some(kw) = pick_time {
                commit_completion(
                    ui,
                    input_resp,
                    input,
                    token_start,
                    caret_end,
                    &format!("@{kw}"),
                );
                out.completed = true;
                out.refocus_input = true;
            }
        }
        ActiveTrigger::DeadlineOrPriority {
            prefix,
            token_start,
            marker,
        } => {
            let q = prefix.trim();
            let q_lower = q.to_lowercase();
            let live_dl = (!q.is_empty()).then(|| {
                let probe = parse_rich(&format!("^{q}"), ctx);
                probe
                    .directive
                    .deadline
                    .map(|d| d.format("%m/%d").to_string())
            }).flatten();
            let is_prio_tok = marker == '!'
                && matches!(
                    q_lower.as_str(),
                    "1" | "2" | "3" | "高" | "中" | "低" | "high" | "med" | "low" | "top" | "置顶"
                );
            let mut items: Vec<(String, &'static str)> = Vec::new();
            if marker == '!' {
                for (tok, hint) in PRIORITY_SUGGESTIONS {
                    let body = tok.strip_prefix('!').unwrap_or(tok);
                    if q_lower.is_empty()
                        || body.contains(&q_lower)
                        || hint.contains(q)
                    {
                        items.push(((*tok).to_string(), *hint));
                    }
                }
            }
            for (kw, hint) in DEADLINE_SUGGESTIONS {
                if q_lower.is_empty() || kw.to_lowercase().contains(&q_lower) {
                    items.push((format!("{marker}{kw}"), *hint));
                }
            }

            if accept_pressed {
                if let Some((first_tok, _)) = items.first() {
                    consume_accept(ui);
                    commit_completion(ui, input_resp, input, token_start, caret_end, first_tok);
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if (live_dl.is_some() || is_prio_tok) && !q.is_empty() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("{marker}{q}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if tab_pressed {
                    ui.take_key(cpui::Key::Tab);
                    return out;
                }
            }

            let mut pick_tok: Option<String> = None;
            ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        let label = if marker == '!' {
                            "优先级 / 截止日期（如 !1 高优 · !周五 · Tab 补全）"
                        } else {
                            "截止日期（如 ^周五 · ^月底 · ^top 置顶 · Tab 补全）"
                        };
                        ui.text(label).text_size(11).muted().truncate();
                        if let Some(ref dl) = live_dl {
                            ui.badge(format!("→ 截止 {dl}")).tone(Tone::Danger);
                        }
                    });
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    for (tok, hint) in &items {
                        ui.key(format!("{id_prefix}-dp-{tok}"), |ui| {
                            if ui
                                .button(format!("{tok} · {hint}"))
                                .outline()
                                .small()
                                .clicked()
                            {
                                pick_tok = Some(tok.clone());
                            }
                        });
                    }
                });
            });
            if let Some(tok) = pick_tok {
                commit_completion(ui, input_resp, input, token_start, caret_end, &tok);
                out.completed = true;
                out.refocus_input = true;
            }
        }
        ActiveTrigger::Estimate {
            prefix,
            token_start,
        } => {
            let q = prefix.trim();
            let q_lower = q.to_lowercase();
            let valid_dur = (!q.is_empty())
                .then(|| kejian_core::short_syntax::parse_duration(q))
                .flatten();
            let matches: Vec<(&str, &str)> = ESTIMATE_SUGGESTIONS
                .iter()
                .copied()
                .filter(|(kw, _)| q_lower.is_empty() || kw.to_lowercase().contains(&q_lower))
                .collect();

            if accept_pressed {
                if let Some((first, _)) = matches.first() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("~{first}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if valid_dur.is_some() && !q.is_empty() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("~{q}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if tab_pressed {
                    ui.take_key(cpui::Key::Tab);
                    return out;
                }
            }

            let mut pick_est: Option<&'static str> = None;
            ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        ui.text("预估时长（如 ~30m · ~1.5h · ~30m/1h · Tab 补全）")
                            .text_size(11)
                            .muted()
                            .truncate();
                        if let Some(m) = valid_dur {
                            ui.badge(format!(
                                "→ {}",
                                kejian_core::short_syntax::format_duration(m)
                            ))
                            .tone(Tone::Accent);
                        }
                    });
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    for (kw, hint) in &matches {
                        ui.key(format!("{id_prefix}-est-{kw}"), |ui| {
                            if ui
                                .button(format!("~{kw} · {hint}"))
                                .outline()
                                .small()
                                .clicked()
                            {
                                pick_est = Some(*kw);
                            }
                        });
                    }
                });
            });
            if let Some(kw) = pick_est {
                commit_completion(
                    ui,
                    input_resp,
                    input,
                    token_start,
                    caret_end,
                    &format!("~{kw}"),
                );
                out.completed = true;
                out.refocus_input = true;
            }
        }
        ActiveTrigger::Recurrence {
            prefix,
            token_start,
        } => {
            let q = prefix.trim();
            let q_lower = q.to_lowercase();
            let matches: Vec<(&str, &str)> = RECURRENCE_SUGGESTIONS
                .iter()
                .copied()
                .filter(|(kw, _)| q_lower.is_empty() || kw.to_lowercase().contains(&q_lower))
                .collect();

            if accept_pressed {
                if let Some((first, _)) = matches.first() {
                    consume_accept(ui);
                    commit_completion(
                        ui,
                        input_resp,
                        input,
                        token_start,
                        caret_end,
                        &format!("*{first}"),
                    );
                    out.completed = true;
                    out.refocus_input = true;
                    return out;
                } else if tab_pressed {
                    ui.take_key(cpui::Key::Tab);
                    return out;
                }
            }

            let mut pick_rec: Option<&'static str> = None;
            ui.container(inner_card_style(&t).p(6).gap(4)).children(|ui| {
                ui.text("重复规则（如 *每天 · *工作日 · *每周一三五 · Tab 补全）")
                    .text_size(11)
                    .muted();
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    for (kw, hint) in &matches {
                        ui.key(format!("{id_prefix}-rec-{kw}"), |ui| {
                            if ui
                                .button(format!("*{kw} · {hint}"))
                                .outline()
                                .small()
                                .clicked()
                            {
                                pick_rec = Some(*kw);
                            }
                        });
                    }
                });
            });
            if let Some(kw) = pick_rec {
                commit_completion(
                    ui,
                    input_resp,
                    input,
                    token_start,
                    caret_end,
                    &format!("*{kw}"),
                );
                out.completed = true;
                out.refocus_input = true;
            }
        }
    }

    out
}

/// 渲染已识别快捷语法元数据的实时胶囊预览条（`+项目`、`#标签`、`@自然时间`、`!截止`、估时/已用、重复、优先级）。
pub fn render_parsed_preview_strip(
    ui: &mut Ui<'_>,
    parsed: &QuickParseResult,
    projects: &[ProjectVm],
    show_empty_tag: bool,
) {
    let has_any = parsed.directive.project.is_some()
        || !parsed.directive.tags.is_empty()
        || parsed.nl_time_label.is_some()
        || parsed.directive.deadline.is_some()
        || parsed.directive.estimate_minutes.is_some()
        || parsed.spent_minutes.is_some()
        || parsed.recurrence_rule.is_some()
        || parsed.priority.is_some()
        || parsed.add_to_top
        || parsed.note.is_some();

    if !has_any && !show_empty_tag {
        return;
    }

    ui.flow().w_fill().gap(4).items_center().children(|ui| {
        if let Some(ref pname) = parsed.directive.project {
            if let Some(matched) = match_project(projects, pname) {
                ui.badge(format!("+{}", matched.name)).tone(Tone::Accent);
            } else {
                ui.badge(format!("+{pname}（将自动新建）"))
                    .tone(Tone::Success);
            }
        }

        if parsed.directive.tags.is_empty() {
            if show_empty_tag {
                ui.badge("#未分类").tone(Tone::Neutral);
            }
        } else {
            for tg in &parsed.directive.tags {
                ui.badge(format!("#{tg}")).tone(Tone::Warning);
            }
        }

        if let Some(ref label) = parsed.nl_time_label {
            let icon = if parsed.directive.time.is_some() {
                "⏱"
            } else {
                "📅"
            };
            ui.badge(format!("{icon} {label}")).tone(Tone::Accent);
        }

        if let Some(dl) = parsed.directive.deadline {
            ui.badge(format!("截止 {}", dl.format("%m/%d")))
                .tone(Tone::Danger);
        }

        match (parsed.spent_minutes, parsed.directive.estimate_minutes) {
            (Some(sp), Some(est)) => {
                ui.badge(format!(
                    "已用 {sp}m / 估时 {}",
                    kejian_core::short_syntax::format_duration(est)
                ))
                .tone(Tone::Neutral);
            }
            (None, Some(est)) => {
                ui.badge(format!(
                    "估时 {}",
                    kejian_core::short_syntax::format_duration(est)
                ))
                .tone(Tone::Neutral);
            }
            _ => {}
        }

        if let Some(ref rr) = parsed.recurrence_rule
            && let Some(lbl) = kejian_core::recurrence::format_recurrence_label(Some(rr))
        {
            ui.badge(format!("↻ {lbl}")).tone(Tone::Success);
        }

        if let Some(prio) = parsed.priority {
            let (lbl, tone) = if prio >= 800 {
                ("高优", Tone::Danger)
            } else if prio >= 600 {
                ("中优", Tone::Warning)
            } else {
                ("低优", Tone::Neutral)
            };
            ui.badge(lbl).tone(tone);
        }

        if parsed.add_to_top {
            ui.badge("↑ 置顶").tone(Tone::Accent);
        }

        if parsed.note.is_some() {
            ui.badge("含备注").tone(Tone::Neutral);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn detect_active_trigger_handles_cjk_comma_and_safety_guards() {
        assert_eq!(
            detect_active_trigger("编程，#rust +重构"),
            Some(ActiveTrigger::Project {
                prefix: "重构".into(),
                token_start: "编程，#rust ".len(),
            })
        );
        assert_eq!(
            detect_active_trigger("写代码，#ru"),
            Some(ActiveTrigger::Tag {
                prefix: "ru".into(),
                token_start: "写代码，".len(),
            })
        );
        assert_eq!(
            detect_active_trigger("开会 @明"),
            Some(ActiveTrigger::Time {
                prefix: "明".into(),
                token_start: "开会 ".len(),
            })
        );
        assert_eq!(
            detect_active_trigger("整理＋刻"),
            Some(ActiveTrigger::Project {
                prefix: "刻".into(),
                token_start: "整理".len(),
            })
        );
        // 保护邮箱、C++、D13 锚点、行内备注与末尾已闭合空格
        assert_eq!(detect_active_trigger("alice@example.com"), None);
        assert_eq!(detect_active_trigger("C++"), None);
        assert_eq!(detect_active_trigger("写代码 +重构 "), None);
        assert_eq!(detect_active_trigger("任务 ^t_abc123"), None);
        assert_eq!(detect_active_trigger("任务 // 备注 #no"), None);
        assert_eq!(
            detect_active_trigger("修Bug !"),
            Some(ActiveTrigger::DeadlineOrPriority {
                prefix: "".into(),
                token_start: "修Bug ".len(),
                marker: '!',
            })
        );
        assert_eq!(
            detect_active_trigger("截止 ^周"),
            Some(ActiveTrigger::DeadlineOrPriority {
                prefix: "周".into(),
                token_start: "截止 ".len(),
                marker: '^',
            })
        );
        assert_eq!(
            detect_active_trigger("估时 ~30"),
            Some(ActiveTrigger::Estimate {
                prefix: "30".into(),
                token_start: "估时 ".len(),
            })
        );
        assert_eq!(
            detect_active_trigger("晨读 *每"),
            Some(ActiveTrigger::Recurrence {
                prefix: "每".into(),
                token_start: "晨读 ".len(),
            })
        );
    }

    #[test]
    fn apply_completion_and_match_project_work() {
        let mut s = "编程，#rust +重".to_string();
        let trig = detect_active_trigger(&s).unwrap();
        if let ActiveTrigger::Project { token_start, .. } = trig {
            apply_completion(&mut s, token_start, "+重构引擎");
        }
        assert_eq!(s, "编程，#rust +重构引擎 ");

        let projects = vec![
            ProjectVm {
                id: Uuid::from_u128(1),
                name: "刻简工作台".into(),
                color: 0x3B63D6,
                is_billable: true,
                task_count: 1,
            },
            ProjectVm {
                id: Uuid::from_u128(2),
                name: "重构引擎".into(),
                color: 0x0D9488,
                is_billable: false,
                task_count: 0,
            },
        ];
        assert_eq!(match_project(&projects, "刻简").unwrap().id, Uuid::from_u128(1));
        assert_eq!(match_project(&projects, "重构引擎").unwrap().id, Uuid::from_u128(2));
        assert!(match_project(&projects, "未知").is_none());
    }

    #[test]
    fn tab_autocomplete_appends_space_moves_caret_and_keeps_focus() {
        use chrono::{FixedOffset, NaiveDate, TimeZone, Utc};
        use cpui::{App, Context, Key, Offscreen};

        struct Harness {
            draft: String,
            focus_req: bool,
            projects: Vec<ProjectVm>,
            tags: Vec<String>,
            ctx: ParseContext,
            last_outcome: AutocompleteOutcome,
            last_caret: Option<usize>,
            last_focused: bool,
        }

        impl App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w_fill().gap(6).children(|ui| {
                    let resp = ui.text_input(&mut self.draft).w_fill().response();
                    if self.focus_req {
                        ui.focus(&resp);
                        self.focus_req = false;
                    }
                    let outcome = render_autocomplete_popup(
                        ui,
                        "test-ac",
                        &resp,
                        &self.draft,
                        &self.projects,
                        &self.tags,
                        true,
                        &self.ctx,
                    );
                    if outcome.completed {
                        self.last_outcome = outcome;
                    }
                    self.last_caret = ui.text_selection(&resp).map(|s| s.caret);
                    self.last_focused = resp.focused();
                    let _ = ui.button("next");
                });
            }
        }

        let proj_id = Uuid::from_u128(1);
        let projects = vec![ProjectVm {
            id: proj_id,
            name: "刻简工作台".into(),
            color: 0x3B63D6,
            is_billable: true,
            task_count: 1,
        }];
        let tags = vec!["rust".into()];
        let parse_ctx = ParseContext::new(
            NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 30, 4, 0, 0).unwrap(),
            FixedOffset::east_opt(8 * 3600).unwrap(),
        );

        let cases: [(&str, &str, Option<Id>, Option<&str>); 11] = [
            ("写代码 #ru", "写代码 #rust ", None, None),
            ("写代码 #newtag", "写代码 #newtag ", None, None),
            ("任务 +刻简", "任务 +刻简工作台 ", Some(proj_id), None),
            ("整理＋刻", "整理＋刻简工作台 ", Some(proj_id), None),
            ("任务 +重构", "任务 +重构 ", None, Some("重构")),
            ("开会 @明", "开会 @明天 ", None, None),
            ("开会 @明天下午2点到4点", "开会 @明天下午2点到4点 ", None, None),
            ("紧急 !1", "紧急 !1 ", None, None),
            ("截止 ^周", "截止 ^周五 ", None, None),
            ("估时 ~30", "估时 ~30m ", None, None),
            ("晨读 *工", "晨读 *工作日 ", None, None),
        ];

        for (initial, expected, expected_proj, expected_create) in cases {
            let mut app = Harness {
                draft: initial.into(),
                focus_req: true,
                projects: projects.clone(),
                tags: tags.clone(),
                ctx: parse_ctx,
                last_outcome: AutocompleteOutcome::default(),
                last_caret: None,
                last_focused: false,
            };
            let mut target = Offscreen::new(640.0, 240.0, 1.0).expect("offscreen");
            let mut ctx = Context::new(crate::theme::build_theme(false, 0x3B63D6, false));
            // 第 1 帧建立布局并聚焦输入框
            ctx.frame(&mut target, &mut app);
            assert!(app.last_focused, "input should be focused before Tab for {initial}");
            // 第 2 帧按 Tab 触发自动补全
            ctx.input.push_key(Key::Tab);
            ctx.frame(&mut target, &mut app);
            // 第 3 帧稳定状态检查光标与焦点未跳走
            ctx.frame(&mut target, &mut app);

            assert_eq!(app.draft, expected, "draft mismatch for {initial}");
            if initial == "整理＋刻" {
                let parsed = kejian_core::short_syntax::parse_rich(&app.draft, &parse_ctx);
                assert_eq!(parsed.directive.title, "整理");
                assert_eq!(parsed.directive.project.as_deref(), Some("刻简工作台"));
            }
            assert_eq!(
                app.last_caret,
                Some(app.draft.len()),
                "caret must sit after trailing space for {initial}"
            );
            assert!(app.last_focused, "focus must stay inside input after Tab for {initial}");
            assert_eq!(app.last_outcome.selected_project_id, expected_proj, "proj id for {initial}");
            assert_eq!(
                app.last_outcome.create_project_name.as_deref(),
                expected_create,
                "create proj name for {initial}"
            );
        }
    }
}
