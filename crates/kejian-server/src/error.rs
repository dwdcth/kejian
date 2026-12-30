//! `kejian-server` 统一 HTTP 错误映射。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use kejian_core::KejianError;

/// 将 [`KejianError`] 映射为标准 JSON 错误响应。
#[derive(Debug)]
pub struct ApiError(pub KejianError);

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self(KejianError::BadRequest(msg.into()))
    }

    pub fn unauthorized() -> Self {
        Self(KejianError::Unauthorized)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self(KejianError::Forbidden(msg.into()))
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self(KejianError::NotFound(msg.into()))
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self(KejianError::Internal(msg.into()))
    }
}

impl From<KejianError> for ApiError {
    fn from(err: KejianError) -> Self {
        Self(err)
    }
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(err: sea_orm::DbErr) -> Self {
        Self(KejianError::Db(err))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = self.0.http_status();
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = match &self.0 {
            KejianError::SyncConflict(conflict) => json!({
                "code": code,
                "error": self.0.to_string(),
                "conflict": conflict,
            }),
            KejianError::DependencyCycle(desc) => json!({
                "code": code,
                "error": format!("dependency cycle: {desc}"),
                "cycle": desc,
            }),
            KejianError::PolicyDenied(key) => json!({
                "code": code,
                "error": key,
            }),
            KejianError::Db(err) => {
                tracing::error!(error = %err, "database error");
                json!({
                    "code": code,
                    "error": "database error",
                })
            }
            KejianError::Io(err) => {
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
