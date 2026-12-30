//! 同步内核业务表物化适配器再导出（单一实现位于 `kejian_sync::applier`）。

pub use kejian_sync::applier::{CoreEntityApplier, is_valid_sync_entity, sync_write_permission};
