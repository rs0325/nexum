//! Nexum 常駐デーモン本体（SQLite 永続化・イベントバス・セッションオーケストレーション・PTY/Worktree・RPC/WS 統合）。

pub mod assistant_request;
pub mod auth;
pub mod drivers;
pub mod events;
pub mod fs_browser;
pub mod github;
pub mod glossary;
pub mod m4;
mod notices;
pub mod orchestrator;
pub mod peer_group;
pub mod provider_connections;
mod pwa;
pub mod remote_auth;
pub mod resources;
mod rpc;
mod rpc_m4;
mod rpc_m5;
mod rpc_v15;
pub mod usage;
pub mod web_push;
pub mod worker_bridge;
pub mod workflow;
mod ws;

pub use nexum_core::brand;
pub use nexum_worker::WorkerMode;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, Method, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use nexum_contracts::{DaemonEvent, DaemonRuntimeInfo, HealthResponse, ProviderPresetDescriptor};
use nexum_core::daemon_lock::DaemonDataDirLock;
use nexum_core::driver::AgentDriver;
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::lease::{
    FencedTunnelProvider, LeaseFenceObserver, LeaseFenceVerifier, RemoteTargetExecPort,
    SqlApprovalRequester,
};
use nexum_core::presets::load_builtin_providers;
use nexum_core::secrets::{OsKeyringSecretStore, SecretStore};
use nexum_db_inspector::{DbInspectorService, DbMcpToolHandler};
use nexum_drivers::pty::PtyLifecycleEvent;
use nexum_drivers::worktree::GitWorktreeManager;
use nexum_harness::driver::NexumHarnessDriver;
use nexum_harness::llm::{GenaiTransport, LlmTransport};
use nexum_harness::ports::BuiltinMcpToolBridge;
use nexum_importer::ImporterRegistry;
use nexum_lease::LeaseEngine;
use nexum_remote::{FencedRemoteManager, RemoteManagerConfig, TargetResolver};
use nexum_storage::{PostgresSharedStorage, SqliteStorage};
use nexum_worker::{ShadowRuntimeManager, WorkerKind, remove_worker_dir_safely, scan_worker_dirs};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{AllowOrigin, CorsLayer};

pub use nexum_core::brand::{BrandConfig, default_data_dir, simver};

use crate::drivers::DriverRegistry;
use crate::events::EventBus;
use crate::m4::{
    DaemonDbMcpBridge, DaemonSqlApprovalRequester, LeaseScopedRemoteExecPort, SharedLedgerStore,
    StorageDbProfileResolver, cloud_preset_descriptor_to_raw, spawn_daemon_lease_reaper,
    spawn_postgres_lease_listener,
};
use crate::orchestrator::{SessionOrchestrator, WorkerRuntimeContext};
use crate::worker_bridge::{DaemonPtyManager, is_worker_pid_alive, reap_abandoned_worker};
use crate::workflow::{
    DaemonSubagentSpawner, StorageCompactionRecorder, StorageWorkspaceRootResolver,
    WorkflowCoordinator,
};

/// 既定の WebSocket ハートビート間隔。
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// WebSocket ハートビート間隔の最小クランプ値（ゼロ指定によるビジーループ防止）。
pub(crate) const MIN_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(10);

/// 起動フェーズ①における 1 ワーカーあたりの最大再アタッチ待機時間。
const WORKER_REATTACH_TIMEOUT: Duration = Duration::from_millis(4_000);

/// 起動完了後の非同期 ShadowRuntime GC 遅延時間。
const STARTUP_SHADOW_GC_DELAY: Duration = Duration::from_secs(5);

/// 明示ポート占有の事前検知プローブタイムアウト（Windows ワイルドカード／IPv6 共存防止）。
const PORT_CONFLICT_PROBE_TIMEOUT: Duration = Duration::from_millis(180);

/// `probe_daemon_data_dir_lock` の共有ロックとのマイクロ秒単位の瞬間競合を吸収するリトライ間隔。
const LOCK_ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(5);

/// `daemon.lock` 獲得時の瞬間競合リトライ最大回数（5ms × 4 = 最大 20ms）。
const LOCK_ACQUIRE_MAX_RETRIES: usize = 4;

async fn acquire_daemon_data_dir_lock(data_dir: &Path) -> io::Result<DaemonDataDirLock> {
    let mut retries = 0usize;
    loop {
        match DaemonDataDirLock::try_acquire(data_dir) {
            Ok(lock) => return Ok(lock),
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists
                    && retries < LOCK_ACQUIRE_MAX_RETRIES =>
            {
                retries += 1;
                tokio::time::sleep(LOCK_ACQUIRE_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// 明示ポート（`port != 0`）が IPv4 / IPv6 ループバック上で既に他プロセスに占有されていないかを
/// 並列かつ短タイムアウトの TCP 接続プローブで事前検知する。
pub(crate) async fn ensure_port_not_in_use(port: u16) -> io::Result<()> {
    if port == 0 {
        return Ok(());
    }
    let v4 = SocketAddr::from(([127, 0, 0, 1], port));
    let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
    let (res_v4, res_v6) = tokio::join!(
        tokio::time::timeout(PORT_CONFLICT_PROBE_TIMEOUT, TcpStream::connect(v4)),
        tokio::time::timeout(PORT_CONFLICT_PROBE_TIMEOUT, TcpStream::connect(v6)),
    );
    if matches!(res_v4, Ok(Ok(_))) || matches!(res_v6, Ok(Ok(_))) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("port {port} is already in use on loopback"),
        ));
    }
    Ok(())
}

/// デーモン終了時のワーカー取り扱いモード。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownMode {
    /// 全ワーカー（Session / PTY）およびワークフローをクリーン停止して終了する（既定・OS シグナル時）。
    TerminateWorkers,
    /// デタッチワーカーを生かしたまま IPC ソケットのみ切断してデーモン本体を終了する（無停止アップデート用）。
    PreserveWorkers,
}

/// デーモン起動設定。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub heartbeat_interval: Duration,
}

impl ServerConfig {
    /// ブランド設定から既定値で起動設定を構築する。
    pub fn from_brand(brand: &BrandConfig) -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: brand.default_daemon_port,
            data_dir: default_data_dir(brand),
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
        }
    }
}

