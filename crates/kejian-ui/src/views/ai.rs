//! 视图 6：AI 助手（左区 = 对话流 + 快捷指令胶囊 + 输入框；
//! 右栏 = 可勾选 `PendingAction` 变更预览确认卡片 + 弹出确认对话框按钮）。

use cpui::{IconName, Style, Tone, Ui};

use crate::app::KejianApp;
use crate::theme::{card_style, divider_h, empty_state, inner_card_style, risk_tone};

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let mut send_now = false;
    let mut set_preset: Option<String> = None;
    let mut clear_chat = false;
    let mut copy_msg: Option<String> = None;
    let mut save_msg_note: Option<String> = None;
    let mut quote_msg: Option<String> = None;
    let mut ctx_menu_active = false;

    let provider_name = app
        .snap
        .providers
        .iter()
        .find(|p| p.enabled)
        .map(|p| format!("{} · {}", p.name, p.model))
        .unwrap_or_else(|| "未启用提供商（可在设置中配置）".into());
    let mut cancel_wait = false;
    app.ensure_note_index();
    let active_note_title = app
        .selected_note_id
        .and_then(|nid| {
            app.note_ui_cache
                .note_by_id
                .get(&nid)
                .and_then(|&idx| app.snap.notes.get(idx))
                .filter(|n| !n.is_folder)
        })
        .map(|n| n.title.clone());

    ui.column().fill().gap(12).children(|ui| {
        // 顶条：模型状态 + 清空对话 + 确认弹窗入口（窄屏自动换行）
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.flow()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Sparkle).size(18).text_color(accent);
                        ui.text("AI 助手").text_size(18).font_bold();
                        ui.badge(&provider_name).primary();
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        if !app.snap.ai_messages.is_empty()
                            && ui
                                .button("清空对话")
                                .ghost()
                                .small()
                                .icon(IconName::Trash)
                                .clicked()
                        {
                            clear_chat = true;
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

        // 对话消息流（独立占满剩余高度，不嵌套外层 scroll）
        ui.container(card_style(&t).p(14).gap(10).h_fill()).children(|ui| {
            if app.snap.ai_messages.is_empty() {
                ui.column().w_fill().h_fill().justify_center().children(|ui| {
                    empty_state(
                        ui,
                        IconName::Sparkle,
                        &format!("开始与{} AI 协作", crate::platform::app_display_name()),
                        "可自然语言查询日程/统计、将会议纪要拆解为任务与估时，或发起排班调整（写操作默认弹出确认卡片）",
                    );
                });
            } else {
                ui.key("ai-chat-scroll", |ui| {
                    let ((), chat_resp) = ui.scroll().w_fill().h_fill().children_with_response(|ui| {
                        ui.column().w_fill().gap(10).children(|ui| {
                            for msg in &app.snap.ai_messages {
                                let is_user = msg.role == "user";
                                let is_tool = msg.role == "tool";
                                let content = msg.content.clone();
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
                                        let ((), resp) = ui
                                            .container(
                                                Style::column()
                                                    .w_fill()
                                                    .p(12)
                                                    .gap(4)
                                                    .bg(if is_user {
                                                        accent.alpha(0.10)
                                                    } else {
                                                        t.muted
                                                    })
                                                    .border(
                                                        1,
                                                        if is_user {
                                                            accent.alpha(0.35)
                                                        } else {
                                                            border
                                                        },
                                                    )
                                                    .rounded(t.radius),
                                            )
                                            .children_with_response(|ui| {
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
                                                        ui.row().gap(4).items_center().children(|ui| {
                                                            if !is_user {
                                                                if ui
                                                                    .button("复制")
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(IconName::Copy)
                                                                    .clicked()
                                                                {
                                                                    copy_msg = Some(content.clone());
                                                                }
                                                                if ui
                                                                    .button("存为笔记")
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(IconName::FilePlus)
                                                                    .clicked()
                                                                {
                                                                    save_msg_note =
                                                                        Some(content.clone());
                                                                }
                                                            }
                                                            ui.text(&msg.timestamp)
                                                                .text_sm()
                                                                .muted()
                                                                .mono();
                                                        });
                                                    });
                                                ui.text(&msg.content).text_sm();
                                            });
                                        ui.context_menu(&resp).children(|ui| {
                                            ctx_menu_active = true;
                                            if ui.menu_item("复制全文").clicked() {
                                                copy_msg = Some(content.clone());
                                            }
                                            if ui.menu_item("存为新笔记").clicked() {
                                                save_msg_note = Some(content.clone());
                                            }
                                            if ui.menu_item("引用到输入框").clicked() {
                                                quote_msg = Some(content.clone());
                                            }
                                        });
                                    }
                                });
                            }
                        });
                    });
                    if std::mem::take(&mut app.pending_ai_chat_scroll_bottom) {
                        ui.set_scroll_offset(&chat_resp, 1_000_000.0);
                        ui.request_repaint();
                    } else {
                        let y = ui.scroll_offset(&chat_resp);
                        app.ai_chat_scroll_y = y;
                        app.ai_chat_max_scroll_y = app.ai_chat_max_scroll_y.max(y);
                    }
                });
            }

            if app.ai_busy {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.spinner().size(14);
                            ui.text("AI 正在思考并检索工作区…").text_sm().muted();
                        });
                        if ui.button("取消等待").ghost().small().clicked() {
                            cancel_wait = true;
                        }
                    });
            }

            divider_h(ui, border);

            // 快捷提示词胶囊条
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                if ui
                    .button("长文拆解任务")
                    .outline()
                    .small()
                    .icon(IconName::Checklist)
                    .clicked()
                {
                    set_preset = Some(
                        "请整理这段会议纪要，提取关键结论到笔记，并拆解带估时的任务卡片：".into(),
                    );
                }
                if ui.button("总结今日工时").outline().small().clicked() {
                    set_preset = Some(
                        "请汇总我今天的实际工时（任务累计与去重墙钟），列出主要投入项目和待跟进事项。"
                            .into(),
                    );
                }
                if ui.button("整理当前笔记").outline().small().clicked() {
                    let note_ref = active_note_title
                        .as_deref()
                        .map(|t| format!("《{t}》"))
                        .unwrap_or_else(|| "当前打开的笔记".into());
                    set_preset = Some(format!(
                        "请帮我梳理{note_ref}的核心要点，并提取可执行的待办任务与估时建议。"
                    ));
                }
                if ui.button("明日排班建议").outline().small().clicked() {
                    set_preset = Some(
                        "请结合当前逾期任务与明日可用容量，给我一份合理的排班优先级建议。"
                            .into(),
                    );
                }
                if ui
                    .button("规划国风习惯与目标")
                    .outline()
                    .small()
                    .icon(IconName::Sparkle)
                    .clicked()
                {
                    app.show_ai_goal_planner_modal = true;
                }
                if ui.button("复盘连击与心力").outline().small().clicked() {
                    set_preset = Some(
                        "请查看我的当前品阶、心力、青蚨余额和日课功课近况，然后给出本周精进与休沐建议。"
                            .into(),
                    );
                }
            });

            // 输入框（multiline 下 Enter 换行，⌘/Ctrl+Enter 发送）
            ui.row().w_fill().gap(8).items_end().children(|ui| {
                let resp = ui
                    .textarea(&mut app.ai_input_draft)
                    .multiline(2)
                    .placeholder("输入问题或粘贴会议纪要…（Enter 换行 · ⌘/Ctrl+Enter 发送）")
                    .response();
                if !app.ai_busy
                    && resp.focused()
                    && ui.input().command
                    && ui.key_pressed(cpui::Key::Enter)
                {
                    ui.take_key(cpui::Key::Enter);
                    send_now = true;
                }
                let send_btn = ui
                    .button("发送")
                    .primary()
                    .icon(IconName::Send)
                    .disabled(app.ai_busy);
                let send_btn = if app.ai_busy {
                    send_btn.tooltip("AI 正在生成回复，请稍候…")
                } else {
                    send_btn
                };
                if send_btn.clicked() {
                    send_now = true;
                }
            });
        });
    });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if clear_chat {
        app.clear_ai_messages();
    }
    if let Some(txt) = copy_msg {
        app.copy_to_clipboard(&txt, "已复制消息全文");
    }
    if let Some(txt) = save_msg_note {
        let today = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        app.create_note_with_markdown(
            &format!("AI 摘要 {today}"),
            &txt,
            vec!["AI".into()],
        );
    }
    if cancel_wait {
        app.ai_busy = false;
    }
    if let Some(txt) = quote_msg {
        if app.ai_input_draft.trim().is_empty() {
            app.ai_input_draft = format!("> {txt}\n");
        } else {
            app.ai_input_draft.push_str("\n> ");
            app.ai_input_draft.push_str(&txt);
        }
    }
    if let Some(preset) = set_preset {
        if app.ai_input_draft.trim().is_empty() {
            app.ai_input_draft = preset;
        } else {
            app.ai_input_draft.push('\n');
            app.ai_input_draft.push_str(&preset);
        }
    }
    if send_now && !app.ai_busy {
        let prompt = std::mem::take(&mut app.ai_input_draft);
        if !prompt.trim().is_empty() {
            app.send_ai_prompt(prompt.trim());
        }
    }
}

