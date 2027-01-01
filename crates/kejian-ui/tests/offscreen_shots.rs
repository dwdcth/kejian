//! 离屏 PNG 视觉回归测试套件（无需显示器，1280×800）。
//!
//! - 导出全部 8 视图 × 明/暗主题（16 张 PNG）；
//! - 导出同步冲突裁决弹窗与 AI 写操作确认弹窗（明/暗各 2 张，共 4 张 PNG；先等待 350ms 让淡入动画稳定）；
//! - 优先写入 `KEJIAN_SHOTS_DIR`（若设置），否则写入 `std::env::temp_dir()` 下独立临时目录（绝不触碰 `~` 或仓库根目录）；
//! - 每帧断言去重颜色数 > 20 且 PNG 文件非空。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cpui::{Context, Offscreen};
use kejian_ui::app::KejianApp;
use kejian_ui::state::{SettingsSubTab, Tab};
use kejian_ui::theme::build_theme;

fn shots_output_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("KEJIAN_SHOTS_DIR") {
        let p = PathBuf::from(dir);
        std::fs::create_dir_all(&p).expect("create KEJIAN_SHOTS_DIR");
        p
    } else {
        let p = std::env::temp_dir().join(format!("kejian-ui-offscreen-{}", std::process::id()));
        std::fs::create_dir_all(&p).expect("create temp shots dir");
        p
    }
}

/// 将 `cpui::Snapshot`（打包 `0xAARRGGBB`）转换为 RGBA PNG 落盘，返回去重 RGB 颜色数。
fn write_snapshot_png(snapshot: &cpui::Snapshot, path: &Path) -> usize {
    let mut rgba = Vec::with_capacity(snapshot.pixels.len() * 4);
    let mut unique = HashSet::with_capacity(256);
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
    .expect("save offscreen PNG");
    unique.len()
}

fn tab_slug(tab: Tab) -> &'static str {
    match tab {
        Tab::Timeline => "01_timeline",
        Tab::Tasks => "02_tasks",
        Tab::Schedule => "03_schedule",
        Tab::Notes => "04_notes",
        Tab::Reports => "05_reports",
        Tab::Ai => "06_ai",
        Tab::SyncConflicts => "07_sync_conflicts",
        Tab::Settings => "08_settings",
    }
}

#[test]
fn render_all_8_views_light_and_dark_plus_modals() {
    let out_dir = shots_output_dir();

    // 1. 全部 8 视图 × 明/暗（16 PNG）
    for tab in Tab::ALL {
        for (dark, mode) in [(false, "light"), (true, "dark")] {
            let mut app = KejianApp::for_demo(tab, dark);
            let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
            let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);

            let out = out_dir.join(format!("{}_{mode}.png", tab_slug(tab)));
            let colors = write_snapshot_png(target.snapshot(), &out);
            assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
            assert!(
                colors > 20,
                "view {} ({mode}) unique colors too low: {colors}",
                tab_slug(tab)
            );
        }
    }

    // 1b. 设置 -> 导入与导出子页签（明/暗，校验下拉格式选择布局）
    for (dark, mode) in [(false, "light"), (true, "dark")] {
        let mut app = KejianApp::for_demo(Tab::Settings, dark);
        app.settings_sub_tab = SettingsSubTab::ImportExport;
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(format!("08_settings_import_{mode}.png"));
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(
            colors > 20,
            "settings import ({mode}) unique colors too low: {colors}"
        );
    }

    // 2. 冲突裁决弹窗 & AI 确认弹窗（先打开并等待淡入动画完成）
    for (modal_name, tab, is_conflict) in [
        ("modal_conflict", Tab::SyncConflicts, true),
        ("modal_ai_confirm", Tab::Ai, false),
    ] {
        for (dark, mode) in [(false, "light"), (true, "dark")] {
            let mut app = KejianApp::for_demo(tab, dark);
            if is_conflict {
                app.show_conflict_modal = true;
            } else {
                app.show_ai_confirm_modal = true;
            }
            let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
            let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
            ctx.frame(&mut target, &mut app);
            std::thread::sleep(Duration::from_millis(350));
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);

            let out = out_dir.join(format!("{modal_name}_{mode}.png"));
            let colors = write_snapshot_png(target.snapshot(), &out);
            assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
            assert!(
                colors > 20,
                "{modal_name} ({mode}) unique colors too low: {colors}"
            );
        }
    }

    // 2b. 选择远端同步空间弹窗（明/暗，校验宽文本与角色徽章无溢出）
    for (dark, mode) in [(false, "light"), (true, "dark")] {
        let mut app = KejianApp::for_demo(Tab::SyncConflicts, dark);
        app.pending_sync_bind_choice = Some(kejian_ui::state::SyncBindChoiceVm {
            remote_url: "http://198.51.100.10:8788".into(),
            token: "demo-token".into(),
            remote_user_name: "demo_user".into(),
            local_org_id: uuid::Uuid::new_v4(),
            local_org_name: "研发".into(),
            local_item_count: 14267,
            remote_orgs: vec![kejian_ui::state::RemoteOrgChoiceVm {
                id: uuid::Uuid::new_v4(),
                name: "默认空间".into(),
                role: "owner".into(),
            }],
            sync_after_bind: true,
        });
        app.show_sync_bind_choice_modal = true;
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        std::thread::sleep(Duration::from_millis(350));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(format!("modal_sync_bind_choice_{mode}.png"));
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(
            colors > 20,
            "modal_sync_bind_choice ({mode}) unique colors too low: {colors}"
        );
    }
}

