//! 邮件队列（`solidtime/rust/src/mail.rs` 迁入）。
//!
//! 传输：`MAIL_HOST` 设置且开启 `mail-smtp` feature 时走 SMTP（lettre，
//! STARTTLS），否则落**文件 spool**（`MAIL_SPOOL_DIR`，默认
//! `<数据目录>/mail-spool`）——桌面默认不启 SMTP（D11）。排队邮件为
//! `.json` 文件，由 worker（`kejian-cli`）drain 投递。

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueuedMail {
    pub to: String,
    pub subject: String,
    pub template: String,
    pub view_data: serde_json::Value,
    pub queued_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug)]
pub enum MailTransport {
    #[cfg(feature = "mail-smtp")]
    Smtp {
        host: String,
        port: u16,
        username: String,
        password: String,
    },
    /// 文件 spool（桌面/自托管默认）。
    Spool { dir: std::path::PathBuf },
}

impl MailTransport {
    pub fn from_env() -> Self {
        #[cfg(feature = "mail-smtp")]
        {
            let host = std::env::var("MAIL_HOST").unwrap_or_default();
            if !host.is_empty() {
                return MailTransport::Smtp {
                    host,
                    port: std::env::var("MAIL_PORT")
                        .ok()
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(587),
                    username: std::env::var("MAIL_USERNAME").unwrap_or_default(),
                    password: std::env::var("MAIL_PASSWORD").unwrap_or_default(),
                };
            }
        }
        MailTransport::spool_default()
    }

    fn spool_default() -> Self {
        let dir = std::env::var("MAIL_SPOOL_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                crate::config::data_dir().join("mail-spool")
            });
        MailTransport::Spool { dir }
    }

    /// 排队一封邮件（PHP `Mail::to(...)->queue(...)`）。
    pub fn queue(&self, mail: QueuedMail) -> Result<(), String> {
        match self {
            MailTransport::Spool { dir } => {
                std::fs::create_dir_all(dir).map_err(|e| format!("spool: {e}"))?;
                let id = uuid::Uuid::new_v4();
                let path = dir.join(format!("{id}.json"));
                let body = serde_json::to_string_pretty(&mail)
                    .map_err(|e| format!("spool serialize: {e}"))?;
                std::fs::write(path, body).map_err(|e| format!("spool write: {e}"))
            }
            #[cfg(feature = "mail-smtp")]
            MailTransport::Smtp { .. } => {
                // 与 solidtime 一致：SMTP 模式下同样先入 spool，由 worker 投递。
                let fallback = MailTransport::spool_default();
                fallback.queue(mail)
            }
        }
    }

    /// 投递一封已 drain 的邮件（worker 用）。spool 模式落 `sent/` 归档。
    pub fn deliver(&self, mail: &QueuedMail) -> Result<(), String> {
        match self {
            MailTransport::Spool { dir } => {
                let sent_dir = dir.join("sent");
                std::fs::create_dir_all(&sent_dir).map_err(|e| format!("deliver: {e}"))?;
                let body = render_plain(mail);
                std::fs::write(sent_dir.join(format!("{}.txt", uuid::Uuid::new_v4())), body)
                    .map_err(|e| format!("deliver: {e}"))
            }
            #[cfg(feature = "mail-smtp")]
            MailTransport::Smtp {
                host,
                port,
                username,
                password,
            } => {
                use lettre::message::header::ContentType;
                use lettre::transport::smtp::authentication::Credentials;
                use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

                let encryption = std::env::var("MAIL_ENCRYPTION").unwrap_or_default();
                let builder = if encryption == "none" {
                    AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host.clone()).port(*port)
                } else {
                    // tls → STARTTLS（Laravel 的 smtp 默认）
                    AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host.as_str())
                        .map_err(|e| format!("smtp relay: {e}"))?
                        .port(*port)
                };
                let builder = if username.is_empty() {
                    builder
                } else {
                    builder.credentials(Credentials::new(username.clone(), password.clone()))
                };
                let from = std::env::var("MAIL_FROM_ADDRESS")
                    .unwrap_or_else(|_| "kejian@example.com".into());
                let email = Message::builder()
                    .from(from.parse().map_err(|e| format!("from address: {e}"))?)
                    .to(mail.to.parse().map_err(|e| format!("to address: {e}"))?)
                    .subject(&mail.subject)
                    .header(ContentType::TEXT_PLAIN)
                    .body(render_plain(mail))
                    .map_err(|e| format!("body: {e}"))?;
                let mailer = builder.build();
                futures_bridge_send(&mailer, email)
            }
        }
    }

    /// Worker tick：drain spool 并投递。
    pub fn work(&self, limit: usize) -> Result<usize, String> {
        let mails = self.drain(limit)?;
        let count = mails.len();
        for mail in &mails {
            self.deliver(mail)?;
        }
        Ok(count)
    }

    /// Drain spool（worker）：取走排队邮件并删除队列文件。
    ///（`mail-smtp` 关闭时 `MailTransport` 仅剩 Spool 变体，let-else 的
    /// else 分支静态不可达，保留以兼容 feature 开启。）
    #[cfg_attr(not(feature = "mail-smtp"), allow(irrefutable_let_patterns))]
    pub fn drain(&self, limit: usize) -> Result<Vec<QueuedMail>, String> {
        let MailTransport::Spool { dir } = self else {
            return Ok(vec![]);
        };
        let mut out = vec![];
        let entries = std::fs::read_dir(dir).map_err(|e| format!("spool read: {e}"))?;
        for entry in entries.flatten() {
            if out.len() >= limit {
                break;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(body) = std::fs::read_to_string(&path)
                && let Ok(mail) = serde_json::from_str::<QueuedMail>(&body)
            {
                out.push(mail);
                let _ = std::fs::remove_file(&path);
            }
        }
        Ok(out)
    }
}

