//! 全局模态弹窗收口：冲突裁决弹窗、AI 变更批量确认弹窗、Quick Syntax 速查弹窗。
//!
//! 遵循 CPUI 0.4.3 规范：
//! - 一次性 bool 触发器（`show_*_modal`）消费一次后调用 `ui.open_dialog(...)`；
//! - `App::ui` 在调用本函数前记录 `modal_was_open`，阻止 `Esc` 误隐藏主窗。

use cpui::{Color, IconName, Key, Shortcut, Sizing, Style, Tone, Ui};
use kejian_core::{Id, Resolution};

use crate::app::KejianApp;
use crate::state::Tab;
use crate::theme::{divider_h, inner_card_style, risk_tone};

pub const DLG_CONFLICT: &str = "kejian-conflict-modal";
pub const DLG_SYNC_BIND_CHOICE: &str = "kejian-sync-bind-choice-modal";
pub const DLG_AI_CONFIRM: &str = "kejian-ai-confirm-modal";
pub const DLG_HELP: &str = "kejian-help-modal";
pub const DLG_COMMAND_PALETTE: &str = "kejian-command-palette";
pub const DLG_TIME_RECORD_EDIT: &str = "kejian-time-record-edit";
pub const DLG_TIMELINE_COLORS: &str = "kejian-timeline-colors-modal";
pub const DLG_QUICK_NOTE: &str = "kejian-quick-note-sheet";
pub const DLG_TASK_DETAIL: &str = "kejian-task-detail-sheet";
pub const DLG_LEFT_NAV_SHEET: &str = "kejian-left-nav-sheet";
pub const DLG_RIGHT_PANEL_SHEET: &str = "kejian-right-panel-sheet";
pub const DLG_AI_GOAL_PLANNER: &str = "kejian-ai-goal-planner";
pub const DLG_EQUATION_EDIT: &str = "kejian-equation-edit-modal";

/// 时间记录弹窗「自动开始计时」复选框切换时的模式推导：
/// - 取消勾选 → `AlreadyDone`
/// - 勾选且选中过去日期，或今日早于当前 5 分钟以上 → `StartedEarlier`（保留用户已填起止日期与开始时间）
/// - 其他（今日临近时刻、未来日期或日期/时间无法解析）→ `StartNow`
pub(crate) fn resolve_auto_timer_toggle_mode(
    auto_timer: bool,
    date_str: &str,
    start_hhmm: &str,
    today: chrono::NaiveDate,
    now_m: i32,
) -> crate::state::TimeRecordMode {
    if !auto_timer {
        return crate::state::TimeRecordMode::AlreadyDone;
    }
    let picked_date = chrono::NaiveDate::parse_from_str(date_str.trim(), "%Y-%m-%d").ok();
    let picked_start = crate::timeline_canvas::parse_hhmm(start_hhmm);
    match (picked_date, picked_start) {
        (Some(d), Some(sm)) if d < today || (d == today && sm < now_m - 5) => {
            crate::state::TimeRecordMode::StartedEarlier
        }
        _ => crate::state::TimeRecordMode::StartNow,
    }
}

pub fn any_open(ui: &Ui<'_>) -> bool {
    ui.is_dialog_open(DLG_CONFLICT)
        || ui.is_dialog_open(DLG_SYNC_BIND_CHOICE)
        || ui.is_dialog_open(DLG_AI_CONFIRM)
        || ui.is_dialog_open(DLG_HELP)
        || ui.is_dialog_open(DLG_COMMAND_PALETTE)
        || ui.is_dialog_open(DLG_TIME_RECORD_EDIT)
        || ui.is_dialog_open(DLG_TIMELINE_COLORS)
        || ui.is_dialog_open(DLG_QUICK_NOTE)
        || ui.is_dialog_open(DLG_TASK_DETAIL)
        || ui.is_dialog_open(DLG_LEFT_NAV_SHEET)
        || ui.is_dialog_open(DLG_RIGHT_PANEL_SHEET)
        || ui.is_dialog_open(DLG_AI_GOAL_PLANNER)
        || ui.is_dialog_open(DLG_EQUATION_EDIT)
}

pub fn render_all(app: &mut KejianApp, ui: &mut Ui<'_>) {
    render_conflict_modal(app, ui);
    render_sync_bind_choice_modal(app, ui);
    render_ai_confirm_modal(app, ui);
    render_help_modal(app, ui);
    render_command_palette(app, ui);
    render_time_record_modal(app, ui);
    render_timeline_colors_modal(app, ui);
    render_quick_note_sheet(app, ui);
    render_task_detail_sheet(app, ui);
    render_left_nav_sheet(app, ui);
    render_right_panel_sheet(app, ui);
    render_ai_goal_planner_modal(app, ui);
    render_equation_edit_modal(app, ui);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    SwitchTab(Tab),
    OpenNote(Id),
    OpenTask(Id),
    OpenDailyNote,
    FocusQuickCapture,
    PreviewSchedule,
    CreateNote(Option<String>),
    ToggleTimer,
    ToggleFocus,
    ToggleDark,
    SyncNow,
    ShowHelp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteEntry {
    pub label: String,
    pub hint: String,
    pub badge: &'static str,
    pub action: PaletteAction,
}

/// 零克隆直扫快照切片构建命令面板条目（供 1.4 万+ 笔记大库按 `(notes_rev, tasks_rev, query)` 缓存复用）。
pub fn build_palette_entries_from_snap(
    query: &str,
    notes: &[crate::state::NoteVm],
    tasks: &[crate::state::TaskVm],
) -> Vec<PaletteEntry> {
    build_palette_entries_with_meta(query, notes, tasks, None)
}

/// 同 [`build_palette_entries_from_snap`]，允许传入懒加载缓存的 [`crate::state::NoteSearchMeta`]，
/// 支持多词 AND 与拼音检索（笔记仅匹配标题、标签与拼音，不受 `body_loaded` 影响）。
pub fn build_palette_entries_with_meta(
    query: &str,
    notes: &[crate::state::NoteVm],
    tasks: &[crate::state::TaskVm],
    note_meta: Option<&[crate::state::NoteSearchMeta]>,
) -> Vec<PaletteEntry> {
    let q_trim = query.trim();
    let q_lower = q_trim.to_lowercase();
    let pq = crate::state::ParsedQuery::parse(q_trim);

    let mut out = Vec::with_capacity(22);
    let core_commands: [(&str, &str, PaletteAction); 9] = [
        ("新建笔记", "⌘N", PaletteAction::CreateNote(None)),
        ("打开今日日记", "日记", PaletteAction::OpenDailyNote),
        ("聚焦快速录入", "⌘L", PaletteAction::FocusQuickCapture),
        ("预览自动排班", "排班", PaletteAction::PreviewSchedule),
        ("开始 / 停止计时器", "计时", PaletteAction::ToggleTimer),
        ("切换专注写作模式", "⌘.", PaletteAction::ToggleFocus),
        ("切换明暗主题", "主题", PaletteAction::ToggleDark),
        ("立即双向同步", "同步", PaletteAction::SyncNow),
        ("快捷键与语法速查", "⌘/", PaletteAction::ShowHelp),
    ];
    for (label, hint, action) in core_commands {
        if pq.matches_pair_uncached(label, hint) {
            out.push(PaletteEntry {
                label: label.to_string(),
                hint: hint.to_string(),
                badge: "命令",
                action,
            });
        }
    }

    let mut exact_note = false;
    let mut note_count = 0usize;
    let max_notes = if pq.is_empty() { 6 } else { 22 };
    for (idx, n) in notes.iter().enumerate() {
        if n.is_folder {
            continue;
        }
        if !q_lower.is_empty() && !exact_note && n.title.to_lowercase() == q_lower {
            exact_note = true;
        }
        if note_count < max_notes && pq.matches_note_meta_only(n, note_meta.and_then(|m| m.get(idx)))
        {
            out.push(PaletteEntry {
                label: n.title.clone(),
                hint: if n.tags.is_empty() {
                    "打开笔记".into()
                } else {
                    n.tags
                        .iter()
                        .take(4)
                        .map(|t| format!("#{t}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                },
                badge: "笔记",
                action: PaletteAction::OpenNote(n.id),
            });
            note_count += 1;
        }
        if note_count >= max_notes && (pq.is_empty() || exact_note) {
            break;
        }
    }

    let mut task_count = 0usize;
    let max_tasks = if pq.is_empty() { 6 } else { 22 };
    for tk in tasks {
        if pq.is_empty() && tk.status == kejian_core::TaskStatus::Done {
            continue;
        }
        if crate::state::matches_task_filter(tk, crate::state::TaskFilter::All, q_trim) {
            out.push(PaletteEntry {
                label: tk.title.clone(),
                hint: tk.project_name.clone(),
                badge: "任务",
                action: PaletteAction::OpenTask(tk.id),
            });
            task_count += 1;
            if task_count >= max_tasks {
                break;
            }
        }
    }

    let tab_commands: [(&str, &str, PaletteAction); 8] = [
        ("前往：时间轴（全屏周视图）", "Alt+1", PaletteAction::SwitchTab(Tab::Timeline)),
        ("前往：工作台（任务 × 时间轴）", "Alt+2", PaletteAction::SwitchTab(Tab::Tasks)),
        ("前往：排班与甘特图", "Alt+3", PaletteAction::SwitchTab(Tab::Schedule)),
        ("前往：笔记", "Alt+4", PaletteAction::SwitchTab(Tab::Notes)),
        ("前往：报表", "Alt+5", PaletteAction::SwitchTab(Tab::Reports)),
        ("前往：AI 助手", "Alt+6", PaletteAction::SwitchTab(Tab::Ai)),
        ("前往：同步与冲突", "Alt+7", PaletteAction::SwitchTab(Tab::SyncConflicts)),
        ("前往：设置", "Alt+8", PaletteAction::SwitchTab(Tab::Settings)),
    ];
    for (label, hint, action) in tab_commands {
        if pq.matches_pair_uncached(label, hint) {
            out.push(PaletteEntry {
                label: label.to_string(),
                hint: hint.to_string(),
                badge: "页面",
                action,
            });
        }
    }

    if !q_trim.is_empty() && !exact_note {
        out.push(PaletteEntry {
            label: format!("+ 新建笔记「{q_trim}」"),
            hint: "回车创建并打开".into(),
            badge: "新建",
            action: PaletteAction::CreateNote(Some(q_trim.to_string())),
        });
    }

    out.truncate(22);
    out
}

/// 纯函数：按查询词过滤命令面板条目（快速命令 + 笔记 + 任务 + 8 大页面 + 新建兜底）。
pub fn build_palette_entries(
    query: &str,
    notes: &[(Id, String, Vec<String>)],
    tasks: &[(Id, String, String, bool)],
) -> Vec<PaletteEntry> {
    let q_trim = query.trim();
    let q_lower = q_trim.to_lowercase();
    let pq = crate::state::ParsedQuery::parse(q_trim);

    let mut out = Vec::new();
    let core_commands: [(&str, &str, PaletteAction); 9] = [
        ("新建笔记", "⌘N", PaletteAction::CreateNote(None)),
        ("打开今日日记", "日记", PaletteAction::OpenDailyNote),
        ("聚焦快速录入", "⌘L", PaletteAction::FocusQuickCapture),
        ("预览自动排班", "排班", PaletteAction::PreviewSchedule),
        ("开始 / 停止计时器", "计时", PaletteAction::ToggleTimer),
        ("切换专注写作模式", "⌘.", PaletteAction::ToggleFocus),
        ("切换明暗主题", "主题", PaletteAction::ToggleDark),
        ("立即双向同步", "同步", PaletteAction::SyncNow),
        ("快捷键与语法速查", "⌘/", PaletteAction::ShowHelp),
    ];
    for (label, hint, action) in core_commands {
        if pq.matches_pair_uncached(label, hint) {
            out.push(PaletteEntry {
                label: label.to_string(),
                hint: hint.to_string(),
                badge: "命令",
                action,
            });
        }
    }

    let mut exact_note = false;
    let mut note_count = 0usize;
    for (id, title, tags) in notes {
        if !q_lower.is_empty() && title.to_lowercase() == q_lower {
            exact_note = true;
        }
        let title_low = title.to_lowercase();
        let tags_low: Vec<String> = tags.iter().map(|t| t.to_lowercase()).collect();
        let hit_note = pq.is_empty()
            || pq.terms.iter().zip(pq.term_can_pinyin.iter()).all(|(t, &can_py)| {
                if let Some(tag_q) = kejian_notes::fdl_core::search::tag_term(t) {
                    let tag_py = crate::state::is_pinyin_token(tag_q);
                    return tags_low.iter().zip(tags.iter()).any(|(tl, orig)| {
                        tl.contains(tag_q)
                            || (tag_py && kejian_notes::fdl_core::spell::matches(orig, tag_q))
                    });
                }
                title_low.contains(t.as_str())
                    || (can_py && kejian_notes::fdl_core::spell::matches(title, t))
                    || tags_low.iter().zip(tags.iter()).any(|(tl, orig)| {
                        tl.contains(t.as_str())
                            || (can_py && kejian_notes::fdl_core::spell::matches(orig, t))
                    })
            });
        if hit_note {
            if note_count < 6 || !pq.is_empty() {
                out.push(PaletteEntry {
                    label: title.clone(),
                    hint: if tags.is_empty() {
                        "打开笔记".into()
                    } else {
                        tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ")
                    },
                    badge: "笔记",
                    action: PaletteAction::OpenNote(*id),
                });
                note_count += 1;
            }
        }
    }

    let mut task_count = 0usize;
    for (id, title, proj_name, done) in tasks {
        if pq.is_empty() && *done {
            continue;
        }
        if pq.matches_pair_uncached(title, proj_name) {
            if task_count < 6 || !pq.is_empty() {
                out.push(PaletteEntry {
                    label: title.clone(),
                    hint: proj_name.clone(),
                    badge: "任务",
                    action: PaletteAction::OpenTask(*id),
                });
                task_count += 1;
            }
        }
    }

    let tab_commands: [(&str, &str, PaletteAction); 8] = [
        ("前往：时间轴（全屏周视图）", "Alt+1", PaletteAction::SwitchTab(Tab::Timeline)),
        ("前往：工作台（任务 × 时间轴）", "Alt+2", PaletteAction::SwitchTab(Tab::Tasks)),
        ("前往：排班与甘特图", "Alt+3", PaletteAction::SwitchTab(Tab::Schedule)),
        ("前往：笔记", "Alt+4", PaletteAction::SwitchTab(Tab::Notes)),
        ("前往：报表", "Alt+5", PaletteAction::SwitchTab(Tab::Reports)),
        ("前往：AI 助手", "Alt+6", PaletteAction::SwitchTab(Tab::Ai)),
        ("前往：同步与冲突", "Alt+7", PaletteAction::SwitchTab(Tab::SyncConflicts)),
        ("前往：设置", "Alt+8", PaletteAction::SwitchTab(Tab::Settings)),
    ];
    for (label, hint, action) in tab_commands {
        if pq.matches_pair_uncached(label, hint) {
            out.push(PaletteEntry {
                label: label.to_string(),
                hint: hint.to_string(),
                badge: "页面",
                action,
            });
        }
    }

    if !q_trim.is_empty() && !exact_note {
        out.push(PaletteEntry {
            label: format!("+ 新建笔记「{q_trim}」"),
            hint: "回车创建并打开".into(),
            badge: "新建",
            action: PaletteAction::CreateNote(Some(q_trim.to_string())),
        });
    }

    out.truncate(22);
    out
}

fn dialog_header(ui: &mut Ui<'_>, title: &str, badge: Option<&str>) -> bool {
    let mut clicked_close = false;
    ui.row()
        .w_fill()
        .items_center()
        .justify_between()
        .gap(8)
        .children(|ui| {
            if cfg!(target_os = "macos") {
                ui.row().gap(6).items_center().children(|ui| {
                    if ui.button("×").ghost().small().clicked() {
                        clicked_close = true;
                    }
                    ui.text(title).text_sm().font_semibold();
                });
                if let Some(b) = badge {
                    ui.badge(b).tone(Tone::Accent);
                }
            } else {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text(title).text_sm().font_semibold();
                    if let Some(b) = badge {
                        ui.badge(b).tone(Tone::Accent);
                    }
                });
                if ui.button("×").ghost().small().clicked() {
                    clicked_close = true;
                }
            }
        });
    clicked_close
}

fn render_conflict_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_conflict_modal {
        app.show_conflict_modal = false;
        ui.open_dialog(DLG_CONFLICT);
    }

    let sel_id = app
        .selected_conflict_id
        .or_else(|| app.snap.conflicts.first().map(|c| c.id));
    let Some(idx) = sel_id.and_then(|id| app.snap.conflicts.iter().position(|c| c.id == id)) else {
        if ui.is_dialog_open(DLG_CONFLICT) {
            ui.close_dialog(DLG_CONFLICT);
        }
        return;
    };

    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let cid = app.snap.conflicts[idx].id;
    let title = app.snap.conflicts[idx].title.clone();
    let is_note = app.snap.conflicts[idx].is_note;
    let is_delete_conflict = app.snap.conflicts[idx]
        .fields
        .iter()
        .any(|f| f.field == "(delete)");

    let mut resolve_action: Option<(Id, Resolution)> = None;
    let mut close_now = false;
    let conflict_body_h = (ui.window_size().1 - 270.0).clamp(200.0, 420.0);
    let remaining_badge = (app.snap.conflicts.len() > 1)
        .then(|| format!("剩余 {} 条", app.snap.conflicts.len()));

    ui.dialog(DLG_CONFLICT).children(|ui| {
        ui.column().w_fill().gap(10).children(|ui| {
            if dialog_header(
                ui,
                &format!("同步冲突可视化裁决 · {title}"),
                remaining_badge.as_deref(),
            ) {
                close_now = true;
            }
            ui.text("对比基准 / 本机 / 远端三方快照：未勾选项保留本机值，勾选项采纳远端值；笔记冲突可直接手工合并正文。")
                .text_sm()
                .muted();
            divider_h(ui, border);

                ui.scroll().w_fill().h(conflict_body_h).children(|ui| {
                    ui.column().w_fill().gap(10).children(|ui| {
                        for field in &mut app.snap.conflicts[idx].fields {
                            ui.key(format!("m-{}", field.field), |ui| {
                                ui.container(inner_card_style(&t).p(9).gap(6)).children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .justify_between()
                                        .children(|ui| {
                                            ui.badge(&field.field).primary();
                                            ui.checkbox(&mut field.pick_remote, "采用远端");
                                        });
                                    ui.row().w_fill().gap(6).items_stretch().children(|ui| {
                                        mini_col(ui, "基准版本", &field.base, t.surface, border);
                                        mini_col(ui, "本机版本", &field.local, accent.alpha(0.09), accent.alpha(0.4));
                                        mini_col(ui, "远端版本", &field.remote, Color::hex(0xD97706).alpha(0.09), Color::hex(0xD97706).alpha(0.4));
                                    });
                                });
                            });
                        }

                        if is_delete_conflict {
                            ui.alert("检测到删除冲突，不支持字段级合并；请选择“保留本地”或“采用远端”。")
                                .warning();
                        }

                        if is_note && !is_delete_conflict {
                            ui.text("合并后笔记正文：").text_sm().font_semibold();
                            ui.textarea(&mut app.snap.conflicts[idx].merged_note_body)
                                .mono()
                                .multiline(4);
                        }
                    });
                });

                divider_h(ui, border);
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("取消").ghost().small().clicked() {
                        close_now = true;
                    }
                    if ui.button("保留本地").outline().small().clicked() {
                        resolve_action = Some((cid, Resolution::KeepLocal));
                    }
                    if ui.button("采用远端").outline().small().clicked() {
                        resolve_action = Some((cid, Resolution::KeepRemote));
                    }
                    if ui
                        .button("应用合并")
                        .primary()
                        .small()
                        .icon(IconName::Check)
                        .disabled(is_delete_conflict)
                        .clicked()
                        && !is_delete_conflict
                    {
                        let mut fields = serde_json::Map::new();
                        for f in &app.snap.conflicts[idx].fields {
                            let val_str = if f.pick_remote { &f.remote } else { &f.local };
                            let parsed = serde_json::from_str(val_str)
                                .unwrap_or_else(|_| serde_json::Value::String(val_str.clone()));
                            fields.insert(f.field.clone(), parsed);
                        }
                        let note_body =
                            is_note.then(|| app.snap.conflicts[idx].merged_note_body.clone());
                        resolve_action = Some((cid, Resolution::Merge { fields, note_body }));
                    }
                });
            });
        });

    if let Some((id, res)) = resolve_action {
        app.resolve_conflict(id, res);
        if app.snap.conflicts.is_empty() {
            ui.close_dialog(DLG_CONFLICT);
        }
    } else if close_now {
        ui.close_dialog(DLG_CONFLICT);
    }
}

