//! 视图 4：笔记（默认所见即所得原生富文本画布 + Markdown 源码双栏切换；
//! 右栏 = 大纲 / `[[反向链接]]` / 历史版本 diff）。
//!
//! D13 严格实现：
//! - 预览区与所见即所得画布均隐藏行尾 `^t_<8hex>` / `^e_<8hex>` 锚点；
//! - 任务行支持 `▶` 开表按钮 + `✓` 完成状态同步；
//! - `@time` 行渲染工时胶囊；
//! - 每篇笔记独立 `auto_extract_tasks` 开关；
//! - 工具栏一键 `"▶ 为当前笔记开表"`；
//! - 所见即所得模式下支持 Word 风格格式栏、选区悬浮条、`/` 斜杠菜单与块级菜单。

use cpui::{Color, IconName, Sizing, Style, Tone, Ui};
use kejian_notes::{database, RichBlockKind};

use crate::app::KejianApp;
use crate::rich_canvas::{CanvasAction, NOTE_CANVAS_TAG};
use crate::state::{
    build_note_tree_rows_with_meta, collect_note_tags, find_backlinks_and_mentions,
    parse_note_preview_lines, valid_move_targets_for_ui, NoteEditorMode, NotePreviewLine,
    NoteTreeInlineOp, NotesSidebarMode, ParsedQuery,
};
use crate::theme::{card_style, divider_h, empty_state, inner_card_style};

enum ToolbarOp {
    TurnBlock(RichBlockKind),
    InsertTable,
    InsertOrAddColumn,
    GridAddColumn,
    GridDeleteColumn,
    GridPrevColumn,
    GridNextColumn,
    GridEqualize,
    GridSetCols(usize),
    ExitContainer,
    InsertDatabase,
    InsertEquation,
    InsertInlineEquation,
    InsertImage,
    InsertTimeEntry,
    ToggleBold,
    ToggleItalic,
    ToggleUnderline,
    ToggleStrike,
    ToggleCode,
    FormatBrush,
    Indent,
    Outdent,
    Undo,
    Redo,
    TableAddRow,
    TableDelRow,
    TableAddCol,
    TableDelCol,
}

fn toolbar_btn(ui: &mut Ui<'_>, label: &str, active: bool) -> bool {
    let btn = ui.button(label);
    if active {
        btn.primary().small().clicked()
    } else {
        btn.ghost().small().clicked()
    }
}

fn toolbar_btn_tip(ui: &mut Ui<'_>, label: &str, tip: &str, active: bool) -> bool {
    let btn = ui.button(label).tooltip(tip);
    if active {
        btn.primary().small().clicked()
    } else {
        btn.ghost().small().clicked()
    }
}

