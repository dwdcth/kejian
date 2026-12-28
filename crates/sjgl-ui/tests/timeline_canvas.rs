//! TimeTagger 风格交互式时间轴画布单元测试、离屏交互测试、截图导出与 SQLite Worker CRUD 测试。

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use chrono::{NaiveDate, Timelike, Utc};
use cpui::{App, Context, Frame, Offscreen, Rect, Sizing, Theme, Ui};
use sjgl_core::Id;
use sjgl_ui::app::SjglApp;
use sjgl_ui::bus::{AppMsg, UiBus, WorkerCmd};
use sjgl_ui::state::{BlockKind, Tab, TimelineBlock, TimelineRange};
use sjgl_ui::theme::build_theme;
use sjgl_ui::timeline_canvas::{
    aggregate_overview_items, extract_inline_tags, find_gap_around, format_duration_hm,
    parse_duration_input, snap_minute, TimelineCanvasAction, TimelineCanvasState,
    TIMELINE_CANVAS_TAG,
};
use sjgl_ui::worker::spawn_worker;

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
            assert!(!running);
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
    let out_dir = std::env::var_os("SJGL_SHOTS_DIR").map(std::path::PathBuf::from);
    if let Some(ref d) = out_dir {
        let _ = std::fs::create_dir_all(d);
    }

    for (dark, mode) in [(false, "light"), (true, "dark")] {
        // Week view
        let mut app = SjglApp::for_demo(Tab::Timeline, dark);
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

        // Day view + New Record Modal
        let mut app_m = SjglApp::for_demo(Tab::Timeline, dark);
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
    }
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
            start: Some(start),
            end: Some(Some(new_end)),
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
        let db = sjgl_core::backend::SjglBackend::connect(&db_url, "verify-tl")
            .await
            .expect("reopen");
        use sea_orm::EntityTrait;
        let all = sjgl_core::entities::time_entries::Entity::find()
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