fn render_sync_bind_choice_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_sync_bind_choice_modal {
        app.show_sync_bind_choice_modal = false;
        ui.open_dialog(DLG_SYNC_BIND_CHOICE);
    }

    let Some(choice) = app.pending_sync_bind_choice.clone() else {
        if ui.is_dialog_open(DLG_SYNC_BIND_CHOICE) {
            ui.close_dialog(DLG_SYNC_BIND_CHOICE);
        }
        return;
    };

    let t = ui.theme();
    let border = t.border;
    let max_body_h = (ui.window_size().1 - 280.0).clamp(180.0, 380.0);
    let est_body_h = if choice.remote_orgs.is_empty() {
        170.0
    } else {
        235.0 + choice.remote_orgs.len() as f32 * 42.0
    };
    let body_h = est_body_h.min(max_body_h);
    let mut close_now = false;
    let mut publish_now = false;
    let mut switch_target: Option<Id> = None;

    let publish_btn_label = if choice.sync_after_bind {
        "发布当前空间并同步"
    } else {
        "发布并绑定当前空间"
    };
    let switch_btn_label = if choice.sync_after_bind {
        "切换并同步"
    } else {
        "绑定并切换"
    };

    ui.dialog(DLG_SYNC_BIND_CHOICE).children(|ui| {
        ui.column().w_fill().gap(10).children(|ui| {
            if dialog_header(ui, "选择远端同步空间", Some(&choice.remote_user_name)) {
                close_now = true;
            }
            ui.text(format!(
                "当前本地空间「{}」尚未出现在远端账号中，不会自动切换走你的工作空间。",
                choice.local_org_name
            ))
            .text_sm()
            .muted();
            divider_h(ui, border);

            ui.scroll().w_fill().h(body_h).children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    ui.container(inner_card_style(&t).w_fill().p(10).gap(8))
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .gap(8)
                                .children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.badge("推荐").tone(Tone::Success);
                                        ui.text(format!(
                                            "发布当前空间「{}」",
                                            choice.local_org_name
                                        ))
                                        .text_sm()
                                        .font_semibold()
                                        .truncate();
                                    });
                                    ui.text(format!("{} 条本地数据", choice.local_item_count))
                                        .text_sm()
                                        .muted()
                                        .mono();
                                });
                            ui.text(
                                "在远端保留当前空间名称、UUID 和全部本地笔记/任务/图片，并将本地归属对齐到该远端账号，不会切换工作空间。",
                            )
                            .text_sm()
                            .muted();
                            ui.row().w_fill().justify_end().children(|ui| {
                                if ui
                                    .button(publish_btn_label)
                                    .primary()
                                    .small()
                                    .icon(IconName::Upload)
                                    .clicked()
                                {
                                    publish_now = true;
                                }
                            });
                        });

                    if !choice.remote_orgs.is_empty() {
                        ui.container(inner_card_style(&t).w_fill().p(10).gap(8))
                            .children(|ui| {
                                ui.text("或切换到远端已有空间（不迁移当前本地空间数据）")
                                    .text_sm()
                                    .font_semibold();
                                for ro in &choice.remote_orgs {
                                    ui.key(ro.id, |ui| {
                                        ui.row()
                                            .w_fill()
                                            .items_center()
                                            .justify_between()
                                            .gap(8)
                                            .children(|ui| {
                                                ui.row().gap(6).items_center().children(|ui| {
                                                    ui.text(&ro.name)
                                                        .text_sm()
                                                        .font_semibold()
                                                        .truncate();
                                                    ui.badge(crate::theme::role_label_zh(&ro.role))
                                                        .tone(Tone::Neutral);
                                                });
                                                if ui
                                                    .button(switch_btn_label)
                                                    .outline()
                                                    .small()
                                                    .clicked()
                                                {
                                                    switch_target = Some(ro.id);
                                                }
                                            });
                                    });
                                }
                            });
                    }
                });
            });

            divider_h(ui, border);
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").ghost().small().clicked() {
                    close_now = true;
                }
            });
        });
    });

    let dismissed = ui.dialog_dismissed(DLG_SYNC_BIND_CHOICE);
    if publish_now {
        app.publish_local_org_and_bind(
            choice.remote_url,
            choice.token,
            choice.local_org_id,
            choice.sync_after_bind,
        );
        app.pending_sync_bind_choice = None;
        ui.close_dialog(DLG_SYNC_BIND_CHOICE);
    } else if let Some(target_org_id) = switch_target {
        app.bind_existing_remote_org(
            choice.remote_url,
            choice.token,
            target_org_id,
            choice.sync_after_bind,
        );
        app.pending_sync_bind_choice = None;
        ui.close_dialog(DLG_SYNC_BIND_CHOICE);
    } else if close_now || dismissed {
        app.pending_sync_bind_choice = None;
        ui.close_dialog(DLG_SYNC_BIND_CHOICE);
    }
}

fn mini_col(ui: &mut Ui<'_>, tag: &str, content: &str, bg: Color, border: Color) {
    ui.container(
        Style::column()
            .w_fill()
            .p(7)
            .gap(2)
            .bg(bg)
            .border(1, border)
            .rounded(6),
    )
    .children(|ui| {
        ui.text(tag).text_sm().muted().font_semibold().mono();
        ui.text(content).text_sm().mono();
    });
}

fn render_ai_confirm_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_ai_confirm_modal {
        app.show_ai_confirm_modal = false;
        ui.open_dialog(DLG_AI_CONFIRM);
    }

    let t = ui.theme();
    let border = t.border;
    let mut confirm_now = false;
    let mut reject_now = false;
    let mut close_now = false;
    let ai_body_h = (ui.window_size().1 - 260.0).clamp(200.0, 420.0);

    ui.dialog(DLG_AI_CONFIRM).children(|ui| {
        ui.column().w_fill().gap(10).children(|ui| {
            if dialog_header(ui, "确认 AI 写操作变更预览", None) {
                close_now = true;
            }
            ui.text("请仔细核对即将执行的写操作。勾选的项目将落库并记录审计日志；取消勾选的项目会被跳过并标记为已拒绝。")
                .text_sm()
                .muted();
            divider_h(ui, border);

                ui.scroll().w_fill().h(ai_body_h).children(|ui| {
                    ui.column().w_fill().gap(10).children(|ui| {
                        for act in &mut app.snap.ai_pending {
                            let (tone, rlabel) = risk_tone(act.risk);
                            ui.key(format!("dlg-ai-{}", act.id), |ui| {
                                ui.container(inner_card_style(&t).p(10).gap(6)).children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .justify_between()
                                        .children(|ui| {
                                            ui.checkbox(
                                                &mut act.checked,
                                                crate::theme::tool_label_zh(&act.tool_name).0,
                                            );
                                            ui.badge(rlabel).tone(tone);
                                        });
                                    ui.text(&act.summary).text_sm().font_semibold();
                                    ui.container(
                                        Style::column()
                                            .w_fill()
                                            .p(7)
                                            .bg(t.surface)
                                            .border(1, border)
                                            .rounded(t.radius_sm),
                                    )
                                    .children(|ui| {
                                        ui.text(&act.diff_preview).text_sm().mono();
                                    });
                                });
                            });
                        }
                    });
                });

                divider_h(ui, border);
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("稍后处理").ghost().small().clicked() {
                        close_now = true;
                    }
                    if ui.button("全部拒绝").outline().small().clicked() {
                        reject_now = true;
                    }
                    if ui
                        .button("确认执行已选")
                        .primary()
                        .small()
                        .icon(IconName::ShieldCheck)
                        .clicked()
                    {
                        confirm_now = true;
                    }
                });
            });
        });

    if confirm_now {
        ui.close_dialog(DLG_AI_CONFIRM);
        app.confirm_selected_ai_actions();
    } else if reject_now {
        ui.close_dialog(DLG_AI_CONFIRM);
        app.reject_all_ai_actions();
    } else if close_now {
        ui.close_dialog(DLG_AI_CONFIRM);
    }
}

