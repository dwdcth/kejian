//! 离屏 PNG 视觉回归测试套件（无需显示器，1280×800）。
//!
//! - 导出全部 8 视图 × 明/暗主题（16 张 PNG）；
//! - 导出同步冲突裁决弹窗与 AI 写操作确认弹窗（明/暗各 2 张，共 4 张 PNG；先等待 350ms 让淡入动画稳定）；
//! - 优先写入 `SJGL_SHOTS_DIR`（若设置），否则写入 `std::env::temp_dir()` 下独立临时目录（绝不触碰 `~` 或仓库根目录）；
//! - 每帧断言去重颜色数 > 20 且 PNG 文件非空。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cpui::{Context, Offscreen};
use kejian_ui::app::KejianApp;
use kejian_ui::state::{SettingsSubTab, Tab};
use kejian_ui::theme::build_theme;

fn shots_output_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("KEJIAN_SHOTS_DIR")
        .or_else(|| std::env::var_os("SJGL_SHOTS_DIR"))
    {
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
}