/// 右栏：可勾选 `PendingAction` 变更预览确认卡片。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let mut confirm_checked = false;
    let mut reject_all = false;
    let mut toggle_all = false;
    let pending_len = app.snap.ai_pending.len();
    let all_checked = pending_len > 0 && app.snap.ai_pending.iter().all(|a| a.checked);

    ui.column().w_fill().gap(10).children(|ui| {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.text(format!("待确认写操作 ({pending_len})"))
                    .text_sm()
                    .font_semibold();
                ui.row().gap(4).items_center().children(|ui| {
                    if pending_len >= 2
                        && ui
                            .button(if all_checked { "取消全选" } else { "全选" })
                            .ghost()
                            .small()
                            .clicked()
                    {
                        toggle_all = true;
                    }
                    if pending_len > 0 {
                        ui.badge("分层确认").warning();
                    }
                });
            });
        ui.text("低风险写入可按白名单免确认放行；高风险写入恒需人工勾选确认。")
            .text_sm()
            .muted();
        divider_h(ui, border);

        if app.snap.ai_pending.is_empty() {
            empty_state(
                ui,
                IconName::ShieldCheck,
                "无待确认变更",
                "AI 发起的写入预览卡片将在此出现",
            );
        } else {
            for act in &mut app.snap.ai_pending {
                let (tone, risk_label) = risk_tone(act.risk);
                ui.key(act.id, |ui| {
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

    if toggle_all {
        let next = !all_checked;
        for act in &mut app.snap.ai_pending {
            act.checked = next;
        }
    }
    if confirm_checked {
        app.confirm_selected_ai_actions();
    } else if reject_all {
        app.reject_all_ai_actions();
    }
}