/// 内蔵ハーネス・シークレットストア等の高度な起動オプション（テスト DI・ローカルゲートウェイ用）。
#[derive(Clone, Default)]
pub struct DaemonOptions {
    /// プロバイダ API キー保管ストア（未指定時は `OsKeyringSecretStore::from_brand()`）。
    pub secret_store: Option<Arc<dyn SecretStore>>,
    /// テスト用 `LlmTransport` 上書き注入。
    pub harness_transport_override: Option<Arc<dyn LlmTransport>>,
    /// `GenaiTransport` のプロバイダ別エンドポイント上書き（ローカルモック SSE サーバー接続用）。
    pub provider_endpoint_overrides: HashMap<String, String>,
    /// PostgreSQL 共有台帳モードの接続 URL（未指定時は環境変数 `NEXUM_SHARED_POSTGRES_URL`、さらに未指定なら SQLite 既定モード）。
    pub shared_postgres_url: Option<String>,
    /// リース Reaper の実行間隔上書き（未指定時は 1 秒）。
    pub lease_reaper_interval: Option<Duration>,
    /// 自デーモンの `owner_daemon_id` 上書き（未指定時は一意 ID を採番）。
    pub owner_daemon_id: Option<String>,
    /// ビルド済み PWA (`apps/web/dist`) 配信ディレクトリ（未指定時は環境変数 `NEXUM_WEB_DIST_DIR` を参照）。
    pub web_dist_dir: Option<PathBuf>,
    /// 追加許可するリモート RP Origin 一覧（`https://...`、環境変数 `NEXUM_REMOTE_ORIGINS` と合成）。
    pub allowed_remote_origins: Vec<String>,
    /// テスト用: Web Push / Webhook のループバック宛て送信を許可する（本番では必ず `false`）。
    pub push_allow_loopback_for_tests: bool,
    /// テスト用: Web Push / Webhook の HTTP タイムアウト上書き。
    pub push_request_timeout: Option<Duration>,
    /// セッション・PTY のワーカー実行モード（既定はテスト互換の `WorkerMode::InProcess`）。
    pub worker_mode: WorkerMode,
    /// セッションインポーターレジストリ（未指定時は内蔵 + 拡張インポーターを構築）。
    pub importer_registry: Option<Arc<ImporterRegistry>>,
    /// 定額プラン CLI の公式リモート使用量プローブを許可するか（テスト既定は `false`、本番バイナリのみ `true`）。
    pub allow_remote_usage_probe: bool,
    /// Peer Group LAN リスナーの非ループバックバインドおよびローカル到達可能 URL 自動検出を許可するか（テスト既定は `false`、本番バイナリのみ `true`）。
    pub allow_peer_lan_non_loopback: bool,
}

impl fmt::Debug for DaemonOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonOptions")
            .field("has_custom_secret_store", &self.secret_store.is_some())
            .field(
                "has_harness_transport_override",
                &self.harness_transport_override.is_some(),
            )
            .field(
                "provider_endpoint_overrides_count",
                &self.provider_endpoint_overrides.len(),
            )
            .field(
                "has_shared_postgres_url",
                &self.shared_postgres_url.is_some(),
            )
            .field("lease_reaper_interval", &self.lease_reaper_interval)
            .field("owner_daemon_id", &self.owner_daemon_id)
            .field("has_web_dist_dir", &self.web_dist_dir.is_some())
            .field(
                "allowed_remote_origins_count",
                &self.allowed_remote_origins.len(),
            )
            .field(
                "push_allow_loopback_for_tests",
                &self.push_allow_loopback_for_tests,
            )
            .field("push_request_timeout", &self.push_request_timeout)
            .field("worker_mode", &self.worker_mode)
            .field(
                "has_custom_importer_registry",
                &self.importer_registry.is_some(),
            )
            .field("allow_remote_usage_probe", &self.allow_remote_usage_probe)
            .field(
                "allow_peer_lan_non_loopback",
                &self.allow_peer_lan_non_loopback,
            )
            .finish()
    }
}

/// 許可されるブラウザ / Tauri オリジンかどうかを判定する。
/// ループバック（`127.0.0.1`, `localhost`, `[::1]`）の `http://`（ポート省略可）と
/// Tauri の専用オリジンのみを許可する。
pub fn is_allowed_origin(origin: &str) -> bool {
    if matches!(
        origin,
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) {
        return true;
    }

    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };

    let port_part = if let Some(rest) = authority.strip_prefix("[::1]") {
        rest
    } else if let Some(rest) = authority.strip_prefix("127.0.0.1") {
        rest
    } else if let Some(rest) = authority.strip_prefix("localhost") {
        rest
    } else {
        return false;
    };

    if port_part.is_empty() {
        return true;
    }

    let Some(port_str) = port_part.strip_prefix(':') else {
        return false;
    };
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok()
}

/// 共有アプリケーション状態。
pub struct AppState {
    pub brand: BrandConfig,
    pub version: String,
    pub data_dir: PathBuf,
    pub started_at: Instant,
    pub token: Arc<str>,
    pub shutdown_tx: watch::Sender<Option<ShutdownMode>>,
    pub heartbeat_interval: Duration,
    pub storage: SqliteStorage,
    pub events: EventBus,
    pub drivers: DriverRegistry,
    pub orchestrator: SessionOrchestrator,
    pub pty_manager: DaemonPtyManager,
    pub worktrees: GitWorktreeManager,
    pub secret_store: Arc<dyn SecretStore>,
    pub providers: Vec<ProviderPresetDescriptor>,
    pub harness_driver: Arc<NexumHarnessDriver>,
    pub workflows: WorkflowCoordinator,
    pub ledger: SharedLedgerStore,
    pub lease_engine: Arc<LeaseEngine>,
    pub remote_manager: Arc<FencedRemoteManager>,
    pub db_inspector: Arc<DbInspectorService>,
    pub sql_approval_requester: Arc<DaemonSqlApprovalRequester>,
    pub bound_port: u16,
    pub web_dist_dir: Option<PathBuf>,
    pub known_rp_origins: Arc<Mutex<HashSet<String>>>,
    pub remote_auth: remote_auth::RemoteAuthService,
    pub remote_sessions: remote_auth::RemoteSessionRegistry,
    pub push_service: Arc<web_push::PushService>,
    pub resource_monitor: Arc<resources::ResourceMonitor>,
    pub glossary: Arc<glossary::GlossaryExplainer>,
    pub github_service: Arc<github::GithubSummaryService>,
    pub provider_connections: Arc<provider_connections::ProviderConnectionService>,
    pub provider_endpoint_overrides: Arc<std::sync::RwLock<HashMap<String, String>>>,
    pub disabled_providers: Arc<std::sync::RwLock<HashSet<String>>>,
    pub base_provider_endpoint_overrides: HashMap<String, String>,
    pub workspace_create_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) importer_registry: Arc<ImporterRegistry>,
    pub peer_group: Arc<peer_group::PeerGroupManager>,
    pub allow_remote_usage_probe: bool,
}

impl AppState {
    pub(crate) fn uptime_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn worktrees_root(&self) -> PathBuf {
        self.data_dir.join("worktrees")
    }
}

/// `<data_dir>/daemon.id` から永続化された `owner_daemon_id` を読み込み、
/// 未存在または空の場合のみ新規生成してアトミックに永続化する。
fn load_or_create_owner_daemon_id(data_dir: &Path) -> io::Result<String> {
    let id_path = data_dir.join("daemon.id");
    if let Ok(raw) = fs::read_to_string(&id_path) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    let generated = new_id("dmn");
    let mut bytes = generated.as_bytes().to_vec();
    bytes.push(b'\n');
    auth::write_atomic_file(&id_path, &bytes)?;
    Ok(generated)
}

