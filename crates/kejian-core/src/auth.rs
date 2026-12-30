//! Bearer-token 认证（`solidtime/rust/src/auth.rs` 迁入并瘦身为纯服务函数）。
//!
//! solidtime 原版是 axum `FromRequestParts` 提取器；本 crate 不依赖 axum，
//! 改为可被 `kejian-server`（HTTP 提取器薄适配）与 `kejian-ai`/`kejian-sync`
//!（工具调用与同步写入前的身份校验）直接复用的异步函数。
//!
//! 语义保留：`Authorization: Bearer <token>` → `oauth_access_tokens` 有效行
//! （未吊销、未过期）→ 非 placeholder 用户；verified 中间件要求
//! `email_verified_at` 已置位。

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::entities::{members, oauth_access_tokens, organizations, users};
use crate::error::{KejianError, KejianResult};

/// 解析 Bearer 头值（`Bearer <token>`）。
pub fn bearer_token(header_value: &str) -> Option<&str> {
    header_value.strip_prefix("Bearer ")
}

/// 经 Bearer 令牌认证后的上下文（含公开 `token_id` 与解析后的 `scopes`）。
#[derive(Clone, Debug)]
pub struct AuthenticatedToken {
    pub user: users::Model,
    pub token_id: String,
    pub scopes: Vec<String>,
}

/// token → 用户、公开 token_id 及 scopes（未吊销、未过期；用户非 placeholder）。
pub async fn token_auth_by_token(
    db: &DatabaseConnection,
    token: &str,
) -> KejianResult<Option<AuthenticatedToken>> {
    if token.is_empty() {
        return Ok(None);
    }
    let now = chrono::Utc::now().naive_utc();
    let hashed = crate::oauth::hash_token(token);
    let token_row = oauth_access_tokens::Entity::find()
        .filter(
            sea_orm::Condition::all()
                .add(oauth_access_tokens::Column::TokenHash.eq(hashed))
                .add(oauth_access_tokens::Column::Revoked.eq(false))
                .add(
                    sea_orm::Condition::any()
                        .add(oauth_access_tokens::Column::ExpiresAt.is_null())
                        .add(oauth_access_tokens::Column::ExpiresAt.gt(now)),
                ),
        )
        .one(db)
        .await?;
    let Some(token_row) = token_row else { return Ok(None) };
    let Some(user_id) = token_row.user_id else { return Ok(None) };
    let Some(user) = users::Entity::find_by_id(user_id)
        .one(db)
        .await?
        .filter(|u| !u.is_placeholder)
    else {
        return Ok(None);
    };
    let scopes: Vec<String> = token_row
        .scopes
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Ok(Some(AuthenticatedToken {
        user,
        token_id: token_row.id,
        scopes,
    }))
}

/// token → 用户（Passport 语义：未吊销、未过期；用户非 placeholder）。
pub async fn user_by_token(
    db: &DatabaseConnection,
    token: &str,
) -> KejianResult<Option<users::Model>> {
    Ok(token_auth_by_token(db, token).await?.map(|t| t.user))
}

/// 'verified' 中间件等价物。
pub fn require_verified(user: &users::Model) -> KejianResult<()> {
    if user.email_verified_at.is_none() {
        return Err(KejianError::Forbidden(
            "Your email address is not verified.".into(),
        ));
    }
    Ok(())
}

/// Bearer 认证 + verified 校验一步到位（HTTP 401/403 语义由 `http_status`
/// 提供）。
pub async fn authenticate_bearer(
    db: &DatabaseConnection,
    authorization_header: &str,
) -> KejianResult<users::Model> {
    let token = bearer_token(authorization_header).ok_or(KejianError::Unauthorized)?;
    let user = user_by_token(db, token)
        .await?
        .ok_or(KejianError::Unauthorized)?;
    require_verified(&user)?;
    Ok(user)
}

/// （user, org）→ 展开后的权限清单（角色权限 + `employees_can_manage_tasks`
/// 扩展；非成员 → 空）。
pub async fn permissions_in_org<C: sea_orm::ConnectionTrait>(
    db: &C,
    user_id: Uuid,
    organization_id: Uuid,
) -> KejianResult<Vec<String>> {
    let member = members::Entity::find()
        .filter(
            sea_orm::Condition::all()
                .add(members::Column::UserId.eq(user_id))
                .add(members::Column::OrganizationId.eq(organization_id))
                .add(members::Column::DeletedAt.is_null()),
        )
        .one(db)
        .await?;
    let Some(member) = member else {
        return Ok(Vec::new());
    };
    let role = member
        .role_enum()
        .ok_or_else(|| KejianError::Internal("stored member role is invalid".into()))?;
    let org = organizations::Entity::find_by_id(organization_id)
        .one(db)
        .await?
        .ok_or_else(|| KejianError::NotFound("organization".into()))?;
    Ok(crate::permissions::permissions_for_member(
        role,
        org.employees_can_manage_tasks,
    ))
}

/// 带身份的权限断言：认证 → 组织成员权限 → `require_permission`。
pub async fn require(
    db: &DatabaseConnection,
    user_id: Uuid,
    organization_id: Uuid,
    permission: &str,
) -> KejianResult<()> {
    let permissions = permissions_in_org(db, user_id, organization_id).await?;
    crate::permissions::require_permission(&permissions, permission)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_header_parsing() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None);
        assert_eq!(bearer_token(""), None);
    }
}
