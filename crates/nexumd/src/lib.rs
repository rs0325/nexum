//! Nexum 最小常駐デーモン本体。

pub mod auth;
pub mod brand;

use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nexum_contracts::{
    DaemonEvent, DaemonRuntimeInfo, ErrorCode, HealthResponse, JSONRPC_VERSION, JsonRpcRequest,
    JsonRpcResponse, SystemInfoResult, SystemPingResult, SystemShutdownResult, WsServerEnvelope,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower_http::cors::{AllowOrigin, CorsLayer};

pub use brand::{BrandConfig, simver};

/// 既定の WebSocket ハートビート間隔。
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// WebSocket ハートビート間隔の最小クランプ値（ゼロ指定によるビジーループ防止）。
const MIN_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(10);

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

/// OS 標準のローカルデータディレクトリ配下にあるデータ保存先を返す。
pub fn default_data_dir(brand: &BrandConfig) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(dir).join(&brand.data_dir_name);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(&brand.data_dir_name);
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join(&brand.data_dir_name);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(&brand.data_dir_name);
        }
    }

    std::env::temp_dir().join(&brand.data_dir_name)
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
    pub started_at: Instant,
    pub token: Arc<str>,
    pub seq_id: AtomicU64,
    pub shutdown_tx: watch::Sender<bool>,
    pub heartbeat_interval: Duration,
}

impl AppState {
    fn uptime_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn next_seq_id(&self) -> u64 {
        self.seq_id.fetch_add(1, Ordering::Relaxed) + 1
    }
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
        .route("/api/rpc", post(handle_rpc))
        .route("/ws", get(handle_ws))
        .layer(cors)
        .with_state(state)
}

/// デーモンを起動し、ポート確保後に認証トークンと稼働情報ファイルを書き出す。
pub async fn start_daemon(config: ServerConfig) -> io::Result<RunningDaemon> {
    let brand = BrandConfig::load();
    let version = simver().to_owned();
    let ip: IpAddr = config.host.parse().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid host '{}': {err}", config.host),
        )
    })?;
    let bind_addr = SocketAddr::new(ip, config.port);

    // 二重起動時に既存インスタンスの認証ファイルを上書きしないよう、先にソケットを bind する。
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    auth::ensure_private_dir(&config.data_dir)?;
    let token_path = config.data_dir.join("daemon.token");
    let runtime_info_path = config.data_dir.join("daemon.json");

    let token = auth::generate_token()?;
    auth::write_token_file(&token_path, &token)?;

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
        return Err(err);
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = Arc::new(AppState {
        brand,
        version,
        started_at: Instant::now(),
        token: Arc::from(token.as_str()),
        seq_id: AtomicU64::new(0),
        shutdown_tx: shutdown_tx.clone(),
        heartbeat_interval: config.heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL),
    });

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
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                while !*shutdown_rx.borrow() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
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

async fn handle_rpc(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<JsonRpcRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let candidate = auth::extract_bearer_token(&headers);
    if !auth::verify_token(&state.token, candidate) {
        let resp = JsonRpcResponse::err(
            Value::Null,
            ErrorCode::Unauthorized,
            "missing or invalid bearer token",
            None,
        );
        return (StatusCode::UNAUTHORIZED, Json(resp)).into_response();
    }

    let Json(req) = match body {
        Ok(req) => req,
        Err(err) => {
            let resp = JsonRpcResponse::err(
                Value::Null,
                ErrorCode::InvalidRequest,
                format!("invalid JSON-RPC request: {err}"),
                None,
            );
            return (StatusCode::BAD_REQUEST, Json(resp)).into_response();
        }
    };

    if req.jsonrpc != JSONRPC_VERSION {
        let resp = JsonRpcResponse::err(
            req.id,
            ErrorCode::InvalidRequest,
            format!("unsupported jsonrpc version: {}", req.jsonrpc),
            None,
        );
        return (StatusCode::BAD_REQUEST, Json(resp)).into_response();
    }

    let response = match req.method.as_str() {
        "system.ping" => {
            let result = SystemPingResult {
                pong: true,
                server_time_ms: unix_time_ms(),
            };
            serialize_ok(req.id, result)
        }
        "system.info" => {
            let result = SystemInfoResult {
                app_name: state.brand.app_name.clone(),
                daemon_name: state.brand.daemon_name.clone(),
                version: state.version.clone(),
                pid: std::process::id(),
                uptime_ms: state.uptime_ms(),
            };
            serialize_ok(req.id, result)
        }
        "system.shutdown" => {
            let shutdown_tx = state.shutdown_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = shutdown_tx.send(true);
            });
            serialize_ok(
                req.id,
                SystemShutdownResult {
                    shutting_down: true,
                },
            )
        }
        _ => JsonRpcResponse::err(
            req.id,
            ErrorCode::MethodNotFound,
            format!("method not found: {}", req.method),
            None,
        ),
    };

    (StatusCode::OK, Json(response)).into_response()
}

fn serialize_ok<T: serde::Serialize>(id: Value, payload: T) -> JsonRpcResponse {
    match serde_json::to_value(payload) {
        Ok(value) => JsonRpcResponse::ok(id, value),
        Err(err) => JsonRpcResponse::err(
            id,
            ErrorCode::InternalError,
            format!("failed to serialize response: {err}"),
            None,
        ),
    }
}

#[derive(Debug, Deserialize)]
struct WsQuery {
    token: Option<String>,
    #[serde(rename = "last_seq_id")]
    _last_seq_id: Option<u64>,
}

async fn handle_ws(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    query: Result<Query<WsQuery>, axum::extract::rejection::QueryRejection>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(origin_val) = headers.get(header::ORIGIN) {
        let allowed = origin_val.to_str().is_ok_and(is_allowed_origin);
        if !allowed {
            return StatusCode::FORBIDDEN.into_response();
        }
    }

    let query_token = query.as_ref().ok().and_then(|q| q.0.token.as_deref());
    let candidate = auth::extract_bearer_token(&headers).or(query_token);
    if !auth::verify_token(&state.token, candidate) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    if query.is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }

    ws.on_upgrade(move |socket| handle_ws_connection(socket, state))
}

async fn handle_ws_connection(mut socket: WebSocket, state: Arc<AppState>) {
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    if *shutdown_rx.borrow() {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    let connected_seq = state.next_seq_id();
    let connected = WsServerEnvelope {
        seq_id: connected_seq,
        timestamp_ms: unix_time_ms(),
        event: DaemonEvent::Connected {
            server_version: state.version.clone(),
            current_seq_id: connected_seq,
        },
    };
    if send_envelope(&mut socket, &connected).await.is_err() {
        return;
    }

    let interval_duration = state.heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL);
    let mut interval = tokio::time::interval(interval_duration);
    interval.tick().await;

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let seq = state.next_seq_id();
                let hb = WsServerEnvelope {
                    seq_id: seq,
                    timestamp_ms: unix_time_ms(),
                    event: DaemonEvent::Heartbeat {
                        uptime_ms: state.uptime_ms(),
                    },
                };
                if send_envelope(&mut socket, &hb).await.is_err() {
                    break;
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    }
}

async fn send_envelope(socket: &mut WebSocket, env: &WsServerEnvelope) -> Result<(), ()> {
    let text = serde_json::to_string(env).map_err(|_| ())?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