/// 左侧文件夹树形边栏（仅在切换至「笔记」视图时显示）。
pub fn render_left_sidebar(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let surface = t.surface;
    let border = t.border;
    let accent = t.accent;
    let muted_fg = t.muted_foreground;
    let radius_sm = t.radius_sm;
    let selected_bg = t.accent.alpha(if app.settings.dark_mode { 0.22 } else { 0.11 });
    let folder_selected_bg = t.muted;
    let sidebar_mode = app.notes_sidebar_mode;
    app.ensure_note_index();

    // 搜索防抖（180ms）后异步查库全文命中
    if app.note_search != app.note_search_last_text {
        app.note_search_last_text = app.note_search.clone();
        let trimmed = app.note_search.trim();
        if trimmed.is_empty() {
            app.note_search_debounce_at = None;
            if !app.note_search_hits.is_empty() || !app.note_search_hits_query.is_empty() {
                app.note_search_hits.clear();
                app.note_search_hits_query.clear();
                app.note_search_hits_rev = app.note_search_hits_rev.wrapping_add(1);
            }
        } else if app.has_worker() {
            app.note_search_debounce_at = Some(std::time::Instant::now());
            ui.request_repaint_after(std::time::Duration::from_millis(60));
        }
    } else if let Some(since) = app.note_search_debounce_at
        && app.has_worker()
    {
        let elapsed = since.elapsed();
        if elapsed >= std::time::Duration::from_millis(180) {
            app.note_search_debounce_at = None;
            app.note_search_seq = app.note_search_seq.wrapping_add(1);
            let seq = app.note_search_seq;
            let q = app.note_search.trim().to_string();
            if !q.is_empty() {
                app.send_cmd(crate::bus::WorkerCmd::SearchNoteBodies { query: q, seq });
            }
        } else {
            ui.request_repaint_after(std::time::Duration::from_millis(60));
        }
    }

    let search_meta = if !app.note_search.trim().is_empty() {
        Some(app.ensure_note_search_meta())
    } else {
        None
    };

    let search_hits_opt = if !app.note_search.trim().is_empty()
        && app.note_search_hits_query == app.note_search.trim()
        && !app.note_search_hits.is_empty()
    {
        Some(&app.note_search_hits)
    } else {
        None
    };

    let tree_key = (
        app.notes_rev,
        app.expanded_folders_rev,
        app.note_search.clone(),
        app.note_search_hits_rev,
    );
    if app.note_ui_cache.tree_key != tree_key {
        app.note_ui_cache.tree_rows = std::sync::Arc::new(build_note_tree_rows_with_meta(
            &app.snap.notes,
            &app.expanded_note_folders,
            &app.note_search,
            search_hits_opt,
            search_meta.as_deref().map(Vec::as_slice),
        ));
        app.note_ui_cache.tree_key = tree_key;
    }
    let rows = std::sync::Arc::clone(&app.note_ui_cache.tree_rows);

    let (all_tags, tag_note_indices) = if sidebar_mode == NotesSidebarMode::Tags {
        if app.note_ui_cache.tags_rev != app.notes_rev {
            app.note_ui_cache.all_tags = std::sync::Arc::new(collect_note_tags(&app.snap.notes));
            app.note_ui_cache.tags_rev = app.notes_rev;
        }
        let tn_key = (
            app.notes_rev,
            app.notes_tag_filter.clone(),
            app.note_search.clone(),
            app.note_search_hits_rev,
        );
        if app.note_ui_cache.tag_notes_key != tn_key {
            let pq = ParsedQuery::parse(&app.note_search);
            let mut idxs = Vec::new();
            for (i, n) in app.snap.notes.iter().enumerate() {
                if n.is_folder {
                    continue;
                }
                if let Some(ref tf) = app.notes_tag_filter
                    && !n.tags.iter().any(|t| t == tf)
                {
                    continue;
                }
                if !pq.is_empty() {
                    let hit_db = search_hits_opt.is_some_and(|h| h.contains(&n.id));
                    let hit_local =
                        pq.matches_note(n, search_meta.as_deref().and_then(|m| m.get(i)));
                    if !hit_db && !hit_local {
                        continue;
                    }
                }
                idxs.push(i);
            }
            app.note_ui_cache.tag_note_indices = std::sync::Arc::new(idxs);
            app.note_ui_cache.tag_notes_key = tn_key;
        }
        (
            std::sync::Arc::clone(&app.note_ui_cache.all_tags),
            std::sync::Arc::clone(&app.note_ui_cache.tag_note_indices),
        )
    } else {
        (
            std::sync::Arc::new(Vec::new()),
            std::sync::Arc::new(Vec::new()),
        )
    };

    let total_notes = app.note_ui_cache.non_folder_count;
    let active_target_id = app
        .selected_folder_id
        .filter(|fid| {
            app.note_ui_cache
                .note_by_id
                .get(fid)
                .and_then(|&idx| app.snap.notes.get(idx))
                .is_some_and(|n| n.is_folder)
        })
        .or(app.selected_note_id);
    let active_target_info = active_target_id.and_then(|id| {
        app.note_ui_cache
            .note_by_id
            .get(&id)
            .and_then(|&idx| app.snap.notes.get(idx))
            .map(|n| (n.id, n.title.clone(), n.is_folder, n.parent_note_id))
    });

    let mut toggle_folder: Option<kejian_core::Id> = None;
    let mut select_note_id: Option<kejian_core::Id> = None;
    let mut click_root = false;
    let mut click_daily = false;
    let mut click_new_note = false;
    let mut start_new_folder = false;
    let mut submit_inline = false;
    let mut cancel_inline = false;
    let mut start_rename: Option<(kejian_core::Id, String)> = None;
    let mut delete_target: Option<kejian_core::Id> = None;
    let mut move_target: Option<(kejian_core::Id, Option<kejian_core::Id>)> = None;
    let mut click_tag: Option<String> = None;
    let mut new_note_in: Option<kejian_core::Id> = None;
    let mut new_subfolder_in: Option<kejian_core::Id> = None;
    let mut duplicate_id: Option<kejian_core::Id> = None;
    let mut copy_wikilink: Option<String> = None;
    let mut toggle_pin_id: Option<(kejian_core::Id, bool)> = None;
    let mut toggle_vis_id: Option<(kejian_core::Id, String)> = None;
    let mut timer_note_id: Option<kejian_core::Id> = None;
    let mut expand_all_opt: Option<bool> = None;
    let mut ctx_menu_active = false;

    ui.container(Style::column().w(248).h_fill().bg(surface))
        .children(|ui| {
            // 顶部：目录/标签切换 + 新建按钮
            ui.column().w_fill().p(10).gap(8).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(4)
                    .children(|ui| {
                        ui.segmented(&mut app.notes_sidebar_mode)
                            .small()
                            .children(|g| {
                                g.item(NotesSidebarMode::Tree, "目录");
                                g.item(NotesSidebarMode::Tags, "标签");
                            });
                        ui.row().gap(2).items_center().children(|ui| {
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::FilePlus)
                                .tooltip("在当前目录新建笔记")
                                .clicked()
                            {
                                click_new_note = true;
                            }
                            if ui
                                .button("")
                                .ghost()
                                .small()
                                .icon(IconName::FolderPlus)
                                .tooltip("新建文件夹")
                                .clicked()
                            {
                                start_new_folder = true;
                            }
                        });
                    });

                ui.text_input(&mut app.note_search)
                    .placeholder("搜索笔记或文件夹…")
                    .icon(IconName::Search)
                    .small()
                    .w_fill();

                ui.row().w_fill().gap(4).items_center().children(|ui| {
                    if ui
                        .button("📅 今日日记")
                        .outline()
                        .small()
                        .w_fill()
                        .clicked()
                    {
                        click_daily = true;
                    }
                    ui.badge(format!("{total_notes}"));
                });

                // 内联新建文件夹 / 重命名输入栏
                if let Some(op) = app.note_tree_inline_op.clone() {
                    let placeholder = match op {
                        NoteTreeInlineOp::CreateFolder { .. } => "输入新文件夹名称…",
                        NoteTreeInlineOp::Rename { .. } => "输入新名称…",
                    };
                    ui.container(inner_card_style(&t).p(6).gap(6))
                        .children(|ui| {
                            let inp_resp = ui
                                .text_input(&mut app.note_tree_inline_draft)
                                .placeholder(placeholder)
                                .small()
                                .w_fill()
                                .response();
                            if app.note_tree_inline_focus_req {
                                ui.focus(&inp_resp);
                                app.note_tree_inline_focus_req = false;
                            }
                            if inp_resp.submitted() {
                                submit_inline = true;
                            }
                            ui.row()
                                .w_fill()
                                .justify_end()
                                .gap(4)
                                .children(|ui| {
                                    if ui.button("取消").ghost().small().clicked() {
                                        cancel_inline = true;
                                    }
                                    if ui.button("确认").primary().small().clicked() {
                                        submit_inline = true;
                                    }
                                });
                        });
                }

                // 根目录快捷项
                let root_active = app.selected_folder_id.is_none();
                let mut root_style = Style::row()
                    .w_fill()
                    .px(8)
                    .py(5)
                    .gap(6)
                    .items_center()
                    .rounded(radius_sm);
                if root_active {
                    root_style = root_style.bg(selected_bg);
                }
                let ((), root_resp) = ui.container(root_style).children_with_response(|ui| {
                    ui.icon(IconName::Home)
                        .size(13)
                        .text_color(if root_active { accent } else { muted_fg });
                    ui.text("全部笔记（根目录）")
                        .text_sm()
                        .font_medium()
                        .truncate();
                });
                if root_resp.clicked() {
                    click_root = true;
                }
                ui.context_menu(&root_resp).children(|ui| {
                    ctx_menu_active = true;
                    if ui.menu_item("新建笔记").clicked() {
                        click_root = true;
                        click_new_note = true;
                    }
                    if ui.menu_item("新建文件夹").clicked() {
                        click_root = true;
                        start_new_folder = true;
                    }
                    if ui.menu_item("打开今日日记").clicked() {
                        click_daily = true;
                    }
                    ui.menu_separator();
                    if ui.menu_item("展开全部文件夹").clicked() {
                        expand_all_opt = Some(true);
                    }
                    if ui.menu_item("折叠全部文件夹").clicked() {
                        expand_all_opt = Some(false);
                    }
                });
            });

            divider_h(ui, border);

            // 可滚动内容区：虚拟化目录树 或 标签视图（禁止在 ui.list 外再包 ui.scroll）
            ui.key(("note-sidebar-body", sidebar_mode as u8), |ui| match sidebar_mode {
                NotesSidebarMode::Tree => {
                    if rows.is_empty() {
                        ui.container(Style::column().w_fill().fill().p(12)).children(|ui| {
                            ui.text("未找到匹配的笔记或文件夹").text_sm().muted();
                        });
                    } else {
                        let notes_ref = &app.snap.notes;
                        let note_by_id = &app.note_ui_cache.note_by_id;
                        let sel_note = app.selected_note_id;
                        let sel_folder = app.selected_folder_id;
                        ui.container(Style::column().fill().px(6).py(4)).children(|ui| {
                            ui.list(rows.len())
                                .row_height(28)
                                .fill()
                                .scrollbar_gutter()
                                .row_key(|idx| rows[idx].id)
                                .show(|ui, idx| {
                                    let row = &rows[idx];
                                    let Some(item) = note_by_id
                                        .get(&row.id)
                                        .and_then(|&ni| notes_ref.get(ni))
                                    else {
                                        return;
                                    };
                                    let title = item.title.clone();
                                    let pinned = item.pinned;
                                    let is_note_active = !row.is_folder && sel_note == Some(row.id);
                                    let is_folder_selected =
                                        row.is_folder && sel_folder == Some(row.id);
                                    let pad_l = 6.0 + row.depth as f32 * 14.0;
                                    let fg = if is_note_active { accent } else { muted_fg };

                                    let mut row_style = Style::row()
                                        .w_fill()
                                        .h(28)
                                        .pl(pad_l)
                                        .pr(6)
                                        .gap(4)
                                        .items_center()
                                        .rounded(radius_sm);
                                    if is_note_active {
                                        row_style = row_style.bg(selected_bg);
                                    } else if is_folder_selected {
                                        row_style = row_style.bg(folder_selected_bg);
                                    }
                                    let ((), resp) =
                                        ui.container(row_style).children_with_response(|ui| {
                                            if row.has_children || row.is_folder {
                                                ui.icon(if row.expanded {
                                                    IconName::ChevronDown
                                                } else {
                                                    IconName::ChevronRight
                                                })
                                                .size(12)
                                                .text_color(fg);
                                            } else {
                                                ui.container(Style::row().w(12).h(12))
                                                    .children(|_| {});
                                            }

                                            ui.icon(if row.is_folder {
                                                if row.expanded {
                                                    IconName::FolderOpen
                                                } else {
                                                    IconName::Folder
                                                }
                                            } else {
                                                IconName::FileText
                                            })
                                            .size(14)
                                            .text_color(fg);

                                            let label = if pinned && !row.is_folder {
                                                format!("📌 {title}")
                                            } else {
                                                title.clone()
                                            };
                                            if row.is_folder {
                                                ui.text(label)
                                                    .text_sm()
                                                    .font_semibold()
                                                    .truncate();
                                            } else if is_note_active {
                                                ui.text(label)
                                                    .text_sm()
                                                    .font_medium()
                                                    .text_color(accent)
                                                    .truncate();
                                            } else {
                                                ui.text(label).text_sm().truncate();
                                            }

                                            ui.spacer();
                                            if row.is_folder && row.child_note_count > 0 {
                                                ui.text(format!("{}", row.child_note_count))
                                                    .text_size(11)
                                                    .muted()
                                                    .mono();
                                            }
                                        });

                                    if resp.double_clicked() {
                                        start_rename = Some((row.id, title.clone()));
                                    } else if resp.clicked() {
                                        if row.is_folder {
                                            toggle_folder = Some(row.id);
                                        } else {
                                            select_note_id = Some(row.id);
                                        }
                                    }
                                    let row_parent = item.parent_note_id;
                                    let row_vis = item.visibility.clone();
                                    let row_expanded = row.expanded;
                                    ui.context_menu(&resp).children(|ui| {
                                        ctx_menu_active = true;
                                        if row.is_folder {
                                            if ui.menu_item("在此新建笔记").clicked() {
                                                new_note_in = Some(row.id);
                                            }
                                            if ui.menu_item("新建子文件夹").clicked() {
                                                new_subfolder_in = Some(row.id);
                                            }
                                            if ui
                                                .menu_item(if row_expanded { "折叠" } else { "展开" })
                                                .clicked()
                                            {
                                                toggle_folder = Some(row.id);
                                            }
                                            ui.menu_separator();
                                            if ui.menu_item("重命名").clicked() {
                                                start_rename = Some((row.id, title.clone()));
                                            }
                                            if row_parent.is_some()
                                                && ui.menu_item("移至根目录").clicked()
                                            {
                                                move_target = Some((row.id, None));
                                            }
                                            ui.menu_separator();
                                            if ui.menu_item("删除文件夹").danger().clicked() {
                                                delete_target = Some(row.id);
                                            }
                                        } else {
                                            if ui.menu_item("打开笔记").clicked() {
                                                select_note_id = Some(row.id);
                                            }
                                            if ui.menu_item("重命名").clicked() {
                                                start_rename = Some((row.id, title.clone()));
                                            }
                                            if ui.menu_item("复制副本").clicked() {
                                                duplicate_id = Some(row.id);
                                            }
                                            if ui
                                                .menu_item(format!("复制双链 [[{title}]]"))
                                                .clicked()
                                            {
                                                copy_wikilink = Some(title.clone());
                                            }
                                            if ui
                                                .menu_item(if pinned { "取消置顶" } else { "置顶" })
                                                .clicked()
                                            {
                                                toggle_pin_id = Some((row.id, !pinned));
                                            }
                                            let next_vis = if row_vis == "org" {
                                                "private"
                                            } else {
                                                "org"
                                            };
                                            let vis_lbl = if row_vis == "org" {
                                                "设为私密"
                                            } else {
                                                "设为组织可见"
                                            };
                                            if ui.menu_item(vis_lbl).clicked() {
                                                toggle_vis_id =
                                                    Some((row.id, next_vis.to_string()));
                                            }
                                            if ui.menu_item("为此笔记开表").clicked() {
                                                timer_note_id = Some(row.id);
                                            }
                                            if row_parent.is_some()
                                                && ui.menu_item("移至根目录").clicked()
                                            {
                                                move_target = Some((row.id, None));
                                            }
                                            ui.menu_separator();
                                            if ui.menu_item("删除笔记").danger().clicked() {
                                                delete_target = Some(row.id);
                                            }
                                        }
                                    });
                                });
                        });
                    }
                }
                NotesSidebarMode::Tags => {
                    ui.column().fill().p(8).gap(8).children(|ui| {
                        if all_tags.is_empty() {
                            ui.text("暂无标签，可在右侧文档元信息中添加").text_sm().muted();
                        } else {
                            let tag_chip_slice = &all_tags[..all_tags.len().min(100)];
                            let mut render_chips = |ui: &mut Ui<'_>| {
                                ui.flow().w_fill().gap(4).children(|ui| {
                                    for (tg, cnt) in tag_chip_slice {
                                        let active =
                                            app.notes_tag_filter.as_deref() == Some(tg.as_str());
                                        ui.key(format!("tg-{tg}"), |ui| {
                                            let btn = ui.button(format!("#{tg} ({cnt})"));
                                            let clicked = if active {
                                                btn.primary().small().clicked()
                                            } else {
                                                btn.outline().small().clicked()
                                            };
                                            if clicked {
                                                click_tag = Some(tg.clone());
                                            }
                                        });
                                    }
                                });
                                if all_tags.len() > 100 {
                                    ui.text(format!(
                                        "仅展示前 100 个常用标签（共 {} 个）",
                                        all_tags.len()
                                    ))
                                    .text_size(11)
                                    .muted();
                                }
                            };
                            if all_tags.len() > 12 {
                                ui.scroll().w_fill().h(140).children(render_chips);
                            } else {
                                render_chips(ui);
                            }
                            divider_h(ui, border);
                            let notes_ref = &app.snap.notes;
                            let sel_note = app.selected_note_id;
                            ui.list(tag_note_indices.len())
                                .row_height(28)
                                .fill()
                                .scrollbar_gutter()
                                .row_key(|i| notes_ref[tag_note_indices[i]].id)
                                .show(|ui, i| {
                                    let n = &notes_ref[tag_note_indices[i]];
                                    let is_sel = sel_note == Some(n.id);
                                    let mut st = Style::row()
                                        .w_fill()
                                        .h(28)
                                        .px(8)
                                        .gap(6)
                                        .items_center()
                                        .rounded(radius_sm);
                                    if is_sel {
                                        st = st.bg(selected_bg);
                                    }
                                    let ((), r) = ui.container(st).children_with_response(|ui| {
                                        ui.icon(IconName::FileText)
                                            .size(13)
                                            .text_color(if is_sel { accent } else { muted_fg });
                                        ui.text(&n.title).text_sm().truncate();
                                    });
                                    if r.clicked() {
                                        select_note_id = Some(n.id);
                                    }
                                });
                        }
                    });
                }
            });

            // 底部当前选中项管理栏（重命名 / 删除 / 移至）
            if let Some((tid, ttitle, is_folder, cur_parent)) = active_target_info {
                divider_h(ui, border);
                let move_key = (app.notes_rev, Some(tid), cur_parent);
                if app.note_ui_cache.move_targets_key != move_key {
                    app.note_ui_cache.move_targets = std::sync::Arc::new(
                        valid_move_targets_for_ui(&app.snap.notes, tid, cur_parent),
                    );
                    app.note_ui_cache.move_targets_key = move_key;
                }
                let move_opts = std::sync::Arc::clone(&app.note_ui_cache.move_targets);
                let cur_parent_key = cur_parent.map(|id| id.to_string()).unwrap_or_default();
                let mut chosen_parent_key = cur_parent_key.clone();

                ui.column().w_fill().p(8).gap(6).children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(4)
                        .children(|ui| {
                            ui.row().gap(4).items_center().children(|ui| {
                                ui.icon(if is_folder {
                                    IconName::Folder
                                } else {
                                    IconName::FileText
                                })
                                .size(12)
                                .text_color(muted_fg);
                                ui.text(&ttitle).text_size(11).muted().truncate();
                            });
                            ui.row().gap(2).items_center().children(|ui| {
                                if ui
                                    .button("")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Edit)
                                    .tooltip("重命名")
                                    .clicked()
                                {
                                    start_rename = Some((tid, ttitle.clone()));
                                }
                                if ui
                                    .button("")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Trash)
                                    .tooltip("删除（子项自动上移）")
                                    .clicked()
                                {
                                    delete_target = Some(tid);
                                }
                            });
                        });

                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text("移至").text_size(11).muted();
                        ui.select(&mut chosen_parent_key, &move_opts)
                            .small()
                            .w_fill();
                    });
                });

                if chosen_parent_key != cur_parent_key {
                    let parsed = if chosen_parent_key.is_empty() {
                        None
                    } else {
                        uuid::Uuid::parse_str(&chosen_parent_key).ok()
                    };
                    if chosen_parent_key.is_empty() || parsed.is_some() {
                        move_target = Some((tid, parsed));
                    }
                }
            }
        });

    app.context_menu_open_this_frame |= ctx_menu_active;

    if click_root {
        app.selected_folder_id = None;
    }
    if click_daily {
        app.open_or_create_daily_note();
    }
    if let Some(exp) = expand_all_opt {
        app.expand_all_note_folders(exp);
    }
    if let Some(tg) = click_tag {
        if app.notes_tag_filter.as_deref() == Some(tg.as_str()) {
            app.notes_tag_filter = None;
        } else {
            app.notes_tag_filter = Some(tg);
        }
    }
    if let Some(fid) = toggle_folder {
        app.toggle_note_folder(fid);
    }
    if let Some(nid) = select_note_id {
        app.select_note(nid);
        ui.request_repaint();
    }
    if let Some(pid) = new_note_in {
        app.create_note_in_folder(Some(pid));
    } else if click_new_note {
        app.create_note_in_folder(app.selected_folder_id);
    }
    if let Some(pid) = new_subfolder_in {
        app.note_tree_inline_op = Some(NoteTreeInlineOp::CreateFolder {
            parent_id: Some(pid),
        });
        app.note_tree_inline_draft.clear();
        app.note_tree_inline_focus_req = true;
    } else if start_new_folder {
        app.note_tree_inline_op = Some(NoteTreeInlineOp::CreateFolder {
            parent_id: app.selected_folder_id,
        });
        app.note_tree_inline_draft.clear();
        app.note_tree_inline_focus_req = true;
    }
    if let Some((tid, cur_title)) = start_rename {
        app.note_tree_inline_op = Some(NoteTreeInlineOp::Rename { target_id: tid });
        app.note_tree_inline_draft = cur_title;
        app.note_tree_inline_focus_req = true;
    }
    if let Some(did) = duplicate_id {
        app.duplicate_note(did);
    }
    if let Some(wl) = copy_wikilink {
        app.copy_to_clipboard(&format!("[[{wl}]]"), "已复制双链引用");
    }
    if let Some((nid, pin)) = toggle_pin_id {
        app.update_note_meta(nid, Some(pin), None, None);
    }
    if let Some((nid, vis)) = toggle_vis_id {
        app.update_note_meta(nid, None, None, Some(vis));
    }
    if let Some(nid) = timer_note_id
        && let Some(nv) = app.snap.notes.iter().find(|n| n.id == nid).cloned()
    {
        app.start_note_timer(&nv);
    }
    if cancel_inline {
        app.note_tree_inline_op = None;
        app.note_tree_inline_draft.clear();
    }
    if submit_inline && let Some(op) = app.note_tree_inline_op.take() {
        let draft = std::mem::take(&mut app.note_tree_inline_draft);
        match op {
            NoteTreeInlineOp::CreateFolder { parent_id } => app.create_folder_in(parent_id, &draft),
            NoteTreeInlineOp::Rename { target_id } => app.rename_note_or_folder(target_id, &draft),
        }
    }
    if let Some((tid, new_parent)) = move_target {
        app.move_note_or_folder(tid, new_parent);
    }
    if let Some(tid) = delete_target {
        app.delete_note_or_folder(tid);
    }
}

