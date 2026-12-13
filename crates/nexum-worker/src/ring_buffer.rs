//! `worker_seq` 単調増加リングバッファと無欠損バックプレッシャ・再送カーソル管理。

use std::collections::VecDeque;

use nexum_core::id::unix_time_ms;

use crate::protocol::{WorkerSequencedEvent, WorkerSessionEvent};

/// 未 Ack イベントの既定最大保持件数。
pub const MAX_UNACKED_EVENTS: usize = 8_192;

/// 未 Ack イベントの既定最大保持バイト数（16 MiB）。
pub const MAX_UNACKED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
struct RingEntry {
    event: WorkerSequencedEvent,
    estimated_bytes: usize,
}

/// 1 始まりの単調増加 `worker_seq` を採番・保持する無欠損リングバッファ。
///
/// 上限超過時はイベントを破棄（Drop）せず `is_full() == true` を返すことで、
/// ワーカー側のイベント受信タスクを一時停止させ非同期バックプレッシャを伝播する。
#[derive(Debug)]
pub struct SequencedRingBuffer {
    entries: VecDeque<RingEntry>,
    next_seq: u64,
    last_acked_seq: u64,
    total_bytes: usize,
    max_events: usize,
    max_bytes: usize,
}

impl Default for SequencedRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl SequencedRingBuffer {
    /// 既定上限（8,192 件 / 16 MiB）でリングバッファを生成する。
    pub fn new() -> Self {
        Self::with_limits(MAX_UNACKED_EVENTS, MAX_UNACKED_BYTES)
    }

    /// 明示的な上限でリングバッファを生成する（単体テスト向け）。
    pub fn with_limits(max_events: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            next_seq: 1,
            last_acked_seq: 0,
            total_bytes: 0,
            max_events: max_events.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    /// 新規イベントへ単調増加 `worker_seq` を採番して格納し、封筒の複製を返す。
    pub fn push(&mut self, event: WorkerSessionEvent) -> WorkerSequencedEvent {
        let worker_seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let sequenced = WorkerSequencedEvent {
            worker_seq,
            created_at_ms: unix_time_ms(),
            event,
        };
        let estimated_bytes = estimate_event_bytes(&sequenced);
        self.total_bytes = self.total_bytes.saturating_add(estimated_bytes);
        self.entries.push_back(RingEntry {
            event: sequenced.clone(),
            estimated_bytes,
        });
        sequenced
    }

    /// バックプレッシャ発動条件（件数上限またはバイト数上限への到達）を判定する。
    pub fn is_full(&self) -> bool {
        self.entries.len() >= self.max_events || self.total_bytes >= self.max_bytes
    }

    /// 指定 `up_to_worker_seq` 以下のエントリを即時解放し、解放件数を返す。
    pub fn ack(&mut self, up_to_worker_seq: u64) -> usize {
        if up_to_worker_seq > self.last_acked_seq {
            self.last_acked_seq = up_to_worker_seq.min(self.latest_seq());
        }
        let mut evicted = 0usize;
        while let Some(front) = self.entries.front() {
            if front.event.worker_seq <= self.last_acked_seq {
                if let Some(removed) = self.entries.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes);
                    evicted += 1;
                }
            } else {
                break;
            }
        }
        evicted
    }

    /// `last_acked_seq` より大きい `worker_seq` を持つ未 Ack イベントを昇順で返す。
    pub fn replay_after(&self, last_acked_seq: u64) -> impl Iterator<Item = &WorkerSequencedEvent> {
        self.entries
            .iter()
            .filter(move |entry| entry.event.worker_seq > last_acked_seq)
            .map(|entry| &entry.event)
    }

    /// これまで採番した最新の `worker_seq` を返す（未発行時は `0`）。
    pub fn latest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// デーモンから Ack 済みの最新 `worker_seq` を返す。
    pub fn last_acked_seq(&self) -> u64 {
        self.last_acked_seq
    }

    /// 未 Ack イベントが残存しているかを返す。
    pub fn has_unacked(&self) -> bool {
        self.latest_seq() > self.last_acked_seq
    }

    /// 現在バッファ内に保持している未 Ack イベント件数を返す。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// バッファが空かどうかを返す。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 現在バッファ内に保持している推定合計バイト数を返す。
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

fn estimate_event_bytes(event: &WorkerSequencedEvent) -> usize {
    serde_json::to_vec(event)
        .map(|v| v.len())
        .unwrap_or(128)
        .max(1)
}