fn render_help_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_help_modal {
        app.show_help_modal = false;
        ui.open_dialog(DLG_HELP);
    }

    let t = ui.theme();
    let mut close_now = false;
    let help_body_h = (ui.window_size().1 - 230.0).clamp(220.0, 460.0);
    ui.dialog(DLG_HELP).children(|ui| {
        ui.column().w_fill().gap(8).children(|ui| {
            if dialog_header(ui, "快速录入语法与快捷键速查", None) {
                close_now = true;
            }
            ui.scroll().w_fill().h(help_body_h).children(|ui| {
                    ui.column().w_fill().gap(8).children(|ui| {
                        help_row(ui, "+项目 / ＋项目", "归属项目（支持中文逗号分隔；不存在的项目自动新建）");
                        help_row(ui, "#标签 / ＃标签", "添加标签；笔记内 #nolink 跳过自动提取");
                        help_row(ui, "@16:00 / @明天下午3点 / @下午2点到4点 / @现在", "自然语言计划时间（支持中英文，如 @tomorrow 3pm / @2pm to 4pm）");
                        help_row(ui, "^周五 / !月底 / !2026-12-31", "设置硬截止日期（自动避开 ^t_ / ^e_ 锚点）");
                        help_row(ui, "!1 / !2 / !3 / !!! / !! / p1-p3", "设置高 / 中 / 低优先级（兼容 !高 / !中 / !低）");
                        help_row(ui, "~30m / 1h30m / 1.5h / ~30m/1h", "设置估时或已用/估时");
                        help_row(ui, "*每天 / *工作日 / *每周一三五 / *每月1号", "重复规则（兼容 @每天 / @daily / @weekdays）");
                        help_row(ui, " // 备注正文  或  :: 备注正文", "行内附加笔记（分隔符前须留空格，不误切 URL）");
                        help_row(ui, "^top / !top / ^置顶", "置顶添加到清单顶部（备注框支持 Ctrl/⌘+Enter 提交）");
                        help_row(ui, "@time 09:00-10:30", "直接记录工时区间（笔记与顶栏通用）");
                        divider_h(ui, t.border);
                        ui.text("笔记中文快捷输入（思源风格）").text_sm().font_semibold();
                        help_row(ui, "【【 / （（ / [[", "触发双链补全（手打完整【【笔记】】或（（笔记））自动转双链）");
                        help_row(ui, "、 / ／ / /", "行首或空格后触发斜杠命令菜单，支持拼音搜索（如 、bt 标题）");
                        help_row(ui, "【】  / 【x】  + 空格", "中文输入法直接创建未完成 / 已完成待办");
                        help_row(ui, "＃  / 》  / 1、  + 空格", "标题 / 引用 / 有序列表（兼容全角空格）");
                        help_row(ui, "··· / ｀｀｀ / ———", "代码块 / 分割线（空格或 Enter 触发）；￥￥+Enter 块级公式");
                        help_row(ui, "＊＊粗体＊＊ · ～～删除线～～ · ··代码··", "中文标点行内格式；＝＝高亮＝＝ 荧光标记；￥a+b￥ 行内公式");
                        divider_h(ui, t.border);
                        help_row(ui, "⌘/Ctrl+K / ⌘/Ctrl+P", "打开全局命令与笔记快速切换面板");
                        help_row(ui, "⌘/Ctrl+L", "聚焦工作台快速录入（或打开 ⌘K 录入）");
                        help_row(ui, "工作台 · 拖拽任务行", "拖到右侧时间轴（今日或明日列）直接创建计划块");
                        help_row(ui, "工作台 · 拉宽右栏", "时间轴拖宽至 470px+ 自动展开「今日/明日」双列");
                        help_row(ui, "Alt+1 .. Alt+8", "直达时间轴/工作台/排班/笔记/报表/AI/冲突/设置");
                        help_row(ui, "⌘/Ctrl+\\ · ⌘/Ctrl+Shift+\\", "切换笔记目录边栏 · 切换右侧上下文面板");
                        help_row(ui, "⌘/Ctrl+N · ⌘/Ctrl+S · ⌘/Ctrl+F", "新建笔记 · 保存笔记 · 查找（F3 / Shift+F3）");
                        help_row(ui, "⌘/Ctrl+Shift+4..9", "待办/无序/有序/折叠列表/代码块/引用");
                        help_row(ui, "⌘/Ctrl+Shift+M · ⌘/Ctrl+Shift+Enter", "插入 LaTeX 公式卡片 · 折叠/展开当前标题");
                        help_row(ui, "Ctrl+Enter / Alt+Enter", "跳出多栏、表格、代码块、引用等容器块到下方正文");
                        help_row(ui, "Ctrl+Tab / Ctrl+Shift+Tab", "多栏布局内左右切换相邻分栏");
                        help_row(ui, "PageUp / PageDown · ⌘/Ctrl+↑/↓", "跨行翻页滚动 · 跳转文档首尾");
                        help_row(ui, "/ 菜单：Tab / Enter / Home / End / Ctrl+N/P", "键盘高速浏览并插入块命令");
                        help_row(
                            ui,
                            crate::platform::close_window_key_hint(),
                            "关闭主窗口（开启托盘驻留时释放渲染缓存并退居托盘）",
                        );
                        help_row(ui, "Esc", "优先关闭当前浮层或弹窗；无弹窗时隐藏主窗至托盘（需开启托盘驻留）");
                        divider_h(ui, t.border);
                        help_row(ui, "时间轴 · 拖拽空白", "拉选起止时段并弹出补录对话框（磁吸邻近块边缘）");
                        help_row(ui, "时间轴 · 拖上下边缘 / 整块", "直接调整起止时间或跨天移动（按住 Shift 1 分钟微调）");
                        help_row(ui, "时间轴 · 双击空白 / 记录", "空白自动填补相邻空隙补录；记录直接打开编辑弹窗");
                        help_row(ui, "时间轴 · ⌘+滚轮 / 双指 / = - 0", "缩放时间刻度 · 0 复位工作时段 (08:00–19:00)");
                        help_row(ui, "时间轴 · ← / → / T / D / W / N / R", "切换周期 · 今天 · 日/周 · 智能补录 · 启停主计时");
                        help_row(ui, "时间轴 · Delete / Enter / #标签", "删/编选中块；点击标签胶囊筛选高亮，右键直接开表");
                    });
                });
                divider_h(ui, t.border);
                ui.row().w_fill().justify_end().children(|ui| {
                    if ui.button("知道了").primary().small().clicked() {
                        close_now = true;
                    }
                });
            });
        });
    if close_now {
        ui.close_dialog(DLG_HELP);
    }
}

fn render_command_palette(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_command_palette {
        app.show_command_palette = false;
        ui.open_dialog(DLG_COMMAND_PALETTE);
    }
    if !ui.is_dialog_open(DLG_COMMAND_PALETTE) {
        return;
    }

    if app.palette_cache_key.0 != app.notes_rev
        || app.palette_cache_key.1 != app.tasks_rev
        || app.palette_cache_key.2 != app.palette_query
    {
        let meta = if !app.palette_query.trim().is_empty() {
            Some(app.ensure_note_search_meta())
        } else {
            None
        };
        let built = build_palette_entries_with_meta(
            &app.palette_query,
            &app.snap.notes,
            &app.snap.tasks,
            meta.as_deref().map(Vec::as_slice),
        );
        app.palette_cache = std::sync::Arc::new(built);
        app.palette_cache_key = (app.notes_rev, app.tasks_rev, app.palette_query.clone());
    }
    let entries = std::sync::Arc::clone(&app.palette_cache);
    if entries.is_empty() {
        app.palette_selected_idx = 0;
    } else if app.palette_selected_idx >= entries.len() {
        app.palette_selected_idx = entries.len() - 1;
    }

    let move_down = ui.key_pressed(Key::Down) || ui.shortcut_pressed(Shortcut::new('n').ctrl());
    let move_up = ui.key_pressed(Key::Up) || ui.shortcut_pressed(Shortcut::new('p').ctrl());
    if !entries.is_empty() {
        if move_down {
            app.palette_selected_idx = (app.palette_selected_idx + 1) % entries.len();
        } else if move_up {
            app.palette_selected_idx = if app.palette_selected_idx == 0 {
                entries.len() - 1
            } else {
                app.palette_selected_idx - 1
            };
        }
    }

    let t = ui.theme();
    let mut execute_action: Option<PaletteAction> = None;
    let mut submit_quick_capture: Option<String> = None;
    let mut create_proj_from_pal: Option<String> = None;
    let mut close_now = false;
    let ctx = crate::views::short_syntax_ui::local_parse_context();
    let projects_snap = app.snap.projects.clone();
    let known_tags = app.known_tags();
    let quick_preview = {
        let trimmed = app.palette_query.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(kejian_core::short_syntax::parse_rich(trimmed, &ctx))
        }
    };

    ui.dialog(DLG_COMMAND_PALETTE).children(|ui| {
        ui.column().w_fill().gap(8).children(|ui| {
            if dialog_header(ui, "快速录入与命令面板", Some("⌘K")) {
                close_now = true;
            }
            let inp_resp = ui
                    .text_input(&mut app.palette_query)
                    .placeholder("搜索命令/笔记，或录入：+项目 #标签 @明天下午3点 30m p1")
                    .icon(IconName::Search)
                    .w_fill()
                    .response();
                ui.focus_on_open(&inp_resp);
                let pal_ac = crate::views::short_syntax_ui::render_autocomplete_popup(
                    ui,
                    "pal-ac",
                    &inp_resp,
                    &app.palette_query,
                    &projects_snap,
                    &known_tags,
                    true,
                    &ctx,
                );
                if let Some(new_name) = pal_ac.create_project_name {
                    create_proj_from_pal = Some(new_name);
                }
                if pal_ac.refocus_input {
                    ui.focus(&inp_resp);
                }
                if !pal_ac.completed && inp_resp.submitted() {
                    let q_trim = app.palette_query.trim();
                    let explicit_quick = q_trim.contains('+')
                        || q_trim.contains('＋')
                        || q_trim.contains("@time")
                        || quick_preview.as_ref().is_some_and(|p| {
                            p.directive.estimate_minutes.is_some()
                                || p.directive.time.is_some()
                                || p.scheduled_at.is_some()
                                || p.recurrence_rule.is_some()
                                || p.priority.is_some()
                        });
                    if explicit_quick && !q_trim.is_empty() {
                        submit_quick_capture = Some(q_trim.to_string());
                    } else if let Some(entry) = entries.get(app.palette_selected_idx) {
                        execute_action = Some(entry.action.clone());
                    }
                }
                if let Some(ref parsed) = quick_preview {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        let kind = if parsed.directive.time.is_some() {
                            "工时记录"
                        } else {
                            "快速建任务"
                        };
                        if ui.button(format!("点此{kind}")).primary().small().clicked() {
                            submit_quick_capture = Some(app.palette_query.trim().to_string());
                        }
                        crate::views::short_syntax_ui::render_parsed_preview_strip(
                            ui,
                            parsed,
                            &projects_snap,
                            false,
                        );
                    });
                }

                divider_h(ui, t.border);
                ui.column().w_fill().gap(3).children(|ui| {
                    if entries.is_empty() {
                        ui.text("无匹配结果").text_sm().muted();
                    }
                    for (idx, entry) in entries.iter().enumerate() {
                        let selected = idx == app.palette_selected_idx;
                        ui.key(format!("pal-{idx}-{}", entry.label), |ui| {
                            let st = if selected {
                                Style::row()
                                    .w_fill()
                                    .px(10)
                                    .py(7)
                                    .rounded(t.radius_sm)
                                    .bg(t.accent.alpha(0.14))
                                    .items_center()
                                    .justify_between()
                                    .gap(8)
                            } else {
                                Style::row()
                                    .w_fill()
                                    .px(10)
                                    .py(7)
                                    .rounded(t.radius_sm)
                                    .items_center()
                                    .justify_between()
                                    .gap(8)
                            };
                            let ((), r) = ui.container(st).children_with_response(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    ui.badge(entry.badge).tone(if entry.badge == "笔记" {
                                        Tone::Accent
                                    } else if entry.badge == "任务" {
                                        Tone::Warning
                                    } else if entry.badge == "新建" {
                                        Tone::Success
                                    } else {
                                        Tone::Neutral
                                    });
                                    ui.text(&entry.label).text_sm().font_medium().truncate();
                                });
                                ui.text(&entry.hint).text_size(11).muted().mono();
                            });
                            if r.clicked() {
                                execute_action = Some(entry.action.clone());
                            }
                        });
                    }
                });

                divider_h(ui, t.border);
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("↑/↓ 或 Ctrl+N/P 选择 · Enter 执行 · Esc 关闭")
                            .text_size(11)
                            .muted();
                        if ui.button("关闭").ghost().small().clicked() {
                            close_now = true;
                        }
                    });
            });
        });

    if let Some(new_name) = create_proj_from_pal {
        let _ = app.create_project_inline(&new_name);
    }
    if let Some(raw) = submit_quick_capture {
        app.submit_quick_capture(&raw);
        app.palette_query.clear();
        app.palette_selected_idx = 0;
        ui.close_dialog(DLG_COMMAND_PALETTE);
    } else if let Some(action) = execute_action {
        ui.close_dialog(DLG_COMMAND_PALETTE);
        app.palette_query.clear();
        app.palette_selected_idx = 0;
        match action {
            PaletteAction::SwitchTab(tab) => app.active_tab = tab,
            PaletteAction::OpenNote(id) => {
                app.active_tab = Tab::Notes;
                app.select_note(id);
            }
            PaletteAction::OpenTask(id) => app.jump_to_task(id),
            PaletteAction::OpenDailyNote => {
                app.active_tab = Tab::Notes;
                app.open_or_create_daily_note();
            }
            PaletteAction::FocusQuickCapture => {
                app.active_tab = Tab::Tasks;
                app.workbench_quick_add_focus_req = true;
            }
            PaletteAction::PreviewSchedule => {
                app.active_tab = Tab::Schedule;
                app.preview_schedule();
            }
            PaletteAction::CreateNote(Some(title)) => {
                app.active_tab = Tab::Notes;
                app.open_or_create_wikilink(&title);
            }
            PaletteAction::CreateNote(None) => {
                app.active_tab = Tab::Notes;
                app.create_note_in_folder(app.selected_folder_id);
            }
            PaletteAction::ToggleTimer => app.toggle_primary_timer(),
            PaletteAction::ToggleFocus => {
                app.active_tab = Tab::Notes;
                app.toggle_note_focus_mode();
            }
            PaletteAction::ToggleDark => {
                app.settings.dark_mode = !app.settings.dark_mode;
                app.persist_settings();
            }
            PaletteAction::SyncNow => app.sync_now(),
            PaletteAction::ShowHelp => app.show_help_modal = true,
        }
    } else if close_now {
        ui.close_dialog(DLG_COMMAND_PALETTE);
    }
}

fn render_quick_note_sheet(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_quick_note_sheet {
        app.show_quick_note_sheet = false;
        app.quick_note_focus_req = true;
        ui.open_dialog(DLG_QUICK_NOTE);
    }
    let mut extract = false;
    let mut save_daily = false;
    let mut close_now = false;
    let t = ui.theme();
    let adaptive_rows = ((ui.window_size().1 - 240.0) / 22.0).floor().clamp(5.0, 14.0) as u32;
    ui.sheet(DLG_QUICK_NOTE)
        .title("快速便签")
        .description("不切出当前视图，随时速记想法、待办 - [ ] 或工时 @time")
        .side(cpui::Side::Right)
        .size(380)
        .children(|ui| {
            ui.column().w_fill().h_fill().gap(10).children(|ui| {
                ui.scroll().w_fill().h_fill().children(|ui| {
                    let qn_resp = ui
                        .text_input(&mut app.quick_note_draft)
                        .multiline(adaptive_rows)
                        .placeholder("- [ ] 待办事项 +项目 30m\n- @time 16:00-16:30 会议速记")
                        .w_fill()
                        .response();
                    if app.quick_note_focus_req {
                        ui.focus(&qn_resp);
                        app.quick_note_focus_req = false;
                    }
                });
                divider_h(ui, t.border);
                ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .button("提取待办/工时")
                        .primary()
                        .small()
                        .icon(IconName::Zap)
                        .clicked()
                    {
                        extract = true;
                    }
                    if ui
                        .button("追加到今日日记")
                        .outline()
                        .small()
                        .icon(IconName::FilePlus)
                        .clicked()
                    {
                        save_daily = true;
                    }
                    if ui.button("清空").ghost().small().clicked() {
                        app.quick_note_draft.clear();
                    }
                    if ui.button("关闭").ghost().small().clicked() {
                        close_now = true;
                    }
                });
            });
        });
    if extract {
        app.extract_quick_note_lines();
    }
    if save_daily {
        app.append_quick_note_to_daily();
    }
    if close_now {
        ui.close_dialog(DLG_QUICK_NOTE);
    }
}

