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
pub const DLG_AI_CONFIRM: &str = "kejian-ai-confirm-modal";
pub const DLG_HELP: &str = "kejian-help-modal";
pub const DLG_COMMAND_PALETTE: &str = "kejian-command-palette";
pub const DLG_TIME_RECORD_EDIT: &str = "kejian-time-record-edit";
pub const DLG_TIMELINE_COLORS: &str = "kejian-timeline-colors-modal";

pub fn any_open(ui: &Ui<'_>) -> bool {
    ui.is_dialog_open(DLG_CONFLICT)
        || ui.is_dialog_open(DLG_AI_CONFIRM)
        || ui.is_dialog_open(DLG_HELP)
        || ui.is_dialog_open(DLG_COMMAND_PALETTE)
        || ui.is_dialog_open(DLG_TIME_RECORD_EDIT)
        || ui.is_dialog_open(DLG_TIMELINE_COLORS)
}

pub fn render_all(app: &mut KejianApp, ui: &mut Ui<'_>) {
    render_conflict_modal(app, ui);
    render_ai_confirm_modal(app, ui);
    render_help_modal(app, ui);
    render_command_palette(app, ui);
    render_time_record_modal(app, ui);
    render_timeline_colors_modal(app, ui);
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

/// 纯函数：按查询词过滤命令面板条目（快速命令 + 笔记 + 任务 + 8 大页面 + 新建兜底）。
pub fn build_palette_entries(
    query: &str,
    notes: &[(Id, String, Vec<String>)],
    tasks: &[(Id, String, String, bool)],
) -> Vec<PaletteEntry> {
    let q_trim = query.trim();
    let q_lower = q_trim.to_lowercase();
    let matches = |text: &str| q_lower.is_empty() || text.to_lowercase().contains(&q_lower);

    let mut out = Vec::new();
    let core_commands: [(&str, &str, PaletteAction); 9] = [
        ("新建笔记", "⌘N", PaletteAction::CreateNote(None)),
        ("打开今日日记", "Daily", PaletteAction::OpenDailyNote),
        ("聚焦快速录入", "⌘L", PaletteAction::FocusQuickCapture),
        ("预览自动排班", "CPM", PaletteAction::PreviewSchedule),
        ("开始 / 停止计时器", "Timer", PaletteAction::ToggleTimer),
        ("切换专注写作模式", "⌘.", PaletteAction::ToggleFocus),
        ("切换明暗主题", "Theme", PaletteAction::ToggleDark),
        ("立即双向同步", "Sync", PaletteAction::SyncNow),
        ("快捷键与语法速查", "⌘/", PaletteAction::ShowHelp),
    ];
    for (label, hint, action) in core_commands {
        if matches(label) || matches(hint) {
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
        let tags_joined = tags.join(" ");
        if matches(title) || (!q_lower.is_empty() && matches(&tags_joined)) {
            if note_count < 6 || !q_lower.is_empty() {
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
        if q_lower.is_empty() && *done {
            continue;
        }
        if matches(title) || (!q_lower.is_empty() && matches(proj_name)) {
            if task_count < 6 || !q_lower.is_empty() {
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
        ("前往：时间轴", "Alt+1", PaletteAction::SwitchTab(Tab::Timeline)),
        ("前往：任务与收件箱", "Alt+2", PaletteAction::SwitchTab(Tab::Tasks)),
        ("前往：项目排班", "Alt+3", PaletteAction::SwitchTab(Tab::Schedule)),
        ("前往：笔记", "Alt+4", PaletteAction::SwitchTab(Tab::Notes)),
        ("前往：报表", "Alt+5", PaletteAction::SwitchTab(Tab::Reports)),
        ("前往：AI 助手", "Alt+6", PaletteAction::SwitchTab(Tab::Ai)),
        ("前往：同步与冲突", "Alt+7", PaletteAction::SwitchTab(Tab::SyncConflicts)),
        ("前往：团队与设置", "Alt+8", PaletteAction::SwitchTab(Tab::Settings)),
    ];
    for (label, hint, action) in tab_commands {
        if matches(label) || matches(hint) {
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

fn render_conflict_modal(app: &mut KejianApp, ui: &mut Ui<'_>) {
    if app.show_conflict_modal {
        app.show_conflict_modal = false;
        ui.open_dialog(DLG_CONFLICT);
    }

    let sel_id = app
        .selected_conflict_id
        .or_else(|| app.snap.conflicts.first().map(|c| c.id));
    let Some(idx) = sel_id.and_then(|id| app.snap.conflicts.iter().position(|c| c.id == id)) else {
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

    ui.dialog(DLG_CONFLICT)
        .title(format!("同步冲突可视化裁决 · {title}"))
        .children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.text("对比 Base / Local / Remote 三方快照：未勾选项保留本机值，勾选项采纳远端值；笔记冲突可直接手工合并正文。")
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
                                        mini_col(ui, "BASE", &field.base, t.surface, border);
                                        mini_col(ui, "LOCAL", &field.local, accent.alpha(0.09), accent.alpha(0.4));
                                        mini_col(ui, "REMOTE", &field.remote, Color::hex(0xD97706).alpha(0.09), Color::hex(0xD97706).alpha(0.4));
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
        ui.close_dialog(DLG_CONFLICT);
        app.resolve_conflict(id, res);
    } else if close_now {
        ui.close_dialog(DLG_CONFLICT);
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

    ui.dialog(DLG_AI_CONFIRM)
        .title("确认 AI 写操作变更预览")
        .children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.text("请仔细核对即将执行的写操作。勾选的项目将落库并记录审计日志；取消勾选的项目会被跳过并标记为 rejected。")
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
                                            ui.checkbox(&mut act.checked, &act.tool_name);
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
    ui.dialog(DLG_HELP)
        .title("Short Syntax 快速录入与快捷键速查")
        .children(|ui| {
            ui.column().w_fill().gap(8).children(|ui| {
                ui.scroll().w_fill().h(help_body_h).children(|ui| {
                    ui.column().w_fill().gap(8).children(|ui| {
                        help_row(ui, "+项目 / ＋项目", "归属到指定项目（省略则进收件箱）");
                        help_row(ui, "#标签 / ＃标签", "添加标签；笔记内 #nolink 跳过 D13 提取");
                        help_row(ui, "30m / 1h30m / 1:30", "设置估时");
                        help_row(ui, "@今天 / @明天 / @周三", "设定日期");
                        help_row(ui, "!2026-12-31 / !周五", "设定硬截止日期");
                        help_row(ui, "@time 09:00-10:30", "直接记录工时区间（笔记与顶栏通用）");
                        divider_h(ui, t.border);
                        help_row(ui, "⌘/Ctrl+K / ⌘/Ctrl+P", "打开全局命令与笔记快速切换面板");
                        help_row(ui, "⌘/Ctrl+L", "聚焦顶栏快速录入框（支持实时语法预览）");
                        help_row(ui, "Alt+1 .. Alt+8", "直达时间轴/任务/排班/笔记/报表/AI/冲突/设置");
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
                        help_row(ui, "时间轴 · Delete / Enter / #标签", "删/编选中块；点击标签 pill 筛选高亮，右键直接开表");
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

    let notes_summary: Vec<(Id, String, Vec<String>)> = app
        .snap
        .notes
        .iter()
        .filter(|n| !n.is_folder)
        .map(|n| (n.id, n.title.clone(), n.tags.clone()))
        .collect();
    let tasks_summary: Vec<(Id, String, String, bool)> = app
        .snap
        .tasks
        .iter()
        .map(|tk| {
            (
                tk.id,
                tk.title.clone(),
                tk.project_name.clone(),
                tk.status == kejian_core::TaskStatus::Done,
            )
        })
        .collect();
    let entries = build_palette_entries(&app.palette_query, &notes_summary, &tasks_summary);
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
    let mut close_now = false;

    ui.dialog(DLG_COMMAND_PALETTE)
        .title("命令面板与笔记快速跳转 (⌘K)")
        .children(|ui| {
            ui.column().w_fill().gap(8).children(|ui| {
                let inp_resp = ui
                    .text_input(&mut app.palette_query)
                    .placeholder("输入命令、页面名称或笔记标题/标签…")
                    .icon(IconName::Search)
                    .w_fill()
                    .response();
                ui.focus_on_open(&inp_resp);
                if inp_resp.submitted()
                    && let Some(entry) = entries.get(app.palette_selected_idx)
                {
                    execute_action = Some(entry.action.clone());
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

    if let Some(action) = execute_action {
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
                app.quick_capture_focus_req = true;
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

    let mut save_now = false;
    let mut cancel_now = false;
    let mut delete_now = false;
    let mut split_now = false;
    let mut resume_now = false;
    let mut snap_prev_now = false;
    let mut snap_next_now = false;
    let mut sync_duration_from_bounds = false;
    let mut apply_duration_to_end = false;

    let tr_body_h = (ui.window_size().1 - 230.0).clamp(240.0, 480.0);
    ui.dialog(DLG_TIME_RECORD_EDIT)
        .title(dlg_title)
        .children(|ui| {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.scroll().w_fill().h(tr_body_h).children(|ui| {
                    ui.column().w_fill().gap(12).children(|ui| {
                // ── 1. 描述（对齐 TimeTagger：图标标题 + 自动聚焦输入框 + 最近/标签/预设快捷条 + 实时标签回显）──
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Edit).size(14).text_color(accent);
                        ui.text("描述").text_sm().font_semibold();
                    });
                    let desc_resp = ui
                        .text_input(&mut app.time_record_modal.description)
                        .placeholder("输入工作内容，支持 #标签 与 +项目名…")
                        .w_fill()
                        .response();
                    if app.time_record_modal.focus_desc_req {
                        ui.focus(&desc_resp);
                        app.time_record_modal.focus_desc_req = false;
                    }
                    if desc_resp.submitted() {
                        save_now = true;
                    }

                    // 描述栏下方：左 = 实时标签回显，右 = 最近/标签/预设 快捷开关
                    let parsed_tags = extract_inline_tags(&app.time_record_modal.description);
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.flow()
                                .w(Sizing::FILL)
                                .gap(4)
                                .items_center()
                                .children(|ui| {
                                    ui.text("标签：").text_sm().muted();
                                    if parsed_tags.is_empty() {
                                        ui.badge("#未分类").tone(Tone::Neutral);
                                    } else {
                                        for tg in &parsed_tags {
                                            ui.badge(format!("#{tg}")).tone(Tone::Warning);
                                        }
                                    }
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
                                                    } else {
                                                        ui.button(format!("#{tg}"))
                                                            .outline()
                                                            .small()
                                                    };
                                                    if btn.clicked() && !exists {
                                                        let d =
                                                            &mut app.time_record_modal.description;
                                                        if !d.is_empty() && !d.ends_with(' ') {
                                                            d.push(' ');
                                                        }
                                                        d.push('#');
                                                        d.push_str(tg);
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

                // ── 2. 时间（对齐 TimeTagger 三态模式 + 行级 +/- 步进 + 时长反算结束时间）──
                ui.column().w_fill().gap(8).children(|ui| {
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
                                .tooltip("增加 5 分钟（Shift +15m）")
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
                                .tooltip("减少 5 分钟（Shift -15m）")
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
                                    .tooltip("增加 5 分钟（Shift +15m）")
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
                                    .tooltip("减少 5 分钟（Shift -15m）")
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
                            if ui
                                .button(if is_edit { "保存" } else { "创建" })
                                .primary()
                                .small()
                                .icon(if is_edit {
                                    IconName::Save
                                } else {
                                    IconName::Plus
                                })
                                .clicked()
                            {
                                save_now = true;
                            }
                        });
                    });
            });
        });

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

    if save_now {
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

    ui.dialog(DLG_TIMELINE_COLORS)
        .title("时间块配色方案")
        .children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                // 优先级切换
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.text("配色优先级").text_sm().font_semibold();
                        ui.segmented(&mut priority_val).small().children(|g| {
                            g.item(TimelineColorPriority::TagFirst, "标签优先 (#tag > 项目)");
                            g.item(TimelineColorPriority::ProjectFirst, "项目优先 (项目 > #tag)");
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
                                        "当前可见记录中有 {override_count} 条设置了独立颜色覆盖（存于 time_entries.color）"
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
    if close_now {
        app.timeline_color_modal.focused_tag = None;
        app.timeline_color_modal.focused_project_id = None;
        app.timeline_color_modal.tag_hex_draft.clear();
        app.timeline_color_modal.project_hex_draft.clear();
        ui.close_dialog(DLG_TIMELINE_COLORS);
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
    }
}
