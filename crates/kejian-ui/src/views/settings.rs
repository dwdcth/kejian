//! 视图 8：团队与设置（子页签：团队与权限 / 导入与导出[全部 13 导入器] / 策略与 AI / 外观与桌面）。
//!
//! 注意：文件对话框结果 `ui.file_dialog_result(...)` 统一在 `app.rs` 顶部每帧无条件轮询！

use cpui::{Color, FileDialog, IconName, Sizing, Tone, Ui};
use kejian_core::RiskLevel;
use kejian_import::ImportKind;

use crate::app::KejianApp;
use crate::bus::ExportKind;
use crate::hotkey::{self, HotkeyTone};
use crate::state::SettingsSubTab;
use crate::theme::{card_style, divider_h, inner_card_style, risk_tone, ACCENT_PRESETS};

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().gap(10).children(|ui| {
                ui.text("团队与设置").text_size(18).font_bold();
                ui.segmented(&mut app.settings_sub_tab)
                    .small()
                    .children(|g| {
                        g.item(SettingsSubTab::Team, "团队与权限");
                        g.item(SettingsSubTab::ImportExport, "导入与导出");
                        g.item(SettingsSubTab::PolicyAi, "策略与 AI");
                        g.item(SettingsSubTab::AppearanceDesktop, "外观与桌面");
                    });
            });
        });

        match app.settings_sub_tab {
            SettingsSubTab::Team => render_team(app, ui),
            SettingsSubTab::ImportExport => render_import_export(app, ui),
            SettingsSubTab::PolicyAi => render_policy_ai(app, ui),
            SettingsSubTab::AppearanceDesktop => render_appearance_desktop(app, ui),
        }
    });
}

fn render_team(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let mut copy_tok: Option<String> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        // 成员列表
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("组织成员与角色").text_size(15).font_semibold();
                ui.badge(format!("{} 位成员", app.snap.members.len())).primary();
            });
            divider_h(ui, border);
            for m in &app.snap.members {
                ui.key(m.id, |ui| {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .items_center()
                        .justify_between()
                        .bg(t.muted)
                        .rounded(t.radius_sm)
                        .children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text(&m.name).text_sm().font_semibold();
                                ui.text(&m.email).text_sm().muted().mono();
                            });
                            ui.row().gap(8).items_center().children(|ui| {
                                if let Some(rate) = m.rate_cents {
                                    ui.text(format!("¥{:.0}/h", rate as f64 / 100.0))
                                        .text_sm()
                                        .muted()
                                        .mono();
                                }
                                ui.badge(&m.role).primary();
                            });
                        });
                });
            }
        });

        // API Token（MCP / 同步 CLI 使用）
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("API 访问令牌 (MCP / Sync)").text_size(15).font_semibold();
                ui.badge("Bearer Token");
            });
            divider_h(ui, border);
            for tok in &app.snap.api_tokens {
                ui.key(tok.id.as_str(), |ui| {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .items_center()
                        .justify_between()
                        .bg(t.muted)
                        .rounded(t.radius_sm)
                        .children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text(&tok.name).text_sm().font_semibold();
                                ui.text(format!("{} · 创建于 {} · 最近使用 {}", tok.id, tok.created_at, tok.last_used))
                                    .text_sm()
                                    .muted()
                                    .mono();
                            });
                            if ui.button("复制").outline().small().icon(IconName::Copy).clicked() {
                                copy_tok = Some(tok.id.clone());
                            }
                        });
                });
            }
        });
    });

    if let Some(tok) = copy_tok {
        app.copy_to_clipboard(&tok, "令牌标识已复制到剪贴板");
    }
}