fn render_task_detail_sheet(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_task_detail_sheet {
        app.show_task_detail_sheet = false;
        ui.open_dialog(DLG_TASK_DETAIL);
    }
    let mut close_now = false;
    ui.sheet(DLG_TASK_DETAIL)
        .title("任务详情")
        .side(cpui::Side::Right)
        .size(380)
        .children(|ui| {
            ui.column().w_fill().h_fill().gap(8).children(|ui| {
                ui.scroll().w_fill().h_fill().children(|ui| {
                    crate::views::tasks::render_task_detail_body(app, ui);
                });
                ui.row().w_fill().justify_end().children(|ui| {
                    if ui.button("关闭").outline().small().clicked() {
                        close_now = true;
                    }
                });
            });
        });
    if close_now {
        ui.close_dialog(DLG_TASK_DETAIL);
    }
}

fn render_left_nav_sheet(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_left_nav_sheet {
        app.show_left_nav_sheet = false;
        ui.open_dialog(DLG_LEFT_NAV_SHEET);
    }
    let tab = app.active_tab;
    ui.sheet(DLG_LEFT_NAV_SHEET)
        .title(if tab == Tab::Notes { "笔记目录" } else { "导航与项目" })
        .side(cpui::Side::Left)
        .size(270)
        .children(|ui| {
            if tab == Tab::Notes {
                crate::views::notes::render_left_sidebar(app, ui);
            } else {
                crate::views::tasks::render_left_sidebar(app, ui, true);
            }
        });
    if app.close_nav_sheet_req {
        app.close_nav_sheet_req = false;
        ui.close_dialog(DLG_LEFT_NAV_SHEET);
    }
}

fn render_right_panel_sheet(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_right_panel_sheet {
        app.show_right_panel_sheet = false;
        ui.open_dialog(DLG_RIGHT_PANEL_SHEET);
    }
    let tab = app.active_tab;
    let layout = crate::state::AdaptiveLayout::compute(
        390.0,
        ui.window_size().1,
        false,
        true,
        212.0,
        368.0,
        crate::state::WorkbenchTimelineMode::SingleDay,
        false,
        true,
    );
    ui.sheet(DLG_RIGHT_PANEL_SHEET)
        .title(match tab {
            Tab::Tasks => "时间轴与行动卡",
            Tab::Schedule => "排班诊断与负载",
            Tab::Notes => "大纲 · 反链 · 版本",
            Tab::Reports => "报表摘要",
            Tab::Ai => "待审批变更",
            Tab::SyncConflicts => "冲突队列",
            Tab::Settings => "桌面与关于",
            Tab::Timeline => "计时与待办",
        })
        .side(cpui::Side::Right)
        .size(380)
        .children(|ui| {
            if tab == Tab::Tasks {
                if !app.last_show_right_inline {
                    crate::views::timeline::render_workbench_pane(app, ui, layout);
                }
            } else {
                ui.scroll().w_fill().h_fill().children(|ui| {
                    ui.column().w_fill().gap(10).children(|ui| match tab {
                        Tab::Timeline => crate::views::timeline::render_right(app, ui),
                        Tab::Schedule => crate::views::schedule::render_right(app, ui),
                        Tab::Notes => crate::views::notes::render_right(app, ui),
                        Tab::Reports => crate::views::reports::render_right(app, ui),
                        Tab::Ai => crate::views::ai::render_right(app, ui),
                        Tab::SyncConflicts => crate::views::sync_conflicts::render_right(app, ui),
                        Tab::Settings => crate::views::settings::render_right(app, ui),
                        Tab::Tasks => {}
                    });
                });
            }
        });
    if app.close_right_sheet_req {
        app.close_right_sheet_req = false;
        ui.close_dialog(DLG_RIGHT_PANEL_SHEET);
    }
}