/// 稼働情報ファイル（`daemon.json`）を予測不能な一時ファイル経由でアトミックに書き出す。
pub fn write_runtime_info_atomic(path: &Path, info: &DaemonRuntimeInfo) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(info)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    auth::write_atomic_file(path, &bytes)
}

fn remove_token_if_matches(path: &Path, expected_token: &str) {
    if let Ok(content) = fs::read_to_string(path)
        && auth::constant_time_eq(content.as_bytes(), expected_token.as_bytes())
    {
        let _ = fs::remove_file(path);
    }
}

fn remove_runtime_info_if_matches(path: &Path, expected_pid: u32, expected_port: u16) {
    if let Ok(text) = fs::read_to_string(path)
        && let Ok(info) = serde_json::from_str::<DaemonRuntimeInfo>(&text)
        && info.pid == expected_pid
        && info.port == expected_port
    {
        let _ = fs::remove_file(path);
    }
}

/// 自プロセスが作成した稼働ファイルを所有者確認後に削除するガード。
struct RuntimeFilesGuard {
    token_path: PathBuf,
    runtime_info_path: PathBuf,
    expected_pid: u32,
    expected_port: u16,
    expected_token: String,
}

impl Drop for RuntimeFilesGuard {
    fn drop(&mut self) {
        remove_runtime_info_if_matches(
            &self.runtime_info_path,
            self.expected_pid,
            self.expected_port,
        );
        remove_token_if_matches(&self.token_path, &self.expected_token);
    }
}

/// 起動済みデーモンハンドル。
pub struct RunningDaemon {
    pub addr: SocketAddr,
    pub token: String,
    pub token_path: PathBuf,
    pub runtime_info_path: PathBuf,
    shutdown_tx: watch::Sender<Option<ShutdownMode>>,
    task: Option<JoinHandle<io::Result<()>>>,
}

impl RunningDaemon {
    /// グレースフルシャットダウン（全ワーカー終了）を要求する。
    pub fn request_shutdown(&self) {
        self.request_shutdown_with_mode(ShutdownMode::TerminateWorkers);
    }

    /// 終了モード（`TerminateWorkers` / `PreserveWorkers`）を明示指定してシャットダウンを要求する。
    pub fn request_shutdown_with_mode(&self, mode: ShutdownMode) {
        let _ = self.shutdown_tx.send(Some(mode));
    }

    /// シャットダウン通知送信側を複製する。
    pub fn shutdown_sender(&self) -> watch::Sender<Option<ShutdownMode>> {
        self.shutdown_tx.clone()
    }

    /// サーバータスクの完了を待つ。
    pub async fn wait(mut self) -> io::Result<()> {
        let Some(task) = self.task.take() else {
            return Ok(());
        };
        task.await
            .map_err(|err| io::Error::other(format!("server task join failed: {err}")))?
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        if self.task.take().is_some() {
            // 既存の終了モード（PreserveWorkers 等）を上書きせず、未要求時のみ通常終了を通知する。
            // task.abort() を行うと SQLite クローズやワーカー停止を飛ばして daemon.lock が早期解放されるため、
            // グレースフル終了および解放順序の保証はサーブタスクへ委ねる。
            self.shutdown_tx.send_if_modified(|mode| {
                if mode.is_none() {
                    *mode = Some(ShutdownMode::TerminateWorkers);
                    true
                } else {
                    false
                }
            });
        }
    }
}

