//! 统一错误与结果类型（跨 crate 冻结契约，M0 定稿）。
//!
//! 所有 kejian crate 的 `Result` 一律 `KejianResult<T>`；错误在 crate 边界
//! 透传（`#[from]` 各底层错误），到 `kejian-server`/`kejian-ui` 层再映射
//! HTTP 状态 / 用户文案。**Wave 1 子代理不得修改本文件。**

use thiserror::Error;

pub type KejianResult<T> = Result<T, KejianError>;

#[derive(Debug, Error)]
pub enum KejianError {
    #[error("未找到：{0}")]
    NotFound(String),

    #[error("非法请求：{0}")]
    BadRequest(String),

    #[error("越权：{0}")]
    Forbidden(String),

    #[error("未认证")]
    Unauthorized,

    /// 同步版本分叉且无法自动合并（`kejian-sync` 生成 `sync_conflicts` 后返回）。
    #[error("同步冲突 entity={} id={} fields={:?}", .0.entity_type, .0.entity_id, .0.conflict_fields)]
    SyncConflict(crate::contracts::ConflictRecord),

    /// 依赖写入会成环（`kejian-core::dag`）。
    #[error("依赖成环：{0}")]
    DependencyCycle(String),

    /// 组织策略禁止（如严格互斥模式下的并行计时/重叠时间块）。
    #[error("组织策略禁止：{0}")]
    PolicyDenied(String),

    #[error("数据库错误：{0}")]
    Db(#[from] sea_orm::DbErr),

    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("序列化错误：{0}")]
    Json(#[from] serde_json::Error),

    #[error("内部错误：{0}")]
    Internal(String),
}

impl KejianError {
    /// HTTP 语义状态码（`kejian-server` 映射用；桌面端可用于归类提示）。
    pub fn http_status(&self) -> u16 {
        match self {
            Self::NotFound(_) => 404,
            Self::BadRequest(_) | Self::DependencyCycle(_) => 400,
            Self::Forbidden(_) => 403,
            Self::Unauthorized => 401,
            Self::SyncConflict(_) => 409,
            Self::PolicyDenied(_) => 422,
            _ => 500,
        }
    }
}
