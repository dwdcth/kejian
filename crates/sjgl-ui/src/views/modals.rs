//! 全局模态弹窗收口：冲突裁决弹窗、AI 变更批量确认弹窗、Quick Syntax 速查弹窗。
//!
//! 遵循 CPUI 0.4.3 规范：
//! - 一次性 bool 触发器（`show_*_modal`）消费一次后调用 `ui.open_dialog(...)`；
//! - `App::ui` 在调用本函数前记录 `modal_was_open`，阻止 `Esc` 误隐藏主窗。

use cpui::{Color, IconName, Style, Tone, Ui};
use sjgl_core::{Id, Resolution};

use crate::app::SjglApp;
use crate::theme::{divider_h, inner_card_style, risk_tone};

pub const DLG_CONFLICT: &str = "sjgl-conflict-modal";
pub const DLG_AI_CONFIRM: &str = "sjgl-ai-confirm-modal";
pub const DLG_HELP: &str = "sjgl-help-modal";

pub fn any_open(ui: &Ui<'_>) -> bool {
    ui.is_dialog_open(DLG_CONFLICT)
        || ui.is_dialog_open(DLG_AI_CONFIRM)
        || ui.is_dialog_open(DLG_HELP)
}

pub fn render_all(app: &mut SjglApp, ui: &mut Ui<'_>) {
    render_conflict_modal(app, ui);
    render_ai_confirm_modal(app, ui);
    render_help_modal(app, ui);
}

fn render_conflict_modal(app: &mut SjglApp, ui: &mut Ui<'_>) {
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

    ui.dialog(DLG_CONFLICT)
        .title(format!("同步冲突可视化裁决 · {title}"))
        .children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.text("对比 Base / Local / Remote 三方快照：未勾选项保留本机值，勾选项采纳远端值；笔记冲突可直接手工合并正文。")
                    .text_sm()
                    .muted();
                divider_h(ui, border);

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

fn render_ai_confirm_modal(app: &mut SjglApp, ui: &mut Ui<'_>) {
    if app.show_ai_confirm_modal {
        app.show_ai_confirm_modal = false;
        ui.open_dialog(DLG_AI_CONFIRM);
    }

    let t = ui.theme();
    let border = t.border;
    let mut confirm_now = false;
    let mut reject_now = false;
    let mut close_now = false;

    ui.dialog(DLG_AI_CONFIRM)
        .title("确认 AI 写操作变更预览")
        .children(|ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.text("请仔细核对即将执行的写操作。勾选的项目将落库并记录审计日志；取消勾选的项目会被跳过并标记为 rejected。")
                    .text_sm()
                    .muted();
                divider_h(ui, border);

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

fn render_help_modal(app: &mut SjglApp, ui: &mut Ui<'_>) {
    if app.show_help_modal {
        app.show_help_modal = false;
        ui.open_dialog(DLG_HELP);
    }

    let t = ui.theme();
    let mut close_now = false;
    ui.dialog(DLG_HELP)
        .title("Short Syntax 快速录入与快捷键速查")
        .children(|ui| {
            ui.column().w_fill().gap(8).children(|ui| {
                help_row(ui, "+项目 / ＋项目", "归属到指定项目（省略则进收件箱）");
                help_row(ui, "#标签 / ＃标签", "添加标签；笔记内 #nolink 跳过 D13 提取");
                help_row(ui, "30m / 1h30m / 1:30", "设置估时");
                help_row(ui, "@今天 / @明天 / @周三", "设定日期");
                help_row(ui, "!2026-12-31 / !周五", "设定硬截止日期");
                help_row(ui, "@time 09:00-10:30", "直接记录工时区间（笔记与顶栏通用）");
                help_row(ui, "Esc", "优先关闭当前弹窗；无弹窗时关闭主窗至托盘");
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
