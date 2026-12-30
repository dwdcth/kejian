//! Web 会话（`solidtime/rust/src/session.rs` 迁入并去 axum/tower-sessions 化）。
//!
//! solidtime 原版是 tower-sessions 的 `FromRequestParts` 提取器；本 crate
//! 提供进程内会话存储 + 键约定，`kejian-server` 自行包一层 HTTP cookie 提取。
//! 会话**不落库**（sessions 表是 Laravel 遗留，M0002 语义保留给导入器）。

use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

/// session payload 中存放当前用户 id 的键（与 solidtime 一致）。
pub const USER_ID_KEY: &str = "auth.user_id";

/// 进程内会话存储（单机桌面/测试足够；Server 部署可换 Redis/DB 支持的实现）。
#[derive(Default)]
pub struct MemorySessionStore {
    sessions: Mutex<HashMap<String, Uuid>>,
}

impl MemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn new_session_id() -> String {
        format!("sess-{}", Uuid::new_v4().simple())
    }

    /// 登录：创建会话并返回会话 id（调用方负责写 cookie）。
    pub fn login(&self, user_id: Uuid) -> String {
        let id = Self::new_session_id();
        self.sessions
            .lock()
            .expect("session store lock")
            .insert(id.clone(), user_id);
        id
    }

    /// 会话 → 用户 id（`auth:web` + `auth.session` 每请求复查的等价物：
    /// 调用方拿 id 后自行回库验证用户仍存在且非 placeholder）。
    pub fn user_id(&self, session_id: &str) -> Option<Uuid> {
        self.sessions
            .lock()
            .expect("session store lock")
            .get(session_id)
            .copied()
    }

    /// 登出。
    pub fn logout(&self, session_id: &str) {
        self.sessions
            .lock()
            .expect("session store lock")
            .remove(session_id);
    }

    pub fn len(&self) -> usize {
        self.sessions.lock().expect("session store lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_lookup_logout_roundtrip() {
        let store = MemorySessionStore::new();
        let user = Uuid::new_v4();
        let sid = store.login(user);
        assert_eq!(store.user_id(&sid), Some(user));
        assert_eq!(store.user_id("bogus"), None);
        store.logout(&sid);
        assert_eq!(store.user_id(&sid), None);
        assert!(store.is_empty());
    }
}
