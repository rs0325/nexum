//! アプリケーション共有ランタイム状態・Single-flight ブートストラップ・2 段階常駐状態機械。

use std::fs;
use std::hint::black_box;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nexum_contracts::{DaemonRuntimeInfo, NexumBootstrapConfig};

use crate::bench::BenchState;
use crate::brand::{BrandConfig, simver};
use crate::daemon;
use crate::updater::UpdaterCoordinator;

/// 既定の Stage 1 → Stage 2 アイドル解放タイムアウト（秒）。
pub const DEFAULT_IDLE_RELEASE_SECS: u64 = 300;

/// CLI 起動引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    pub data_dir: Option<PathBuf>,
    pub idle_release_secs: u64,
    pub bench_startup: bool,
    pub bench_hidden: bool,
}

/// CLI 引数イテレータを解析する（`--help` 時は `Ok(None)`）。
pub fn parse_cli_args<I, S>(args: I) -> Result<Option<CliOptions>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = CliOptions {
        data_dir: None,
        idle_release_secs: DEFAULT_IDLE_RELEASE_SECS,
        bench_startup: false,
        bench_hidden: false,
    };

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_ref() {
            "--data-dir" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--data-dir requires a value".to_owned())?;
                opts.data_dir = Some(PathBuf::from(raw.as_ref()));
            }
            "--idle-release-secs" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--idle-release-secs requires a value".to_owned())?;
                let secs = raw.as_ref().parse::<u64>().map_err(|_| {
                    format!(
                        "--idle-release-secs requires a non-negative integer, got '{}'",
                        raw.as_ref()
                    )
                })?;
                opts.idle_release_secs = secs;
            }
            "--bench-startup" => {
                opts.bench_startup = true;
            }
            "--bench-hidden" => {
                opts.bench_hidden = true;
            }
            "-h" | "--help" => {
                return Ok(None);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    if opts.bench_hidden && !opts.bench_startup {
        return Err("--bench-hidden requires --bench-startup".to_owned());
    }
    if opts.bench_startup && opts.idle_release_secs == 0 {
        return Err("--bench-startup cannot be combined with --idle-release-secs 0".to_owned());
    }

    Ok(Some(opts))
}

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

/// メインウィンドウの 2 段階トレイ常駐フェーズ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainWindowPhase {
    /// メインウィンドウを新規生成中（二重 `build()` 抑止用）。
    Creating,
    /// メインウィンドウが存在し表示中。
    Visible,
    /// Stage 1: 非表示のまま WebView を保持中（アイドル解放タイマー待機中）。
    HiddenWarm,
    /// Stage 2 破棄中（`window.destroy()` 発行〜`WindowEvent::Destroyed` 完了まで）。
    Releasing,
    /// Stage 2 完了（WebView 完全破棄済み、トレイ＋デーモンのみ常駐）。
    Released,
}

/// `WindowResidency::begin_show_or_reopen` が単一ロック内で決定する表示アクション。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowAction {
    /// `Releasing` 中のため破棄完了後の再表示を予約した。
    QueuedAfterRelease,
    /// 既に `Creating` 中のため並列二重生成を抑止した。
    AlreadyCreating,
    /// 既存ウィンドウを再利用（表示または Warm 復帰）する。
    ReuseExisting { was_hidden: bool, reopen_seq: u64 },
    /// `Released` から新規ウィンドウ生成を開始する（フェーズは `Creating` へ遷移済み）。
    CreateNew,
}

#[derive(Debug)]
struct WindowResidencyInner {
    phase: MainWindowPhase,
    generation: u64,
    idle_release_secs: u64,
    reopen_seq: u64,
    pending_reopen_visible: Option<bool>,
}

/// GUI 非依存の 2 段階常駐状態機械（世代番号でタイマー競合を防止する）。
pub struct WindowResidency {
    inner: Mutex<WindowResidencyInner>,
}

impl WindowResidency {
    /// 指定アイドル解放秒数で初期化する（初期フェーズは `Released`）。
    pub fn new(idle_release_secs: u64) -> Self {
        Self {
            inner: Mutex::new(WindowResidencyInner {
                phase: MainWindowPhase::Released,
                generation: 0,
                idle_release_secs,
                reopen_seq: 0,
                pending_reopen_visible: None,
            }),
        }
    }

    /// 現在のフェーズを返す。
    pub fn phase(&self) -> MainWindowPhase {
        self.inner.lock().expect("residency mutex poisoned").phase
    }

    /// 現在の世代番号を返す。
    pub fn generation(&self) -> u64 {
        self.inner
            .lock()
            .expect("residency mutex poisoned")
            .generation
    }

