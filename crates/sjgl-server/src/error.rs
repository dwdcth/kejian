//! `sjgl-server` 统一 HTTP 错误映射。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use sjgl_core::SjglError;

/// 将 [`SjglError`] 映射为标准 JSON 错误响应。
#[derive(Debug)]
pub struct ApiError(pub SjglError);

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self(SjglError::BadRequest(msg.into()))
    }

    pub fn unauthorized() -> Self {
        Self(SjglError::Unauthorized)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self(SjglError::Forbidden(msg.into()))
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self(SjglError::NotFound(msg.into()))
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self(SjglError::Internal(msg.into()))
    }
}

impl From<SjglError> for ApiError {
    fn from(err: SjglError) -> Self {
        Self(err)
    }
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(err: sea_orm::DbErr) -> Self {
        Self(SjglError::Db(err))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = self.0.http_status();
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = match &self.0 {
            SjglError::SyncConflict(conflict) => json!({
                "code": code,
                "error": self.0.to_string(),
                "conflict": conflict,
            }),
            SjglError::DependencyCycle(desc) => json!({
                "code": code,
                "error": format!("dependency cycle: {desc}"),
                "cycle": desc,
            }),
            SjglError::PolicyDenied(key) => json!({
                "code": code,
                "error": key,
            }),
            SjglError::Db(err) => {
                tracing::error!(error = %err, "database error");
                json!({
                    "code": code,
                    "error": "database error",
                })
            }
            SjglError::Io(err) => {
                tracing::error!(error = %err, "io error");
                json!({
                    "code": code,
                    "error": "io error",
                })
            }
            _ => json!({
                "code": code,
                "error": self.0.to_string(),
            }),
        };
        (status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