#[test]
fn render_responsive_workbench_breakpoints() {
    let out_dir = shots_output_dir();
    let cases = [
        ("workbench_1440_wide_light", 1440.0, 900.0, false, false),
        ("workbench_1440_wide_dark", 1440.0, 900.0, true, false),
        ("workbench_1440_dual_dark", 1440.0, 900.0, true, true),
        ("workbench_1280_std_light", 1280.0, 800.0, false, false),
        ("workbench_1280_std_dark", 1280.0, 800.0, true, false),
        ("workbench_960_compact_light", 960.0, 720.0, false, false),
        ("workbench_780_narrow_light", 780.0, 620.0, false, false),
    ];

    for (name, w, h, dark, dual) in cases {
        let mut app = KejianApp::for_demo(Tab::Tasks, dark);
        if dual {
            app.workbench_tl_mode = kejian_ui::state::WorkbenchTimelineMode::DualDay;
            app.settings.workbench_right_w = 540.0;
        }
        let mut target = Offscreen::new(w, h, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(format!("{name}.png"));
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "{name} unique colors too low: {colors}");
    }
}

#[test]
fn render_phase2_gamification_and_ai_planner() {
    let out_dir = shots_output_dir();

    let cases = [
        ("phase2_workbench_gamified_light", 1440.0, 900.0, false, false, false),
        ("phase2_habits_rewards_light", 1280.0, 800.0, false, true, false),
        ("phase2_habits_rewards_dark", 1280.0, 800.0, true, true, false),
        ("phase2_habits_narrow_light", 780.0, 620.0, false, true, false),
        ("phase2_ai_goal_planner_light", 1280.0, 800.0, false, true, true),
        ("phase2_ai_goal_planner_narrow_light", 780.0, 620.0, false, true, true),
        ("phase2_habits_seals_light", 1280.0, 1260.0, false, true, false),
        ("phase2_habits_seals_narrow_light", 780.0, 1360.0, false, true, false),
    ];

    for (name, w, h, dark, habits_view, open_planner) in cases {
        let mut app = KejianApp::for_demo(Tab::Tasks, dark);
        if habits_view {
            app.workbench_center_view = kejian_ui::state::WorkbenchCenterView::HabitsRewards;
        }
        if open_planner {
            let sample = "三个月掌握 Rust 异步并保持每天运动";
            app.ai_goal_planner.goal_draft = sample.into();
            app.ai_goal_planner.draft =
                Some(kejian_core::gamification::generate_local_gamified_plan(sample));
            app.show_ai_goal_planner_modal = true;
        }
        let mut target = Offscreen::new(w, h, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        if open_planner {
            std::thread::sleep(Duration::from_millis(350));
            ctx.frame(&mut target, &mut app);
        }
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(format!("{name}.png"));
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "{name} unique colors too low: {colors}");
    }
}

