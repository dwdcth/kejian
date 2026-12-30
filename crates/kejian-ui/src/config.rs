//! 桌面端本地配置（`dirs::config_dir()/kejian/desktop.toml`，仅本地保存，不参与同步）。
//!
//! 首次启动若新版配置不存在且旧版 `sjgl/desktop.toml` 存在，将自动无损复制迁移（保留原文件作备份）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::theme::ACCENT_PRESETS;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub dark_mode: bool,
    pub accent_seed: u32,
    pub compact: bool,
    pub hotkey: String,
    pub close_to_tray: bool,
    pub launch_minimized: bool,
    pub tray_resident_hint_shown: bool,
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

impl std::fmt::Debug for UiSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let token_redacted = if self.remote_token.is_empty() {
            ""
        } else {
            "***"
        };
        f.debug_struct("UiSettings")
            .field("dark_mode", &self.dark_mode)
            .field("accent_seed", &self.accent_seed)
            .field("compact", &self.compact)
            .field("hotkey", &self.hotkey)
            .field("close_to_tray", &self.close_to_tray)
            .field("launch_minimized", &self.launch_minimized)
            .field("tray_resident_hint_shown", &self.tray_resident_hint_shown)
            .field("notify_enabled", &self.notify_enabled)
            .field("window_w", &self.window_w)
            .field("window_h", &self.window_h)
            .field("database_path", &self.database_path)
            .field("remote_url", &self.remote_url)
            .field("remote_token", &token_redacted)
            .field("active_org_id", &self.active_org_id)
            .field("auto_sync_secs", &self.auto_sync_secs)
            .field("import_source_path", &self.import_source_path)
            .field("import_source_autofilled", &self.import_source_autofilled)
            .finish()
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            dark_mode: false,
            accent_seed: ACCENT_PRESETS[0].seed,
            compact: false,
            hotkey: "alt+shift+s".to_string(),
            close_to_tray: true,
            launch_minimized: false,
            tray_resident_hint_shown: false,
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
    /// 默认配置文件路径：`dirs::config_dir()/kejian/desktop.toml`。
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(kejian_core::config::config_dir)
            .join("kejian")
            .join("desktop.toml")
    }

    /// 旧版配置文件路径：`dirs::config_dir()/sjgl/desktop.toml`。
    pub fn legacy_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(kejian_core::config::legacy_config_dir)
            .join("sjgl")
            .join("desktop.toml")
    }

    /// 无损迁移旧版 `sjgl/desktop.toml` 到 `kejian/desktop.toml`；
    /// 若旧配置显式指向旧默认 `sjgl.sqlite`，自动清为空串以切换到已迁移的 `kejian.sqlite`。
    pub fn migrate_legacy_config_in(
        legacy_path: &Path,
        new_path: &Path,
        legacy_db: &Path,
    ) -> std::io::Result<bool> {
        if new_path.exists() || !legacy_path.exists() {
            return Ok(false);
        }
        if let Some(parent) = new_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = std::fs::read_to_string(legacy_path)?;
        let content = match toml::from_str::<UiSettings>(&raw) {
            Ok(mut parsed) => {
                if !parsed.database_path.trim().is_empty()
                    && Path::new(parsed.database_path.trim()) == legacy_db
                {
                    parsed.database_path.clear();
                }
                toml::to_string_pretty(&parsed).unwrap_or(raw)
            }
            Err(_) => raw,
        };
        let tmp = new_path.with_extension("toml.tmp");
        std::fs::write(&tmp, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, new_path)?;
        Ok(true)
    }

    /// 在默认路径执行一次性旧版配置无损迁移。
    pub fn migrate_legacy_config_if_needed() -> bool {
        let legacy = Self::legacy_path();
        let current = Self::default_path();
        let legacy_db = kejian_core::config::legacy_database_path();
        match Self::migrate_legacy_config_in(&legacy, &current, &legacy_db) {
            Ok(migrated) => {
                if migrated {
                    tracing::info!(
                        from = %legacy.display(),
                        to = %current.display(),
                        "已从旧版 sjgl 配置无损迁移到 kejian（原文件已保留）"
                    );
                }
                migrated
            }
            Err(e) => {
                tracing::warn!(error = %e, "旧版 sjgl 配置迁移失败，将继续使用默认配置");
                false
            }
        }
    }

    /// 从指定路径读取（返回 `(settings, corrupted)`）；
    /// 若文件存在但 TOML 解析失败，先备份为 `desktop.toml.corrupt.bak`（若备份尚不存在）并标记 `corrupted = true`，
    /// 避免自动保存静默覆盖损坏配置导致用户原连接信息丢失。
    pub fn load_from_with_status(path: &Path) -> (Self, bool) {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return (Self::default(), false);
        };
        match toml::from_str(&raw) {
            Ok(s) => (s, false),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "桌面配置文件损坏，已回退默认并保留备份");
                let bak = path.with_extension("toml.corrupt.bak");
                if !bak.exists() {
                    let _ = std::fs::copy(path, &bak);
                }
                (Self::default(), true)
            }
        }
    }

    /// 从指定路径读取（测试传入临时目录，绝不触碰真实 `~`）。
    pub fn load_from(path: &Path) -> Self {
        Self::load_from_with_status(path).0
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

    /// 读取默认路径配置及损坏标志。
    pub fn load_default_with_status() -> (Self, bool) {
        Self::load_from_with_status(&Self::default_path())
    }

    /// 读取默认路径配置。
    pub fn load_default() -> Self {
        Self::load_default_with_status().0
    }

    /// 解析数据库文件路径（空串回落 `kejian_core::config::default_database_path()`）。
    pub fn resolved_db_path(&self) -> PathBuf {
        let trimmed = self.database_path.trim();
        if trimmed.is_empty() {
            kejian_core::config::default_database_path()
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
        let dir = std::env::temp_dir().join(format!("kejian-ui-cfg-{}", Uuid::new_v4().simple()));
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

        draft.clear();
        assert!(!apply_autofill_guard(&mut draft, &mut autofilled, "/tmp/sample.db"));
        assert!(draft.is_empty(), "清空后轮询不得重新抢输入");

        autofilled = false;
        assert!(apply_autofill_guard(&mut draft, &mut autofilled, "/tmp/other.db"));
        assert_eq!(draft, "/tmp/other.db");
    }

    #[test]
    fn debug_redacts_remote_token() {
        let s = UiSettings {
            remote_token: "sk-super-secret-token-999".into(),
            ..Default::default()
        };
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("sk-super-secret-token-999"), "token leaked: {dbg}");
        assert!(dbg.contains("***"), "expected redaction marker: {dbg}");
    }

    #[test]
    fn corrupt_config_sets_flag_and_preserves_backup() {
        let dir = std::env::temp_dir().join(format!("kejian-ui-corrupt-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop.toml");
        std::fs::write(&path, "dark_mode = [not valid toml").unwrap();
        let (loaded, corrupted) = UiSettings::load_from_with_status(&path);
        assert!(corrupted);
        assert!(!loaded.dark_mode);
        let bak = path.with_extension("toml.corrupt.bak");
        assert!(bak.is_file());
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            "dark_mode = [not valid toml"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_legacy_config_rewrites_default_db_path() {
        let dir = std::env::temp_dir().join(format!("kejian-ui-mig-{}", Uuid::new_v4().simple()));
        let legacy_cfg = dir.join("sjgl/desktop.toml");
        let new_cfg = dir.join("kejian/desktop.toml");
        let legacy_db = dir.join("data/sjgl/sjgl.sqlite");
        std::fs::create_dir_all(legacy_cfg.parent().unwrap()).unwrap();
        let orig = UiSettings {
            dark_mode: true,
            database_path: legacy_db.display().to_string(),
            remote_url: "https://sync.example".into(),
            ..Default::default()
        };
        orig.save_to(&legacy_cfg).unwrap();

        assert!(UiSettings::migrate_legacy_config_in(&legacy_cfg, &new_cfg, &legacy_db).unwrap());
        let migrated = UiSettings::load_from(&new_cfg);
        assert!(migrated.dark_mode);
        assert_eq!(migrated.remote_url, "https://sync.example");
        assert!(migrated.database_path.is_empty(), "应自动清空以切换到 kejian.sqlite");
        assert!(!UiSettings::migrate_legacy_config_in(&legacy_cfg, &new_cfg, &legacy_db).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
