//! TimeTagger 风格交互式时间轴画布单元测试、离屏交互测试、截图导出与 SQLite Worker CRUD 测试。

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use chrono::{NaiveDate, Timelike, Utc};
use cpui::{App, Context, Frame, Offscreen, Rect, Sizing, Theme, Ui};
use kejian_core::Id;
use kejian_ui::app::KejianApp;
use kejian_ui::bus::{AppMsg, UiBus, WorkerCmd};
use kejian_ui::state::{
    resolve_block_color, resolve_block_color_source, resolve_block_stripes, BlockKind, ColorSource,
    Tab, TimelineBlock, TimelineColorPrefs, TimelineColorPriority, TimelineColorTab, TimelineRange,
};
use kejian_ui::theme::{
    build_theme, contrast_text_on, format_hex_rgb, legible_tag_color, parse_hex_rgb,
    TIMELINE_COLOR_PALETTE,
};
use kejian_ui::timeline_canvas::{
    aggregate_overview_items, extract_inline_tags, find_gap_around, format_duration_hm,
    parse_duration_input, snap_minute, TimelineCanvasAction, TimelineCanvasState,
    TIMELINE_CANVAS_TAG,
};
use kejian_ui::worker::spawn_worker;

fn make_block(id: u128, date: NaiveDate, s: i32, e: i32, title: &str, running: bool) -> TimelineBlock {
    TimelineBlock {
        id: Id::from_u128(id),
        title: title.into(),
        project: "测试项目".into(),
        project_id: None,
        task_id: None,
        tags: extract_inline_tags(title),
        kind: BlockKind::Actual,
        date,
        day_idx: 0,
        start_min: s,
        end_min: e,
        lane: 0,
        lane_count: 1,
        color: 0x3B63D6,
        color_override: None,
        running,
        pinned: false,
    }
}

struct TimelineHarness {
    canvas: TimelineCanvasState,
    blocks: Vec<TimelineBlock>,
    visible_dates: Vec<NaiveDate>,
    today: NaiveDate,
    now_min: i32,
    theme: Theme,
    dark: bool,
    actions: Vec<TimelineCanvasAction>,
}

impl App for TimelineHarness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.set_theme(self.theme);
        let rev = self.canvas.paint_revision(
            &self.blocks,
            &self.visible_dates,
            self.now_min,
            self.dark,
            0x3B63D6,
        );
        let resp = ui
            .custom_area(TIMELINE_CANVAS_TAG, Sizing::FILL, Sizing::Fixed(520.0))
            .focusable()
            .track_pointer()
            .opaque()
            .revision(rev)
            .response();
        let emitted = self.canvas.handle_ui(
            ui,
            &resp,
            &self.blocks,
            &self.visible_dates,
            self.today,
            self.now_min,
            true,
        );
        self.actions.extend(emitted);
    }

    fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
        if tag == TIMELINE_CANVAS_TAG {
            self.canvas.paint(frame, rect, &self.theme, self.dark);
        }
    }
}

fn write_png(snapshot: &cpui::Snapshot, path: &Path) -> usize {
    let mut rgba = Vec::with_capacity(snapshot.pixels.len() * 4);
    let mut unique = HashSet::new();
    for &px in &snapshot.pixels {
        let r = ((px >> 16) & 0xff) as u8;
        let g = ((px >> 8) & 0xff) as u8;
        let b = (px & 0xff) as u8;
        unique.insert((r, g, b));
        rgba.push(r);
        rgba.push(g);
        rgba.push(b);
        rgba.push(255);
    }
    image::save_buffer(
        path,
        &rgba,
        snapshot.width,
        snapshot.height,
        image::ColorType::Rgba8,
    )
    .expect("save png");
    unique.len()
}

fn min_to_y(canvas: &TimelineCanvasState, plot: Rect, m: f32) -> f32 {
    plot.y + ((m - canvas.view_start_min) / canvas.view_span_min) * plot.h
}

#[test]
fn pure_helpers_tags_snap_gaps_duration_overview_and_zoom() {
    let tags = extract_inline_tags("修复 PR #42 同步 bug #开发 #client1 #开发 ＃文档");
    assert_eq!(tags, vec!["开发", "client1", "文档"]);
    assert!(extract_inline_tags("仅数字 #123 不算标签").is_empty());

    // 磁吸优先于网格对齐
    assert_eq!(snap_minute(603.0, 15, &[600], 8.0), (600, Some(600)));
    assert_eq!(snap_minute(607.0, 5, &[], 8.0), (605, None));
    assert_eq!(snap_minute(603.0, 1, &[], 0.0), (603, None));

    // 时长格式与解析
    assert_eq!(format_duration_hm(29), "0h 29m");
    assert_eq!(format_duration_hm(76), "1h 16m");
    assert_eq!(parse_duration_input("0h 29m"), Some(29));
    assert_eq!(parse_duration_input("1h15m"), Some(75));
    assert_eq!(parse_duration_input("2h"), Some(120));
    assert_eq!(parse_duration_input("45m"), Some(45));
    assert_eq!(parse_duration_input("1:30"), Some(90));
    assert_eq!(parse_duration_input("30"), Some(30));
    assert_eq!(parse_duration_input("0"), None);

    // 填缝算法：两块中间 / 左侧块到现在 / 完全空白
    let d = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
    let blocks = vec![
        make_block(1, d, 540, 600, "晨间 #会议", false),
        make_block(2, d, 660, 720, "编码 #开发", false),
        make_block(3, d, 750, 780, "杂项", false),
    ];
    assert_eq!(find_gap_around(&blocks, d, 630, None), (600, 660));
    assert_eq!(find_gap_around(&blocks, d, 810, Some(840)), (780, 840));
    assert_eq!(find_gap_around(&[], d, 622, None), (615, 645));

    // 总览聚合（含未分类）
    let (total, items) = aggregate_overview_items(&blocks, &[d]);
    assert_eq!(total, (60 + 60 + 30) * 60);
    assert_eq!(items.len(), 3);
    assert!(items.iter().any(|(tg, secs, _, _)| tg == "未分类" && *secs == 1800));

    // 缩放保持锚点不变且限制边界
    let mut canvas = TimelineCanvasState::default();
    let anchor_before = canvas.view_start_min + 0.5 * canvas.view_span_min;
    canvas.zoom_around(2.0, 0.5);
    let anchor_after = canvas.view_start_min + 0.5 * canvas.view_span_min;
    assert!((anchor_before - anchor_after).abs() < 1.0);
    canvas.pan_by_pixels(5000.0, 400.0);
    assert!(canvas.view_start_min + canvas.view_span_min <= 1440.5);
}