#[test]
fn render_short_syntax_and_autocomplete() {
    let out_dir = shots_output_dir();

    // 1. 时间记录弹窗：中文逗号紧接 #标签、+项目（未建自动提示）与 @自然语言时间段
    {
        let mut app = KejianApp::for_demo(Tab::Timeline, false);
        app.open_create_time_record_modal(
            chrono::Local::now().date_naive(),
            14 * 60,
            15 * 60,
            false,
        );
        app.time_record_modal.description = "编程，#rust +重构 @明天下午2点到4点".into();
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        std::thread::sleep(Duration::from_millis(350));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("short_syntax_time_record_modal_light.png");
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "short_syntax_time_record_modal_light colors too low: {colors}");
    }

    // 2. 时间记录弹窗：+项目 自动补全与一键新建按钮
    {
        let mut app = KejianApp::for_demo(Tab::Timeline, false);
        app.open_create_time_record_modal(
            chrono::Local::now().date_naive(),
            14 * 60,
            15 * 60,
            false,
        );
        app.time_record_modal.description = "编程，#rust +重".into();
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        std::thread::sleep(Duration::from_millis(350));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("short_syntax_project_autocomplete_light.png");
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "short_syntax_project_autocomplete_light colors too low: {colors}");
    }

    // 3. 工作台快速添加栏：Super Productivity 完整快捷语法预览条
    {
        let mut app = KejianApp::for_demo(Tab::Tasks, false);
        app.new_task_draft = "重构同步模块 +刻简 #开发 @明天下午3点 45m p1".into();
        app.workbench_quick_add_focus_req = true;
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("short_syntax_workbench_autocomplete_light.png");
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "short_syntax_workbench_autocomplete_light colors too low: {colors}");
    }

    // 4. Super Productivity 快速添加任务栏（宽屏 1280×800：展开笔记 + 全工具栏态）
    {
        let mut app = KejianApp::for_demo(Tab::Tasks, false);
        app.new_task_draft = "任务标题 #tag @16:00".into();
        app.quick_add.show_note = true;
        app.quick_add.priority = Some(900);
        app.quick_add.estimate_minutes = Some(45);
        app.quick_add.recurrence_rule = Some("weekdays".into());
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("super_prod_quick_add_composer_light.png");
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "super_prod_quick_add_composer_light colors too low: {colors}");
    }

    // 5. Super Productivity 快速添加任务栏（窄屏 780×720：自适应换行 + 日程面板展开）
    {
        let mut app = KejianApp::for_demo(Tab::Tasks, false);
        app.new_task_draft = "任务标题 #tag @16:00".into();
        app.quick_add.show_note = true;
        app.quick_add.priority = Some(900);
        app.quick_add.estimate_minutes = Some(45);
        app.quick_add.recurrence_rule = Some("weekdays".into());
        app.quick_add.open_popover = Some(kejian_ui::state::QuickAddPopover::Schedule);
        let mut target = Offscreen::new(780.0, 720.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("super_prod_quick_add_narrow_light.png");
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 1024);
        assert!(colors > 20, "super_prod_quick_add_narrow_light colors too low: {colors}");
    }
}

#[test]
fn rich_note_code_math_diagrams_and_staff_shots() {
    let out_dir = shots_output_dir();
    let sample_md = r#"# 富文本渲染综合验收

正文中混排行内公式 $E = mc^2$ 与分式 $\frac{a+b}{2}$，基线应严丝合缝且不压上下行。

$$
\sum_{i=1}^{n} i = \frac{n(n+1)}{2}
$$

$$
\begin{pmatrix} a & b \\ c & d \end{pmatrix}
$$

```rust
use thiserror::Error;

// 错误定义（中文注释）
#[derive(Debug, Error)]
pub enum AiError {
    #[error("unknown AI strategy: {0}")]
    UnknownStrategy(String),
    #[error("analysis not available for node")]
    AnalysisMissing,
}
```

```mermaid
flowchart LR
  A[需求梳理] --> B{评审通过?}
  B -->|是| C[开发上线]
  B -->|否| D[继续调整]
```

```dot
digraph G {
  rankdir=LR;
  node [shape=box];
  A [label="输入"];
  B [label="排版引擎"];
  C [label="渲染输出"];
  A -> B -> C;
}
```

```plantuml
@startuml
Alice -> Bob: 发起请求
Bob --> Alice: 返回结果
@enduml
```

```svgbob
+--------+     +--------+
| Client | --> | Server |
+--------+     +--------+
```

```abc
X:1
T:小星星
M:4/4
L:1/4
K:C
C C G G | A A G2 | F F E E | D D C2 |
```
"#;

    let build_app = |dark: bool, scroll_y: f32| {
        let mut app = KejianApp::for_demo(Tab::Notes, dark);
        app.note_canvas.sync_diagram_render = true;
        app.note_canvas.sync_from_note(
            None,
            "富文本渲染综合验收",
            sample_md,
            kejian_core::NoteFormat::Markdown,
        );
        // 把光标置于第一段，确保所有图表块以思源纯预览卡展示
        if let Some(first) = app.note_canvas.session.doc().blocks.first().map(|b| b.id) {
            app.note_canvas
                .session
                .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(first, 0));
        }
        app.pending_note_scroll_y = Some(scroll_y);
        app
    };

    for (name, dark, scroll_y) in [
        ("rich_note_part1_light.png", false, 0.0),
        ("rich_note_part1_dark.png", true, 0.0),
        ("rich_note_part2_light.png", false, 620.0),
        ("rich_note_part2_dark.png", true, 620.0),
        ("rich_note_part3_light.png", false, 1240.0),
        ("rich_note_part3_dark.png", true, 1240.0),
    ] {
        let mut app = build_app(dark, 0.0);
        let mut target = Offscreen::new(1280.0, 900.0, 2.0).expect("offscreen 2x");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        // 先预热 1 帧让画布完成真实内容高度计算与同步光栅化，再设置滚动偏移
        ctx.frame(&mut target, &mut app);
        if scroll_y > 0.0 {
            app.pending_note_scroll_y = Some(scroll_y);
            ctx.frame(&mut target, &mut app);
        }
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(name);
        let snap = target.snapshot();
        let colors = write_snapshot_png(snap, &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 2048);
        assert!(colors > 20, "{name} colors too low: {colors}");
        assert_region_has_ink(snap, name, dark, name.contains("part3") && dark);
    }

    // 额外截取一张：光标位于五线谱块内部时的思源「源码 + 实时预览」分体编辑态
    {
        let mut app = build_app(false, 0.0);
        let abc_id = app
            .note_canvas
            .session
            .doc()
            .blocks
            .iter()
            .find(|b| {
                matches!(&b.kind, kejian_notes::fdl_core::model::BlockKind::Code { lang, .. } if lang == "abc")
            })
            .map(|b| b.id)
            .expect("abc block id");
        app.note_canvas
            .session
            .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(abc_id, 0));
        let mut target = Offscreen::new(1280.0, 900.0, 2.0).expect("offscreen 2x");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        app.pending_note_scroll_y = Some(1480.0);
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("rich_note_abc_editing_light.png");
        let colors = write_snapshot_png(target.snapshot(), &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 2048);
        assert!(colors > 20, "rich_note_abc_editing_light colors too low: {colors}");
    }
}

