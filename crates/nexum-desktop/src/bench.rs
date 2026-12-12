//! `--bench-startup` コールド起動・Warm 再表示・Stage 2 解放計測ロジック。

use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// 起動計測結果 JSON 契約（標準出力へ 1 行で出力）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupBenchReport {
    pub cold_start_ms: u64,
    pub warm_reopen_ms: u64,
    pub daemon_spawned: bool,
    pub stage2_release_ms: u64,
    pub webview_released: bool,
}

impl StartupBenchReport {
    /// 1 行の JSON 文字列へシリアライズする。
    pub fn to_json_line(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

/// 計測フェーズ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchPhase {
    Disabled,
    ColdStart(Instant),
    WaitingWarmReopen,
    WarmReopen {
        started_at: Instant,
        expected_reopen_seq: u64,
    },
    Completed,
}

#[derive(Debug, Default, Clone)]
pub struct BenchTimings {
    pub cold_start_ms: Option<u64>,
    pub warm_reopen_ms: Option<u64>,
    pub last_ui_ready_epoch_ms: Option<u64>,
    pub last_warm_ready_epoch_ms: Option<u64>,
}

struct BenchInner {
    phase: BenchPhase,
    timings: BenchTimings,
}

/// 起動計測状態（通常モード時は `Disabled` でオーバーヘッド最小）。
pub struct BenchState {
    inner: Mutex<BenchInner>,
    cold_done_tx: watch::Sender<Option<u64>>,
    warm_done_tx: watch::Sender<Option<u64>>,
}

impl BenchState {
    /// 通常モード（計測無効）で初期化する。
    pub fn disabled() -> Self {
        let (cold_done_tx, _) = watch::channel(None);
        let (warm_done_tx, _) = watch::channel(None);
        Self {
            inner: Mutex::new(BenchInner {
                phase: BenchPhase::Disabled,
                timings: BenchTimings::default(),
            }),
            cold_done_tx,
            warm_done_tx,
        }
    }

    /// `--bench-startup` モードで初期化する。
    pub fn start_cold(process_started_at: Instant) -> Self {
        let (cold_done_tx, _) = watch::channel(None);
        let (warm_done_tx, _) = watch::channel(None);
        Self {
            inner: Mutex::new(BenchInner {
                phase: BenchPhase::ColdStart(process_started_at),
                timings: BenchTimings::default(),
            }),
            cold_done_tx,
            warm_done_tx,
        }
    }

    /// 計測モードが有効かどうかを返す。
    pub fn is_enabled(&self) -> bool {
        !matches!(
            self.inner.lock().expect("bench mutex poisoned").phase,
            BenchPhase::Disabled
        )
    }

    /// Warm 再表示計測を開始し、照合対象の `expected_reopen_seq` を記録する。
    pub fn begin_warm_reopen(&self, started_at: Instant, expected_reopen_seq: u64) {
        let mut inner = self.inner.lock().expect("bench mutex poisoned");
        if inner.phase != BenchPhase::Disabled {
            inner.phase = BenchPhase::WarmReopen {
                started_at,
                expected_reopen_seq,
            };
        }
    }

    /// WebView の `report_ui_ready` 通知を受け取り、コールド起動の経過ミリ秒を記録する。
    pub fn record_ui_ready(&self, ui_ready_epoch_ms: Option<u64>) -> Option<u64> {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("bench mutex poisoned");

        match inner.phase {
            BenchPhase::ColdStart(started_at) => {
                let elapsed = duration_to_ms(now.saturating_duration_since(started_at));
                inner.timings.cold_start_ms = Some(elapsed);
                if let Some(epoch_ms) = ui_ready_epoch_ms {
                    inner.timings.last_ui_ready_epoch_ms = Some(epoch_ms);
                }
                inner.phase = BenchPhase::WaitingWarmReopen;
                let _ = self.cold_done_tx.send(Some(elapsed));
                Some(elapsed)
            }
            BenchPhase::Disabled
            | BenchPhase::WaitingWarmReopen
            | BenchPhase::WarmReopen { .. }
            | BenchPhase::Completed => None,
        }
    }

    /// WebView の `report_warm_ready` 通知を受け取り、`reopen_seq` 一致時のみ Warm 再表示時間を記録する。
    pub fn record_warm_ready(
        &self,
        reopen_seq: u64,
        warm_ready_epoch_ms: Option<u64>,
    ) -> Option<u64> {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("bench mutex poisoned");

        match inner.phase {
            BenchPhase::WarmReopen {
                started_at,
                expected_reopen_seq,
            } if reopen_seq == expected_reopen_seq => {
                let elapsed = duration_to_ms(now.saturating_duration_since(started_at));
                inner.timings.warm_reopen_ms = Some(elapsed);
                if let Some(epoch_ms) = warm_ready_epoch_ms {
                    inner.timings.last_warm_ready_epoch_ms = Some(epoch_ms);
                }
                inner.phase = BenchPhase::Completed;
                let _ = self.warm_done_tx.send(Some(elapsed));
                Some(elapsed)
            }
            _ => None,
        }
    }

    /// コールド起動完了通知の受信側を返す。
    pub fn subscribe_cold_done(&self) -> watch::Receiver<Option<u64>> {
        self.cold_done_tx.subscribe()
    }

    /// Warm 再表示完了通知の受信側を返す。
    pub fn subscribe_warm_done(&self) -> watch::Receiver<Option<u64>> {
        self.warm_done_tx.subscribe()
    }

    /// 記録済み計測結果のスナップショットを返す。
    pub fn timings(&self) -> BenchTimings {
        self.inner
            .lock()
            .expect("bench mutex poisoned")
            .timings
            .clone()
    }
}

fn duration_to_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