#[test]
fn offscreen_day_view_drag_create_resize_move_and_double_click() {
    let d = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
    let mut app = TimelineHarness {
        canvas: TimelineCanvasState::default(),
        blocks: vec![
            make_block(1, d, 9 * 60, 10 * 60, "需求分析 #评审", false),
            make_block(2, d, 11 * 60, 12 * 60, "后端开发 #开发", false),
        ],
        visible_dates: vec![d],
        today: d,
        now_min: 15 * 60,
        theme: build_theme(false, 0x3B63D6, false),
        dark: false,
        actions: Vec::new(),
    };
    let mut target = Offscreen::new(760.0, 520.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    let plot = app.canvas.last_plot_rect();

    // 1. 在竖直轨道空白处（13:00 -> 14:30）拖拽创建区间
    let rail_cx = plot.x + 17.0;
    let y_1300 = min_to_y(&app.canvas, plot, 13.0 * 60.0);
    let y_1430 = min_to_y(&app.canvas, plot, 14.5 * 60.0);
    ctx.input.pointer = Some((rail_cx, y_1300));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    ctx.input.pointer = Some((rail_cx, y_1430));
    ctx.input.pressed = false;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    let created = app.actions.pop().expect("drag-create should emit action");
    match created {
        TimelineCanvasAction::OpenCreateDialog {
            date,
            start_min,
            end_min,
            running,
        } => {
            assert_eq!(date, d);
            assert!(running, "today drag-create defaults to auto-running timer");
            assert!(end_min - start_min >= 75, "expected ~90m span, got {start_min}..{end_min}");
        }
        other => panic!("expected OpenCreateDialog, got {other:?}"),
    }

    // 2. 拖拽块 #1 底边向下磁吸到块 #2 起点附近（11:00）
    let card1 = app.canvas.block_hit_rect(Id::from_u128(1)).expect("card 1");
    let edge_x = card1.x + card1.w * 0.5;
    let edge_y = card1.y + card1.h - 2.0;
    let y_1045 = min_to_y(&app.canvas, plot, 10.75 * 60.0);

    ctx.input.pointer = Some((edge_x, edge_y));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    ctx.input.pointer = Some((edge_x, y_1045));
    ctx.input.pressed = false;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    match app.actions.pop().expect("edge resize should emit action") {
        TimelineCanvasAction::CommitUpdateTime {
            block_id,
            start_min,
            end_min,
            ..
        } => {
            assert_eq!(block_id, Id::from_u128(1));
            assert_eq!(start_min, 9 * 60);
            assert!(end_min > 10 * 60 + 15, "expected extended end_min, got {end_min}");
        }
        other => panic!("expected CommitUpdateTime for resize, got {other:?}"),
    }

    // 3. 拖拽块 #2 主体整体下移到 14:00（保持 60m 时长）
    let card2 = app.canvas.block_hit_rect(Id::from_u128(2)).expect("card 2");
    let c2_cx = card2.x + card2.w * 0.5;
    let c2_cy = card2.y + card2.h * 0.5;
    ctx.input.pointer = Some((c2_cx, c2_cy));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    let y_1430_move = min_to_y(&app.canvas, plot, 14.5 * 60.0);
    ctx.input.pointer = Some((c2_cx, y_1430_move));
    ctx.input.pressed = false;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);

    match app.actions.pop().expect("body move should emit action") {
        TimelineCanvasAction::CommitUpdateTime {
            block_id,
            start_min,
            end_min,
            ..
        } => {
            assert_eq!(block_id, Id::from_u128(2));
            assert_eq!(end_min - start_min, 60, "duration must be preserved on move");
            assert!(start_min >= 13 * 60, "expected block moved later, got {start_min}");
        }
        other => panic!("expected CommitUpdateTime for move, got {other:?}"),
    }

    // 4. 双击块 #1 -> OpenEditDialog；双击 10:00–11:00 空隙 -> 自动填缝
    let card1_again = app.canvas.block_hit_rect(Id::from_u128(1)).expect("card 1");
    let dbl_pt = (card1_again.x + 80.0, card1_again.y + card1_again.h * 0.5);
    for _ in 0..2 {
        ctx.input.pointer = Some(dbl_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
    }
    assert!(
        app.actions
            .iter()
            .any(|a| matches!(a, TimelineCanvasAction::OpenEditDialog { block_id } if *block_id == Id::from_u128(1))),
        "expected OpenEditDialog, got {:?}",
        app.actions
    );
    app.actions.clear();

    let gap_y = min_to_y(&app.canvas, plot, 10.5 * 60.0);
    for _ in 0..2 {
        ctx.input.pointer = Some((rail_cx, gap_y));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
    }
    assert!(
        app.actions.iter().any(|a| matches!(
            a,
            TimelineCanvasAction::OpenCreateDialog {
                start_min: 600,
                end_min: 660,
                ..
            }
        )),
        "expected gap fill [10:00, 11:00], got {:?}",
        app.actions
    );
}

#[test]
fn offscreen_renders_week_and_time_record_modal_light_and_dark() {
    let out_dir = std::env::var_os("KEJIAN_SHOTS_DIR")
        .map(std::path::PathBuf::from);
    if let Some(ref d) = out_dir {
        let _ = std::fs::create_dir_all(d);
    }

    for (dark, mode) in [(false, "light"), (true, "dark")] {
        // Week view
        let mut app = KejianApp::for_demo(Tab::Timeline, dark);
        app.timeline_range = TimelineRange::Week;
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        let uniq: HashSet<u32> = target.snapshot().pixels.iter().copied().collect();
        assert!(uniq.len() > 20);
        if let Some(ref d) = out_dir {
            write_png(target.snapshot(), &d.join(format!("01_timeline_week_{mode}.png")));
        }

        // Day view with custom tag colors, multi-tag stripes & single entry override
        let mut app_d = KejianApp::for_demo(Tab::Timeline, dark);
        let override_id = Id::from_u128(0x6002);
        app_d.set_entry_color_override(override_id, Some(0xEA580C));
        let mut target_d = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx_d = Context::new(build_theme(dark, app_d.settings.accent_seed, false));
        ctx_d.frame(&mut target_d, &mut app_d);
        ctx_d.frame(&mut target_d, &mut app_d);
        let uniq_d: HashSet<u32> = target_d.snapshot().pixels.iter().copied().collect();
        assert!(uniq_d.len() > 20);
        if let Some(ref d) = out_dir {
            write_png(target_d.snapshot(), &d.join(format!("01_timeline_day_colors_{mode}.png")));
        }

        // Day view + New Record Modal (with color swatches & hex picker)
        let mut app_m = KejianApp::for_demo(Tab::Timeline, dark);
        let today = chrono::Local::now().date_naive();
        app_m.open_create_time_record_modal(today, 17 * 60 + 33, 18 * 60 + 2, false);
        app_m.time_record_modal.description = "整理周报并复盘 #开发 #同步".into();
        let mut target_m = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx_m = Context::new(build_theme(dark, app_m.settings.accent_seed, false));
        ctx_m.frame(&mut target_m, &mut app_m);
        std::thread::sleep(Duration::from_millis(350));
        ctx_m.frame(&mut target_m, &mut app_m);
        ctx_m.frame(&mut target_m, &mut app_m);
        let uniq_m: HashSet<u32> = target_m.snapshot().pixels.iter().copied().collect();
        assert!(uniq_m.len() > 20);
        if let Some(ref d) = out_dir {
            write_png(target_m.snapshot(), &d.join(format!("01_timeline_modal_{mode}.png")));
        }

        // Day view + Timeline Colors Manager Modal
        let mut app_c = KejianApp::for_demo(Tab::Timeline, dark);
        app_c.open_timeline_colors_modal(TimelineColorTab::Tags, Some("评审".into()));
        let mut target_c = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx_c = Context::new(build_theme(dark, app_c.settings.accent_seed, false));
        ctx_c.frame(&mut target_c, &mut app_c);
        std::thread::sleep(Duration::from_millis(350));
        ctx_c.frame(&mut target_c, &mut app_c);
        ctx_c.frame(&mut target_c, &mut app_c);
        let uniq_c: HashSet<u32> = target_c.snapshot().pixels.iter().copied().collect();
        assert!(uniq_c.len() > 20);
        if let Some(ref d) = out_dir {
            write_png(target_c.snapshot(), &d.join(format!("01_timeline_colors_modal_{mode}.png")));
        }
    }
}

#[test]
fn timeline_color_resolution_palette_hex_and_stripes() {
    assert_eq!(TIMELINE_COLOR_PALETTE.len(), 12);
    assert_eq!(parse_hex_rgb("#3B63D6"), Some(0x3B63D6));
    assert_eq!(parse_hex_rgb("3b63d6"), Some(0x3B63D6));
    assert_eq!(parse_hex_rgb("#f0a"), Some(0xFF00AA));
    assert_eq!(parse_hex_rgb("xyz"), None);
    assert_eq!(parse_hex_rgb("#12345"), None);
    assert_eq!(format_hex_rgb(0x0D9488), "#0D9488");

    assert_eq!(contrast_text_on(0xFACC15), cpui::Color::hex(0x141A26));
    assert_eq!(contrast_text_on(0x3B63D6), cpui::Color::hex(0xFFFFFF));
    assert_ne!(legible_tag_color(0x111827, true), cpui::Color::hex(0x111827));
    assert_ne!(legible_tag_color(0xFDE047, false), cpui::Color::hex(0xFDE047));

    let tags = vec!["评审".to_string(), "同步".to_string()];
    let mut prefs = TimelineColorPrefs::default();
    prefs.set_tag_color(" #评审 ", 0x7C3AED);
    prefs.set_tag_color("同步", 0x0D9488);
    prefs.unassigned_color = 0x0284C7;
    prefs.planned_color = 0xEA580C;
    prefs.fixed_color = 0x4F46E5;

    // TagFirst: #tag > project > default
    let (c1, s1) = resolve_block_color_source(&prefs, None, BlockKind::Actual, &tags, Some(0xE11D48));
    assert_eq!(c1, 0x7C3AED);
    assert_eq!(s1, ColorSource::Tag("评审".into()));
    assert_eq!(
        resolve_block_stripes(&prefs, None, BlockKind::Actual, &tags, c1),
        vec![0x7C3AED, 0x0D9488]
    );

    // ProjectFirst: project > #tag > default
    prefs.priority = TimelineColorPriority::ProjectFirst;
    let (c2, s2) = resolve_block_color_source(&prefs, None, BlockKind::Actual, &tags, Some(0xE11D48));
    assert_eq!(c2, 0xE11D48);
    assert_eq!(s2, ColorSource::Project);
    assert_eq!(
        resolve_block_stripes(&prefs, None, BlockKind::Actual, &tags, c2),
        vec![0xE11D48]
    );

    // Single entry override wins over everything and suppresses stripes
    prefs.priority = TimelineColorPriority::TagFirst;
    let (c3, s3) =
        resolve_block_color_source(&prefs, Some(0x16A34A), BlockKind::Actual, &tags, Some(0xE11D48));
    assert_eq!(c3, 0x16A34A);
    assert_eq!(s3, ColorSource::EntryOverride);
    assert_eq!(
        resolve_block_stripes(&prefs, Some(0x16A34A), BlockKind::Actual, &tags, c3),
        vec![0x16A34A]
    );

    // Block kind defaults when no override / tag / project
    assert_eq!(resolve_block_color(&prefs, None, BlockKind::Actual, &[], None), 0x0284C7);
    assert_eq!(resolve_block_color(&prefs, None, BlockKind::Planned, &[], None), 0xEA580C);
    assert_eq!(resolve_block_color(&prefs, None, BlockKind::Fixed, &[], None), 0x4F46E5);
}

#[test]
fn worker_time_entry_crud_split_and_soft_delete_roundtrip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("tl.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    let (tx_msg, rx_msg) = std::sync::mpsc::channel();
    let bus = UiBus::new(tx_msg, cpui::Waker::new(|| {}));
    let (worker_tx, handle) = spawn_worker(bus);

    worker_tx
        .send(WorkerCmd::ConnectAndLoad {
            database_url: db_url.clone(),
            active_org_id: None,
        })
        .expect("connect");

    let wait_snapshot = |rx: &std::sync::mpsc::Receiver<AppMsg>| {
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if let Ok(AppMsg::SnapshotLoaded(snap)) = rx.recv_timeout(Duration::from_millis(200)) {
                return snap;
            }
        }
        panic!("timed out waiting for SnapshotLoaded");
    };
    let _ = wait_snapshot(&rx_msg);

    // 1. CreateTimeEntry (60m interval on today UTC)
    let start = Utc::now() - chrono::Duration::minutes(90);
    let end = start + chrono::Duration::minutes(60);
    worker_tx
        .send(WorkerCmd::CreateTimeEntry {
            title: "TimeTagger CRUD 测试 #开发".into(),
            project_id: None,
            task_id: None,
            start,
            end: Some(end),
            color_override: None,
            project_name_hint: None,
            create_linked_task: false,
        })
        .expect("create");
    let snap1 = wait_snapshot(&rx_msg);
    let created = snap1
        .timeline_blocks
        .iter()
        .find(|b| b.title.contains("TimeTagger CRUD"))
        .expect("created block in snapshot");
    let entry_id = created.id;
    assert_eq!(created.tags, vec!["开发"]);

    // 2. UpdateTimeEntry (extend 15m + rename)
    let new_end = end + chrono::Duration::minutes(15);
    worker_tx
        .send(WorkerCmd::UpdateTimeEntry {
            entry_id,
            title: Some("已更新记录 #开发 #同步".into()),
            project_id: None,
            task_id: None,
            start: Some(start),
            end: Some(Some(new_end)),
            color_override: None,
            project_name_hint: None,
            create_linked_task: false,
        })
        .expect("update");
    let snap2 = wait_snapshot(&rx_msg);
    let updated = snap2
        .timeline_blocks
        .iter()
        .find(|b| b.id == entry_id)
        .expect("updated block");
    assert_eq!(updated.tags, vec!["开发", "同步"]);
    assert!(
        (updated.end_min - updated.start_min) >= 70
            || updated.end_min == 1440
            || updated.date != chrono::Local::now().date_naive()
    );

    // 3. SplitTimeEntry at midpoint
    let mid = start + chrono::Duration::minutes(30);
    worker_tx
        .send(WorkerCmd::SplitTimeEntry {
            entry_id,
            split_at: mid,
        })
        .expect("split");
    let snap3 = wait_snapshot(&rx_msg);
    let parts: Vec<_> = snap3
        .timeline_blocks
        .iter()
        .filter(|b| b.title == "已更新记录 #开发 #同步")
        .collect();
    assert_eq!(parts.len(), 2, "split must yield 2 contiguous entries");

    // 4. DeleteTimeEntry (both parts)
    for p in &parts {
        worker_tx
            .send(WorkerCmd::DeleteTimeEntry(p.id))
            .expect("delete");
        let _ = wait_snapshot(&rx_msg);
    }

    worker_tx.send(WorkerCmd::Shutdown).expect("shutdown");
    drop(worker_tx);
    handle.join().expect("join");

    // Confirm soft-deleted rows have deleted_at set and sync_seq == 0
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let db = kejian_core::backend::KejianBackend::connect(&db_url, "verify-tl")
            .await
            .expect("reopen");
        use sea_orm::EntityTrait;
        let all = kejian_core::entities::time_entries::Entity::find()
            .all(db.db())
            .await
            .expect("query entries");
        assert_eq!(all.len(), 2);
        for row in all {
            assert!(row.deleted_at.is_some(), "expected tombstone delete");
            assert_eq!(row.sync_seq, 0, "deleted row must remain dirty for sync");
        }
        let _ = (Utc::now().hour(), Utc::now().minute());
    });
}