fn render_time_record_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_time_record_modal {
        app.show_time_record_modal = false;
        ui.open_dialog(DLG_TIME_RECORD_EDIT);
    }
    if !ui.is_dialog_open(DLG_TIME_RECORD_EDIT) {
        return;
    }

    use crate::state::{TimeRecordHelperTab, TimeRecordMode};
    use crate::timeline_canvas::{
        extract_inline_tags, format_duration_hm, format_hhmm, parse_duration_input, parse_hhmm,
    };
    use chrono::Timelike;

    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let muted_fg = t.muted_foreground;
    let shift = ui.input().shift;
    let step_m = if shift { 15 } else { 5 };

    let is_edit = app.time_record_modal.editing_id.is_some();
    let locked_completed = is_edit && app.time_record_modal.editing_was_completed;
    let editing_id = app.time_record_modal.editing_id;
    let dlg_title = if is_edit {
        "编辑时间记录"
    } else {
        "新建时间记录"
    };

    // 汇总最近活动与常用 #tag 供快捷下拉托盘使用
    let mut recent_descs: Vec<String> = Vec::new();
    let mut recent_tags: Vec<String> = Vec::new();
    for b in app.snap.timeline_blocks.iter().rev() {
        if b.kind == crate::state::BlockKind::Actual {
            let trimmed = b.title.trim();
            if !trimmed.is_empty()
                && !recent_descs
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(trimmed))
                && recent_descs.len() < 6
            {
                recent_descs.push(trimmed.to_string());
            }
        }
        for tg in &b.tags {
            if !recent_tags.iter().any(|x| x.eq_ignore_ascii_case(tg)) && recent_tags.len() < 10 {
                recent_tags.push(tg.clone());
            }
        }
    }
    let proj_opts: Vec<(String, String)> = std::iter::once((String::new(), "未归属项目".into()))
        .chain(
            app.snap
                .projects
                .iter()
                .map(|p| (p.id.to_string(), p.name.clone())),
        )
        .collect();

    let ctx = crate::views::short_syntax_ui::local_parse_context();
    let projects_snap = app.snap.projects.clone();
    let known_tags = app.known_tags();

    let mut save_now = false;
    let mut cancel_now = false;
    let mut delete_now = false;
    let mut split_now = false;
    let mut resume_now = false;
    let mut snap_prev_now = false;
    let mut snap_next_now = false;
    let mut sync_duration_from_bounds = false;
    let mut apply_duration_to_end = false;
    let mut sync_from_syntax = false;
    let mut create_proj_req: Option<String> = None;
    let mut jump_task_id: Option<kejian_core::Id> = None;

    let linked_task_uuid = uuid::Uuid::parse_str(app.time_record_modal.task_link_choice.trim()).ok();
    let mut task_opts: Vec<(String, String)> = vec![
        (
            crate::state::TASK_LINK_CREATE.to_string(),
            "同步创建/匹配同名待办".to_string(),
        ),
        (String::new(), "仅记录工时（不加入待办）".to_string()),
    ];
    for tk in &app.snap.tasks {
        let is_open = !matches!(
            tk.status,
            kejian_core::TaskStatus::Done | kejian_core::TaskStatus::Dropped
        );
        if is_open || linked_task_uuid == Some(tk.id) {
            task_opts.push((tk.id.to_string(), tk.title.clone()));
        }
    }

    let tr_body_h = (ui.window_size().1 - 230.0).clamp(240.0, 480.0);
    ui.dialog(DLG_TIME_RECORD_EDIT).children(|ui| {
        ui.column().w_fill().gap(12).children(|ui| {
            if dialog_header(ui, dlg_title, None) {
                cancel_now = true;
            }
            ui.scroll().w_fill().h(tr_body_h).children(|ui| {
                    ui.column().w_fill().gap(12).children(|ui| {
                // ── 1. 描述（图标标题 + 自动聚焦 + #标签/+项目/@时间 自动补全与实时预览）──
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Edit).size(14).text_color(accent);
                        ui.text("描述").text_sm().font_semibold();
                    });
                    let desc_resp = ui
                        .text_input(&mut app.time_record_modal.description)
                        .placeholder("输入工作内容，支持 #标签 +项目 @明天下午2点到4点…")
                        .w_fill()
                        .response();
                    let desc_changed = desc_resp.changed();
                    if app.time_record_modal.focus_desc_req {
                        ui.focus(&desc_resp);
                        app.time_record_modal.focus_desc_req = false;
                    }
                    if desc_resp.submitted() {
                        save_now = true;
                    }

                    let ac = crate::views::short_syntax_ui::render_autocomplete_popup(
                        ui,
                        "tr-ac",
                        &desc_resp,
                        &app.time_record_modal.description,
                        &projects_snap,
                        &known_tags,
                        true,
                        &ctx,
                    );
                    if let Some(pid) = ac.selected_project_id {
                        app.time_record_modal.project_id_str = pid.to_string();
                    }
                    if let Some(new_name) = ac.create_project_name {
                        create_proj_req = Some(new_name);
                    }
                    if ac.refocus_input {
                        app.time_record_modal.focus_desc_req = true;
                    }
                    if desc_changed || ac.completed {
                        sync_from_syntax = true;
                    }

                    // 描述栏下方：左 = 实时快捷语法胶囊预览，右 = 最近/标签/项目 快捷开关
                    let parsed_rich = kejian_core::short_syntax::parse_rich(
                        &app.time_record_modal.description,
                        &ctx,
                    );
                    let parsed_tags = extract_inline_tags(&app.time_record_modal.description);
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.row()
                                .w(Sizing::FILL)
                                .items_center()
                                .children(|ui| {
                                    crate::views::short_syntax_ui::render_parsed_preview_strip(
                                        ui,
                                        &parsed_rich,
                                        &projects_snap,
                                        true,
                                    );
                                });
                            ui.row().gap(4).items_center().children(|ui| {
                                for (tab, lbl) in [
                                    (TimeRecordHelperTab::Recent, "最近 ▾"),
                                    (TimeRecordHelperTab::Tags, "标签 ▾"),
                                    (TimeRecordHelperTab::Presets, "项目 ▾"),
                                ] {
                                    let active = app.time_record_modal.helper_tab == Some(tab);
                                    let btn = if active {
                                        ui.button(lbl).primary().small()
                                    } else {
                                        ui.button(lbl).outline().small()
                                    };
                                    if btn.clicked() {
                                        app.time_record_modal.helper_tab =
                                            if active { None } else { Some(tab) };
                                    }
                                }
                            });
                        });

                    // 展开的快捷选择托盘
                    if let Some(htab) = app.time_record_modal.helper_tab {
                        ui.container(inner_card_style(&t).p(8).gap(5))
                            .children(|ui| {
                                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                    match htab {
                                        TimeRecordHelperTab::Recent => {
                                            if recent_descs.is_empty() {
                                                ui.text("暂无最近记录").text_sm().muted();
                                            }
                                            for desc in &recent_descs {
                                                ui.key(format!("tr-rec-{desc}"), |ui| {
                                                    if ui.button(desc).outline().small().clicked() {
                                                        app.time_record_modal.description =
                                                            desc.clone();
                                                        app.time_record_modal.helper_tab = None;
                                                    }
                                                });
                                            }
                                        }
                                        TimeRecordHelperTab::Tags => {
                                            if recent_tags.is_empty() {
                                                ui.text("暂无常用标签").text_sm().muted();
                                            }
                                            for tg in &recent_tags {
                                                let exists = parsed_tags
                                                    .iter()
                                                    .any(|x| x.eq_ignore_ascii_case(tg));
                                                ui.key(format!("tr-tag-{tg}"), |ui| {
                                                    let btn = if exists {
                                                        ui.button(format!("#{tg}"))
                                                            .primary()
                                                            .small()
                                                            .tooltip("点击移除标签")
                                                    } else {
                                                        ui.button(format!("#{tg}"))
                                                            .outline()
                                                            .small()
                                                            .tooltip("点击添加标签")
                                                    };
                                                    if btn.clicked() {
                                                        let d =
                                                            &mut app.time_record_modal.description;
                                                        if exists {
                                                            let target = tg.to_lowercase();
                                                            let kept: Vec<&str> = d
                                                                .split_whitespace()
                                                                .filter(|tok| {
                                                                    let stripped = tok
                                                                        .strip_prefix('#')
                                                                        .or_else(|| {
                                                                            tok.strip_prefix('＃')
                                                                        });
                                                                    !stripped.is_some_and(|s| {
                                                                        s.to_lowercase() == target
                                                                    })
                                                                })
                                                                .collect();
                                                            *d = kept.join(" ");
                                                        } else {
                                                            if !d.is_empty() && !d.ends_with(' ') {
                                                                d.push(' ');
                                                            }
                                                            d.push('#');
                                                            d.push_str(tg);
                                                        }
                                                    }
                                                });
                                            }
                                        }
                                        TimeRecordHelperTab::Presets => {
                                            for (pid, pname) in &proj_opts {
                                                let selected =
                                                    app.time_record_modal.project_id_str == *pid;
                                                ui.key(format!("tr-proj-{pid}"), |ui| {
                                                    let btn = if selected {
                                                        ui.button(pname).primary().small()
                                                    } else {
                                                        ui.button(pname).outline().small()
                                                    };
                                                    if btn.clicked() {
                                                        app.time_record_modal.project_id_str =
                                                            pid.clone();
                                                        app.time_record_modal.helper_tab = None;
                                                    }
                                                });
                                            }
                                        }
                                    }
                                });
                            });
                    }
                });

                divider_h(ui, border);

                // ── 2. 时间（默认勾选自动开始计时 + 对齐 TimeTagger 三态模式 + 行级 +/- 步进 + 时长反算结束时间）──
                ui.column().w_fill().gap(8).children(|ui| {
                    if !locked_completed {
                        let mut auto_timer = app.time_record_modal.is_running();
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(8)
                            .children(|ui| {
                                if ui.checkbox(&mut auto_timer, "自动开始计时").changed() {
                                    let now = chrono::Local::now();
                                    let now_m = (now.hour() * 60 + now.minute()) as i32;
                                    app.time_record_modal.mode = resolve_auto_timer_toggle_mode(
                                        auto_timer,
                                        &app.time_record_modal.date_str,
                                        &app.time_record_modal.start_hhmm,
                                        now.date_naive(),
                                        now_m,
                                    );
                                }
                                ui.text(if auto_timer {
                                    "保存后立即计时"
                                } else {
                                    "按起止时间补录"
                                })
                                .text_sm()
                                .muted();
                            });
                    }
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Clock).size(14).text_color(accent);
                                ui.text("时间").text_sm().font_semibold();
                            });
                            if locked_completed {
                                ui.badge("已完成记录（不可重启为运行中）").tone(Tone::Neutral);
                            } else {
                                ui.segmented(&mut app.time_record_modal.mode)
                                    .small()
                                    .children(|g| {
                                        g.item(TimeRecordMode::StartNow, "现在开始");
                                        g.item(TimeRecordMode::StartedEarlier, "更早开始");
                                        g.item(TimeRecordMode::AlreadyDone, "已完成");
                                    });
                            }
                        });

                    if app.time_record_modal.mode == TimeRecordMode::StartNow {
                        let now_str = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
                        ui.container(inner_card_style(&t).p(9)).children(|ui| {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Play).size(14).text_color(t.success);
                                ui.text(format!("将从当前时刻（{now_str}）立即启动实时计时"))
                                    .text_sm()
                                    .muted();
                            });
                        });
                    } else {
                        // 开始行
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Play).size(14).text_color(muted_fg);
                            if ui
                                .text_input(&mut app.time_record_modal.date_str)
                                .placeholder("YYYY-MM-DD")
                                .small()
                                .w(116)
                                .submitted()
                            {
                                save_now = true;
                            }
                            let start_resp = ui
                                .text_input(&mut app.time_record_modal.start_hhmm)
                                .placeholder("HH:MM")
                                .small()
                                .w(74)
                                .response();
                            if start_resp.changed() {
                                sync_duration_from_bounds = true;
                            }
                            if start_resp.submitted() {
                                save_now = true;
                            }
                            if ui
                                .button("+")
                                .outline()
                                .small()
                                .tooltip("增加 5 分钟（按住 Shift 步进 15 分钟）")
                                .clicked()
                                && let Some(s) = parse_hhmm(&app.time_record_modal.start_hhmm)
                            {
                                app.time_record_modal.start_hhmm =
                                    format_hhmm((s + step_m).min(1435));
                                sync_duration_from_bounds = true;
                            }
                            if ui
                                .button("−")
                                .outline()
                                .small()
                                .tooltip("减少 5 分钟（按住 Shift 步进 15 分钟）")
                                .clicked()
                                && let Some(s) = parse_hhmm(&app.time_record_modal.start_hhmm)
                            {
                                app.time_record_modal.start_hhmm = format_hhmm((s - step_m).max(0));
                                sync_duration_from_bounds = true;
                            }
                            if is_edit && ui.button("贴齐前块").ghost().small().clicked() {
                                snap_prev_now = true;
                            }
                        });

                        // 结束行 + 时长行（仅「已完成」模式展示）
                        if app.time_record_modal.mode == TimeRecordMode::AlreadyDone {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Stop).size(14).text_color(muted_fg);
                                if ui
                                    .text_input(&mut app.time_record_modal.end_date_str)
                                    .placeholder("YYYY-MM-DD")
                                    .small()
                                    .w(116)
                                    .submitted()
                                {
                                    save_now = true;
                                }
                                let end_resp = ui
                                    .text_input(&mut app.time_record_modal.end_hhmm)
                                    .placeholder("HH:MM")
                                    .small()
                                    .w(74)
                                    .response();
                                if end_resp.changed() {
                                    sync_duration_from_bounds = true;
                                }
                                if end_resp.submitted() {
                                    save_now = true;
                                }
                                if ui
                                    .button("+")
                                    .outline()
                                    .small()
                                    .tooltip("增加 5 分钟（按住 Shift 步进 15 分钟）")
                                    .clicked()
                                    && let Some(e) = parse_hhmm(&app.time_record_modal.end_hhmm)
                                {
                                    app.time_record_modal.end_hhmm =
                                        format_hhmm((e + step_m).min(1440));
                                    sync_duration_from_bounds = true;
                                }
                                if ui
                                    .button("−")
                                    .outline()
                                    .small()
                                    .tooltip("减少 5 分钟（按住 Shift 步进 15 分钟）")
                                    .clicked()
                                    && let Some(e) = parse_hhmm(&app.time_record_modal.end_hhmm)
                                {
                                    app.time_record_modal.end_hhmm =
                                        format_hhmm((e - step_m).max(5));
                                    sync_duration_from_bounds = true;
                                }
                                if is_edit && ui.button("贴齐后块").ghost().small().clicked() {
                                    snap_next_now = true;
                                }
                            });

                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Timer).size(14).text_color(muted_fg);
                                ui.text("时长").text_sm().muted();
                                let dur_inp = ui
                                    .text_input(&mut app.time_record_modal.duration_str)
                                    .placeholder("0h 29m")
                                    .small()
                                    .w(104)
                                    .response();
                                if dur_inp.changed() || dur_inp.submitted() {
                                    apply_duration_to_end = true;
                                }
                                if ui.button("结束=现在").outline().small().clicked() {
                                    let now = chrono::Local::now();
                                    app.time_record_modal.end_date_str =
                                        now.date_naive().format("%Y-%m-%d").to_string();
                                    app.time_record_modal.end_hhmm =
                                        format_hhmm((now.hour() * 60 + now.minute()) as i32);
                                    sync_duration_from_bounds = true;
                                }
                                let valid_dur = match (
                                    parse_hhmm(&app.time_record_modal.start_hhmm),
                                    parse_hhmm(&app.time_record_modal.end_hhmm),
                                ) {
                                    (Some(s), Some(e))
                                        if e > s
                                            || app.time_record_modal.end_date_str
                                                > app.time_record_modal.date_str =>
                                    {
                                        true
                                    }
                                    _ => false,
                                };
                                if !valid_dur {
                                    ui.badge("结束须晚于开始").tone(Tone::Danger);
                                }
                            });
                        }
                    }

                    // 项目归属行
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("归属项目").text_sm().muted();
                        ui.select(&mut app.time_record_modal.project_id_str, &proj_opts)
                            .small()
                            .w(210);
                    });

                    // 关联待办行（默认同步创建/匹配同名待办，避免时间轴记录与待办列表脱节）
                    let prev_task_choice = app.time_record_modal.task_link_choice.clone();
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("关联待办").text_sm().muted();
                        ui.select(&mut app.time_record_modal.task_link_choice, &task_opts)
                            .small()
                            .w(230);
                        if let Some(tid) = linked_task_uuid
                            && ui.button("查看待办").ghost().small().clicked()
                        {
                            jump_task_id = Some(tid);
                        }
                    });
                    if app.time_record_modal.task_link_choice != prev_task_choice
                        && let Ok(tid) =
                            uuid::Uuid::parse_str(app.time_record_modal.task_link_choice.trim())
                        && let Some(tk) = app.snap.tasks.iter().find(|t| t.id == tid)
                    {
                        app.time_record_modal.project_id_str =
                            tk.project_id.map(|p| p.to_string()).unwrap_or_default();
                    }

                    // 块颜色选择器（单条覆盖 + 自动继承来源回显 + 12 色色板 + Hex）
                    let preview_proj_col = (!app.time_record_modal.project_id_str.trim().is_empty())
                        .then(|| uuid::Uuid::parse_str(app.time_record_modal.project_id_str.trim()).ok())
                        .flatten()
                        .and_then(|pid| {
                            app.snap
                                .projects
                                .iter()
                                .find(|p| p.id == pid)
                                .map(|p| p.color)
                        });
                    let preview_tags = extract_inline_tags(&app.time_record_modal.description);
                    let (effective_rgb, color_src) = crate::state::resolve_block_color_source(
                        &app.snap.timeline_color_prefs,
                        app.time_record_modal.color_override,
                        crate::state::BlockKind::Actual,
                        &preview_tags,
                        preview_proj_col,
                    );
                    let mut picked_color: Option<Option<u32>> = None;
                    let mut hex_changed = false;
                    ui.column().w_fill().gap(5).children(|ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(6)
                            .children(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    ui.container(
                                        Style::row()
                                            .w(12)
                                            .h(12)
                                            .rounded(4)
                                            .bg(Color::hex(effective_rgb))
                                            .border(1, border),
                                    )
                                    .children(|_| {});
                                    ui.text("块颜色").text_sm().font_semibold();
                                    ui.badge(color_src.label()).tone(
                                        if app.time_record_modal.color_override.is_some() {
                                            Tone::Accent
                                        } else {
                                            Tone::Neutral
                                        },
                                    );
                                });
                                let hex_resp = ui
                                    .text_input(&mut app.time_record_modal.color_hex_draft)
                                    .placeholder(crate::theme::format_hex_rgb(effective_rgb))
                                    .mono()
                                    .small()
                                    .w(92)
                                    .response();
                                if hex_resp.changed() || hex_resp.submitted() {
                                    hex_changed = true;
                                }
                            });
                        render_color_swatch_strip(
                            ui,
                            "tr-col",
                            app.time_record_modal.color_override,
                            true,
                            20.0,
                            &mut picked_color,
                        );
                    });
                    if let Some(ov) = picked_color {
                        app.time_record_modal.color_override = ov;
                        app.time_record_modal.color_hex_draft = ov
                            .map(crate::theme::format_hex_rgb)
                            .unwrap_or_default();
                    } else if hex_changed {
                        let raw = app.time_record_modal.color_hex_draft.trim().to_string();
                        if raw.is_empty() {
                            app.time_record_modal.color_override = None;
                        } else if let Some(rgb) = crate::theme::parse_hex_rgb(&raw) {
                            app.time_record_modal.color_override = Some(rgb);
                        }
                    }
                });
                    });
                });

                divider_h(ui, border);

                // ── 3. 操作栏 ──
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            if is_edit {
                                if ui
                                    .button("删除")
                                    .danger()
                                    .small()
                                    .icon(IconName::Trash)
                                    .clicked()
                                {
                                    delete_now = true;
                                }
                                if !app.time_record_modal.is_running()
                                    && ui.button("中间拆分").outline().small().clicked()
                                {
                                    split_now = true;
                                }
                                if ui
                                    .button("继续计时")
                                    .outline()
                                    .small()
                                    .icon(IconName::Play)
                                    .clicked()
                                {
                                    resume_now = true;
                                }
                            }
                        });
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui.button("取消").ghost().small().clicked() {
                                cancel_now = true;
                            }
                            let primary_label = if is_edit {
                                "保存"
                            } else if app.time_record_modal.is_running() {
                                "开始计时"
                            } else {
                                "创建补录"
                            };
                            let primary_icon = if is_edit {
                                IconName::Save
                            } else if app.time_record_modal.is_running() {
                                IconName::Play
                            } else {
                                IconName::Plus
                            };
                            if ui
                                .button(primary_label)
                                .primary()
                                .small()
                                .icon(primary_icon)
                                .clicked()
                            {
                                save_now = true;
                            }
                        });
                    });
            });
        });

    if let Some(new_name) = create_proj_req {
        if let Some(pid) = app.create_project_inline(&new_name) {
            app.time_record_modal.project_id_str = pid.to_string();
        }
        app.time_record_modal.focus_desc_req = true;
    }
    if sync_from_syntax {
        let parsed =
            kejian_core::short_syntax::parse_rich(&app.time_record_modal.description, &ctx);
        if let Some(ref pname) = parsed.directive.project
            && let Some(matched) =
                crate::views::short_syntax_ui::match_project(&app.snap.projects, pname)
        {
            app.time_record_modal.project_id_str = matched.id.to_string();
        }
        if let Some(range) = parsed.directive.time {
            let s_loc = range.start.with_timezone(&chrono::Local);
            let e_loc = range.end.with_timezone(&chrono::Local);
            let sm = (s_loc.hour() * 60 + s_loc.minute()) as i32;
            let em = (e_loc.hour() * 60 + e_loc.minute()) as i32;
            app.time_record_modal.mode = TimeRecordMode::AlreadyDone;
            app.time_record_modal.date_str = s_loc.date_naive().format("%Y-%m-%d").to_string();
            app.time_record_modal.end_date_str = e_loc.date_naive().format("%Y-%m-%d").to_string();
            app.time_record_modal.start_hhmm = format_hhmm(sm);
            app.time_record_modal.end_hhmm = format_hhmm(em);
            let dur_m = ((range.end - range.start).num_minutes()).max(1) as i32;
            app.time_record_modal.duration_str = format_duration_hm(dur_m);
        } else if parsed.is_now && !locked_completed {
            app.time_record_modal.mode = TimeRecordMode::StartNow;
        } else if let Some(st_utc) = parsed.scheduled_at {
            let s_loc = st_utc.with_timezone(&chrono::Local);
            app.time_record_modal.date_str = s_loc.date_naive().format("%Y-%m-%d").to_string();
            if parsed.scheduled_time.is_some() {
                let prev_dur = parse_duration_input(&app.time_record_modal.duration_str)
                    .or(parsed.directive.estimate_minutes)
                    .unwrap_or(60)
                    .clamp(5, 720);
                let sm = (s_loc.hour() * 60 + s_loc.minute()) as i32;
                app.time_record_modal.start_hhmm = format_hhmm(sm);
                let total = sm + prev_dur;
                if total <= 1440 {
                    app.time_record_modal.end_date_str = app.time_record_modal.date_str.clone();
                    app.time_record_modal.end_hhmm = format_hhmm(total);
                } else {
                    app.time_record_modal.end_date_str = (s_loc.date_naive()
                        + chrono::Duration::days(i64::from(total / 1440)))
                    .format("%Y-%m-%d")
                    .to_string();
                    app.time_record_modal.end_hhmm = format_hhmm(total % 1440);
                }
                app.time_record_modal.duration_str = format_duration_hm(prev_dur);
            } else {
                app.time_record_modal.end_date_str = app.time_record_modal.date_str.clone();
            }
        } else if let Some(d) = parsed.directive.date {
            let ds = d.format("%Y-%m-%d").to_string();
            app.time_record_modal.date_str = ds.clone();
            app.time_record_modal.end_date_str = ds;
        }
    }
    if sync_duration_from_bounds
        && let (Some(s), Some(e)) = (
            parse_hhmm(&app.time_record_modal.start_hhmm),
            parse_hhmm(&app.time_record_modal.end_hhmm),
        )
        && e > s
    {
        app.time_record_modal.duration_str = format_duration_hm(e - s);
    }
    if apply_duration_to_end
        && let (Some(s), Some(mins)) = (
            parse_hhmm(&app.time_record_modal.start_hhmm),
            parse_duration_input(&app.time_record_modal.duration_str),
        )
    {
        let total = s + mins;
        if total <= 1440 {
            app.time_record_modal.end_date_str = app.time_record_modal.date_str.clone();
            app.time_record_modal.end_hhmm = format_hhmm(total);
        } else if let Ok(d) =
            chrono::NaiveDate::parse_from_str(app.time_record_modal.date_str.trim(), "%Y-%m-%d")
        {
            let days = total / 1440;
            let rem = total % 1440;
            app.time_record_modal.end_date_str =
                (d + chrono::Duration::days(i64::from(days)))
                    .format("%Y-%m-%d")
                    .to_string();
            app.time_record_modal.end_hhmm = format_hhmm(rem);
        }
    }

    if let Some(tid) = jump_task_id {
        ui.close_dialog(DLG_TIME_RECORD_EDIT);
        app.jump_to_task(tid);
    } else if save_now {
        if app.submit_time_record_modal() {
            ui.close_dialog(DLG_TIME_RECORD_EDIT);
        }
    } else if cancel_now {
        ui.close_dialog(DLG_TIME_RECORD_EDIT);
    } else if delete_now && let Some(id) = editing_id {
        app.delete_timeline_block(id);
        ui.close_dialog(DLG_TIME_RECORD_EDIT);
    } else if split_now && let Some(id) = editing_id {
        app.split_timeline_block(id);
        ui.close_dialog(DLG_TIME_RECORD_EDIT);
    } else if resume_now && let Some(id) = editing_id {
        app.resume_timeline_block(id);
        ui.close_dialog(DLG_TIME_RECORD_EDIT);
    } else if snap_prev_now && let Some(id) = editing_id {
        app.snap_timeline_block_to_neighbor(id, true);
        if let Some(blk) = app.snap.timeline_blocks.iter().find(|b| b.id == id) {
            app.time_record_modal.start_hhmm = format_hhmm(blk.start_min);
            if blk.end_min > blk.start_min {
                app.time_record_modal.duration_str =
                    format_duration_hm(blk.end_min - blk.start_min);
            }
        }
    } else if snap_next_now && let Some(id) = editing_id {
        app.snap_timeline_block_to_neighbor(id, false);
        if let Some(blk) = app.snap.timeline_blocks.iter().find(|b| b.id == id) {
            app.time_record_modal.end_hhmm = format_hhmm(blk.end_min);
            if blk.end_min > blk.start_min {
                app.time_record_modal.duration_str =
                    format_duration_hm(blk.end_min - blk.start_min);
            }
        }
    }
}

