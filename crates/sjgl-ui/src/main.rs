//! `sjgl-ui` 桌面端入口（默认原生标题栏 `decorations(true)`，单实例 `io.sjgl.desktop`）。

use cpui_desktop::{Acquired, SingleInstance};
use sjgl_ui::app::SjglApp;
use sjgl_ui::config::UiSettings;
use sjgl_ui::APP_ID;

fn main() -> Result<(), cpui::Error> {
    let instance = match SingleInstance::acquire(APP_ID) {
        Ok(Acquired::Held(inst)) => Some(inst),
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(_) => None,
    };

    let settings = UiSettings::load_default();
    let app = SjglApp::new(settings, instance);
    let options = app.main_window_options();
    cpui::run(options, app)
}