#[test]
fn worker_persists_timeline_color_prefs_and_project_color_roundtrip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("tl_colors.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    // Pre-insert a project directly so UpdateProjectColor can be tested
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");

    let wait_snapshot = |rx: &std::sync::mpsc::Receiver<AppMsg>| {
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if let Ok(AppMsg::SnapshotLoaded(snap)) = rx.recv_timeout(Duration::from_millis(200)) {
                return snap;
            }
        }
        panic!("timed out waiting for SnapshotLoaded");
    };

    let (tx_msg, rx_msg) = std::sync::mpsc::channel();
    let bus = UiBus::new(tx_msg, cpui::Waker::new(|| {}));
    let (worker_tx, handle) = spawn_worker(bus);
    worker_tx
        .send(WorkerCmd::ConnectAndLoad {
            database_url: db_url.clone(),
            active_org_id: None,
        })
        .expect("connect");
    let init = wait_snapshot(&rx_msg);
    let org_id = init.active_org_id;

    let project_id = rt.block_on(async {
        use sea_orm::ActiveModelTrait;
        use sea_orm::Set;
        let db = kejian_core::backend::KejianBackend::connect(&db_url, "seed-proj")
            .await
            .expect("open");
        let pid = uuid::Uuid::new_v4();
        let now = Utc::now().naive_utc();
        kejian_core::entities::projects::ActiveModel {
            id: Set(pid),
            name: Set("配色项目".into()),
            color: Set("#3B63D6".into()),
            billable_rate: Set(None),
            is_public: Set(true),
            client_id: Set(None),
            organization_id: Set(org_id),
            is_billable: Set(true),
            estimated_time: Set(None),
            spent_time: Set(0),
            archived_at: Set(None),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            sync_seq: Set(0),
            sync_version: Set(1),
            deleted_at: Set(None),
            last_modified_by: Set(None),
            last_device_id: Set(None),
        }
        .insert(db.db())
        .await
        .expect("insert proj");
        pid
    });

    // Save custom TimelineColorPrefs
    let mut prefs = TimelineColorPrefs::default();
    prefs.priority = TimelineColorPriority::ProjectFirst;
    prefs.set_tag_color("开发", 0x7C3AED);
    prefs.unassigned_color = 0x0284C7;
    prefs.planned_color = 0xEA580C;
    prefs.fixed_color = 0x4F46E5;
    worker_tx
        .send(WorkerCmd::SaveTimelineColorPrefs(prefs))
        .expect("save prefs");
    let s1 = wait_snapshot(&rx_msg);
    assert_eq!(s1.timeline_color_prefs.priority, TimelineColorPriority::ProjectFirst);
    assert_eq!(s1.timeline_color_prefs.tag_color("开发"), Some(0x7C3AED));
    assert_eq!(s1.timeline_color_prefs.fixed_color, 0x4F46E5);

    // Update project color
    worker_tx
        .send(WorkerCmd::UpdateProjectColor {
            project_id,
            color_hex: "#0d9488".into(),
        })
        .expect("update proj color");
    let s2 = wait_snapshot(&rx_msg);
    assert_eq!(
        s2.projects.iter().find(|p| p.id == project_id).map(|p| p.color),
        Some(0x0D9488)
    );

    // Create entry with explicit color_override & verify Split preserves it
    let start = Utc::now() - chrono::Duration::minutes(90);
    let end = start + chrono::Duration::minutes(60);
    worker_tx
        .send(WorkerCmd::CreateTimeEntry {
            title: "覆盖颜色测试 #开发".into(),
            project_id: Some(project_id),
            task_id: None,
            start,
            end: Some(end),
            color_override: Some(0xE11D48),
            project_name_hint: None,
            create_linked_task: false,
        })
        .expect("create colored entry");
    let s3 = wait_snapshot(&rx_msg);
    let created = s3
        .timeline_blocks
        .iter()
        .find(|b| b.title.contains("覆盖颜色测试"))
        .expect("created colored block");
    assert_eq!(created.color, 0xE11D48);
    assert_eq!(created.color_override, Some(0xE11D48));

    let orig_id = created.id;
    let mid = start + chrono::Duration::minutes(30);
    worker_tx
        .send(WorkerCmd::SplitTimeEntry {
            entry_id: orig_id,
            split_at: mid,
        })
        .expect("split colored");
    let s4 = wait_snapshot(&rx_msg);
    let parts: Vec<_> = s4
        .timeline_blocks
        .iter()
        .filter(|b| b.title == "覆盖颜色测试 #开发")
        .collect();
    assert_eq!(parts.len(), 2);
    for p in &parts {
        assert_eq!(p.color, 0xE11D48, "both split segments keep override color");
        assert_eq!(p.color_override, Some(0xE11D48));
    }

    worker_tx.send(WorkerCmd::Shutdown).expect("shutdown");
    drop(worker_tx);
    handle.join().expect("join");

    // Verify Plan B storage directly in SQLite:
    // 1) time_entries.color holds "#E11D48" on both rows;
    // 2) settings["timeline.color_prefs"] uses deterministic UUIDv5 and has NO entry_colors key.
    rt.block_on(async {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let db = kejian_core::backend::KejianBackend::connect(&db_url, "verify-planb")
            .await
            .expect("open verify");
        let rows = kejian_core::entities::time_entries::Entity::find()
            .filter(kejian_core::entities::time_entries::Column::OrganizationId.eq(org_id))
            .all(db.db())
            .await
            .expect("query time_entries");
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.color.as_deref(), Some("#E11D48"));
        }
        let srow = kejian_core::entities::settings::Entity::find()
            .filter(
                kejian_core::entities::settings::Column::Key
                    .eq(kejian_core::timeline_colors::TIMELINE_COLOR_PREFS_KEY),
            )
            .filter(kejian_core::entities::settings::Column::Scope.eq("synced"))
            .filter(kejian_core::entities::settings::Column::OrganizationId.eq(org_id))
            .one(db.db())
            .await
            .expect("query setting")
            .expect("setting exists");
        assert_eq!(
            srow.id,
            kejian_core::timeline_colors::synced_setting_id(
                org_id,
                kejian_core::timeline_colors::TIMELINE_COLOR_PREFS_KEY
            )
        );
        assert!(
            srow.value_json.get("entry_colors").is_none(),
            "slim settings JSON must not contain entry_colors: {}",
            srow.value_json
        );
    });

    // Reconnect a brand new worker and confirm full DB persistence + ClearAllTimeEntryColors
    let (tx2, rx2) = std::sync::mpsc::channel();
    let bus2 = UiBus::new(tx2, cpui::Waker::new(|| {}));
    let (worker_tx2, handle2) = spawn_worker(bus2);
    worker_tx2
        .send(WorkerCmd::ConnectAndLoad {
            database_url: db_url.clone(),
            active_org_id: None,
        })
        .expect("reconnect");
    let s5 = wait_snapshot(&rx2);
    assert_eq!(s5.timeline_color_prefs.priority, TimelineColorPriority::ProjectFirst);
    assert_eq!(s5.timeline_color_prefs.tag_color("开发"), Some(0x7C3AED));
    assert_eq!(s5.timeline_color_prefs.unassigned_color, 0x0284C7);
    assert_eq!(s5.timeline_color_prefs.planned_color, 0xEA580C);
    assert_eq!(s5.timeline_color_prefs.fixed_color, 0x4F46E5);
    assert_eq!(
        s5.projects.iter().find(|p| p.id == project_id).map(|p| p.color),
        Some(0x0D9488)
    );
    let reloaded_parts: Vec<_> = s5
        .timeline_blocks
        .iter()
        .filter(|b| b.title == "覆盖颜色测试 #开发")
        .collect();
    assert_eq!(reloaded_parts.len(), 2);
    for p in &reloaded_parts {
        assert_eq!(p.color, 0xE11D48);
        assert_eq!(p.color_override, Some(0xE11D48));
    }

    // Clear all entry color overrides -> blocks revert to ProjectFirst project color (0x0D9488)
    worker_tx2
        .send(WorkerCmd::ClearAllTimeEntryColors)
        .expect("clear all overrides");
    let s6 = wait_snapshot(&rx2);
    let cleared_parts: Vec<_> = s6
        .timeline_blocks
        .iter()
        .filter(|b| b.title == "覆盖颜色测试 #开发")
        .collect();
    assert_eq!(cleared_parts.len(), 2);
    for p in &cleared_parts {
        assert_eq!(p.color_override, None);
        assert_eq!(p.color, 0x0D9488);
    }

    worker_tx2.send(WorkerCmd::Shutdown).expect("shutdown2");
    drop(worker_tx2);
    handle2.join().expect("join2");

    rt.block_on(async {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let db = kejian_core::backend::KejianBackend::connect(&db_url, "verify-cleared")
            .await
            .expect("open verify cleared");
        let rows = kejian_core::entities::time_entries::Entity::find()
            .filter(kejian_core::entities::time_entries::Column::OrganizationId.eq(org_id))
            .all(db.db())
            .await
            .expect("query entries");
        assert!(rows.iter().all(|r| r.color.is_none()));
    });
}

