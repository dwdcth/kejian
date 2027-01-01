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
    let mut create_org = false;
    let mut switch_org_to: Option<kejian_core::Id> = None;
    let mut copy_secret: Option<String> = None;
    let mut copy_mcp_stdio: Option<String> = None;
    let mut copy_mcp_http: Option<String> = None;
    let mut create_token = false;
    let mut revoke_token_id: Option<String> = None;
    let mut dismiss_issued = false;
    let mut change_currency: Option<Option<String>> = None;

    let active_org_id = app.snap.active_org_id;
    let org_count = app.snap.orgs.len();
    let (active_org_name, active_currency, active_currency_customized) = app
        .active_org()
        .map(|o| (o.name.clone(), o.currency.clone(), o.currency_customized))
        .unwrap_or_else(|| ("个人空间".into(), "CNY".into(), false));
    let sys_cur = crate::platform::default_currency_for_system();
    let mut cur_opts: Vec<(String, String)> = Vec::with_capacity(
        kejian_core::permissions::SUPPORTED_CURRENCIES.len() + 2,
    );
    cur_opts.push((
        "__auto__".into(),
        format!(
            "跟随系统语言（当前：{}）",
            kejian_core::permissions::currency_label_zh(sys_cur)
        ),
    ));
    for (code, zh) in kejian_core::permissions::SUPPORTED_CURRENCIES {
        cur_opts.push(((*code).to_string(), format!("{zh} ({code})")));
    }
    if !cur_opts.iter().any(|(k, _)| k == &active_currency) {
        let zh = kejian_core::permissions::currency_label_zh(&active_currency);
        cur_opts.push((active_currency.clone(), format!("{zh} ({active_currency})")));
    }
    let mut cur_sel = if active_currency_customized {
        active_currency.clone()
    } else {
        "__auto__".to_string()
    };

    ui.column().w_fill().gap(12).children(|ui| {
        // 工作空间管理（新建 / 切换 / 币种）
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("工作空间管理").text_size(15).font_semibold();
                ui.badge(format!("{org_count} 个工作空间")).primary();
            });
            ui.text("支持创建多个独立工作空间（任务、时间轴、笔记、排班与报表彼此隔离），可随时切换。")
                .text_sm()
                .muted();
            divider_h(ui, border);

            // 新建工作空间输入条
            let can_create_org = !app.new_org_name_draft.trim().is_empty();
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let inp = ui
                    .text_input(&mut app.new_org_name_draft)
                    .placeholder("新工作空间名称，如：研发团队 / 个人副业")
                    .small()
                    .w_fill();
                if inp.submitted() && can_create_org {
                    create_org = true;
                }
                let btn = ui
                    .button("新建工作空间")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .disabled(!can_create_org);
                let btn = if can_create_org {
                    btn
                } else {
                    btn.tooltip("请先输入工作空间名称")
                };
                if btn.clicked() && can_create_org {
                    create_org = true;
                }
            });

            // 工作空间列表
            for org in &app.snap.orgs {
                let is_active = org.id == active_org_id;
                let cur_label = kejian_core::permissions::currency_label_zh(&org.currency);
                let org_id = org.id;
                ui.key(org_id, |ui| {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .bg(t.muted)
                        .rounded(t.radius_sm)
                        .children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text(&org.name).text_sm().font_semibold();
                                ui.text(format!("{cur_label} ({})", org.currency))
                                    .text_sm()
                                    .muted();
                            });
                            if is_active {
                                ui.badge("当前工作空间").primary();
                            } else if ui.button("切换").outline().small().clicked() {
                                switch_org_to = Some(org_id);
                            }
                        });
                });
            }

            divider_h(ui, border);
            ui.row().w_fill().items_center().justify_between().gap(10).children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text(format!("当前工作空间币种（{active_org_name}）"))
                        .text_sm()
                        .font_semibold();
                    ui.text("默认随系统语言自动匹配（如简体中文为人民币），也可手动指定。")
                        .text_sm()
                        .muted();
                });
                if ui.select(&mut cur_sel, &cur_opts).small().w(220).changed() {
                    if cur_sel == "__auto__" {
                        change_currency = Some(None);
                    } else {
                        change_currency = Some(Some(cur_sel.clone()));
                    }
                }
            });
        });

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
                                    ui.text(format!(
                                        "{}/小时",
                                        crate::theme::fmt_cents(i64::from(rate), &active_currency)
                                    ))
                                    .text_sm()
                                    .muted()
                                    .mono();
                                }
                                ui.badge(crate::theme::role_label_zh(&m.role)).primary();
                            });
                        });
                });
            }
        });

        // API Token（MCP / 同步 CLI 使用）
        ui.container(card_style(&t)).children(|ui| {
            let tok_count = app.snap.api_tokens.len();
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("API 访问令牌（MCP / 同步）").text_size(15).font_semibold();
                ui.badge(if tok_count == 0 {
                    "令牌鉴权".to_string()
                } else {
                    format!("{tok_count} 个有效令牌")
                });
            });
            ui.text("供 MCP 客户端、CLI 或多端双向同步鉴权使用；明文仅在创建时展示一次，本地库仅存 SHA-256 哈希。")
                .text_sm()
                .muted();
            divider_h(ui, border);

            // 创建新令牌输入条
            let can_create = !app.api_token_name_draft.trim().is_empty();
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let inp = ui
                    .text_input(&mut app.api_token_name_draft)
                    .placeholder("令牌名称，如：MacBook MCP / 同步设备")
                    .small()
                    .w_fill();
                if inp.submitted() && can_create {
                    create_token = true;
                }
                ui.segmented(&mut app.api_token_scope_write)
                    .small()
                    .children(|g| {
                        g.item(false, "仅只读");
                        g.item(true, "读写同步");
                    });
                let btn = ui
                    .button("生成令牌")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .disabled(!can_create);
                let btn = if can_create {
                    btn
                } else {
                    btn.tooltip("请先输入令牌名称")
                };
                if btn.clicked() && can_create {
                    create_token = true;
                }
            });

            // 一次性明文展示横幅
            if let Some((ref tname, ref secret, ref exp)) = app.last_issued_api_token {
                let secret_copy = secret.clone();
                ui.container(
                    inner_card_style(&t)
                        .p(10)
                        .gap(6)
                        .border(1, t.warning.alpha(0.65))
                        .bg(t.warning.alpha(0.08)),
                )
                .children(|ui| {
                    ui.row().w_fill().items_center().justify_between().gap(8).children(|ui| {
                        ui.text(format!(
                            "新令牌「{tname}」已生成（明文仅展示一次 · 有效期至 {exp}）"
                        ))
                        .text_sm()
                        .font_semibold();
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui
                                .button("复制完整令牌")
                                .primary()
                                .small()
                                .icon(IconName::Copy)
                                .clicked()
                            {
                                copy_secret = Some(secret_copy);
                            }
                            if ui.button("已保存，收起").ghost().small().clicked() {
                                dismiss_issued = true;
                            }
                        });
                    });
                    ui.text(secret).text_sm().mono();
                });
            }

            if app.snap.api_tokens.is_empty() {
                ui.container(inner_card_style(&t).p(12)).children(|ui| {
                    ui.text("尚未创建 API 访问令牌。在上方输入名称并点击「生成令牌」即可签发用于 MCP 或双向同步的 Bearer 令牌。")
                        .text_sm()
                        .muted();
                });
            } else {
                for tok in &app.snap.api_tokens {
                    let is_write = tok
                        .scopes
                        .iter()
                        .any(|s| matches!(s.as_str(), "create" | "update" | "delete"));
                    ui.key(tok.id.as_str(), |ui| {
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(8)
                            .items_center()
                            .justify_between()
                            .gap(8)
                            .bg(t.muted)
                            .rounded(t.radius_sm)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(&tok.name).text_sm().font_semibold();
                                        ui.badge(if is_write { "读写" } else { "只读" }).tone(
                                            if is_write {
                                                Tone::Accent
                                            } else {
                                                Tone::Neutral
                                            },
                                        );
                                    });
                                    ui.text(format!(
                                        "前缀 {} · 创建于 {} · 有效期至 {}",
                                        tok.hint, tok.created_at, tok.expires_at
                                    ))
                                    .text_sm()
                                    .muted()
                                    .mono();
                                });
                                if ui
                                    .button("吊销")
                                    .outline()
                                    .small()
                                    .tooltip("立即吊销该令牌，已配置的客户端将无法继续访问")
                                    .clicked()
                                {
                                    revoke_token_id = Some(tok.id.clone());
                                }
                            });
                    });
                }
            }

            // 外部 AI 工具一键接入配置（Claude Code / Cursor / Claude Desktop）
            let cli_bin_path = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|dir| dir.join(if cfg!(windows) { "kejian-cli.exe" } else { "kejian-cli" })))
                .filter(|p| p.exists())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "kejian-cli".to_string());
            let db_path_display = app.settings.resolved_db_path().display().to_string();
            let custom_db = app.settings.database_path.trim().to_string();
            let token_placeholder = app
                .last_issued_api_token
                .as_ref()
                .map(|(_, secret, _)| secret.as_str())
                .unwrap_or("<你的API令牌>");
            let stdio_args: Vec<String> = if custom_db.is_empty() {
                vec!["mcp-stdio".into()]
            } else {
                vec!["mcp-stdio".into(), "--db".into(), custom_db.clone()]
            };
            let stdio_json = serde_json::json!({
                "mcpServers": {
                    "kejian": {
                        "command": cli_bin_path,
                        "args": stdio_args,
                    }
                }
            });
            let http_json = serde_json::json!({
                "mcpServers": {
                    "kejian": {
                        "type": "http",
                        "url": "http://127.0.0.1:8787/mcp",
                        "headers": {
                            "Authorization": format!("Bearer {token_placeholder}")
                        }
                    }
                }
            });
            divider_h(ui, border);
            ui.container(inner_card_style(&t).p(10).gap(6)).children(|ui| {
                ui.text("外部 AI 工具接入（Claude Code / Cursor / Claude Desktop）")
                    .text_sm()
                    .font_semibold();
                ui.text(format!("CLI：{cli_bin_path}"))
                    .text_sm()
                    .muted()
                    .mono()
                    .truncate();
                ui.text(format!("数据库：{db_path_display}"))
                    .text_sm()
                    .muted()
                    .mono()
                    .truncate();
                ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .button("复制 Stdio 配置（推荐，免启服务）")
                        .primary()
                        .small()
                        .icon(IconName::Copy)
                        .clicked()
                    {
                        copy_mcp_stdio = serde_json::to_string_pretty(&stdio_json).ok();
                    }
                    if ui
                        .button("复制 HTTP 配置（Bearer 令牌）")
                        .outline()
                        .small()
                        .icon(IconName::Copy)
                        .clicked()
                    {
                        copy_mcp_http = serde_json::to_string_pretty(&http_json).ok();
                    }
                });
                ui.text("HTTP 模式需先运行：kejian-cli serve --addr 127.0.0.1:8787")
                    .text_sm()
                    .muted()
                    .mono();
            });
        });
    });

    if create_org {
        app.create_organization();
    }
    if let Some(oid) = switch_org_to {
        app.switch_org(oid);
    }
    if let Some(cur) = change_currency {
        app.update_org_currency(cur);
    }
    if create_token {
        app.create_api_token();
    }
    if let Some(secret) = copy_secret {
        app.copy_to_clipboard(&secret, "完整 API 令牌已复制到剪贴板");
    }
    if let Some(cfg) = copy_mcp_stdio {
        app.copy_to_clipboard(&cfg, "已复制 Stdio MCP 配置 JSON");
    }
    if let Some(cfg) = copy_mcp_http {
        app.copy_to_clipboard(&cfg, "已复制 HTTP MCP 配置 JSON");
    }
    if dismiss_issued {
        app.last_issued_api_token = None;
    }
    if let Some(tid) = revoke_token_id {
        app.revoke_api_token(&tid);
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
    let mut toggle_warnings = false;
    let mut copy_warnings: Option<String> = None;
    let mut export_kind: Option<ExportKind> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("数据导入器（全部 13 种格式）").text_size(15).font_semibold();
                ui.badge("幂等去重 · 模拟预览").success();
            });
            divider_h(ui, border);

            // 导入格式下拉选择行（窄屏自动换行，与下方来源路径对齐）
            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                ui.row().w(Sizing::Fixed(164.0)).gap(6).items_center().children(|ui| {
                    ui.text("导入格式").text_sm();
                    ui.badge(crate::theme::input_mode_zh(active_desc.input_mode))
                        .tone(Tone::Accent);
                });
                ui.select(&mut app.import_kind_key, &options).small().w(240);
                ui.text(active_desc.description).text_sm().muted().truncate();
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
                    .placeholder(format!(
                        "{}（输入方式：{}）",
                        active_desc.description,
                        crate::theme::input_mode_zh(active_desc.input_mode)
                    ))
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
                ui.switch(&mut app.import_dry_run, "模拟预览（不写入数据库）");
                ui.row().gap(8).items_center().children(|ui| {
                    if app.import_running {
                        ui.spinner().size(14);
                        ui.text("导入中…").text_sm().muted();
                    }
                    let btn = ui
                        .button("执行导入")
                        .primary()
                        .icon(IconName::Upload)
                        .disabled(app.import_running);
                    let btn = if app.import_running {
                        btn.tooltip("正在导入中，请稍候…")
                    } else {
                        btn
                    };
                    if btn.clicked() {
                        run_import = true;
                    }
                });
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
                        "客户 +{} · 项目 +{} · 任务 +{} · 工时 +{} · 笔记 +{} · 图片 +{} · 附件 +{} · 依赖 +{} · 跳过 {}",
                        summary.clients_created,
                        summary.projects_created,
                        summary.tasks_created,
                        summary.time_entries_created,
                        summary.notes_created,
                        summary.images_imported,
                        summary.attachments_imported,
                        summary.dependencies_created,
                        summary.skipped_existing
                    ))
                    .text_sm()
                    .mono();
                    if !summary.warnings.is_empty() {
                        let (mut missing, mut skipped_att, mut transcode_err, mut db_info, mut other) =
                            (0usize, 0usize, 0usize, 0usize, 0usize);
                        for w in &summary.warnings {
                            if w.contains("未找到本地图片附件") || w.contains("未找到本地附件") {
                                missing += 1;
                            } else if w.contains("跳过空附件")
                                || w.contains("跳过超限附件")
                                || w.contains("跳过不安全或超限附件")
                                || w.contains("跳过非图片附件")
                                || w.contains("跳过非位图附件")
                            {
                                skipped_att += 1;
                            } else if w.contains("转码图片失败")
                                || w.contains("保存图片附件失败")
                                || w.contains("保存附件失败")
                            {
                                transcode_err += 1;
                            } else if w.contains("思源数据库") {
                                db_info += 1;
                            } else {
                                other += 1;
                            }
                        }
                        let mut parts = Vec::new();
                        if missing > 0 {
                            parts.push(format!("未找到 {missing}"));
                        }
                        if skipped_att > 0 {
                            parts.push(format!("已跳过附件 {skipped_att}"));
                        }
                        if transcode_err > 0 {
                            parts.push(format!("转码失败 {transcode_err}"));
                        }
                        if db_info > 0 {
                            parts.push(format!("数据库说明 {db_info}"));
                        }
                        if other > 0 {
                            parts.push(format!("其他 {other}"));
                        }
                        let stats_text = if parts.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", parts.join(" / "))
                        };
                        let total_w = summary.warnings.len();
                        let expanded = app.import_warnings_expanded;
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .gap(8)
                                .children(|ui| {
                                    ui.text(format!("导入提示（共 {total_w} 条）{stats_text}"))
                                        .text_sm()
                                        .font_semibold()
                                        .truncate();
                                    ui.row().gap(6).items_center().children(|ui| {
                                        if total_w > 5
                                            && ui
                                                .button(if expanded { "收起" } else { "展开全部" })
                                                .ghost()
                                                .small()
                                                .clicked()
                                        {
                                            toggle_warnings = true;
                                        }
                                        if ui
                                            .button("复制全部提示")
                                            .outline()
                                            .small()
                                            .icon(IconName::Copy)
                                            .clicked()
                                        {
                                            copy_warnings = Some(summary.warnings.join("\n"));
                                        }
                                    });
                                });
                            if expanded {
                                ui.scroll().w_fill().h(240).children(|ui| {
                                    ui.column().w_fill().gap(2).children(|ui| {
                                        for w in &summary.warnings {
                                            ui.text(format!("提示：{w}"))
                                                .text_sm()
                                                .muted()
                                                .w_fill()
                                                .truncate()
                                                .tooltip(w);
                                        }
                                    });
                                });
                            } else {
                                ui.column().w_fill().gap(2).children(|ui| {
                                    for w in summary.warnings.iter().take(5) {
                                        ui.text(format!("提示：{w}"))
                                            .text_sm()
                                            .muted()
                                            .w_fill()
                                            .truncate()
                                            .tooltip(w);
                                    }
                                    if total_w > 5 {
                                        ui.text(format!(
                                            "… 另有 {} 条提示（可点击「展开全部」或「复制全部提示」）",
                                            total_w - 5
                                        ))
                                        .text_sm()
                                        .muted()
                                        .w_fill()
                                        .truncate();
                                    }
                                });
                            }
                        });
                    }
                });
            }
        });

        ui.container(card_style(&t)).children(|ui| {
            ui.text("数据导出").text_size(15).font_semibold();
            ui.text("全部数据导出已统一收口于此，可随时备份完整数据、工时明细、笔记或排班计划。")
                .text_sm()
                .muted();
            divider_h(ui, border);
            ui.flow().w_fill().gap(8).children(|ui| {
                if ui.button("导出完整备份 ZIP").outline().icon(IconName::Archive).clicked() {
                    export_kind = Some(ExportKind::SolidtimeZip);
                }
                if ui.button("导出工时明细 CSV").outline().icon(IconName::Table).clicked() {
                    export_kind = Some(ExportKind::Csv);
                }
                if ui.button("导出 Markdown 笔记目录").outline().icon(IconName::FolderOpen).clicked() {
                    export_kind = Some(ExportKind::MdDir);
                }
                if ui.button("导出排班计划 (.proj)").outline().icon(IconName::GitBranch).clicked() {
                    export_kind = Some(ExportKind::Proj);
                }
            });
        });
    });

    if run_import {
        app.start_import();
    }
    if toggle_warnings {
        app.import_warnings_expanded = !app.import_warnings_expanded;
    }
    if let Some(txt) = copy_warnings {
        app.copy_to_clipboard(&txt, "已复制全部导入提示");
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
        // 组织计时策略
        ui.container(card_style(&t)).children(|ui| {
            ui.text("计时与并发策略").text_size(15).font_semibold();
            divider_h(ui, border);
            if ui
                .switch(
                    &mut allow_multi,
                    "允许多并行计时器（关闭则同一时刻仅允许一个计时器）",
                )
                .changed()
            {
                save_policy = true;
            }
            if ui
                .switch(&mut allow_overlap, "允许时间块重叠（时间轴自动分泳道展示）")
                .changed()
            {
                save_policy = true;
            }
        });

        // AI 提供商（脱敏回显，严禁明文）
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("AI 模型提供商（兼容 OpenAI 接口）").text_size(15).font_semibold();
                ui.badge("密钥仅脱敏显示").success();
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
                    .placeholder("接口地址（如 http://127.0.0.1:11434/v1）")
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
                    .placeholder("API 密钥（本地模型可留空，保存后脱敏）")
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
                let (zh_title, zh_desc) = crate::theme::tool_label_zh(&tool.name);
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
                                ui.checkbox(&mut tool.auto_allowed, zh_title)
                                    .disabled(is_high);
                                if tool.auto_allowed != prev {
                                    save_allowlist = true;
                                }
                                ui.text(zh_desc).text_sm().muted();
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
            if ui
                .switch(
                    &mut app.settings.show_tab_badges,
                    "显示顶栏页签红点角标（工作台今日待办数、AI 待审批数）",
                )
                .changed()
            {
                save_settings = true;
            }
        });

        ui.container(card_style(&t)).children(|ui| {
            use crate::config::RemoteImageMode;
            let cur_mode = app.settings.remote_image_mode;
            let (badge_label, badge_tone, mode_desc) = match cur_mode {
                RemoteImageMode::PersistToLibrary => (
                    "自动入库",
                    Tone::Success,
                    "打开含 http(s) 外链图片的笔记时，后台安全下载并转存到当前工作空间图库，同时将正文链接无损改写为本地路径，永久离线可用并支持跨设备同步。",
                ),
                RemoteImageMode::CacheOnly => (
                    "仅放缓存",
                    Tone::Accent,
                    "后台下载外链图片后写入本机磁盘缓存（二次打开秒开且离线可见），绝不修改笔记正文与同步版本号。",
                ),
                RemoteImageMode::Disabled => (
                    "已禁用",
                    Tone::Neutral,
                    "不发起任何外链图片网络请求，适合纯离线或严格隐私环境；外链图片将显示禁用提示。",
                ),
            };
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("笔记外链图片（HTTP / HTTPS）")
                        .text_size(15)
                        .font_semibold();
                    ui.badge(badge_label).tone(badge_tone);
                });
            divider_h(ui, border);
            let mut next_mode = cur_mode;
            ui.segmented(&mut next_mode).small().children(|g| {
                g.item(RemoteImageMode::PersistToLibrary, "直接入库（推荐）");
                g.item(RemoteImageMode::CacheOnly, "仅放缓存");
                g.item(RemoteImageMode::Disabled, "不加载");
            });
            if next_mode != cur_mode {
                app.set_remote_image_mode(next_mode);
            }
            ui.text(mode_desc).text_sm().muted();
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("仅清理本机 cache/remote_images 临时缓存，不影响已入库图片。")
                    .text_sm()
                    .muted();
                if ui
                    .button("清理外链磁盘缓存")
                    .outline()
                    .small()
                    .clicked()
                {
                    app.clear_remote_image_cache();
                }
            });
        });

        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("国风激励与功课（品阶 / 修为 / 心力 / 青蚨）")
                        .text_size(15)
                        .font_semibold();
                    ui.badge(format!(
                        "{}级 {}",
                        app.snap.gamification.level, app.snap.gamification.rank_title
                    ))
                    .primary();
                });
            divider_h(ui, border);
            let mut gam_enabled = app.snap.gamification.enabled;
            let mut gam_forgiving = app.snap.gamification.forgiving_mode;
            if ui
                .switch(&mut gam_enabled, "开启国风激励系统（隐藏/显示修为卡、功课与雅赏阁）")
                .changed()
            {
                app.update_gamification_settings(Some(gam_enabled), None);
            }
            if ui
                .switch(
                    &mut gam_forgiving,
                    "休沐护栏模式（休假/疲惫期漏打卡不扣心力、不重置连击）",
                )
                .changed()
            {
                app.update_gamification_settings(None, Some(gam_forgiving));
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
                    "静默启动到托盘（非首次运行生效，命令行加 --show 可强制显窗）",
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
                    ui.text("应用标识：").text_sm().muted();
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
            ui.text("原生高性能渲染引擎").text_sm().font_semibold();
            ui.text("• 零浏览器内核依赖，低内存驻留\n• 系统原生窗口标题栏\n• 本地 SQLite 优先，支持可选远端同步\n• 开源协议：AGPL-3.0-or-later")
                .text_sm()
                .muted();
            ui.badge(format!("数据库：{db_file}"));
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
