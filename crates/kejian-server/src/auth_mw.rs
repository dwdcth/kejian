//! 鉴权中间件与组织 RBAC 提取器。
//!
//! 支持两种凭证（严格禁止从 query 参数或请求体读取 `user_id` 鉴权）：
//! 1. `Authorization: Bearer <token>`（查 `oauth_access_tokens`，未吊销、未过期）；
//! 2. Cookie `kejian_session=<id>`（查 `sessions` 表，30 天有效期）。
//!
//! 两种凭证均回库复查用户存在、非 placeholder 且已验证（`require_verified`）。

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, header};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use kejian_core::auth::{
    bearer_token, permissions_in_org, require_verified, token_auth_by_token,
};
use kejian_core::entities::{members, organizations, sessions, users};
use kejian_core::permissions::require_permission;
use kejian_core::{KejianError, KejianResult};
use uuid::Uuid;

use crate::contracts::ServerState;
use crate::error::ApiError;

pub const SESSION_COOKIE_NAME: &str = "kejian_session";
const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;

/// 已认证调用者（唯一可信身份来源）。
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub user: users::Model,
    pub token_id: Option<String>,
    /// Bearer 令牌授权的 `scopes`（Cookie Web 会话为 `None`，直接受 RBAC 约束）。
    pub token_scopes: Option<Vec<String>>,
    pub session_id: Option<String>,
}

impl AuthUser {
    /// 校验令牌是否具备指定 scope；Cookie 会话直接放行。
    pub fn require_scope(&self, required: &str) -> Result<(), ApiError> {
        if let Some(ref scopes) = self.token_scopes
            && !scopes.iter().any(|s| s == required || s == "*")
        {
            return Err(ApiError::forbidden(format!(
                "token lacks required scope: {required}"
            )));
        }
        Ok(())
    }
}

fn required_scope_for_request(method: &axum::http::Method, path: &str) -> &'static str {
    match *method {
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS => "read",
        axum::http::Method::POST => {
            if path == "/mcp" || path == "/api/v1/auth/logout" {
                "read"
            } else {
                "create"
            }
        }
        axum::http::Method::PUT | axum::http::Method::PATCH => "update",
        axum::http::Method::DELETE => {
            if path == "/mcp" {
                "read"
            } else {
                "delete"
            }
        }
        _ => "read",
    }
}

/// 可选认证（供 `GET /`、`GET /web` 判断渲染登录页或工作台）。
#[derive(Clone, Debug)]
pub struct OptionalAuthUser(pub Option<AuthUser>);

fn parse_cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(cookie_hdr) = raw.to_str() else {
            continue;
        };
        for pair in cookie_hdr.split(';') {
            let trimmed = pair.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

async fn user_from_session(
    db: &DatabaseConnection,
    session_id: &str,
) -> KejianResult<Option<users::Model>> {
    let row = sessions::Entity::find_by_id(session_id.to_string())
        .one(db)
        .await?;
    let Some(sess) = row else {
        return Ok(None);
    };
    let now_ts = Utc::now().timestamp();
    if i64::from(sess.last_activity) + SESSION_TTL_SECS < now_ts {
        let _ = sessions::Entity::delete_by_id(session_id.to_string())
            .exec(db)
            .await;
        return Ok(None);
    }
    let Some(uid) = sess.user_id else {
        return Ok(None);
    };
    Ok(users::Entity::find_by_id(uid)
        .one(db)
        .await?
        .filter(|u| !u.is_placeholder))
}

pub(crate) async fn resolve_auth_from_headers(
    db: &DatabaseConnection,
    headers: &HeaderMap,
) -> Result<Option<AuthUser>, ApiError> {
    // 1. Bearer token 优先
    if let Some(auth_hdr) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let token = bearer_token(auth_hdr).ok_or_else(ApiError::unauthorized)?;
        let auth_tok = token_auth_by_token(db, token)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        require_verified(&auth_tok.user)?;
        return Ok(Some(AuthUser {
            user: auth_tok.user,
            token_id: Some(auth_tok.token_id),
            token_scopes: Some(auth_tok.scopes),
            session_id: None,
        }));
    }

    // 2. Cookie session 回退
    if let Some(sid) = parse_cookie_value(headers, SESSION_COOKIE_NAME)
        && let Some(user) = user_from_session(db, &sid).await?
    {
        require_verified(&user)?;
        return Ok(Some(AuthUser {
            user,
            token_id: None,
            token_scopes: None,
            session_id: Some(sid),
        }));
    }

    Ok(None)
}

