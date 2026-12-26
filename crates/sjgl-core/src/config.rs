//! sjgl 配置（`solidtime/rust/src/config.rs` 迁入并换 sjgl 约定）。
//!
//! 目录约定（SPEC 头部）：配置目录 `dirs::config_dir()/sjgl`、数据目录
//! `dirs::data_local_dir()/sjgl`。本 crate 不引入 `dirs` 依赖（桌面/CLI 层
//! 职责），按 XDG 约定回退并允许 `SJGL_CONFIG_DIR` / `SJGL_DATA_DIR` 覆盖。

use std::path::PathBuf;

/// 环境读取注入（测试用闭包替代 `std::env`，规避 edition 2024 下并行测试
/// `unsafe set_var` 的 UB 与抖动；业务路径恒传真实 env）。
pub type EnvLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;

fn env_lookup(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// 配置目录（XDG_CONFIG_HOME 或 ~/.config 下的 `sjgl`）。
pub fn config_dir() -> PathBuf {
    config_dir_with(&env_lookup)
}

/// 数据目录（XDG_DATA_HOME 或 ~/.local/share 下的 `sjgl`）。
pub fn data_dir() -> PathBuf {
    data_dir_with(&env_lookup)
}

/// [`config_dir`] 的纯函数形态（`lookup` 注入环境）。
pub fn config_dir_with(lookup: &EnvLookup<'_>) -> PathBuf {
    if let Some(dir) = lookup("SJGL_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    let base = lookup("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| lookup("HOME").filter(|s| !s.is_empty()).map(|h| {
            let mut p = PathBuf::from(h);
            p.push(".config");
            p
        }))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("sjgl")
}

/// [`data_dir`] 的纯函数形态（`lookup` 注入环境）。
pub fn data_dir_with(lookup: &EnvLookup<'_>) -> PathBuf {
    if let Some(dir) = lookup("SJGL_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let base = lookup("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| lookup("HOME").filter(|s| !s.is_empty()).map(|h| {
            let mut p = PathBuf::from(h);
            p.push(".local/share");
            p
        }))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("sjgl")
}

/// 默认本地数据库文件：`<数据目录>/sjgl.sqlite`。
pub fn default_database_path() -> PathBuf {
    data_dir().join("sjgl.sqlite")
}

#[derive(Clone, Debug)]
pub struct Config {
    /// 数据库 URL（`sqlite:` 文件或 `postgres://`；默认本地 SQLite 文件）。
    pub database_url: String,
    /// 绑定 Server 的地址（`sjgl-server` / `sjgl-cli serve` 用）。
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
            database_url: format!(
                "sqlite://{}",
                default_database_path().display()
            ),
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
            database_url: lookup("SJGL_DATABASE_URL").unwrap_or_else(|| {
                format!("sqlite://{}", data_dir_with(lookup).join("sjgl.sqlite").display())
            }),
            host: lookup("SJGL_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            port: lookup("SJGL_PORT")
                .and_then(|p| p.parse().ok())
                .unwrap_or(8787),
            device_id: lookup("SJGL_DEVICE_ID")
                .unwrap_or_else(|| format!("device-{}", uuid::Uuid::new_v4().simple())),
            remote_url: lookup("SJGL_REMOTE_URL").filter(|s| !s.is_empty()),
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

    /// 纯函数注入替代 `unsafe set_var`（审查项：并行测试改写进程 env 在
    /// edition 2024 是 UB 且偶发抖动）。
    #[test]
    fn env_overrides_and_default_url() {
        // SJGL_DATA_DIR 覆盖。
        let m = map_env(&[("SJGL_DATA_DIR", Some("/tmp/sjgl-data-test"))]);
        let lookup = lookup_of(m);
        assert_eq!(data_dir_with(&lookup), PathBuf::from("/tmp/sjgl-data-test"));

        // 无覆盖：XDG_DATA_HOME → HOME 回退 → "."。
        let m = map_env(&[("XDG_DATA_HOME", Some("/xdg/data"))]);
        assert_eq!(
            data_dir_with(&lookup_of(m)),
            PathBuf::from("/xdg/data/sjgl")
        );
        let m = map_env(&[("HOME", Some("/home/u"))]);
        assert_eq!(
            data_dir_with(&lookup_of(m)),
            PathBuf::from("/home/u/.local/share/sjgl")
        );
        assert_eq!(data_dir_with(&|_| None), PathBuf::from("./sjgl"));

        // 配置目录同理。
        let m = map_env(&[("SJGL_CONFIG_DIR", Some("/cfg-override"))]);
        assert_eq!(
            config_dir_with(&lookup_of(m)),
            PathBuf::from("/cfg-override")
        );

        // 默认数据库 URL 指向数据目录下的 sjgl.sqlite。
        let m = map_env(&[("SJGL_DATA_DIR", Some("/tmp/sjgl-data-test"))]);
        let cfg = Config::from_lookup(&lookup_of(m));
        assert_eq!(cfg.database_url, "sqlite:///tmp/sjgl-data-test/sjgl.sqlite");

        // 显式 database_url / host / port 覆盖。
        let m = map_env(&[
            ("SJGL_DATABASE_URL", Some("sqlite::memory:")),
            ("SJGL_HOST", Some("0.0.0.0")),
            ("SJGL_PORT", Some("9999")),
            ("SJGL_REMOTE_URL", Some("https://sync.example")),
        ]);
        let cfg = Config::from_lookup(&lookup_of(m));
        assert_eq!(cfg.database_url, "sqlite::memory:");
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 9999);
        assert_eq!(cfg.remote_url.as_deref(), Some("https://sync.example"));

        // 空串 remote_url 视为未绑定；坏端口回退默认。
        let m = map_env(&[("SJGL_REMOTE_URL", Some("")), ("SJGL_PORT", Some("x"))]);
        let cfg = Config::from_lookup(&lookup_of(m));
        assert_eq!(cfg.remote_url, None);
        assert_eq!(cfg.port, 8787);
    }
}