fn render_color_swatch_strip(
    ui: &mut Ui<'_>,
    key_prefix: &str,
    selected: Option<u32>,
    allow_auto: bool,
    swatch_sz: f32,
    on_pick: &mut Option<Option<u32>>,
) {
    let t = ui.theme();
    let border_strong = t.border_strong;
    let border = t.border;
    ui.flow().w_fill().gap(5).items_center().children(|ui| {
        if allow_auto {
            ui.key(format!("{key_prefix}-auto"), |ui| {
                let btn = if selected.is_none() {
                    ui.button("自动").primary().small()
                } else {
                    ui.button("自动").outline().small()
                };
                if btn.clicked() {
                    *on_pick = Some(None);
                }
            });
        }
        for sw in crate::theme::TIMELINE_COLOR_PALETTE {
            let is_sel = selected == Some(sw.rgb);
            let bg = Color::hex(sw.rgb);
            let check_col = crate::theme::contrast_text_on(sw.rgb);
            ui.key(format!("{key_prefix}-{:06X}", sw.rgb), |ui| {
                let st = Style::row()
                    .w(swatch_sz)
                    .h(swatch_sz)
                    .rounded(swatch_sz * 0.28)
                    .items_center()
                    .justify_center()
                    .bg(bg)
                    .border(
                        if is_sel { 2 } else { 1 },
                        if is_sel { border_strong } else { border.alpha(0.55) },
                    );
                let ((), resp) = ui.container(st).children_with_response(|ui| {
                    if is_sel {
                        ui.icon(IconName::Check)
                            .size((swatch_sz * 0.56).round().max(10.0))
                            .text_color(check_col);
                    }
                });
                ui.tooltip(
                    &resp,
                    format!("{} {}", sw.name, crate::theme::format_hex_rgb(sw.rgb)),
                );
                if resp.clicked() {
                    *on_pick = Some(Some(sw.rgb));
                }
            });
        }
    });
}

fn render_timeline_colors_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_timeline_colors_modal {
        app.show_timeline_colors_modal = false;
        ui.open_dialog(DLG_TIMELINE_COLORS);
    }
    if !ui.is_dialog_open(DLG_TIMELINE_COLORS) {
        return;
    }

    use crate::state::{TimelineColorPrefs, TimelineColorPriority, TimelineColorTab};
    use crate::theme::{format_hex_rgb, parse_hex_rgb};

    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;

    let prefs_snap = app.snap.timeline_color_prefs.clone();
    let projects_snap = app.snap.projects.clone();
    let override_count = app
        .snap
        .timeline_blocks
        .iter()
        .filter(|b| b.kind == crate::state::BlockKind::Actual && b.color_override.is_some())
        .count();
    let mut priority_val = prefs_snap.priority;

    // 汇总全部可用标签（自定义规则 + 时间块 + 笔记），置顶 focused_tag，其次已自定义
    let mut tag_map: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for k in prefs_snap.tag_colors.keys() {
        let nk = TimelineColorPrefs::normalize_tag_key(k);
        if !nk.is_empty() {
            tag_map.entry(nk.clone()).or_insert(nk);
        }
    }
    for b in &app.snap.timeline_blocks {
        for tg in &b.tags {
            let nk = TimelineColorPrefs::normalize_tag_key(tg);
            if !nk.is_empty() {
                tag_map.entry(nk).or_insert_with(|| tg.clone());
            }
        }
    }
    for n in &app.snap.notes {
        for tg in &n.tags {
            let nk = TimelineColorPrefs::normalize_tag_key(tg);
            if !nk.is_empty() {
                tag_map.entry(nk).or_insert_with(|| tg.clone());
            }
        }
    }
    let focused_tag_snap = app.timeline_color_modal.focused_tag.clone();
    let focused_proj_snap = app.timeline_color_modal.focused_project_id;
    let mut ordered_tags: Vec<(String, String, Option<u32>)> = tag_map
        .into_iter()
        .map(|(k, display)| {
            let c = prefs_snap.tag_colors.get(&k).copied();
            (k, display, c)
        })
        .collect();
    ordered_tags.sort_by(|a, b| {
        let a_focus = focused_tag_snap.as_deref() == Some(a.0.as_str());
        let b_focus = focused_tag_snap.as_deref() == Some(b.0.as_str());
        b_focus
            .cmp(&a_focus)
            .then_with(|| b.2.is_some().cmp(&a.2.is_some()))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut set_tag_color: Option<(String, Option<u32>)> = None;
    let mut set_proj_color: Option<(Id, u32)> = None;
    let mut set_default_kind: Option<(&'static str, u32)> = None;
    let mut add_tag_rule = false;
    let mut apply_custom_tag_hex = false;
    let mut apply_custom_proj_hex = false;
    let mut clear_all_overrides = false;
    let mut reset_all = false;
    let mut close_now = false;
    let mut next_focus_tag: Option<Option<String>> = None;
    let mut next_focus_proj: Option<Option<Id>> = None;
    let mut pick_new_tag_col: Option<Option<u32>> = None;
    let prev_tab = app.timeline_color_modal.tab;

    ui.dialog(DLG_TIMELINE_COLORS).children(|ui| {
        ui.column().w_fill().gap(10).children(|ui| {
            if dialog_header(ui, "时间块配色方案", None) {
                close_now = true;
            }
            // 优先级切换
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.text("配色优先级").text_sm().font_semibold();
                        ui.segmented(&mut priority_val).small().children(|g| {
                            g.item(TimelineColorPriority::TagFirst, "标签优先（#标签 > 项目）");
                            g.item(TimelineColorPriority::ProjectFirst, "项目优先（项目 > #标签）");
                        });
                    });

                // 子页签
                ui.segmented(&mut app.timeline_color_modal.tab)
                    .small()
                    .children(|g| {
                        g.item(
                            TimelineColorTab::Tags,
                            format!("标签配色 ({})", prefs_snap.tag_colors.len()),
                        );
                        g.item(
                            TimelineColorTab::Projects,
                            format!("项目配色 ({})", projects_snap.len()),
                        );
                        g.item(
                            TimelineColorTab::Defaults,
                            format!("默认与覆盖 ({override_count})"),
                        );
                    });

                divider_h(ui, border);

                match app.timeline_color_modal.tab {
                    TimelineColorTab::Tags => {
                        ui.container(inner_card_style(&t).p(8).gap(6)).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.container(
                                    Style::row()
                                        .w(14)
                                        .h(14)
                                        .rounded(4)
                                        .bg(Color::hex(app.timeline_color_modal.new_tag_color))
                                        .border(1, border),
                                )
                                .children(|_| {});
                                let inp = ui
                                    .text_input(&mut app.timeline_color_modal.new_tag_draft)
                                    .placeholder("输入标签名（如 开发 / 会议 / 评审）")
                                    .small()
                                    .w_fill()
                                    .response();
                                if inp.submitted() {
                                    add_tag_rule = true;
                                }
                                if ui
                                    .button("添加规则")
                                    .primary()
                                    .small()
                                    .icon(IconName::Plus)
                                    .clicked()
                                {
                                    add_tag_rule = true;
                                }
                            });
                            render_color_swatch_strip(
                                ui,
                                "new-tag-col",
                                Some(app.timeline_color_modal.new_tag_color),
                                false,
                                18.0,
                                &mut pick_new_tag_col,
                            );
                        });

                        ui.scroll().w_fill().h(250).children(|ui| {
                            ui.column().w_fill().gap(6).children(|ui| {
                                if ordered_tags.is_empty() {
                                    ui.text("暂无标签，请在上方输入标签名添加配色规则。")
                                        .text_sm()
                                        .muted();
                                }
                                for (tkey, display, cur_col) in &ordered_tags {
                                    let is_focused =
                                        focused_tag_snap.as_deref() == Some(tkey.as_str());
                                    let dot_col = cur_col
                                        .map(Color::hex)
                                        .unwrap_or_else(|| Color::hex(0x94A3B8));
                                    let mut row_pick: Option<Option<u32>> = None;
                                    ui.key(format!("tcol-row-{tkey}"), |ui| {
                                        let st = Style::column()
                                            .w_fill()
                                            .p(8)
                                            .gap(5)
                                            .rounded(t.radius_sm)
                                            .bg(if is_focused {
                                                accent.alpha(0.08)
                                            } else {
                                                t.muted.alpha(0.55)
                                            })
                                            .border(1, if is_focused { accent } else { border });
                                        ui.container(st).children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .items_center()
                                                .justify_between()
                                                .gap(6)
                                                .children(|ui| {
                                                    let ((), lbl_resp) = ui
                                                        .container(
                                                            Style::row().gap(6).items_center(),
                                                        )
                                                        .children_with_response(|ui| {
                                                            ui.container(
                                                                Style::row()
                                                                    .w(10)
                                                                    .h(10)
                                                                    .rounded(5)
                                                                    .bg(dot_col),
                                                            )
                                                            .children(|_| {});
                                                            ui.text(format!("#{display}"))
                                                                .text_sm()
                                                                .font_semibold();
                                                            if let Some(rgb) = cur_col {
                                                                ui.badge(format_hex_rgb(*rgb))
                                                                    .tone(Tone::Accent);
                                                            } else {
                                                                ui.badge("自动")
                                                                    .tone(Tone::Neutral);
                                                            }
                                                        });
                                                    if lbl_resp.clicked() {
                                                        next_focus_tag = Some(Some(tkey.clone()));
                                                    }
                                                    if cur_col.is_some()
                                                        && ui.button("重置").ghost().small().clicked()
                                                    {
                                                        row_pick = Some(None);
                                                    }
                                                });
                                            render_color_swatch_strip(
                                                ui,
                                                &format!("tag-{tkey}"),
                                                *cur_col,
                                                false,
                                                18.0,
                                                &mut row_pick,
                                            );
                                        });
                                    });
                                    if let Some(p) = row_pick {
                                        set_tag_color = Some((tkey.clone(), p));
                                    }
                                }
                            });
                        });

                        if let Some(ref ftag) = focused_tag_snap {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(format!("自定义 #{ftag} 色值"))
                                    .text_sm()
                                    .muted();
                                let inp = ui
                                    .text_input(&mut app.timeline_color_modal.tag_hex_draft)
                                    .placeholder("#3B63D6")
                                    .mono()
                                    .small()
                                    .w(100)
                                    .response();
                                if inp.submitted() {
                                    apply_custom_tag_hex = true;
                                }
                                if ui.button("应用").outline().small().clicked() {
                                    apply_custom_tag_hex = true;
                                }
                            });
                        }
                    }
                    TimelineColorTab::Projects => {
                        ui.scroll().w_fill().h(280).children(|ui| {
                            ui.column().w_fill().gap(6).children(|ui| {
                                if projects_snap.is_empty() {
                                    ui.text("当前组织暂无项目").text_sm().muted();
                                }
                                for proj in &projects_snap {
                                    let is_focused = focused_proj_snap == Some(proj.id);
                                    let mut row_pick: Option<Option<u32>> = None;
                                    ui.key(format!("pcol-row-{}", proj.id), |ui| {
                                        let st = Style::column()
                                            .w_fill()
                                            .p(8)
                                            .gap(5)
                                            .rounded(t.radius_sm)
                                            .bg(if is_focused {
                                                accent.alpha(0.08)
                                            } else {
                                                t.muted.alpha(0.55)
                                            })
                                            .border(1, if is_focused { accent } else { border });
                                        ui.container(st).children(|ui| {
                                            let ((), lbl_resp) = ui
                                                .container(Style::row().gap(6).items_center())
                                                .children_with_response(|ui| {
                                                    ui.container(
                                                        Style::row()
                                                            .w(10)
                                                            .h(10)
                                                            .rounded(5)
                                                            .bg(Color::hex(proj.color)),
                                                    )
                                                    .children(|_| {});
                                                    ui.text(&proj.name).text_sm().font_semibold();
                                                    ui.badge(format_hex_rgb(proj.color))
                                                        .tone(Tone::Neutral);
                                                });
                                            if lbl_resp.clicked() {
                                                next_focus_proj = Some(Some(proj.id));
                                            }
                                            render_color_swatch_strip(
                                                ui,
                                                &format!("proj-{}", proj.id),
                                                Some(proj.color),
                                                false,
                                                18.0,
                                                &mut row_pick,
                                            );
                                        });
                                    });
                                    if let Some(Some(rgb)) = row_pick {
                                        set_proj_color = Some((proj.id, rgb));
                                    }
                                }
                            });
                        });

                        if let Some(fpid) = focused_proj_snap
                            && let Some(p) = projects_snap.iter().find(|x| x.id == fpid)
                        {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(format!("自定义「{}」色值", p.name))
                                    .text_sm()
                                    .muted();
                                let inp = ui
                                    .text_input(&mut app.timeline_color_modal.project_hex_draft)
                                    .placeholder("#3B63D6")
                                    .mono()
                                    .small()
                                    .w(100)
                                    .response();
                                if inp.submitted() {
                                    apply_custom_proj_hex = true;
                                }
                                if ui.button("应用").outline().small().clicked() {
                                    apply_custom_proj_hex = true;
                                }
                            });
                        }
                    }
                    TimelineColorTab::Defaults => {
                        for (key, label, cur_rgb) in [
                            ("unassigned", "未归属实际块", prefs_snap.unassigned_color),
                            ("planned", "排班计划块", prefs_snap.planned_color),
                            ("fixed", "固定日程块", prefs_snap.fixed_color),
                        ] {
                            let mut row_pick: Option<Option<u32>> = None;
                            ui.key(format!("def-{key}"), |ui| {
                                ui.container(inner_card_style(&t).p(9).gap(6)).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.container(
                                            Style::row()
                                                .w(12)
                                                .h(12)
                                                .rounded(4)
                                                .bg(Color::hex(cur_rgb)),
                                        )
                                        .children(|_| {});
                                        ui.text(label).text_sm().font_semibold();
                                        ui.badge(format_hex_rgb(cur_rgb)).tone(Tone::Neutral);
                                    });
                                    render_color_swatch_strip(
                                        ui,
                                        &format!("def-{key}"),
                                        Some(cur_rgb),
                                        false,
                                        20.0,
                                        &mut row_pick,
                                    );
                                });
                            });
                            if let Some(Some(rgb)) = row_pick {
                                set_default_kind = Some((key, rgb));
                            }
                        }

                        ui.container(inner_card_style(&t).p(9).gap(6)).children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.text(format!(
                                        "当前可见记录中有 {override_count} 条设置了独立颜色覆盖"
                                    ))
                                    .text_sm()
                                    .muted();
                                    if override_count > 0
                                        && ui.button("清除全部单条覆盖").danger().small().clicked()
                                    {
                                        clear_all_overrides = true;
                                    }
                                });
                        });
                    }
                }

                divider_h(ui, border);
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        if ui
                            .button("恢复全部默认")
                            .ghost()
                            .small()
                            .icon(IconName::Refresh)
                            .clicked()
                        {
                            reset_all = true;
                        }
                        if ui.button("完成").primary().small().clicked() {
                            close_now = true;
                        }
                    });
            });
        });

    if app.timeline_color_modal.tab != prev_tab {
        match app.timeline_color_modal.tab {
            TimelineColorTab::Tags => {
                app.timeline_color_modal.focused_project_id = None;
                app.timeline_color_modal.project_hex_draft.clear();
            }
            TimelineColorTab::Projects => {
                app.timeline_color_modal.focused_tag = None;
                app.timeline_color_modal.tag_hex_draft.clear();
            }
            TimelineColorTab::Defaults => {
                app.timeline_color_modal.focused_tag = None;
                app.timeline_color_modal.focused_project_id = None;
                app.timeline_color_modal.tag_hex_draft.clear();
                app.timeline_color_modal.project_hex_draft.clear();
            }
        }
    }
    if priority_val != prefs_snap.priority {
        app.set_timeline_color_priority(priority_val);
    }
    if let Some(Some(rgb)) = pick_new_tag_col {
        app.timeline_color_modal.new_tag_color = rgb;
    }
    if let Some(ft) = next_focus_tag {
        if let Some(ref k) = ft {
            app.timeline_color_modal.tag_hex_draft = prefs_snap
                .tag_colors
                .get(k)
                .map(|c| format_hex_rgb(*c))
                .unwrap_or_default();
        } else {
            app.timeline_color_modal.tag_hex_draft.clear();
        }
        app.timeline_color_modal.focused_tag = ft;
    }
    if let Some(fp) = next_focus_proj {
        if let Some(pid) = fp {
            app.timeline_color_modal.project_hex_draft = projects_snap
                .iter()
                .find(|p| p.id == pid)
                .map(|p| format_hex_rgb(p.color))
                .unwrap_or_default();
        } else {
            app.timeline_color_modal.project_hex_draft.clear();
        }
        app.timeline_color_modal.focused_project_id = fp;
    }
    if add_tag_rule {
        let key = TimelineColorPrefs::normalize_tag_key(&app.timeline_color_modal.new_tag_draft);
        if !key.is_empty() {
            let col = app.timeline_color_modal.new_tag_color;
            app.timeline_color_modal.new_tag_draft.clear();
            app.timeline_color_modal.focused_tag = Some(key.clone());
            app.timeline_color_modal.tag_hex_draft = format_hex_rgb(col);
            app.set_tag_color_rule(&key, Some(col));
        }
    }
    if let Some((tkey, col_opt)) = set_tag_color {
        if let Some(rgb) = col_opt {
            app.timeline_color_modal.focused_tag = Some(tkey.clone());
            app.timeline_color_modal.tag_hex_draft = format_hex_rgb(rgb);
        }
        app.set_tag_color_rule(&tkey, col_opt);
    }
    if apply_custom_tag_hex
        && let Some(ftag) = app.timeline_color_modal.focused_tag.clone()
    {
        if let Some(rgb) = parse_hex_rgb(&app.timeline_color_modal.tag_hex_draft) {
            app.timeline_color_modal.tag_hex_draft = format_hex_rgb(rgb);
            app.set_tag_color_rule(&ftag, Some(rgb));
        } else {
            app.push_toast(
                crate::bus::ToastTone::Danger,
                "色值格式无效，请输入 #RRGGBB",
            );
        }
    }
    if let Some((pid, rgb)) = set_proj_color {
        app.timeline_color_modal.focused_project_id = Some(pid);
        app.timeline_color_modal.project_hex_draft = format_hex_rgb(rgb);
        app.set_project_color(pid, rgb);
    }
    if apply_custom_proj_hex
        && let Some(pid) = app.timeline_color_modal.focused_project_id
    {
        if let Some(rgb) = parse_hex_rgb(&app.timeline_color_modal.project_hex_draft) {
            app.timeline_color_modal.project_hex_draft = format_hex_rgb(rgb);
            app.set_project_color(pid, rgb);
        } else {
            app.push_toast(
                crate::bus::ToastTone::Danger,
                "色值格式无效，请输入 #RRGGBB",
            );
        }
    }
    if let Some((kind, rgb)) = set_default_kind {
        match kind {
            "unassigned" => app.snap.timeline_color_prefs.unassigned_color = rgb,
            "planned" => app.snap.timeline_color_prefs.planned_color = rgb,
            "fixed" => app.snap.timeline_color_prefs.fixed_color = rgb,
            _ => {}
        }
        app.save_timeline_color_prefs();
    }
    if clear_all_overrides {
        app.clear_all_entry_color_overrides();
    }
    if reset_all {
        app.reset_timeline_color_prefs();
    }
    let dismissed = ui.dialog_dismissed(DLG_TIMELINE_COLORS);
    if close_now || dismissed {
        app.timeline_color_modal.focused_tag = None;
        app.timeline_color_modal.focused_project_id = None;
        app.timeline_color_modal.tag_hex_draft.clear();
        app.timeline_color_modal.project_hex_draft.clear();
        if close_now {
            ui.close_dialog(DLG_TIMELINE_COLORS);
        }
    }
}

