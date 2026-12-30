//! 跨平台显示名、轻量托盘驻留（堆回收 / macOS Dock 显隐与前置激活）、
//! 关窗快捷键（macOS `⌘W` / 其他平台 `Alt+F4`）与静默启动护栏。
//!
//! 严格保持 `crate::APP_ID = "io.kejian.desktop"`、可执行文件名与 `.app` 目录名恒定不变，
//! 仅本地化用户可见显示名（`刻简`）。

#[cfg(any(target_os = "macos", test))]
use std::path::{Path, PathBuf};

#[cfg(not(target_os = "macos"))]
use cpui::Key;
use cpui::{Shortcut, Ui};

/// 用户可见中文显示名。
pub const APP_DISPLAY_NAME: &str = "刻简";
/// 英文标识名（用于内部/回退）。
pub const APP_EN_NAME: &str = "Kejian";

/// 运行时统一显示名入口。
#[inline]
pub fn app_display_name() -> &'static str {
    APP_DISPLAY_NAME
}

/// 主窗口标题。
pub fn window_title() -> String {
    format!("{APP_DISPLAY_NAME} · 时间追踪 / 自动排班 / 笔记")
}

/// 系统托盘 Tooltip。
pub fn tray_tooltip() -> String {
    format!("{APP_DISPLAY_NAME} · 时间追踪 / 排班 / 笔记")
}

/// 在 macOS 启动早期将 `NSProcessInfo.processName` 设为中文显示名（`刻简`），
/// 使 `winit` 生成的应用菜单项（About / Hide / Quit）显示为中文应用名。
pub fn init_macos_process_name() {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;

        use objc2::rc::autoreleasepool;
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};

        let Ok(c_name) = CString::new(APP_DISPLAY_NAME) else {
            return;
        };
        autoreleasepool(|_| unsafe {
            let ns_str: *mut AnyObject =
                msg_send![class!(NSString), stringWithUTF8String: c_name.as_ptr()];
            if ns_str.is_null() {
                return;
            }
            let info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            if info.is_null() {
                return;
            }
            let _: () = msg_send![info, setProcessName: ns_str];
        });
    }
}

/// 将关窗销毁渲染器与缓存后释放的临时堆内存归还操作系统。
/// 必须在 `Runner::remove` 实际 `Drop` 掉 `View`/`Renderer`/`FontSystem` 之后的 `App::update` 调用。
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

/// 由可执行文件路径反推 macOS `.app` bundle 目录（`<Name>.app/Contents/MacOS/<bin>`）。
#[cfg(any(target_os = "macos", test))]
pub fn app_bundle_from_exe(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    bundle
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        .then(|| bundle.to_path_buf())
}

/// macOS 动态切换 Dock 图标显示：`Regular(0)` / `Accessory(1)`（`Info.plist` 不写死 `LSUIElement`）。
/// 必须在主线程调用，先读取当前策略避免重复切换。
pub fn set_dock_visible(visible: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};
        let target: isize = if visible { 0 } else { 1 };
        unsafe {
            let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if ns_app.is_null() {
                return;
            }
            let current: isize = msg_send![ns_app, activationPolicy];
            if current != target {
                let _: Bool = msg_send![ns_app, setActivationPolicy: target];
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = visible;
    }
}