#[test]
fn rich_note_charts_rs_unified_shots() {
    let out_dir = shots_output_dir();
    let sample_md = r#"# charts-rs 统一图表与统计图验收

```echarts
{
  "title": { "text": "本周工时统计（ECharts）" },
  "xAxis": { "type": "category", "data": ["周一", "周二", "周三", "周四", "周五"] },
  "yAxis": { "type": "value" },
  "series": [{ "name": "小时", "type": "bar", "data": [6.5, 8.0, 7.2, 6.8, 7.5], "label": { "show": true } }]
}
```

```vega-lite
{
  "title": "模块耗时对比（Vega-Lite）",
  "data": { "values": [
    { "模块": "笔记", "组": "本周", "耗时": 4.2 },
    { "模块": "排班", "组": "本周", "耗时": 3.1 },
    { "模块": "笔记", "组": "上周", "耗时": 3.5 },
    { "模块": "排班", "组": "上周", "耗时": 2.4 }
  ]},
  "mark": "bar",
  "encoding": {
    "x": { "field": "模块", "type": "nominal" },
    "y": { "field": "耗时", "type": "quantitative" },
    "color": { "field": "组", "type": "nominal" }
  }
}
```

```plantuml
@startuml
class Note {
  +id: UUID
  +title: String
}
class Task {
  +done: bool
}
Note "1" --> "*" Task: 提取待办
@enduml
```

```d2
前端 -> 后端: API
后端 -> 数据库: SQL
```

```dbml
Table notes {
  id uuid [pk]
  title varchar
}
Table tasks {
  id uuid [pk]
  note_id uuid [ref: > notes.id]
}
```

```wavedrom
{ "signal": [{ "name": "clk", "wave": "p......" }, { "name": "data", "wave": "x.34.5x", "data": ["A", "B", "C"] }] }
```
"#;

    for (name, dark, scroll_y) in [
        ("charts_rs_stats_light.png", false, 0.0),
        ("charts_rs_stats_dark.png", true, 0.0),
        ("charts_rs_arch_light.png", false, 780.0),
        ("charts_rs_arch_dark.png", true, 780.0),
        ("charts_rs_dbml_wave_light.png", false, 1280.0),
        ("charts_rs_dbml_wave_dark.png", true, 1280.0),
    ] {
        let mut app = KejianApp::for_demo(Tab::Notes, dark);
        app.note_canvas.sync_diagram_render = true;
        app.note_canvas.sync_from_note(
            None,
            "charts-rs 统一图表验收",
            sample_md,
            kejian_core::NoteFormat::Markdown,
        );
        if let Some(first) = app.note_canvas.session.doc().blocks.first().map(|b| b.id) {
            app.note_canvas
                .session
                .set_caret(kejian_notes::fdl_core::editor::core::Pos::new(first, 0));
        }
        let mut target = Offscreen::new(1280.0, 900.0, 2.0).expect("offscreen 2x");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        if scroll_y > 0.0 {
            app.pending_note_scroll_y = Some(scroll_y);
            ctx.frame(&mut target, &mut app);
        }
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(name);
        let snap = target.snapshot();
        let colors = write_snapshot_png(snap, &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 2048);
        assert!(colors > 20, "{name} colors too low: {colors}");
        assert_region_has_ink(snap, name, dark, false);
    }
}