pub fn render_main(
    app: &mut KejianApp,
    ui: &mut Ui<'_>,
    layout: crate::state::AdaptiveLayout,
) {
    let t = ui.theme();
    let dark = app.settings.dark_mode;
    let border = t.border;
    let accent = t.accent;
    let success = t.success;
    let radius_sm = t.radius_sm;

    let mut toggle_sidebar = false;
    let mut go_back = false;
    let mut go_forward = false;
    let mut toggle_focus = false;
    let mut toggle_read_only = false;
    let mut toggle_style_picker = false;
    let mut pending_icon: Option<Option<&'static str>> = None;
    let mut pending_cover: Option<Option<&'static str>> = None;
    let mut apply_db_cell = false;
    let mut delete_db_row = false;
    let mut cancel_db_cell = false;
    let mut close_inspector = false;
    let mut add_db_col = false;
    let mut set_new_col_type: Option<&'static str> = None;
    let mut load_formula_expr: Option<String> = None;
    let mut update_formula_col: Option<(u64, String)> = None;
    let mut toggle_find = false;
    let mut close_find = false;
    let mut toggle_replace = false;
    let mut do_replace_one = false;
    let mut do_replace_all = false;
    let mut step_find: i32 = 0;

    let is_loading_active =
        app.loading_note_id.is_some() && app.loading_note_id == app.selected_note_id;
    app.note_canvas.read_only = app.note_read_only || is_loading_active;
    let mut select_tab_id: Option<kejian_core::Id> = None;
    let mut close_tab_id: Option<kejian_core::Id> = None;
    let mut close_other_tabs_id: Option<kejian_core::Id> = None;
    let mut close_right_tabs_id: Option<kejian_core::Id> = None;
    let mut start_inline_rename: Option<(kejian_core::Id, crate::app::NoteRenameSource, String)> =
        None;
    let mut commit_inline_rename: Option<kejian_core::Id> = None;
    let mut cancel_inline_rename = false;
    let mut tab_duplicate_id: Option<kejian_core::Id> = None;
    let mut tab_delete_id: Option<kejian_core::Id> = None;
    let mut tab_copy_wl: Option<String> = None;
    let mut tab_toggle_pin: Option<(kejian_core::Id, bool)> = None;
    let mut tab_timer_id: Option<kejian_core::Id> = None;
    let mut ctx_menu_active = false;
    let mut click_save = false;
    let mut click_timer_note = false;
    let mut toggle_auto_extract: Option<bool> = None;
    let mut switch_mode: Option<NoteEditorMode> = None;
    let mut start_directive_timer: Option<(String, Option<String>)> = None;
    let mut toggle_directive_done: Option<(usize, bool)> = None;
    let mut toolbar_op: Option<ToolbarOp> = None;
    let mut canvas_actions: Vec<CanvasAction> = Vec::new();
    let mut active_canvas_vp_h = 432.0f32;
    let mut active_vis_range = (0.0f32, 432.0f32);

    app.ensure_note_index();
    // 仅在笔记集合修订号变化时构建共享双链候选 Arc（零拷贝传入 canvas，预计算小写标题）
    if app.note_ui_cache.wl_rev != app.notes_rev {
        let wl_candidates: Vec<(kejian_core::Id, String, String)> = app
            .snap
            .notes
            .iter()
            .filter(|n| !n.is_folder)
            .map(|n| {
                let lower = n.title.to_lowercase();
                (n.id, n.title.clone(), lower)
            })
            .collect();
        let shared = std::sync::Arc::new(wl_candidates);
        app.note_ui_cache.wl_candidates = std::sync::Arc::clone(&shared);
        app.note_canvas
            .set_wikilink_candidates_shared(app.notes_rev, shared);
        app.note_ui_cache.wl_rev = app.notes_rev;
    }

    // 保证尽可能选中一篇非文件夹笔记
    let selected_valid = app.selected_note_id.is_some_and(|id| {
        app.note_ui_cache
            .note_by_id
            .get(&id)
            .and_then(|&idx| app.snap.notes.get(idx))
            .is_some_and(|n| !n.is_folder)
    });
    if !selected_valid && let Some(first) = app.snap.notes.iter().find(|n| !n.is_folder) {
        app.select_note(first.id);
    }

    let active_note = app.selected_note_id.and_then(|id| {
        app.note_ui_cache
            .note_by_id
            .get(&id)
            .and_then(|&idx| app.snap.notes.get(idx))
            .filter(|n| !n.is_folder)
            .map(|n| {
                let mut cloned = n.clone();
                cloned.body = String::new();
                cloned
            })
    });
    let active_breadcrumb = active_note.as_ref().map(|n| {
        let mut parts = vec![n.title.clone()];
        let mut cur = n.parent_note_id;
        let mut steps = 0usize;
        while let Some(pid) = cur {
            if steps > 16 {
                break;
            }
            let Some(anc) = app
                .note_ui_cache
                .note_by_id
                .get(&pid)
                .and_then(|&idx| app.snap.notes.get(idx))
            else {
                break;
            };
            parts.push(anc.title.clone());
            cur = anc.parent_note_id;
            steps += 1;
        }
        parts.reverse();
        parts.join(" / ")
    });

    let editor_mode = app.note_editor_mode;
    let active_block = app.note_canvas.session.active_block_kind();
    let active_marks = app.note_canvas.session.active_marks();
    let has_brush = app.note_canvas.session.has_brush();
    let in_table = app.note_canvas.session.in_table();
    let grid_ctx = app.note_canvas.session.active_grid_info();
    let canvas_dirty = app.note_canvas.dirty;
    let sidebar_open = app.notes_sidebar_open;
    let can_back = app.can_nav_back();
    let can_fwd = app.can_nav_forward();
    let focus_mode = app.note_focus_mode;
    let read_only = app.note_read_only;
    let doc_icon = app.note_canvas.session.doc_icon().map(str::to_string);
    let doc_cover = app.note_canvas.session.doc_cover().map(str::to_string);
    let stats_key = (app.selected_note_id, app.note_canvas.session.revision());
    if app.note_ui_cache.stats_key != stats_key {
        app.note_ui_cache.stats = app.note_canvas.session.stats();
        app.note_ui_cache.stats_key = stats_key;
    }
    let doc_stats = app.note_ui_cache.stats.clone();
    let open_tabs: Vec<(kejian_core::Id, String, bool)> = app
        .open_note_tabs
        .iter()
        .filter_map(|id| {
            app.note_ui_cache
                .note_by_id
                .get(id)
                .and_then(|&idx| app.snap.notes.get(idx))
                .filter(|n| !n.is_folder)
                .map(|n| (n.id, n.title.clone(), n.pinned))
        })
        .collect();
    let find_matches: Vec<(kejian_notes::fdl_core::model::BlockId, usize, usize)> =
        if app.note_find_open && !app.note_find_query.trim().is_empty() {
            let q = app.note_find_query.clone();
            app.note_canvas.cached_find_matches(&q).to_vec()
        } else {
            Vec::new()
        };

    ui.column().w_fill().gap(8).children(|ui| {
        // 已打开文档页签栏（Chrome 风格单行固定宽：仅展示最近打开项，超出收入右侧 +N 下拉菜单）
        if !open_tabs.is_empty() {
            let (max_vis, tab_w) = crate::state::compute_note_tab_layout(
                layout.center_content_width(),
                open_tabs.len(),
            );
            app.note_tabs_visible_cap = max_vis;
            let selected_pos = app
                .selected_note_id
                .and_then(|sid| open_tabs.iter().position(|(id, _, _)| *id == sid));
            let (visible_indices, hidden_indices) =
                crate::state::slice_visible_note_tabs(open_tabs.len(), selected_pos, max_vis);
            let strip_bg = t.muted.alpha(if dark { 0.42 } else { 0.65 });
            let active_border = accent.alpha(if dark { 0.65 } else { 0.5 });
            let hover_tab_bg = t.surface.alpha(if dark { 0.45 } else { 0.72 });
            let tab_fg_inactive = t.foreground.alpha(0.82);
            let close_hover_bg = t.muted;

            ui.container(
                Style::row()
                    .w_fill()
                    .h(34)
                    .px(4)
                    .py(3)
                    .gap(4)
                    .items_center()
                    .bg(strip_bg)
                    .border(1, border)
                    .rounded(t.radius)
                    .overflow_hidden(),
            )
            .children(|ui| {
                for (vis_i, &orig_pos) in visible_indices.iter().enumerate() {
                    let (tid, ref ttitle, tpinned) = open_tabs[orig_pos];
                    let is_act = app.selected_note_id == Some(tid);
                    let prev_is_act = vis_i > 0
                        && app.selected_note_id == Some(open_tabs[visible_indices[vis_i - 1]].0);
                    let dirty_dot = if is_act && canvas_dirty { " •" } else { "" };
                    let is_renaming_tab = !read_only
                        && app.renaming_note_inline
                            == Some((tid, crate::app::NoteRenameSource::Tab));
                    let has_right_tabs = orig_pos + 1 < open_tabs.len();

                    ui.key(format!("tab-{tid}"), |ui| {
                        ui.row().gap(0).items_center().children(|ui| {
                            if vis_i > 0 && !is_act && !prev_is_act {
                                ui.container(
                                    Style::row().w(1).h(14).bg(border).mr(2),
                                )
                                .children(|_| {});
                            }
                            if is_renaming_tab {
                                let inp_resp = ui
                                    .text_input(&mut app.renaming_note_draft)
                                    .small()
                                    .w(tab_w)
                                    .response();
                                if app.renaming_note_focus_req {
                                    ui.focus(&inp_resp);
                                    app.renaming_note_focus_req = false;
                                }
                                if ui.key_pressed(cpui::Key::Escape) {
                                    cancel_inline_rename = true;
                                } else if inp_resp.submitted() || inp_resp.lost_focus() {
                                    commit_inline_rename = Some(tid);
                                }
                            } else {
                                let label = format!(
                                    "{}{}{}",
                                    if tpinned { "📌 " } else { "" },
                                    ttitle,
                                    dirty_dot
                                );
                                let mut tab_style = Style::row()
                                    .w(tab_w)
                                    .h(28)
                                    .pl(10)
                                    .pr(5)
                                    .gap(4)
                                    .items_center()
                                    .rounded(radius_sm)
                                    .overflow_hidden();
                                let mut close_clicked = false;
                                let mut close_hovered = false;
                                let tab_box = if is_act {
                                    tab_style = tab_style
                                        .bg(t.surface)
                                        .border(1, active_border);
                                    ui.container(tab_style)
                                } else {
                                    ui.container(tab_style).hover(|s| s.bg(hover_tab_bg))
                                };
                                let ((), tab_resp) = tab_box.children_with_response(|ui| {
                                    let txt = ui.text(label).text_sm().w_fill().truncate();
                                    if is_act {
                                        txt.font_semibold().text_color(accent);
                                    } else {
                                        txt.text_color(tab_fg_inactive);
                                    }
                                    if open_tabs.len() > 1 {
                                        let ((), close_resp) = ui
                                            .container(
                                                Style::row()
                                                    .w(18)
                                                    .h(18)
                                                    .rounded(4)
                                                    .center(),
                                            )
                                            .hover(|s| s.bg(close_hover_bg))
                                            .children_with_response(|ui| {
                                                ui.text("×").text_size(12).muted();
                                            });
                                        ui.tooltip(&close_resp, "关闭页签");
                                        close_hovered = close_resp.hovered();
                                        if close_resp.clicked() {
                                            close_clicked = true;
                                        }
                                    }
                                });
                                if tab_resp.hovered() || close_hovered {
                                    ui.set_cursor(cpui::CursorIcon::Pointer);
                                }
                                if !close_hovered {
                                    ui.tooltip(
                                        &tab_resp,
                                        format!("{ttitle}\n单击切换 · 双击重命名 · 右键更多操作"),
                                    );
                                }
                                if close_clicked {
                                    close_tab_id = Some(tid);
                                } else if !read_only && tab_resp.double_clicked() {
                                    start_inline_rename = Some((
                                        tid,
                                        crate::app::NoteRenameSource::Tab,
                                        ttitle.clone(),
                                    ));
                                } else if tab_resp.clicked() {
                                    select_tab_id = Some(tid);
                                }
                                ui.context_menu(&tab_resp).children(|ui| {
                                    ctx_menu_active = true;
                                    if ui.menu_item("重命名").disabled(read_only).clicked() {
                                        start_inline_rename = Some((
                                            tid,
                                            crate::app::NoteRenameSource::Tab,
                                            ttitle.clone(),
                                        ));
                                    }
                                    if ui.menu_item("复制副本").disabled(read_only).clicked() {
                                        tab_duplicate_id = Some(tid);
                                    }
                                    let short_wl =
                                        crate::state::truncate_chars_ellipsis(ttitle, 18);
                                    if ui
                                        .menu_item(format!("复制双链 [[{short_wl}]]"))
                                        .clicked()
                                    {
                                        tab_copy_wl = Some(ttitle.clone());
                                    }
                                    if ui
                                        .menu_item(if tpinned { "取消置顶" } else { "置顶" })
                                        .clicked()
                                    {
                                        tab_toggle_pin = Some((tid, !tpinned));
                                    }
                                    if ui.menu_item("为此笔记开表").clicked() {
                                        tab_timer_id = Some(tid);
                                    }
                                    ui.menu_separator();
                                    if open_tabs.len() > 1
                                        && ui.menu_item("关闭当前页签").clicked()
                                    {
                                        close_tab_id = Some(tid);
                                    }
                                    if open_tabs.len() > 1
                                        && ui.menu_item("关闭其他页签").clicked()
                                    {
                                        close_other_tabs_id = Some(tid);
                                    }
                                    if has_right_tabs && ui.menu_item("关闭右侧页签").clicked()
                                    {
                                        close_right_tabs_id = Some(tid);
                                    }
                                    ui.menu_separator();
                                    if ui
                                        .menu_item("删除笔记")
                                        .danger()
                                        .disabled(read_only)
                                        .clicked()
                                    {
                                        tab_delete_id = Some(tid);
                                    }
                                });
                            }
                        });
                    });
                }

                if !hidden_indices.is_empty() {
                    ui.spacer();
                    let more_resp = ui
                        .button(format!("+{} ▾", hidden_indices.len()))
                        .outline()
                        .small()
                        .tooltip(format!(
                            "还有 {} 个较早打开的页签（共 {} 个）",
                            hidden_indices.len(),
                            open_tabs.len()
                        ))
                        .response();
                    ui.dropdown_menu(&more_resp)
                        .align(cpui::Align::End)
                        .children(|ui| {
                            ctx_menu_active = true;
                            for &hidx in &hidden_indices {
                                let (htid, ref htitle, hpinned) = open_tabs[hidx];
                                ui.key(("more-tab", htid), |ui| {
                                    let short =
                                        crate::state::truncate_chars_ellipsis(htitle, 26);
                                    let label = if hpinned {
                                        format!("📌 {short}")
                                    } else {
                                        short
                                    };
                                    if ui.menu_item(label).clicked() {
                                        select_tab_id = Some(htid);
                                    }
                                });
                            }
                            ui.menu_separator();
                            if let Some(cur_id) = app.selected_note_id
                                && ui.menu_item("仅保留当前页签").clicked()
                            {
                                close_other_tabs_id = Some(cur_id);
                            }
                        });
                }
            });
        }

        // 顶部工具栏（左侧边栏切换 + 面包屑标题 + 模式切换 + D13 动作）
        ui.container(card_style(&t).p(11).gap(8)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        if ui
                            .button("")
                            .outline()
                            .small()
                            .icon(if sidebar_open {
                                IconName::CollapseLeft
                            } else {
                                IconName::CollapseRight
                            })
                            .tooltip(if sidebar_open {
                                "收起左侧目录"
                            } else {
                                "展开左侧目录"
                            })
                            .clicked()
                        {
                            toggle_sidebar = true;
                        }
                        if ui
                            .button("←")
                            .ghost()
                            .small()
                            .disabled(!can_back)
                            .tooltip("后退到上一篇文档 (Cmd+[)")
                            .clicked()
                        {
                            go_back = true;
                        }
                        if ui
                            .button("→")
                            .ghost()
                            .small()
                            .disabled(!can_fwd)
                            .tooltip("前进到下一篇文档 (Cmd+])")
                            .clicked()
                        {
                            go_forward = true;
                        }
                        if let Some(ref crumb) = active_breadcrumb {
                            if !read_only
                                && let Some(ref note) = active_note
                                && app.renaming_note_inline
                                    == Some((note.id, crate::app::NoteRenameSource::Breadcrumb))
                            {
                                let inp_resp = ui
                                    .text_input(&mut app.renaming_note_draft)
                                    .small()
                                    .w(200)
                                    .response();
                                if app.renaming_note_focus_req {
                                    ui.focus(&inp_resp);
                                    app.renaming_note_focus_req = false;
                                }
                                if ui.key_pressed(cpui::Key::Escape) {
                                    cancel_inline_rename = true;
                                } else if inp_resp.submitted() || inp_resp.lost_focus() {
                                    commit_inline_rename = Some(note.id);
                                }
                            } else {
                                let display_crumb = match doc_icon.as_deref() {
                                    Some(ic) if !ic.is_empty() => format!("{ic} {crumb}"),
                                    _ => crumb.clone(),
                                };
                                let ((), crumb_resp) = ui
                                    .container(Style::row().items_center().px(4).py(2).rounded(radius_sm))
                                    .children_with_response(|ui| {
                                        ui.text(display_crumb)
                                            .text_sm()
                                            .font_semibold()
                                            .truncate()
                                            .tooltip("双击重命名 · 右键快捷操作");
                                    });
                                if let Some(ref note) = active_note {
                                    if !read_only && crumb_resp.double_clicked() {
                                        start_inline_rename = Some((
                                            note.id,
                                            crate::app::NoteRenameSource::Breadcrumb,
                                            note.title.clone(),
                                        ));
                                    }
                                    let n_id = note.id;
                                    let n_title = note.title.clone();
                                    ui.context_menu(&crumb_resp).children(|ui| {
                                        ctx_menu_active = true;
                                        if ui
                                            .menu_item("重命名笔记")
                                            .disabled(read_only)
                                            .clicked()
                                        {
                                            start_inline_rename = Some((
                                                n_id,
                                                crate::app::NoteRenameSource::Breadcrumb,
                                                n_title.clone(),
                                            ));
                                        }
                                        if ui
                                            .menu_item("复制副本")
                                            .disabled(read_only)
                                            .clicked()
                                        {
                                            tab_duplicate_id = Some(n_id);
                                        }
                                        if ui
                                            .menu_item(format!("复制双链 [[{n_title}]]"))
                                            .clicked()
                                        {
                                            tab_copy_wl = Some(n_title.clone());
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item("设置图标与封面")
                                            .disabled(read_only)
                                            .clicked()
                                        {
                                            toggle_style_picker = true;
                                        }
                                        if ui.menu_item("切换专注模式").clicked() {
                                            toggle_focus = true;
                                        }
                                        if ui
                                            .menu_item(if read_only { "切回编辑模式" } else { "切换只读模式" })
                                            .clicked()
                                        {
                                            toggle_read_only = true;
                                        }
                                    });
                                }
                            }
                        } else {
                            ui.text("笔记工作区").text_sm().font_semibold();
                        }
                    });
                    ui.row().gap(4).items_center().children(|ui| {
                        if !read_only {
                            let style_btn = ui.button("外观");
                            if if app.show_page_style_picker {
                                style_btn.primary().small().tooltip("收起页面图标与封面设置").clicked()
                            } else {
                                style_btn.ghost().small().tooltip("设置页面图标与封面").clicked()
                            } {
                                toggle_style_picker = true;
                            }
                        }
                        let focus_btn = ui.button("专注");
                        if if focus_mode {
                            focus_btn.primary().small().tooltip("退出专注模式 (Cmd+.)").clicked()
                        } else {
                            focus_btn.ghost().small().tooltip("专注写作 (Cmd+.)").clicked()
                        } {
                            toggle_focus = true;
                        }
                        let ro_btn = ui.button(if read_only { "编辑" } else { "阅读" });
                        if if read_only {
                            ro_btn.primary().small().tooltip("切回编辑模式").clicked()
                        } else {
                            ro_btn.ghost().small().tooltip("切换只读阅读模式").clicked()
                        } {
                            toggle_read_only = true;
                        }
                        let wysiwyg_btn = ui.button("所见即所得");
                        if if editor_mode == NoteEditorMode::Wysiwyg {
                            wysiwyg_btn.primary().small().clicked()
                        } else {
                            wysiwyg_btn.outline().small().clicked()
                        } {
                            switch_mode = Some(NoteEditorMode::Wysiwyg);
                        }
                        let split_btn = ui.button("源码双栏");
                        if if editor_mode == NoteEditorMode::SourceSplit {
                            split_btn.primary().small().clicked()
                        } else {
                            split_btn.outline().small().clicked()
                        } {
                            switch_mode = Some(NoteEditorMode::SourceSplit);
                        }
                    });
                });

            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        if let Some(ref note) = active_note {
                            let mut auto_ext = note.auto_extract_tasks;
                            if ui
                                .switch(&mut auto_ext, "自动提取任务")
                                .tooltip("保存时自动提取 - [ ] 待办与 - @time 工时行")
                                .changed()
                            {
                                toggle_auto_extract = Some(auto_ext);
                            }
                            if canvas_dirty {
                                ui.badge("未保存").tone(Tone::Warning);
                            } else {
                                ui.text(
                                    app.note_autosave_status
                                        .as_deref()
                                        .unwrap_or("已保存"),
                                )
                                .text_sm()
                                .muted();
                            }
                        }
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        if ui.button("▶ 开表").primary().small().clicked() {
                            click_timer_note = true;
                        }
                        if ui
                            .button("保存")
                            .outline()
                            .small()
                            .icon(IconName::Save)
                            .clicked()
                        {
                            click_save = true;
                        }
                    });
                });
        });

        // Notion 风格页面封面横幅与图标/封面选择器
        if let Some(ref cover_src) = doc_cover {
            let (cover_bg, cover_name) = match cover_src.as_str() {
                "gradient:ocean" => (Color::hex(0x2563EB).alpha(if dark { 0.36 } else { 0.22 }), "海蓝封面"),
                "gradient:sunset" => (Color::hex(0xEA580C).alpha(if dark { 0.36 } else { 0.20 }), "落日封面"),
                "gradient:forest" => (Color::hex(0x059669).alpha(if dark { 0.36 } else { 0.20 }), "森绿封面"),
                "gradient:lavender" => (Color::hex(0x7C3AED).alpha(if dark { 0.36 } else { 0.20 }), "薰衣草封面"),
                _ => (Color::hex(0x475569).alpha(if dark { 0.40 } else { 0.22 }), "石板封面"),
            };
            ui.container(
                Style::row()
                    .w_fill()
                    .h(42)
                    .px(14)
                    .rounded(radius_sm)
                    .bg(cover_bg)
                    .items_center()
                    .justify_between(),
            )
            .children(|ui| {
                let heading = match doc_icon.as_deref() {
                    Some(ic) if !ic.is_empty() => format!("{ic}  {cover_name}"),
                    _ => cover_name.to_string(),
                };
                ui.text(heading).text_sm().font_semibold();
                if !read_only && ui.button("移除封面").ghost().small().clicked() {
                    pending_cover = Some(None);
                }
            });
        }
        if app.show_page_style_picker && !read_only {
            ui.container(card_style(&t).p(8).gap(6)).children(|ui| {
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    ui.text("图标").text_size(11).muted();
                    for ic in ["📝", "📌", "📊", "🚀", "💡", "🧠", "📅"] {
                        let is_act = doc_icon.as_deref() == Some(ic);
                        ui.key(format!("ic-{ic}"), |ui| {
                            if toolbar_btn(ui, ic, is_act) {
                                pending_icon = Some(Some(ic));
                            }
                        });
                    }
                    if ui.button("清除图标").ghost().small().clicked() {
                        pending_icon = Some(None);
                    }
                });
                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                    ui.text("封面").text_size(11).muted();
                    for (label, val) in [
                        ("海蓝", "gradient:ocean"),
                        ("落日", "gradient:sunset"),
                        ("森绿", "gradient:forest"),
                        ("薰衣草", "gradient:lavender"),
                        ("石板", "gradient:slate"),
                    ] {
                        let is_act = doc_cover.as_deref() == Some(val);
                        ui.key(format!("cv-{val}"), |ui| {
                            if toolbar_btn(ui, label, is_act) {
                                pending_cover = Some(Some(val));
                            }
                        });
                    }
                    if ui.button("无封面").ghost().small().clicked() {
                        pending_cover = Some(None);
                    }
                });
            });
        }

        // 主编辑区：所见即所得 / Markdown 源码双栏
        if let Some(ref note) = active_note {
            match editor_mode {
                NoteEditorMode::Wysiwyg => {
                    // Word 风格紧凑格式工具栏（只读模式下收敛为说明条 + 查找按钮，避免点击无效）
                    ui.container(card_style(&t).p(6).gap(4)).children(|ui| {
                        if read_only {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .gap(8)
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.badge("只读阅读模式").tone(Tone::Neutral);
                                        ui.text("点击右上角「编辑」可修改文档内容")
                                            .text_sm()
                                            .muted();
                                    });
                                    if toolbar_btn_tip(
                                        ui,
                                        "查找",
                                        "文内查找 (Ctrl/Cmd+F)",
                                        app.note_find_open,
                                    ) {
                                        toggle_find = true;
                                    }
                                });
                        } else {
                            ui.flow().w_fill().gap(2).items_center().children(|ui| {
                            if toolbar_btn(
                                ui,
                                "正文",
                                active_block == Some(RichBlockKind::Paragraph),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Paragraph));
                            }
                            if toolbar_btn(
                                ui,
                                "H1",
                                active_block == Some(RichBlockKind::Heading(1)),
                            ) {
                                toolbar_op =
                                    Some(ToolbarOp::TurnBlock(RichBlockKind::Heading(1)));
                            }
                            if toolbar_btn(
                                ui,
                                "H2",
                                active_block == Some(RichBlockKind::Heading(2)),
                            ) {
                                toolbar_op =
                                    Some(ToolbarOp::TurnBlock(RichBlockKind::Heading(2)));
                            }
                            if toolbar_btn(
                                ui,
                                "H3",
                                active_block == Some(RichBlockKind::Heading(3)),
                            ) {
                                toolbar_op =
                                    Some(ToolbarOp::TurnBlock(RichBlockKind::Heading(3)));
                            }
                            if toolbar_btn(
                                ui,
                                "待办",
                                active_block == Some(RichBlockKind::Todo),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Todo));
                            }
                            if toolbar_btn(
                                ui,
                                "列表",
                                active_block == Some(RichBlockKind::Bullet),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Bullet));
                            }
                            if toolbar_btn(
                                ui,
                                "引用",
                                active_block == Some(RichBlockKind::Quote),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Quote));
                            }
                            if toolbar_btn(
                                ui,
                                "代码",
                                matches!(active_block, Some(RichBlockKind::Code(_))),
                            ) {
                                toolbar_op = Some(ToolbarOp::TurnBlock(RichBlockKind::Code(
                                    String::new(),
                                )));
                            }
                            if toolbar_btn(ui, "表格", false) {
                                toolbar_op = Some(ToolbarOp::InsertTable);
                            }
                            if toolbar_btn_tip(
                                ui,
                                "多栏",
                                "插入两栏分栏；位于分栏内时向右新增一栏（最多 10 栏）",
                                grid_ctx.is_some(),
                            ) {
                                toolbar_op = Some(ToolbarOp::InsertOrAddColumn);
                            }
                            if toolbar_btn_tip(ui, "数据库", "插入内联数据库（表格 / 看板 / 公式）", false) {
                                toolbar_op = Some(ToolbarOp::InsertDatabase);
                            }
                            if toolbar_btn_tip(
                                ui,
                                "∑ 公式",
                                "插入块级 LaTeX 公式卡片（也可空行输入 $$ 回车）",
                                false,
                            ) {
                                toolbar_op = Some(ToolbarOp::InsertEquation);
                            }
                            if toolbar_btn_tip(
                                ui,
                                "ƒx 行内",
                                "插入行内 LaTeX 公式（也可直接输入 $公式$ 或 /行内公式）",
                                false,
                            ) {
                                toolbar_op = Some(ToolbarOp::InsertInlineEquation);
                            }
                            if toolbar_btn(ui, "插图", false) {
                                toolbar_op = Some(ToolbarOp::InsertImage);
                            }
                            if toolbar_btn(ui, "⏱ 工时", false) {
                                toolbar_op = Some(ToolbarOp::InsertTimeEntry);
                            }

                            if toolbar_btn(ui, "B", active_marks.bold) {
                                toolbar_op = Some(ToolbarOp::ToggleBold);
                            }
                            if toolbar_btn(ui, "I", active_marks.italic) {
                                toolbar_op = Some(ToolbarOp::ToggleItalic);
                            }
                            if toolbar_btn(ui, "U", active_marks.underline) {
                                toolbar_op = Some(ToolbarOp::ToggleUnderline);
                            }
                            if toolbar_btn(ui, "S", active_marks.strike) {
                                toolbar_op = Some(ToolbarOp::ToggleStrike);
                            }
                            if toolbar_btn(ui, "</>", active_marks.code) {
                                toolbar_op = Some(ToolbarOp::ToggleCode);
                            }

                            if toolbar_btn_tip(ui, "格式刷", "格式刷：复制当前样式并刷到下一选区", has_brush) {
                                toolbar_op = Some(ToolbarOp::FormatBrush);
                            }
                            if toolbar_btn_tip(ui, "⇥", "缩进 (Tab)", false) {
                                toolbar_op = Some(ToolbarOp::Indent);
                            }
                            if toolbar_btn_tip(ui, "⇤", "反缩进 (Shift+Tab)", false) {
                                toolbar_op = Some(ToolbarOp::Outdent);
                            }
                            if toolbar_btn_tip(ui, "↶", "撤销 (Ctrl/Cmd+Z)", false) {
                                toolbar_op = Some(ToolbarOp::Undo);
                            }
                            if toolbar_btn_tip(ui, "↷", "重做 (Ctrl/Cmd+Shift+Z)", false) {
                                toolbar_op = Some(ToolbarOp::Redo);
                            }
                            if toolbar_btn_tip(ui, "查找", "文内查找 (Ctrl/Cmd+F)", app.note_find_open) {
                                toggle_find = true;
                            }
                        });
                        }

                        if app.note_find_open {
                            if ui.shortcut_pressed(cpui::Shortcut::new(cpui::Key::F3).shift()) {
                                step_find = -1;
                            } else if ui.key_pressed(cpui::Key::F3) {
                                step_find = 1;
                            }
                            divider_h(ui, border);
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                let inp_resp = ui
                                    .text_input(&mut app.note_find_query)
                                    .placeholder("在当前笔记中查找… (F3 / Shift+F3)")
                                    .icon(IconName::Search)
                                    .small()
                                    .w_fill()
                                    .response();
                                if app.note_find_focus_req {
                                    ui.focus(&inp_resp);
                                    app.note_find_focus_req = false;
                                }
                                if inp_resp.submitted() {
                                    step_find = if ui.input().shift { -1 } else { 1 };
                                }
                                let counter = if find_matches.is_empty() {
                                    "0 / 0".to_string()
                                } else {
                                    let idx = app.note_find_idx % find_matches.len();
                                    format!("{} / {}", idx + 1, find_matches.len())
                                };
                                ui.text(counter).text_size(11).muted().mono();
                                if ui.button("↑").ghost().small().clicked() {
                                    step_find = -1;
                                }
                                if ui.button("↓").ghost().small().clicked() {
                                    step_find = 1;
                                }
                                if !read_only
                                    && ui
                                        .button("替换")
                                        .ghost()
                                        .small()
                                        .tooltip("展开/收起替换栏 (Cmd+Shift+H)")
                                        .clicked()
                                {
                                    toggle_replace = true;
                                }
                                if ui.button("×").ghost().small().clicked() {
                                    close_find = true;
                                }
                            });
                            if app.note_replace_open && !read_only {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    let r_inp = ui
                                        .text_input(&mut app.note_replace_query)
                                        .placeholder("替换为…")
                                        .small()
                                        .w_fill();
                                    if r_inp.submitted() {
                                        do_replace_one = true;
                                    }
                                    if ui
                                        .button("替换")
                                        .outline()
                                        .small()
                                        .disabled(find_matches.is_empty())
                                        .clicked()
                                    {
                                        do_replace_one = true;
                                    }
                                    if ui
                                        .button("全部替换")
                                        .primary()
                                        .small()
                                        .disabled(find_matches.is_empty())
                                        .clicked()
                                    {
                                        do_replace_all = true;
                                    }
                                });
                            }
                        }

                        if in_table {
                            divider_h(ui, border);
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                ui.badge("表格").tone(Tone::Accent);
                                if ui.button("+行").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableAddRow);
                                }
                                if ui.button("-行").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableDelRow);
                                }
                                if ui.button("+列").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableAddCol);
                                }
                                if ui.button("-列").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::TableDelCol);
                                }
                                if ui
                                    .button("跳出表格 (⌃↵)")
                                    .ghost()
                                    .small()
                                    .clicked()
                                {
                                    toolbar_op = Some(ToolbarOp::ExitContainer);
                                }
                            });
                        }

                        if let Some(gc) = grid_ctx {
                            divider_h(ui, border);
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                let badge_lbl = if gc.nesting_depth > 1 {
                                    format!("嵌套多栏 {}/{}", gc.col_index + 1, gc.col_count)
                                } else {
                                    format!("多栏 {}/{}", gc.col_index + 1, gc.col_count)
                                };
                                ui.badge(badge_lbl).tone(Tone::Accent);
                                if ui
                                    .button("+加一栏")
                                    .outline()
                                    .small()
                                    .disabled(gc.col_count >= 10)
                                    .clicked()
                                {
                                    toolbar_op = Some(ToolbarOp::GridAddColumn);
                                }
                                if ui.button("-删本栏").outline().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::GridDeleteColumn);
                                }
                                if ui
                                    .button("←上栏")
                                    .ghost()
                                    .small()
                                    .tooltip("Ctrl+Shift+Tab")
                                    .clicked()
                                {
                                    toolbar_op = Some(ToolbarOp::GridPrevColumn);
                                }
                                if ui
                                    .button("下栏→")
                                    .ghost()
                                    .small()
                                    .tooltip("Ctrl+Tab")
                                    .clicked()
                                {
                                    toolbar_op = Some(ToolbarOp::GridNextColumn);
                                }
                                if ui.button("均分").ghost().small().clicked() {
                                    toolbar_op = Some(ToolbarOp::GridEqualize);
                                }
                                for n in 2..=6usize {
                                    ui.key(format!("col-n-{n}"), |ui| {
                                        if toolbar_btn(ui, &n.to_string(), gc.col_count == n) {
                                            toolbar_op = Some(ToolbarOp::GridSetCols(n));
                                        }
                                    });
                                }
                                if ui
                                    .button("跳出多栏 (⌃↵)")
                                    .primary()
                                    .small()
                                    .tooltip("跳出当前分栏到下方正文 (Ctrl+Enter / Alt+Enter)")
                                    .clicked()
                                {
                                    toolbar_op = Some(ToolbarOp::ExitContainer);
                                }
                            });
                        }
                    });

                    // 内联数据库单元格编辑条
                    if !read_only
                        && let Some((_bid, _rid, _fid, ref fname, ref mut val_buf)) =
                            app.editing_db_cell
                    {
                        let fname_lbl = fname.clone();
                        ui.container(card_style(&t).p(8).gap(6)).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.badge(format!("编辑列：{fname_lbl}")).tone(Tone::Accent);
                                let inp = ui
                                    .text_input(val_buf)
                                    .placeholder("输入新值并按回车保存…")
                                    .small()
                                    .w_fill();
                                if inp.submitted() {
                                    apply_db_cell = true;
                                }
                                if ui.button("应用").primary().small().clicked() {
                                    apply_db_cell = true;
                                }
                                if ui.button("删除此行").outline().small().clicked() {
                                    delete_db_row = true;
                                }
                                if ui.button("取消").ghost().small().clicked() {
                                    cancel_db_cell = true;
                                }
                            });
                        });
                    }

                    // 内联数据库列与公式检查器
                    if !read_only
                        && let Some(insp_bid) = app.inspecting_db_block
                        && let Some(base) = app.note_canvas.session.inline_db(insp_bid)
                        && let Some(tbl) = base.tables.first()
                    {
                        let tbl_name = tbl.name.clone();
                        let col_infos: Vec<(u64, String, String, Option<String>)> = tbl
                            .fields
                            .iter()
                            .map(|f| {
                                let ty_lbl = match f.ty {
                                    database::FieldType::Text => "文本",
                                    database::FieldType::SingleSelect => "单选",
                                    database::FieldType::MultiSelect => "多选",
                                    database::FieldType::Number => "数字",
                                    database::FieldType::Currency => "货币",
                                    database::FieldType::Progress => "进度",
                                    database::FieldType::Checkbox => "复选框",
                                    database::FieldType::Formula => "公式",
                                    _ => "字段",
                                };
                                let fexpr = (f.ty == database::FieldType::Formula)
                                    .then(|| f.opts.formula.clone());
                                (f.id, f.name.clone(), ty_lbl.to_string(), fexpr)
                            })
                            .collect();
                        let formula_err = database::formula::compile(&app.new_db_col_formula, tbl).err();
                        let is_formula_new = app.new_db_col_type == "formula";
                        ui.container(card_style(&t).p(9).gap(6)).children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.badge("⊞ 列与公式").tone(Tone::Accent);
                                        ui.text(tbl_name).text_sm().font_semibold();
                                    });
                                    if ui.button("完成").ghost().small().clicked() {
                                        close_inspector = true;
                                    }
                                });
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                for (fid, cname, cty, fexpr) in &col_infos {
                                    ui.key(format!("db-col-{fid}"), |ui| {
                                        if let Some(expr) = fexpr {
                                            ui.row().gap(4).items_center().children(|ui| {
                                                ui.badge(format!("ƒ {cname}: {expr}"))
                                                    .tone(Tone::Accent);
                                                if ui
                                                    .button("载入")
                                                    .ghost()
                                                    .small()
                                                    .tooltip("载入到下方公式框")
                                                    .clicked()
                                                {
                                                    load_formula_expr = Some(expr.clone());
                                                }
                                                if ui
                                                    .button("更新公式")
                                                    .outline()
                                                    .small()
                                                    .disabled(formula_err.is_some())
                                                    .tooltip("使用下方公式表达式覆盖此列并立即重算")
                                                    .clicked()
                                                {
                                                    update_formula_col =
                                                        Some((*fid, app.new_db_col_formula.clone()));
                                                }
                                            });
                                        } else {
                                            ui.badge(format!("{cname} ({cty})")).tone(Tone::Neutral);
                                        }
                                    });
                                }
                            });
                            divider_h(ui, border);
                            ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                ui.text("新增列类型").text_size(11).muted();
                                for (lbl, key) in [
                                    ("文本", "text"),
                                    ("单选", "single_select"),
                                    ("多选", "multi_select"),
                                    ("数字", "number"),
                                    ("进度", "progress"),
                                    ("复选框", "checkbox"),
                                    ("公式", "formula"),
                                ] {
                                    let active_ty = app.new_db_col_type == key;
                                    ui.key(format!("db-ty-{key}"), |ui| {
                                        if toolbar_btn(ui, lbl, active_ty) {
                                            set_new_col_type = Some(key);
                                        }
                                    });
                                }
                            });
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                let name_sub = ui
                                    .text_input(&mut app.new_db_col_name)
                                    .placeholder("新列名，如：含税成本")
                                    .small()
                                    .w(180)
                                    .submitted();
                                let formula_sub = ui
                                    .text_input(&mut app.new_db_col_formula)
                                    .placeholder(r"公式表达式，例如 {工时} * 200")
                                    .small()
                                    .w_fill()
                                    .submitted();
                                if let Some(ref err) = formula_err {
                                    ui.badge(format!("语法错误：{err}")).tone(Tone::Danger);
                                } else {
                                    ui.badge("公式有效").tone(Tone::Success);
                                }
                                let can_add = !app.new_db_col_name.trim().is_empty()
                                    && (!is_formula_new || formula_err.is_none());
                                if (name_sub || formula_sub) && can_add {
                                    add_db_col = true;
                                }
                                if ui
                                    .button("添加列")
                                    .primary()
                                    .small()
                                    .disabled(!can_add)
                                    .clicked()
                                {
                                    add_db_col = true;
                                }
                            });
                        });
                    }

                    // 单一原生所见即所得文档画布（`/` 命令、`[[` 双链下拉、块菜单、图片尺寸条与选区气泡均画布内浮渲染）
                    ui.key("note-wysiwyg-canvas", |ui| {
                        ui.container(card_style(&t).p(6)).children(|ui| {
                            let (_, win_h) = ui.window_size();
                            let canvas_vp_h =
                                (win_h - if focus_mode { 280.0 } else { 368.0 }).max(432.0);
                            active_canvas_vp_h = canvas_vp_h;
                            // 在 custom_area.revision() 计算与 paint() 之前先同步预估滚动视口，防止快速跳转/滚轮后首帧裁空
                            let pre_scroll = app
                                .pending_note_scroll_y
                                .or(app.note_scroll_guard.map(|(y, _)| y))
                                .unwrap_or(app.last_notes_scroll_y)
                                .max(0.0);
                            app.note_canvas
                                .set_visible_viewport(pre_scroll, pre_scroll + canvas_vp_h);
                            let canvas_was_focused = app.note_canvas.is_focused();
                            let mut canvas_rect_opt = None;
                            let mut canvas_focused_now = false;
                            let mut canvas_pressed_now = false;
                            let ((), scroll_resp) =
                                ui.scroll().w_fill().h(canvas_vp_h).children_with_response(|ui| {
                                    let resp = ui
                                        .custom_area(
                                            NOTE_CANVAS_TAG,
                                            Sizing::FILL,
                                            app.note_canvas.content_height().max(canvas_vp_h),
                                        )
                                        .ime()
                                        .keys(&[
                                            cpui::Key::Tab,
                                            cpui::Key::Escape,
                                            cpui::Key::PageUp,
                                            cpui::Key::PageDown,
                                        ])
                                        .track_pointer()
                                        .opaque()
                                        .rounded(radius_sm)
                                        .revision(app.note_canvas.paint_rev(dark))
                                        .response();
                                    canvas_rect_opt = Some(resp.rect());
                                    canvas_focused_now = resp.focused();
                                    canvas_pressed_now = resp.pressed();
                                    canvas_actions = app.note_canvas.handle_ui(ui, &resp);
                                });
                            let current_scroll_y = ui.scroll_offset(&scroll_resp);
                            let wheel_active = ui.input().scroll.abs() > 0.01
                                && !app.note_canvas.consumed_wheel_this_frame();
                            let applied_pending =
                                if let Some(target_y) = app.pending_note_scroll_y.take() {
                                    let y = target_y.max(0.0);
                                    ui.set_scroll_offset(&scroll_resp, y);
                                    app.last_notes_scroll_y = y;
                                    true
                                } else if app.note_canvas.consumed_wheel_this_frame() {
                                    ui.set_scroll_offset(&scroll_resp, app.last_notes_scroll_y);
                                    false
                                } else if let Some((guard_y, rem)) = app.note_scroll_guard {
                                    if wheel_active || ui.input().down {
                                        app.note_scroll_guard = None;
                                        app.last_notes_scroll_y = current_scroll_y;
                                        false
                                    } else if (current_scroll_y - guard_y).abs() <= 1.5 {
                                        app.note_scroll_guard = None;
                                        app.last_notes_scroll_y = current_scroll_y;
                                        false
                                    } else {
                                        ui.set_scroll_offset(&scroll_resp, guard_y);
                                        if rem > 1 {
                                            app.last_notes_scroll_y = guard_y;
                                            app.note_scroll_guard = Some((guard_y, rem - 1));
                                            ui.request_repaint();
                                        } else {
                                            app.note_scroll_guard = None;
                                            app.last_notes_scroll_y = if current_scroll_y > 1.0 {
                                                current_scroll_y
                                            } else {
                                                guard_y
                                            };
                                        }
                                        true
                                    }
                                } else if !canvas_was_focused
                                    && canvas_focused_now
                                    && !canvas_pressed_now
                                    && !ui.input().down
                                    && !wheel_active
                                    && app.last_notes_scroll_y > 1.0
                                    && current_scroll_y < 1.0
                                {
                                    // 非指针获焦（Tab / 弹窗 Esc 恢复焦点）触发 CPUI reveal_focused 将长画布归零时兜底恢复
                                    let saved_y = app.last_notes_scroll_y;
                                    ui.set_scroll_offset(&scroll_resp, saved_y);
                                    app.note_scroll_guard = Some((saved_y, 4));
                                    ui.request_repaint();
                                    true
                                } else {
                                    app.last_notes_scroll_y = current_scroll_y;
                                    false
                                };
                            if let Some(cr) = canvas_rect_opt {
                                let sr = scroll_resp.rect();
                                if sr.h > 1.0 && cr.w > 1.0 {
                                    let post_top = if applied_pending {
                                        app.last_notes_scroll_y
                                    } else {
                                        app.last_notes_scroll_y.max((sr.y - cr.y).max(0.0))
                                    };
                                    let post_bottom =
                                        (post_top + sr.h.max(canvas_vp_h)).max(post_top + 80.0);
                                    active_vis_range = (post_top, post_bottom);
                                    app.note_canvas.set_visible_viewport(post_top, post_bottom);
                                    if (post_top - pre_scroll).abs() > 1.0 {
                                        ui.request_repaint();
                                    }
                                }
                            }
                        });
                    });

                    // 底部思源风格状态栏（字数 / 块数 / 待办完成度 / 双链数）
                    ui.row()
                        .w_fill()
                        .px(4)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(format!(
                                "字数 {} · 块 {} · 待办 {}/{} · 双链 {}",
                                doc_stats.chars,
                                doc_stats.blocks,
                                doc_stats.todos_done,
                                doc_stats.todos_total,
                                doc_stats.wikilinks
                            ))
                            .text_size(11)
                            .muted()
                            .mono();
                            ui.text("快捷：⌘K 面板 · / 命令 · ⌃↵ 跳出块 · ⌘F 查找 · ⌘\\ 目录")
                                .text_size(11)
                                .muted();
                        });
                }
                NoteEditorMode::SourceSplit => {
                    ui.key("note-source-split", |ui| {
                        ui.row().w_fill().gap(10).items_stretch().children(|ui| {
                        // 左：源码编辑（增加底部留白，避免末行贴边框）
                        ui.container(card_style(&t).p(12).pb(16).gap(8).w_fill())
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.icon(IconName::Markdown).size(15).text_color(accent);
                                            ui.text("Markdown 源码").text_sm().font_semibold();
                                        });
                                        ui.badge(if note.visibility == "org" {
                                            "组织可见"
                                        } else {
                                            "仅自己私密"
                                        })
                                        .tone(if note.visibility == "org" {
                                            Tone::Accent
                                        } else {
                                            Tone::Neutral
                                        });
                                    });
                                divider_h(ui, border);
                                if ui
                                    .textarea(&mut app.note_body_draft)
                                    .mono()
                                    .h(440)
                                    .placeholder(
                                        "输入 Markdown… 支持 - [ ] 任务 +项目 30m 与 - @time 09:00-10:30 描述",
                                    )
                                    .changed()
                                {
                                    app.source_split_dirty = true;
                                    app.note_canvas.dirty = true;
                                }
                            });

                        // 右：D13 结构化实时预览（隐藏锚点 + 渲染胶囊）
                        let preview_lines = parse_note_preview_lines(&app.note_body_draft);
                        ui.container(card_style(&t).p(12).gap(8).w_fill())
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.icon(IconName::FileText)
                                                .size(15)
                                                .text_color(success);
                                            ui.text("实时预览（隐藏行尾锚点）")
                                                .text_sm()
                                                .font_semibold();
                                        });
                                        ui.badge(if note.auto_extract_tasks {
                                            "自动提取已开启"
                                        } else {
                                            "自动提取已关闭"
                                        })
                                        .tone(if note.auto_extract_tasks {
                                            Tone::Success
                                        } else {
                                            Tone::Neutral
                                        });
                                    });
                                divider_h(ui, border);
                                ui.scroll().w_fill().h(440).children(|ui| {
                                    ui.column().w_fill().gap(6).children(|ui| {
                                        for (idx, line) in preview_lines.iter().enumerate() {
                                            ui.key(format!("pl-{idx}"), |ui| match line {
                                                NotePreviewLine::Heading { level, text } => {
                                                    let sz = match level {
                                                        1 => 17.0,
                                                        2 => 15.0,
                                                        _ => 14.0,
                                                    };
                                                    ui.text(text).text_size(sz).font_bold();
                                                }
                                                NotePreviewLine::Task {
                                                    line_no,
                                                    done,
                                                    text,
                                                    anchor,
                                                    estimate,
                                                    project,
                                                } => {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .px(8)
                                                            .py(5)
                                                            .gap(6)
                                                            .items_center()
                                                            .justify_between()
                                                            .bg(if *done {
                                                                success.alpha(0.08)
                                                            } else {
                                                                accent.alpha(0.07)
                                                            })
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.row()
                                                            .gap(6)
                                                            .items_center()
                                                            .w(Sizing::FILL)
                                                            .children(|ui| {
                                                                if ui
                                                                    .button(if *done {
                                                                        "✓"
                                                                    } else {
                                                                        "○"
                                                                    })
                                                                    .ghost()
                                                                    .small()
                                                                    .clicked()
                                                                {
                                                                    toggle_directive_done =
                                                                        Some((*line_no, !*done));
                                                                }
                                                                ui.text(text).text_sm().truncate();
                                                            });
                                                        ui.row()
                                                            .gap(4)
                                                            .items_center()
                                                            .children(|ui| {
                                                                if let Some(p) = project {
                                                                    ui.badge(format!("+{p}"));
                                                                }
                                                                if let Some(e) = estimate {
                                                                    ui.badge(e).primary();
                                                                }
                                                                if anchor.is_some() {
                                                                    ui.badge("已联动").success();
                                                                }
                                                                if ui
                                                                    .button("▶")
                                                                    .outline()
                                                                    .small()
                                                                    .tooltip("为该任务行启动计时器")
                                                                    .clicked()
                                                                {
                                                                    start_directive_timer = Some((
                                                                        text.clone(),
                                                                        anchor
                                                                            .as_ref()
                                                                            .map(|a| a.0.clone()),
                                                                    ));
                                                                }
                                                            });
                                                    });
                                                }
                                                NotePreviewLine::TimeEntry {
                                                    span_label,
                                                    text,
                                                    anchor,
                                                    ..
                                                } => {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .px(8)
                                                            .py(5)
                                                            .gap(6)
                                                            .items_center()
                                                            .bg(Color::hex(0x0D9488).alpha(0.10))
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.badge(format!("⏱ {span_label}"))
                                                            .success();
                                                        ui.text(text).text_sm().truncate();
                                                        ui.spacer();
                                                        if anchor.is_some() {
                                                            ui.badge("已入库");
                                                        }
                                                    });
                                                }
                                                NotePreviewLine::Bullet(s) => {
                                                    ui.row().gap(6).children(|ui| {
                                                        ui.text("•").text_sm().muted();
                                                        ui.text(s).text_sm();
                                                    });
                                                }
                                                NotePreviewLine::Quote(s) => {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .pl(10)
                                                            .py(4)
                                                            .bg(t.muted)
                                                            .border(1, border)
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(s).text_sm().muted();
                                                    });
                                                }
                                                NotePreviewLine::CodeFence(code) => {
                                                    ui.container(
                                                        Style::column()
                                                            .w_fill()
                                                            .p(8)
                                                            .bg(t.muted)
                                                            .border(1, border)
                                                            .rounded(t.radius_sm),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(code).text_sm().mono();
                                                    });
                                                }
                                                NotePreviewLine::Paragraph(s) => {
                                                    ui.text(s).text_sm();
                                                }
                                                NotePreviewLine::Blank => {
                                                    ui.container(Style::row().h(4))
                                                        .children(|_| {});
                                                }
                                            });
                                        }
                                    });
                                });
                            });
                    });
                    });
                }
            }
        } else {
            empty_state(
                ui,
                IconName::FileMarkdown,
                "暂无笔记",
                "点击左上角「新建」创建第一篇 Markdown 笔记",
            );
        }
    });

    // 统一在闭包外延迟应用动作，避免双借用
    if !app.note_read_only
        && let Some(op) = toolbar_op
    {
        let mut edited = true;
        match op {
            ToolbarOp::TurnBlock(kind) => app.note_canvas.session.turn_current_into(kind),
            ToolbarOp::InsertTable => app.note_canvas.session.insert_table(3, 3),
            ToolbarOp::InsertOrAddColumn => {
                if app.note_canvas.session.active_grid_info().is_some() {
                    edited = app.note_canvas.session.add_column_in_active_grid(true);
                } else {
                    app.note_canvas.session.insert_columns(2);
                }
            }
            ToolbarOp::GridAddColumn => {
                edited = app.note_canvas.session.add_column_in_active_grid(true);
            }
            ToolbarOp::GridDeleteColumn => {
                edited = app.note_canvas.session.delete_active_column();
            }
            ToolbarOp::GridPrevColumn => {
                app.note_canvas.session.focus_adjacent_column(-1);
                edited = false;
            }
            ToolbarOp::GridNextColumn => {
                app.note_canvas.session.focus_adjacent_column(1);
                edited = false;
            }
            ToolbarOp::GridEqualize => {
                edited = app.note_canvas.session.equalize_active_grid_columns();
            }
            ToolbarOp::GridSetCols(n) => {
                edited = app.note_canvas.session.set_active_grid_columns(n);
            }
            ToolbarOp::ExitContainer => {
                edited = app.note_canvas.session.exit_container_block();
            }
            ToolbarOp::InsertDatabase => {
                app.note_canvas.session.insert_database("项目数据库", false);
            }
            ToolbarOp::InsertEquation => {
                if let Some(pos) = app
                    .note_canvas
                    .session
                    .insert_display_equation(r"\sum_{i=1}^n x_i^2")
                {
                    let src = app
                        .note_canvas
                        .session
                        .equation_at(pos)
                        .unwrap_or_default();
                    app.open_equation_modal(pos, src);
                }
            }
            ToolbarOp::InsertInlineEquation => {
                if let Some(pos) = app
                    .note_canvas
                    .session
                    .insert_inline_equation("E = mc^2")
                {
                    let src = app
                        .note_canvas
                        .session
                        .equation_at(pos)
                        .unwrap_or_default();
                    app.open_equation_modal(pos, src);
                }
            }
            ToolbarOp::InsertImage => {
                app.queue_insert_image();
                edited = false;
            }
            ToolbarOp::InsertTimeEntry => app.note_canvas.session.insert_time_directive("@30m", ""),
            ToolbarOp::ToggleBold => app.note_canvas.session.toggle_bold(),
            ToolbarOp::ToggleItalic => app.note_canvas.session.toggle_italic(),
            ToolbarOp::ToggleUnderline => app.note_canvas.session.toggle_underline(),
            ToolbarOp::ToggleStrike => app.note_canvas.session.toggle_strike(),
            ToolbarOp::ToggleCode => app.note_canvas.session.toggle_code(),
            ToolbarOp::FormatBrush => {
                let had_brush = app.note_canvas.session.has_brush();
                let _ = app.note_canvas.session.pick_or_paint_format();
                edited = had_brush;
            }
            ToolbarOp::Indent => app.note_canvas.session.indent(),
            ToolbarOp::Outdent => app.note_canvas.session.outdent(),
            ToolbarOp::Undo => {
                edited = app.note_canvas.session.undo();
            }
            ToolbarOp::Redo => {
                edited = app.note_canvas.session.redo();
            }
            ToolbarOp::TableAddRow => app.note_canvas.session.table_add_row(true),
            ToolbarOp::TableDelRow => app.note_canvas.session.table_del_row(),
            ToolbarOp::TableAddCol => app.note_canvas.session.table_add_col(true),
            ToolbarOp::TableDelCol => app.note_canvas.session.table_del_col(),
        }
        if edited {
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
    }

    for action in canvas_actions {
        match action {
            CanvasAction::StartTaskTimer { title, anchor_id } => {
                if let Some(ref note) = active_note {
                    app.start_directive_timer(note.id, anchor_id, &title, note.project_id);
                }
            }
            CanvasAction::ToggleTodoChanged | CanvasAction::DocumentEdited => {
                // 延迟同步：保存或切到源码双栏时再调用 to_markdown()，避免每次按键全量序列化。
            }
            CanvasAction::RequestSave => {
                app.save_active_note();
            }
            CanvasAction::RequestInsertImage => {
                app.queue_insert_image();
            }
            CanvasAction::PasteClipboardImage { png } => {
                app.save_note_image_bytes(png, None);
            }
            CanvasAction::OpenWikiLink { title } => {
                app.open_or_create_wikilink(&title);
            }
            CanvasAction::OpenLink { url } => {
                app.open_note_link(&url);
            }
            CanvasAction::OpenFindBar => {
                app.note_find_open = true;
            }
            CanvasAction::OpenFindReplaceBar => {
                app.note_find_open = true;
                app.note_replace_open = !app.note_read_only;
            }
            CanvasAction::NavBack => {
                app.nav_back();
            }
            CanvasAction::NavForward => {
                app.nav_forward();
            }
            CanvasAction::ToggleFocusMode => {
                app.toggle_note_focus_mode();
            }
            CanvasAction::CopyText { text } => {
                app.copy_to_clipboard(&text, "已复制块文本");
            }
            CanvasAction::RequestPaste => {
                if !app.note_read_only {
                    match crate::worker::paste_text() {
                        Ok(txt) if !txt.is_empty() => {
                            app.note_canvas.paste_plain_text(&txt);
                        }
                        Ok(_) => {}
                        Err(err) => {
                            app.push_toast(crate::bus::ToastTone::Danger, err);
                        }
                    }
                }
            }
            CanvasAction::EditEquation { pos, source } => {
                if !app.note_read_only {
                    app.open_equation_modal(pos, source);
                }
            }
            CanvasAction::EditDatabaseCell {
                block_id,
                rec_id,
                field_id,
                field_name,
                current_value,
            } => {
                if !app.note_read_only {
                    app.editing_db_cell =
                        Some((block_id, rec_id, field_id, field_name, current_value));
                    app.editing_equation = None;
                }
            }
            CanvasAction::OpenDatabaseInspector { block_id } => {
                if !app.note_read_only {
                    if app.inspecting_db_block == Some(block_id) {
                        app.inspecting_db_block = None;
                    } else {
                        app.inspecting_db_block = Some(block_id);
                    }
                    app.editing_equation = None;
                }
            }
            CanvasAction::JumpToBlock { block_id } => {
                if let Some(y) = app.note_canvas.focus_block_y(block_id) {
                    app.note_scroll_guard = None;
                    app.pending_note_scroll_y = Some((y - 24.0).max(0.0));
                }
            }
            CanvasAction::EnsureCaretVisible { top, bottom } => {
                let (vis_top, vis_bottom) = active_vis_range;
                if vis_bottom > vis_top + 1.0 {
                    if top < vis_top + 24.0 {
                        app.note_scroll_guard = None;
                        app.pending_note_scroll_y = Some((top - 28.0).max(0.0));
                    } else if bottom > vis_bottom - 24.0 {
                        app.note_scroll_guard = None;
                        app.pending_note_scroll_y =
                            Some((bottom - active_canvas_vp_h + 36.0).max(0.0));
                    }
                }
            }
            CanvasAction::OpenBlockMenu { .. } => {}
        }
    }

    if toggle_style_picker {
        app.show_page_style_picker = !app.show_page_style_picker;
    }
    if !app.note_read_only {
        if let Some(ic) = pending_icon {
            app.note_canvas.session.set_doc_icon(ic);
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
        if let Some(cv) = pending_cover {
            app.note_canvas.session.set_doc_cover(cv);
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
        if apply_db_cell
            && let Some((bid, rid, fid, _fname, val)) = app.editing_db_cell.take()
            && let Some(mut base) = app.note_canvas.session.inline_db(bid)
            && database::db_set_cell_text(&mut base, rid, fid, &val)
        {
            app.note_canvas.session.update_inline_db(bid, &base);
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
        if delete_db_row
            && let Some((bid, rid, _fid, _fname, _val)) = app.editing_db_cell.take()
            && let Some(mut base) = app.note_canvas.session.inline_db(bid)
            && database::db_delete_row(&mut base, rid)
        {
            app.note_canvas.session.update_inline_db(bid, &base);
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
        if cancel_db_cell {
            app.editing_db_cell = None;
        }
        if let Some(ty_key) = set_new_col_type {
            app.new_db_col_type = ty_key.to_string();
        }
        if let Some(expr) = load_formula_expr {
            app.new_db_col_formula = expr;
        }
        if let Some((fid, expr)) = update_formula_col
            && let Some(bid) = app.inspecting_db_block
            && let Some(mut base) = app.note_canvas.session.inline_db(bid)
            && database::db_update_formula(&mut base, fid, &expr).is_ok()
        {
            app.note_canvas.session.update_inline_db(bid, &base);
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
        }
        if add_db_col
            && let Some(bid) = app.inspecting_db_block
            && let Some(mut base) = app.note_canvas.session.inline_db(bid)
        {
            let ty = match app.new_db_col_type.as_str() {
                "single_select" => database::FieldType::SingleSelect,
                "multi_select" => database::FieldType::MultiSelect,
                "number" => database::FieldType::Number,
                "progress" => database::FieldType::Progress,
                "checkbox" => database::FieldType::Checkbox,
                "formula" => database::FieldType::Formula,
                _ => database::FieldType::Text,
            };
            let f_opt = (ty == database::FieldType::Formula)
                .then_some(app.new_db_col_formula.as_str());
            if database::db_add_column(&mut base, &app.new_db_col_name, ty, f_opt).is_some() {
                app.note_canvas.session.update_inline_db(bid, &base);
                app.new_db_col_name.clear();
                app.note_canvas.dirty = true;
                app.note_canvas.invalidate_layout();
                app.note_body_draft = app.note_canvas.to_markdown();
            }
        }
        if close_inspector {
            app.inspecting_db_block = None;
        }
    }

    if toggle_find {
        app.note_find_open = !app.note_find_open;
        if !app.note_find_open {
            app.note_replace_open = false;
            app.note_canvas.set_find_highlight("", 0);
        }
    }
    if close_find {
        app.note_find_open = false;
        app.note_replace_open = false;
        app.note_canvas.set_find_highlight("", 0);
    }
    if toggle_replace {
        app.note_replace_open = !app.note_replace_open;
    }
    if do_replace_one && !app.note_read_only && !find_matches.is_empty() {
        let idx = app.note_find_idx % find_matches.len();
        let (bid, bs, be) = find_matches[idx];
        if app
            .note_canvas
            .session
            .replace_match(bid, bs..be, &app.note_replace_query)
        {
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
            app.source_split_dirty = false;
        }
    }
    if do_replace_all && !app.note_read_only {
        let count = app
            .note_canvas
            .session
            .replace_all(&app.note_find_query, &app.note_replace_query);
        if count > 0 {
            app.note_canvas.dirty = true;
            app.note_canvas.invalidate_layout();
            app.note_body_draft = app.note_canvas.to_markdown();
            app.source_split_dirty = false;
            app.push_toast(
                crate::bus::ToastTone::Success,
                format!("已替换 {count} 处匹配"),
            );
        }
    }
    if go_back {
        app.nav_back();
        ui.request_repaint();
    }
    if go_forward {
        app.nav_forward();
        ui.request_repaint();
    }
    if toggle_focus {
        app.toggle_note_focus_mode();
    }
    if toggle_read_only {
        app.note_read_only = !app.note_read_only;
        let is_loading_active =
        app.loading_note_id.is_some() && app.loading_note_id == app.selected_note_id;
    app.note_canvas.read_only = app.note_read_only || is_loading_active;
        if app.note_read_only {
            app.note_replace_open = false;
            app.note_canvas.dismiss_popovers();
        }
    }
    if app.note_find_open {
        let len = find_matches.len();
        if step_find != 0 && len > 0 {
            let cur = app.note_find_idx % len;
            app.note_find_idx = if step_find > 0 {
                (cur + 1) % len
            } else if cur == 0 {
                len - 1
            } else {
                cur - 1
            };
            let (target_bid, byte_start, _) = find_matches[app.note_find_idx];
            if let Some(y) = app.note_canvas.focus_match_y(target_bid, byte_start) {
                app.note_scroll_guard = None;
                app.pending_note_scroll_y = Some((y - 60.0).max(0.0));
            }
        }
        let active_i = if len == 0 { 0 } else { app.note_find_idx % len };
        app.note_canvas
            .set_find_highlight(&app.note_find_query, active_i);
    }
    if let Some(tid) = select_tab_id {
        app.select_note(tid);
        ui.request_repaint();
    }
    if let Some(tid) = close_tab_id {
        app.close_note_tab(tid);
        ui.request_repaint();
    }

    if let Some(next_mode) = switch_mode
        && next_mode != app.note_editor_mode
    {
        match (app.note_editor_mode, next_mode) {
            (NoteEditorMode::Wysiwyg, NoteEditorMode::SourceSplit) => {
                app.note_body_draft = app.note_canvas.to_markdown();
                app.source_split_dirty = false;
            }
            (NoteEditorMode::SourceSplit, NoteEditorMode::Wysiwyg) => {
                if app.source_split_dirty {
                    let (nid, title) = active_note
                        .as_ref()
                        .map(|n| (Some(n.id), n.title.as_str()))
                        .unwrap_or((None, ""));
                    let xml = kejian_notes::engine::markdown_to_docxml(&app.note_body_draft, title);
                    app.note_canvas.dirty = false;
                    app.note_canvas.sync_from_note(
                        nid,
                        title,
                        &xml,
                        kejian_core::NoteFormat::Docxml,
                    );
                    app.note_canvas.dirty = true;
                    app.source_split_dirty = false;
                    app.note_canvas.open_block_menu = None;
                    app.note_canvas.slash_selected_idx = 0;
                }
            }
            _ => {}
        }
        app.note_editor_mode = next_mode;
    }

    app.context_menu_open_this_frame |= ctx_menu_active;

    if cancel_inline_rename {
        app.renaming_note_inline = None;
        app.renaming_note_draft.clear();
    } else if let Some(rid) = commit_inline_rename {
        let draft = std::mem::take(&mut app.renaming_note_draft);
        app.renaming_note_inline = None;
        app.rename_note_or_folder(rid, &draft);
    } else if let Some((rid, src, cur_title)) = start_inline_rename {
        app.start_inline_rename(rid, src, &cur_title);
    }
    if let Some(did) = tab_duplicate_id {
        app.duplicate_note(did);
    }
    if let Some(wl) = tab_copy_wl {
        app.copy_to_clipboard(&format!("[[{wl}]]"), "已复制双链引用");
    }
    if let Some((nid, pin)) = tab_toggle_pin {
        app.update_note_meta(nid, Some(pin), None, None);
    }
    if let Some(nid) = tab_timer_id
        && let Some(nv) = app.snap.notes.iter().find(|n| n.id == nid).cloned()
    {
        app.start_note_timer(&nv);
    }
    if let Some(cid) = close_other_tabs_id {
        app.close_other_note_tabs(cid);
    }
    if let Some(cid) = close_right_tabs_id {
        app.close_right_note_tabs(cid);
    }
    if let Some(did) = tab_delete_id {
        app.delete_note_or_folder(did);
    }

    if toggle_sidebar {
        app.notes_sidebar_open = !app.notes_sidebar_open;
    }
    if click_save {
        app.save_active_note();
    }
    if click_timer_note
        && let Some(ref note) = active_note
    {
        app.start_note_timer(note);
    }
    if let Some(auto_ext) = toggle_auto_extract
        && let Some(ref note) = active_note
    {
        app.set_note_auto_extract(note.id, auto_ext);
    }
    if let Some((title, anchor_id)) = start_directive_timer
        && let Some(ref note) = active_note
    {
        app.start_directive_timer(note.id, anchor_id, &title, note.project_id);
    }
    if let Some((line_no, done)) = toggle_directive_done {
        app.toggle_draft_task_line(line_no, done);
    }
}

/// 右栏：可编辑文档元信息 / 可点击实时大纲 / 反向链接与未链接提及 / 历史版本 Diff 与恢复。
pub fn render_right(app: &mut KejianApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = t.border;
    let accent = t.accent;
    let success = t.success;
    let danger = t.danger;
    let muted_fg = t.muted_foreground;
    app.ensure_note_index();
    let Some(note) = app.selected_note_id.and_then(|id| {
        app.note_ui_cache
            .note_by_id
            .get(&id)
            .and_then(|&idx| app.snap.notes.get(idx))
            .filter(|n| !n.is_folder)
            .map(|n| {
                (
                    n.id,
                    n.title.clone(),
                    n.visibility.clone(),
                    n.format,
                    n.pinned,
                    n.project_name.clone(),
                    n.updated_label.clone(),
                    n.tags.clone(),
                    n.body.len(),
                    std::sync::Arc::clone(&n.revisions),
                )
            })
    }) else {
        empty_state(
            ui,
            IconName::FileText,
            "未选中笔记",
            "选择笔记查看属性、大纲、反向链接与历史版本",
        );
        return;
    };
    let (
        note_id,
        note_title,
        note_visibility,
        note_format,
        note_pinned,
        note_project_name,
        note_updated_label,
        note_tags,
        note_body_len,
        note_revisions,
    ) = note;

    let out_key = (Some(note_id), app.note_canvas.session.revision());
    if app.note_ui_cache.outline_key != out_key {
        app.note_ui_cache.outline = app.note_canvas.session.live_outline();
        app.note_ui_cache.outline_key = out_key;
    }
    let live_outline = app.note_ui_cache.outline.clone();

    if !app.has_worker() {
        let bl_key = (Some(note_id), app.notes_rev);
        if app.note_ui_cache.backlinks_key != bl_key
            && let Some(&idx) = app.note_ui_cache.note_by_id.get(&note_id)
            && let Some(active_ref) = app.snap.notes.get(idx)
        {
            let (bl, mn) = find_backlinks_and_mentions(&app.snap.notes, active_ref);
            app.note_ui_cache.backlinks = bl;
            app.note_ui_cache.mentions = mn;
            app.note_ui_cache.backlinks_key = bl_key;
        }
    }
    let backlinks = app.note_ui_cache.backlinks.clone();
    let mentions = app.note_ui_cache.mentions.clone();

    const EAGER_DIFF_MAX_BYTES: usize = 128 * 1024;
    let rd_key = (Some(note_id), note_body_len, note_revisions.len());
    if app.note_ui_cache.rev_diffs_key != rd_key {
        app.note_ui_cache.rev_diffs.clear();
        if let Some(&idx) = app.note_ui_cache.note_by_id.get(&note_id)
            && let Some(active_ref) = app.snap.notes.get(idx)
        {
            for rev in note_revisions.iter() {
                if rev.body == active_ref.body {
                    app.note_ui_cache
                        .rev_diffs
                        .insert(rev.id, kejian_notes::DocDiff::default());
                } else if rev.body.len().saturating_add(active_ref.body.len())
                    <= EAGER_DIFF_MAX_BYTES
                    || app.selected_revision_id == Some(rev.id)
                {
                    let diff = kejian_notes::engine::diff_note_bodies(
                        &rev.body,
                        &active_ref.body,
                        note_format,
                    );
                    app.note_ui_cache.rev_diffs.insert(rev.id, diff);
                }
            }
        }
        app.note_ui_cache.rev_diffs_key = rd_key;
    } else if let Some(sel_rev_id) = app.selected_revision_id
        && !app.note_ui_cache.rev_diffs.contains_key(&sel_rev_id)
        && let Some(rev) = note_revisions.iter().find(|r| r.id == sel_rev_id)
        && let Some(&idx) = app.note_ui_cache.note_by_id.get(&note_id)
        && let Some(active_ref) = app.snap.notes.get(idx)
    {
        let diff =
            kejian_notes::engine::diff_note_bodies(&rev.body, &active_ref.body, note_format);
        app.note_ui_cache.rev_diffs.insert(rev.id, diff);
    }

    let mut toggle_pin = false;
    let mut toggle_vis = false;
    let mut remove_tag: Option<String> = None;
    let mut add_tag = false;
    let mut jump_heading: Option<kejian_notes::fdl_core::model::BlockId> = None;
    let mut open_note_id: Option<kejian_core::Id> = None;
    let mut link_mention: Option<kejian_core::Id> = None;
    let mut toggle_rev_id: Option<kejian_core::Id> = None;
    let mut restore_rev_id: Option<kejian_core::Id> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        // 1. 文档元信息（思源属性面板）
        ui.container(inner_card_style(&t).gap(6)).children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text("文档元信息").text_sm().font_semibold();
                ui.row().gap(2).items_center().children(|ui| {
                    if ui
                        .button(if note_pinned { "已置顶" } else { "置顶" })
                        .ghost()
                        .small()
                        .clicked()
                    {
                        toggle_pin = true;
                    }
                    if ui
                        .button(if note_visibility == "org" {
                            "组织"
                        } else {
                            "私密"
                        })
                        .outline()
                        .small()
                        .clicked()
                    {
                        toggle_vis = true;
                    }
                });
            });
            ui.text(&note_title).text_sm().font_bold();
            ui.row().gap(6).items_center().children(|ui| {
                let is_docxml = note_format == kejian_core::NoteFormat::Docxml;
                ui.badge(if is_docxml { "DocxXML" } else { "Markdown" }).tone(
                    if is_docxml {
                        Tone::Accent
                    } else {
                        Tone::Neutral
                    },
                );
                if let Some(ref p) = note_project_name {
                    ui.badge(format!("关联项目：{p}")).primary();
                }
            });
            ui.text(format!("最近更新：{note_updated_label}"))
                .text_size(11)
                .muted();
            ui.flow().w_fill().gap(4).children(|ui| {
                for tg in &note_tags {
                    ui.key(format!("rtg-{tg}"), |ui| {
                        if ui
                            .button(format!("#{tg} ×"))
                            .outline()
                            .small()
                            .tooltip("点击移除标签")
                            .clicked()
                        {
                            remove_tag = Some(tg.clone());
                        }
                    });
                }
            });
            ui.row().w_fill().gap(4).items_center().children(|ui| {
                let inp = ui
                    .text_input(&mut app.note_tag_draft)
                    .placeholder("+ 添加标签…")
                    .small()
                    .w_fill();
                if inp.submitted() {
                    add_tag = true;
                }
                if ui.button("加").ghost().small().clicked() {
                    add_tag = true;
                }
            });
        });

        // 2. 实时可点击文档大纲
        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::List).size(14).text_color(accent);
                ui.text(format!("文档大纲 ({})", live_outline.len()))
                    .text_sm()
                    .font_semibold();
            });
            if live_outline.is_empty() {
                ui.text("暂无标题").text_sm().muted();
            } else {
                for (i, (bid, lvl, txt)) in live_outline.iter().enumerate() {
                    let indent = (*lvl as f32 - 1.0).max(0.0) * 12.0;
                    ui.key(format!("out-{i}"), |ui| {
                        let ((), r) = ui
                            .row()
                            .w_fill()
                            .gap(6)
                            .pl(indent)
                            .py(2)
                            .items_center()
                            .children_with_response(|ui| {
                                ui.text(format!("H{lvl}")).text_size(11).muted().mono();
                                ui.text(txt).text_sm().truncate();
                            });
                        if r.clicked() {
                            jump_heading = Some(*bid);
                        }
                    });
                }
            }
        });

        divider_h(ui, border);

        // 3. 反向链接（可跳转 + 片段）与未链接提及（可一键转双链）
        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Link).size(14).text_color(accent);
                ui.text(format!("反向链接 ({})", backlinks.len()))
                    .text_sm()
                    .font_semibold();
            });
            if backlinks.is_empty() {
                ui.text("暂无其他笔记引用此文档").text_sm().muted();
            } else {
                for (sid, stitle, snip) in &backlinks {
                    ui.key(format!("bl-{sid}"), |ui| {
                        let ((), r) = ui
                            .container(inner_card_style(&t).p(7).gap(2))
                            .children_with_response(|ui| {
                                ui.row().gap(4).items_center().children(|ui| {
                                    ui.icon(IconName::FileText).size(12).text_color(accent);
                                    ui.text(stitle).text_sm().font_semibold().truncate();
                                });
                                ui.text(snip).text_size(11).muted().truncate();
                            });
                        if r.clicked() {
                            open_note_id = Some(*sid);
                        }
                    });
                }
            }
            if !mentions.is_empty() {
                ui.text(format!("潜在提及 ({})", mentions.len()))
                    .text_size(11)
                    .muted()
                    .font_semibold();
                for (sid, stitle, snip) in &mentions {
                    ui.key(format!("um-{sid}"), |ui| {
                        ui.container(inner_card_style(&t).p(7).gap(4)).children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .gap(4)
                                .children(|ui| {
                                    ui.text(stitle).text_sm().font_medium().truncate();
                                    if ui.button("转双链").outline().small().clicked() {
                                        link_mention = Some(*sid);
                                    }
                                });
                            ui.text(snip).text_size(11).muted().truncate();
                        });
                    });
                }
            }
        });

        divider_h(ui, border);

        // 4. 历史版本可视化 Diff 与一键恢复
        ui.column().w_fill().gap(6).children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::History).size(14).text_color(muted_fg);
                ui.text(format!("历史版本 ({})", note_revisions.len()))
                    .text_sm()
                    .font_semibold();
            });
            for rev in note_revisions.iter() {
                let expanded = app.selected_revision_id == Some(rev.id);
                let diff_opt = app.note_ui_cache.rev_diffs.get(&rev.id);
                ui.key(rev.id, |ui| {
                    ui.container(inner_card_style(&t).p(8).gap(4)).children(|ui| {
                        let ((), hdr) = ui
                            .row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .children_with_response(|ui| {
                                ui.text(&rev.summary).text_sm().font_semibold().truncate();
                                ui.text(&rev.created_label).text_size(11).muted().mono();
                            });
                        if hdr.clicked() {
                            toggle_rev_id = Some(rev.id);
                        }
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                let summary_lbl = match diff_opt {
                                    Some(diff) => format!("+{} 行 / -{} 行", diff.added, diff.removed),
                                    None => "点击展开查看差异".to_string(),
                                };
                                ui.text(summary_lbl)
                                    .text_size(11)
                                    .muted()
                                    .mono();
                                if ui.button("恢复").ghost().small().clicked() {
                                    restore_rev_id = Some(rev.id);
                                }
                            });
                        if expanded
                            && let Some(diff) = diff_opt
                        {
                            divider_h(ui, border);
                            for line in diff.lines.iter().take(18) {
                                let (prefix, color) = match line.kind {
                                    kejian_notes::DiffKind::Added => ("+ ", success),
                                    kejian_notes::DiffKind::Removed => ("- ", danger),
                                    kejian_notes::DiffKind::Same => ("  ", muted_fg),
                                };
                                ui.text(format!("{prefix}{}", line.text))
                                    .text_size(11)
                                    .text_color(color)
                                    .mono()
                                    .truncate();
                            }
                        }
                    });
                });
            }
        });
    });

    if toggle_pin {
        app.update_note_meta(note_id, Some(!note_pinned), None, None);
    }
    if toggle_vis {
        let next = if note_visibility == "org" {
            "private"
        } else {
            "org"
        };
        app.update_note_meta(note_id, None, None, Some(next.to_string()));
    }
    if let Some(rm) = remove_tag {
        let next: Vec<String> = note_tags.iter().filter(|t| *t != &rm).cloned().collect();
        app.update_note_meta(note_id, None, Some(next), None);
    }
    if add_tag {
        let raw = std::mem::take(&mut app.note_tag_draft);
        let clean = raw.trim().trim_start_matches('#').to_string();
        if !clean.is_empty() && !note_tags.iter().any(|t| t == &clean) {
            let mut next = note_tags;
            next.push(clean);
            app.update_note_meta(note_id, None, Some(next), None);
        }
    }
    if let Some(bid) = jump_heading
        && let Some(y) = app.note_canvas.focus_block_y(bid)
    {
        app.note_scroll_guard = None;
        app.pending_note_scroll_y = Some((y - 16.0).max(0.0));
    }
    if let Some(sid) = open_note_id {
        app.select_note(sid);
    }
    if let Some(sid) = link_mention {
        app.convert_unlinked_mention(sid, &note_title);
    }
    if let Some(rid) = toggle_rev_id {
        if app.selected_revision_id == Some(rid) {
            app.selected_revision_id = None;
        } else {
            app.selected_revision_id = Some(rid);
        }
    }
    if let Some(rid) = restore_rev_id {
        app.restore_note_revision(note_id, rid);
    }
}
