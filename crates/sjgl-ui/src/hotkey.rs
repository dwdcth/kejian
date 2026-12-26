//! 全局热键（基于 `cpui-desktop::GlobalShortcuts`）。
//!
//! 遵循 CPUI 0.4.3 红线：
//! - `APP_ID` 与 `Options::app_id`、`Tray`、`SingleInstance` 严格一致；
//! - `Shortcut::parse` 使用连字符 `-`，归一化配置串中 `+`→`-`、`control→ctrl`、
//!   `cmd/command/meta→super`、`option→alt`。

use cpui::{Shortcut, Waker};
use cpui_desktop::{Event as ShortcutEvent, GlobalShortcuts};

const MODIFIERS: &[&str] = &[
    "alt", "ctrl", "control", "shift", "super", "meta", "cmd", "command", "option", "mod",
];

const SHORTCUT_DESC: &str = "sjgl: 唤出工作台并聚焦快速录入";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyTone {
    Ok,
    Warn,
    Bad,
}

/// 将任意常见热键配置串归一化为 CPUI `Shortcut::parse` 接受的连字符格式。
pub fn normalize_shortcut_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = if trimmed.contains('+') {
        trimmed.split('+').map(str::trim).collect()
    } else {
        trimmed.split('-').map(str::trim).collect()
    };
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let mut normalized = Vec::with_capacity(parts.len());
    let last_idx = parts.len() - 1;
    for (i, seg) in parts.iter().enumerate() {
        let lower = seg.to_ascii_lowercase();
        if i < last_idx {
            let mapped = match lower.as_str() {
                "control" | "ctrl" => "ctrl",
                "command" | "cmd" | "meta" | "super" => "super",
                "option" | "alt" => "alt",
                "shift" => "shift",
                "mod" => "mod",
                _ => return None,
            };
            normalized.push(mapped.to_string());
        } else {
            normalized.push(lower);
        }
    }
    Some(normalized.join("-"))
}

/// 校验配置串（用于设置页即时校验与单测）。
pub fn validate(hotkey: &str) -> Result<(), String> {
    let normalized = normalize_shortcut_str(hotkey)
        .ok_or_else(|| format!("无效的热键修饰符或空段：{hotkey:?}"))?;
    let parts: Vec<&str> = normalized.split('-').collect();
    if parts.is_empty() {
        return Err(format!("空热键：{hotkey:?}"));
    }
    let (mods, keys) = parts.split_at(parts.len() - 1);
    let key = keys[0];
    let key_ok = {
        let up = key.to_ascii_uppercase();
        let single = up.chars().count() == 1
            && up.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
        let fnkey = up.starts_with('F')
            && up.len() <= 3
            && up[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n));
        single || fnkey
    };
    if !key_ok {
        const WORDS: &[&str] = &[
            "space", "tab", "enter", "escape", "esc", "backspace", "delete", "insert", "home",
            "end", "pageup", "pagedown", "left", "right", "up", "down", "comma", "period",
            "semicolon", "quote", "minus", "equal",
        ];
        if !WORDS.contains(&key) {
            return Err(format!("无法识别的主键：{key:?}"));
        }
    }
    for m in mods {
        if !MODIFIERS.contains(m) {
            return Err(format!("无法识别的修饰键：{m:?}"));
        }
    }
    Ok(())
}

/// 归一化并解析为 `cpui::Shortcut`。
pub fn parse_shortcut(raw: &str) -> Option<Shortcut> {
    let norm = normalize_shortcut_str(raw)?;
    Shortcut::parse(&norm)
}

pub struct HotkeyManager {
    backend: Option<GlobalShortcuts>,
    active: Option<Shortcut>,
    status: (HotkeyTone, String),
}