/// P2-11: 针对富文本画布主体区域的像素级回归断言（墨迹密度、明暗背景亮度与暗色五线谱浅纸底）。
fn assert_region_has_ink(snap: &cpui::Snapshot, name: &str, dark: bool, expect_abc_paper: bool) {
    let w = snap.width as usize;
    let h = snap.height as usize;
    assert!(w >= 400 && h >= 300, "{name} unexpected snapshot dims {w}x{h}");
    let x0 = w * 28 / 100;
    let x1 = w * 72 / 100;
    let y0 = h * 30 / 100;
    let y1 = h * 88 / 100;
    let mut sum_luma = 0u64;
    let mut samples = 0usize;
    let mut ink = 0usize;
    let mut light_paper = 0usize;
    let bg_ref = if dark { 24i32 } else { 248i32 };
    for y in (y0..y1).step_by(2) {
        for x in (x0..x1).step_by(2) {
            let px = snap.pixels[y * w + x];
            let r = ((px >> 16) & 0xff) as i32;
            let g = ((px >> 8) & 0xff) as i32;
            let b = (px & 0xff) as i32;
            let luma = (r * 3 + g * 6 + b) / 10;
            sum_luma += luma as u64;
            samples += 1;
            if (luma - bg_ref).abs() > 28 {
                ink += 1;
            }
            if r >= 245 && g >= 244 && b >= 236 {
                light_paper += 1;
            }
        }
    }
    let avg_luma = sum_luma / samples.max(1) as u64;
    let ink_pct = ink * 100 / samples.max(1);
    assert!(ink_pct >= 1, "{name} center editor region ink density too low: {ink_pct}%");
    if dark {
        assert!(avg_luma < 140, "{name} dark theme center too bright: avg_luma={avg_luma}");
        if expect_abc_paper {
            assert!(
                light_paper > 100,
                "{name} dark mode ABC staff should render light paper background"
            );
        }
    } else {
        assert!(avg_luma > 150, "{name} light theme center too dark: avg_luma={avg_luma}");
    }
}

#[test]
fn rich_note_code_auto_rust_and_inline_math_shots() {
    let out_dir = shots_output_dir();
    let sample_md = concat!(
        "# 代码自动识别与行内公式验收\n\n",
        "```\n",
        "use thiserror::Error;\n\n",
        "#[derive(Debug, Error)]\n",
        "pub enum AiError {\n",
        "    #[error(\"unknown AI strategy: {0}\")]\n",
        "    UnknownStrategy(String),\n",
        "    #[error(\"analysis not available for node\")]\n",
        "    AnalysisMissing,\n",
        "    #[error(\"policy not available for node\")]\n",
        "    PolicyMissing,\n",
        "}\n",
        "```\n\n",
        "行内公式示例：公式$\\sum_{i=1}^n x_i^2$，质能方程 $E = mc^2$，欧拉公式 $e^{i\\pi} + 1 = 0$。\n\n",
        "对比反引号行内代码：`\\sum_{i=1}^n x_i^2`（代码样式，不是公式）。\n\n",
        "$$\n",
        "\\int_{0}^{1} x^2 \\, dx = \\frac{1}{3}\n",
        "$$\n",
    );

    for (name, dark) in [
        ("code_auto_rust_inline_math_light.png", false),
        ("code_auto_rust_inline_math_dark.png", true),
    ] {
        let mut app = KejianApp::for_demo(Tab::Notes, dark);
        app.note_canvas.sync_diagram_render = true;
        app.note_canvas.sync_from_note(
            None,
            "代码自动识别与行内公式验收",
            sample_md,
            kejian_core::NoteFormat::Markdown,
        );
        let mut target = Offscreen::new(1280.0, 900.0, 2.0).expect("offscreen 2x");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(name);
        let snap = target.snapshot();
        let colors = write_snapshot_png(snap, &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 2048);
        assert!(colors > 20, "{name} colors too low: {colors}");
        assert_region_has_ink(snap, name, dark, false);
    }

    // 额外截取展开代码语言下拉选择器截图（浅色）
    {
        let mut app = KejianApp::for_demo(Tab::Notes, false);
        app.note_canvas.sync_diagram_render = true;
        app.note_canvas.sync_from_note(
            None,
            "代码自动识别与行内公式验收",
            sample_md,
            kejian_core::NoteFormat::Markdown,
        );
        let code_id = app
            .note_canvas
            .session
            .doc()
            .blocks
            .iter()
            .find(|b| matches!(b.kind, kejian_notes::fdl_core::model::BlockKind::Code { .. }))
            .map(|b| b.id)
            .expect("code block");

        let mut target = Offscreen::new(1280.0, 900.0, 2.0).expect("offscreen 2x");
        let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let before_pixels = target.snapshot().pixels.clone();
        assert!(
            app.note_canvas.open_lang_picker_for_block(code_id),
            "should open searchable code lang picker"
        );
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join("code_lang_picker_open_light.png");
        let snap = target.snapshot();
        let diff_px = before_pixels
            .iter()
            .zip(snap.pixels.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            diff_px > 5000,
            "code lang picker dropdown must visibly render on canvas (diff_px={diff_px})"
        );
        let colors = write_snapshot_png(snap, &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 2048);
        assert!(colors > 20);
        assert_region_has_ink(snap, "code_lang_picker_open_light.png", false, false);
    }
}

