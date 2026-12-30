//! `SyncEvent` 广播总线：`tokio::sync::broadcast` 的薄包装。
//!
//! 服务端每提交一条 `change_log` 就 `publish` 一条 [`SyncEvent`]，
//! `kejian-server` 的 SSE 端点（`GET /events`）与桌面端增量拉取都从这里
//! `subscribe`。
//!
//! ## 滞后丢弃策略
//! 容量默认 [`DEFAULT_CAPACITY`]（1024）。`broadcast` 的语义是**旧事件被
//! 新事件挤掉**：订阅者消费速度跟不上时 `recv()` 返回
//! `RecvError::Lagged(n)`，被挤掉的 `n` 条事件不会重放。事件因此被定位为
//! **纯通知**——`seq` 全序事实在 `change_log` 里，任何消费者收到
//! `Lagged`（或断线重连）后必须以自己已持久化的 `sync_state.last_pulled_seq`
//! 为游标走 `pull_changes` 增量补齐，而不是依赖事件流本身。
//! [`published_count`] 可用于对账（发布总数 vs 消费到的最大 `seq`）。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast::{self, Receiver};

use kejian_core::SyncEvent;

/// 默认广播容量。
pub const DEFAULT_CAPACITY: usize = 1024;

/// `SyncEvent` 广播总线（clone 共享同一 channel 的 `Sender`）。
#[derive(Debug, Clone)]
pub struct SyncEventBus {
    tx: broadcast::Sender<SyncEvent>,
    capacity: usize,
    published: Arc<AtomicU64>,
}

impl SyncEventBus {
    /// 以默认容量（1024）创建。
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// 以指定容量创建（测试用小容量验证滞后丢弃）。
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity);
        Self {
            tx,
            capacity,
            published: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 广播一条事件；返回送达的接收者数量。
    ///
    /// 没有订阅者时返回 0（事件丢弃是预期行为：事件只是通知，不落任何
    /// 状态）。必须在事务**提交之后**调用，避免广播出被回滚的幻影变更。
    pub fn publish(&self, event: SyncEvent) -> usize {
        self.published.fetch_add(1, Ordering::Relaxed);
        self.tx.send(event).unwrap_or(0)
    }

    /// 订阅事件流。消费方必须自行处理 `RecvError::Lagged`（见模块文档）。
    pub fn subscribe(&self) -> Receiver<SyncEvent> {
        self.tx.subscribe()
    }

    /// channel 容量。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前活跃订阅者数。
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// 累计发布事件数（含无人接收被丢弃的），供消费者对账滞后缺口。
    pub fn published_count(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }
}

impl Default for SyncEventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kejian_core::{EntityType, SyncOp};
    use tokio::sync::broadcast::error::RecvError;

    fn event(seq: i64) -> SyncEvent {
        SyncEvent {
            organization_id: uuid::Uuid::new_v4(),
            seq,
            entity_type: EntityType::Note.as_str().to_owned(),
            entity_id: uuid::Uuid::new_v4(),
            op: SyncOp::Upsert,
        }
    }

    #[tokio::test]
    async fn publish_reaches_subscriber() {
        let bus = SyncEventBus::new();
        let mut rx = bus.subscribe();
        let ev = event(7);
        assert_eq!(bus.publish(ev.clone()), 1);
        assert_eq!(rx.recv().await.unwrap(), ev);
        assert_eq!(bus.published_count(), 1);
    }

    #[tokio::test]
    async fn lagged_receiver_is_dropped_old_events() {
        let bus = SyncEventBus::with_capacity(2);
        let mut rx = bus.subscribe();
        for i in 0..5 {
            bus.publish(event(i));
        }
        match rx.recv().await {
            Err(RecvError::Lagged(n)) => assert!(n >= 1),
            other => panic!("expected Lagged, got {other:?}"),
        }
        // 滞后只丢最旧的：之后仍能读到保留在缓冲中的最后两条。
        assert_eq!(rx.recv().await.unwrap().seq, 3);
        assert_eq!(rx.recv().await.unwrap().seq, 4);
        assert_eq!(bus.published_count(), 5);
    }
}
