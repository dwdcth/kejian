//! 桌面原生通知（基于 `cpui-notify`）。

use cpui::Waker;
use cpui_notify::{Notification, Notifications};

pub struct Notifier {
    inner: Option<Notifications>,
    enabled: bool,
}

impl Notifier {
    pub fn init(waker: Waker, enabled: bool) -> Self {
        let inner = Notifications::new(crate::platform::app_display_name(), waker).ok();
        Self { inner, enabled }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn send(&self, key: &str, title: &str, body: &str) {
        if !self.enabled {
            return;
        }
        let Some(ref inner) = self.inner else {
            return;
        };
        let n = Notification::new(title).body(body).show_in_front(false);
        if let Err(e) = inner.send(key, n) {
            tracing::debug!(error = %e, "发送桌面通知失败");
        }
    }

    pub fn drain_clicked(&self) -> Vec<String> {
        self.inner
            .as_ref()
            .map(Notifications::clicked)
            .unwrap_or_default()
    }
}