#[test]
fn focus_minute_centers_current_time_and_handles_panoramic_and_edges() {
    let mut canvas = TimelineCanvasState::default();
    canvas.view_start_min = 60.0;
    canvas.view_span_min = 360.0;

    // 缩放窗口内定位：保持当前跨度并居中到 19:04 (1144)
    canvas.focus_minute(1144.0);
    assert!((canvas.view_span_min - 360.0).abs() < 1e-3);
    assert!((canvas.view_start_min - 964.0).abs() < 1e-3);

    // 24h 全景视图定位：自动收窄到 8 小时 (480) 聚焦窗口并居中到 19:04
    canvas.fit_full_day();
    assert!((canvas.view_span_min - 1440.0).abs() < 1e-3);
    canvas.focus_minute(1144.0);
    assert!((canvas.view_span_min - 480.0).abs() < 1e-3);
    assert!((canvas.view_start_min - 904.0).abs() < 1e-3);

    // 日边界夹紧
    canvas.focus_minute(10.0);
    assert!((canvas.view_start_min - 0.0).abs() < 1e-3);
    canvas.focus_minute(1430.0);
    assert!((canvas.view_start_min + canvas.view_span_min - 1440.0).abs() < 1e-3);

    // 非法浮点输入保持视口不变
    let prev_start = canvas.view_start_min;
    let prev_span = canvas.view_span_min;
    canvas.focus_minute(f32::NAN);
    assert_eq!(canvas.view_start_min, prev_start);
    assert_eq!(canvas.view_span_min, prev_span);
}

