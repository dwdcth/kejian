//! 视图 7：同步与冲突（左区 = 同步状态 + Server 绑定 + 并排 `base/local/remote` 冲突 diff 裁决器；
//! 右栏 = 冲突队列与同步日志游标）。

use cpui::{Color, IconName, Style, Tone, Ui};
use kejian_core::{Id, Resolution};

use crate::app::KejianApp;
use crate::state::{SyncPhase, SyncProgressVm};
use crate::theme::{card_style, divider_h, empty_state, inner_card_style, stat_card};

pub fn render_main(app: &mut KejianApp, ui: &mut Ui<'_>, kpi_cols: usize) {
    let t = ui.theme();
    let border = t.border;
    let danger = t.danger;
    let success = t.success;
    let accent = t.accent;

    let mut do_pair = false;
    let mut do_sync = false;
    let mut do_probe_manual = false;
    let mut open_modal = false;
    let mut resolve_action: Option<(Id, Resolution)> = None;

    if app.selected_conflict_id.is_none()
        && let Some(first) = app.snap.conflicts.first()
    {
        app.selected_conflict_id = Some(first.id);
    }

    let st = app.snap.sync_status.clone();
    let do_probe_auto = app.sync_status_probed_org != Some(app.snap.active_org_id)
        && st.connected
        && !app.settings.remote_url.trim().is_empty()
        && !app.settings.remote_token.trim().is_empty()
        && !app.sync_progress.active;
    let prog = app.sync_progress.clone();
    let sync_active = prog.active;
    let ratio = prog.progress_ratio(st.connected).clamp(0.0, 1.0);
    let pct_text = if (ratio * 100.0 - (ratio * 100.0).round()).abs() < 0.05 {
        format!("{:.0}%", ratio * 100.0)
    } else {
        format!("{:.1}%", ratio * 100.0)
    };
    let open_count = app.snap.conflicts.len();

    ui.column().w_fill().gap(12).children(|ui| {
        // KPI 状态条（单一数据源驱动：来自 AdaptiveLayout::kpi_cols）
        let compact_kpi = kpi_cols < 4;
        if compact_kpi {
            ui.column().w_fill().gap(10).children(|ui| {
                ui.row().w_fill().gap(10).children(|ui| {
                    stat_card(ui, IconName::Sync, "连接状态", if st.connected { "已绑定" } else { "纯单机" }, &st.last_sync_at, if st.connected { Tone::Success } else { Tone::Neutral });
                    stat_card(ui, IconName::Download, "已拉取游标", &st.last_pulled_seq.to_string(), &st.device_id, Tone::Accent);
                });
                ui.row().w_fill().gap(10).children(|ui| {
                    stat_card(ui, IconName::Upload, "已推送游标", &st.last_pushed_seq.to_string(), "按当前空间单调递增", Tone::Accent);
                    stat_card(ui, IconName::GitCompare, "待裁决冲突", &open_count.to_string(), "三方字段级自动合并", if open_count > 0 { Tone::Danger } else { Tone::Success });
                });
            });
        } else {
            ui.row().w_fill().gap(10).children(|ui| {
                stat_card(ui, IconName::Sync, "连接状态", if st.connected { "已绑定" } else { "纯单机" }, &st.last_sync_at, if st.connected { Tone::Success } else { Tone::Neutral });
                stat_card(ui, IconName::Download, "已拉取游标", &st.last_pulled_seq.to_string(), &st.device_id, Tone::Accent);
                stat_card(ui, IconName::Upload, "已推送游标", &st.last_pushed_seq.to_string(), "按当前空间单调递增", Tone::Accent);
                stat_card(ui, IconName::GitCompare, "待裁决冲突", &open_count.to_string(), "三方字段级自动合并", if open_count > 0 { Tone::Danger } else { Tone::Success });
            });
        }

        // Server 绑定与手动同步 bar
        ui.container(card_style(&t).p(12)).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Server).size(16).text_color(accent);
                if ui
                    .text_input(&mut app.settings.remote_url)
                    .placeholder("远端同步服务地址（如 https://sync.kejian.local:8787）")
                    .w_fill()
                    .small()
                    .submitted()
                {
                    do_sync = true;
                }
                if ui
                    .text_input(&mut app.settings.remote_token)
                    .placeholder("访问令牌（仅存本地）")
                    .password()
                    .revealable()
                    .w(210)
                    .small()
                    .submitted()
                {
                    do_sync = true;
                }
                if ui
                    .button("绑定远端")
                    .outline()
                    .small()
                    .icon(IconName::Server)
                    .tooltip("校验访问令牌并同步远端账号与空间")
                    .clicked()
                {
                    do_pair = true;
                }
                let sync_btn_label = if sync_active {
                    format!("同步中 {pct_text}")
                } else {
                    "立即同步".to_string()
                };
                if ui
                    .button(&sync_btn_label)
                    .primary()
                    .small()
                    .icon(IconName::Refresh)
                    .disabled(sync_active)
                    .clicked()
                    && !sync_active
                {
                    do_sync = true;
                }
            });
            if let Some(ref err) = st.last_error {
                ui.alert(err).danger();
            }
        });

        // 实时同步进度与双端数量统计卡
        let (phase_label, phase_tone) = if sync_active {
            (prog.phase.label_zh(), Tone::Accent)
        } else if prog.phase == SyncPhase::Failed {
            ("同步失败", Tone::Danger)
        } else if !st.connected {
            ("未绑定", Tone::Neutral)
        } else if prog.local_pending == 0 && prog.remote_pending.unwrap_or(0) == 0 {
            ("已对齐", Tone::Success)
        } else {
            ("待同步", Tone::Warning)
        };
        let remote_total_str = prog
            .remote_total
            .map(|n| n.to_string())
            .unwrap_or_else(|| "--".into());
        let remote_sub_str = match (
            prog.remote_notes,
            prog.remote_tasks,
            prog.remote_projects,
            prog.remote_time_entries,
        ) {
            (Some(n), Some(tk), Some(p), Some(te)) => {
                format_inventory_breakdown(n, tk, p, te, prog.remote_other.unwrap_or(0))
            }
            _ => {
                if st.connected {
                    "点击右侧「刷新统计」探测远端".into()
                } else {
                    "当前空间未绑定远端".into()
                }
            }
        };
        let local_total_str = prog.local_total.to_string();
        let local_sub_str = format_inventory_breakdown(
            prog.local_notes,
            prog.local_tasks,
            prog.local_projects,
            prog.local_time_entries,
            prog.local_other,
        );
        let synced_str = format!("{} / {}", prog.local_synced, prog.local_total);
        let pending_pull_str = prog
            .remote_pending
            .map(|n| n.to_string())
            .unwrap_or_else(|| "--".into());
        let synced_sub_str = format!("待推送 {} · 待拉取 {pending_pull_str}", prog.local_pending);
        let speed_str = prog.format_speed();
        let eta_sub_str = format!("预计剩余 {} · 已耗时 {}", prog.format_eta(), prog.format_elapsed());
        let show_transfer_line = sync_active
            || prog.pushed_total > 0
            || prog.pulled_total > 0
            || prog.media_up_total > 0
            || prog.media_down_total > 0
            || prog.bytes_transferred > 0;
        let transfer_line = format!(
            "推送 {}/{} · 拉取 {}/{} · 媒体 ↑{}/{} ↓{}/{} · 传输 {}",
            prog.pushed_done,
            prog.pushed_total,
            prog.pulled_done,
            prog.pulled_total,
            prog.media_up_done,
            prog.media_up_total,
            prog.media_down_done,
            prog.media_down_total,
            SyncProgressVm::format_bytes(prog.bytes_transferred),
        );

        ui.container(card_style(&t).p(14).gap(10)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Sync).size(15).text_color(accent);
                        ui.text("同步进度与数据统计").text_size(14).font_semibold();
                        ui.badge(phase_label).tone(phase_tone);
                        if !prog.phase_detail.is_empty() {
                            ui.text(&prog.phase_detail).text_sm().muted().truncate();
                        }
                    });
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.text(&pct_text).text_size(15).font_bold().mono();
                        if ui
                            .button("刷新统计")
                            .outline()
                            .small()
                            .disabled(sync_active)
                            .clicked()
                            && !sync_active
                        {
                            do_probe_manual = true;
                        }
                    });
                });

            ui.progress(ratio);

            if compact_kpi {
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.row().w_fill().gap(8).children(|ui| {
                        progress_metric_box(ui, "远端条数", &remote_total_str, &remote_sub_str);
                        progress_metric_box(ui, "本地条数", &local_total_str, &local_sub_str);
                    });
                    ui.row().w_fill().gap(8).children(|ui| {
                        progress_metric_box(ui, "已同步条数", &synced_str, &synced_sub_str);
                        progress_metric_box(ui, "同步速度 / 预计", &speed_str, &eta_sub_str);
                    });
                });
            } else {
                ui.row().w_fill().gap(8).children(|ui| {
                    progress_metric_box(ui, "远端条数", &remote_total_str, &remote_sub_str);
                    progress_metric_box(ui, "本地条数", &local_total_str, &local_sub_str);
                    progress_metric_box(ui, "已同步条数", &synced_str, &synced_sub_str);
                    progress_metric_box(ui, "同步速度 / 预计", &speed_str, &eta_sub_str);
                });
            }

            if show_transfer_line {
                ui.text(&transfer_line).text_sm().muted().mono();
            }
        });

        // 并排 base / local / remote 冲突裁决器
        let sel_id = app.selected_conflict_id;
        if let Some(idx) = sel_id.and_then(|id| app.snap.conflicts.iter().position(|c| c.id == id))
        {
            let cid = app.snap.conflicts[idx].id;
            let ctitle = app.snap.conflicts[idx].title.clone();
            let is_note = app.snap.conflicts[idx].is_note;
            let is_delete_conflict = app.snap.conflicts[idx]
                .fields
                .iter()
                .any(|f| f.field == "(delete)");

            ui.container(card_style(&t).p(14).gap(10)).children(|ui| {
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.badge("冲突待裁决").danger();
                        ui.text(&ctitle).text_size(15).font_bold();
                    });
                    if ui.button("放大至弹窗").outline().small().clicked() {
                        open_modal = true;
                    }
                });
                divider_h(ui, border);

                // 表头 + 批量选择快捷按钮
                let field_count = app.snap.conflicts[idx].fields.len();
                let mut pick_all_opt: Option<bool> = None;
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("字段").text_sm().font_semibold().muted();
                    if !is_delete_conflict && field_count > 1 {
                        if ui.button("全部选本地").outline().small().clicked() {
                            pick_all_opt = Some(false);
                        }
                        if ui.button("全部选远端").outline().small().clicked() {
                            pick_all_opt = Some(true);
                        }
                    }
                    ui.spacer();
                    ui.badge("基准版本");
                    ui.badge("本机版本").primary();
                    ui.badge("远端版本").warning();
                });
                if let Some(pick_remote) = pick_all_opt {
                    for f in &mut app.snap.conflicts[idx].fields {
                        f.pick_remote = pick_remote;
                    }
                }

                for field in &mut app.snap.conflicts[idx].fields {
                    ui.key(field.field.clone(), |ui| {
                        ui.container(inner_card_style(&t).p(10).gap(6)).children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.badge(&field.field).primary();
                                        ui.text(crate::theme::field_kind_zh(&field.kind))
                                            .text_sm()
                                            .muted();
                                    });
                                    ui.checkbox(&mut field.pick_remote, "合并时采用远端值");
                                });
                            ui.row().w_fill().gap(8).items_stretch().children(|ui| {
                                diff_box(ui, "基准版本", &field.base, t.surface, border);
                                diff_box(ui, "本机版本", &field.local, accent.alpha(0.08), accent.alpha(0.35));
                                diff_box(ui, "远端版本", &field.remote, Color::hex(0xD97706).alpha(0.08), Color::hex(0xD97706).alpha(0.35));
                            });
                            for (hi, h) in field.hunks.iter().enumerate() {
                                if h.conflicted {
                                    ui.key(format!("hunk-{hi}"), |ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.icon(IconName::Warning).size(13).text_color(danger);
                                            ui.text("检测到同一文本块双边修改，请在下方手工合并正文")
                                                .text_sm()
                                                .text_color(danger);
                                        });
                                    });
                                }
                            }
                        });
                    });
                }

                if is_delete_conflict {
                    ui.alert("检测到删除冲突，不支持字段级合并；请选择“保留本地”或“采用远端”。")
                        .warning();
                }

                if is_note && !is_delete_conflict {
                    ui.text("笔记正文手工合并编辑区：").text_sm().font_semibold();
                    ui.textarea(&mut app.snap.conflicts[idx].merged_note_body)
                        .mono()
                        .multiline(4);
                }

                divider_h(ui, border);
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("保留本地").outline().small().clicked() {
                        resolve_action = Some((cid, Resolution::KeepLocal));
                    }
                    if ui.button("采用远端").outline().small().clicked() {
                        resolve_action = Some((cid, Resolution::KeepRemote));
                    }
                    if ui
                        .button("应用字段合并")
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
                        let note_body = is_note.then(|| app.snap.conflicts[idx].merged_note_body.clone());
                        resolve_action = Some((cid, Resolution::Merge { fields, note_body }));
                    }
                });
            });
        } else {
            ui.container(card_style(&t)).children(|ui| {
                empty_state(
                    ui,
                    IconName::ShieldCheck,
                    "当前无同步冲突",
                    "双端修改不同字段时会自动执行三方合并；同字段双边修改会留在此处等待可视化裁决",
                );
                let _ = success;
            });
        }
    });

    if do_probe_manual {
        app.probe_sync_status(true);
    } else if do_probe_auto {
        app.probe_sync_status(false);
    }
    if do_pair {
        app.pair_remote();
    }
    if do_sync {
        app.sync_now();
    }
    if open_modal {
        app.show_conflict_modal = true;
    }
    if let Some((cid, res)) = resolve_action {
        app.resolve_conflict(cid, res);
    }
}

