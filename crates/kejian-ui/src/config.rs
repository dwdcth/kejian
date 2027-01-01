//! 桌面端本地配置（`dirs::config_dir()/kejian/desktop.toml`，仅本地保存，不参与同步）。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::theme::ACCENT_PRESETS;

/// 笔记内 HTTP/HTTPS 外链图片加载策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteImageMode {
    /// 下载校验后持久化到当前工作空间图库并改写为本地链接（永久离线可用、支持跨设备同步）。
    #[default]
    PersistToLibrary,
    /// 仅下载到本机磁盘缓存（秒开且离线可用，不修改笔记正文与同步版本号）。
    CacheOnly,
    /// 禁用所有外链图片网络请求（纯离线隐私模式）。
    Disabled,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub dark_mode: bool,
    pub accent_seed: u32,
    pub compact: bool,
    pub show_tab_badges: bool,
    pub remote_image_mode: RemoteImageMode,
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
    pub workbench_left_w: f32,
    pub workbench_right_w: f32,
    pub notes_left_w: f32,
    pub context_right_w: f32,
    pub expanded_note_folders: BTreeMap<String, Vec<Uuid>>,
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
            .field("show_tab_badges", &self.show_tab_badges)
            .field("remote_image_mode", &self.remote_image_mode)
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
            .field("workbench_left_w", &self.workbench_left_w)
            .field("workbench_right_w", &self.workbench_right_w)
            .field("notes_left_w", &self.notes_left_w)
            .field("context_right_w", &self.context_right_w)
            .field("expanded_note_folders_orgs", &self.expanded_note_folders.len())
            .finish()
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            dark_mode: false,
            accent_seed: ACCENT_PRESETS[0].seed,
            compact: false,
            show_tab_badges: true,
            remote_image_mode: RemoteImageMode::PersistToLibrary,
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
            workbench_left_w: 212.0,
            workbench_right_w: 368.0,
            notes_left_w: 240.0,
            context_right_w: 320.0,
            expanded_note_folders: BTreeMap::new(),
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

    /// 读取指定组织已保存的展开文件夹集合（默认为空，即全部折叠）。
    pub fn expanded_folders_for_org(&self, org_id: Uuid) -> HashSet<Uuid> {
        if org_id.is_nil() {
            return HashSet::new();
        }
        self.expanded_note_folders
            .get(&org_id.to_string())
            .map(|v| v.iter().copied().collect())
            .unwrap_or_default()
    }

    /// 更新指定组织的展开文件夹集合；返回是否发生实际变更（避免无意义写盘）。
    pub fn set_expanded_folders_for_org(
        &mut self,
        org_id: Uuid,
        expanded: &HashSet<Uuid>,
    ) -> bool {
        if org_id.is_nil() {
            return false;
        }
        let key = org_id.to_string();
        if expanded.is_empty() {
            return self.expanded_note_folders.remove(&key).is_some();
        }
        let mut sorted: Vec<Uuid> = expanded.iter().copied().collect();
        sorted.sort_unstable();
        sorted.dedup();
        if self.expanded_note_folders.get(&key) == Some(&sorted) {
            return false;
        }
        self.expanded_note_folders.insert(key, sorted);
        true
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
            show_tab_badges: false,
            hotkey: "ctrl+shift+k".into(),
            remote_url: "http://127.0.0.1:8787".into(),
            ..Default::default()
        };
        s.save_to(&path).expect("save");
        let loaded = UiSettings::load_from(&path);
        assert!(loaded.dark_mode);
        assert_eq!(loaded.accent_seed, 0x0D9488);
        assert!(loaded.compact);
        assert!(!loaded.show_tab_badges);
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
    fn expanded_note_folders_roundtrip_and_compat_default() {
        let dir = std::env::temp_dir().join(format!("kejian-ui-exp-{}", Uuid::new_v4().simple()));
        let path = dir.join("desktop.toml");

        // 旧版配置缺省字段应解析为空映射
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "dark_mode = true\ncompact = false\n").unwrap();
        let legacy = UiSettings::load_from(&path);
        assert!(legacy.expanded_note_folders.is_empty());
        assert_eq!(legacy.remote_image_mode, RemoteImageMode::PersistToLibrary);

        let org_a = Uuid::from_u128(0xAAAA_0001);
        let org_b = Uuid::from_u128(0xBBBB_0001);
        let fa1 = Uuid::from_u128(0x0001_0002);
        let fa2 = Uuid::from_u128(0x0001_0001);
        let fb1 = Uuid::from_u128(0x0002_0001);

        let mut s = legacy;
        let set_a: HashSet<Uuid> = [fa1, fa2].into_iter().collect();
        let set_b: HashSet<Uuid> = [fb1].into_iter().collect();
        assert!(s.set_expanded_folders_for_org(org_a, &set_a));
        assert!(!s.set_expanded_folders_for_org(org_a, &set_a), "unchanged set must return false");
        assert!(s.set_expanded_folders_for_org(org_b, &set_b));
        assert!(!s.set_expanded_folders_for_org(Uuid::nil(), &set_a));
        assert_eq!(
            s.expanded_note_folders.get(&org_a.to_string()).unwrap(),
            &vec![fa2, fa1]
        );

        s.remote_image_mode = RemoteImageMode::CacheOnly;
        s.save_to(&path).expect("save");
        let reloaded = UiSettings::load_from(&path);
        assert_eq!(reloaded.remote_image_mode, RemoteImageMode::CacheOnly);
        assert_eq!(reloaded.expanded_folders_for_org(org_a), set_a);
        assert_eq!(reloaded.expanded_folders_for_org(org_b), set_b);
        assert!(reloaded.expanded_folders_for_org(Uuid::nil()).is_empty());

        // 清空集合时移除对应 org 键
        let mut s2 = reloaded;
        assert!(s2.set_expanded_folders_for_org(org_a, &HashSet::new()));
        assert!(!s2.expanded_note_folders.contains_key(&org_a.to_string()));
        assert!(!s2.set_expanded_folders_for_org(org_a, &HashSet::new()));
        assert_eq!(s2.expanded_folders_for_org(org_b), set_b);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
