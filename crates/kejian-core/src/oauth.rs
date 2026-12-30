//! Passport 风格 OAuth2（`solidtime/rust/src/oauth.rs` 迁入并实体化）。
//!
//! 相对 solidtime 原版的改进：auth code / refresh token 不再用 Sqlite 方言的
//! 裸 SQL（那会在 PostgreSQL 上语法不兼容），改为完整 SeaORM 实体操作，
//! SQLite/PostgreSQL 双方言可用。scopes 与 12 个月 PAT 有效期保持一致。

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use sea_orm::{Condition, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set};
use uuid::Uuid;

use crate::entities::{oauth_access_tokens, oauth_auth_codes, oauth_clients, oauth_refresh_tokens};
use crate::error::{KejianError, KejianResult};

pub const TOKEN_SCOPES: [(&str, &str); 4] = [
    ("create", "Create resources"),
    ("read", "Read Resources"),
    ("update", "Update Resources"),
    ("delete", "Delete Resources"),
];
pub const DEFAULT_SCOPES: &[&str] = &["read"];
/// Passport::personalAccessTokensExpireIn(now()->addMonths(12)).
pub const PERSONAL_ACCESS_TOKEN_TTL_DAYS: i64 = 365;
/// 授权码有效期（分钟）。
pub const AUTH_CODE_TTL_MINUTES: i64 = 10;
/// access token 有效期（天，授权码流）。
pub const AUTH_CODE_FLOW_TOKEN_TTL_DAYS: i64 = 15;
/// refresh token 有效期（天）。
pub const REFRESH_TOKEN_TTL_DAYS: i64 = 30;

pub fn valid_scope(scope: &str) -> bool {
    TOKEN_SCOPES.iter().any(|(s, _)| *s == scope)
}

#[derive(Debug)]
pub struct IssuedToken {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_id: String,
    pub expires_at: NaiveDateTime,
}

pub struct Passport<'a> {
    pub db: &'a DatabaseConnection,
}

fn random_token() -> String {
    format!("kejian-{}", Uuid::new_v4().simple())
}

/// 生成与令牌明文完全独立的不透明行主键 `tok-<uuid>`。
pub fn new_token_id() -> String {
    format!("tok-{}", Uuid::new_v4().simple())
}