#[test]
fn inline_lone_equation_and_edit_modal_shots() {
    let out_dir = shots_output_dir();
    let sample_md = concat!(
        "# 独立行内公式与编辑弹框验收\n\n",
        r"$\sum_{i=1}^n x_i^2$",
        "\n\n",
        r"普通正文同行混排：质能方程 $E = mc^2$ 与欧拉公式 $e^{i\pi} + 1 = 0$。",
        "\n\n",
        "$$\n\\int_{0}^{1} x^2 \\, dx = \\frac{1}{3}\n$$\n",
    );

    for (name, dark) in [
        ("inline_lone_and_eq_modal_light.png", false),
        ("inline_lone_and_eq_modal_dark.png", true),
    ] {
        let mut app = KejianApp::for_demo(Tab::Notes, dark);
        app.note_canvas.sync_diagram_render = true;
        app.note_canvas.sync_from_note(
            None,
            "独立行内公式与编辑弹框验收",
            sample_md,
            kejian_core::NoteFormat::Markdown,
        );
        // 找到独立单行左对齐 `$\sum_{i=1}^n x_i^2$` 公式块
        let eq_block = app
            .note_canvas
            .session
            .doc()
            .blocks
            .iter()
            .find(|b| {
                b.align == kejian_notes::rich_editor::Align::Left
                    && b.text.text == "\u{fffc}"
                    && b.text.runs.len() == 1
            })
            .expect("lone inline equation block must stay left-aligned");
        let eq_pos = kejian_notes::fdl_core::editor::core::Pos::new(eq_block.id, 0);
        let eq_src = app
            .note_canvas
            .session
            .equation_at(eq_pos)
            .expect("equation source");
        assert_eq!(eq_src, r"\sum_{i=1}^n x_i^2");

        let mut target = Offscreen::new(1280.0, 900.0, 2.0).expect("offscreen 2x");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let before_px = target.snapshot().pixels.clone();
        // 先截一张未开弹框的浅色对比，确认独立单行 `$...$` 显示为左对齐行内公式而非居中块卡片
        if !dark {
            let inline_out = out_dir.join("inline_lone_no_modal_light.png");
            write_snapshot_png(target.snapshot(), &inline_out);
        }

        app.open_equation_modal(eq_pos, eq_src);
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);

        let out = out_dir.join(name);
        let snap = target.snapshot();
        let diff_px = before_px
            .iter()
            .zip(snap.pixels.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            diff_px > 20_000,
            "{name} equation edit modal must visibly open over canvas (diff_px={diff_px})"
        );
        let colors = write_snapshot_png(snap, &out);
        assert!(out.is_file() && out.metadata().unwrap().len() > 2048);
        assert!(colors > 20, "{name} colors too low: {colors}");
    }
}

