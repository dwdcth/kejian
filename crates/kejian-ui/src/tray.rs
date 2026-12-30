//! 系统托盘（基于 `cpui-desktop::Tray`）。
//!
//! - Linux 走纯 Rust `zbus` SNI + `DBusMenu`，支持左键 `TrayEvent::Clicked` 直接唤窗。
//! - `APP_ID` 与 `Options::app_id`、`GlobalShortcuts`、`SingleInstance` 严格一致。

use cpui::Waker;
use cpui_desktop::{Error, Tray, TrayItem, TrayMenu};

pub const ID_SHOW: &str = "kejian-show";
pub const ID_QUICK_CAPTURE: &str = "kejian-quick-capture";
pub const ID_STOP_ALL: &str = "kejian-stop-all";
pub const ID_SYNC_NOW: &str = "kejian-sync-now";
pub const ID_CONFLICTS: &str = "kejian-conflicts";
pub const ID_QUIT: &str = "kejian-quit";

pub fn build_menu(hotkey: &str, running_timers: usize, open_conflicts: usize) -> TrayMenu {
    let timer_label = if running_timers > 0 {
        format!("停止全部计时（{running_timers} 进行中）")
    } else {
        "当前无运行中计时器".to_string()
    };
    let conflict_label = if open_conflicts > 0 {
        format!("查看同步冲突（{open_conflicts} 待裁决）")
    } else {
        "同步状态正常".to_string()
    };
    let name = crate::platform::app_display_name();
    TrayMenu::new()
        .item(TrayItem::new(ID_SHOW, format!("打开{name}工作台")))
        .separator()
        .item(TrayItem::new(
            ID_QUICK_CAPTURE,
            format!("快速录入（{hotkey}）"),
        ))
        .item(TrayItem::new(ID_STOP_ALL, timer_label))
        .separator()
        .item(TrayItem::new(ID_SYNC_NOW, "立即同步"))
        .item(TrayItem::new(ID_CONFLICTS, conflict_label))
        .separator()
        .item(TrayItem::new(ID_QUIT, format!("退出{name}")))
}

pub fn create(
    waker: Waker,
    seed_rgb: u32,
    hotkey: &str,
    running_timers: usize,
    open_conflicts: usize,
) -> Result<Tray, Error> {
    let tray = Tray::new(crate::APP_ID, &crate::icon::tray_bitmap(seed_rgb))?;
    tray.wake_with(waker);
    tray.set_tooltip(&crate::platform::tray_tooltip());
    tray.set_menu(&build_menu(hotkey, running_timers, open_conflicts));
    Ok(tray)
}

pub fn refresh(tray: &Tray, hotkey: &str, running_timers: usize, open_conflicts: usize) {
    tray.set_menu(&build_menu(hotkey, running_timers, open_conflicts));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_reflects_timer_and_conflict_counts() {
        let m0 = build_menu("alt+shift+s", 0, 0);
        let m1 = build_menu("alt+shift+s", 2, 1);
        assert_ne!(m0, m1);
    }

    #[test]
    fn menu_ids_are_unique() {
        let ids = [
            ID_SHOW,
            ID_QUICK_CAPTURE,
            ID_STOP_ALL,
            ID_SYNC_NOW,
            ID_CONFLICTS,
            ID_QUIT,
        ];
        let set: std::collections::BTreeSet<&str> = ids.into_iter().collect();
        assert_eq!(set.len(), ids.len());
    }
}
