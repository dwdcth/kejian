//! 跨 crate 冻结契约（Wave 2 定稿，供 `kejian-cli` 与集成测试装配服务端）。

use std::sync::Arc;
use std::time::Instant;

use sea_orm::DatabaseConnection;
use kejian_core::storage::Storage;
use kejian_sync::SyncEventBus;

/// 服务端共享状态。
#[derive(Clone)]
pub struct ServerState {
    pub db: DatabaseConnection,
    pub bus: Arc<SyncEventBus>,
    pub storage: Arc<Storage>,
    pub device_id: String,
    pub started: Instant,
}

impl ServerState {
    pub fn new(
        db: DatabaseConnection,
        bus: Arc<SyncEventBus>,
        storage: Arc<Storage>,
        device_id: impl Into<String>,
    ) -> Self {
        Self {
            db,
            bus,
            storage,
            device_id: device_id.into(),
            started: Instant::now(),
        }
    }
}