    /// アイドル解放タイムアウト秒数を返す。
    pub fn idle_release_secs(&self) -> u64 {
        self.inner
            .lock()
            .expect("residency mutex poisoned")
            .idle_release_secs
    }

    /// 現在の Warm 再表示シーケンス番号を返す。
    pub fn reopen_seq(&self) -> u64 {
        self.inner
            .lock()
            .expect("residency mutex poisoned")
            .reopen_seq
    }

    /// 次回 `enter_visible()` で払い出されるシーケンス番号を返す。
    pub fn next_reopen_seq(&self) -> u64 {
        self.inner
            .lock()
            .expect("residency mutex poisoned")
            .reopen_seq
            .wrapping_add(1)
    }

    /// Stage 1（非表示常駐）へ遷移し、タイマー照合用の世代番号を返す。
    ///
    /// `Visible` または `HiddenWarm` からのみ遷移を許可し、`Creating` / `Releasing` / `Released` の上書きを拒否する。
    pub fn enter_hidden_warm(&self) -> Option<u64> {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        match inner.phase {
            MainWindowPhase::Visible | MainWindowPhase::HiddenWarm => {
                inner.phase = MainWindowPhase::HiddenWarm;
                inner.generation = inner.generation.wrapping_add(1);
                inner.pending_reopen_visible = None;
                Some(inner.generation)
            }
            MainWindowPhase::Creating | MainWindowPhase::Releasing | MainWindowPhase::Released => {
                None
            }
        }
    }

    /// 表示または再生成要求を単一ロック内で原子的に判定・遷移させる。
    pub fn begin_show_or_reopen(&self, visible: bool) -> ShowAction {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        match inner.phase {
            MainWindowPhase::Releasing => {
                inner.pending_reopen_visible =
                    Some(inner.pending_reopen_visible.unwrap_or(false) || visible);
                ShowAction::QueuedAfterRelease
            }
            MainWindowPhase::Creating => {
                if visible {
                    inner.pending_reopen_visible = Some(true);
                }
                ShowAction::AlreadyCreating
            }
            MainWindowPhase::Visible | MainWindowPhase::HiddenWarm => {
                let was_hidden = inner.phase == MainWindowPhase::HiddenWarm;
                inner.phase = MainWindowPhase::Visible;
                inner.generation = inner.generation.wrapping_add(1);
                inner.pending_reopen_visible = None;
                inner.reopen_seq = inner.reopen_seq.wrapping_add(1);
                ShowAction::ReuseExisting {
                    was_hidden,
                    reopen_seq: inner.reopen_seq,
                }
            }
            MainWindowPhase::Released => {
                inner.phase = MainWindowPhase::Creating;
                inner.generation = inner.generation.wrapping_add(1);
                inner.pending_reopen_visible = None;
                ShowAction::CreateNew
            }
        }
    }

    /// `Creating` 状態のウィンドウ生成完了を記録し、`(新しい reopen_seq, 生成中に可視表示要求が届いたか)` を返す。
    pub fn complete_create(&self) -> (u64, bool) {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        let promote_visible = inner.pending_reopen_visible.take().unwrap_or(false);
        inner.phase = MainWindowPhase::Visible;
        inner.generation = inner.generation.wrapping_add(1);
        inner.reopen_seq = inner.reopen_seq.wrapping_add(1);
        (inner.reopen_seq, promote_visible)
    }

    /// `Creating` 状態のウィンドウ生成失敗時に `Released` へ巻き戻す。
    pub fn abort_create(&self) {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        if inner.phase == MainWindowPhase::Creating {
            inner.phase = MainWindowPhase::Released;
            inner.generation = inner.generation.wrapping_add(1);
            inner.pending_reopen_visible = None;
        }
    }

    /// 表示状態へ遷移し、`(HiddenWarm からの復帰か, 新しい reopen_seq)` を返す。
    ///
    /// `Releasing` 中は再表示予約を上書きしないよう遷移を拒否し `None` を返す。
    pub fn enter_visible(&self) -> Option<(bool, u64)> {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        if inner.phase == MainWindowPhase::Releasing {
            return None;
        }
        let was_hidden = inner.phase == MainWindowPhase::HiddenWarm;
        inner.phase = MainWindowPhase::Visible;
        inner.generation = inner.generation.wrapping_add(1);
        inner.pending_reopen_visible = None;
        inner.reopen_seq = inner.reopen_seq.wrapping_add(1);
        Some((was_hidden, inner.reopen_seq))
    }