/// 计算令牌的 SHA-256 十六进制摘要（数据库仅存摘要，不存明文）。
pub fn hash_token(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 生成可安全展示的令牌前缀提示（不含完整令牌）。
pub fn token_hint(raw: &str) -> String {
    let prefix: String = raw.chars().take(10).collect();
    format!("{prefix}…")
}

impl Passport<'_> {
    /// 确保个人访问客户端存在；返回其 id。
    async fn personal_access_client(&self) -> KejianResult<Uuid> {
        let existing = oauth_clients::Entity::find()
            .filter(oauth_clients::Column::GrantTypes.eq("[\"personal_access\"]"))
            .one(self.db)
            .await?;
        if let Some(c) = existing {
            return Ok(c.id);
        }
        let now = chrono::Utc::now().naive_utc();
        let client = oauth_clients::ActiveModel {
            id: Set(Uuid::new_v4()),
            name: Set("Personal Access Client".into()),
            grant_types: Set("[\"personal_access\"]".into()),
            redirect_uris: Set("[]".into()),
            revoked: Set(false),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        };
        use sea_orm::ActiveModelTrait;
        Ok(client.insert(self.db).await?.id)
    }

    /// Passport createToken(name, scopes) — 个人访问令牌。
    pub async fn create_personal_access_token(
        &self,
        user_id: Uuid,
        name: &str,
        scopes: &[String],
    ) -> KejianResult<IssuedToken> {
        let client_id = self.personal_access_client().await?;
        let now = chrono::Utc::now().naive_utc();
        let expires = now + chrono::Duration::days(PERSONAL_ACCESS_TOKEN_TTL_DAYS);
        let access_token = random_token();
        let token_id = new_token_id();
        oauth_access_tokens::ActiveModel {
            id: Set(token_id.clone()),
            token_hash: Set(Some(hash_token(&access_token))),
            token_hint: Set(Some(token_hint(&access_token))),
            user_id: Set(Some(user_id)),
            client_id: Set(client_id),
            name: Set(Some(name.to_string())),
            scopes: Set(Some(serde_json::to_string(scopes).unwrap_or_default())),
            revoked: Set(false),
            expires_at: Set(Some(expires)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(self.db)
        .await?;
        Ok(IssuedToken {
            access_token,
            refresh_token: None,
            token_id,
            expires_at: expires,
        })
    }

    /// 授权码流第 1 步：为已批准客户端签发授权码。
    pub async fn issue_auth_code(
        &self,
        user_id: Uuid,
        client_id: Uuid,
        scopes: &[String],
    ) -> KejianResult<String> {
        let now = chrono::Utc::now().naive_utc();
        let code = random_token();
        oauth_auth_codes::ActiveModel {
            id: Set(code.clone()),
            user_id: Set(user_id),
            client_id: Set(client_id),
            scopes: Set(Some(serde_json::to_string(scopes).unwrap_or_default())),
            revoked: Set(false),
            expires_at: Set(Some(now + chrono::Duration::minutes(AUTH_CODE_TTL_MINUTES))),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
        }
        .insert(self.db)
        .await?;
        Ok(code)
    }

    /// 授权码流第 2 步：授权码 + 换取 access/refresh token（码一次性消费）。
    pub async fn exchange_auth_code(
        &self,
        code: &str,
        client_id: Uuid,
    ) -> KejianResult<IssuedToken> {
        let now = chrono::Utc::now().naive_utc();
        let code_row = oauth_auth_codes::Entity::find()
            .filter(
                Condition::all()
                    .add(oauth_auth_codes::Column::Id.eq(code))
                    .add(oauth_auth_codes::Column::ClientId.eq(client_id))
                    .add(oauth_auth_codes::Column::Revoked.eq(false))
                    .add(
                        Condition::any()
                            .add(oauth_auth_codes::Column::ExpiresAt.is_null())
                            .add(oauth_auth_codes::Column::ExpiresAt.gt(now)),
                    ),
            )
            .one(self.db)
            .await?
            .ok_or_else(|| KejianError::BadRequest("Invalid authorization code".into()))?;
        let user_id = code_row.user_id;
        let scopes_str = code_row.scopes.clone().unwrap_or_default();

        // Consume：吊销授权码。
        let mut active: oauth_auth_codes::ActiveModel = code_row.into();
        active.revoked = Set(true);
        active.updated_at = Set(Some(now));
        use sea_orm::ActiveModelTrait;
        active.update(self.db).await?;

        // 签发 access + refresh（库内仅存哈希与独立 token_id）。
        let access_token = random_token();
        let refresh_token = random_token();
        let token_id = new_token_id();
        let expires = now + chrono::Duration::days(AUTH_CODE_FLOW_TOKEN_TTL_DAYS);
        oauth_access_tokens::ActiveModel {
            id: Set(token_id.clone()),
            token_hash: Set(Some(hash_token(&access_token))),
            token_hint: Set(Some(token_hint(&access_token))),
            user_id: Set(Some(user_id)),
            client_id: Set(client_id),
            name: Set(None),
            scopes: Set(Some(scopes_str)),
            revoked: Set(false),
            expires_at: Set(Some(expires)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(self.db)
        .await?;
        oauth_refresh_tokens::ActiveModel {
            id: Set(hash_token(&refresh_token)),
            access_token_id: Set(token_id.clone()),
            revoked: Set(false),
            expires_at: Set(Some(now + chrono::Duration::days(REFRESH_TOKEN_TTL_DAYS))),
        }
        .insert(self.db)
        .await?;

        Ok(IssuedToken {
            access_token,
            refresh_token: Some(refresh_token),
            token_id,
            expires_at: expires,
        })
    }

    /// 吊销 access token（API token revoke/destroy）。
    pub async fn revoke_token(&self, token_id: &str) -> KejianResult<()> {
        let mut active: oauth_access_tokens::ActiveModel =
            oauth_access_tokens::Entity::find_by_id(token_id.to_string())
                .one(self.db)
                .await?
                .ok_or_else(|| KejianError::NotFound("token".into()))?
                .into();
        active.revoked = Set(true);
        active.updated_at = Set(Some(chrono::Utc::now().naive_utc()));
        use sea_orm::ActiveModelTrait;
        active.update(self.db).await?;
        Ok(())
    }

    /// 用户的个人访问令牌清单（ApiTokenController::index）。
    pub async fn list_api_tokens(
        &self,
        user_id: Uuid,
    ) -> KejianResult<Vec<oauth_access_tokens::Model>> {
        Ok(oauth_access_tokens::Entity::find()
            .filter(oauth_access_tokens::Column::UserId.eq(user_id))
            .filter(oauth_access_tokens::Column::Revoked.eq(false))
            .order_by_desc(oauth_access_tokens::Column::CreatedAt)
            .all(self.db)
            .await?)
    }
}