/// macOS 唤窗前置激活（仅在主事件循环调用）。
/// 适配 macOS 14+/15+ 协作式激活：先恢复 `Regular(0)`，禁止在 `prev_policy != 0` 时因 `isActive` 早退；
/// 并以 2 秒节流的 `/usr/bin/open -a <App>.app` 兜底。
pub fn activate_app_foreground() {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};

        static LAST_OPEN_SECS: AtomicU64 = AtomicU64::new(0);

        let already_active = unsafe {
            let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if ns_app.is_null() {
                return;
            }
            let prev_policy: isize = msg_send![ns_app, activationPolicy];
            if prev_policy != 0 {
                let _: Bool = msg_send![ns_app, setActivationPolicy: 0_isize];
            }
            let active: Bool = msg_send![ns_app, isActive];
            if prev_policy == 0 && active.as_bool() {
                true
            } else {
                let _: () = msg_send![ns_app, unhide: std::ptr::null::<AnyObject>()];
                let running: *mut AnyObject =
                    msg_send![class!(NSRunningApplication), currentApplication];
                if !running.is_null() {
                    // NSApplicationActivateAllWindows | NSApplicationActivateIgnoringOtherApps = 3
                    let _: Bool = msg_send![running, activateWithOptions: 3_usize];
                }
                let _: () = msg_send![ns_app, activateIgnoringOtherApps: Bool::YES];
                false
            }
        };
        if already_active {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let prev = LAST_OPEN_SECS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 2 {
            return;
        }
        let bundle = std::env::current_exe().ok().and_then(|exe| {
            app_bundle_from_exe(&exe)
                .filter(|p| p.exists())
                .or_else(|| {
                    std::fs::canonicalize(&exe)
                        .ok()
                        .and_then(|canon| app_bundle_from_exe(&canon))
                        .filter(|p| p.exists())
                })
        });
        if let Some(bundle_path) = bundle {
            LAST_OPEN_SECS.store(now, Ordering::Relaxed);
            let _ = Command::new("/usr/bin/open")
                .arg("-a")
                .arg(bundle_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

/// 跨平台关闭窗口快捷键：macOS 为 `⌘W`，Windows/Linux 为 `Alt+F4`（不误绑 `Ctrl+W`）。
pub fn close_window_shortcut() -> Shortcut {
    #[cfg(target_os = "macos")]
    {
        Shortcut::command('w')
    }
    #[cfg(not(target_os = "macos"))]
    {
        Shortcut::new(Key::F4).alt()
    }
}

/// 供界面提示展示的关窗快捷键文案。
pub fn close_window_key_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘W"
    } else {
        "Alt+F4"
    }
}

/// 统一处理关窗快捷键：必须调用 `ui.request_close()`，严禁调用绕过 `close_requested` 的 `ui.close_window()`。
pub fn handle_close_window_shortcut(ui: &mut Ui<'_>) -> bool {
    if ui.shortcut_pressed(close_window_shortcut()) {
        ui.request_close();
        true
    } else {
        false
    }
}

/// 启动参数是否显式请求后台静默驻留。
pub fn has_background_flag<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_ref(), "--background" | "--minimized"))
}

/// 启动参数是否显式请求强制弹出主窗（静默启动逃生口）。
pub fn has_show_flag<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_ref(), "--show" | "--foreground"))
}

/// 综合判定本次启动是否进入零窗口后台驻留模式（首次运行绝不静默隐身）。
pub fn should_start_silent<S: AsRef<str>>(
    args: &[S],
    launch_minimized: bool,
    first_run: bool,
) -> bool {
    has_background_flag(args) || (launch_minimized && !first_run && !has_show_flag(args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_window_shortcut_requests_close_per_platform() {
        struct CloseApp(bool);
        impl cpui::App for CloseApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0 |= handle_close_window_shortcut(ui);
            }
        }
        let mut target = cpui::Offscreen::new(320.0, 120.0, 1.0).expect("offscreen");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = CloseApp(false);
        ctx.input.push_shortcut(close_window_shortcut());
        let out = ctx.frame(&mut target, &mut app);
        assert!(app.0 && out.request_close && !out.close_window);
    }

    #[test]
    fn should_start_silent_respects_first_run_and_show_escape() {
        let empty: [&str; 0] = [];
        assert!(!should_start_silent(&empty, false, false));
        assert!(!should_start_silent(&empty, true, true));
        assert!(should_start_silent(&empty, true, false));
        assert!(!should_start_silent(&["--show"], true, false));
        assert!(!should_start_silent(&["--foreground"], true, false));
        assert!(should_start_silent(&["--background"], false, true));
        assert!(should_start_silent(&["--minimized"], false, false));
    }

    #[test]
    fn app_bundle_from_exe_detects_macos_bundle() {
        let exe = Path::new("/Applications/kejian.app/Contents/MacOS/kejian-ui");
        assert_eq!(
            app_bundle_from_exe(exe),
            Some(PathBuf::from("/Applications/kejian.app"))
        );
        let non_bundle = Path::new("/usr/local/bin/kejian-ui");
        assert_eq!(app_bundle_from_exe(non_bundle), None);
        let wrong_dir = Path::new("/Applications/kejian.app/Contents/Resources/kejian-ui");
        assert_eq!(app_bundle_from_exe(wrong_dir), None);
    }
}