/// HTTP/WS ルーターを構築する。
pub fn build_router(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _req| {
            origin.to_str().is_ok_and(is_allowed_origin)
        }))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]);

    Router::new()
        .route("/health", get(handle_health))
        .route(
            "/api/rpc",
            post(rpc::handle_rpc).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/api/auth/status", get(pwa::handle_auth_status))
        .route("/api/auth/pairing/redeem", post(pwa::handle_pairing_redeem))
        .route(
            "/api/auth/webauthn/register/start",
            post(pwa::handle_webauthn_register_start),
        )
        .route(
            "/api/auth/webauthn/register/finish",
            post(pwa::handle_webauthn_register_finish),
        )
        .route(
            "/api/auth/webauthn/login/start",
            post(pwa::handle_webauthn_login_start),
        )
        .route(
            "/api/auth/webauthn/login/finish",
            post(pwa::handle_webauthn_login_finish),
        )
        .route("/api/auth/logout", post(pwa::handle_logout))
        .route("/manifest.webmanifest", get(pwa::handle_manifest))
        .route("/sw.js", get(pwa::handle_service_worker))
        .route("/notices", get(notices::handle_third_party_notices))
        .route(
            "/third-party-notices.html",
            get(notices::handle_third_party_notices),
        )
        .route("/api/peer/health", get(peer_group::handle_peer_health))
        .route(
            "/api/peer/join",
            post(peer_group::handle_peer_join).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/ws/peer", get(peer_group::handle_peer_ws))
        .route("/ws", get(ws::handle_ws))
        .route("/ws/pty/{pty_id}", get(ws::handle_pty_ws))
        .fallback(pwa::handle_spa_or_static)
        .layer(cors)
        .with_state(state)
}

/// デーモンを起動し、ポート確保・DB 初期化・起動時リカバリ後に認証トークンと稼働情報ファイルを書き出す。
pub async fn start_daemon(config: ServerConfig) -> io::Result<RunningDaemon> {
    start_daemon_with_drivers(config, Vec::new()).await
}

/// 追加ドライバー（テスト用 `MockDriver` や拡張ドライバー）を注入してデーモンを起動する。
pub async fn start_daemon_with_drivers(
    config: ServerConfig,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
) -> io::Result<RunningDaemon> {
    start_daemon_with_options(config, extra_drivers, DaemonOptions::default()).await
}

/// 追加ドライバーおよびシークレットストア・エンドポイント上書き等の詳細オプションを注入してデーモンを起動する。
pub async fn start_daemon_with_options(
    config: ServerConfig,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
    options: DaemonOptions,
) -> io::Result<RunningDaemon> {
    let brand = BrandConfig::load();
    let version = simver().to_owned();
    let ip: IpAddr = config.host.parse().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid host '{}': {err}", config.host),
        )
    })?;
    let bind_addr = SocketAddr::new(ip, config.port);

    // 0. 同一 data_dir での多重起動をポートバインド・SQLite 開封より前に OS ファイルロックで遮断する。
    auth::ensure_private_dir(&config.data_dir)?;
    let data_dir_lock = acquire_daemon_data_dir_lock(&config.data_dir).await?;

    // 1. 他アプリによるポート占有や Windows のワイルドカード／IPv6 共存を防ぐため、
    //    明示ポート占有を事前プローブしたうえでソケットを bind する。
    ensure_port_not_in_use(config.port).await?;
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    // 3. SQLite 永続化層を開き、seq_id 水位を復元する（起動時リカバリはワーカー再アタッチ後のフェーズ②で選択実行）。
    let db_path = config.data_dir.join("state.db");
    let storage = SqliteStorage::open(&db_path)
        .await
        .map_err(|err| io::Error::other(format!("failed to open state.db: {err}")))?;

    let recovery_ts = unix_time_ms();
    let max_seq_id = match storage.current_max_seq_id().await {
        Ok(seq) => seq,
        Err(err) => {
            storage.close().await;
            return Err(io::Error::other(format!(
                "failed to read max seq_id: {err}"
            )));
        }
    };

    // 4. イベントバス・シークレットストア・M4 コンポーネント・内蔵ハーネス・ドライバーレジストリ・オーケストレータ・ワークフロー・PTY/Worktree マネージャを初期化する。
    let events = EventBus::new(storage.clone(), max_seq_id);
    let providers = load_builtin_providers();
    let secret_store: Arc<dyn SecretStore> = options.secret_store.clone().unwrap_or_else(|| {
        Arc::new(
            OsKeyringSecretStore::from_brand().with_fallback_dir(config.data_dir.join("secrets")),
        )
    });

    let owner_daemon_id = match options
        .owner_daemon_id
        .clone()
        .filter(|s| !s.trim().is_empty())
    {
        Some(explicit) => explicit,
        None => match load_or_create_owner_daemon_id(&config.data_dir) {
            Ok(id) => id,
            Err(err) => {
                storage.close().await;
                return Err(io::Error::other(format!(
                    "failed to load or persist daemon.id: {err}"
                )));
            }
        },
    };
    let shared_pg_url = options.shared_postgres_url.clone().or_else(|| {
        std::env::var("NEXUM_SHARED_POSTGRES_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });

    let (ledger, lease_engine, shared_pg_for_listener) = if let Some(pg_url) = shared_pg_url {
        let pg = match PostgresSharedStorage::connect(&pg_url).await {
            Ok(pg) => pg,
            Err(err) => {
                storage.close().await;
                return Err(io::Error::other(format!(
                    "failed to connect shared PostgreSQL ledger: {err}"
                )));
            }
        };
        let engine = Arc::new(LeaseEngine::with_postgres(
            pg.clone(),
            owner_daemon_id.clone(),
        ));
        (SharedLedgerStore::Postgres(pg.clone()), engine, Some(pg))
    } else {
        let engine = Arc::new(LeaseEngine::with_sqlite(
            storage.clone(),
            owner_daemon_id.clone(),
        ));
        (SharedLedgerStore::Sqlite(storage.clone()), engine, None)
    };

    if let Err(err) = lease_engine.recover_on_startup(recovery_ts).await {
        ledger.close_postgres_if_shared().await;
        storage.close().await;
        return Err(io::Error::other(format!(
            "startup lease recovery failed: {err}"
        )));
    }

    let remote_manager = Arc::new(FencedRemoteManager::new(
        RemoteManagerConfig::new(&config.data_dir),
        Arc::clone(&lease_engine) as Arc<dyn LeaseFenceVerifier>,
        Arc::new(ledger.clone()) as Arc<dyn TargetResolver>,
        Arc::clone(&secret_store),
    ));
    for connector in nexum_extensions::extra_cloud_connectors() {
        remote_manager.register_cloud_preset(cloud_preset_descriptor_to_raw(connector));
    }
    lease_engine
        .register_observer(Arc::clone(&remote_manager) as Arc<dyn LeaseFenceObserver>)
        .await;

    let sql_approval_requester = Arc::new(DaemonSqlApprovalRequester::new(
        storage.clone(),
        events.clone(),
    ));
    let db_inspector = Arc::new(DbInspectorService::new(
        Arc::clone(&secret_store),
        Some(Arc::clone(&remote_manager) as Arc<dyn FencedTunnelProvider>),
        Some(Arc::clone(&sql_approval_requester) as Arc<dyn SqlApprovalRequester>),
    ));
    let db_mcp_handler = Arc::new(DbMcpToolHandler::new(
        Arc::clone(&db_inspector),
        Arc::new(StorageDbProfileResolver::new(storage.clone())),
    ));

    let saved_connections = storage
        .list_provider_connections()
        .await
        .unwrap_or_default();

    let mut initial_endpoint_overrides = options.provider_endpoint_overrides.clone();
    let mut initial_disabled_providers = HashSet::new();
    for cfg in &saved_connections {
        if let Some(ep) = cfg.endpoint_override.as_ref() {
            initial_endpoint_overrides.insert(cfg.provider_id.clone(), ep.clone());
        }
        if !cfg.enabled {
            initial_disabled_providers.insert(cfg.provider_id.clone());
        }
    }
    let shared_endpoint_overrides = Arc::new(std::sync::RwLock::new(initial_endpoint_overrides));
    let shared_disabled_providers = Arc::new(std::sync::RwLock::new(initial_disabled_providers));

    let transport: Arc<dyn LlmTransport> = match options.harness_transport_override.clone() {
        Some(custom) => custom,
        None => {
            let genai = GenaiTransport::new(providers.clone(), Arc::clone(&secret_store))
                .with_shared_endpoint_overrides(Arc::clone(&shared_endpoint_overrides))
                .with_shared_disabled_providers(Arc::clone(&shared_disabled_providers));
            Arc::new(genai)
        }
    };

    let builtin_mcp_bridge: Arc<dyn BuiltinMcpToolBridge> =
        Arc::new(DaemonDbMcpBridge::new(db_mcp_handler));
    let remote_exec_port: Arc<dyn RemoteTargetExecPort> = Arc::new(LeaseScopedRemoteExecPort::new(
        Arc::clone(&lease_engine),
        Arc::clone(&remote_manager),
    ));

    let harness_driver = Arc::new(
        NexumHarnessDriver::new(
            config.data_dir.clone(),
            Arc::clone(&secret_store),
            providers.clone(),
            transport,
        )
        .with_compaction_recorder(Arc::new(StorageCompactionRecorder::new(
            storage.clone(),
            events.clone(),
        )))
        .with_workspace_root_resolver(Arc::new(StorageWorkspaceRootResolver::new(storage.clone())))
        .with_remote_exec_port(Arc::clone(&remote_exec_port))
        .with_builtin_mcp_bridge(Arc::clone(&builtin_mcp_bridge)),
    );

    let shadow_runtime_manager: Option<Arc<ShadowRuntimeManager>> = match &options.worker_mode {
        WorkerMode::Detached { source_binary } => Some(Arc::new(ShadowRuntimeManager::new(
            config.data_dir.clone(),
            source_binary.clone(),
        ))),
        WorkerMode::InProcess => None,
    };

    let mut all_extra_drivers: Vec<Arc<dyn AgentDriver>> =
        Vec::with_capacity(extra_drivers.len() + 1);
    all_extra_drivers.push(Arc::clone(&harness_driver) as Arc<dyn AgentDriver>);
    all_extra_drivers.extend(nexum_extensions::extra_drivers());
    all_extra_drivers.extend(extra_drivers);

    let drivers = DriverRegistry::with_builtin_and_extra(all_extra_drivers);
    for cfg in &saved_connections {
        drivers.apply_provider_override(cfg);
    }
    let provider_connections = Arc::new(provider_connections::ProviderConnectionService::new(
        storage.clone(),
        Arc::clone(&secret_store),
        providers.clone(),
        options.provider_endpoint_overrides.clone(),
    ));
    let orchestrator = SessionOrchestrator::new(storage.clone(), events.clone(), drivers.clone())
        .with_lease_context(Arc::clone(&lease_engine), ledger.clone())
        .with_sql_approval_context(
            Arc::clone(&sql_approval_requester),
            Arc::clone(&db_inspector),
        )
        .with_worker_context(WorkerRuntimeContext {
            data_dir: config.data_dir.clone(),
            worker_mode: options.worker_mode.clone(),
            runtime_manager: shadow_runtime_manager.clone(),
            secret_store: Arc::clone(&secret_store),
            providers: providers.clone(),
            provider_endpoint_overrides: Arc::clone(&shared_endpoint_overrides),
            disabled_providers: Arc::clone(&shared_disabled_providers),
            builtin_mcp_bridge,
            remote_exec_port,
            harness_driver: Arc::clone(&harness_driver),
        });

    {
        let storage_for_sub = storage.clone();
        let events_for_sub = events.clone();
        let orchestrator_for_sub = orchestrator.clone();
        harness_driver.set_subagent_spawner_factory(Arc::new(move |parent_session_id| {
            Arc::new(DaemonSubagentSpawner::new(
                parent_session_id,
                storage_for_sub.clone(),
                events_for_sub.clone(),
                orchestrator_for_sub.clone(),
            ))
        }));
    }

    let pty_manager = DaemonPtyManager::new(
        options.worker_mode.clone(),
        config.data_dir.clone(),
        shadow_runtime_manager.clone(),
    );
    // Phase 1 で不在中終了した PTY の PtyLifecycleEvent::Exited を取りこぼさないよう先行購読する。
    let mut pty_lifecycle_rx = pty_manager.subscribe_lifecycle();
    let worktrees = GitWorktreeManager::new();
    let workflows = WorkflowCoordinator::new(
        storage.clone(),
        events.clone(),
        drivers.clone(),
        orchestrator.clone(),
        worktrees.clone(),
        config.data_dir.join("worktrees"),
    );

    // 4.2 起動フェーズ①: `<data_dir>/workers/*` を並列スキャンし、生存中のデタッチワーカーを再アタッチする。
    // （HTTP/WS サーブ開始および daemon.json 書き出し前に完了させる）
    let mut reattached_session_ids: HashSet<String> = HashSet::new();
    if let Ok(discovered_workers) = scan_worker_dirs(&config.data_dir)
        && !discovered_workers.is_empty()
    {
        let mut join_set: JoinSet<Option<String>> = JoinSet::new();
        for discovered in discovered_workers {
            let worker_dir = discovered.worker_dir;
            let Some(meta) = discovered.metadata else {
                remove_worker_dir_safely(&worker_dir);
                continue;
            };
            if !is_worker_pid_alive(meta.pid) {
                remove_worker_dir_safely(&worker_dir);
                continue;
            }
            let orch_clone = orchestrator.clone();
            let pty_clone = pty_manager.clone();
            let storage_clone = storage.clone();
            join_set.spawn(async move {
                match meta.owner.kind {
                    WorkerKind::Session => {
                        match tokio::time::timeout(
                            WORKER_REATTACH_TIMEOUT,
                            orch_clone.reattach_session_worker(&worker_dir, &meta),
                        )
                        .await
                        {
                            Ok(Ok(outcome)) => {
                                if outcome.still_alive {
                                    Some(outcome.session_id)
                                } else {
                                    None
                                }
                            }
                            Ok(Err(err)) => {
                                if !is_worker_pid_alive(meta.pid) {
                                    remove_worker_dir_safely(&worker_dir);
                                    None
                                } else if is_abandoned_reattach_error(&err) {
                                    reap_abandoned_worker(&worker_dir, meta.pid, &[]).await;
                                    None
                                } else {
                                    // 一時的な DB 障害等で回収を見送った生存ワーカーは、
                                    // フェーズ②の未アタッチリカバリ対象から除外して保護する。
                                    Some(meta.owner.id.clone())
                                }
                            }
                            Err(_) => {
                                if !is_worker_pid_alive(meta.pid) {
                                    remove_worker_dir_safely(&worker_dir);
                                    None
                                } else {
                                    // 単なる応答遅延タイムアウトでは正常稼働ワーカーを誤停止しない。
                                    // DB 上の所有権が別ワーカーまたは不在の孤児確定時のみ回収する。
                                    let confirmed_orphan = match storage_clone
                                        .get_session_worker_cursor(&meta.owner.id)
                                        .await
                                    {
                                        Ok(None) => true,
                                        Ok(Some((Some(bound_id), _, _))) => {
                                            bound_id != meta.worker_id
                                        }
                                        Ok(Some((None, _, _))) | Err(_) => false,
                                    };
                                    if confirmed_orphan {
                                        reap_abandoned_worker(&worker_dir, meta.pid, &[]).await;
                                        None
                                    } else {
                                        Some(meta.owner.id.clone())
                                    }
                                }
                            }
                        }
                    }
                    WorkerKind::Pty => {
                        match tokio::time::timeout(
                            WORKER_REATTACH_TIMEOUT,
                            pty_clone.reattach_pty_worker(&worker_dir, &meta),
                        )
                        .await
                        {
                            Ok(Ok(_)) => None,
                            Ok(Err(_)) | Err(_) => {
                                if !is_worker_pid_alive(meta.pid) {
                                    remove_worker_dir_safely(&worker_dir);
                                }
                                None
                            }
                        }
                    }
                }
            });
        }
        while let Some(joined) = join_set.join_next().await {
            if let Ok(Some(session_id)) = joined {
                reattached_session_ids.insert(session_id);
            }
        }
    }

    // 4.3 起動フェーズ②: 未アタッチ孤児のみの選択的リカバリを実行する。
    // 未終了ターンが残るセッションは蓄積済み text_delta を FTS 補完した上で
    // TurnFinished(Error) + SessionStatus::Error（SessionUpdated 封筒含む）を連続 seq_id で原子補完し、
    // 未終了ターンが存在しない単なる running 残存セッションのみ SessionStatus::Idle へ戻す。
    let recovery_candidates = match storage
        .list_unattached_sessions_for_startup_recovery(&reattached_session_ids)
        .await
    {
        Ok(list) => list,
        Err(err) => {
            ledger.close_postgres_if_shared().await;
            storage.close().await;
            return Err(io::Error::other(format!("startup recovery failed: {err}")));
        }
    };
    for candidate in recovery_candidates {
        let Some(turn_id) = candidate.unfinished_turn_id else {
            continue;
        };
        let has_assistant_msg = storage
            .has_assistant_message_for_turn(&candidate.session_id, &turn_id)
            .await
            .unwrap_or(false);
        if !has_assistant_msg
            && let Ok(deltas) = storage
                .list_session_text_deltas_for_turn(&candidate.session_id, &turn_id)
                .await
            && !deltas.is_empty()
        {
            const MAX_RECOVERY_ASSISTANT_BYTES: usize = 4 * 1024 * 1024;
            let mut combined = String::new();
            for d in deltas {
                if combined.len() >= MAX_RECOVERY_ASSISTANT_BYTES {
                    break;
                }
                let remaining = MAX_RECOVERY_ASSISTANT_BYTES - combined.len();
                if d.len() <= remaining {
                    combined.push_str(&d);
                } else {
                    let mut end = remaining;
                    while end > 0 && !d.is_char_boundary(end) {
                        end -= 1;
                    }
                    combined.push_str(&d[..end]);
                }
            }
            if !combined.is_empty() {
                let msg_seq = events.current_seq_id().saturating_add(1);
                let _ = storage
                    .insert_session_message(
                        &candidate.session_id,
                        &turn_id,
                        "assistant",
                        &combined,
                        msg_seq,
                        recovery_ts,
                    )
                    .await;
            }
        }

        if let Err(err) = events
            .recover_unfinished_turn_on_startup(&candidate.session_id, &turn_id, recovery_ts)
            .await
        {
            ledger.close_postgres_if_shared().await;
            storage.close().await;
            return Err(io::Error::other(format!(
                "startup unfinished turn recovery failed: {err}"
            )));
        }
    }

    if let Err(err) = storage
        .recover_unattached_running_sessions_on_startup(recovery_ts, &reattached_session_ids)
        .await
    {
        ledger.close_postgres_if_shared().await;
        storage.close().await;
        return Err(io::Error::other(format!("startup recovery failed: {err}")));
    }

    let protected_gate_attention_ids = match workflows
        .resume_or_recover_on_startup(&reattached_session_ids)
        .await
    {
        Ok(ids) => ids,
        Err(err) => {
            ledger.close_postgres_if_shared().await;
            storage.close().await;
            return Err(io::Error::other(format!(
                "startup workflow recovery failed: {}",
                err.message
            )));
        }
    };

    if let Err(err) = storage
        .recover_unattached_pending_attentions_on_startup(
            recovery_ts,
            &reattached_session_ids,
            &protected_gate_attention_ids,
        )
        .await
    {
        ledger.close_postgres_if_shared().await;
        storage.close().await;
        return Err(io::Error::other(format!(
            "startup attention recovery failed: {err}"
        )));
    }

    // 4.5 M5: VAPID Web Push（オンデマンド鍵初期化）・バックグラウンドディスパッチャ・リモート Passkey 認証基盤を初期化する。
    let vapid_secret_key = web_push::vapid_secret_store_key_for_daemon(&owner_daemon_id);
    let mut push_svc = match web_push::PushService::new_lazy(
        storage.clone(),
        Arc::clone(&secret_store),
        config.data_dir.clone(),
        web_push::default_vapid_subject(),
        vapid_secret_key,
    ) {
        Ok(svc) => svc,
        Err(err) => {
            ledger.close_postgres_if_shared().await;
            storage.close().await;
            return Err(io::Error::other(format!(
                "failed to initialize push service: {err}"
            )));
        }
    };
    if options.push_allow_loopback_for_tests {
        push_svc = push_svc
            .with_allow_loopback_for_tests(true)
            .map_err(|err| io::Error::other(format!("push loopback config failed: {err}")))?;
    }
    if let Some(timeout) = options.push_request_timeout {
        push_svc = push_svc
            .with_request_timeout(timeout)
            .map_err(|err| io::Error::other(format!("push timeout config failed: {err}")))?;
    }
    let push_service = Arc::new(push_svc);

    let push_cancel = CancellationToken::new();
    let events_for_push_cb = events.clone();
    let rt_handle = tokio::runtime::Handle::current();
    let on_sub_removed: web_push::SubscriptionRemovedCallback =
        Arc::new(move |subscription_id: String, reason: String| {
            let events_clone = events_for_push_cb.clone();
            rt_handle.spawn(async move {
                let _ = events_clone
                    .publish_daemon_event(
                        None,
                        DaemonEvent::PushSubscriptionRemoved {
                            subscription_id,
                            reason,
                        },
                    )
                    .await;
            });
        });
    let push_dispatcher = web_push::PushDispatcher::spawn(
        Arc::clone(&push_service),
        push_cancel,
        Some(on_sub_removed),
    );
    events.set_push_dispatcher(push_dispatcher);

    let mut initial_rp_origins = HashSet::new();
    for raw in &options.allowed_remote_origins {
        if let Ok(normalized) = remote_auth::validate_rp_origin(raw.trim()) {
            initial_rp_origins.insert(normalized.origin);
        }
    }
    if let Ok(env_origins) = std::env::var("NEXUM_REMOTE_ORIGINS") {
        for raw in env_origins.split(',') {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && let Ok(normalized) = remote_auth::validate_rp_origin(trimmed)
            {
                initial_rp_origins.insert(normalized.origin);
            }
        }
    }
    let known_rp_origins = Arc::new(Mutex::new(initial_rp_origins));
    let remote_auth = remote_auth::RemoteAuthService::with_rp_name(brand.app_name.clone());
    let remote_sessions = remote_auth::RemoteSessionRegistry::new();
    let web_dist_dir = options.web_dist_dir.clone().or_else(|| {
        std::env::var_os("NEXUM_WEB_DIST_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });

    // 5. 認証トークンと稼働情報ファイルをアトミックに書き出す（失敗時はトークンをロールバック）。
    let token_path = config.data_dir.join("daemon.token");
    let runtime_info_path = config.data_dir.join("daemon.json");

    let token = match auth::generate_token() {
        Ok(token) => token,
        Err(err) => {
            storage.close().await;
            return Err(err);
        }
    };
    if let Err(err) = auth::write_token_file(&token_path, &token) {
        storage.close().await;
        return Err(err);
    }

    let host_for_url = match local_addr.ip() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let port = local_addr.port();
    let pid = std::process::id();
    let runtime_info = DaemonRuntimeInfo {
        pid,
        port,
        http_url: format!("http://{host_for_url}:{port}"),
        ws_url: format!("ws://{host_for_url}:{port}/ws"),
        token_path: token_path.to_string_lossy().into_owned(),
        version: version.clone(),
    };

    if let Err(err) = write_runtime_info_atomic(&runtime_info_path, &runtime_info) {
        remove_token_if_matches(&token_path, &token);
        storage.close().await;
        return Err(err);
    }

    let (shutdown_tx, shutdown_rx) = watch::channel::<Option<ShutdownMode>>(None);

    // 5.5 起動フェーズ③用: ShadowRuntime 自動 GC フック（旧版ワーカー終了時 + 起動 5 秒後スイープ）。
    let gc_task: Option<JoinHandle<()>> = if let Some(rt_mgr) = shadow_runtime_manager.clone() {
        let orch_for_hook = orchestrator.clone();
        let pty_for_hook = pty_manager.clone();
        let rt_for_hook = Arc::clone(&rt_mgr);
        let rt_handle_for_gc = tokio::runtime::Handle::current();
        let exit_hook: crate::worker_bridge::OldRuntimeExitHook = Arc::new(move |_old_key| {
            let orch = orch_for_hook.clone();
            let pty = pty_for_hook.clone();
            let rt_mgr = Arc::clone(&rt_for_hook);
            rt_handle_for_gc.spawn(async move {
                let mut attached = orch.attached_runtime_keys().await;
                attached.extend(pty.attached_runtime_keys());
                let _ =
                    tokio::task::spawn_blocking(move || rt_mgr.gc_unused_runtimes(&attached)).await;
            });
        });
        orchestrator.set_old_runtime_exit_hook(Arc::clone(&exit_hook));
        pty_manager.set_old_runtime_exit_hook(exit_hook);

        let orch_for_startup = orchestrator.clone();
        let pty_for_startup = pty_manager.clone();
        let mut gc_shutdown_rx = shutdown_tx.subscribe();
        Some(tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(STARTUP_SHADOW_GC_DELAY) => {
                    let mut attached = orch_for_startup.attached_runtime_keys().await;
                    attached.extend(pty_for_startup.attached_runtime_keys());
                    let _ = tokio::task::spawn_blocking(move || rt_mgr.gc_unused_runtimes(&attached)).await;
                }
                _ = gc_shutdown_rx.changed() => {}
            }
        }))
    } else {
        None
    };

    // 6. PTY ライフサイクル監視タスクを起動し、終了イベントを永続化・配信する。
    let mut lifecycle_shutdown_rx = shutdown_tx.subscribe();
    let events_for_pty = events.clone();
    let lifecycle_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                ev = pty_lifecycle_rx.recv() => {
                    match ev {
                        Ok(PtyLifecycleEvent::Exited { pty_id, exit_code }) => {
                            let _ = events_for_pty
                                .publish_daemon_event(
                                    None,
                                    DaemonEvent::PtyExited { pty_id, exit_code },
                                )
                                .await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                changed = lifecycle_shutdown_rx.changed() => {
                    if changed.is_err() || lifecycle_shutdown_rx.borrow().is_some() {
                        break;
                    }
                }
            }
        }
    });

    // 7. M4 リース Reaper タスク（既定 1 秒周期）および PostgreSQL LISTEN タスクを起動する。
    let m4_cancel = CancellationToken::new();
    let reaper_interval = options
        .lease_reaper_interval
        .unwrap_or(Duration::from_secs(1))
        .max(Duration::from_millis(20));
    let reaper_task = spawn_daemon_lease_reaper(
        Arc::clone(&lease_engine),
        ledger.clone(),
        events.clone(),
        reaper_interval,
        m4_cancel.clone(),
    );
    let pg_listener_task = shared_pg_for_listener.map(|pg| {
        spawn_postgres_lease_listener(
            pg,
            Arc::clone(&lease_engine),
            Arc::clone(&remote_manager) as Arc<dyn LeaseFenceObserver>,
            events.clone(),
            m4_cancel.clone(),
        )
    });

    let importer_registry = options
        .importer_registry
        .clone()
        .unwrap_or_else(|| Arc::new(ImporterRegistry::with_builtin_and_extensions()));

    let peer_group = match peer_group::PeerGroupManager::initialize(&storage).await {
        Ok(mgr) => Arc::new(mgr.with_allow_non_loopback_lan(options.allow_peer_lan_non_loopback)),
        Err(err) => {
            ledger.close_postgres_if_shared().await;
            storage.close().await;
            return Err(io::Error::other(err));
        }
    };

    let state = Arc::new(AppState {
        brand,
        version,
        data_dir: config.data_dir,
        started_at: Instant::now(),
        token: Arc::from(token.as_str()),
        shutdown_tx: shutdown_tx.clone(),
        heartbeat_interval: config.heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL),
        storage,
        events,
        drivers,
        orchestrator,
        pty_manager,
        worktrees,
        secret_store,
        providers,
        harness_driver,
        workflows,
        ledger,
        lease_engine,
        remote_manager,
        db_inspector,
        sql_approval_requester,
        bound_port: port,
        web_dist_dir,
        known_rp_origins,
        remote_auth,
        remote_sessions,
        push_service,
        resource_monitor: Arc::new(resources::ResourceMonitor::new()),
        glossary: Arc::new(glossary::GlossaryExplainer::new()),
        github_service: Arc::new(github::GithubSummaryService::new()),
        provider_connections,
        provider_endpoint_overrides: shared_endpoint_overrides,
        disabled_providers: shared_disabled_providers,
        base_provider_endpoint_overrides: options.provider_endpoint_overrides,
        workspace_create_lock: Arc::new(tokio::sync::Mutex::new(())),
        importer_registry,
        peer_group,
        allow_remote_usage_probe: options.allow_remote_usage_probe,
    });

    state.peer_group.start_background(Arc::clone(&state)).await;

    // 8. 本番モード時のみ、起動直後に使用量・公式クォータキャッシュをバックグラウンド予熱する。
    let usage_warmup_task: Option<JoinHandle<()>> = if options.allow_remote_usage_probe {
        Some(usage::spawn_usage_warmup(
            Arc::clone(&state),
            shutdown_tx.subscribe(),
        ))
    } else {
        None
    };

    let state_for_shutdown = Arc::clone(&state);
    let router = build_router(state);
    let files_guard = RuntimeFilesGuard {
        token_path: token_path.clone(),
        runtime_info_path: runtime_info_path.clone(),
        expected_pid: pid,
        expected_port: port,
        expected_token: token.clone(),
    };

    let task = tokio::spawn(async move {
        // 宣言逆順ドロップにより異常終了時も RuntimeFilesGuard -> DaemonDataDirLock の順で解放する。
        let _lock_guard = data_dir_lock;
        let _files_guard = files_guard;
        let mut serve_shutdown_rx = shutdown_rx.clone();
        let serve_result = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            while serve_shutdown_rx.borrow().is_none() {
                if serve_shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;

        let shutdown_mode = shutdown_rx
            .borrow()
            .unwrap_or(ShutdownMode::TerminateWorkers);

        if let Some(gc_handle) = gc_task {
            gc_handle.abort();
        }
        if let Some(warmup_handle) = usage_warmup_task {
            warmup_handle.abort();
            let _ = warmup_handle.await;
        }

        // グレースフルシャットダウン: PeerGroup・Push ディスパッチャ・M4 Reaper/Listener・SQL 承認待機・リモート接続・glossary を停止
        state_for_shutdown.peer_group.shutdown().await;
        state_for_shutdown.events.shutdown_push_dispatcher().await;
        m4_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), reaper_task).await;
        if let Some(pg_task) = pg_listener_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), pg_task).await;
        }
        state_for_shutdown
            .sql_approval_requester
            .shutdown_all()
            .await;
        state_for_shutdown.remote_manager.shutdown_all().await;
        state_for_shutdown.glossary.shutdown_all().await;

        // 2 モード終了分岐: PreserveWorkers（無停止バトンタッチ）vs TerminateWorkers（完全停止）
        match shutdown_mode {
            ShutdownMode::PreserveWorkers => {
                state_for_shutdown
                    .workflows
                    .detach_all_for_preserve_shutdown()
                    .await;
                state_for_shutdown.orchestrator.detach_all_workers().await;
                state_for_shutdown.pty_manager.detach_all_workers().await;
            }
            ShutdownMode::TerminateWorkers => {
                state_for_shutdown.workflows.shutdown_all().await;
                state_for_shutdown.orchestrator.shutdown_all_workers().await;
                state_for_shutdown.pty_manager.shutdown_all().await;
            }
        }

        let _ = tokio::time::timeout(Duration::from_secs(2), lifecycle_task).await;
        state_for_shutdown.ledger.close_postgres_if_shared().await;
        state_for_shutdown.storage.close().await;

        drop(_files_guard);
        drop(_lock_guard);

        serve_result
    });

    Ok(RunningDaemon {
        addr: local_addr,
        token,
        token_path,
        runtime_info_path,
        shutdown_tx,
        task: Some(task),
    })
}