fn render_import_export(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let descs = ImportKind::all();
    let options: Vec<(String, String)> = descs
        .iter()
        .map(|d| (d.key.to_string(), d.name.to_string()))
        .collect();
    let active_desc = descs
        .iter()
        .find(|d| d.key == app.import_kind_key)
        .unwrap_or(&descs[0]);

    let mut run_import = false;
    let mut export_kind: Option<ExportKind> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("数据导入器（全部 13 种格式）").text_size(15).font_semibold();
                ui.badge("幂等去重 + Dry-Run").success();
            });
            divider_h(ui, border);

            // 导入格式下拉选择行（与下方来源路径对齐）
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.row().w(Sizing::Fixed(164.0)).gap(6).items_center().children(|ui| {
                    ui.text("导入格式").text_sm();
                    ui.badge(active_desc.input_mode).tone(Tone::Accent);
                });
                ui.select(&mut app.import_kind_key, &options).small().w(260);
                ui.text(active_desc.description).text_sm().muted();
            });

            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.row().w(Sizing::Fixed(164.0)).gap(6).items_center().children(|ui| {
                    ui.text("来源路径").text_sm();
                    ui.badge(if app.settings.import_source_path.is_empty() {
                        "未选"
                    } else {
                        "就绪"
                    })
                    .tone(if app.settings.import_source_path.is_empty() {
                        Tone::Warning
                    } else {
                        Tone::Success
                    });
                });
                if ui
                    .text_input(&mut app.settings.import_source_path)
                    .placeholder(format!("{}（输入模式：{}）", active_desc.description, active_desc.input_mode))
                    .w_fill()
                    .submitted()
                {
                    run_import = true;
                }
                if ui.button("选文件").outline().small().clicked() {
                    ui.show_file_dialog("pick_import_file", FileDialog::open_file().title("选择导入文件"));
                }
                if ui.button("选目录").outline().small().clicked() {
                    ui.show_file_dialog("pick_import_dir", FileDialog::open_folder().title("选择导入目录"));
                }
            });

            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.switch(&mut app.import_dry_run, "Dry-Run 预览（不写库）");
                if ui.button("执行导入").primary().icon(IconName::Upload).clicked() {
                    run_import = true;
                }
            });

            if let Some(ref summary) = app.last_import_summary {
                ui.container(inner_card_style(&t)).children(|ui| {
                    ui.text(format!(
                        "最近导入 [{}] ({})",
                        summary.kind,
                        if summary.dry_run { "预览" } else { "已落库" }
                    ))
                    .text_sm()
                    .font_semibold();
                    ui.text(format!(
                        "客户 +{} · 项目 +{} · 任务 +{} · 工时 +{} · 笔记 +{} · 依赖 +{} · 跳过 {}",
                        summary.clients_created,
                        summary.projects_created,
                        summary.tasks_created,
                        summary.time_entries_created,
                        summary.notes_created,
                        summary.dependencies_created,
                        summary.skipped_existing
                    ))
                    .text_sm()
                    .mono();
                });
            }
        });

        ui.container(card_style(&t)).children(|ui| {
            ui.text("数据导出").text_size(15).font_semibold();
            divider_h(ui, border);
            ui.flow().w_fill().gap(8).children(|ui| {
                if ui.button("导出 Solidtime ZIP").outline().icon(IconName::Archive).clicked() {
                    export_kind = Some(ExportKind::SolidtimeZip);
                }
                if ui.button("导出明细 CSV").outline().icon(IconName::Table).clicked() {
                    export_kind = Some(ExportKind::Csv);
                }
                if ui.button("导出 Markdown 目录").outline().icon(IconName::FolderOpen).clicked() {
                    export_kind = Some(ExportKind::MdDir);
                }
                if ui.button("导出排班 .proj").outline().icon(IconName::GitBranch).clicked() {
                    export_kind = Some(ExportKind::Proj);
                }
            });
        });
    });

    if run_import {
        app.start_import();
    }
    if let Some(k) = export_kind {
        app.request_export_dialog(k);
    }
}