    /// アイドルタイマー満了時に、期待世代と一致する `HiddenWarm` のみ `Releasing` へ遷移させ、新世代を返す。
    pub fn try_begin_idle_release(&self, expected_gen: u64) -> Option<u64> {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        if inner.phase == MainWindowPhase::HiddenWarm && inner.generation == expected_gen {
            inner.phase = MainWindowPhase::Releasing;
            inner.generation = inner.generation.wrapping_add(1);
            Some(inner.generation)
        } else {
            None
        }
    }

    /// 明示的な Stage 2 破棄（トレイ操作または `idle_release_secs == 0` 閉鎖）を開始し、新世代を返す。
    pub fn begin_explicit_release(&self) -> Option<u64> {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        match inner.phase {
            MainWindowPhase::Visible | MainWindowPhase::HiddenWarm => {
                inner.phase = MainWindowPhase::Releasing;
                inner.generation = inner.generation.wrapping_add(1);
                Some(inner.generation)
            }
            MainWindowPhase::Creating | MainWindowPhase::Releasing | MainWindowPhase::Released => {
                None
            }
        }
    }

    /// 現在の状態が指定世代の `Releasing` であるかを返す。
    pub fn is_releasing_generation(&self, expected_release_gen: u64) -> bool {
        let inner = self.inner.lock().expect("residency mutex poisoned");
        inner.phase == MainWindowPhase::Releasing && inner.generation == expected_release_gen
    }

    /// `Releasing` 中に届いた再表示要求を破棄完了後へ予約する。
    pub fn request_reopen_after_release(&self, visible: bool) {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        if inner.phase == MainWindowPhase::Releasing {
            inner.pending_reopen_visible =
                Some(inner.pending_reopen_visible.unwrap_or(false) || visible);
        }
    }

    /// `WindowEvent::Destroyed` 完了を記録し、予約されていた再表示要求があれば返す。
    pub fn complete_release(&self) -> Option<bool> {
        let mut inner = self.inner.lock().expect("residency mutex poisoned");
        inner.phase = MainWindowPhase::Released;
        inner.generation = inner.generation.wrapping_add(1);
        inner.pending_reopen_visible.take()
    }
}

/// Tauri マネージド共有状態（Single-flight `BootstrapCoordinator` 内蔵）。
pub struct AppRuntimeState {
    brand: BrandConfig,
    data_dir: PathBuf,
    explicit_exit: AtomicBool,
    bootstrap_cache: Mutex<Option<NexumBootstrapConfig>>,
    bootstrap_op_lock: tokio::sync::Mutex<()>,
    daemon_spawned: AtomicBool,
    pub residency: WindowResidency,
    pub bench: BenchState,
    pub updater: UpdaterCoordinator,
}

impl AppRuntimeState {
    /// 共有状態を初期化する（起動時は `bootstrap_cache = None` で非同期解決を待機）。
    pub fn new(
        brand: BrandConfig,
        data_dir: PathBuf,
        idle_release_secs: u64,
        bench: BenchState,
    ) -> Self {
        let updater = UpdaterCoordinator::new(brand.clone());
        Self {
            brand,
            data_dir,
            explicit_exit: AtomicBool::new(false),
            bootstrap_cache: Mutex::new(None),
            bootstrap_op_lock: tokio::sync::Mutex::new(()),
            daemon_spawned: AtomicBool::new(false),
            residency: WindowResidency::new(idle_release_secs),
            bench,
            updater,
        }
    }

    /// ブランド設定を返す。
    pub fn brand(&self) -> &BrandConfig {
        &self.brand
    }

    /// データディレクトリパスを返す。
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 明示終了フラグを立てる。
    pub fn request_explicit_exit(&self) {
        self.explicit_exit.store(true, Ordering::SeqCst);
    }

    /// 明示終了フラグを解除してトレイ常駐ガードを復元する（インストール失敗・キャンセル時のロールバック用）。
    pub fn cancel_explicit_exit(&self) {
        self.explicit_exit.store(false, Ordering::SeqCst);
    }

    /// 明示終了フラグが立っているか返す。
    pub fn is_explicit_exit(&self) -> bool {
        self.explicit_exit.load(Ordering::SeqCst)
    }

    /// `ExitRequested` イベントの処理方針を返す。
    pub fn exit_disposition(&self) -> ExitDisposition {
        exit_disposition(self.is_explicit_exit())
    }

    /// キャッシュ済み起動設定のスナップショットを返す。
    pub fn bootstrap_snapshot(&self) -> Option<NexumBootstrapConfig> {
        self.bootstrap_cache
            .lock()
            .expect("bootstrap_cache mutex poisoned")
            .clone()
    }

