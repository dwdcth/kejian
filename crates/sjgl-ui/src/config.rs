//! 桌面端本地配置（`dirs::config_dir()/sjgl/desktop.toml`，仅本地保存，不参与同步）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::theme::ACCENT_PRESETS;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub dark_mode: bool,
    pub accent_seed: u32,
    pub compact: bool,
    pub hotkey: String,
    pub close_to_tray: bool,
    pub notify_enabled: bool,
    pub window_w: f32,
    pub window_h: f32,
    pub database_path: String,
    pub remote_url: String,
    pub remote_token: String,
    pub active_org_id: Option<Uuid>,
    pub auto_sync_secs: u64,
    pub import_source_path: String,
    pub import_source_autofilled: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            dark_mode: false,
            accent_seed: ACCENT_PRESETS[0].seed,
            compact: false,
            hotkey: "alt+shift+s".to_string(),
            close_to_tray: true,
            notify_enabled: true,
            window_w: 1280.0,
            window_h: 800.0,
            database_path: String::new(),
            remote_url: String::new(),
            remote_token: String::new(),
            active_org_id: None,
            auto_sync_secs: 60,
            import_source_path: String::new(),
            import_source_autofilled: false,
        }
    }
}

impl UiSettings {
    /// 默认配置文件路径：`dirs::config_dir()/sjgl/desktop.toml`。
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(sjgl_core::config::config_dir)
            .join("sjgl")
            .join("desktop.toml")
    }

    /// 从指定路径读取（测试传入临时目录，绝不触碰真实 `~`）。
    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    /// 写入指定路径（自动创建父目录；原子替换避免半写文件）。
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let encoded = toml::to_string_pretty(self).map_err(|e| format!("序列化配置失败：{e}"))?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, encoded).map_err(|e| format!("写入临时配置失败：{e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("保存配置失败：{e}"))?;
        Ok(())
    }

    /// 读取默认路径配置。
    pub fn load_default() -> Self {
        Self::load_from(&Self::default_path())
    }

    /// 解析数据库文件路径（空串回落 `sjgl_core::config::default_database_path()`）。
    pub fn resolved_db_path(&self) -> PathBuf {
        let trimmed = self.database_path.trim();
        if trimmed.is_empty() {
            sjgl_core::config::default_database_path()
        } else {
            PathBuf::from(trimmed)
        }
    }

    /// 生成 SeaORM SQLite URL。
    pub fn database_url(&self) -> String {
        let p = self.resolved_db_path();
        format!("sqlite://{}?mode=rwc", p.display())
    }
}

/// 一次性防抢输入自动回填守卫（cpui-ui-design §4.5）：
/// 仅在尚未自动回填且草稿为空、探测值非空时填入一次。
pub fn apply_autofill_guard(draft: &mut String, autofilled: &mut bool, detected: &str) -> bool {
    if !*autofilled && draft.is_empty() && !detected.trim().is_empty() {
        *draft = detected.trim().to_string();
        *autofilled = true;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("sjgl-ui-cfg-{}", Uuid::new_v4().simple()));
        let path = dir.join("desktop.toml");
        let s = UiSettings {
            dark_mode: true,
            accent_seed: 0x0D9488,
            compact: true,
            hotkey: "ctrl+shift+k".into(),
            remote_url: "http://127.0.0.1:8787".into(),
            ..Default::default()
        };
        s.save_to(&path).expect("save");
        let loaded = UiSettings::load_from(&path);
        assert!(loaded.dark_mode);
        assert_eq!(loaded.accent_seed, 0x0D9488);
        assert!(loaded.compact);
        assert_eq!(loaded.hotkey, "ctrl+shift+k");
        assert_eq!(loaded.remote_url, "http://127.0.0.1:8787");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autofill_guard_never_clobbers_user_cleared_input() {
        let mut draft = String::new();
        let mut autofilled = false;
        assert!(apply_autofill_guard(&mut draft, &mut autofilled, "/tmp/sample.db"));
        assert_eq!(draft, "/tmp/sample.db");
        assert!(autofilled);

        // 用户手动清空输入框准备输入自定义路径
        draft.clear();
        assert!(!apply_autofill_guard(&mut draft, &mut autofilled, "/tmp/sample.db"));
        assert!(draft.is_empty(), "清空后轮询不得重新抢输入");

        // 用户显式重置标记后允许再次自动回填
        autofilled = false;
        assert!(apply_autofill_guard(&mut draft, &mut autofilled, "/tmp/other.db"));
        assert_eq!(draft, "/tmp/other.db");
    }
}
