//! 视图 6：AI 助手（左区 = 对话流 + 长文自动整理快捷按钮 + 输入框；
//! 右栏 = 可勾选 `PendingAction` 变更预览确认卡片 + 弹出确认对话框按钮）。

use cpui::{IconName, Style, Tone, Ui};

use crate::app::SjglApp;
use crate::theme::{card_style, divider_h, empty_state, inner_card_style, risk_tone};

pub fn render_main(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let mut send_now = false;
    let mut organize_preset = false;

    let provider_name = app
        .snap
        .providers
        .iter()
        .find(|p| p.enabled)
        .map(|p| format!("{} · {}", p.name, p.model))
        .unwrap_or_else(|| "未启用提供商（可在设置中配置）".into());

    ui.column().w_fill().gap(12).children(|ui| {
        // 顶条：模型状态 + 长文整理快捷入口
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Sparkle).size(18).text_color(accent);
                        ui.text("AI 助手 & MCP").text_size(18).font_bold();
                        ui.badge(&provider_name).primary();
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        if ui
                            .button("长文拆解任务")
                            .outline()
                            .small()
                            .icon(IconName::Checklist)
                            .clicked()
                        {
                            organize_preset = true;
                        }
                        if !app.snap.ai_pending.is_empty()
                            && ui
                                .button(format!("打开确认弹窗 ({})", app.snap.ai_pending.len()))
                                .primary()
                                .small()
                                .clicked()
                        {
                            app.show_ai_confirm_modal = true;
                        }
                    });
                });
        });

        // 对话消息流
        ui.container(card_style(&t).p(14).gap(10)).children(|ui| {
            if app.snap.ai_messages.is_empty() {
                empty_state(
                    ui,
                    IconName::Sparkle,
                    "开始与 sjgl AI 协作",
                    "可自然语言查询日程/统计、将会议纪要拆解为任务与估时，或发起排班调整（写操作默认弹出确认卡片）",
                );
            } else {
                ui.scroll().w_fill().h(380).children(|ui| {
                    ui.column().w_fill().gap(10).children(|ui| {
                        for msg in &app.snap.ai_messages {
                            let is_user = msg.role == "user";
                            let is_tool = msg.role == "tool";
                            ui.key(msg.id, |ui| {
                                if is_tool {
                                    ui.container(
                                        Style::row()
                                            .w_fill()
                                            .px(10)
                                            .py(6)
                                            .gap(6)
                                            .items_center()
                                            .bg(t.muted)
                                            .rounded(t.radius_sm),
                                    )
                                    .children(|ui| {
                                        ui.icon(IconName::Zap).size(13).text_color(accent);
                                        ui.text(&msg.content).text_sm().muted().mono().truncate();
                                    });
                                } else {
                                    ui.container(
                                        Style::column()
                                            .w_fill()
                                            .p(12)
                                            .gap(4)
                                            .bg(if is_user {
                                                accent.alpha(0.10)
                                            } else {
                                                t.muted
                                            })
                                            .border(1, if is_user { accent.alpha(0.35) } else { border })
                                            .rounded(t.radius),
                                    )
                                    .children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .items_center()
                                            .justify_between()
                                            .children(|ui| {
                                                ui.badge(if is_user { "你" } else { "AI 助手" })
                                                    .tone(if is_user {
                                                        Tone::Accent
                                                    } else {
                                                        Tone::Success
                                                    });
                                                ui.text(&msg.timestamp).text_sm().muted().mono();
                                            });
                                        ui.text(&msg.content).text_sm();
                                    });
                                }
                            });
                        }
                    });
                });
            }

            divider_h(ui, border);

            // 输入框
            ui.row().w_fill().gap(8).items_end().children(|ui| {
                let resp = ui
                    .textarea(&mut app.ai_input_draft)
                    .multiline(2)
                    .placeholder("输入问题或粘贴会议纪要…（读直通 · 写操作先预览确认）");
                if resp.submitted() {
                    send_now = true;
                }
                if ui.button("发送").primary().icon(IconName::Send).clicked() {
                    send_now = true;
                }
            });
        });
    });

    if organize_preset {
        app.ai_input_draft =
            "请整理这段会议纪要，提取关键结论到笔记，并拆解带估时的任务卡片：".into();
    }
    if send_now {
        let prompt = std::mem::take(&mut app.ai_input_draft);
        if !prompt.trim().is_empty() {
            app.send_ai_prompt(prompt.trim());
        }
    }
}

/// 右栏：可勾选 `PendingAction` 变更预览确认卡片。
pub fn render_right(app: &mut SjglApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let mut confirm_checked = false;
    let mut reject_all = false;
    let pending_len = app.snap.ai_pending.len();

    ui.column().w_fill().gap(10).children(|ui| {
        ui.row().w_fill().items_center().justify_between().children(|ui| {
            ui.text(format!("待确认写操作 ({pending_len})"))
                .text_sm()
                .font_semibold();
            if pending_len > 0 {
                ui.badge("分层确认").warning();
            }
        });
        ui.text("低风险写入可按白名单免确认放行；高风险写入恒需人工勾选确认。")
            .text_sm()
            .muted();
        divider_h(ui, border);

        if app.snap.ai_pending.is_empty() {
            empty_state(ui, IconName::ShieldCheck, "无待确认变更", "AI 发起的写入预览卡片将在此出现");
        } else {
            for act in &mut app.snap.ai_pending {
                let (tone, risk_label) = risk_tone(act.risk);
                ui.key(act.id, |ui| {
                    ui.container(inner_card_style(&t).p(10).gap(6)).children(|ui| {
                        ui.row().w_fill().items_center().justify_between().children(|ui| {
                            ui.checkbox(&mut act.checked, &act.tool_name);
                            ui.badge(risk_label).tone(tone);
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
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui.button("确认执行已选").primary().small().w_fill().clicked() {
                    confirm_checked = true;
                }
                if ui.button("全部拒绝").outline().small().clicked() {
                    reject_all = true;
                }
            });
        }
    });

    if confirm_checked {
        app.confirm_selected_ai_actions();
    } else if reject_all {
        app.reject_all_ai_actions();
    }
}
