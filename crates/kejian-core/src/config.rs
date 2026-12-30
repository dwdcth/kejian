//! 刻简 (kejian) 配置。
//!
//! 目录约定：配置目录 `dirs::config_dir()/kejian`、数据目录 `dirs::data_local_dir()/kejian`。
//! 环境变量优先读取 `KEJIAN_*`，未设置时兼容回落旧版 `SJGL_*`。
//! 首次从旧版 `sjgl` 升级时通过 [`migrate_legacy_data_if_needed`] 无损复制旧库、密钥、附件与备份（保留原目录作备份）。

use std::path::{Path, PathBuf};

/// 环境读取注入（测试用闭包替代 `std::env`，规避 edition 2024 下并行测试
/// `unsafe set_var` 的 UB 与抖动；业务路径恒传真实 env）。
pub type EnvLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;

fn env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn lookup_compat(lookup: &EnvLookup<'_>, primary: &str, legacy: &str) -> Option<String> {
    lookup(primary)
        .filter(|s| !s.is_empty())
        .or_else(|| lookup(legacy).filter(|s| !s.is_empty()))
}

fn named_config_dir(lookup: &EnvLookup<'_>, name: &str) -> PathBuf {
    let base = lookup("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            lookup("HOME").filter(|s| !s.is_empty()).map(|h| {
                let mut p = PathBuf::from(h);
                p.push(".config");
                p
            })
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(name)
}

fn named_data_dir(lookup: &EnvLookup<'_>, name: &str) -> PathBuf {
    let base = lookup("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            lookup("HOME").filter(|s| !s.is_empty()).map(|h| {
                let mut p = PathBuf::from(h);
                p.push(".local/share");
                p
            })
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(name)
}

/// 配置目录（XDG_CONFIG_HOME 或 ~/.config 下的 `kejian`）。
pub fn config_dir() -> PathBuf {
    config_dir_with(&env_lookup)
}

/// 旧版 `sjgl` 配置目录（用于首次启动无损迁移）。
pub fn legacy_config_dir() -> PathBuf {
    named_config_dir(&env_lookup, "sjgl")
}

/// 数据目录（XDG_DATA_HOME 或 ~/.local/share 下的 `kejian`）。
pub fn data_dir() -> PathBuf {
    data_dir_with(&env_lookup)
}

/// 旧版 `sjgl` 数据目录（用于首次启动无损迁移）。
pub fn legacy_data_dir() -> PathBuf {
    named_data_dir(&env_lookup, "sjgl")
}

/// [`config_dir`] 的纯函数形态（`lookup` 注入环境）。
pub fn config_dir_with(lookup: &EnvLookup<'_>) -> PathBuf {
    if let Some(dir) = lookup_compat(lookup, "KEJIAN_CONFIG_DIR", "SJGL_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    named_config_dir(lookup, "kejian")
}

/// [`data_dir`] 的纯函数形态（`lookup` 注入环境）。
pub fn data_dir_with(lookup: &EnvLookup<'_>) -> PathBuf {
    if let Some(dir) = lookup_compat(lookup, "KEJIAN_DATA_DIR", "SJGL_DATA_DIR") {
        return PathBuf::from(dir);
    }
    named_data_dir(lookup, "kejian")
}

/// 默认本地数据库文件：`<数据目录>/kejian.sqlite`。
pub fn default_database_path() -> PathBuf {
    data_dir().join("kejian.sqlite")
}

/// 旧版默认本地数据库文件：`<旧数据目录>/sjgl.sqlite`。
pub fn legacy_database_path() -> PathBuf {
    legacy_data_dir().join("sjgl.sqlite")
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if ty.is_file() && !target.exists() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// 无损把旧版 `sjgl` 数据目录（`sjgl.sqlite` + `-wal`/`-shm`、`master.key`、`storage/`、`backups/`）
/// 复制到新版 `kejian` 目录；仅在新库不存在且旧库存在时执行，保留旧目录不删除。
pub fn migrate_legacy_data_in(legacy_dir: &Path, new_dir: &Path) -> std::io::Result<bool> {
    if legacy_dir == new_dir {
        return Ok(false);
    }
    let old_db = legacy_dir.join("sjgl.sqlite");
    let new_db = new_dir.join("kejian.sqlite");
    if new_db.exists() || !old_db.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(new_dir)?;
    std::fs::copy(&old_db, &new_db)?;
    for suffix in ["-wal", "-shm"] {
        let old_side = legacy_dir.join(format!("sjgl.sqlite{suffix}"));
        let new_side = new_dir.join(format!("kejian.sqlite{suffix}"));
        if old_side.exists() && !new_side.exists() {
            std::fs::copy(&old_side, &new_side)?;
        }
    }
    let old_key = legacy_dir.join("master.key");
    let new_key = new_dir.join("master.key");
    if old_key.exists() && !new_key.exists() {
        std::fs::copy(&old_key, &new_key)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&new_key, std::fs::Permissions::from_mode(0o600));
        }
    }
    copy_dir_recursive(&legacy_dir.join("storage"), &new_dir.join("storage"))?;
    copy_dir_recursive(&legacy_dir.join("backups"), &new_dir.join("backups"))?;
    Ok(true)
}