#[test]
fn notes_scroll_stability_across_equation_modal_and_overlays() {
    let mut md = String::from("# 长文档滚动稳定性验收\n\n");
    for i in 1..=22 {
        md.push_str(&format!(
            "第 {i} 段正文：用于把文档撑开到足够高度，验证行内公式弹框与浮层关闭后不会跳回文章开头。\n\n"
        ));
    }
    md.push_str("第 23 段正文：测试行内公式 $\\sum_{i=1}^n x_i^2$ 后续正文。\n\n");
    md.push_str("```rust\nfn sample() -> i32 { 42 }\n```\n\n");
    for i in 24..=48 {
        md.push_str(&format!(
            "第 {i} 段尾部正文：确保视口下方仍有充足滚动空间。\n\n"
        ));
    }

    let mut app = KejianApp::for_demo(Tab::Notes, false);
    app.note_canvas.sync_diagram_render = true;
    let first_note_id = app.selected_note_id;
    let other_note_id = app
        .snap
        .notes
        .iter()
        .find(|n| !n.is_folder && Some(n.id) != first_note_id)
        .map(|n| n.id);
    app.note_canvas.sync_from_note(
        first_note_id,
        "长文档滚动稳定性验收",
        &md,
        kejian_core::NoteFormat::Markdown,
    );

    let eq_block = app
        .note_canvas
        .session
        .doc()
        .blocks
        .iter()
        .find(|b| b.text.text.contains('\u{fffc}'))
        .expect("inline equation block")
        .id;
    let eq_off = app
        .note_canvas
        .session
        .core()
        .block(eq_block)
        .expect("eq block")
        .text
        .text
        .find('\u{fffc}')
        .expect("eq object char");
    let eq_pos = kejian_notes::fdl_core::editor::core::Pos::new(eq_block, eq_off);

    let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
    let mut ctx = Context::new(build_theme(false, app.settings.accent_seed, false));
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    let eq_local = app
        .note_canvas
        .equation_hit_rect(eq_pos)
        .expect("inline equation hit rect");
    let target_y = (eq_local.y - 180.0).max(500.0);
    app.pending_note_scroll_y = Some(target_y);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "expected initial scroll at {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // A. 直接点击行内公式 → 打开编辑弹框 → 确认光标已移动到公式所在块且不跳回开头
    let screen_rect = app
        .note_canvas
        .last_screen_rect()
        .expect("canvas screen rect");
    let click_x = screen_rect.x + eq_local.x + eq_local.w * 0.5;
    let click_y = screen_rect.y + eq_local.y + eq_local.h * 0.5;
    assert!(
        (0.0..800.0).contains(&click_y),
        "inline equation should be inside viewport: click_y={click_y}, screen_rect={screen_rect:?}, eq_local={eq_local:?}"
    );
    ctx.input.pointer = Some((click_x, click_y));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.released = true;
    ctx.input.down = false;
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);

    assert!(
        app.editing_equation.is_some(),
        "clicking inline equation must open DLG_EQUATION_EDIT"
    );
    assert_eq!(
        app.note_canvas.session.core().sel.head.block, eq_block,
        "clicking inline equation must move caret to equation block"
    );
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "opening equation modal jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // 修改公式并按 Enter 应用关闭弹框（触发 CPUI end_dialog 焦点恢复）
    if let Some((_, ref mut src)) = app.editing_equation {
        src.push_str(" + 1");
    }
    ctx.input.push_key(cpui::Key::Enter);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(app.editing_equation.is_none(), "Enter should apply and close modal");
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "closing equation modal via Enter jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // 关闭后继续输入字符，不应因旧光标在 block 0 而跳回顶部
    ctx.input.text.push('a');
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "typing after closing equation modal jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // B. 重新打开公式弹框并按 Esc 取消
    app.open_equation_modal(eq_pos, r"\sum_{i=1}^n x_i^2".to_string());
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    ctx.input.push_key(cpui::Key::Escape);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(app.editing_equation.is_none(), "Escape should cancel modal");
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "cancelling equation modal via Escape jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // C. ⌘K 命令面板打开并按 Esc 关闭
    app.show_command_palette = true;
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    ctx.input.push_key(cpui::Key::Escape);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "closing command palette jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // D. 条件兄弟节点开关（外观面板 / 查找栏）不得重置滚动
    app.show_page_style_picker = true;
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    app.show_page_style_picker = false;
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "toggling page style picker jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    app.note_find_open = true;
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    app.note_find_open = false;
    ctx.frame(&mut target, &mut app);
    ctx.frame(&mut target, &mut app);
    assert!(
        (app.last_notes_scroll_y - target_y).abs() < 2.0,
        "toggling find bar jumped scroll: expected {target_y}, got {}",
        app.last_notes_scroll_y
    );

    // E. 切换至另一篇笔记应干净重置滚动为 0.0
    if let Some(oid) = other_note_id {
        app.select_note(oid);
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        assert!(
            app.last_notes_scroll_y < 1.0,
            "switching notes must reset scroll to 0, got {}",
            app.last_notes_scroll_y
        );
    }
}

#[test]
fn offscreen_renders_chrome_single_row_note_tabs_light_and_dark() {
    use kejian_ui::state::NoteVm;

    let out_dir = shots_output_dir();
    let sample_titles = [
        "20260101090001-doc0001",
        "产品想法",
        "20260102101500-doc0002",
        "草稿",
        "20260103113000-doc0003",
        "账单",
        "作者",
        "短期突击计划：系统架构师备考笔记",
        "学习速记丨一个月系统梳理分布式架构与高可用设计核心要点（实践整理版）",
        "[指南3.0] 零基础也能学会的网络分流配置：图形界面一键设置规则与代理链 - 教程",
    ];

    for dark in [false, true] {
        let mut app = KejianApp::for_demo(Tab::Notes, dark);
        app.open_note_tabs.clear();
        let mut last_id = None;
        for (i, &title) in sample_titles.iter().enumerate() {
            let id = uuid::Uuid::from_u128(0xCAFE_1000 + i as u128);
            app.snap.notes.push(NoteVm {
                id,
                title: title.into(),
                visibility: "private".into(),
                body: format!("# {title}\n\n演示正文 {i}"),
                body_loaded: true,
                project_id: None,
                project_name: None,
                task_id: None,
                parent_note_id: None,
                format: kejian_core::NoteFormat::Markdown,
                is_folder: false,
                pinned: i == 9,
                archived: false,
                auto_extract_tasks: false,
                tags: vec![],
                updated_label: "刚刚".into(),
                outline: vec![],
                backlinks: vec![],
                revisions: std::sync::Arc::new(vec![]),
            });
            app.open_note_tabs.push(id);
            last_id = Some(id);
        }
        app.bump_notes_rev();
        if let Some(id) = last_id {
            app.select_note(id);
        }

        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        let snap = target.snapshot();
        let name = if dark {
            "chrome_note_tabs_dark.png"
        } else {
            "chrome_note_tabs_light.png"
        };
        let colors = write_snapshot_png(snap, &out_dir.join(name));
        assert!(colors > 20, "{name} expected >20 colors, got {colors}");
    }
}

