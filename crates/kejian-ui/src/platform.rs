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

/// 探测操作系统首选语言区域（macOS 优先读取 `NSLocale.preferredLanguages`，
/// 避免 Finder 启动 `.app` 时环境变量 `LANG` 为空；其余环境回退环境变量与 `"zh-CN"`）。
pub fn detect_system_locale() -> String {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CStr;
        use std::os::raw::c_char;

        use objc2::rc::autoreleasepool;
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};

        if let Some(lang) = autoreleasepool(|_| unsafe {
            let langs: *mut AnyObject = msg_send![class!(NSLocale), preferredLanguages];
            if langs.is_null() {
                return None;
            }
            let count: usize = msg_send![langs, count];
            if count == 0 {
                return None;
            }
            let first: *mut AnyObject = msg_send![langs, objectAtIndex: 0_usize];
            if first.is_null() {
                return None;
            }
            let utf8: *const c_char = msg_send![first, UTF8String];
            if utf8.is_null() {
                return None;
            }
            CStr::from_ptr(utf8).to_str().ok().map(str::to_string)
        }) && !lang.trim().is_empty()
        {
            return lang;
        }
    }
    kejian_core::permissions::detect_env_locale().unwrap_or_else(|| "zh-CN".to_string())
}

/// 根据当前操作系统语言返回默认 ISO-4217 币种代码（简体中文默认 `"CNY"`）。
pub fn default_currency_for_system() -> &'static str {
    kejian_core::permissions::currency_for_locale(&detect_system_locale())
}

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

/// Windows 运行期绑定 `.rsrc` 嵌入的多尺寸 `appicon.ico` 到任务栏（`ICON_BIG`）与标题栏（`ICON_SMALL`）。
/// 按 `hwnd` 原子缓存避免每帧重复调用 Win32 API；使用 `LR_SHARED` 零泄漏。
#[cfg(windows)]
pub fn apply_windows_window_icon(ui: &Ui<'_>) {
    use std::sync::atomic::{AtomicIsize, Ordering};

    use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    const IMAGE_ICON: u32 = 1;
    const LR_SHARED: u32 = 0x8000;
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const SM_CXICON: i32 = 11;
    const SM_CYICON: i32 = 12;
    const SM_CXSMICON: i32 = 49;
    const SM_CYSMICON: i32 = 50;

    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut std::ffi::c_void;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn LoadImageW(
            h_inst: *mut std::ffi::c_void,
            name: *const u16,
            r#type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> *mut std::ffi::c_void;
        fn SendMessageW(
            hwnd: isize,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> isize;
    }

    static LAST_HWND: AtomicIsize = AtomicIsize::new(0);
    let Ok(handle) = ui.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return;
    };
    let hwnd = win.hwnd.get();
    if hwnd == 0 || LAST_HWND.load(Ordering::Relaxed) == hwnd {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        if hinst.is_null() {
            return;
        }
        let big_w = GetSystemMetrics(SM_CXICON);
        let big_h = GetSystemMetrics(SM_CYICON);
        let sm_w = GetSystemMetrics(SM_CXSMICON);
        let sm_h = GetSystemMetrics(SM_CYSMICON);
        let big_icon = LoadImageW(hinst, 1 as *const u16, IMAGE_ICON, big_w, big_h, LR_SHARED);
        let sm_icon = LoadImageW(hinst, 1 as *const u16, IMAGE_ICON, sm_w, sm_h, LR_SHARED);
        if !big_icon.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG, big_icon as isize);
        }
        if !sm_icon.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL, sm_icon as isize);
        }
        if !big_icon.is_null() || !sm_icon.is_null() {
            LAST_HWND.store(hwnd, Ordering::Relaxed);
        }
    }
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
pub fn apply_windows_window_icon(_ui: &Ui<'_>) {}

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