async fn handle_health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_owned(),
        version: state.version.clone(),
        pid: std::process::id(),
        uptime_ms: state.uptime_ms(),
    })
}

/// 再アタッチ失敗が孤児ワーカーまたは通信破綻の確定を示すか判定する。
/// DB 側の一時障害や一時的なタイムアウトでは正常稼働中ワーカーを誤停止しない。
fn is_abandoned_reattach_error(err: &nexum_worker::WorkerError) -> bool {
    match err {
        nexum_worker::WorkerError::AuthFailed(_) => true,
        nexum_worker::WorkerError::Io(io_err) => matches!(
            io_err.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::NotFound
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
        ),
        nexum_worker::WorkerError::Protocol(msg) => {
            if msg.starts_with("storage error") || msg.contains("failed to persist") {
                return false;
            }
            msg.starts_with("session not found in DB")
                || msg.starts_with("worker_id mismatch")
                || msg.contains("unexpected handshake")
                || msg.contains("invalid frame")
                || msg.contains("malformed")
                || msg.contains("eof")
        }
        _ => false,
    }
}

#[cfg(test)]
mod startup_recovery_tests {
    use super::*;
    use nexum_contracts::{
        ExecutionTarget, NormalizedAgentEvent, SessionStatus, SessionSummary, WorkspaceRecord,
    };