fn render_policy_ai(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let mut save_policy = false;
    let mut save_provider = false;
    let mut save_allowlist = false;

    let (mut allow_multi, mut allow_overlap) = app
        .active_org()
        .map(|o| (o.allow_multiple_running_timers, o.allow_overlapping_entries))
        .unwrap_or((true, true));

    ui.column().w_fill().gap(12).children(|ui| {
        // 组织计时策略（D9）
        ui.container(card_style(&t)).children(|ui| {
            ui.text("组织级计时策略 (D9)").text_size(15).font_semibold();
            divider_h(ui, border);
            if ui
                .switch(&mut allow_multi, "允许多并行计时器（关闭则启用 solidtime 严格互斥）")
                .changed()
            {
                save_policy = true;
            }
            if ui
                .switch(&mut allow_overlap, "允许时间块重叠（时间轴自动分 lane 展示）")
                .changed()
            {
                save_policy = true;
            }
        });

        // AI 提供商（脱敏回显，严禁明文）
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("AI 提供商 (OpenAI 兼容)").text_size(15).font_semibold();
                ui.badge("API Key 仅脱敏回显").success();
            });
            divider_h(ui, border);
            for p in &app.snap.providers {
                ui.key(p.id, |ui| {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .items_center()
                        .justify_between()
                        .bg(t.muted)
                        .rounded(t.radius_sm)
                        .children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text(&p.name).text_sm().font_semibold();
                                ui.text(format!("{} · {}", p.base_url, p.model))
                                    .text_sm()
                                    .muted()
                                    .mono();
                            });
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.badge(
                                    p.api_key_hint
                                        .as_deref()
                                        .unwrap_or("无密钥"),
                                );
                                ui.badge(if p.enabled { "已启用" } else { "停用" }).tone(
                                    if p.enabled { Tone::Success } else { Tone::Neutral },
                                );
                            });
                        });
                });
            }

            divider_h(ui, border);
            ui.text("新增提供商").text_sm().font_semibold();
            ui.row().w_fill().gap(8).children(|ui| {
                if ui
                    .text_input(&mut app.provider_name_draft)
                    .placeholder("名称（如 本地 Ollama）")
                    .w(160)
                    .submitted()
                {
                    save_provider = true;
                }
                if ui
                    .text_input(&mut app.provider_url_draft)
                    .placeholder("Base URL (http://.../v1)")
                    .w_fill()
                    .submitted()
                {
                    save_provider = true;
                }
                if ui
                    .text_input(&mut app.provider_model_draft)
                    .placeholder("模型名")
                    .w(150)
                    .submitted()
                {
                    save_provider = true;
                }
            });
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .text_input(&mut app.provider_key_draft)
                    .placeholder("API Key（本地模型可留空，保存后脱敏）")
                    .password()
                    .revealable()
                    .w_fill()
                    .submitted()
                {
                    save_provider = true;
                }
                if ui.button("保存提供商").primary().small().clicked() {
                    save_provider = true;
                }
            });
        });

        // 工具免确认白名单（仅 WriteLow 可放开，WriteHigh 恒锁）
        ui.container(card_style(&t)).children(|ui| {
            ui.text("AI 工具免确认白名单").text_size(15).font_semibold();
            divider_h(ui, border);
            for tool in &mut app.snap.tool_allows {
                let (tone, rlabel) = risk_tone(tool.risk);
                let is_high = tool.risk == RiskLevel::WriteHigh;
                ui.key(tool.name.clone(), |ui| {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .items_center()
                        .justify_between()
                        .bg(t.muted)
                        .rounded(t.radius_sm)
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                let prev = tool.auto_allowed;
                                ui.checkbox(&mut tool.auto_allowed, &tool.name)
                                    .disabled(is_high);
                                if tool.auto_allowed != prev {
                                    save_allowlist = true;
                                }
                                ui.text(&tool.description).text_sm().muted();
                            });
                            ui.badge(if is_high { "恒需确认" } else { rlabel }).tone(tone);
                        });
                });
            }
        });
    });

    if save_policy {
        app.update_timer_policy(allow_multi, allow_overlap);
    }
    if save_provider {
        app.save_new_provider();
    }
    if save_allowlist {
        app.save_tool_allowlist();
    }
}

