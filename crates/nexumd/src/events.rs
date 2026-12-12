//! 単調増加 `seq_id` イベントバス（SQLite 永続化と WebSocket ブロードキャストの完全直列化）。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nexum_contracts::{DaemonEvent, NormalizedAgentEvent, PersistedSessionEvent, WsServerEnvelope};
use nexum_core::id::unix_time_ms;
use nexum_storage::{SqliteStorage, StorageError};
use tokio::sync::{Mutex, broadcast};

const WS_BROADCAST_CAPACITY: usize = 1024;
const WS_REPLAY_MAX_ROWS: u64 = 100_000;
const WS_REPLAY_PRUNE_INTERVAL: u64 = 10_000;

struct EventPublisher {
    next_seq_id: u64,
    published_since_prune: u64,
}

/// SQLite の `seq_id` 順序と WebSocket `broadcast` 配信順序を完全一致させるイベントバス。
#[derive(Clone)]
pub struct EventBus {
    storage: SqliteStorage,
    publisher: Arc<Mutex<EventPublisher>>,
    current_seq_id: Arc<AtomicU64>,
    broadcast_tx: broadcast::Sender<WsServerEnvelope>,
}

impl EventBus {
    /// SQLite の現在最高水位から `EventBus` を初期化する。
    pub fn new(storage: SqliteStorage, initial_max_seq_id: u64) -> Self {
        let (broadcast_tx, _) = broadcast::channel(WS_BROADCAST_CAPACITY);
        Self {
            storage,
            publisher: Arc::new(Mutex::new(EventPublisher {
                next_seq_id: initial_max_seq_id.saturating_add(1),
                published_since_prune: 0,
            })),
            current_seq_id: Arc::new(AtomicU64::new(initial_max_seq_id)),
            broadcast_tx,
        }
    }

    /// 永続化完了済みの最新 `seq_id` 最高水位を返す。
    pub fn current_seq_id(&self) -> u64 {
        self.current_seq_id.load(Ordering::Acquire)
    }

    /// ライブイベントストリームを購読する。
    pub fn subscribe(&self) -> broadcast::Receiver<WsServerEnvelope> {
        self.broadcast_tx.subscribe()
    }

    /// 状態変更イベントを `ws_replay_log` へ永続化し、成功後にブロードキャスト配信する。
    pub async fn publish_daemon_event(
        &self,
        session_id: Option<&str>,
        event: DaemonEvent,
    ) -> Result<WsServerEnvelope, StorageError> {
        let mut guard = self.publisher.lock().await;
        let seq_id = guard.next_seq_id;
        let envelope = WsServerEnvelope {
            seq_id,
            timestamp_ms: unix_time_ms(),
            event,
        };

        self.storage
            .append_ws_replay_envelope(session_id, &envelope)
            .await?;

        self.commit_and_broadcast(&mut guard, &envelope).await;
        Ok(envelope)
    }

    /// エージェントイベントを `session_events` と `ws_replay_log` へ単一トランザクションで
    /// 原子永続化し、成功後にブロードキャスト配信する。
    pub async fn publish_agent_event(
        &self,
        session_id: &str,
        event: NormalizedAgentEvent,
    ) -> Result<WsServerEnvelope, StorageError> {
        let mut guard = self.publisher.lock().await;
        let seq_id = guard.next_seq_id;
        let timestamp_ms = unix_time_ms();
        let persisted = PersistedSessionEvent {
            seq_id,
            session_id: session_id.to_owned(),
            turn_id: event.turn_id().map(str::to_owned),
            event: event.clone(),
            created_at_ms: timestamp_ms,
        };
        let envelope = WsServerEnvelope {
            seq_id,
            timestamp_ms,
            event: DaemonEvent::AgentEvent {
                session_id: session_id.to_owned(),
                event,
            },
        };

        self.storage
            .append_session_event_with_replay(&persisted, &envelope)
            .await?;

        self.commit_and_broadcast(&mut guard, &envelope).await;
        Ok(envelope)
    }

    async fn commit_and_broadcast(&self, guard: &mut EventPublisher, envelope: &WsServerEnvelope) {
        guard.next_seq_id = envelope.seq_id.saturating_add(1);
        // 永続化完了後に Release で水位を更新してから broadcast 送信することで、
        // 先行 subscribe + Acquire 読取を行う WS クライアントに欠損が発生しない。
        self.current_seq_id
            .store(envelope.seq_id, Ordering::Release);
        let _ = self.broadcast_tx.send(envelope.clone());

        guard.published_since_prune += 1;
        if guard.published_since_prune >= WS_REPLAY_PRUNE_INTERVAL {
            guard.published_since_prune = 0;
            let _ = self
                .storage
                .prune_ws_replay_log_keep_latest(WS_REPLAY_MAX_ROWS)
                .await;
        }
    }
}