    #[test]
    fn r3_is_abandoned_reattach_errorは一時障害を除外し孤児や通信破綻確定のみtrueを返す() {
        assert!(!is_abandoned_reattach_error(
            &nexum_worker::WorkerError::Protocol("storage error loading session: busy".to_owned())
        ));
        assert!(!is_abandoned_reattach_error(
            &nexum_worker::WorkerError::Protocol(
                "failed to persist replayed worker event".to_owned()
            )
        ));
        assert!(!is_abandoned_reattach_error(
            &nexum_worker::WorkerError::Io(io::Error::new(io::ErrorKind::TimedOut, "slow"))
        ));

        assert!(is_abandoned_reattach_error(
            &nexum_worker::WorkerError::Protocol(
                "worker_id mismatch for session ses_1: db=a, dir=b".to_owned()
            )
        ));
        assert!(is_abandoned_reattach_error(&nexum_worker::WorkerError::Io(
            io::Error::new(io::ErrorKind::ConnectionRefused, "refused")
        )));
        assert!(is_abandoned_reattach_error(
            &nexum_worker::WorkerError::AuthFailed("bad token".to_owned())
        ));
    }

    #[tokio::test]
    async fn r3_回収見送りの生存ワーカーセッションはフェーズ2でturn_finished_errorを書き込まれない()
    {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let ws = WorkspaceRecord {
            workspace_id: "ws_skip".to_owned(),
            name: "WS Skip".to_owned(),
            root_path: "/repos/ws-skip".to_owned(),
            is_git_repo: false,
            dock_layout_json: None,
            sort_order: 0,
            is_collapsed: false,
            is_scratch: None,
            root_missing: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        storage.create_workspace(&ws).await.expect("create ws");
        let target = ExecutionTarget::Local {
            working_dir: "/repos/ws-skip".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_alive_skipped".to_owned(),
            workspace_id: "ws_skip".to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Alive Skipped".to_owned(),
            status: SessionStatus::Running,
            target: target.clone(),
            worktree_path: None,
            model_override: None,
            reasoning_effort: None,
            permission_mode: None,
            project_id: None,
            sort_order: 0,
            project_sort_order: 0,
            completed_at_ms: None,
            last_turn_started_at_ms: None,
            last_output_at_ms: None,
            harness_name: None,
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            last_error: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        storage
            .create_session(&ses, &target, None, None)
            .await
            .expect("create session");
        storage
            .set_session_active_turn("ses_alive_skipped", Some("turn_live"), 100)
            .await
            .expect("set active_turn_id");

        // フェーズ①で回収見送りとなった生存ワーカーのセッション ID を保護集合へ登録した想定
        let protected: HashSet<String> = ["ses_alive_skipped".to_owned()].into_iter().collect();
        let candidates = storage
            .list_unattached_sessions_for_startup_recovery(&protected)
            .await
            .expect("list candidates");
        assert!(
            candidates.is_empty(),
            "protected live-worker session must not be selected for unfinished-turn error recovery"
        );
        let recovered_idle = storage
            .recover_unattached_running_sessions_on_startup(200, &protected)
            .await
            .expect("recover running");
        assert!(recovered_idle.is_empty());

        let still_running = storage
            .get_session("ses_alive_skipped")
            .await
            .expect("get session")
            .expect("exists");
        assert_eq!(still_running.status, SessionStatus::Running);
        let (evs, _) = storage
            .list_session_events("ses_alive_skipped", None, 10)
            .await
            .expect("list events");
        assert!(
            !evs.iter()
                .any(|e| matches!(e.event, NormalizedAgentEvent::TurnFinished { .. })),
            "TurnFinished(Error) must not be written for protected live-worker session"
        );

        storage.close().await;
    }
}