fn render_ai_goal_planner_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_ai_goal_planner_modal {
        app.show_ai_goal_planner_modal = false;
        app.ai_goal_planner_focus_req = true;
        ui.open_dialog(DLG_AI_GOAL_PLANNER);
    }

    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let body_h = (ui.window_size().1 - 240.0).clamp(240.0, 440.0);

    let mut proj_opts: Vec<(String, String)> = vec![("".into(), "收件箱（不绑定项目）".into())];
    for p in &app.snap.projects {
        proj_opts.push((p.id.to_string(), p.name.clone()));
    }
    let mut proj_key = app
        .ai_goal_planner
        .project_id
        .map(|id| id.to_string())
        .unwrap_or_default();

    let mut gen_local = false;
    let mut send_to_llm = false;
    let mut apply_now = false;
    let mut close_now = false;
    let mut fill_idea: Option<&'static str> = None;

    ui.dialog(DLG_AI_GOAL_PLANNER).children(|ui| {
        ui.column().w_fill().gap(10).children(|ui| {
            if dialog_header(ui, "✨ AI 国风目标与功课规划器", None) {
                close_now = true;
            }
            ui.scroll().w_fill().h(body_h).children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.text("输入一个阶段目标（如「三个月掌握 Rust 异步并保持每天运动」），可一键离线智能生成，或交由已配置的 AI 模型深度规划。")
                    .text_sm()
                    .muted();

                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let resp = ui
                        .text_input(&mut app.ai_goal_planner.goal_draft)
                        .placeholder("描述你想养成的习惯或达成的阶段目标…")
                        .w_fill()
                        .response();
                    if app.ai_goal_planner_focus_req {
                        ui.focus(&resp);
                        app.ai_goal_planner_focus_req = false;
                    }
                    if resp.submitted() {
                        gen_local = true;
                    }
                });

                    ui.flow().w_fill().gap(6).items_center().children(|ui| {
                        for (label, sample) in [
                            ("学习进阶", "三个月掌握 Rust 异步并坚持技术输出"),
                            ("体魄精进", "每天坚持运动拉伸与早睡早起"),
                            ("作品交付", "一个月内完成新版本开发上线并复盘"),
                            ("作息调养", "减少熬夜刷屏，养成晨读与静茗复盘习惯"),
                        ] {
                            ui.key(label, |ui| {
                                if ui.button(label).outline().small().clicked() {
                                    fill_idea = Some(sample);
                                }
                            });
                        }
                    });

                    ui.flow().w_fill().gap(6).items_center().children(|ui| {
                        ui.text("项目").text_sm().muted();
                        if ui.select(&mut proj_key, &proj_opts).small().w(160).changed() {
                            app.ai_goal_planner.project_id =
                                uuid::Uuid::parse_str(&proj_key).ok();
                        }
                        if ui
                            .button("⚡ 离线智能生成")
                            .primary()
                            .small()
                            .clicked()
                        {
                            gen_local = true;
                        }
                        if ui
                            .button("✨ AI 深度规划")
                            .outline()
                            .small()
                            .icon(IconName::Sparkle)
                            .clicked()
                        {
                            send_to_llm = true;
                        }
                    });

                    if let Some(ref mut draft) = app.ai_goal_planner.draft {
                        divider_h(ui, border);
                        ui.container(inner_card_style(&t).p(10).gap(4)).children(|ui| {
                            ui.text("方案总纲").text_sm().font_bold().text_color(accent);
                            ui.text(&draft.summary).text_sm();
                        });

                        if !draft.tasks.is_empty() {
                            ui.text(format!("重复任务（{}）", draft.tasks.len()))
                                .text_sm()
                                .font_semibold();
                            for (idx, tk) in draft.tasks.iter_mut().enumerate() {
                                ui.key(format!("pt-{idx}"), |ui| {
                                    ui.row()
                                        .w_fill()
                                        .gap(6)
                                        .items_center()
                                        .justify_between()
                                        .children(|ui| {
                                            ui.checkbox(&mut tk.selected, &tk.title);
                                            ui.row().gap(4).items_center().children(|ui| {
                                                if let Some(lbl) =
                                                    kejian_core::recurrence::format_recurrence_label(
                                                        tk.recurrence_rule.as_deref(),
                                                    )
                                                {
                                                    ui.badge(lbl).tone(Tone::Accent);
                                                }
                                                let dl = kejian_core::gamification::TaskDifficulty::parse(
                                                    &tk.difficulty,
                                                )
                                                .map(|d| d.label_zh())
                                                .unwrap_or("常");
                                                ui.badge(dl).tone(Tone::Neutral);
                                            });
                                        });
                                });
                            }
                        }

                        if !draft.habits.is_empty() {
                            ui.text(format!("功课 / 日课（{}）", draft.habits.len()))
                                .text_sm()
                                .font_semibold();
                            for (idx, hb) in draft.habits.iter_mut().enumerate() {
                                ui.key(format!("ph-{idx}"), |ui| {
                                    ui.row()
                                        .w_fill()
                                        .gap(8)
                                        .items_center()
                                        .justify_between()
                                        .children(|ui| {
                                            ui.checkbox(&mut hb.selected, &hb.title);
                                            ui.row().gap(4).items_center().children(|ui| {
                                                let kl = if hb.kind == "negative" {
                                                    "戒律"
                                                } else if hb.kind == "both" {
                                                    "双修"
                                                } else {
                                                    "修身"
                                                };
                                                ui.badge(kl).tone(if hb.kind == "negative" {
                                                    Tone::Warning
                                                } else {
                                                    Tone::Success
                                                });
                                                if let Some(lbl) =
                                                    kejian_core::recurrence::format_recurrence_label(
                                                        Some(&hb.cadence_rule),
                                                    )
                                                {
                                                    ui.badge(lbl).tone(Tone::Neutral);
                                                }
                                            });
                                        });
                                });
                            }
                        }

                        if !draft.rewards.is_empty() {
                            ui.text(format!("雅赏阁自赏（{}）", draft.rewards.len()))
                                .text_sm()
                                .font_semibold();
                            for (idx, rw) in draft.rewards.iter_mut().enumerate() {
                                ui.key(format!("pr-{idx}"), |ui| {
                                    ui.row()
                                        .w_fill()
                                        .gap(8)
                                        .items_center()
                                        .justify_between()
                                        .children(|ui| {
                                            ui.checkbox(&mut rw.selected, &rw.title);
                                            ui.badge(format!("{} 青蚨", rw.cost_coins))
                                                .tone(Tone::Warning);
                                        });
                                });
                            }
                        }
                    }
                });
            });

            divider_h(ui, border);
            let has_draft = app.ai_goal_planner.draft.is_some();
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    if ui.button("取消").ghost().small().clicked() {
                        close_now = true;
                    }
                    if has_draft
                        && ui
                            .button("一键落库选中项")
                            .primary()
                            .small()
                            .icon(IconName::Check)
                            .clicked()
                    {
                        apply_now = true;
                    }
                });
            });
        });

    if let Some(sample) = fill_idea {
        app.ai_goal_planner.goal_draft = sample.to_string();
        app.ai_goal_planner.draft = Some(kejian_core::gamification::generate_local_gamified_plan(sample));
    } else if gen_local {
        let g = app.ai_goal_planner.goal_draft.clone();
        app.ai_goal_planner.draft = Some(kejian_core::gamification::generate_local_gamified_plan(&g));
    }
    if send_to_llm {
        let goal = app.ai_goal_planner.goal_draft.trim().to_string();
        let topic = if goal.is_empty() {
            "日常精进与作息优化".to_string()
        } else {
            goal
        };
        app.ai_input_draft = format!(
            "请围绕我的目标「{topic}」，为我生成一套国风游戏化方案：包含 2–3 个带重复周期与难度的任务、3 个正向或戒律功课，以及 2 个青蚨雅赏奖励，供我审核确认后落库。"
        );
        app.active_tab = Tab::Ai;
        close_now = true;
        app.push_toast(
            crate::bus::ToastTone::Info,
            "已填入 AI 规划提示词，点击「发送」即可生成待确认卡片",
        );
    }
    if apply_now {
        if let Some(plan) = app.ai_goal_planner.draft.take() {
            let pid = app.ai_goal_planner.project_id;
            app.apply_gamified_plan(pid, plan);
            app.workbench_center_view = crate::state::WorkbenchCenterView::HabitsRewards;
            close_now = true;
        }
    }
    if close_now {
        ui.close_dialog(DLG_AI_GOAL_PLANNER);
    }
}

fn help_row(ui: &mut Ui<'_>, syntax: &str, desc: &str) {
    ui.row()
        .w_fill()
        .items_center()
        .justify_between()
        .gap(12)
        .children(|ui| {
            ui.badge(syntax).tone(Tone::Accent);
            ui.text(desc).text_sm().muted();
        });
}