#[test]
fn offscreen_workbench_overlap_and_linked_tasks_light_and_dark() {
    use chrono::Datelike;
    let out_dir = shots_output_dir();
    let today = chrono::Local::now().date_naive();
    let t_sync_id = uuid::Uuid::from_u128(0x9001);
    let t_opt_id = uuid::Uuid::from_u128(0x9002);
    let e_sync_id = uuid::Uuid::from_u128(0x9101);
    let e_opt_id = uuid::Uuid::from_u128(0x9102);

    for dark in [false, true] {
        let mut app = KejianApp::for_demo(Tab::Tasks, dark);
        app.timeline_anchor_date = today;
        app.timeline_canvas.view_start_min = 450.0; // 07:30
        app.timeline_canvas.view_span_min = 690.0; // -> 19:00
        app.settings.workbench_right_w = 400.0;
        app.snap.tasks = vec![
            kejian_ui::state::TaskVm {
                id: t_opt_id,
                title: "优化关联+刻简".into(),
                project_id: None,
                project_name: "收件箱".into(),
                status: kejian_core::TaskStatus::Doing,
                priority: 500,
                estimate_minutes: 30,
                spent_minutes: 0,
                due_label: Some(today.format("%Y-%m-%d").to_string()),
                scheduled_label: None,
                schedule_pinned: false,
                overdue: false,
                today: true,
                tags: vec![],
                deps: vec![],
                linked_notes: vec![],
                recurrence_rule: None,
                recurrence_label: None,
                difficulty: "normal".into(),
            },
            kejian_ui::state::TaskVm {
                id: t_sync_id,
                title: "同步问题".into(),
                project_id: None,
                project_name: "收件箱".into(),
                status: kejian_core::TaskStatus::Todo,
                priority: 500,
                estimate_minutes: 270,
                spent_minutes: 270,
                due_label: Some(today.format("%Y-%m-%d").to_string()),
                scheduled_label: None,
                schedule_pinned: false,
                overdue: false,
                today: true,
                tags: vec![],
                deps: vec![],
                linked_notes: vec![],
                recurrence_rule: None,
                recurrence_label: None,
                difficulty: "normal".into(),
            },
        ];
        app.snap.timeline_blocks = vec![
            kejian_ui::state::TimelineBlock {
                id: e_sync_id,
                title: "同步问题".into(),
                project: "未归属".into(),
                project_id: None,
                task_id: Some(t_sync_id),
                tags: vec![],
                kind: kejian_ui::state::BlockKind::Actual,
                date: today,
                day_idx: today.weekday().num_days_from_monday() as usize,
                start_min: 8 * 60 + 15,
                end_min: 12 * 60 + 45,
                lane: 0,
                lane_count: 2,
                color: 0x0D9488,
                color_override: None,
                running: false,
                pinned: false,
            },
            kejian_ui::state::TimelineBlock {
                id: e_opt_id,
                title: "优化关联+刻简".into(),
                project: "未归属".into(),
                project_id: None,
                task_id: Some(t_opt_id),
                tags: vec![],
                kind: kejian_ui::state::BlockKind::Actual,
                date: today,
                day_idx: today.weekday().num_days_from_monday() as usize,
                start_min: 12 * 60 + 25,
                end_min: 12 * 60 + 35,
                lane: 1,
                lane_count: 2,
                color: 0x3B63D6,
                color_override: None,
                running: true,
                pinned: false,
            },
        ];
        app.snap.running_timers = vec![kejian_ui::state::RunningTimerVm {
            id: e_opt_id,
            title: "优化关联+刻简".into(),
            project: "未归属".into(),
            elapsed_secs: 600,
            started_at: chrono::Utc::now() - chrono::Duration::seconds(600),
            started_hhmm: "12:25".into(),
            color: 0x3B63D6,
        }];
        kejian_ui::timeline_canvas::assign_day_lanes_all_kinds(&mut app.snap.timeline_blocks);

        let mut target = Offscreen::new(1280.0, 800.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(build_theme(dark, app.settings.accent_seed, false));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        let name = if dark {
            "workbench_overlap_linked_dark.png"
        } else {
            "workbench_overlap_linked_light.png"
        };
        let colors = write_snapshot_png(target.snapshot(), &out_dir.join(name));
        assert!(colors > 20, "{name} expected >20 colors, got {colors}");

        if !dark {
            app.open_create_time_record_modal(today, 14 * 60, 15 * 60, false);
            ctx.frame(&mut target, &mut app);
            std::thread::sleep(Duration::from_millis(250));
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);
            let mname = "modal_time_record_link_light.png";
            let mc = write_snapshot_png(target.snapshot(), &out_dir.join(mname));
            assert!(mc > 20, "{mname} expected >20 colors, got {mc}");
        }
    }
}
