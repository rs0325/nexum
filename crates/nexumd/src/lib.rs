//! Nexum 常駐デーモン本体（SQLite 永続化・イベントバス・セッションオーケストレーション・PTY/Worktree・RPC/WS 統合）。

pub mod auth;
pub mod drivers;
pub mod events;
pub mod glossary;
pub mod m4;
mod notices;
pub mod orchestrator;
mod pwa;
pub mod remote_auth;
pub mod resources;
mod rpc;
mod rpc_m4;
mod rpc_m5;
pub mod web_push;
pub mod workflow;
mod ws;

pub use nexum_core::brand;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderValue, Method, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use nexum_contracts::{DaemonEvent, DaemonRuntimeInfo, HealthResponse, ProviderPresetDescriptor};
use nexum_core::driver::AgentDriver;
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::lease::{
    FencedTunnelProvider, LeaseFenceObserver, LeaseFenceVerifier, RemoteTargetExecPort,
    SqlApprovalRequester,
};
use nexum_core::presets::load_builtin_providers;
use nexum_core::secrets::{OsKeyringSecretStore, SecretStore};
use nexum_db_inspector::{DbInspectorService, DbMcpToolHandler};
use nexum_drivers::pty::{PtyLifecycleEvent, PtyManager};
use nexum_drivers::worktree::GitWorktreeManager;
use nexum_harness::driver::NexumHarnessDriver;
use nexum_harness::llm::{GenaiTransport, LlmTransport};
use nexum_lease::LeaseEngine;
use nexum_remote::{FencedRemoteManager, RemoteManagerConfig, TargetResolver};
use nexum_storage::{PostgresSharedStorage, SqliteStorage};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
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
use crate::orchestrator::SessionOrchestrator;
use crate::workflow::{
    DaemonSubagentSpawner, StorageCompactionRecorder, StorageWorkspaceRootResolver,
    WorkflowCoordinator,
};

/// 既定の WebSocket ハートビート間隔。
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// WebSocket ハートビート間隔の最小クランプ値（ゼロ指定によるビジーループ防止）。
pub(crate) const MIN_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(10);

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
    pub shutdown_tx: watch::Sender<bool>,
    pub heartbeat_interval: Duration,
    pub storage: SqliteStorage,
    pub events: EventBus,
    pub drivers: DriverRegistry,
    pub orchestrator: SessionOrchestrator,
    pub pty_manager: PtyManager,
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
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<io::Result<()>>,
}

impl RunningDaemon {
    /// グレースフルシャットダウンを要求する。
    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// シャットダウン通知送信側を複製する。
    pub fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    /// サーバータスクの完了を待つ。
    pub async fn wait(self) -> io::Result<()> {
        self.task
            .await
            .map_err(|err| io::Error::other(format!("server task join failed: {err}")))?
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
        .route("/api/rpc", post(rpc::handle_rpc))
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

    // 1. 二重起動時に既存インスタンスの認証ファイルを上書きしないよう、最優先でソケットを bind する。
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    // 2. データディレクトリを保護権限で確保する。
    auth::ensure_private_dir(&config.data_dir)?;

    // 3. SQLite 永続化層を開き、起動時リカバリと seq_id 水位復元を実行する。
    let db_path = config.data_dir.join("state.db");
    let storage = SqliteStorage::open(&db_path)
        .await
        .map_err(|err| io::Error::other(format!("failed to open state.db: {err}")))?;

    let recovery_ts = unix_time_ms();
    if let Err(err) = storage
        .recover_running_sessions_on_startup(recovery_ts)
        .await
    {
        storage.close().await;
        return Err(io::Error::other(format!("startup recovery failed: {err}")));
    }
    if let Err(err) = storage
        .recover_pending_attentions_on_startup(recovery_ts)
        .await
    {
        storage.close().await;
        return Err(io::Error::other(format!(
            "startup attention recovery failed: {err}"
        )));
    }
    if let Err(err) = storage
        .recover_running_workflows_on_startup(
            recovery_ts,
            "前回プロセス終了時に実行中だったため自動リカバリしました",
        )
        .await
    {
        storage.close().await;
        return Err(io::Error::other(format!(
            "startup workflow recovery failed: {err}"
        )));
    }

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
    let secret_store: Arc<dyn SecretStore> = options
        .secret_store
        .clone()
        .unwrap_or_else(|| Arc::new(OsKeyringSecretStore::from_brand()));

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

    let transport: Arc<dyn LlmTransport> = match options.harness_transport_override.clone() {
        Some(custom) => custom,
        None => {
            let mut genai = GenaiTransport::new(providers.clone(), Arc::clone(&secret_store));
            for (provider_id, endpoint) in &options.provider_endpoint_overrides {
                genai = genai.with_endpoint_override(provider_id.clone(), endpoint.clone());
            }
            Arc::new(genai)
        }
    };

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
        .with_remote_exec_port(Arc::new(LeaseScopedRemoteExecPort::new(
            Arc::clone(&lease_engine),
            Arc::clone(&remote_manager),
        )) as Arc<dyn RemoteTargetExecPort>)
        .with_builtin_mcp_bridge(Arc::new(DaemonDbMcpBridge::new(db_mcp_handler))),
    );

