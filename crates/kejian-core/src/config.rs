//! 刻简 (kejian) 配置。
//!
//! 目录约定：配置目录 `dirs::config_dir()/kejian`、数据目录 `dirs::data_local_dir()/kejian`。
//! 环境变量读取 `KEJIAN_*`。

use std::path::PathBuf;

/// 环境读取注入（测试用闭包替代 `std::env`，规避 edition 2024 下并行测试
/// `unsafe set_var` 的 UB 与抖动；业务路径恒传真实 env）。
pub type EnvLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;

fn env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn lookup_non_empty(lookup: &EnvLookup<'_>, key: &str) -> Option<String> {
    lookup(key).filter(|s| !s.is_empty())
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

/// 数据目录（XDG_DATA_HOME 或 ~/.local/share 下的 `kejian`）。
pub fn data_dir() -> PathBuf {
    data_dir_with(&env_lookup)
}

/// [`config_dir`] 的纯函数形态（`lookup` 注入环境）。
pub fn config_dir_with(lookup: &EnvLookup<'_>) -> PathBuf {
    if let Some(dir) = lookup_non_empty(lookup, "KEJIAN_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    named_config_dir(lookup, "kejian")
}

/// [`data_dir`] 的纯函数形态（`lookup` 注入环境）。
pub fn data_dir_with(lookup: &EnvLookup<'_>) -> PathBuf {
    if let Some(dir) = lookup_non_empty(lookup, "KEJIAN_DATA_DIR") {
        return PathBuf::from(dir);
    }
    named_data_dir(lookup, "kejian")
}

/// 默认本地数据库文件：`<数据目录>/kejian.sqlite`。
pub fn default_database_path() -> PathBuf {
    data_dir().join("kejian.sqlite")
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
            database_url: lookup_non_empty(lookup, "KEJIAN_DATABASE_URL")
                .unwrap_or_else(|| {
                    format!(
                        "sqlite://{}",
                        data_dir_with(lookup).join("kejian.sqlite").display()
                    )
                }),
            host: lookup_non_empty(lookup, "KEJIAN_HOST")
                .unwrap_or_else(|| "127.0.0.1".into()),
            port: lookup_non_empty(lookup, "KEJIAN_PORT")
                .and_then(|p| p.parse().ok())
                .unwrap_or(8787),
            device_id: lookup_non_empty(lookup, "KEJIAN_DEVICE_ID")
                .unwrap_or_else(|| format!("device-{}", uuid::Uuid::new_v4().simple())),
            remote_url: lookup_non_empty(lookup, "KEJIAN_REMOTE_URL"),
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
        // KEJIAN_DATA_DIR 覆盖默认数据目录
        let m = map_env(&[("KEJIAN_DATA_DIR", Some("/tmp/kejian-data-test"))]);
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
}