impl HotkeyManager {
    pub fn init(waker: Waker, hotkey: &str) -> Self {
        let backend = match GlobalShortcuts::new(crate::APP_ID) {
            Ok(s) => {
                s.wake_with(waker);
                Some(s)
            }
            Err(e) => {
                return Self {
                    backend: None,
                    active: None,
                    status: (
                        HotkeyTone::Warn,
                        format!("全局热键不可用（{e}），可用托盘菜单触发"),
                    ),
                };
            }
        };
        let mut mgr = Self {
            backend,
            active: None,
            status: (HotkeyTone::Warn, "正在注册全局热键…".into()),
        };
        mgr.register_hotkey(hotkey);
        mgr
    }

    pub fn status(&self) -> (HotkeyTone, &str) {
        (self.status.0, &self.status.1)
    }

    pub fn rebind(&mut self, hotkey: &str) {
        if let (Some(backend), Some(prev)) = (&self.backend, self.active.take()) {
            backend.unregister(prev);
        }
        if self.backend.is_none() {
            return;
        }
        self.register_hotkey(hotkey);
    }

    fn register_hotkey(&mut self, hotkey: &str) {
        if let Err(e) = validate(hotkey) {
            self.status = (HotkeyTone::Bad, format!("热键格式无效：{e}"));
            return;
        }
        let Some(sc) = parse_shortcut(hotkey) else {
            self.status = (
                HotkeyTone::Bad,
                format!("热键 {hotkey} 不受当前平台快捷键格式支持"),
            );
            return;
        };
        let Some(backend) = &self.backend else {
            return;
        };
        match backend.register(sc, SHORTCUT_DESC) {
            Ok(()) => {
                self.active = Some(sc);
                let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
                self.status = (
                    HotkeyTone::Ok,
                    if wayland {
                        format!("已请求注册 {sc}（Wayland Portal）")
                    } else {
                        format!("全局热键 {sc} 已生效")
                    },
                );
            }
            Err(e) => {
                self.status = (HotkeyTone::Bad, format!("注册 {hotkey} 失败：{e}"));
            }
        }
    }

    pub fn poll_events(&mut self) -> Vec<ShortcutEvent> {
        let Some(backend) = &self.backend else {
            return Vec::new();
        };
        let events: Vec<ShortcutEvent> = backend.events().collect();
        for ev in &events {
            if let ShortcutEvent::Rejected(sc) = ev {
                self.status = (
                    HotkeyTone::Bad,
                    format!(
                        "热键 {sc} 被桌面拒绝（需确认 {}.desktop 与 Portal 授权）",
                        crate::APP_ID
                    ),
                );
                if self.active == Some(*sc) {
                    self.active = None;
                }
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_maps_all_modifier_aliases() {
        assert_eq!(normalize_shortcut_str("alt+q").as_deref(), Some("alt-q"));
        assert_eq!(
            normalize_shortcut_str("Control + Option + S").as_deref(),
            Some("ctrl-alt-s")
        );
        assert_eq!(
            normalize_shortcut_str("Cmd+Shift+K").as_deref(),
            Some("super-shift-k")
        );
        assert_eq!(
            normalize_shortcut_str("Command+Space").as_deref(),
            Some("super-space")
        );
        assert_eq!(
            normalize_shortcut_str("Meta+Enter").as_deref(),
            Some("super-enter")
        );
        assert_eq!(normalize_shortcut_str("alt-shift-s").as_deref(), Some("alt-shift-s"));
        assert_eq!(normalize_shortcut_str(""), None);
        assert_eq!(normalize_shortcut_str("banana+q"), None);
        assert_eq!(normalize_shortcut_str("alt+"), None);
    }

    #[test]
    fn validate_and_parse_shortcuts() {
        assert!(validate("alt+shift+s").is_ok());
        assert!(validate("Ctrl + Shift + A").is_ok());
        assert!(validate("F9").is_ok());
        assert!(validate("Cmd+Space").is_ok());
        assert!(parse_shortcut("alt+shift+s").is_some());
        assert!(parse_shortcut("Option+Q").is_some());
        assert!(parse_shortcut("Control+K").is_some());
        assert!(validate("alt+F99").is_err());
        assert!(validate("alt+unknownkey").is_err());
    }
}