    let mut all_extra_drivers: Vec<Arc<dyn AgentDriver>> =
        Vec::with_capacity(extra_drivers.len() + 1);
    all_extra_drivers.push(Arc::clone(&harness_driver) as Arc<dyn AgentDriver>);
    all_extra_drivers.extend(nexum_extensions::extra_drivers());
    all_extra_drivers.extend(extra_drivers);

    let drivers = DriverRegistry::with_builtin_and_extra(all_extra_drivers);
    let orchestrator = SessionOrchestrator::new(storage.clone(), events.clone(), drivers.clone())
        .with_lease_context(Arc::clone(&lease_engine), ledger.clone())
        .with_sql_approval_context(
            Arc::clone(&sql_approval_requester),
            Arc::clone(&db_inspector),
        );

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

    let pty_manager = PtyManager::new();
    let worktrees = GitWorktreeManager::new();
    let workflows = WorkflowCoordinator::new(
        storage.clone(),
        events.clone(),
        drivers.clone(),
        orchestrator.clone(),
        worktrees.clone(),
        config.data_dir.join("worktrees"),
    );

    // 4.5 M5: VAPID Web Push・バックグラウンドディスパッチャ・リモート Passkey 認証基盤を初期化する。
    let vapid_secret_key = web_push::vapid_secret_store_key_for_daemon(&owner_daemon_id);
    let mut push_svc = match web_push::PushService::initialize_with_secret_key(
        storage.clone(),
        Arc::clone(&secret_store),
        config.data_dir.clone(),
        web_push::default_vapid_subject(),
        &vapid_secret_key,
    )
    .await
    {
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

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    // 6. PTY ライフサイクル監視タスクを起動し、終了イベントを永続化・配信する。
    let mut pty_lifecycle_rx = pty_manager.subscribe_lifecycle();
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
                    if changed.is_err() || *lifecycle_shutdown_rx.borrow() {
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
    });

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
        let _guard = files_guard;
        let serve_result = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;

        // グレースフルシャットダウン: Push ディスパッチャ・M4 Reaper/Listener・SQL 承認待機・リモート接続・ワークフロー・セッション・PTY・DB を順に安全終了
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
        state_for_shutdown.workflows.shutdown_all().await;
        state_for_shutdown.glossary.shutdown_all().await;
        state_for_shutdown.orchestrator.shutdown_all().await;
        let pty_mgr = state_for_shutdown.pty_manager.clone();
        let _ = tokio::task::spawn_blocking(move || pty_mgr.shutdown_all()).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), lifecycle_task).await;
        state_for_shutdown.ledger.close_postgres_if_shared().await;
        state_for_shutdown.storage.close().await;

        serve_result
    });

    Ok(RunningDaemon {
        addr: local_addr,
        token,
        token_path,
        runtime_info_path,
        shutdown_tx,
        task,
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