#[test]
fn ensure_minute_visible_keeps_daytime_and_jumps_outside_or_near_edges() {
    // 默认 07:30..19:00（450..1140）
    let mut canvas = TimelineCanvasState::default();
    canvas.ensure_minute_visible(600.0); // 10:00 舒适区内 → 不动
    assert!((canvas.view_start_min - 450.0).abs() < 1e-3);
    assert!((canvas.view_span_min - 690.0).abs() < 1e-3);

    // 22:04（1324）位于视口外 → 定位至日末包含 22:04（750..1440）
    canvas.ensure_minute_visible(22.0 * 60.0 + 4.0);
    assert!((canvas.view_start_min - 750.0).abs() < 1e-3);
    assert!((canvas.view_start_min + canvas.view_span_min - 1440.0).abs() < 1e-3);

    // 凌晨 01:30（90）位于视口外 → 定位至日初（0..690）
    canvas.ensure_minute_visible(90.0);
    assert!((canvas.view_start_min - 0.0).abs() < 1e-3);
    assert!((canvas.view_span_min - 690.0).abs() < 1e-3);

    // 贴近默认底边 18:30（1110 > 1140 - 60）→ 居中显示 18:30
    let mut edge_canvas = TimelineCanvasState::default();
    edge_canvas.ensure_minute_visible(1110.0);
    let mid = edge_canvas.view_start_min + edge_canvas.view_span_min * 0.5;
    assert!((mid - 1095.0).abs() <= 15.5, "expected near-edge jump to center 18:30, mid={mid}");
}

