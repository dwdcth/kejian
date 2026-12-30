//! `kejian-ui` 刻简桌面端入口（默认原生标题栏 `decorations(true)`，单实例 `io.kejian.desktop`）。

use cpui_desktop::{Acquired, SingleInstance};
use kejian_ui::app::KejianApp;
use kejian_ui::config::UiSettings;
use kejian_ui::platform;
use kejian_ui::APP_ID;

fn main() -> Result<(), cpui::Error> {
    let instance = match SingleInstance::acquire(APP_ID) {
        Ok(Acquired::Held(inst)) => Some(inst),
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(_) => None,
    };
    platform::init_macos_process_name();

    // 在读取配置与判定 first_run 之前无损迁移旧版 sjgl 数据与配置（保留原文件作备份）
    kejian_core::config::migrate_legacy_data_if_needed();
    UiSettings::migrate_legacy_config_if_needed();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let first_run = !UiSettings::default_path().exists();
    let (settings, config_corrupted) = UiSettings::load_default_with_status();
    let silent = platform::should_start_silent(&args, settings.launch_minimized, first_run);
    let mut app = KejianApp::new(settings, instance);
    if config_corrupted {
        app.mark_config_corrupted();
    }
    let options = app.main_window_options();
    if silent {
        app.set_background_hold(true);
        cpui::run_in_background(options, app)
    } else {
        cpui::run(options, app)
    }
}