impl FromRequestParts<ServerState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServerState,
    ) -> Result<Self, Self::Rejection> {
        let auth = resolve_auth_from_headers(&state.db, &parts.headers)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        auth.require_scope(required_scope_for_request(&parts.method, parts.uri.path()))?;
        Ok(auth)
    }
}

impl FromRequestParts<ServerState> for OptionalAuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServerState,
    ) -> Result<Self, Self::Rejection> {
        match resolve_auth_from_headers(&state.db, &parts.headers).await {
            Ok(opt) => Ok(OptionalAuthUser(opt)),
            Err(_) => Ok(OptionalAuthUser(None)),
        }
    }
}

/// 仅接受 Bearer Token 的提取器（`POST /mcp` 等机器接口专用）。
#[derive(Clone, Debug)]
pub struct BearerAuthUser(pub AuthUser);

impl FromRequestParts<ServerState> for BearerAuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServerState,
    ) -> Result<Self, Self::Rejection> {
        let auth_hdr = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(ApiError::unauthorized)?;
        let token = bearer_token(auth_hdr).ok_or_else(ApiError::unauthorized)?;
        let auth_tok = token_auth_by_token(&state.db, token)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        require_verified(&auth_tok.user)?;
        let auth = AuthUser {
            user: auth_tok.user,
            token_id: Some(auth_tok.token_id),
            token_scopes: Some(auth_tok.scopes),
            session_id: None,
        };
        auth.require_scope(required_scope_for_request(&parts.method, parts.uri.path()))?;
        Ok(BearerAuthUser(auth))
    }
}

/// 创建数据库 Web 会话（`sessions` 表）。
pub async fn create_db_session(
    db: &DatabaseConnection,
    user_id: Uuid,
    headers: &HeaderMap,
) -> KejianResult<String> {
    let sid = format!("sess-{}", Uuid::new_v4().simple());
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(250).collect::<String>());
    let now_ts = Utc::now().timestamp() as i32;
    let payload = serde_json::json!({
        kejian_core::session::USER_ID_KEY: user_id,
    })
    .to_string();
    sessions::ActiveModel {
        id: Set(sid.clone()),
        user_id: Set(Some(user_id)),
        ip_address: Set(None),
        user_agent: Set(ua),
        payload: Set(payload),
        last_activity: Set(now_ts),
    }
    .insert(db)
    .await?;
    Ok(sid)
}

/// 删除数据库 Web 会话。
pub async fn delete_db_session(db: &DatabaseConnection, session_id: &str) -> KejianResult<()> {
    sessions::Entity::delete_by_id(session_id.to_string())
        .exec(db)
        .await?;
    Ok(())
}

/// 构建 `Set-Cookie`（`HttpOnly; SameSite=Lax; Path=/`）。
pub fn session_cookie_header(session_id: &str) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}={session_id}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_TTL_SECS}"
    ))
    .ok()
}