#[test]
fn worker_links_note_todos_and_task_notes_into_task_vm() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("note_task_links.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    let (tx_msg, rx_msg) = std::sync::mpsc::channel();
    let bus = UiBus::new(tx_msg, cpui::Waker::new(|| {}));
    let (worker_tx, handle) = spawn_worker(bus);
    worker_tx
        .send(WorkerCmd::ConnectAndLoad {
            database_url: db_url,
            active_org_id: None,
        })
        .expect("connect");

    let wait_snapshot = |rx: &std::sync::mpsc::Receiver<AppMsg>| {
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if let Ok(AppMsg::SnapshotLoaded(snap)) = rx.recv_timeout(Duration::from_millis(200)) {
                return snap;
            }
        }
        panic!("timed out waiting for SnapshotLoaded");
    };
    let wait_note_created = |rx: &std::sync::mpsc::Receiver<AppMsg>| {
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        let mut created_id = None;
        while std::time::Instant::now() < dl {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(AppMsg::NoteCreated { note_id, .. }) => created_id = Some(note_id),
                Ok(AppMsg::SnapshotLoaded(snap)) => {
                    if let Some(nid) = created_id {
                        return (nid, snap);
                    }
                }
                _ => {}
            }
        }
        panic!("timed out waiting for NoteCreated + SnapshotLoaded");
    };

    let wait_note_saved_and_snapshot = |rx: &std::sync::mpsc::Receiver<AppMsg>, target: uuid::Uuid| {
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        let mut saved_body = None;
        while std::time::Instant::now() < dl {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(AppMsg::NoteSaved {
                    note_id, new_body, ..
                }) if note_id == target => {
                    saved_body = Some(new_body);
                }
                Ok(AppMsg::SnapshotLoaded(snap)) => {
                    if let Some(body) = saved_body {
                        return (body, snap);
                    }
                }
                _ => {}
            }
        }
        panic!("timed out waiting for NoteSaved + SnapshotLoaded");
    };

    let _ = wait_snapshot(&rx_msg);

    // 1. 创建笔记并写入带 +项目 / 估时 / 截止 的待办
    worker_tx
        .send(WorkerCmd::CreateNote {
            title: "周会纪要".into(),
            project_id: None,
            parent_note_id: None,
            is_folder: false,
        })
        .expect("create note");
    let (note_id, _) = wait_note_created(&rx_msg);

    worker_tx
        .send(WorkerCmd::SaveNote {
            note_id,
            body: "# 周会纪要\n\n- [ ] 跟进接口联调 +重构 30m !2026-12-31\n".into(),
            auto_extract: true,
            save_token: 1,
            silent: false,
        })
        .expect("save note");
    let (note_after_create, snap1) = wait_note_saved_and_snapshot(&rx_msg, note_id);
    let todo = snap1
        .tasks
        .iter()
        .find(|t| t.title == "跟进接口联调")
        .expect("extracted task from note");
    assert_eq!(todo.linked_notes, vec!["周会纪要"]);
    assert_eq!(todo.project_name, "重构");
    assert_eq!(todo.estimate_minutes, 30);
    assert_eq!(todo.due_label.as_deref(), Some("2026-12-31"));

    // 2. Super Productivity 快速添加（置顶 + 关联备注）
    worker_tx
        .send(WorkerCmd::CreateTaskQuick(kejian_ui::bus::QuickTaskInput {
            title: "压测同步".into(),
            project_id: None,
            project_name_hint: None,
            scheduled_date: None,
            scheduled_at: None,
            deadline: None,
            priority: None,
            estimate_minutes: Some(45),
            spent_minutes: None,
            recurrence_rule: None,
            note_body: Some("压测细节记录".into()),
            add_to_top: true,
            time_range: None,
            tags: vec![],
        }))
        .expect("quick task");
    let snap2 = wait_snapshot(&rx_msg);
    assert_eq!(snap2.tasks[0].title, "压测同步", "add_to_top must place task first");
    assert_eq!(snap2.tasks[0].linked_notes, vec!["压测同步"]);

    // 3. 普通任务点击「新建关联笔记」写入 notes.task_id
    worker_tx
        .send(WorkerCmd::CreateTask {
            title: "普通任务".into(),
            project_id: None,
            estimate_minutes: None,
        })
        .expect("create task");
    let snap3 = wait_snapshot(&rx_msg);
    let normal_id = snap3
        .tasks
        .iter()
        .find(|t| t.title == "普通任务")
        .expect("normal task")
        .id;
    worker_tx
        .send(WorkerCmd::CreateLinkedTaskNote {
            task_id: normal_id,
            title: "普通任务".into(),
            project_id: None,
            parent_note_id: None,
        })
        .expect("create linked task note");
    let (_, snap4) = wait_note_created(&rx_msg);
    let normal_after = snap4
        .tasks
        .iter()
        .find(|t| t.id == normal_id)
        .expect("normal task reloaded");
    assert_eq!(normal_after.linked_notes, vec!["普通任务"]);

    // 4. P1-8 & P1-9: 笔记行改标题/估时同步到任务；任务标完成增量回写笔记 `[x]`（零全量重载），再编辑笔记正文不得翻回 Todo
    assert!(note_after_create.contains("^t_"), "anchor missing: {note_after_create}");
    let edited_body = note_after_create
        .replace("跟进接口联调", "联调已完成待验收")
        .replace("30m", "45m");
    worker_tx
        .send(WorkerCmd::SaveNote {
            note_id,
            body: edited_body,
            auto_extract: true,
            save_token: 2,
            silent: false,
        })
        .expect("update note task title");
    let (_, snap5) = wait_note_saved_and_snapshot(&rx_msg, note_id);
    let todo_updated = snap5
        .tasks
        .iter()
        .find(|t| t.id == todo.id)
        .expect("updated task");
    assert_eq!(todo_updated.title, "联调已完成待验收");
    assert_eq!(todo_updated.estimate_minutes, 45);

    worker_tx
        .send(WorkerCmd::SetTaskStatus {
            task_id: todo.id,
            status: kejian_core::TaskStatus::Done,
        })
        .expect("complete linked task");
    let (note_after_done, snap6) = wait_note_saved_and_snapshot(&rx_msg, note_id);
    assert!(snap6.notes_unchanged, "SetTaskStatus must keep notes_unchanged=true via incremental NoteSaved");
    assert!(
        note_after_done.contains("[x]") || note_after_done.contains("done=\"true\"") || note_after_done.contains("checked=\"true\""),
        "expected task completion writeback in note body: {note_after_done}"
    );
    worker_tx
        .send(WorkerCmd::SaveNote {
            note_id,
            body: note_after_done.replace("联调已完成待验收", "联调已彻底归档"),
            auto_extract: true,
            save_token: 3,
            silent: false,
        })
        .expect("resave note after task done");
    let (_, snap7) = wait_note_saved_and_snapshot(&rx_msg, note_id);
    let todo_final = snap7
        .tasks
        .iter()
        .find(|t| t.id == todo.id)
        .expect("final task");
    assert_eq!(todo_final.title, "联调已彻底归档");
    assert_eq!(todo_final.status, kejian_core::TaskStatus::Done, "resave must not flip Done back to Todo");

    // 5. API 访问令牌：创建 → 一次性明文回传 + 安全前缀入快照 → 吊销后移除
    worker_tx
        .send(WorkerCmd::CreateApiToken {
            name: "MacBook MCP".into(),
            scopes: vec!["read".into(), "create".into()],
        })
        .expect("create api token");
    let mut issued_secret: Option<String> = None;
    let mut snap_with_tok = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match rx_msg.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(AppMsg::ApiTokenIssued {
                name,
                access_token,
                expires_at,
            }) => {
                assert_eq!(name, "MacBook MCP");
                assert!(!access_token.is_empty());
                assert!(!expires_at.is_empty());
                issued_secret = Some(access_token);
            }
            Ok(AppMsg::SnapshotLoaded(s)) => {
                snap_with_tok = Some(*s);
                if issued_secret.is_some() {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let secret = issued_secret.expect("ApiTokenIssued event");
    let snap8 = snap_with_tok.expect("snapshot with token");
    let tok_vm = snap8
        .api_tokens
        .iter()
        .find(|t| t.name == "MacBook MCP")
        .expect("created token in snapshot");
    assert_ne!(tok_vm.hint, secret, "snapshot must never expose plaintext token");
    assert_eq!(tok_vm.scopes, vec!["read", "create"]);

    let created_id = tok_vm.id.clone();
    worker_tx
        .send(WorkerCmd::RevokeApiToken {
            token_id: created_id.clone(),
        })
        .expect("revoke api token");
    let snap9 = wait_snapshot(&rx_msg);
    assert!(
        snap9.api_tokens.iter().all(|t| t.id != created_id),
        "revoked token must disappear from snapshot"
    );

    worker_tx.send(WorkerCmd::Shutdown).expect("shutdown");
    drop(worker_tx);
    handle.join().expect("join");
}

#[test]
fn empty_single_click_does_not_open_create_dialog_while_drag_does() {
    struct SingleCanvasApp {
        canvas: TimelineCanvasState,
        date: NaiveDate,
        actions: Vec<TimelineCanvasAction>,
    }
    impl cpui::App for SingleCanvasApp {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let resp = ui
                .custom_area(TIMELINE_CANVAS_TAG, cpui::Sizing::FILL, cpui::Sizing::FILL)
                .focusable()
                .track_pointer()
                .opaque()
                .response();
            self.actions.extend(self.canvas.handle_ui(
                ui,
                &resp,
                &[],
                &[self.date],
                self.date,
                600,
                true,
            ));
        }
        fn paint(&mut self, tag: u32, frame: &mut cpui::Frame<'_>, rect: cpui::Rect) {
            if tag == TIMELINE_CANVAS_TAG {
                let theme = build_theme(false, 0x3B63D6, false);
                self.canvas.paint(frame, rect, &theme, false);
            }
        }
    }

    let date = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let mut app = SingleCanvasApp {
        canvas: TimelineCanvasState::default(),
        date,
        actions: Vec::new(),
    };
    let mut target = Offscreen::new(760.0, 520.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(build_theme(false, 0x3B63D6, false));
    ctx.frame(&mut target, &mut app);

    // 1. 纯单击空白处（位移 0px）不得弹出新建时间记录弹窗
    app.actions.clear();
    ctx.input.pointer = Some((260.0, 220.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    assert!(
        !app.actions
            .iter()
            .any(|a| matches!(a, TimelineCanvasAction::OpenCreateDialog { .. })),
        "single click on empty timeline must not open create dialog: {:?}",
        app.actions
    );

    // 2. 拖拽超过 4px 阈值后释放，应正常发出 OpenCreateDialog
    app.actions.clear();
    ctx.input.pointer = Some((260.0, 220.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.pointer = Some((260.0, 300.0));
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    assert!(
        app.actions
            .iter()
            .any(|a| matches!(a, TimelineCanvasAction::OpenCreateDialog { .. })),
        "dragging >4px on empty timeline must open create dialog: {:?}",
        app.actions
    );
}

#[test]
fn assign_day_lanes_all_kinds_clusters_and_determinism() {
    use kejian_ui::timeline_canvas::assign_day_lanes_all_kinds;

    let d = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
    let mk = |id: u128, kind: BlockKind, s: i32, e: i32| TimelineBlock {
        id: Id::from_u128(id),
        title: format!("blk-{id}"),
        project: "测试".into(),
        project_id: None,
        task_id: None,
        tags: vec![],
        kind,
        date: d,
        day_idx: 4,
        start_min: s,
        end_min: e,
        lane: 0,
        lane_count: 1,
        color: 0x3B63D6,
        color_override: None,
        running: false,
        pinned: false,
    };

    let order1 = vec![
        mk(1, BlockKind::Actual, 8 * 60 + 15, 12 * 60 + 45),
        mk(2, BlockKind::Actual, 12 * 60 + 25, 12 * 60 + 35),
        mk(3, BlockKind::Planned, 12 * 60 + 35, 13 * 60),
        mk(4, BlockKind::Fixed, 15 * 60, 16 * 60),
    ];
    let mut b1 = order1.clone();
    let mut b2 = vec![order1[3].clone(), order1[2].clone(), order1[0].clone(), order1[1].clone()];
    assign_day_lanes_all_kinds(&mut b1);
    assign_day_lanes_all_kinds(&mut b2);

    let find_lane = |list: &[TimelineBlock], id: u128| {
        let blk = list.iter().find(|b| b.id == Id::from_u128(id)).unwrap();
        (blk.lane, blk.lane_count)
    };
    for id in [1u128, 2, 3, 4] {
        assert_eq!(find_lane(&b1, id), find_lane(&b2, id), "lane must be order-independent");
    }
    // 1/2/3 为重叠连通簇：2 与 3 不重叠可复用 lane 1；1 占 lane 0；4 独立保持全宽
    assert_eq!(find_lane(&b1, 1), (0, 2));
    assert_eq!(find_lane(&b1, 2), (1, 2));
    assert_eq!(find_lane(&b1, 3), (1, 2));
    assert_eq!(find_lane(&b1, 4), (0, 1));
}

#[test]
fn overlapping_day_cards_split_columns_without_vertical_jump_or_jitter() {
    use kejian_ui::timeline_canvas::assign_day_lanes_all_kinds;

    let d = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
    let mut blocks = vec![
        make_block(10, d, 8 * 60 + 15, 12 * 60 + 45, "同步问题", false),
        make_block(11, d, 12 * 60 + 25, 12 * 60 + 35, "优化关联+刻简", true),
    ];
    assign_day_lanes_all_kinds(&mut blocks);

    let mut app = TimelineHarness {
        canvas: TimelineCanvasState::default(),
        blocks,
        visible_dates: vec![d],
        today: d,
        now_min: 12 * 60 + 35,
        theme: build_theme(false, 0x3B63D6, false),
        dark: false,
        actions: Vec::new(),
    };
    let mut target = Offscreen::new(400.0, 560.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(app.theme);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    let c_long = app.canvas.block_hit_rect(Id::from_u128(10)).expect("long card");
    let c_short = app.canvas.block_hit_rect(Id::from_u128(11)).expect("short card");
    let r_short = app.canvas.block_rail_rect(Id::from_u128(11)).expect("short rail");

    // 水平分栏互不重叠，且短运行块紧贴 12:25，不再被推到 12:45 长块下方
    assert!(
        c_long.x + c_long.w <= c_short.x + 0.5 || c_short.x + c_short.w <= c_long.x + 0.5,
        "overlapping cards must split into side-by-side columns: long={c_long:?}, short={c_short:?}"
    );
    assert!(
        (c_short.y - r_short.y).abs() < 24.0,
        "short running card must align near 12:25 instead of being pushed below 12:45: card={c_short:?}, rail={r_short:?}"
    );

    // 连续多帧悬停切换不得引起卡片纵向跳动
    let y_base = (c_long.y, c_short.y);
    for ptr in [
        Some((c_short.x + 10.0, c_short.y + 10.0)),
        Some((c_long.x + 10.0, c_long.y + 10.0)),
        None,
        Some((c_short.x + 20.0, c_short.y + 12.0)),
    ] {
        ctx.input.pointer = ptr;
        ctx.frame(&mut target, &mut app);
        let cl = app.canvas.block_hit_rect(Id::from_u128(10)).unwrap();
        let cs = app.canvas.block_hit_rect(Id::from_u128(11)).unwrap();
        assert!((cl.y - y_base.0).abs() < 0.01 && (cs.y - y_base.1).abs() < 0.01);
    }
}

#[test]
fn worker_timeline_task_linkage_and_schedule_semantics() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("link_test.sqlite");
    let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

    let (tx_msg, rx_msg) = std::sync::mpsc::channel();
    let bus = UiBus::new(tx_msg, cpui::Waker::new(|| {}));
    let (worker_tx, handle) = spawn_worker(bus);

    let wait_snapshot = |rx: &std::sync::mpsc::Receiver<AppMsg>| {
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if let Ok(AppMsg::SnapshotLoaded(snap)) = rx.recv_timeout(Duration::from_millis(200)) {
                return snap;
            }
        }
        panic!("timed out waiting for SnapshotLoaded");
    };

    worker_tx
        .send(WorkerCmd::ConnectAndLoad {
            database_url: db_url,
            active_org_id: None,
        })
        .expect("connect");
    let _ = wait_snapshot(&rx_msg);

    let now_loc = chrono::Local::now();
    let today = now_loc.date_naive();
    let start_a = chrono::TimeZone::from_local_datetime(
        &chrono::Local,
        &today.and_hms_opt(8, 15, 0).unwrap(),
    )
    .unwrap()
    .with_timezone(&Utc);
    let end_a = chrono::TimeZone::from_local_datetime(
        &chrono::Local,
        &today.and_hms_opt(12, 45, 0).unwrap(),
    )
    .unwrap()
    .with_timezone(&Utc);

    // 1. CreateTimeEntry(create_linked_task: true) 自动建 Todo 任务且出现在今日聚焦、不生成重复 Planned 块
    worker_tx
        .send(WorkerCmd::CreateTimeEntry {
            title: "同步问题".into(),
            project_id: None,
            task_id: None,
            start: start_a,
            end: Some(end_a),
            color_override: None,
            project_name_hint: None,
            create_linked_task: true,
        })
        .expect("create linked");
    let s1 = wait_snapshot(&rx_msg);
    let t_sync = s1
        .tasks
        .iter()
        .find(|t| t.title == "同步问题")
        .expect("linked task created");
    assert_eq!(t_sync.status, kejian_core::TaskStatus::Todo);
    assert!(t_sync.today, "linked task must be visible in Today scope");
    assert_eq!(t_sync.spent_minutes, 270);
    let te_sync = s1
        .timeline_blocks
        .iter()
        .find(|b| b.kind == BlockKind::Actual && b.title == "同步问题")
        .expect("actual block");
    assert_eq!(te_sync.task_id, Some(t_sync.id));
    assert!(
        !s1.timeline_blocks
            .iter()
            .any(|b| b.kind == BlockKind::Planned && b.task_id == Some(t_sync.id)),
        "must not emit duplicate Planned block for actual entry"
    );

    // 2. 再次同名 CreateTimeEntry 复用同一未完成任务，不建重名脏任务
    worker_tx
        .send(WorkerCmd::CreateTimeEntry {
            title: "同步问题".into(),
            project_id: None,
            task_id: None,
            start: start_a + chrono::Duration::hours(5),
            end: Some(start_a + chrono::Duration::hours(6)),
            color_override: None,
            project_name_hint: None,
            create_linked_task: true,
        })
        .expect("create dup");
    let s2 = wait_snapshot(&rx_msg);
    let dup_cnt = s2.tasks.iter().filter(|t| t.title == "同步问题").count();
    assert_eq!(dup_cnt, 1, "must reuse existing open task");
    let t_sync2 = s2.tasks.iter().find(|t| t.title == "同步问题").unwrap();
    assert_eq!(t_sync2.spent_minutes, 330);

    // 3. 未关联记录可通过 PromoteTimeEntryToTask 一键提升到待办清单
    worker_tx
        .send(WorkerCmd::CreateTimeEntry {
            title: "旧未关联记录".into(),
            project_id: None,
            task_id: None,
            start: start_a + chrono::Duration::hours(7),
            end: Some(start_a + chrono::Duration::hours(7) + chrono::Duration::minutes(30)),
            color_override: None,
            project_name_hint: None,
            create_linked_task: false,
        })
        .expect("create bare");
    let s3 = wait_snapshot(&rx_msg);
    assert!(!s3.tasks.iter().any(|t| t.title == "旧未关联记录"));
    let bare_id = s3
        .timeline_blocks
        .iter()
        .find(|b| b.title == "旧未关联记录")
        .unwrap()
        .id;
    worker_tx
        .send(WorkerCmd::PromoteTimeEntryToTask { entry_id: bare_id })
        .expect("promote");
    let s4 = wait_snapshot(&rx_msg);
    let t_bare = s4
        .tasks
        .iter()
        .find(|t| t.title == "旧未关联记录")
        .expect("promoted task");
    assert_eq!(t_bare.spent_minutes, 30);

    // 4. CreateTaskQuick 带 time_range 同时产出任务与关联工时记录
    worker_tx
        .send(WorkerCmd::CreateTaskQuick(kejian_ui::bus::QuickTaskInput {
            title: "区间待办".into(),
            project_id: None,
            project_name_hint: None,
            scheduled_date: Some(today),
            scheduled_at: None,
            deadline: None,
            priority: Some(700),
            estimate_minutes: None,
            spent_minutes: None,
            recurrence_rule: None,
            note_body: None,
            add_to_top: false,
            time_range: Some(kejian_core::TimeRange {
                start: start_a + chrono::Duration::hours(8),
                end: start_a + chrono::Duration::hours(9),
            }),
            tags: vec![],
        }))
        .expect("quick range task");
    let s5 = wait_snapshot(&rx_msg);
    let t_rng = s5
        .tasks
        .iter()
        .find(|t| t.title == "区间待办")
        .expect("task from range quick add");
    assert_eq!(t_rng.spent_minutes, 60);
    assert!(s5
        .timeline_blocks
        .iter()
        .any(|b| b.kind == BlockKind::Actual && b.task_id == Some(t_rng.id)));

    // 5. ScheduleTask 写入单一 Planned 块且重复排入原地更新、不写假 Actual 工时
    let actual_before = s5
        .timeline_blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Actual)
        .count();
    let sched_s1 = start_a + chrono::Duration::hours(9);
    let sched_e1 = sched_s1 + chrono::Duration::minutes(30);
    worker_tx
        .send(WorkerCmd::ScheduleTask {
            task_id: t_bare.id,
            start: sched_s1,
            end: sched_e1,
            pin: true,
        })
        .expect("schedule 1");
    let s6 = wait_snapshot(&rx_msg);
    assert_eq!(
        s6.timeline_blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Actual)
            .count(),
        actual_before,
        "ScheduleTask must never create fake Actual time entry"
    );
    assert_eq!(
        s6.timeline_blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Planned && b.task_id == Some(t_bare.id))
            .count(),
        1
    );
    worker_tx
        .send(WorkerCmd::ScheduleTask {
            task_id: t_bare.id,
            start: sched_s1 + chrono::Duration::minutes(30),
            end: sched_e1 + chrono::Duration::minutes(30),
            pin: true,
        })
        .expect("schedule 2");
    let s7 = wait_snapshot(&rx_msg);
    assert_eq!(
        s7.timeline_blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Planned && b.task_id == Some(t_bare.id))
            .count(),
        1,
        "rescheduling same task must update in place"
    );
    worker_tx
        .send(WorkerCmd::UnscheduleTask { task_id: t_bare.id })
        .expect("unschedule");
    let s8 = wait_snapshot(&rx_msg);
    assert!(!s8
        .timeline_blocks
        .iter()
        .any(|b| b.kind == BlockKind::Planned && b.task_id == Some(t_bare.id)));

    // 6. StartTimer 绑定 Todo 任务自动推进为 Doing
    worker_tx
        .send(WorkerCmd::StartTimer {
            title: "旧未关联记录".into(),
            project_id: None,
            task_id: Some(t_bare.id),
            project_name_hint: None,
            create_linked_task: false,
        })
        .expect("start timer on todo");
    let s9 = wait_snapshot(&rx_msg);
    let t_doing = s9.tasks.iter().find(|t| t.id == t_bare.id).unwrap();
    assert_eq!(t_doing.status, kejian_core::TaskStatus::Doing);

    worker_tx.send(WorkerCmd::Shutdown).expect("shutdown");
    drop(worker_tx);
    handle.join().expect("join");
}
