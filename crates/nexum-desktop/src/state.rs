//! アプリケーション共有ランタイム状態と終了ポリシー管理。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nexum_contracts::NexumBootstrapConfig;

use crate::bench::BenchState;

/// `ExitRequested` に対する応答判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitDisposition {
    /// トレイ常駐を維持するため終了を抑止する（`api.prevent_exit()`）。
    PreventAndStayResident,
    /// 明示終了要求のためそのまま終了を許可する。
    AllowExit,
}

/// 明示終了フラグから `RunEvent::ExitRequested` の処理方針を決定する。
pub fn exit_disposition(explicit_exit: bool) -> ExitDisposition {
    if explicit_exit {
        ExitDisposition::AllowExit
    } else {
        ExitDisposition::PreventAndStayResident
    }
}

/// Tauri マネージド共有状態。
pub struct AppRuntimeState {
    explicit_exit: AtomicBool,
    bootstrap: Mutex<NexumBootstrapConfig>,
    daemon_spawned: bool,
    pub bench: BenchState,
}

impl AppRuntimeState {
    /// 共有状態を初期化する。
    pub fn new(bootstrap: NexumBootstrapConfig, daemon_spawned: bool, bench: BenchState) -> Self {
        Self {
            explicit_exit: AtomicBool::new(false),
            bootstrap: Mutex::new(bootstrap),
            daemon_spawned,
            bench,
        }
    }

    /// 明示終了フラグを立てる。
    pub fn request_explicit_exit(&self) {
        self.explicit_exit.store(true, Ordering::SeqCst);
    }

    /// 明示終了フラグが立っているか返す。
    pub fn is_explicit_exit(&self) -> bool {
        self.explicit_exit.load(Ordering::SeqCst)
    }

    /// `ExitRequested` イベントの処理方針を返す。
    pub fn exit_disposition(&self) -> ExitDisposition {
        exit_disposition(self.is_explicit_exit())
    }

    /// 現在の起動設定を複製して返す。
    pub fn bootstrap_snapshot(&self) -> NexumBootstrapConfig {
        self.bootstrap
            .lock()
            .expect("bootstrap mutex poisoned")
            .clone()
    }

    /// `launched_at_epoch_ms` を現在時刻へ更新した起動設定を保存して返す。
    pub fn refresh_bootstrap_for_launch(&self) -> NexumBootstrapConfig {
        let mut guard = self.bootstrap.lock().expect("bootstrap mutex poisoned");
        guard.launched_at_epoch_ms = Some(current_epoch_ms());
        guard.clone()
    }

    /// このデスクトップ起動時に `nexumd` を新規起動したかを返す。
    pub fn daemon_spawned(&self) -> bool {
        self.daemon_spawned
    }
}

/// 現在の UNIX エポックミリ秒を返す。
pub fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