/// 清除会话 Cookie。
pub fn clear_session_cookie_header() -> HeaderValue {
    HeaderValue::from_static("kejian_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
}

/// 校验用户是否为目标组织成员，返回其展开权限列表。
pub async fn require_org_member(
    db: &DatabaseConnection,
    user_id: Uuid,
    organization_id: Uuid,
) -> KejianResult<Vec<String>> {
    let perms = permissions_in_org(db, user_id, organization_id).await?;
    if perms.is_empty() {
        return Err(KejianError::Forbidden("not a member of organization".into()));
    }
    Ok(perms)
}

/// 校验用户在目标组织内具备指定 RBAC 权限。
pub async fn require_org_perm(
    db: &DatabaseConnection,
    user_id: Uuid,
    organization_id: Uuid,
    permission: &str,
) -> KejianResult<Vec<String>> {
    let perms = permissions_in_org(db, user_id, organization_id).await?;
    if perms.is_empty() {
        return Err(KejianError::Forbidden("not a member of organization".into()));
    }
    require_permission(&perms, permission)?;
    Ok(perms)
}

/// 查询用户在某组织中的 `members` 行。
pub async fn find_user_member(
    db: &DatabaseConnection,
    user_id: Uuid,
    organization_id: Uuid,
) -> KejianResult<members::Model> {
    members::Entity::find()
        .filter(members::Column::UserId.eq(user_id))
        .filter(members::Column::OrganizationId.eq(organization_id))
        .filter(members::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or_else(|| KejianError::Forbidden("not a member of organization".into()))
}

/// 获取用户当前活跃组织（优先 `current_team_id`，且复核其仍为成员；否则取首个成员组织）。
pub async fn active_org_for_user(
    db: &DatabaseConnection,
    user: &users::Model,
) -> KejianResult<(members::Model, organizations::Model)> {
    let memberships = kejian_core::repository::Repositories { db }
        .memberships_of_user(user.id)
        .await?;
    if let Some(cid) = user.current_team_id
        && let Some(found) = memberships.iter().find(|(_, o)| o.id == cid).cloned()
    {
        return Ok(found);
    }
    memberships
        .into_iter()
        .next()
        .ok_or_else(|| KejianError::NotFound("no organization for user".into()))
}

/// 判断用户可见的笔记（`visibility == 'org'` 或本人 `private`）。
pub fn can_view_note(note: &kejian_core::entities::notes::Model, user_id: Uuid) -> bool {
    note.visibility == "org" || note.author_id == user_id
}

/// 判断用户是否可修改/删除笔记（`private` 仅作者；`org` 需组织成员权限）。
pub fn can_edit_note(note: &kejian_core::entities::notes::Model, user_id: Uuid) -> bool {
    note.visibility == "org" || note.author_id == user_id
}

fn header_host_authority(url_value: &str) -> Option<String> {
    let rest = url_value
        .strip_prefix("http://")
        .or_else(|| url_value.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_ascii_lowercase())
    }
}

/// Cookie 会话同源 CSRF 防护：
/// - 安全方法（GET/HEAD/OPTIONS）放行；
/// - 显式 `Authorization: Bearer ...` 请求放行（浏览器不会自动附带 Bearer）；
/// - 携 `kejian_session` Cookie 的状态变更请求校验 `Sec-Fetch-Site`、`Origin` / `Referer` 与 `Host` 一致。
pub async fn csrf_same_origin_guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{Method, StatusCode};
    use axum::response::IntoResponse;

    let method = req.method();
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    let headers = req.headers();
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("Bearer "))
    {
        return next.run(req).await;
    }
    if parse_cookie_value(headers, SESSION_COOKIE_NAME).is_none() {
        return next.run(req).await;
    }
    let has_sfs = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some();
    if let Some(sfs) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
        && !matches!(sfs.as_str(), "same-origin" | "none")
    {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({ "code": 403, "error": "cross-site request blocked" })),
        )
            .into_response();
    }
    let req_host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase);
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin_host = header_host_authority(origin);
        if req_host.is_none() || origin_host != req_host {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({ "code": 403, "error": "CSRF origin mismatch" })),
            )
                .into_response();
        }
    } else if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        let ref_host = header_host_authority(referer);
        if req_host.is_none() || ref_host != req_host {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({ "code": 403, "error": "CSRF referer mismatch" })),
            )
                .into_response();
        }
    } else if !has_sfs {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "code": 403,
                "error": "missing origin evidence for cookie request"
            })),
        )
            .into_response();
    }
    next.run(req).await
}