fn render_equation_edit_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.close_equation_modal {
        app.close_equation_modal = false;
        ui.close_dialog(DLG_EQUATION_EDIT);
    }
    if app.show_equation_modal {
        app.show_equation_modal = false;
        if app.editing_equation.is_some() {
            ui.open_dialog(DLG_EQUATION_EDIT);
        }
    }

    let t = ui.theme();
    let dark = app.settings.dark_mode;
    let is_open = ui.is_dialog_open(DLG_EQUATION_EDIT);
    let can_toggle = app.eq_modal_can_toggle_mode;
    let is_display = app.eq_modal_is_display;

    // 提前按 (src, is_display, dark) 更新 STIX TeX 预览位图缓存，避免在 dialog 闭包内产生借用冲突
    let preview_state: Option<Result<(cpui::Bitmap, f32, f32), String>> =
        if is_open && let Some((_, ref src)) = app.editing_equation {
            let trimmed = src.trim();
            if trimmed.is_empty() {
                None
            } else {
                let needs_rebuild = match app.eq_preview_cache.as_ref() {
                    Some((cached_src, cached_disp, cached_dark, _)) => {
                        cached_src != src || *cached_disp != is_display || *cached_dark != dark
                    }
                    None => true,
                };
                if needs_rebuild {
                    let fg_rgb = if dark {
                        if is_display {
                            [232, 237, 245]
                        } else {
                            [165, 180, 252]
                        }
                    } else if is_display {
                        [24, 24, 27]
                    } else {
                        [67, 56, 202]
                    };
                    let font_px = if is_display { 24.0 } else { 20.0 };
                    let rendered = kejian_notes::rasterize_math_to_rgba(
                        src, is_display, font_px, fg_rgb, 440.0, 2.0,
                    )
                    .and_then(|mb| {
                        let lw = mb.bitmap.logical_w;
                        let lh = mb.bitmap.logical_h;
                        cpui::Bitmap::from_rgba(mb.bitmap.width, mb.bitmap.height, mb.bitmap.rgba)
                            .map(|bmp| (bmp, lw, lh))
                            .ok_or_else(|| "公式位图尺寸无效".to_string())
                    });
                    app.eq_preview_cache = Some((src.clone(), is_display, dark, rendered));
                }
                app.eq_preview_cache.as_ref().map(|(_, _, _, r)| r.clone())
            }
        } else {
            None
        };

    let mode_badge_txt = if is_display {
        "块级公式 ($$...$$)"
    } else {
        "行内公式 ($...$)"
    };
    let unicode_fallback = app
        .editing_equation
        .as_ref()
        .map(|(_, s)| kejian_notes::render_latex_unicode(s))
        .unwrap_or_default();

    let mut apply_now = false;
    let mut cancel_now = false;
    let mut delete_now = false;
    let mut append_sym: Option<&'static str> = None;

    ui.dialog(DLG_EQUATION_EDIT).children(|ui| {
        if let Some((_, ref mut eq_src)) = app.editing_equation {
            let eq_empty = eq_src.trim().is_empty();
            ui.column().w_fill().gap(10).children(|ui| {
                // 1. 跨平台关闭顶栏（macOS 左上角 × / Windows & Linux 右上角 ×）
                if dialog_header(ui, "编辑 LaTeX 公式", Some(mode_badge_txt)) {
                    cancel_now = true;
                }

                // 2. 实时 STIX Two Math 渲染预览区
                let preview_bg = if dark {
                    Color::hex(0x191D2C)
                } else {
                    Color::hex(0xF5F6FC)
                };
                let preview_border = match preview_state.as_ref() {
                    Some(Err(_)) => Color::hex(0xEF4444).alpha(0.55),
                    _ => Color::hex(0x6366F1).alpha(if dark { 0.40 } else { 0.25 }),
                };
                ui.container(
                    inner_card_style(&t)
                        .bg(preview_bg)
                        .border(1.0, preview_border)
                        .w_fill()
                        .h(92.0)
                        .p(8)
                        .items_center()
                        .justify_center(),
                )
                .children(|ui| match preview_state.as_ref() {
                    None => {
                        ui.text("输入 LaTeX 源码以实时预览")
                            .text_sm()
                            .muted();
                    }
                    Some(Ok((bmp, lw, lh))) => {
                        let scale = (440.0 / lw.max(1.0)).min(76.0 / lh.max(1.0)).min(1.0);
                        let dw = (lw * scale).max(1.0);
                        let dh = (lh * scale).max(1.0);
                        ui.image(bmp).size(dw, dh).alt("LaTeX 公式预览");
                    }
                    Some(Err(err)) => {
                        ui.column()
                            .w_fill()
                            .gap(4)
                            .items_center()
                            .justify_center()
                            .children(|ui| {
                                ui.text(format!("语法提示：{err}"))
                                    .text_sm()
                                    .text_color(Color::hex(0xEF4444))
                                    .truncate();
                                if !unicode_fallback.is_empty() {
                                    ui.text(&unicode_fallback).text_sm().muted().truncate();
                                }
                            });
                    }
                });

                // 3. 模式切换（仅段落唯一公式时允许切换行内 ↔ 块级）
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.text("显示模式").text_sm().muted();
                        if can_toggle {
                            ui.segmented(&mut app.eq_modal_is_display)
                                .small()
                                .children(|g| {
                                    g.item(false, "行内公式 ($...$)");
                                    g.item(true, "块级公式 ($$...$$)");
                                });
                        } else {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.badge("行内公式 ($...$)").tone(Tone::Accent);
                                ui.text("嵌于段落正文中").text_sm().muted();
                            });
                        }
                    });

                // 4. 自动聚焦 LaTeX 输入框（Enter 应用）
                let inp = ui
                    .text_input(eq_src)
                    .placeholder(r"例如 \sum_{i=1}^n x_i^2 或 \frac{a+b}{c}")
                    .w_fill()
                    .response();
                if app.eq_modal_focus_req {
                    ui.focus(&inp);
                    app.eq_modal_focus_req = false;
                }
                if let Some(cursor_pos) = app.eq_modal_cursor_req.take() {
                    let mut c = cursor_pos.min(eq_src.len());
                    while c > 0 && !eq_src.is_char_boundary(c) {
                        c -= 1;
                    }
                    ui.select_text(&inp, c..c);
                }
                if inp.submitted() && !eq_empty {
                    apply_now = true;
                }

                // 5. 常用符号快捷芯片
                ui.flow().gap(4).items_center().children(|ui| {
                    for (lbl, sym) in [
                        ("分式", r"\frac{a}{b}"),
                        ("根号", r"\sqrt{x}"),
                        ("求和", r"\sum_{i=1}^n"),
                        ("积分", r"\int_{0}^{1}"),
                        ("极限", r"\lim_{x \to 0}"),
                        ("矩阵", r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"),
                        ("上下标", r"x_{i}^{2}"),
                        ("α", r"\alpha"),
                        ("β", r"\beta"),
                        ("θ", r"\theta"),
                        ("π", r"\pi"),
                        ("≤", r"\le"),
                        ("≥", r"\ge"),
                        ("≠", r"\ne"),
                        ("→", r"\to"),
                        ("∞", r"\infty"),
                    ] {
                        ui.key(format!("eq-dlg-sym-{lbl}"), |ui| {
                            if ui.button(lbl).outline().small().clicked() {
                                append_sym = Some(sym);
                            }
                        });
                    }
                });

                divider_h(ui, t.border);

                // 6. 底部状态与动作按钮
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            match preview_state.as_ref() {
                                None => {
                                    ui.badge("等待输入").tone(Tone::Neutral);
                                }
                                Some(Ok(_)) => {
                                    ui.badge("✓ TeX 排版就绪").tone(Tone::Success);
                                }
                                Some(Err(_)) => {
                                    ui.badge("⚠ 语法提示").tone(Tone::Warning);
                                }
                            }
                            ui.text("Enter 应用 · Esc 取消").text_sm().muted();
                        });
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui.button("删除公式").ghost().small().clicked() {
                                delete_now = true;
                            }
                            if ui.button("取消").ghost().small().clicked() {
                                cancel_now = true;
                            }
                            let apply_btn = ui
                                .button("应用")
                                .primary()
                                .small()
                                .disabled(eq_empty);
                            let apply_btn = if eq_empty {
                                apply_btn.tooltip("请输入 LaTeX 公式源码，或点击「删除公式」")
                            } else {
                                apply_btn
                            };
                            if apply_btn.clicked() && !eq_empty {
                                apply_now = true;
                            }
                        });
                    });
            });
        }
    });

    // 严格置于 ui.dialog(...) 声明之后处理结果与 dialog_dismissed（CPUI 0.4.3 规范）
    let dismissed = ui.dialog_dismissed(DLG_EQUATION_EDIT);
    if let Some(sym) = append_sym
        && let Some((_, ref mut src)) = app.editing_equation
    {
        if !src.is_empty() && !src.ends_with(' ') {
            src.push(' ');
        }
        src.push_str(sym);
        app.eq_modal_focus_req = true;
        app.eq_modal_cursor_req = Some(src.len());
    }
    if delete_now
        && let Some((pos, _)) = app.editing_equation.take()
    {
        if app.note_canvas.session.delete_equation_at(pos) {
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        } else {
            app.push_toast(
                crate::bus::ToastTone::Warning,
                "当前文档已被后台同步更新，未能删除该公式",
            );
        }
        app.note_canvas.set_editing_equation_preview(None);
        app.eq_preview_cache = None;
        app.eq_modal_focus_req = false;
        app.eq_modal_cursor_req = None;
        ui.close_dialog(DLG_EQUATION_EDIT);
    } else if apply_now
        && let Some((pos, src)) = app.editing_equation.take()
    {
        if src.trim().is_empty() {
            app.editing_equation = Some((pos, src));
            app.push_toast(
                crate::bus::ToastTone::Warning,
                "请输入 LaTeX 公式源码，或点击「删除公式」",
            );
        } else if app.note_canvas.session.equation_at(pos).is_none() {
            app.note_canvas.set_editing_equation_preview(None);
            app.eq_preview_cache = None;
            app.eq_modal_focus_req = false;
            app.eq_modal_cursor_req = None;
            app.push_toast(
                crate::bus::ToastTone::Warning,
                "当前文档已被后台同步更新，请重新点击公式编辑",
            );
            ui.close_dialog(DLG_EQUATION_EDIT);
        } else {
            app.note_canvas.session.set_equation_at(pos, &src);
            if app.eq_modal_can_toggle_mode {
                let align = if app.eq_modal_is_display {
                    kejian_notes::rich_editor::Align::Center
                } else {
                    kejian_notes::rich_editor::Align::Left
                };
                app.note_canvas.session.set_block_align(pos.block, align);
            }
            app.note_canvas.set_editing_equation_preview(None);
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
            app.eq_preview_cache = None;
            app.eq_modal_focus_req = false;
            app.eq_modal_cursor_req = None;
            ui.close_dialog(DLG_EQUATION_EDIT);
        }
    } else if cancel_now || dismissed {
        app.editing_equation = None;
        app.eq_preview_cache = None;
        app.eq_modal_focus_req = false;
        app.eq_modal_cursor_req = None;
        app.note_canvas.set_editing_equation_preview(None);
        if cancel_now {
            ui.close_dialog(DLG_EQUATION_EDIT);
        }
    } else if ui.is_dialog_open(DLG_EQUATION_EDIT)
        && let Some((pos, src)) = app.editing_equation.as_ref()
    {
        app.note_canvas
            .set_editing_equation_preview(Some((*pos, src.clone())));
    }
}

#[cfg(test)]
mod tests {
    use super::{build_palette_entries, PaletteAction};

    #[test]
    fn command_palette_filters_commands_notes_and_create_fallback() {
        let id1 = uuid::Uuid::new_v4();
        let id2 = uuid::Uuid::new_v4();
        let notes = vec![
            (id1, "产品周报".to_string(), vec!["M6".to_string()]),
            (id2, "架构设计".to_string(), vec!["rust".to_string()]),
        ];
        let tid1 = uuid::Uuid::new_v4();
        let tid2 = uuid::Uuid::new_v4();
        let tasks = vec![
            (tid1, "压测同步链路".to_string(), "同步引擎".to_string(), false),
            (tid2, "已归档任务".to_string(), "文档".to_string(), true),
        ];

        let all = build_palette_entries("", &notes, &tasks);
        assert!(all.iter().any(|e| e.action == PaletteAction::ToggleTimer));
        assert!(all.iter().any(|e| e.action == PaletteAction::OpenDailyNote));
        assert!(all.iter().any(|e| e.action == PaletteAction::FocusQuickCapture));
        assert!(all.iter().any(|e| e.action == PaletteAction::PreviewSchedule));
        assert!(all.iter().any(|e| e.action == PaletteAction::OpenNote(id1)));
        assert!(all.iter().any(|e| e.action == PaletteAction::OpenTask(tid1)));
        assert!(!all.iter().any(|e| e.action == PaletteAction::OpenTask(tid2)));

        let by_tag = build_palette_entries("rust", &notes, &tasks);
        assert!(by_tag.iter().any(|e| e.action == PaletteAction::OpenNote(id2)));

        let by_task = build_palette_entries("同步引擎", &notes, &tasks);
        assert!(by_task.iter().any(|e| e.action == PaletteAction::OpenTask(tid1)));

        let missing = build_palette_entries("全新思路", &notes, &tasks);
        assert!(missing
            .iter()
            .any(|e| e.action == PaletteAction::CreateNote(Some("全新思路".into()))));

        let exact = build_palette_entries("产品周报", &notes, &tasks);
        assert!(!exact
            .iter()
            .any(|e| matches!(e.action, PaletteAction::CreateNote(Some(_)))));

        // 带 NoteSearchMeta 的多词中文与拼音检索
        let mk_note = |id: uuid::Uuid, title: &str, tags: &[&str]| crate::state::NoteVm {
            id,
            title: title.into(),
            visibility: "org".into(),
            body: "不应命中未加载或已加载正文".into(),
            body_loaded: true,
            project_id: None,
            project_name: None,
            task_id: None,
            parent_note_id: None,
            format: kejian_core::NoteFormat::Markdown,
            is_folder: false,
            pinned: false,
            archived: false,
            auto_extract_tasks: false,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            updated_label: String::new(),
            outline: vec![],
            backlinks: vec![],
            revisions: std::sync::Arc::new(vec![]),
        };
        let snap_notes = vec![
            mk_note(id1, "读书笔记", &["效率"]),
            mk_note(id2, "草履虫分流配置", &["网络"]),
        ];
        let meta: Vec<crate::state::NoteSearchMeta> = snap_notes
            .iter()
            .map(crate::state::NoteSearchMeta::from_note)
            .collect();
        let snap_tasks = crate::state::WorkspaceSnapshot::demo().tasks;

        let py_note = super::build_palette_entries_with_meta("biji", &snap_notes, &snap_tasks, Some(&meta));
        assert!(py_note.iter().any(|e| e.action == PaletteAction::OpenNote(id1)));
        let clc_note = super::build_palette_entries_with_meta("clc 分流", &snap_notes, &snap_tasks, Some(&meta));
        assert!(clc_note.iter().any(|e| e.action == PaletteAction::OpenNote(id2)));
        let py_cmd = super::build_palette_entries_with_meta("riji", &snap_notes, &snap_tasks, Some(&meta));
        assert!(py_cmd.iter().any(|e| e.action == PaletteAction::OpenDailyNote));
        // 命令面板确定性：不因 body_loaded=true 而匹配正文
        let body_only = super::build_palette_entries_with_meta("不应命中", &snap_notes, &snap_tasks, Some(&meta));
        assert!(!body_only.iter().any(|e| e.action == PaletteAction::OpenNote(id1)));
    }

    #[test]
    fn resolve_auto_timer_toggle_preserves_past_date_and_earlier_today() {
        use crate::state::TimeRecordMode;
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let yesterday = "2026-12-25";
        let today_s = "2026-12-26";
        let tomorrow = "2026-12-27";
        let now_m = 14 * 60; // 14:00

        // 历史日期勾选自动开始计时 → 必须保留为 StartedEarlier，不丢昨日 start_hhmm
        assert_eq!(
            super::resolve_auto_timer_toggle_mode(true, yesterday, "09:00", today, now_m),
            TimeRecordMode::StartedEarlier
        );
        // 今日早于 5 分钟以上 → StartedEarlier
        assert_eq!(
            super::resolve_auto_timer_toggle_mode(true, today_s, "13:30", today, now_m),
            TimeRecordMode::StartedEarlier
        );
        // 今日临近时刻（5 分钟内）→ StartNow
        assert_eq!(
            super::resolve_auto_timer_toggle_mode(true, today_s, "13:58", today, now_m),
            TimeRecordMode::StartNow
        );
        // 未来日期或空/非法输入 → StartNow
        assert_eq!(
            super::resolve_auto_timer_toggle_mode(true, tomorrow, "09:00", today, now_m),
            TimeRecordMode::StartNow
        );
        assert_eq!(
            super::resolve_auto_timer_toggle_mode(true, "bad-date", "09:00", today, now_m),
            TimeRecordMode::StartNow
        );
        // 取消勾选 → AlreadyDone
        assert_eq!(
            super::resolve_auto_timer_toggle_mode(false, yesterday, "09:00", today, now_m),
            TimeRecordMode::AlreadyDone
        );
    }
}