fn render_appearance_desktop(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let mut save_settings = false;
    let mut apply_hotkey = false;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(card_style(&t)).children(|ui| {
            ui.text("外观主题与密度").text_size(15).font_semibold();
            divider_h(ui, border);
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("界面配色").text_sm();
                let prev_dark = app.settings.dark_mode;
                ui.segmented(&mut app.settings.dark_mode)
                    .small()
                    .children(|g| {
                        g.item(false, "浅色");
                        g.item(true, "深色");
                    });
                if app.settings.dark_mode != prev_dark {
                    save_settings = true;
                }
            });
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("强调色预设").text_sm();
                ui.flow().gap(6).children(|ui| {
                    for p in ACCENT_PRESETS {
                        let sel = app.settings.accent_seed == p.seed;
                        ui.key(p.name, |ui| {
                            let sw = Color::hex(p.seed);
                            ui.row().gap(4).items_center().children(|ui| {
                                ui.container(
                                    cpui::Style::row()
                                        .w(10)
                                        .h(10)
                                        .rounded(5)
                                        .bg(sw),
                                )
                                .children(|_| {});
                                let btn = ui.button(p.name);
                                let clicked = if sel {
                                    btn.primary().small().clicked()
                                } else {
                                    btn.outline().small().clicked()
                                };
                                if clicked {
                                    app.settings.accent_seed = p.seed;
                                    save_settings = true;
                                }
                            });
                        });
                    }
                });
            });
            if ui.switch(&mut app.settings.compact, "紧凑密度模式").changed() {
                save_settings = true;
            }
        });

        ui.container(card_style(&t)).children(|ui| {
            ui.text("桌面集成（托盘 / 热键 / 通知）").text_size(15).font_semibold();
            divider_h(ui, border);

            let (hk_tone, hk_msg) = app
                .hotkeys
                .as_ref()
                .map(|m| (m.status().0, m.status().1.to_string()))
                .unwrap_or_else(|| {
                    match hotkey::validate(&app.settings.hotkey) {
                        Ok(()) => (HotkeyTone::Ok, "格式合法，运行时自动注册".into()),
                        Err(e) => (HotkeyTone::Bad, e),
                    }
                });
            let badge_tone = match hk_tone {
                HotkeyTone::Ok => Tone::Success,
                HotkeyTone::Warn => Tone::Warning,
                HotkeyTone::Bad => Tone::Danger,
            };

            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.row().w(Sizing::Fixed(164.0)).gap(6).items_center().children(|ui| {
                    ui.text("全局热键").text_sm();
                    ui.badge(if badge_tone == Tone::Danger { "异常" } else { "就绪" })
                        .tone(badge_tone);
                });
                if ui
                    .text_input(&mut app.settings.hotkey)
                    .placeholder("如 alt+shift+s 或 ctrl+shift+k")
                    .mono()
                    .w_fill()
                    .submitted()
                {
                    apply_hotkey = true;
                }
                if ui.button("应用热键").primary().small().clicked() {
                    apply_hotkey = true;
                }
            });
            ui.text(&hk_msg).text_sm().muted();

            if ui
                .switch(
                    &mut app.settings.close_to_tray,
                    "关闭主窗口时退居系统托盘并释放界面缓存（macOS 自动隐藏 Dock）",
                )
                .changed()
            {
                save_settings = true;
            }
            if ui
                .switch(
                    &mut app.settings.launch_minimized,
                    "静默启动到托盘（非首次运行生效，可用 --show 强制显窗）",
                )
                .changed()
            {
                save_settings = true;
            }
            if ui
                .switch(&mut app.settings.notify_enabled, "开启原生桌面通知（久跑/逾期提醒）")
                .changed()
            {
                save_settings = true;
            }
            ui.row().gap(10).items_center().children(|ui| {
                ui.row().gap(4).items_center().children(|ui| {
                    ui.text("显示名:").text_sm().muted();
                    ui.badge(crate::platform::app_display_name()).primary();
                });
                ui.row().gap(4).items_center().children(|ui| {
                    ui.text("APP_ID:").text_sm().muted();
                    ui.badge(crate::APP_ID);
                });
            });
        });
    });

    if apply_hotkey {
        app.apply_hotkey_setting();
        save_settings = true;
    }
    if save_settings {
        app.persist_settings();
    }
}

pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let db_path = app.settings.resolved_db_path();
    let db_file = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("kejian.sqlite")
        .to_string();
    let mut copy_db_path = false;
    ui.column().w_fill().gap(10).children(|ui| {
        ui.text(format!("关于{}桌面端", crate::platform::app_display_name()))
            .text_sm()
            .font_semibold();
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.text("纯 CPU 原生渲染 (CPUI 0.4.3)").text_sm().font_semibold();
            ui.text("• 零 WebKitGTK / GTK / soup 动态库\n• 原生标题栏 decorations(true)\n• SQLite 本地优先 + 可选 Server 同步\n• 许可证：AGPL-3.0-or-later")
                .text_sm()
                .muted();
            ui.badge(format!("db: {db_file}"));
            if ui
                .button("复制数据库路径")
                .outline()
                .small()
                .icon(IconName::Copy)
                .clicked()
            {
                copy_db_path = true;
            }
        });
    });
    if copy_db_path {
        app.copy_to_clipboard(&db_path.display().to_string(), "已复制数据库路径");
    }
}