/// 模板主题（PHP `__('...')` 键，来自 app/Mail/mod.rs）。
pub const SUBJECTS: &[(&str, &str)] = &[
    (
        "emails.auth-api-expiration-reminder",
        "Your API token will expire in 7 days!",
    ),
    ("emails.auth-api-token-expired", "Your API token has expired!"),
    ("emails.organization-invitation", "Organization Invitation"),
    (
        "emails.time-entry-still-running",
        "Your Time Tracker is still running!",
    ),
    ("emails.verify-updated-email", "Verify Email Address"),
];

pub fn subject_for(template: &str) -> &str {
    SUBJECTS
        .iter()
        .find(|(t, _)| *t == template)
        .map(|(_, s)| *s)
        .unwrap_or("Kejian")
}

/// SMTP 投递的纯文本正文（模板 + 视图数据摘要）。
fn render_plain(mail: &QueuedMail) -> String {
    format!(
        "To: {}\nSubject: {}\nTemplate: {}\nQueued: {}\nData: {}\n",
        mail.to,
        mail.subject,
        mail.template,
        mail.queued_at.format("%Y-%m-%dT%H:%M:%SZ"),
        mail.view_data
    )
}

/// lettre 的 `AsyncTransport::send` 是异步的而 `deliver` 是同步（CLI worker），
/// 在多线程 tokio 运行时内用 `block_in_place` 桥接（solidtime 同款）。
/// 仅 `mail-smtp` feature 下存在。
#[cfg(feature = "mail-smtp")]
#[allow(clippy::redundant_closure_call)]
fn futures_bridge_send(
    mailer: &lettre::AsyncSmtpTransport<lettre::Tokio1Executor>,
    email: lettre::Message,
) -> Result<(), String> {
    let mailer = mailer.clone();
    // `block_in_place` 仅多线程运行时可用；current_thread（如默认
    // `#[tokio::test]`）或纯同步线程（CLI `std::thread`，`Handle::current`
    // 会 panic）都退到独立线程自建运行时执行。
    let needs_dedicated_thread = match tokio::runtime::Handle::try_current() {
        Ok(h) => h.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread,
        Err(_) => true,
    };
    if needs_dedicated_thread {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("smtp runtime: {e}"))?
                .block_on(async move {
                    use lettre::AsyncTransport;
                    mailer
                        .send(email)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("smtp send: {e}"))
                })
        })
        .join()
        .unwrap_or_else(|_| Err("smtp send thread panicked".into()))
    } else {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                use lettre::AsyncTransport;
                mailer
                    .send(email)
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("smtp send: {e}"))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_queue_drain_deliver_roundtrip() {
        let dir = std::env::temp_dir().join(format!("kejian-mail-{}", uuid::Uuid::new_v4()));
        let transport = MailTransport::Spool {
            dir: dir.clone(),
        };
        transport
            .queue(QueuedMail {
                to: "a@example.test".into(),
                subject: "s".into(),
                template: "emails.organization-invitation".into(),
                view_data: serde_json::json!({"x": 1}),
                queued_at: chrono::Utc::now(),
            })
            .unwrap();
        let drained = transport.drain(10).unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].to, "a@example.test");
        assert_eq!(subject_for(&drained[0].template), "Organization Invitation");
        assert!(transport.drain(10).unwrap().is_empty(), "drain removes queue files");
        transport.deliver(&drained[0]).unwrap();
        assert!(dir.join("sent").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