    /// キャッシュへ起動設定を格納する（テストおよび内部更新用）。
    pub fn store_bootstrap(&self, config: NexumBootstrapConfig, daemon_spawned: bool) {
        self.daemon_spawned
            .fetch_or(daemon_spawned, Ordering::SeqCst);
        let mut cache = self
            .bootstrap_cache
            .lock()
            .expect("bootstrap_cache mutex poisoned");
        *cache = Some(config);
    }

    /// キャッシュ済み起動設定をクリアする（アップデータによる `nexumd` 事前停止時に使用）。
    pub fn clear_cached_bootstrap(&self) {
        let mut cache = self
            .bootstrap_cache
            .lock()
            .expect("bootstrap_cache mutex poisoned");
        *cache = None;
    }

    /// デーモン起動・停止の直列化ロックを取得する。
    pub async fn lock_bootstrap_op(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.bootstrap_op_lock.lock().await
    }

    /// Single-flight でブートストラップ設定を取得または再検証・再取得する。
    ///
    /// - `refresh == false`: キャッシュがあれば即返却。未取得時のみロック内で `ensure_daemon_running` を実行。
    /// - `refresh == true`: ロック内で `ensure_daemon_running` を再実行し、外部再起動による新トークン等を反映。
    pub async fn get_or_refresh_bootstrap(
        &self,
        refresh: bool,
    ) -> io::Result<NexumBootstrapConfig> {
        if !refresh && let Some(cached) = self.bootstrap_snapshot() {
            return Ok(cached);
        }

        let _guard = self.bootstrap_op_lock.lock().await;

        if !refresh && let Some(cached) = self.bootstrap_snapshot() {
            return Ok(cached);
        }

        let session = daemon::ensure_daemon_running(&self.brand, &self.data_dir).await?;
        self.store_bootstrap(session.bootstrap.clone(), session.daemon_spawned);
        Ok(session.bootstrap)
    }

    /// Stage 2 破棄後の再生成時に、ディスク上の `daemon.json` と `daemon.token` の両方が
    /// キャッシュと厳格一致する場合のみ同期注入用に返す。
    ///
    /// シンボリックリンクによる `data_dir` 外参照、`daemon.json` 不在、URL/ポート変更、
    /// トークン不一致のいずれかに該当する場合は `None` を返し、WebView 側の非同期再同期へ委譲する。
    pub fn cached_bootstrap_if_disk_matches(&self) -> Option<NexumBootstrapConfig> {
        let mut cached = self.bootstrap_snapshot()?;
        let data_dir_canon = fs::canonicalize(&self.data_dir).ok()?;

        let info_text = daemon::read_confined_regular_file(
            &data_dir_canon,
            &self.data_dir.join("daemon.json"),
            daemon::MAX_DAEMON_JSON_BYTES,
        )?;
        let info: DaemonRuntimeInfo = serde_json::from_str(&info_text).ok()?;
        if info.http_url != cached.daemon_http_url || info.ws_url != cached.daemon_ws_url {
            return None;
        }

        let expected_token_path = fs::canonicalize(self.data_dir.join("daemon.token")).ok()?;
        let actual_token_path = fs::canonicalize(Path::new(&info.token_path)).ok()?;
        if !actual_token_path.starts_with(&data_dir_canon)
            || actual_token_path != expected_token_path
        {
            return None;
        }

        let disk_token = daemon::read_confined_regular_file(
            &data_dir_canon,
            &actual_token_path,
            daemon::MAX_DAEMON_TOKEN_BYTES,
        )?;
        if constant_time_eq(disk_token.as_bytes(), cached.auth_token.as_bytes()) {
            cached.launched_at_epoch_ms = Some(current_epoch_ms());
            Some(cached)
        } else {
            None
        }
    }

    /// 終了 RPC 送信用にディスク上の最新稼働デーモン情報を優先確認し、なければキャッシュを返す。
    pub async fn latest_bootstrap_for_shutdown(&self) -> Option<NexumBootstrapConfig> {
        if let Some(fresh) = daemon::try_connect_existing(&self.data_dir, simver()).await {
            self.store_bootstrap(fresh.clone(), false);
            return Some(fresh);
        }
        self.bootstrap_snapshot()
    }

    /// このデスクトップ起動時に `nexumd` を新規起動したかを返す。
    pub fn daemon_spawned(&self) -> bool {
        self.daemon_spawned.load(Ordering::SeqCst)
    }
}

/// タイミング側チャネルを抑止するため `black_box` を用いた定数時間バイト列比較を行う。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= black_box(lhs ^ rhs);
    }
    black_box(diff) == 0
}

/// 現在の UNIX エポックミリ秒を返す。
pub fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