fn format_inventory_breakdown(
    notes: u64,
    tasks: u64,
    projects: u64,
    time_entries: u64,
    other: u64,
) -> String {
    let mut s = format!("笔记{notes}·任务{tasks}·项目{projects}·工时{time_entries}");
    if other > 0 {
        s.push_str(&format!("·其它{other}"));
    }
    s
}

fn progress_metric_box(ui: &mut Ui<'_>, label: &str, value: &str, sub: &str) {
    let t = ui.theme();
    ui.container(inner_card_style(&t).w_fill().p(9).gap(3))
        .children(|ui| {
            ui.text(label).text_sm().muted();
            ui.text(value).text_size(16).font_bold().mono();
            ui.text(sub).text_sm().muted().truncate().tooltip(sub);
        });
}

fn diff_box(ui: &mut Ui<'_>, label: &str, text: &str, bg: Color, border: Color) {
    ui.container(
        Style::column()
            .w_fill()
            .p(8)
            .gap(3)
            .bg(bg)
            .border(1, border)
            .rounded(6),
    )
    .children(|ui| {
        ui.text(label).text_sm().muted().font_semibold().mono();
        ui.text(text).text_sm().mono();
    });
}

/// 右栏：冲突队列与同步策略说明。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let accent = t.accent;
    let border = t.border;
    let mut pick_id = None;

    ui.column().w_fill().gap(10).children(|ui| {
        ui.text(format!("冲突队列 ({})", app.snap.conflicts.len()))
            .text_sm()
            .font_semibold();
        if app.snap.conflicts.is_empty() {
            ui.text("所有实体均已同步一致").text_sm().muted();
        } else {
            for c in &app.snap.conflicts {
                let sel = app.selected_conflict_id == Some(c.id);
                ui.key(c.id, |ui| {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .p(9)
                            .gap(4)
                            .bg(if sel { accent.alpha(0.12) } else { t.muted })
                            .border(1, if sel { accent.alpha(0.5) } else { border })
                            .rounded(t.radius),
                    )
                    .children(|ui| {
                        ui.row().w_fill().items_center().justify_between().children(|ui| {
                            ui.badge(crate::theme::entity_type_zh(&c.entity_type)).danger();
                            ui.text(format!("{} 字段冲突", c.fields.len()))
                                .text_sm()
                                .muted();
                        });
                        if ui.button(&c.title).ghost().small().w_fill().clicked() {
                            pick_id = Some(c.id);
                        }
                    });
                });
            }
        }
        divider_h(ui, border);
        ui.container(inner_card_style(&t)).children(|ui| {
            ui.text("安全同步保证").text_sm().font_semibold();
            ui.text("• 墓碑软删传播，绝不复活已删记录\n• 私密笔记仅作者可拉取与裁决\n• 不可变主键与空间字段禁止在合并中篡改")
                .text_sm()
                .muted();
        });
    });

    if let Some(id) = pick_id {
        app.selected_conflict_id = Some(id);
    }
}