/// 默认路径执行一次性 `sjgl` -> `kejian` 数据目录无损迁移（显式设置 `KEJIAN_DATA_DIR` / `SJGL_DATA_DIR` 时跳过）。
pub fn migrate_legacy_data_if_needed() -> bool {
    if std::env::var_os("KEJIAN_DATA_DIR").is_some()
        || std::env::var_os("SJGL_DATA_DIR").is_some()
    {
        return false;
    }
    let legacy = legacy_data_dir();
    let current = data_dir();
    migrate_legacy_data_in(&legacy, &current).unwrap_or(false)
}

#[derive(Clone, Debug)]
pub struct Config {
    /// 数据库 URL（`sqlite:` 文件或 `postgres://`；默认本地 SQLite 文件）。
    pub database_url: String,
    /// 绑定 Server 的地址（`kejian-server` / `kejian-cli serve` 用）。
    pub host: String,
    pub port: u16,
    /// 本设备 id（同步协议 `device_id`；默认随机，持久层 `sync_state` 可覆盖）。
    pub device_id: String,
    /// 远端 Server URL（未绑定 = 纯单机）。
    pub remote_url: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            database_url: format!("sqlite://{}", default_database_path().display()),
            host: "127.0.0.1".into(),
            port: 8787,
            device_id: format!("device-{}", uuid::Uuid::new_v4().simple()),
            remote_url: None,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Config::from_lookup(&env_lookup)
    }

    /// [`from_env`] 的纯函数形态（`lookup` 注入环境；测试走这里）。
    pub fn from_lookup(lookup: &EnvLookup<'_>) -> Self {
        Config {
            database_url: lookup_compat(lookup, "KEJIAN_DATABASE_URL", "SJGL_DATABASE_URL")
                .unwrap_or_else(|| {
                    format!(
                        "sqlite://{}",
                        data_dir_with(lookup).join("kejian.sqlite").display()
                    )
                }),
            host: lookup_compat(lookup, "KEJIAN_HOST", "SJGL_HOST")
                .unwrap_or_else(|| "127.0.0.1".into()),
            port: lookup_compat(lookup, "KEJIAN_PORT", "SJGL_PORT")
                .and_then(|p| p.parse().ok())
                .unwrap_or(8787),
            device_id: lookup_compat(lookup, "KEJIAN_DEVICE_ID", "SJGL_DEVICE_ID")
                .unwrap_or_else(|| format!("device-{}", uuid::Uuid::new_v4().simple())),
            remote_url: lookup_compat(lookup, "KEJIAN_REMOTE_URL", "SJGL_REMOTE_URL"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn map_env(pairs: &[(&str, Option<&str>)]) -> HashMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
            .collect()
    }

    fn lookup_of(m: HashMap<String, Option<String>>) -> impl Fn(&str) -> Option<String> {
        move |k: &str| m.get(k).cloned().flatten()
    }

    /// 纯函数注入替代 `unsafe set_var`（edition 2024 并行安全）。
    #[test]
    fn env_overrides_and_default_url() {
        // KEJIAN_DATA_DIR 优先于旧版 SJGL_DATA_DIR
        let m = map_env(&[
            ("KEJIAN_DATA_DIR", Some("/tmp/kejian-data-test")),
            ("SJGL_DATA_DIR", Some("/tmp/legacy-data-test")),
        ]);
        assert_eq!(
            data_dir_with(&lookup_of(m)),
            PathBuf::from("/tmp/kejian-data-test")
        );

        // 旧版 SJGL_DATA_DIR 兼容回落
        let m = map_env(&[("SJGL_DATA_DIR", Some("/tmp/kejian-data-test"))]);
        assert_eq!(
            data_dir_with(&lookup_of(m)),
            PathBuf::from("/tmp/kejian-data-test")
        );

        // 无覆盖：XDG_DATA_HOME → HOME 回退 → "."。
        let m = map_env(&[("XDG_DATA_HOME", Some("/xdg/data"))]);
        assert_eq!(
            data_dir_with(&lookup_of(m)),
            PathBuf::from("/xdg/data/kejian")
        );
        let m = map_env(&[("HOME", Some("/home/u"))]);
        assert_eq!(
            data_dir_with(&lookup_of(m)),
            PathBuf::from("/home/u/.local/share/kejian")
        );
        assert_eq!(data_dir_with(&|_| None), PathBuf::from("./kejian"));

        // 配置目录同理
        let m = map_env(&[("KEJIAN_CONFIG_DIR", Some("/cfg-override"))]);
        assert_eq!(
            config_dir_with(&lookup_of(m)),
            PathBuf::from("/cfg-override")
        );

        // 默认数据库 URL 指向数据目录下的 kejian.sqlite
        let m = map_env(&[("KEJIAN_DATA_DIR", Some("/tmp/kejian-data-test"))]);
        let cfg = Config::from_lookup(&lookup_of(m));
        assert_eq!(
            cfg.database_url,
            "sqlite:///tmp/kejian-data-test/kejian.sqlite"
        );

        // 显式 database_url / host / port 覆盖
        let m = map_env(&[
            ("KEJIAN_DATABASE_URL", Some("sqlite::memory:")),
            ("KEJIAN_HOST", Some("0.0.0.0")),
            ("KEJIAN_PORT", Some("9999")),
            ("KEJIAN_REMOTE_URL", Some("https://sync.example")),
        ]);
        let cfg = Config::from_lookup(&lookup_of(m));
        assert_eq!(cfg.database_url, "sqlite::memory:");
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 9999);
        assert_eq!(cfg.remote_url.as_deref(), Some("https://sync.example"));

        // 空串 remote_url 视为未绑定；坏端口回退默认
        let m = map_env(&[("KEJIAN_REMOTE_URL", Some("")), ("KEJIAN_PORT", Some("x"))]);
        let cfg = Config::from_lookup(&lookup_of(m));
        assert_eq!(cfg.remote_url, None);
        assert_eq!(cfg.port, 8787);
    }

    #[test]
    fn migrate_legacy_data_copies_sqlite_key_and_storage_idempotently() {
        let root = std::env::temp_dir().join(format!("kejian-mig-{}", uuid::Uuid::new_v4().simple()));
        let legacy = root.join("sjgl");
        let current = root.join("kejian");
        std::fs::create_dir_all(legacy.join("storage/app/notes")).unwrap();
        std::fs::create_dir_all(legacy.join("backups")).unwrap();
        std::fs::write(legacy.join("sjgl.sqlite"), b"sqlite-main").unwrap();
        std::fs::write(legacy.join("sjgl.sqlite-wal"), b"sqlite-wal").unwrap();
        std::fs::write(legacy.join("master.key"), b"secret-key").unwrap();
        std::fs::write(legacy.join("storage/app/notes/a.png"), b"png-bytes").unwrap();
        std::fs::write(legacy.join("backups/sjgl-2026-12-28.sqlite"), b"bak").unwrap();

        assert!(migrate_legacy_data_in(&legacy, &current).unwrap());
        assert_eq!(std::fs::read(current.join("kejian.sqlite")).unwrap(), b"sqlite-main");
        assert_eq!(std::fs::read(current.join("kejian.sqlite-wal")).unwrap(), b"sqlite-wal");
        assert_eq!(std::fs::read(current.join("master.key")).unwrap(), b"secret-key");
        assert_eq!(
            std::fs::read(current.join("storage/app/notes/a.png")).unwrap(),
            b"png-bytes"
        );
        assert_eq!(
            std::fs::read(current.join("backups/sjgl-2026-12-28.sqlite")).unwrap(),
            b"bak"
        );
        // 旧目录完整保留作备份
        assert!(legacy.join("sjgl.sqlite").exists());

        // 二次调用幂等返回 false，且不覆盖新库内容
        std::fs::write(current.join("kejian.sqlite"), b"new-writes").unwrap();
        assert!(!migrate_legacy_data_in(&legacy, &current).unwrap());
        assert_eq!(std::fs::read(current.join("kejian.sqlite")).unwrap(), b"new-writes");

        let _ = std::fs::remove_dir_all(&root);
    }
}
