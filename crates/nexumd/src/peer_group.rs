#![forbid(unsafe_code)]
//! `v1.6` デスクトップ PC グループ接続（Peer Group）エンジン。
//!
//! - T3Connect スタイルの 1-Hop Hub メッシュ（Owner = Hub / Member = Outbound WS クライアント）
//! - 専用ピアルート 3 種（`GET /api/peer/health`, `POST /api/peer/join`, `GET /ws/peer`）を
//!   メインルーターおよび任意の LAN 専用リスナー（`0.0.0.0:<lan_port>`）の両方へマウント
//! - 招待コードは 60 秒有効・単回使用・SHA-256 定数時間比較、参加後トークンは OS キーリング（`SecretStore`）のみへ保存
//! - 双方向 WS トンネル経由のリアルタイム同期（`Snapshot` / `MembersSync` / `LocalEvent`）および
//!   厳格アローリスト + ループ防止付き透過 Peer RPC リレー

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message as AxumWsMessage, WebSocket, WebSocketUpgrade,
};
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL_NO_PAD;
use futures_util::{SinkExt, StreamExt};
use nexum_contracts::{
    AttentionItem, DaemonEvent, DriverDescriptor, ErrorCode, ExecutionTarget, JsonRpcError,
    LocalPeerInfo, NormalizedAgentEvent, PEER_ID_PREFIX, PEER_SCRATCH_WORKSPACE_SENTINEL,
    PeerAttentionRecord, PeerGroupCreateInviteParams, PeerGroupCreateInviteResult,
    PeerGroupCreateParams, PeerGroupJoinParams, PeerGroupLeaveResult, PeerGroupRecord,
    PeerGroupRevokeMemberParams, PeerGroupRole, PeerGroupStatusResult,
    PeerGroupUpdateSettingsParams, PeerMemberStatus, PeerMemberSummary, PeerSessionRecord,
    PeerWorkspaceRecord, ProviderConnectionView, SessionEventsResult, SessionListResult,
    SessionSummary, WorkspaceListResult, WorkspaceRecord, format_peer_scoped_id, is_valid_peer_id,
    parse_peer_scoped_id, rpc_methods,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::secrets::SecretString;
use nexum_storage::{StoredLocalPeerIdentity, StoredPeerGroup, StoredPeerGroupMember};
use qrcode::QrCode;
use qrcode::render::svg;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, RwLock, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::HeaderName;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as TungsteniteError, Message as ClientWsMessage};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::{Host, Url};

use crate::provider_connections::redact_view_for_peer;
use crate::rpc::RpcError;
use crate::{AppState, auth, events::EventBus};

/// ピア WS トンネルの最大メッセージ/フレームサイズ（4 MiB）。
const MAX_PEER_WS_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// ピア WS キープアライブ ping 間隔。
const PEER_WS_PING_INTERVAL: Duration = Duration::from_secs(20);
/// ピア WS 受信アクティビティ無通信タイムアウト（半開ブラックホール TCP 検知用）。
const PEER_WS_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// ピア WS 単一フレーム送信タイムアウト。
const PEER_WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Member 側アウトバウンド WS 接続タイムアウト（複数候補時）。
const PEER_WS_CONNECT_TIMEOUT_MULTI: Duration = Duration::from_millis(3500);
/// Member 側アウトバウンド WS 接続タイムアウト（単一候補時）。
const PEER_WS_CONNECT_TIMEOUT_SINGLE: Duration = Duration::from_secs(10);
/// WS 接続時の個別 `SocketAddr` TCP 接続タイムアウト。
const PEER_WS_TCP_ADDR_TIMEOUT: Duration = Duration::from_secs(3);
/// `rpc_join` 複数候補時の `GET /api/peer/health` プリフライトタイムアウト。
const PEER_HEALTH_PREFLIGHT_TIMEOUT: Duration = Duration::from_millis(2500);
/// Owner 側ローカルエンドポイント変化監視間隔。
const LOCAL_ENDPOINT_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// ピア本人性確認チャレンジ要求ヘッダ（16..=64 文字 ASCII 16 進ノンス）。
const PEER_CHALLENGE_HEADER_NAME: &str = "x-nexum-peer-challenge";
/// ピア本人性確認・正当 401 失効証明応答ヘッダ。
const PEER_PROOF_HEADER_NAME: &str = "x-nexum-peer-proof";
/// 保持・同期する候補 URL の最大件数。
const MAX_CANDIDATE_URLS: usize = 16;
/// 招待 URI へ埋め込む候補 URL の最大件数。
const MAX_INVITE_URI_URLS: usize = 8;
/// ピア RPC 転送タイムアウト。
const PEER_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// 同時進行中のピア RPC 上限。
const MAX_IN_FLIGHT_PEER_RPCS: usize = 256;
/// 受信ピア RPC の同時実行タスク上限（DoS 防御）。
const MAX_CONCURRENT_INCOMING_PEER_RPCS: usize = 48;
/// ピア WS 送信キュー容量。
const PEER_WS_TX_CAPACITY: usize = 256;
/// `POST /api/peer/join` のリクエストボディ上限（64 KiB）。
const MAX_PEER_JOIN_BODY_BYTES: usize = 64 * 1024;
/// `POST /api/peer/join` の応答ボディ上限（256 KiB、悪意あるコーディネーター OOM 防御）。
const MAX_PEER_JOIN_RESPONSE_BYTES: usize = 256 * 1024;
/// `POST /api/peer/join` 応答で許容するメンバー一覧件数上限。
const MAX_JOIN_RESPONSE_MEMBERS: usize = 256;
/// 1 ピアあたりのキャッシュ件数上限（メモリ肥大 DoS 防御）。
const MAX_CACHED_PEER_WORKSPACES: usize = 512;
const MAX_CACHED_PEER_SESSIONS: usize = 2048;
const MAX_CACHED_PEER_ATTENTIONS: usize = 2048;
const MAX_CACHED_PEER_PROVIDERS: usize = 64;
const MAX_CACHED_PEER_MODELS_PER_PROVIDER: usize = 256;
/// `touch_peer_group_member_last_seen` の SQLite 書込スロットル間隔（20 秒）。
const LAST_SEEN_TOUCH_INTERVAL_MS: u64 = 20_000;
/// `POST /api/peer/join` の IP 別レート制限（60 秒あたり最大 10 回）。
const PEER_JOIN_RATE_LIMIT_MAX_ATTEMPTS: u32 = 10;
const PEER_JOIN_RATE_LIMIT_WINDOW_MS: u64 = 60_000;
const RATE_LIMIT_MAX_TRACKED_CLIENTS: usize = 4096;
const RATE_LIMIT_MAX_KEY_BYTES: usize = 128;

/// 招待コードの既定・最小・最大 TTL（秒）。
const DEFAULT_INVITE_TTL_SECS: u32 = 60;
const MIN_INVITE_TTL_SECS: u32 = 15;
const MAX_INVITE_TTL_SECS: u32 = 300;

/// メンバー失効時の WebSocket クローズコード・理由。
pub const WS_CLOSE_CODE_PEER_REVOKED: u16 = 4401;
pub const WS_CLOSE_REASON_PEER_REVOKED: &str = "peer_revoked";

/// `peer_group.join` 後に初回接続・スナップショット同期を待機する最大時間。
const JOIN_INITIAL_CONNECT_WAIT: Duration = Duration::from_secs(3);

/// 表示名・グループ名の最大文字数。
const MAX_LABEL_CHARS: usize = 80;

/// 招待 URI スキーム。
const INVITE_URI_PREFIX: &str = "nexum-group://";
const INVITE_URI_LEGACY_PREFIX: &str = "nexum-peer://";

/// ピア WS トンネル上で送受信する内部フレーム。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PeerWireFrame {
    Snapshot {
        peer_id: String,
        peer_name: String,
        #[serde(default)]
        workspaces: Vec<WorkspaceRecord>,
        #[serde(default)]
        sessions: Vec<SessionSummary>,
        #[serde(default)]
        drivers: Vec<DriverDescriptor>,
        #[serde(default)]
        attentions: Vec<AttentionItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_connections: Option<Vec<ProviderConnectionView>>,
    },
    MembersSync {
        group: PeerGroupRecord,
        #[serde(default)]
        members: Vec<PeerMemberSummary>,
    },
    LocalEvent {
        peer_id: String,
        peer_name: String,
        event: PeerForwardEvent,
    },
    RpcRequest {
        request_id: String,
        from_peer_id: String,
        target_peer_id: String,
        method: String,
        params: Value,
    },
    RpcResponse {
        request_id: String,
        from_peer_id: String,
        target_peer_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<JsonRpcError>,
    },
}

/// ピア WS トンネルでリアルタイム転送するローカルイベント差分。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event_kind", rename_all = "snake_case")]
pub(crate) enum PeerForwardEvent {
    SessionUpdated {
        session: Box<SessionSummary>,
    },
    SessionDeleted {
        session_id: String,
    },
    AgentEvent {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_id: Option<u64>,
        event: NormalizedAgentEvent,
    },
    AttentionUpdated {
        item: Box<AttentionItem>,
    },
    WorkspacesChanged,
}

#[derive(Debug, Clone)]
struct CachedPeerSnapshot {
    peer_id: String,
    peer_name: String,
    workspaces: Vec<WorkspaceRecord>,
    sessions: Vec<SessionSummary>,
    drivers: Vec<DriverDescriptor>,
    attentions: Vec<AttentionItem>,
    provider_connections: Option<Vec<ProviderConnectionView>>,
}

/// 受信したピアプロバイダー接続一覧へ秘匿と DoS 上限切り詰めを適用する。
fn sanitize_peer_provider_connections(
    providers: Option<Vec<ProviderConnectionView>>,
) -> Option<Vec<ProviderConnectionView>> {
    providers.map(|mut list| {
        if list.len() > MAX_CACHED_PEER_PROVIDERS {
            list.truncate(MAX_CACHED_PEER_PROVIDERS);
        }
        for view in &mut list {
            redact_view_for_peer(view);
            if view.available_models.len() > MAX_CACHED_PEER_MODELS_PER_PROVIDER {
                view.available_models
                    .truncate(MAX_CACHED_PEER_MODELS_PER_PROVIDER);
            }
        }
        list
    })
}

struct ActiveInvite {
    group_id: String,
    code_sha256: String,
    granted_role: PeerGroupRole,
    expires_at_ms: u64,
}

struct HubPeerConnection {
    conn_id: u64,
    role: PeerGroupRole,
    client_only: bool,
    tx: mpsc::Sender<PeerWireFrame>,
    resync_pending: Arc<AtomicBool>,
    resync_notify: Arc<Notify>,
    revoke_tx: watch::Sender<bool>,
    cancel: CancellationToken,
}

struct OutboundHubChannel {
    conn_gen: u64,
    tx: mpsc::Sender<PeerWireFrame>,
    resync_pending: Arc<AtomicBool>,
    resync_notify: Arc<Notify>,
}

struct PendingRpcEntry {
    target_peer_id: String,
    tx: oneshot::Sender<Result<Value, JsonRpcError>>,
}

struct RelayedRpcEntry {
    origin_peer_id: String,
    origin_role: PeerGroupRole,
    origin_request_id: String,
    target_peer_id: String,
    method: String,
    created_at_ms: u64,
}

struct LanListenerHandle {
    listen_port: u16,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

struct MemberClientHandle {
    group_id: String,
    cancel: CancellationToken,
    reconnect_notify: Arc<Notify>,
    task: JoinHandle<()>,
}

/// IP 別スライディングウィンドウレート制限。
struct PeerJoinRateLimiter {
    max_attempts: u32,
    window_ms: u64,
    buckets: StdMutex<HashMap<String, VecDeque<u64>>>,
}

impl PeerJoinRateLimiter {
    fn new(max_attempts: u32, window_ms: u64) -> Self {
        Self {
            max_attempts,
            window_ms,
            buckets: StdMutex::new(HashMap::new()),
        }
    }

    fn check_and_record(&self, raw_key: &str, now_ms: u64) -> Result<(), u64> {
        let key: String = raw_key
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(RATE_LIMIT_MAX_KEY_BYTES)
            .collect();
        let key = if key.is_empty() {
            "unknown".to_owned()
        } else {
            key
        };

        let mut guard = match self.buckets.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let cutoff = now_ms.saturating_sub(self.window_ms);
        if guard.len() >= RATE_LIMIT_MAX_TRACKED_CLIENTS && !guard.contains_key(&key) {
            guard.retain(|_, queue| {
                while queue.front().is_some_and(|&ts| ts <= cutoff) {
                    queue.pop_front();
                }
                !queue.is_empty()
            });
            if guard.len() >= RATE_LIMIT_MAX_TRACKED_CLIENTS
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied().unwrap_or(0))
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }

        let queue = guard.entry(key).or_default();
        while queue.front().is_some_and(|&ts| ts <= cutoff) {
            queue.pop_front();
        }
        if queue.len() >= usize::try_from(self.max_attempts).unwrap_or(usize::MAX) {
            let oldest = queue.front().copied().unwrap_or(now_ms);
            let retry_after_ms = oldest.saturating_add(self.window_ms).saturating_sub(now_ms);
            return Err(retry_after_ms.max(1));
        }
        queue.push_back(now_ms);
        Ok(())
    }
}

/// ピアグループ管理エンジン（`AppState` 共有）。
pub struct PeerGroupManager {
    local_identity: RwLock<StoredLocalPeerIdentity>,
    active_invite: StdMutex<Option<ActiveInvite>>,
    join_rate_limiter: PeerJoinRateLimiter,
    hub_connections: RwLock<HashMap<String, HubPeerConnection>>,
    next_conn_id: StdMutex<u64>,
    outbound_tx: RwLock<Option<OutboundHubChannel>>,
    member_connection_status: RwLock<PeerMemberStatus>,
    member_candidate_urls: RwLock<Vec<String>>,
    synced_members: RwLock<Vec<PeerMemberSummary>>,
    remote_snapshots: RwLock<BTreeMap<String, CachedPeerSnapshot>>,
    pending_rpcs: tokio::sync::Mutex<HashMap<String, PendingRpcEntry>>,
    relayed_rpcs: tokio::sync::Mutex<HashMap<String, RelayedRpcEntry>>,
    incoming_rpc_semaphore: Arc<tokio::sync::Semaphore>,
    lifecycle_lock: tokio::sync::Mutex<()>,
    last_seen_touched_ms: StdMutex<HashMap<String, u64>>,
    lan_listener: tokio::sync::Mutex<Option<LanListenerHandle>>,
    member_client: tokio::sync::Mutex<Option<MemberClientHandle>>,
    event_forwarder_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    provider_probe_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    provider_sync_notify: Arc<Notify>,
    shutdown_cancel: CancellationToken,
    connected_notify: Arc<Notify>,
    allow_non_loopback_lan: bool,
}

impl PeerGroupManager {
    /// ローカルピア識別子を SQLite から復元（初回は原子的生成）して初期化する。
    pub async fn initialize(storage: &nexum_storage::SqliteStorage) -> Result<Self, String> {
        let default_peer_id = new_id("peer");
        let default_name = default_local_display_name();
        let identity = storage
            .get_or_init_local_peer_identity(&default_peer_id, &default_name, unix_time_ms())
            .await
            .map_err(|err| format!("failed to initialize local peer identity: {err}"))?;

        Ok(Self {
            local_identity: RwLock::new(identity),
            active_invite: StdMutex::new(None),
            join_rate_limiter: PeerJoinRateLimiter::new(
                PEER_JOIN_RATE_LIMIT_MAX_ATTEMPTS,
                PEER_JOIN_RATE_LIMIT_WINDOW_MS,
            ),
            hub_connections: RwLock::new(HashMap::new()),
            next_conn_id: StdMutex::new(1),
            outbound_tx: RwLock::new(None),
            member_connection_status: RwLock::new(PeerMemberStatus::Offline),
            member_candidate_urls: RwLock::new(Vec::new()),
            synced_members: RwLock::new(Vec::new()),
            remote_snapshots: RwLock::new(BTreeMap::new()),
            pending_rpcs: tokio::sync::Mutex::new(HashMap::new()),
            relayed_rpcs: tokio::sync::Mutex::new(HashMap::new()),
            incoming_rpc_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_INCOMING_PEER_RPCS,
            )),
            lifecycle_lock: tokio::sync::Mutex::new(()),
            last_seen_touched_ms: StdMutex::new(HashMap::new()),
            lan_listener: tokio::sync::Mutex::new(None),
            member_client: tokio::sync::Mutex::new(None),
            event_forwarder_task: tokio::sync::Mutex::new(None),
            provider_probe_task: tokio::sync::Mutex::new(None),
            provider_sync_notify: Arc::new(Notify::new()),
            shutdown_cancel: CancellationToken::new(),
            connected_notify: Arc::new(Notify::new()),
            allow_non_loopback_lan: false,
        })
    }

    /// LAN ピアリスナーの非ループバックバインドおよびローカル到達可能 URL 自動検出の許可を設定する。
    pub fn with_allow_non_loopback_lan(mut self, allow: bool) -> Self {
        self.allow_non_loopback_lan = allow;
        self
    }

    /// 起動時の永続グループ復元・LAN リスナー/アウトバウンド WS クライアント・EventBus 転送タスクを起動する。
    pub async fn start_background(self: &Arc<Self>, state: Arc<AppState>) {
        // 1. 永続化済みアクティブグループがあれば先に復元し、初期ポート・広告 URL を確定する。
        let mut initial_advertised_urls: Vec<String> = Vec::new();
        match state.storage.get_active_peer_group().await {
            Ok(Some(mut group)) => match group.role {
                PeerGroupRole::Owner => {
                    if group.lan_enabled {
                        match self
                            .start_lan_listener(Arc::clone(&state), group.lan_port)
                            .await
                        {
                            Ok(actual_port) => {
                                if group.lan_port != Some(actual_port) {
                                    group.lan_port = Some(actual_port);
                                    group.updated_at_ms = unix_time_ms();
                                    let _ = state.storage.save_peer_group(&group).await;
                                }
                            }
                            Err((Some(ErrorKind::AddrInUse), err)) if group.lan_port.is_some() => {
                                warn!(
                                    port = ?group.lan_port,
                                    "persisted peer LAN port is in use ({err}); falling back to ephemeral port"
                                );
                                match self.start_lan_listener(Arc::clone(&state), None).await {
                                    Ok(actual_port) => {
                                        group.lan_port = Some(actual_port);
                                        group.updated_at_ms = unix_time_ms();
                                        let _ = state.storage.save_peer_group(&group).await;
                                    }
                                    Err((_, fallback_err)) => {
                                        warn!(
                                            "failed to restore peer LAN listener on fallback port: {fallback_err}"
                                        );
                                    }
                                }
                            }
                            Err((_, err)) => {
                                warn!("failed to restore peer LAN listener on startup: {err}");
                            }
                        }
                    }
                    initial_advertised_urls = self.owner_advertised_candidate_urls(&group).await;
                }
                PeerGroupRole::Member => {
                    let candidates = merge_candidate_urls(
                        std::slice::from_ref(&group.coordinator_url),
                        &group.candidate_urls,
                        MAX_CANDIDATE_URLS,
                    );
                    *self.member_candidate_urls.write().await = candidates;

                    // OS Keychain 承認ダイアログでデーモン起動 (/health / daemon.json) をブロックしないよう、
                    // Member トークン読込とアウトバウンド WS クライアント起動を背景タスクへ分離する。
                    let manager = Arc::clone(self);
                    let state_for_member = Arc::clone(&state);
                    let expected_group_id = group.group_id.clone();
                    tokio::spawn(async move {
                        let key = peer_token_secret_key(&expected_group_id);
                        let secret_store = Arc::clone(&state_for_member.secret_store);
                        let token_res = tokio::task::spawn_blocking(move || {
                            secret_store.get_provider_key(&key)
                        })
                        .await;
                        let secret = match token_res {
                            Ok(Ok(Some(secret))) if !secret.is_empty() => secret,
                            Ok(Ok(_)) => {
                                warn!(
                                    group_id = %expected_group_id,
                                    "persisted member peer group has no token in secret store"
                                );
                                return;
                            }
                            Ok(Err(err)) => {
                                warn!(
                                    group_id = %expected_group_id,
                                    "failed to read peer token from secret store: {err}"
                                );
                                return;
                            }
                            Err(err) => {
                                warn!(
                                    group_id = %expected_group_id,
                                    "peer token secret store task join failed: {err}"
                                );
                                return;
                            }
                        };

                        let _lifecycle = manager.lifecycle_lock.lock().await;
                        if manager.shutdown_cancel.is_cancelled() {
                            return;
                        }
                        if manager.member_client.lock().await.is_some() {
                            return;
                        }
                        let Ok(Some(current_group)) =
                            state_for_member.storage.get_active_peer_group().await
                        else {
                            return;
                        };
                        if current_group.role != PeerGroupRole::Member
                            || current_group.group_id != expected_group_id
                        {
                            return;
                        }
                        let latest_candidates = merge_candidate_urls(
                            std::slice::from_ref(&current_group.coordinator_url),
                            &current_group.candidate_urls,
                            MAX_CANDIDATE_URLS,
                        );
                        *manager.member_candidate_urls.write().await = latest_candidates;
                        manager
                            .start_member_client(state_for_member, expected_group_id, secret)
                            .await;
                    });
                }
                PeerGroupRole::Viewer => {}
            },
            Ok(None) => {}
            Err(err) => {
                warn!("failed to load active peer group on startup: {err}");
            }
        }

        // 2. ローカル EventBus -> ピア WS トンネル転送タスク + Owner ローカル IP 変化監視を起動する。
        let forwarder_state = Arc::clone(&state);
        let cancel = self.shutdown_cancel.clone();
        let mut rx = state.events.subscribe();
        let handle = tokio::spawn(async move {
            let mut endpoint_poll = tokio::time::interval(LOCAL_ENDPOINT_POLL_INTERVAL);
            endpoint_poll.tick().await;
            let mut last_advertised_urls: Vec<String> = initial_advertised_urls;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = endpoint_poll.tick() => {
                        if let Ok(Some(group)) = forwarder_state.storage.get_active_peer_group().await
                            && group.role == PeerGroupRole::Owner
                        {
                            let advertised = forwarder_state
                                .peer_group
                                .owner_advertised_candidate_urls(&group)
                                .await;
                            let changed = if last_advertised_urls.is_empty() {
                                !forwarder_state.peer_group.hub_connections.read().await.is_empty()
                            } else {
                                advertised != last_advertised_urls
                            };
                            if changed {
                                forwarder_state
                                    .peer_group
                                    .broadcast_members_sync_with_candidates(
                                        &forwarder_state,
                                        Some(&advertised),
                                    )
                                    .await;
                                forwarder_state
                                    .peer_group
                                    .emit_peer_group_changed(&forwarder_state)
                                    .await;
                            }
                            last_advertised_urls = advertised;
                        } else {
                            last_advertised_urls.clear();
                        }
                    }
                    recv = rx.recv() => {
                        match recv {
                            Ok(envelope) => {
                                forwarder_state
                                    .peer_group
                                    .handle_local_bus_event(
                                        &forwarder_state,
                                        envelope.seq_id,
                                        envelope.event,
                                    )
                                    .await;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                forwarder_state
                                    .peer_group
                                    .broadcast_local_snapshot(&forwarder_state)
                                    .await;
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
        *self.event_forwarder_task.lock().await = Some(handle);

        // 3. プロバイダー接続キャッシュの単一フライト背景プローブ・ピア配信タスクを起動する。
        let probe_state = Arc::clone(&state);
        let probe_cancel = self.shutdown_cancel.clone();
        let probe_notify = Arc::clone(&self.provider_sync_notify);
        let probe_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = probe_cancel.cancelled() => break,
                    _ = probe_notify.notified() => {
                        if probe_cancel.is_cancelled() {
                            break;
                        }
                        let Ok(Some(group)) = probe_state.storage.get_active_peer_group().await else {
                            continue;
                        };
                        let _ = probe_state.provider_connections.list_connections().await;
                        if probe_cancel.is_cancelled() {
                            break;
                        }
                        probe_state
                            .peer_group
                            .broadcast_local_snapshot(&probe_state)
                            .await;
                        if group.role == PeerGroupRole::Owner {
                            probe_state
                                .peer_group
                                .emit_peer_group_changed(&probe_state)
                                .await;
                        }
                    }
                }
            }
        });
        *self.provider_probe_task.lock().await = Some(probe_handle);

        if matches!(state.storage.get_active_peer_group().await, Ok(Some(_)))
            && state
                .provider_connections
                .peek_cached_for_peer()
                .await
                .is_none()
        {
            self.provider_sync_notify.notify_one();
        }
    }

    /// デーモン終了時のグレースフル停止。
    pub async fn shutdown(&self) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.shutdown_cancel.cancel();
        self.stop_member_client().await;
        self.disconnect_all_hub_peers().await;
        self.stop_lan_listener().await;
        self.fail_all_pending_rpcs("daemon shutting down").await;

        let forwarder = self.event_forwarder_task.lock().await.take();
        if let Some(handle) = forwarder {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let probe_task = self.provider_probe_task.lock().await.take();
        if let Some(handle) = probe_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
    }

    /// 現在の自端末 `peer_id` を返す。
    pub async fn local_peer_id(&self) -> String {
        self.local_identity.read().await.peer_id.clone()
    }

    /// 現在の自端末 `LocalPeerInfo` を組み立てる。
    pub async fn local_peer_info(
        &self,
        state: &AppState,
        group: Option<&StoredPeerGroup>,
    ) -> LocalPeerInfo {
        let identity = self.local_identity.read().await.clone();
        let lan_guard = self.lan_listener.lock().await;
        let (lan_listener_active, lan_listen_port) = match lan_guard.as_ref() {
            Some(handle) => (true, Some(handle.listen_port)),
            None => (false, None),
        };
        drop(lan_guard);

        let port_hint = lan_listen_port
            .or_else(|| group.and_then(|g| g.lan_port).filter(|&p| p > 0))
            .unwrap_or(state.bound_port);

        let detected_lan_urls = if self.allow_non_loopback_lan {
            detect_local_reachable_urls(port_hint).await
        } else {
            Vec::new()
        };

        LocalPeerInfo {
            peer_id: identity.peer_id,
            display_name: identity.display_name,
            detected_lan_urls,
            lan_listener_active,
            lan_listen_port,
        }
    }

    fn owner_advertised_candidate_urls_from_detected(
        group: &StoredPeerGroup,
        detected_lan_urls: &[String],
    ) -> Vec<String> {
        let mut urls = build_advertised_candidate_urls(
            group.public_url.as_deref(),
            &group.candidate_urls,
            detected_lan_urls,
            MAX_CANDIDATE_URLS,
        );
        if urls.is_empty() {
            urls.push(group.coordinator_url.clone());
        }
        urls
    }

    /// 既に取得済みの `LocalPeerInfo` から Owner 広告候補 URL 一覧を構築する。
    fn owner_advertised_candidate_urls_from_local_info(
        group: &StoredPeerGroup,
        local_info: &LocalPeerInfo,
    ) -> Vec<String> {
        let detected = if local_info.lan_listener_active {
            local_info.detected_lan_urls.as_slice()
        } else {
            &[]
        };
        Self::owner_advertised_candidate_urls_from_detected(group, detected)
    }

    /// Owner が招待・`MembersSync`・状態応答で広告する優先度順の候補 URL 一覧を構築する。
    async fn owner_advertised_candidate_urls(&self, group: &StoredPeerGroup) -> Vec<String> {
        let lan_listen_port = self
            .lan_listener
            .lock()
            .await
            .as_ref()
            .map(|handle| handle.listen_port);
        let detected_lan_urls = match lan_listen_port {
            Some(port) if self.allow_non_loopback_lan => detect_local_reachable_urls(port).await,
            _ => Vec::new(),
        };
        Self::owner_advertised_candidate_urls_from_detected(group, &detected_lan_urls)
    }

    /// 現在のグループ状態全体（`PeerGroupStatusResult`）を構築する。
    pub(crate) async fn build_status(
        &self,
        state: &AppState,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        let group = state.storage.get_active_peer_group().await?;
        let local_peer = self.local_peer_info(state, group.as_ref()).await;
        let Some(stored_group) = group else {
            return Ok(PeerGroupStatusResult {
                local_peer,
                group: None,
                members: Vec::new(),
                peer_workspaces: Vec::new(),
                peer_sessions: Vec::new(),
                peer_attentions: Vec::new(),
                peer_provider_connections: None,
            });
        };

        let members = self.build_members_list(state, &stored_group).await?;
        let revoked_peer_ids: BTreeSet<&str> = members
            .iter()
            .filter(|m| !m.is_self && m.status == PeerMemberStatus::Revoked)
            .map(|m| m.peer_id.as_str())
            .collect();
        let (peer_workspaces, peer_sessions, peer_attentions) = self
            .collect_scoped_remote_records(&local_peer.peer_id, &revoked_peer_ids)
            .await;
        let online_remote_ids: BTreeSet<&str> = members
            .iter()
            .filter(|m| !m.is_self && m.status == PeerMemberStatus::Online)
            .map(|m| m.peer_id.as_str())
            .collect();
        let peer_provider_connections = {
            let snapshots = self.remote_snapshots.read().await;
            let mut map = BTreeMap::new();
            for (peer_id, snap) in snapshots.iter() {
                if peer_id == &local_peer.peer_id || !online_remote_ids.contains(peer_id.as_str()) {
                    continue;
                }
                if let Some(providers) = &snap.provider_connections {
                    map.insert(peer_id.clone(), providers.clone());
                }
            }
            if map.is_empty() { None } else { Some(map) }
        };

        let mut group_record = stored_group.to_contract_record();
        group_record.candidate_urls = match stored_group.role {
            PeerGroupRole::Owner => {
                Self::owner_advertised_candidate_urls_from_local_info(&stored_group, &local_peer)
            }
            PeerGroupRole::Member => merge_candidate_urls(
                std::slice::from_ref(&stored_group.coordinator_url),
                &stored_group.candidate_urls,
                MAX_CANDIDATE_URLS,
            ),
            PeerGroupRole::Viewer => Vec::new(),
        };

        Ok(PeerGroupStatusResult {
            local_peer,
            group: Some(group_record),
            members,
            peer_workspaces,
            peer_sessions,
            peer_attentions,
            peer_provider_connections,
        })
    }

    async fn build_members_list(
        &self,
        state: &AppState,
        group: &StoredPeerGroup,
    ) -> Result<Vec<PeerMemberSummary>, RpcError> {
        let local = self.local_identity.read().await.clone();
        let local_ws_count = state
            .storage
            .list_workspaces()
            .await
            .map(|v| u32::try_from(v.len()).unwrap_or(u32::MAX))
            .unwrap_or(0);
        let local_sess_count = state
            .storage
            .list_sessions(None)
            .await
            .map(|v| u32::try_from(v.len()).unwrap_or(u32::MAX))
            .unwrap_or(0);
        let local_drivers = state.drivers.list_descriptors().await;

        match group.role {
            PeerGroupRole::Owner => {
                let stored_members = state
                    .storage
                    .list_peer_group_members(&group.group_id, true)
                    .await?;
                let live_conns = self.hub_connections.read().await;
                let snapshots = self.remote_snapshots.read().await;

                let mut result = Vec::with_capacity(stored_members.len() + 1);
                result.push(PeerMemberSummary {
                    peer_id: local.peer_id.clone(),
                    display_name: local.display_name.clone(),
                    role: PeerGroupRole::Owner,
                    is_self: true,
                    status: PeerMemberStatus::Online,
                    last_seen_at_ms: Some(unix_time_ms()),
                    workspace_count: local_ws_count,
                    session_count: local_sess_count,
                    drivers: local_drivers,
                    client_only: false,
                });

                for m in stored_members {
                    if m.peer_id == local.peer_id {
                        continue;
                    }
                    let status = if m.revoked_at_ms.is_some() {
                        PeerMemberStatus::Revoked
                    } else if live_conns.contains_key(&m.peer_id) {
                        PeerMemberStatus::Online
                    } else {
                        PeerMemberStatus::Offline
                    };
                    let snap = snapshots.get(&m.peer_id);
                    let (workspace_count, session_count, drivers) = match snap {
                        Some(s) if status == PeerMemberStatus::Online => (
                            u32::try_from(s.workspaces.len()).unwrap_or(u32::MAX),
                            u32::try_from(s.sessions.len()).unwrap_or(u32::MAX),
                            s.drivers.clone(),
                        ),
                        _ => (0, 0, Vec::new()),
                    };
                    result.push(PeerMemberSummary {
                        peer_id: m.peer_id,
                        display_name: m.display_name,
                        role: m.role,
                        is_self: false,
                        status,
                        last_seen_at_ms: m.last_seen_at_ms,
                        workspace_count,
                        session_count,
                        drivers,
                        client_only: m.is_client_only || m.role == PeerGroupRole::Viewer,
                    });
                }
                Ok(result)
            }
            PeerGroupRole::Member => {
                let conn_status = *self.member_connection_status.read().await;
                let synced = self.synced_members.read().await.clone();
                if synced.is_empty() || conn_status == PeerMemberStatus::Revoked {
                    return Ok(vec![PeerMemberSummary {
                        peer_id: local.peer_id,
                        display_name: local.display_name,
                        role: PeerGroupRole::Member,
                        is_self: true,
                        status: conn_status,
                        last_seen_at_ms: Some(unix_time_ms()),
                        workspace_count: local_ws_count,
                        session_count: local_sess_count,
                        drivers: local_drivers,
                        client_only: false,
                    }]);
                }
                let mut list = Vec::with_capacity(synced.len());
                let mut found_self = false;
                for mut m in synced {
                    if m.peer_id == local.peer_id {
                        found_self = true;
                        m.is_self = true;
                        m.display_name = local.display_name.clone();
                        m.status = conn_status;
                        m.workspace_count = local_ws_count;
                        m.session_count = local_sess_count;
                        m.drivers = local_drivers.clone();
                    } else {
                        m.is_self = false;
                        if conn_status != PeerMemberStatus::Online
                            && m.status == PeerMemberStatus::Online
                        {
                            m.status = PeerMemberStatus::Offline;
                        }
                    }
                    list.push(m);
                }
                if !found_self {
                    list.push(PeerMemberSummary {
                        peer_id: local.peer_id,
                        display_name: local.display_name,
                        role: PeerGroupRole::Member,
                        is_self: true,
                        status: conn_status,
                        last_seen_at_ms: Some(unix_time_ms()),
                        workspace_count: local_ws_count,
                        session_count: local_sess_count,
                        drivers: local_drivers,
                        client_only: false,
                    });
                }
                Ok(list)
            }
            PeerGroupRole::Viewer => Ok(Vec::new()),
        }
    }

    async fn collect_scoped_remote_records(
        &self,
        local_peer_id: &str,
        revoked_peer_ids: &BTreeSet<&str>,
    ) -> (
        Vec<PeerWorkspaceRecord>,
        Vec<PeerSessionRecord>,
        Vec<PeerAttentionRecord>,
    ) {
        let snapshots = self.remote_snapshots.read().await;
        let mut workspaces = Vec::new();
        let mut sessions = Vec::new();
        let mut attentions = Vec::new();

        for (peer_id, snap) in snapshots.iter() {
            if peer_id == local_peer_id || revoked_peer_ids.contains(peer_id.as_str()) {
                continue;
            }
            for ws in &snap.workspaces {
                workspaces.push(PeerWorkspaceRecord {
                    peer_id: peer_id.clone(),
                    peer_name: snap.peer_name.clone(),
                    workspace: scope_workspace_record(peer_id, ws),
                });
            }
            for s in &snap.sessions {
                sessions.push(PeerSessionRecord {
                    peer_id: peer_id.clone(),
                    peer_name: snap.peer_name.clone(),
                    session: scope_session_summary(peer_id, s),
                });
            }
            for a in &snap.attentions {
                attentions.push(PeerAttentionRecord {
                    peer_id: peer_id.clone(),
                    peer_name: snap.peer_name.clone(),
                    item: scope_attention_item(peer_id, a),
                });
            }
        }

        (workspaces, sessions, attentions)
    }

    async fn emit_peer_group_changed(&self, state: &AppState) {
        if let Ok(status) = self.build_status(state).await {
            let _ = state
                .events
                .publish_daemon_event(
                    None,
                    DaemonEvent::PeerGroupChanged {
                        local_peer: status.local_peer,
                        group: status.group.map(Box::new),
                        members: status.members,
                    },
                )
                .await;
        }
    }

    async fn build_local_snapshot_frame(&self, state: &AppState) -> PeerWireFrame {
        let local = self.local_identity.read().await.clone();
        let workspaces = state.storage.list_workspaces().await.unwrap_or_default();
        let sessions = state.storage.list_sessions(None).await.unwrap_or_default();
        let drivers = state.drivers.list_descriptors().await;
        let attentions = state
            .storage
            .list_attention_items(None, None, None, 200)
            .await
            .unwrap_or_default();
        let provider_connections = state.provider_connections.peek_cached_for_peer().await;
        if provider_connections.is_none() {
            self.provider_sync_notify.notify_one();
        }

        PeerWireFrame::Snapshot {
            peer_id: local.peer_id,
            peer_name: local.display_name,
            workspaces,
            sessions,
            drivers,
            attentions,
            provider_connections,
        }
    }

    async fn broadcast_local_snapshot(&self, state: &AppState) {
        let Ok(Some(group)) = state.storage.get_active_peer_group().await else {
            return;
        };
        let frame = self.build_local_snapshot_frame(state).await;
        match group.role {
            PeerGroupRole::Owner => {
                self.broadcast_members_sync(state).await;
                self.broadcast_to_hub_peers(frame, None).await;
            }
            PeerGroupRole::Member => {
                self.send_to_hub(frame).await;
            }
            PeerGroupRole::Viewer => {}
        }
    }

    async fn broadcast_members_sync(&self, state: &AppState) {
        self.broadcast_members_sync_with_candidates(state, None)
            .await;
    }

    async fn broadcast_members_sync_with_candidates(
        &self,
        state: &AppState,
        precomputed_candidates: Option<&[String]>,
    ) {
        let Ok(Some(group)) = state.storage.get_active_peer_group().await else {
            return;
        };
        if group.role != PeerGroupRole::Owner {
            return;
        }
        let Ok(members) = self.build_members_list(state, &group).await else {
            return;
        };
        // 旧バージョン Member PC の PeerGroupRole デシリアライズ失敗を防ぎ、
        // 非 PC の閲覧専用端末を他ピアへ不要露出させないため Viewer エントリを除外する。
        let synced_members = filter_members_for_wire(members);
        let mut group_record = group.to_contract_record();
        group_record.candidate_urls = match precomputed_candidates {
            Some(urls) => urls.to_vec(),
            None => self.owner_advertised_candidate_urls(&group).await,
        };
        let frame = PeerWireFrame::MembersSync {
            group: group_record,
            members: synced_members,
        };
        self.broadcast_to_hub_peers(frame, None).await;
    }

    async fn broadcast_to_hub_peers(&self, frame: PeerWireFrame, exclude_peer_id: Option<&str>) {
        struct HubBroadcastTarget {
            peer_id: String,
            role: PeerGroupRole,
            tx: mpsc::Sender<PeerWireFrame>,
            resync_pending: Arc<AtomicBool>,
            resync_notify: Arc<Notify>,
        }

        let targets: Vec<HubBroadcastTarget> = {
            let guard = self.hub_connections.read().await;
            guard
                .iter()
                .filter(|(pid, _)| exclude_peer_id != Some(pid.as_str()))
                .map(|(pid, conn)| HubBroadcastTarget {
                    peer_id: pid.clone(),
                    role: conn.role,
                    tx: conn.tx.clone(),
                    resync_pending: Arc::clone(&conn.resync_pending),
                    resync_notify: Arc::clone(&conn.resync_notify),
                })
                .collect()
        };
        let mut viewer_frame: Option<Option<PeerWireFrame>> = None;
        for target in targets {
            let outbound = if target.role == PeerGroupRole::Viewer {
                viewer_frame
                    .get_or_insert_with(|| redact_frame_for_viewer(frame.clone()))
                    .clone()
            } else {
                Some(frame.clone())
            };
            let Some(f) = outbound else { continue };
            if matches!(
                target.tx.try_send(f),
                Err(mpsc::error::TrySendError::Full(_))
            ) {
                if !target.resync_pending.swap(true, Ordering::AcqRel) {
                    warn!(
                        peer_id = %target.peer_id,
                        "hub peer WS tx queue full; scheduling snapshot resync"
                    );
                }
                target.resync_notify.notify_one();
            }
        }
    }

    async fn send_to_hub(&self, frame: PeerWireFrame) -> bool {
        let target = self.outbound_tx.read().await.as_ref().map(|c| {
            (
                c.tx.clone(),
                Arc::clone(&c.resync_pending),
                Arc::clone(&c.resync_notify),
            )
        });
        let Some((tx, resync_pending, resync_notify)) = target else {
            return false;
        };
        match tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !resync_pending.swap(true, Ordering::AcqRel) {
                    warn!("member outbound WS tx queue full; scheduling snapshot resync");
                }
                resync_notify.notify_one();
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    async fn handle_local_bus_event(&self, state: &AppState, seq_id: u64, event: DaemonEvent) {
        let Ok(Some(group)) = state.storage.get_active_peer_group().await else {
            return;
        };

        // Peer* イベントは絶対に再転送しない（エコーループ防止）。
        match event {
            DaemonEvent::SessionUpdated { session } => {
                let local = self.local_identity.read().await.clone();
                let frame = PeerWireFrame::LocalEvent {
                    peer_id: local.peer_id,
                    peer_name: local.display_name,
                    event: PeerForwardEvent::SessionUpdated { session },
                };
                match group.role {
                    PeerGroupRole::Owner => self.broadcast_to_hub_peers(frame, None).await,
                    PeerGroupRole::Member => {
                        self.send_to_hub(frame).await;
                    }
                    PeerGroupRole::Viewer => {}
                }
            }
            DaemonEvent::SessionDeleted { session_id, .. } => {
                let local = self.local_identity.read().await.clone();
                let frame = PeerWireFrame::LocalEvent {
                    peer_id: local.peer_id,
                    peer_name: local.display_name,
                    event: PeerForwardEvent::SessionDeleted { session_id },
                };
                match group.role {
                    PeerGroupRole::Owner => self.broadcast_to_hub_peers(frame, None).await,
                    PeerGroupRole::Member => {
                        self.send_to_hub(frame).await;
                    }
                    PeerGroupRole::Viewer => {}
                }
            }
            DaemonEvent::AgentEvent { session_id, event } => {
                let local = self.local_identity.read().await.clone();
                let frame = PeerWireFrame::LocalEvent {
                    peer_id: local.peer_id,
                    peer_name: local.display_name,
                    event: PeerForwardEvent::AgentEvent {
                        session_id,
                        seq_id: Some(seq_id),
                        event,
                    },
                };
                match group.role {
                    PeerGroupRole::Owner => self.broadcast_to_hub_peers(frame, None).await,
                    PeerGroupRole::Member => {
                        self.send_to_hub(frame).await;
                    }
                    PeerGroupRole::Viewer => {}
                }
            }
            DaemonEvent::AttentionCreated { item } | DaemonEvent::AttentionUpdated { item } => {
                let local = self.local_identity.read().await.clone();
                let frame = PeerWireFrame::LocalEvent {
                    peer_id: local.peer_id,
                    peer_name: local.display_name,
                    event: PeerForwardEvent::AttentionUpdated { item },
                };
                match group.role {
                    PeerGroupRole::Owner => self.broadcast_to_hub_peers(frame, None).await,
                    PeerGroupRole::Member => {
                        self.send_to_hub(frame).await;
                    }
                    PeerGroupRole::Viewer => {}
                }
            }
            DaemonEvent::WorkspaceUpdated { .. } | DaemonEvent::WorkspaceDeleted { .. } => {
                self.broadcast_local_snapshot(state).await;
            }
            DaemonEvent::ProviderConnectionsChanged { .. } => {
                // event_forwarder_task をブロックしないよう背景プローブへ通知のみ送る。
                self.provider_sync_notify.notify_one();
            }
            _ => {}
        }
    }

    // =========================================================================
    // 1. ローカル管理 RPC ハンドラ（peer_group.* 8 メソッド）
    // =========================================================================

    pub(crate) async fn rpc_status(
        &self,
        state: &AppState,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        self.build_status(state).await
    }

    pub(crate) async fn rpc_create(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        params: PeerGroupCreateParams,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let group_name = validate_display_label(&params.name, "group name")?;
        let now = unix_time_ms();

        if let Some(display_name) = params.display_name.as_deref() {
            let sanitized = validate_display_label(display_name, "display_name")?;
            let updated = state
                .storage
                .update_local_peer_display_name(&sanitized, now)
                .await?;
            *self.local_identity.write().await = updated;
        }

        let public_url = match params
            .public_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(validate_peer_coordinator_url(raw)?),
            None => None,
        };

        let lan_enabled = params.enable_lan_listener.unwrap_or(true);
        let lan_port = params.lan_port.filter(|&p| p > 0);
        let previous_group = state.storage.get_active_peer_group().await?;

        // 既存グループがあれば安全な順序でクリーンアップする（Hub 接続切断 -> LAN リスナー停止）。
        self.stop_member_client().await;
        self.disconnect_all_hub_peers().await;
        self.stop_lan_listener().await;
        self.fail_all_pending_rpcs("switching peer group").await;

        // LAN リスナー有効時は bind 成功を確認してから SQLite を確定する（DB/ランタイム整合性）。
        let bound_lan = if lan_enabled {
            match bind_lan_listener(lan_port, self.allow_non_loopback_lan).await {
                Ok(bound) => Some(bound),
                Err((_, err)) => {
                    if let Some(ref prev) = previous_group
                        && prev.role == PeerGroupRole::Owner
                        && prev.lan_enabled
                    {
                        let _ = self
                            .start_lan_listener(Arc::clone(state), prev.lan_port)
                            .await;
                    }
                    return Err(RpcError::new(ErrorCode::InternalError, err));
                }
            }
        } else {
            None
        };

        self.remote_snapshots.write().await.clear();
        self.synced_members.write().await.clear();
        self.member_candidate_urls.write().await.clear();
        *self.member_connection_status.write().await = PeerMemberStatus::Offline;
        if let Ok(mut guard) = self.active_invite.lock() {
            *guard = None;
        }

        let persisted_lan_port = bound_lan.as_ref().map(|(_, _, port)| *port).or(lan_port);
        let group_id = new_id("pgrp");
        let coordinator_url = public_url
            .clone()
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", state.bound_port));

        let stored = StoredPeerGroup {
            group_id: group_id.clone(),
            name: group_name,
            role: PeerGroupRole::Owner,
            coordinator_url,
            candidate_urls: Vec::new(),
            public_url,
            lan_enabled,
            lan_port: persisted_lan_port,
            created_at_ms: now,
            updated_at_ms: now,
        };
        state.storage.save_peer_group(&stored).await?;

        if let Some(prev) = previous_group
            && prev.group_id != group_id
        {
            let old_key = peer_token_secret_key(&prev.group_id);
            let _ = state.secret_store.delete_provider_key(&old_key);
        }

        if let Some((v4_listener, v6_listener, actual_port)) = bound_lan {
            self.spawn_lan_listener(Arc::clone(state), v4_listener, v6_listener, actual_port)
                .await;
        }

        self.emit_peer_group_changed(state).await;
        self.build_status(state).await
    }

    pub(crate) async fn rpc_update_settings(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        params: PeerGroupUpdateSettingsParams,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let now = unix_time_ms();

        if let Some(display_name) = params.display_name.as_deref() {
            let sanitized = validate_display_label(display_name, "display_name")?;
            let updated = state
                .storage
                .update_local_peer_display_name(&sanitized, now)
                .await?;
            *self.local_identity.write().await = updated;
        }

        let mut group = state
            .storage
            .get_active_peer_group()
            .await?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no active peer group"))?;

        let prev_lan_enabled = group.lan_enabled;
        let prev_lan_port = group.lan_port;

        if let Some(name) = params.name.as_deref() {
            if group.role != PeerGroupRole::Owner {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group owner can rename group",
                ));
            }
            group.name = validate_display_label(name, "group name")?;
        }

        if params.clear_public_url == Some(true) {
            if group.role != PeerGroupRole::Owner {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group owner can update public_url",
                ));
            }
            group.public_url = None;
        } else if let Some(raw_url) = params.public_url.as_deref() {
            if group.role != PeerGroupRole::Owner {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group owner can update public_url",
                ));
            }
            let trimmed = raw_url.trim();
            group.public_url = if trimmed.is_empty() {
                None
            } else {
                Some(validate_peer_coordinator_url(trimmed)?)
            };
        }

        if let Some(lan_enabled) = params.enable_lan_listener {
            if group.role != PeerGroupRole::Owner {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group owner can toggle LAN listener",
                ));
            }
            group.lan_enabled = lan_enabled;
        }

        if params.clear_lan_port == Some(true) {
            if group.role != PeerGroupRole::Owner {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group owner can update lan_port",
                ));
            }
            group.lan_port = None;
        } else if let Some(port) = params.lan_port {
            if group.role != PeerGroupRole::Owner {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group owner can update lan_port",
                ));
            }
            group.lan_port = if port == 0 { None } else { Some(port) };
        }

        let mut member_endpoints_changed = false;

        if let Some(raw_coord) = params.coordinator_url.as_deref() {
            if group.role != PeerGroupRole::Member {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "only group member can update coordinator_url",
                ));
            }
            let validated = validate_peer_coordinator_url(raw_coord)?;
            if group.coordinator_url != validated {
                group.coordinator_url = validated.clone();
                member_endpoints_changed = true;
            }
            group.candidate_urls =
                merge_candidate_urls(&[validated], &group.candidate_urls, MAX_CANDIDATE_URLS);
        }

        if let Some(raw_candidates) = params.candidate_urls.as_ref() {
            let mut validated = Vec::with_capacity(raw_candidates.len());
            for raw in raw_candidates {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let normalized = validate_peer_coordinator_url(trimmed)?;
                if !validated.contains(&normalized) {
                    validated.push(normalized);
                }
                if validated.len() >= MAX_CANDIDATE_URLS {
                    break;
                }
            }
            match group.role {
                PeerGroupRole::Owner => {
                    group.candidate_urls = validated;
                }
                PeerGroupRole::Member => {
                    let merged = merge_candidate_urls(
                        std::slice::from_ref(&group.coordinator_url),
                        &validated,
                        MAX_CANDIDATE_URLS,
                    );
                    if group.candidate_urls != merged {
                        group.candidate_urls = merged;
                        member_endpoints_changed = true;
                    }
                }
                PeerGroupRole::Viewer => {}
            }
        }

        if group.role == PeerGroupRole::Owner {
            group.coordinator_url = group
                .public_url
                .clone()
                .unwrap_or_else(|| format!("http://127.0.0.1:{}", state.bound_port));
        }
        group.updated_at_ms = now;

        let lan_changed = group.role == PeerGroupRole::Owner
            && (prev_lan_enabled != group.lan_enabled || prev_lan_port != group.lan_port);
        let bound_lan = if lan_changed {
            self.stop_lan_listener().await;
            if group.lan_enabled {
                match bind_lan_listener(group.lan_port, self.allow_non_loopback_lan).await {
                    Ok(bound) => {
                        group.lan_port = Some(bound.2);
                        Some(bound)
                    }
                    Err((_, err)) => {
                        if prev_lan_enabled {
                            let _ = self
                                .start_lan_listener(Arc::clone(state), prev_lan_port)
                                .await;
                        }
                        return Err(RpcError::new(ErrorCode::InternalError, err));
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        // Member 接続先変更時は旧接続タスクによる SQLite 上書き競合を防ぐため、保存前に必ず停止する。
        let prev_member_candidates = if member_endpoints_changed {
            let prev = self.member_candidate_urls.read().await.clone();
            self.stop_member_client().await;
            Some(prev)
        } else {
            None
        };

        if let Err(err) = state.storage.save_peer_group(&group).await {
            if lan_changed && prev_lan_enabled {
                drop(bound_lan);
                let _ = self
                    .start_lan_listener(Arc::clone(state), prev_lan_port)
                    .await;
            }
            if let Some(prev_candidates) = prev_member_candidates {
                *self.member_candidate_urls.write().await = prev_candidates;
                let key = peer_token_secret_key(&group.group_id);
                if let Ok(Some(secret)) = state.secret_store.get_provider_key(&key)
                    && !secret.is_empty()
                {
                    self.start_member_client(Arc::clone(state), group.group_id.clone(), secret)
                        .await;
                }
            }
            return Err(err.into());
        }

        if let Some((v4_listener, v6_listener, actual_port)) = bound_lan {
            self.spawn_lan_listener(Arc::clone(state), v4_listener, v6_listener, actual_port)
                .await;
        }

        if group.role == PeerGroupRole::Owner {
            self.broadcast_members_sync(state).await;
            self.broadcast_local_snapshot(state).await;
        } else if member_endpoints_changed {
            let candidates = merge_candidate_urls(
                std::slice::from_ref(&group.coordinator_url),
                &group.candidate_urls,
                MAX_CANDIDATE_URLS,
            );
            *self.member_candidate_urls.write().await = candidates;
            let key = peer_token_secret_key(&group.group_id);
            if let Ok(Some(secret)) = state.secret_store.get_provider_key(&key)
                && !secret.is_empty()
            {
                self.start_member_client(Arc::clone(state), group.group_id.clone(), secret)
                    .await;
            }
        } else {
            self.broadcast_local_snapshot(state).await;
        }

        self.emit_peer_group_changed(state).await;
        self.build_status(state).await
    }

    pub(crate) async fn rpc_create_invite(
        &self,
        state: &AppState,
        params: PeerGroupCreateInviteParams,
    ) -> Result<PeerGroupCreateInviteResult, RpcError> {
        let group = state
            .storage
            .get_active_peer_group()
            .await?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no active peer group"))?;
        if group.role != PeerGroupRole::Owner {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "only group owner can create invite codes",
            ));
        }

        let granted_role = params.role.unwrap_or(PeerGroupRole::Member);
        if granted_role == PeerGroupRole::Owner {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "cannot create invite for owner role",
            ));
        }

        let ttl_secs = params
            .ttl_secs
            .unwrap_or(DEFAULT_INVITE_TTL_SECS)
            .clamp(MIN_INVITE_TTL_SECS, MAX_INVITE_TTL_SECS);
        let now = unix_time_ms();
        let expires_at_ms = now.saturating_add(u64::from(ttl_secs).saturating_mul(1_000));

        let invite_code =
            generate_random_hex_32().map_err(|err| RpcError::new(ErrorCode::InternalError, err))?;
        let code_sha256 = sha256_hex(invite_code.as_bytes());

        {
            let mut guard = match self.active_invite.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = Some(ActiveInvite {
                group_id: group.group_id.clone(),
                code_sha256,
                granted_role,
                expires_at_ms,
            });
        }

        let candidate_urls = self.owner_advertised_candidate_urls(&group).await;
        let join_url = if let Some(ref pub_url) = group.public_url {
            pub_url.clone()
        } else if let Some(first) = candidate_urls.first() {
            first.clone()
        } else {
            format!("http://127.0.0.1:{}", state.bound_port)
        };
        let invite_urls = merge_candidate_urls(
            std::slice::from_ref(&join_url),
            &candidate_urls,
            MAX_INVITE_URI_URLS,
        );

        let invite_uri = encode_invite_uri(&join_url, &invite_urls, &invite_code, &group.name)?;
        let qr = QrCode::new(invite_uri.as_bytes()).map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("QR code generation failed: {err}"),
            )
        })?;
        let qr_svg = qr
            .render::<svg::Color>()
            .min_dimensions(200, 200)
            .dark_color(svg::Color("#111827"))
            .light_color(svg::Color("#ffffff"))
            .build();

        Ok(PeerGroupCreateInviteResult {
            invite_code,
            invite_uri,
            join_url,
            candidate_urls,
            expires_at_ms,
            qr_svg,
            granted_role,
        })
    }

    pub(crate) async fn rpc_join(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        params: PeerGroupJoinParams,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let now = unix_time_ms();

        if let Some(display_name) = params.display_name.as_deref() {
            let sanitized = validate_display_label(display_name, "display_name")?;
            let updated = state
                .storage
                .update_local_peer_display_name(&sanitized, now)
                .await?;
            *self.local_identity.write().await = updated;
        }

        let (raw_urls, invite_code) = if let Some(uri) = params
            .invite_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let parsed = decode_invite_uri(uri)?;
            let mut urls = Vec::with_capacity(1 + parsed.urls.len());
            urls.push(parsed.u);
            urls.extend(parsed.urls);
            (urls, parsed.c)
        } else {
            let url = params
                .coordinator_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::InvalidParams,
                        "invite_uri or coordinator_url + invite_code is required",
                    )
                })?
                .to_owned();
            let code = params
                .invite_code
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "invite_code is required"))?
                .to_owned();
            (vec![url], code)
        };

        let mut initial_candidates = Vec::new();
        for (idx, raw) in raw_urls.iter().enumerate() {
            match validate_peer_coordinator_url(raw) {
                Ok(valid) => {
                    if !initial_candidates.contains(&valid) {
                        initial_candidates.push(valid);
                    }
                    if initial_candidates.len() >= MAX_CANDIDATE_URLS {
                        break;
                    }
                }
                Err(err) => {
                    if idx == 0 {
                        return Err(err);
                    }
                }
            }
        }
        if initial_candidates.is_empty() {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "no valid coordinator URL in invite",
            ));
        }

        // 単一・複数いずれの場合も invite_code 送信前にチャレンジ・レスポンスで正規 Owner の本人性を検証する。
        let invite_code_sha256 = sha256_hex(invite_code.as_bytes());
        let preflight =
            preflight_verify_invite_candidates(&initial_candidates, &invite_code_sha256).await;
        if preflight.verified.is_empty() {
            if preflight.saw_owner_without_matching_invite {
                return Err(RpcError::new(
                    ErrorCode::PeerInviteInvalid,
                    "invite code is invalid, expired, or already used",
                ));
            }
            return Err(RpcError::new(
                ErrorCode::PeerUnavailable,
                "failed to verify peer coordinator identity before sending invite code",
            ));
        }

        let local = self.local_identity.read().await.clone();
        // 失効済み（Revoked）状態から新しい招待で再参加する場合は、Hub 側の既存行上書き禁止と
        // 競合しないよう新しい peer_id を採番して参加し、成功時にのみローカル識別子へ確定する。
        let was_revoked = *self.member_connection_status.read().await == PeerMemberStatus::Revoked;
        let join_peer_id = if was_revoked {
            new_id("peer")
        } else {
            local.peer_id.clone()
        };
        let mut joined: Option<(String, PeerJoinResponse)> = None;
        let mut last_err: Option<RpcError> = None;

        for (candidate_url, pinned_addr) in &preflight.verified {
            let http_client = match build_peer_http_client_pinned(
                candidate_url,
                *pinned_addr,
                Duration::from_secs(15),
            ) {
                Ok(client) => client,
                Err(err) => {
                    last_err = Some(err);
                    continue;
                }
            };
            let join_endpoint = format!("{candidate_url}/api/peer/join");
            let resp = match http_client
                .post(&join_endpoint)
                .json(&PeerJoinRequest {
                    invite_code: invite_code.clone(),
                    peer_id: join_peer_id.clone(),
                    display_name: local.display_name.clone(),
                    expected_role: Some(PeerGroupRole::Member),
                    client_only: false,
                })
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    last_err = Some(RpcError::new(
                        ErrorCode::PeerUnavailable,
                        format!("failed to connect to peer coordinator: {err}"),
                    ));
                    continue;
                }
            };

            let status = resp.status();
            let body_bytes =
                match read_response_bytes_limited(resp, MAX_PEER_JOIN_RESPONSE_BYTES).await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        last_err = Some(err);
                        continue;
                    }
                };
            if !status.is_success() {
                if let Ok(parsed) = serde_json::from_slice::<PeerHttpErrorBody>(&body_bytes) {
                    let rpc_err = RpcError::new(parsed.code, parsed.message);
                    if parsed.code == ErrorCode::PeerInviteInvalid {
                        return Err(rpc_err);
                    }
                    last_err = Some(rpc_err);
                    continue;
                }
                let code = if status == StatusCode::UNAUTHORIZED {
                    ErrorCode::PeerInviteInvalid
                } else {
                    ErrorCode::PeerUnavailable
                };
                last_err = Some(RpcError::new(
                    code,
                    format!("peer join rejected with HTTP {status}"),
                ));
                continue;
            }

            let join_resp: PeerJoinResponse = match serde_json::from_slice(&body_bytes) {
                Ok(parsed) => parsed,
                Err(err) => {
                    last_err = Some(RpcError::new(
                        ErrorCode::InternalError,
                        format!("invalid peer join response: {err}"),
                    ));
                    continue;
                }
            };
            // 既存グループを停止・上書きする前に応答全体を検証する。
            validate_peer_join_response(&join_resp, &join_peer_id)?;
            if join_resp.role != PeerGroupRole::Member {
                return Err(RpcError::new(
                    ErrorCode::PeerInviteInvalid,
                    "viewer invite cannot be used to join as a desktop peer member",
                ));
            }
            joined = Some((candidate_url.clone(), join_resp));
            break;
        }

        let (coordinator_url, join_resp) = match joined {
            Some(pair) => pair,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    RpcError::new(
                        ErrorCode::PeerUnavailable,
                        "failed to connect to any peer coordinator candidate",
                    )
                }));
            }
        };

        let validated_owner_urls: Vec<String> = join_resp
            .candidate_urls
            .iter()
            .filter_map(|u| validate_peer_coordinator_url(u).ok())
            .collect();
        let merged_candidates = merge_candidate_urls(
            std::slice::from_ref(&coordinator_url),
            &merge_candidate_urls(
                &validated_owner_urls,
                &initial_candidates,
                MAX_CANDIDATE_URLS,
            ),
            MAX_CANDIDATE_URLS,
        );

        let previous_group = state.storage.get_active_peer_group().await?;

        // 既存グループがあれば安全な順序でクリーンアップする。
        self.stop_member_client().await;
        self.disconnect_all_hub_peers().await;
        self.stop_lan_listener().await;
        self.fail_all_pending_rpcs("switching peer group").await;
        self.remote_snapshots.write().await.clear();
        if let Ok(mut guard) = self.active_invite.lock() {
            *guard = None;
        }

        // 失効後再参加で新しい peer_id を採番した場合は、参加成功後にローカル識別子を確定更新する。
        if join_peer_id != local.peer_id {
            let rotated = state
                .storage
                .rotate_local_peer_id(&join_peer_id, now)
                .await?;
            *self.local_identity.write().await = rotated;
        }

        // ピアトークンは OS キーリング（SecretStore）にのみ保存し、SQLite には絶対に保存しない。
        let secret_key = peer_token_secret_key(&join_resp.group_id);
        let peer_token = SecretString::new(join_resp.peer_token);
        state
            .secret_store
            .set_provider_key(&secret_key, peer_token.clone())?;

        let stored_group = StoredPeerGroup {
            group_id: join_resp.group_id.clone(),
            name: join_resp.group_name,
            role: PeerGroupRole::Member,
            coordinator_url: coordinator_url.clone(),
            candidate_urls: merged_candidates.clone(),
            public_url: None,
            lan_enabled: false,
            lan_port: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        state.storage.save_peer_group(&stored_group).await?;

        if let Some(prev) = previous_group
            && prev.group_id != join_resp.group_id
        {
            let old_key = peer_token_secret_key(&prev.group_id);
            let _ = state.secret_store.delete_provider_key(&old_key);
        }

        *self.synced_members.write().await = join_resp.members;
        *self.member_candidate_urls.write().await = merged_candidates;
        *self.member_connection_status.write().await = PeerMemberStatus::Connecting;

        let notified = self.connected_notify.notified();
        self.start_member_client(Arc::clone(state), join_resp.group_id, peer_token)
            .await;
        // 初回 WS 接続 & スナップショット同期を短時間待機する。
        let _ = tokio::time::timeout(JOIN_INITIAL_CONNECT_WAIT, notified).await;

        self.emit_peer_group_changed(state).await;
        self.build_status(state).await
    }

    pub(crate) async fn rpc_leave(
        &self,
        state: &AppState,
    ) -> Result<PeerGroupLeaveResult, RpcError> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let existing = state.storage.get_active_peer_group().await?;
        self.stop_member_client().await;
        self.disconnect_all_hub_peers().await;
        self.stop_lan_listener().await;
        self.fail_all_pending_rpcs("left peer group").await;

        if let Ok(mut guard) = self.active_invite.lock() {
            *guard = None;
        }
        self.remote_snapshots.write().await.clear();
        self.synced_members.write().await.clear();
        self.member_candidate_urls.write().await.clear();
        *self.member_connection_status.write().await = PeerMemberStatus::Offline;

        let mut left = false;
        if let Some(group) = existing {
            let key = peer_token_secret_key(&group.group_id);
            let _ = state.secret_store.delete_provider_key(&key);
            left = state.storage.delete_peer_group(&group.group_id).await?;
            // 正規の退出後に同一グループへ新規招待で再参加できるよう、ローカル peer_id をローテーションする。
            if let Ok(rotated) = state
                .storage
                .rotate_local_peer_id(&new_id("peer"), unix_time_ms())
                .await
            {
                *self.local_identity.write().await = rotated;
            }
        }

        self.emit_peer_group_changed(state).await;
        Ok(PeerGroupLeaveResult { left })
    }

    pub(crate) async fn rpc_revoke_member(
        &self,
        state: &AppState,
        params: PeerGroupRevokeMemberParams,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        if !is_valid_peer_id(&params.peer_id) {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "invalid peer_id format",
            ));
        }

        let group = state
            .storage
            .get_active_peer_group()
            .await?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no active peer group"))?;
        if group.role != PeerGroupRole::Owner {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                "only group owner can revoke members",
            ));
        }

        let local_id = self.local_peer_id().await;
        if params.peer_id == local_id {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "cannot revoke self (group owner)",
            ));
        }

        let revoked = state
            .storage
            .revoke_peer_group_member(&group.group_id, &params.peer_id, unix_time_ms())
            .await?;
        if !revoked {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                format!("active member not found: {}", params.peer_id),
            ));
        }

        // 接続中の WS へ 4401 (peer_revoked) を即時送信して切断し、
        // ロック順序 (hub_connections -> remote_snapshots) を保ったままキャッシュも原子的に除去する。
        {
            let mut conns = self.hub_connections.write().await;
            let mut snapshots = self.remote_snapshots.write().await;
            if let Some(conn) = conns.remove(&params.peer_id) {
                let _ = conn.revoke_tx.send(true);
            }
            snapshots.remove(&params.peer_id);
        }
        self.fail_pending_rpcs_for_peer(&params.peer_id, "peer revoked")
            .await;
        self.broadcast_members_sync(state).await;
        self.emit_peer_group_changed(state).await;
        self.build_status(state).await
    }

    pub(crate) async fn rpc_reconnect(
        self: &Arc<Self>,
        state: &Arc<AppState>,
    ) -> Result<PeerGroupStatusResult, RpcError> {
        let mut lifecycle = Some(self.lifecycle_lock.lock().await);
        let group = state
            .storage
            .get_active_peer_group()
            .await?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no active peer group"))?;

        match group.role {
            PeerGroupRole::Owner => {
                self.broadcast_local_snapshot(state).await;
                self.broadcast_members_sync(state).await;
            }
            PeerGroupRole::Member => {
                let latest_candidates = merge_candidate_urls(
                    std::slice::from_ref(&group.coordinator_url),
                    &group.candidate_urls,
                    MAX_CANDIDATE_URLS,
                );
                enum MemberReconnectAction {
                    NotifyExisting(Arc<Notify>),
                    Restart { group_changed: bool },
                }
                let action = {
                    let guard = self.member_client.lock().await;
                    match guard.as_ref() {
                        Some(handle)
                            if !handle.task.is_finished() && handle.group_id == group.group_id =>
                        {
                            MemberReconnectAction::NotifyExisting(Arc::clone(
                                &handle.reconnect_notify,
                            ))
                        }
                        Some(handle) => MemberReconnectAction::Restart {
                            group_changed: handle.group_id != group.group_id,
                        },
                        None => MemberReconnectAction::Restart {
                            group_changed: false,
                        },
                    }
                };

                match action {
                    MemberReconnectAction::NotifyExisting(notify) => {
                        *self.member_candidate_urls.write().await = latest_candidates;
                        notify.notify_one();
                    }
                    MemberReconnectAction::Restart { group_changed } => {
                        self.stop_member_client().await;
                        if group_changed {
                            self.remote_snapshots.write().await.clear();
                            self.synced_members.write().await.clear();
                            self.fail_all_pending_rpcs("switching peer group").await;
                            *self.member_connection_status.write().await =
                                PeerMemberStatus::Offline;
                        }
                        *self.member_candidate_urls.write().await = latest_candidates;

                        let target_group_id = group.group_id.clone();
                        // Keychain 承認待ち中に shutdown / rpc_join / rpc_leave をブロックしないよう一旦ロックを解放する。
                        drop(lifecycle.take());

                        let key = peer_token_secret_key(&target_group_id);
                        let secret_store = Arc::clone(&state.secret_store);
                        let token_res = tokio::task::spawn_blocking(move || {
                            secret_store.get_provider_key(&key)
                        })
                        .await;

                        lifecycle = Some(self.lifecycle_lock.lock().await);
                        if !self.shutdown_cancel.is_cancelled()
                            && let Ok(Ok(Some(secret))) = token_res
                            && !secret.is_empty()
                            && let Ok(Some(current_group)) =
                                state.storage.get_active_peer_group().await
                            && current_group.role == PeerGroupRole::Member
                            && current_group.group_id == target_group_id
                        {
                            let refreshed_candidates = merge_candidate_urls(
                                std::slice::from_ref(&current_group.coordinator_url),
                                &current_group.candidate_urls,
                                MAX_CANDIDATE_URLS,
                            );
                            *self.member_candidate_urls.write().await = refreshed_candidates;
                            let already_running_same_group =
                                self.member_client.lock().await.as_ref().is_some_and(|h| {
                                    !h.task.is_finished() && h.group_id == target_group_id
                                });
                            if !already_running_same_group {
                                self.start_member_client(
                                    Arc::clone(state),
                                    target_group_id,
                                    secret,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
            PeerGroupRole::Viewer => {}
        }

        drop(lifecycle);
        self.emit_peer_group_changed(state).await;
        self.build_status(state).await
    }

    // =========================================================================
    // 2. 透過 Peer RPC 転送（Caller -> Target / 1-Hop Hub リレー）
    // =========================================================================

    pub(crate) async fn forward_rpc(
        &self,
        state: &AppState,
        target_peer_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        if !is_allowed_peer_rpc_method(method) {
            return Err(RpcError::new(
                ErrorCode::PermissionDenied,
                format!("method '{method}' is not allowed over peer tunnel"),
            ));
        }
        if !is_valid_peer_id(target_peer_id) {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "invalid target peer_id",
            ));
        }

        let group = state
            .storage
            .get_active_peer_group()
            .await?
            .ok_or_else(|| RpcError::new(ErrorCode::PeerUnavailable, "no active peer group"))?;

        let local_peer_id = self.local_peer_id().await;
        if target_peer_id == local_peer_id {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "cannot forward peer RPC to self",
            ));
        }

        let request_id = new_id("prpc");
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending_rpcs.lock().await;
            if pending.len() >= MAX_IN_FLIGHT_PEER_RPCS {
                return Err(RpcError::new(
                    ErrorCode::PeerUnavailable,
                    "too many in-flight peer RPC requests",
                ));
            }
            pending.insert(
                request_id.clone(),
                PendingRpcEntry {
                    target_peer_id: target_peer_id.to_owned(),
                    tx,
                },
            );
        }

        let frame = PeerWireFrame::RpcRequest {
            request_id: request_id.clone(),
            from_peer_id: local_peer_id,
            target_peer_id: target_peer_id.to_owned(),
            method: method.to_owned(),
            params,
        };

        let sent = match group.role {
            PeerGroupRole::Owner => {
                let target = self
                    .hub_connections
                    .read()
                    .await
                    .get(target_peer_id)
                    .map(|c| (c.role, c.client_only, c.tx.clone()));
                match target {
                    Some((role, client_only, _))
                        if role == PeerGroupRole::Viewer || client_only =>
                    {
                        self.pending_rpcs.lock().await.remove(&request_id);
                        return Err(RpcError::new(
                            ErrorCode::PermissionDenied,
                            format!(
                                "cannot forward peer RPC to client-only peer '{target_peer_id}'"
                            ),
                        ));
                    }
                    Some((_, _, c_tx)) => c_tx.send(frame).await.is_ok(),
                    None => false,
                }
            }
            PeerGroupRole::Member => {
                let out_tx = self.outbound_tx.read().await.as_ref().map(|c| c.tx.clone());
                match out_tx {
                    Some(o_tx) => o_tx.send(frame).await.is_ok(),
                    None => false,
                }
            }
            PeerGroupRole::Viewer => false,
        };

        if !sent {
            self.pending_rpcs.lock().await.remove(&request_id);
            return Err(RpcError::new(
                ErrorCode::PeerUnavailable,
                format!("peer '{target_peer_id}' is offline or unreachable"),
            ));
        }

        match tokio::time::timeout(PEER_RPC_TIMEOUT, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => Err(RpcError::new(rpc_err.code, rpc_err.message)),
            Ok(Err(_)) => {
                self.pending_rpcs.lock().await.remove(&request_id);
                Err(RpcError::new(
                    ErrorCode::PeerUnavailable,
                    format!("peer '{target_peer_id}' disconnected before responding"),
                ))
            }
            Err(_) => {
                self.pending_rpcs.lock().await.remove(&request_id);
                Err(RpcError::new(
                    ErrorCode::PeerUnavailable,
                    format!("peer RPC '{method}' to '{target_peer_id}' timed out"),
                ))
            }
        }
    }

    async fn resolve_pending_rpc(
        &self,
        request_id: &str,
        expected_from_peer_id: Option<&str>,
        result: Option<Value>,
        error: Option<JsonRpcError>,
    ) {
        let entry = {
            let mut pending = self.pending_rpcs.lock().await;
            if let Some(expected) = expected_from_peer_id
                && let Some(existing) = pending.get(request_id)
                && existing.target_peer_id != expected
            {
                warn!(
                    request_id = %request_id,
                    expected_peer_id = %existing.target_peer_id,
                    actual_from_peer_id = %expected,
                    "ignoring spoofed RpcResponse from unexpected peer"
                );
                return;
            }
            pending.remove(request_id)
        };
        if let Some(entry) = entry {
            let outcome = match (result, error) {
                (Some(val), None) => Ok(val),
                (_, Some(err)) => Err(err),
                (None, None) => Ok(Value::Null),
            };
            let _ = entry.tx.send(outcome);
        }
    }

    async fn notify_expired_relayed_rpcs(&self, expired: Vec<RelayedRpcEntry>) {
        for entry in expired {
            let origin_tx = self
                .hub_connections
                .read()
                .await
                .get(&entry.origin_peer_id)
                .map(|c| c.tx.clone());
            if let Some(tx) = origin_tx {
                let _ = tx.try_send(PeerWireFrame::RpcResponse {
                    request_id: entry.origin_request_id,
                    from_peer_id: entry.target_peer_id,
                    target_peer_id: entry.origin_peer_id,
                    result: None,
                    error: Some(JsonRpcError {
                        code: ErrorCode::PeerUnavailable,
                        message: "relayed peer RPC timed out".to_owned(),
                        data: None,
                    }),
                });
            }
        }
    }

    async fn fail_pending_rpcs_for_peer(&self, peer_id: &str, reason: &str) {
        let mut pending = self.pending_rpcs.lock().await;
        let to_remove: Vec<String> = pending
            .iter()
            .filter(|(_, e)| e.target_peer_id == peer_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in to_remove {
            if let Some(entry) = pending.remove(&key) {
                let _ = entry.tx.send(Err(JsonRpcError {
                    code: ErrorCode::PeerUnavailable,
                    message: reason.to_owned(),
                    data: None,
                }));
            }
        }
        drop(pending);

        // Hub がリレーしていた未応答リクエストも呼び出し元へ PeerUnavailable を返却する。
        let (orphaned, expired): (Vec<(String, String)>, Vec<RelayedRpcEntry>) = {
            let mut relayed = self.relayed_rpcs.lock().await;
            let expired = prune_expired_relayed_rpcs_locked(&mut relayed, unix_time_ms());
            let keys: Vec<String> = relayed
                .iter()
                .filter(|(_, e)| e.target_peer_id == peer_id || e.origin_peer_id == peer_id)
                .map(|(k, _)| k.clone())
                .collect();
            let mut out = Vec::new();
            for k in keys {
                if let Some(e) = relayed.remove(&k)
                    && e.target_peer_id == peer_id
                {
                    out.push((e.origin_request_id, e.origin_peer_id));
                }
            }
            (out, expired)
        };

        self.notify_expired_relayed_rpcs(expired).await;

        for (request_id, origin_peer_id) in orphaned {
            let origin_tx = self
                .hub_connections
                .read()
                .await
                .get(&origin_peer_id)
                .map(|c| c.tx.clone());
            if let Some(tx) = origin_tx {
                let _ = tx.try_send(PeerWireFrame::RpcResponse {
                    request_id,
                    from_peer_id: peer_id.to_owned(),
                    target_peer_id: origin_peer_id,
                    result: None,
                    error: Some(JsonRpcError {
                        code: ErrorCode::PeerUnavailable,
                        message: reason.to_owned(),
                        data: None,
                    }),
                });
            }
        }
    }

    async fn fail_all_pending_rpcs(&self, reason: &str) {
        let mut pending = self.pending_rpcs.lock().await;
        for (_, entry) in pending.drain() {
            let _ = entry.tx.send(Err(JsonRpcError {
                code: ErrorCode::PeerUnavailable,
                message: reason.to_owned(),
                data: None,
            }));
        }
        self.relayed_rpcs.lock().await.clear();
    }

    // =========================================================================
    // 3. LAN 専用リスナー（3 ピアルートのみマウント）
    // =========================================================================

    async fn start_lan_listener(
        &self,
        state: Arc<AppState>,
        lan_port: Option<u16>,
    ) -> Result<u16, (Option<ErrorKind>, String)> {
        self.stop_lan_listener().await;
        let (v4_listener, v6_listener, actual_port) =
            bind_lan_listener(lan_port, self.allow_non_loopback_lan).await?;
        self.spawn_lan_listener(state, v4_listener, v6_listener, actual_port)
            .await;
        Ok(actual_port)
    }

    async fn spawn_lan_listener(
        &self,
        state: Arc<AppState>,
        v4_listener: TcpListener,
        v6_listener: Option<TcpListener>,
        actual_port: u16,
    ) {
        let cancel = CancellationToken::new();
        let mut tasks = Vec::with_capacity(2);

        let router_v4 = build_peer_only_router(Arc::clone(&state));
        let cancel_v4 = cancel.clone();
        tasks.push(tokio::spawn(async move {
            let serve = axum::serve(
                v4_listener,
                router_v4.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                cancel_v4.cancelled().await;
            })
            .await;
            if let Err(err) = serve {
                warn!("LAN peer IPv4 listener exited with error: {err}");
            }
        }));

        if let Some(v6_listener) = v6_listener {
            let router_v6 = build_peer_only_router(state);
            let cancel_v6 = cancel.clone();
            tasks.push(tokio::spawn(async move {
                let serve = axum::serve(
                    v6_listener,
                    router_v6.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    cancel_v6.cancelled().await;
                })
                .await;
                if let Err(err) = serve {
                    warn!("LAN peer IPv6 listener exited with error: {err}");
                }
            }));
        }

        *self.lan_listener.lock().await = Some(LanListenerHandle {
            listen_port: actual_port,
            cancel,
            tasks,
        });
    }

    async fn stop_lan_listener(&self) {
        let handle = self.lan_listener.lock().await.take();
        if let Some(handle) = handle {
            handle.cancel.cancel();
            for mut task in handle.tasks {
                if tokio::time::timeout(Duration::from_secs(2), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
            }
        }
    }

    // =========================================================================
    // 4. Hub 側ピア接続管理（Owner）
    // =========================================================================

    fn allocate_conn_id(&self) -> u64 {
        let mut guard = match self.next_conn_id.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let id = *guard;
        *guard = guard.saturating_add(1);
        id
    }

    async fn disconnect_all_hub_peers(&self) {
        let mut conns = self.hub_connections.write().await;
        for (_, conn) in conns.drain() {
            conn.cancel.cancel();
        }
    }

    async fn touch_member_last_seen_throttled(
        &self,
        state: &AppState,
        group_id: &str,
        peer_id: &str,
        force: bool,
    ) {
        let now = unix_time_ms();
        let should_write = {
            let mut map = match self.last_seen_touched_ms.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if force {
                map.insert(peer_id.to_owned(), now);
                true
            } else {
                let elapsed = map
                    .get(peer_id)
                    .map(|&prev| now.saturating_sub(prev))
                    .unwrap_or(LAST_SEEN_TOUCH_INTERVAL_MS);
                if elapsed >= LAST_SEEN_TOUCH_INTERVAL_MS {
                    map.insert(peer_id.to_owned(), now);
                    true
                } else {
                    false
                }
            }
        };
        if should_write {
            let _ = state
                .storage
                .touch_peer_group_member_last_seen(group_id, peer_id, now)
                .await;
        }
    }

    fn clear_member_last_seen_throttle(&self, peer_id: &str) {
        if let Ok(mut map) = self.last_seen_touched_ms.lock() {
            map.remove(peer_id);
        }
    }

    async fn apply_remote_snapshot(
        &self,
        events: &EventBus,
        snapshot: CachedPeerSnapshot,
        expected_hub_conn_id: Option<u64>,
    ) -> bool {
        let local_id = self.local_peer_id().await;
        if snapshot.peer_id == local_id {
            return false;
        }
        if !is_valid_peer_id(&snapshot.peer_id) {
            warn!("dropping remote snapshot with invalid peer_id");
            return false;
        }
        if !validate_snapshot_ids(
            &snapshot.workspaces,
            &snapshot.sessions,
            &snapshot.attentions,
        ) {
            warn!(
                peer_id = %snapshot.peer_id,
                "dropping remote snapshot containing invalid or pre-scoped identifiers"
            );
            return false;
        }
        let CachedPeerSnapshot {
            peer_id,
            peer_name,
            mut workspaces,
            mut sessions,
            drivers,
            mut attentions,
            provider_connections,
        } = snapshot;
        let provider_connections = sanitize_peer_provider_connections(provider_connections);

        if workspaces.len() > MAX_CACHED_PEER_WORKSPACES {
            warn!(
                peer_id = %peer_id,
                count = workspaces.len(),
                limit = MAX_CACHED_PEER_WORKSPACES,
                "truncating remote snapshot workspaces to cache limit"
            );
            workspaces.truncate(MAX_CACHED_PEER_WORKSPACES);
        }
        if sessions.len() > MAX_CACHED_PEER_SESSIONS {
            warn!(
                peer_id = %peer_id,
                count = sessions.len(),
                limit = MAX_CACHED_PEER_SESSIONS,
                "truncating remote snapshot sessions to cache limit"
            );
            sessions.truncate(MAX_CACHED_PEER_SESSIONS);
        }
        if attentions.len() > MAX_CACHED_PEER_ATTENTIONS {
            warn!(
                peer_id = %peer_id,
                count = attentions.len(),
                limit = MAX_CACHED_PEER_ATTENTIONS,
                "truncating remote snapshot attentions to cache limit"
            );
            attentions.truncate(MAX_CACHED_PEER_ATTENTIONS);
        }

        let scoped_workspaces: Vec<PeerWorkspaceRecord> = workspaces
            .iter()
            .map(|ws| PeerWorkspaceRecord {
                peer_id: peer_id.clone(),
                peer_name: peer_name.clone(),
                workspace: scope_workspace_record(&peer_id, ws),
            })
            .collect();
        let scoped_sessions: Vec<PeerSessionRecord> = sessions
            .iter()
            .map(|s| PeerSessionRecord {
                peer_id: peer_id.clone(),
                peer_name: peer_name.clone(),
                session: scope_session_summary(&peer_id, s),
            })
            .collect();
        let scoped_attentions: Vec<PeerAttentionRecord> = attentions
            .iter()
            .map(|a| PeerAttentionRecord {
                peer_id: peer_id.clone(),
                peer_name: peer_name.clone(),
                item: scope_attention_item(&peer_id, a),
            })
            .collect();

        let cached = CachedPeerSnapshot {
            peer_id: peer_id.clone(),
            peer_name: peer_name.clone(),
            workspaces,
            sessions,
            drivers: drivers.clone(),
            attentions,
            provider_connections: provider_connections.clone(),
        };
        if let Some(expected_conn_id) = expected_hub_conn_id {
            let conns = self.hub_connections.read().await;
            if !conns
                .get(&peer_id)
                .is_some_and(|c| c.conn_id == expected_conn_id)
            {
                return false;
            }
            self.remote_snapshots
                .write()
                .await
                .insert(peer_id.clone(), cached);
        } else {
            self.remote_snapshots
                .write()
                .await
                .insert(peer_id.clone(), cached);
        }

        let _ = events
            .publish_daemon_event(
                None,
                DaemonEvent::PeerSnapshotSynced {
                    peer_id,
                    peer_name,
                    workspaces: scoped_workspaces,
                    sessions: scoped_sessions,
                    drivers,
                    attentions: scoped_attentions,
                    provider_connections,
                },
            )
            .await;
        true
    }

    async fn apply_remote_local_event(
        &self,
        events: &EventBus,
        peer_id: &str,
        peer_name: &str,
        event: PeerForwardEvent,
        expected_hub_conn_id: Option<u64>,
    ) -> bool {
        let local_id = self.local_peer_id().await;
        if peer_id == local_id || !is_valid_peer_id(peer_id) {
            return false;
        }
        if !validate_forward_event_ids(&event) {
            warn!(
                peer_id = %peer_id,
                "dropping remote local event containing invalid or pre-scoped identifiers"
            );
            return false;
        }

        match event {
            PeerForwardEvent::SessionUpdated { session } => {
                {
                    let _conns_guard = if let Some(expected_conn_id) = expected_hub_conn_id {
                        let conns = self.hub_connections.read().await;
                        if !conns
                            .get(peer_id)
                            .is_some_and(|c| c.conn_id == expected_conn_id)
                        {
                            return false;
                        }
                        Some(conns)
                    } else {
                        None
                    };
                    let mut snaps = self.remote_snapshots.write().await;
                    let entry =
                        snaps
                            .entry(peer_id.to_owned())
                            .or_insert_with(|| CachedPeerSnapshot {
                                peer_id: peer_id.to_owned(),
                                peer_name: peer_name.to_owned(),
                                workspaces: Vec::new(),
                                sessions: Vec::new(),
                                drivers: Vec::new(),
                                attentions: Vec::new(),
                                provider_connections: None,
                            });
                    entry.peer_name = peer_name.to_owned();
                    if let Some(existing) = entry
                        .sessions
                        .iter_mut()
                        .find(|s| s.session_id == session.session_id)
                    {
                        *existing = (*session).clone();
                    } else {
                        if entry.sessions.len() >= MAX_CACHED_PEER_SESSIONS {
                            entry.sessions.remove(0);
                        }
                        entry.sessions.push((*session).clone());
                    }
                }
                let scoped = scope_session_summary(peer_id, &session);
                let _ = events
                    .publish_daemon_event(
                        None,
                        DaemonEvent::PeerSessionUpdated {
                            peer_id: peer_id.to_owned(),
                            peer_name: peer_name.to_owned(),
                            session: Box::new(scoped),
                        },
                    )
                    .await;
                true
            }
            PeerForwardEvent::SessionDeleted { session_id } => {
                {
                    let _conns_guard = if let Some(expected_conn_id) = expected_hub_conn_id {
                        let conns = self.hub_connections.read().await;
                        if !conns
                            .get(peer_id)
                            .is_some_and(|c| c.conn_id == expected_conn_id)
                        {
                            return false;
                        }
                        Some(conns)
                    } else {
                        None
                    };
                    let mut snaps = self.remote_snapshots.write().await;
                    if let Some(entry) = snaps.get_mut(peer_id) {
                        entry.sessions.retain(|s| s.session_id != session_id);
                    }
                }
                let scoped_session_id = format_peer_scoped_id(peer_id, &session_id);
                let _ = events
                    .publish_daemon_event(
                        None,
                        DaemonEvent::PeerSessionDeleted {
                            peer_id: peer_id.to_owned(),
                            session_id: scoped_session_id,
                        },
                    )
                    .await;
                true
            }
            PeerForwardEvent::AgentEvent {
                session_id, event, ..
            } => {
                if let Some(expected_conn_id) = expected_hub_conn_id {
                    let conns = self.hub_connections.read().await;
                    if !conns
                        .get(peer_id)
                        .is_some_and(|c| c.conn_id == expected_conn_id)
                    {
                        return false;
                    }
                }
                let scoped_session_id = format_peer_scoped_id(peer_id, &session_id);
                let _ = events
                    .publish_daemon_event(
                        None,
                        DaemonEvent::PeerAgentEvent {
                            peer_id: peer_id.to_owned(),
                            session_id: scoped_session_id,
                            event,
                        },
                    )
                    .await;
                true
            }
            PeerForwardEvent::AttentionUpdated { item } => {
                {
                    let _conns_guard = if let Some(expected_conn_id) = expected_hub_conn_id {
                        let conns = self.hub_connections.read().await;
                        if !conns
                            .get(peer_id)
                            .is_some_and(|c| c.conn_id == expected_conn_id)
                        {
                            return false;
                        }
                        Some(conns)
                    } else {
                        None
                    };
                    let mut snaps = self.remote_snapshots.write().await;
                    let entry =
                        snaps
                            .entry(peer_id.to_owned())
                            .or_insert_with(|| CachedPeerSnapshot {
                                peer_id: peer_id.to_owned(),
                                peer_name: peer_name.to_owned(),
                                workspaces: Vec::new(),
                                sessions: Vec::new(),
                                drivers: Vec::new(),
                                attentions: Vec::new(),
                                provider_connections: None,
                            });
                    entry.peer_name = peer_name.to_owned();
                    if let Some(existing) = entry
                        .attentions
                        .iter_mut()
                        .find(|a| a.attention_id == item.attention_id)
                    {
                        *existing = (*item).clone();
                    } else {
                        if entry.attentions.len() >= MAX_CACHED_PEER_ATTENTIONS {
                            entry.attentions.remove(0);
                        }
                        entry.attentions.push((*item).clone());
                    }
                }
                let scoped = scope_attention_item(peer_id, &item);
                let _ = events
                    .publish_daemon_event(
                        None,
                        DaemonEvent::PeerAttentionUpdated {
                            peer_id: peer_id.to_owned(),
                            peer_name: peer_name.to_owned(),
                            item: Box::new(scoped),
                        },
                    )
                    .await;
                true
            }
            PeerForwardEvent::WorkspacesChanged => {
                if let Some(expected_conn_id) = expected_hub_conn_id {
                    let conns = self.hub_connections.read().await;
                    if !conns
                        .get(peer_id)
                        .is_some_and(|c| c.conn_id == expected_conn_id)
                    {
                        return false;
                    }
                }
                true
            }
        }
    }

    // =========================================================================
    // 5. Member 側アウトバウンド自動再接続 WS クライアント
    // =========================================================================

    async fn start_member_client(
        self: &Arc<Self>,
        state: Arc<AppState>,
        expected_group_id: String,
        peer_token: SecretString,
    ) {
        self.stop_member_client().await;

        let cancel = CancellationToken::new();
        let cancel_for_task = cancel.clone();
        let reconnect_notify = Arc::new(Notify::new());
        let reconnect_for_task = Arc::clone(&reconnect_notify);
        let manager = Arc::clone(self);

        let group_id = expected_group_id.clone();
        let task = tokio::spawn(async move {
            manager
                .run_member_ws_loop(
                    state,
                    expected_group_id,
                    peer_token,
                    cancel_for_task,
                    reconnect_for_task,
                )
                .await;
        });

        *self.member_client.lock().await = Some(MemberClientHandle {
            group_id,
            cancel,
            reconnect_notify,
            task,
        });
    }

    async fn stop_member_client(&self) {
        let handle = self.member_client.lock().await.take();
        *self.outbound_tx.write().await = None;
        if let Some(mut handle) = handle {
            handle.cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(2), &mut handle.task)
                .await
                .is_err()
            {
                handle.task.abort();
            }
        }
    }

    async fn promote_successful_member_url(
        &self,
        state: &AppState,
        expected_group_id: &str,
        cancel: &CancellationToken,
        connected_url: &str,
    ) {
        if cancel.is_cancelled() || self.shutdown_cancel.is_cancelled() {
            return;
        }
        let Ok(Some(mut group)) = state.storage.get_active_peer_group().await else {
            return;
        };
        if group.role != PeerGroupRole::Member || group.group_id != expected_group_id {
            return;
        }
        let updated_list = {
            let mut guard = self.member_candidate_urls.write().await;
            let merged =
                merge_candidate_urls(&[connected_url.to_owned()], &guard, MAX_CANDIDATE_URLS);
            let changed = *guard != merged;
            *guard = merged.clone();
            (changed, merged)
        };
        if group.coordinator_url != connected_url
            || group.candidate_urls != updated_list.1
            || updated_list.0
        {
            group.coordinator_url = connected_url.to_owned();
            group.candidate_urls = updated_list.1;
            group.updated_at_ms = unix_time_ms();
            let _ = state.storage.save_peer_group(&group).await;
        }
    }

    async fn run_member_ws_loop(
        self: Arc<Self>,
        state: Arc<AppState>,
        expected_group_id: String,
        peer_token: SecretString,
        cancel: CancellationToken,
        reconnect_notify: Arc<Notify>,
    ) {
        let mut backoff = Duration::from_millis(250);
        let max_backoff = Duration::from_secs(10);

        'outer: loop {
            if cancel.is_cancelled() || self.shutdown_cancel.is_cancelled() {
                break;
            }

            let candidates = {
                let current = self.member_candidate_urls.read().await.clone();
                if current.is_empty() {
                    if let Ok(Some(group)) = state.storage.get_active_peer_group().await {
                        merge_candidate_urls(
                            &[group.coordinator_url],
                            &group.candidate_urls,
                            MAX_CANDIDATE_URLS,
                        )
                    } else {
                        Vec::new()
                    }
                } else {
                    current
                }
            };
            if candidates.is_empty() {
                *self.member_connection_status.write().await = PeerMemberStatus::Offline;
                self.emit_peer_group_changed(&state).await;
                break;
            }

            *self.member_connection_status.write().await = PeerMemberStatus::Connecting;
            self.emit_peer_group_changed(&state).await;

            let attempt_timeout = if candidates.len() > 1 {
                PEER_WS_CONNECT_TIMEOUT_MULTI
            } else {
                PEER_WS_CONNECT_TIMEOUT_SINGLE
            };

            let mut connected_once_in_round = false;

            for candidate_url in &candidates {
                if cancel.is_cancelled() || self.shutdown_cancel.is_cancelled() {
                    break 'outer;
                }

                let mut ws_config = WebSocketConfig::default();
                ws_config.max_message_size = Some(MAX_PEER_WS_MESSAGE_BYTES);
                ws_config.max_frame_size = Some(MAX_PEER_WS_MESSAGE_BYTES);

                let connect_res = tokio::select! {
                    _ = cancel.cancelled() => break 'outer,
                    _ = self.shutdown_cancel.cancelled() => break 'outer,
                    _ = reconnect_notify.notified() => {
                        backoff = Duration::from_millis(250);
                        continue 'outer;
                    }
                    res = tokio::time::timeout(
                        attempt_timeout,
                        connect_peer_ws(
                            candidate_url,
                            &expected_group_id,
                            &peer_token,
                            ws_config,
                        ),
                    ) => match res {
                        Ok(inner) => inner,
                        Err(_) => {
                            debug!(url = %candidate_url, "member peer WS connect timed out");
                            continue;
                        }
                    },
                };

                match connect_res {
                    Ok((ws_stream, _resp)) => {
                        connected_once_in_round = true;
                        backoff = Duration::from_millis(250);
                        self.promote_successful_member_url(
                            &state,
                            &expected_group_id,
                            &cancel,
                            candidate_url,
                        )
                        .await;
                        *self.member_connection_status.write().await = PeerMemberStatus::Online;

                        let conn_gen = self.allocate_conn_id();
                        let (tx, mut rx) = mpsc::channel::<PeerWireFrame>(PEER_WS_TX_CAPACITY);
                        let resync_pending = Arc::new(AtomicBool::new(false));
                        let resync_notify = Arc::new(Notify::new());
                        *self.outbound_tx.write().await = Some(OutboundHubChannel {
                            conn_gen,
                            tx: tx.clone(),
                            resync_pending: Arc::clone(&resync_pending),
                            resync_notify: Arc::clone(&resync_notify),
                        });

                        // 接続直後にローカルスナップショットを Hub へ送信する。
                        let local_snap = self.build_local_snapshot_frame(&state).await;
                        if matches!(
                            tx.try_send(local_snap),
                            Err(mpsc::error::TrySendError::Full(_))
                        ) {
                            resync_pending.store(true, Ordering::Release);
                            resync_notify.notify_one();
                        }

                        self.connected_notify.notify_waiters();
                        self.emit_peer_group_changed(&state).await;

                        let (mut ws_sink, mut ws_source) = ws_stream.split();
                        let mut ping_interval = tokio::time::interval(PEER_WS_PING_INTERVAL);
                        ping_interval.tick().await;
                        let mut last_rx_at = tokio::time::Instant::now();
                        let mut was_revoked = false;

                        loop {
                            let idle_deadline = last_rx_at + PEER_WS_IDLE_TIMEOUT;
                            tokio::select! {
                                _ = cancel.cancelled() => {
                                    let _ = tokio::time::timeout(
                                        PEER_WS_SEND_TIMEOUT,
                                        ws_sink.send(ClientWsMessage::Close(None)),
                                    )
                                    .await;
                                    break;
                                }
                                _ = self.shutdown_cancel.cancelled() => {
                                    let _ = tokio::time::timeout(
                                        PEER_WS_SEND_TIMEOUT,
                                        ws_sink.send(ClientWsMessage::Close(None)),
                                    )
                                    .await;
                                    break;
                                }
                                _ = reconnect_notify.notified() => {
                                    let _ = tokio::time::timeout(
                                        PEER_WS_SEND_TIMEOUT,
                                        ws_sink.send(ClientWsMessage::Close(None)),
                                    )
                                    .await;
                                    break;
                                }
                                _ = tokio::time::sleep_until(idle_deadline) => {
                                    debug!(url = %candidate_url, "member peer WS idle watchdog triggered; reconnecting");
                                    let _ = tokio::time::timeout(
                                        PEER_WS_SEND_TIMEOUT,
                                        ws_sink.send(ClientWsMessage::Close(None)),
                                    )
                                    .await;
                                    break;
                                }
                                _ = ping_interval.tick() => {
                                    if !matches!(
                                        tokio::time::timeout(
                                            PEER_WS_SEND_TIMEOUT,
                                            ws_sink.send(ClientWsMessage::Ping(Vec::new().into())),
                                        )
                                        .await,
                                        Ok(Ok(()))
                                    ) {
                                        break;
                                    }
                                }
                                _ = resync_notify.notified(), if resync_pending.load(Ordering::Acquire) && rx.is_empty() => {
                                    if resync_pending.swap(false, Ordering::AcqRel) {
                                        let snap = self.build_local_snapshot_frame(&state).await;
                                        if let Some(text) = serialize_outbound_peer_frame(snap)
                                            && !matches!(
                                                tokio::time::timeout(
                                                    PEER_WS_SEND_TIMEOUT,
                                                    ws_sink.send(ClientWsMessage::Text(text.into())),
                                                )
                                                .await,
                                                Ok(Ok(()))
                                            )
                                        {
                                            break;
                                        }
                                    }
                                }
                                maybe_frame = rx.recv() => {
                                    let Some(frame) = maybe_frame else { break; };
                                    let Some(text) = serialize_outbound_peer_frame(frame) else {
                                        continue;
                                    };
                                    if !matches!(
                                        tokio::time::timeout(
                                            PEER_WS_SEND_TIMEOUT,
                                            ws_sink.send(ClientWsMessage::Text(text.into())),
                                        )
                                        .await,
                                        Ok(Ok(()))
                                    ) {
                                        break;
                                    }
                                    if rx.is_empty() && resync_pending.swap(false, Ordering::AcqRel) {
                                        let snap = self.build_local_snapshot_frame(&state).await;
                                        if let Some(snap_text) = serialize_outbound_peer_frame(snap)
                                            && !matches!(
                                                tokio::time::timeout(
                                                    PEER_WS_SEND_TIMEOUT,
                                                    ws_sink.send(ClientWsMessage::Text(snap_text.into())),
                                                )
                                                .await,
                                                Ok(Ok(()))
                                            )
                                        {
                                            break;
                                        }
                                    }
                                }
                                maybe_msg = ws_source.next() => {
                                    match maybe_msg {
                                        Some(Ok(ClientWsMessage::Text(text))) => {
                                            last_rx_at = tokio::time::Instant::now();
                                            if text.len() > MAX_PEER_WS_MESSAGE_BYTES {
                                                break;
                                            }
                                            if let Ok(frame) = serde_json::from_str::<PeerWireFrame>(&text) {
                                                self.handle_member_inbound_frame(
                                                    &state,
                                                    &expected_group_id,
                                                    &cancel,
                                                    &tx,
                                                    frame,
                                                )
                                                .await;
                                            }
                                        }
                                        Some(Ok(ClientWsMessage::Ping(payload))) => {
                                            last_rx_at = tokio::time::Instant::now();
                                            if !matches!(
                                                tokio::time::timeout(
                                                    PEER_WS_SEND_TIMEOUT,
                                                    ws_sink.send(ClientWsMessage::Pong(payload)),
                                                )
                                                .await,
                                                Ok(Ok(()))
                                            ) {
                                                break;
                                            }
                                        }
                                        Some(Ok(ClientWsMessage::Pong(_))) => {
                                            last_rx_at = tokio::time::Instant::now();
                                        }
                                        Some(Ok(ClientWsMessage::Close(frame))) => {
                                            if let Some(cf) = frame
                                                && u16::from(cf.code) == WS_CLOSE_CODE_PEER_REVOKED
                                            {
                                                was_revoked = true;
                                            }
                                            break;
                                        }
                                        Some(Ok(_)) => {}
                                        Some(Err(err)) => {
                                            debug!("member peer WS read error: {err}");
                                            break;
                                        }
                                        None => break,
                                    }
                                }
                            }
                        }

                        {
                            let mut out = self.outbound_tx.write().await;
                            if out.as_ref().is_some_and(|c| c.conn_gen == conn_gen) {
                                *out = None;
                            }
                        }
                        self.fail_all_pending_rpcs("disconnected from peer hub")
                            .await;

                        if was_revoked {
                            *self.member_connection_status.write().await =
                                PeerMemberStatus::Revoked;
                            self.remote_snapshots.write().await.clear();
                            self.emit_peer_group_changed(&state).await;
                            break 'outer;
                        }
                        *self.member_connection_status.write().await = PeerMemberStatus::Offline;
                        self.emit_peer_group_changed(&state).await;
                        break;
                    }
                    Err(PeerWsConnectError::Unauthorized { verified_revoked }) => {
                        if verified_revoked {
                            *self.member_connection_status.write().await =
                                PeerMemberStatus::Revoked;
                            self.remote_snapshots.write().await.clear();
                            self.emit_peer_group_changed(&state).await;
                            break 'outer;
                        }
                        debug!(
                            url = %candidate_url,
                            "received HTTP 401 without valid x-nexum-peer-proof; trying next candidate"
                        );
                    }
                    Err(PeerWsConnectError::Failed(err)) => {
                        debug!(url = %candidate_url, "member peer WS connect failed: {err}");
                    }
                }
            }

            if !connected_once_in_round {
                *self.member_connection_status.write().await = PeerMemberStatus::Offline;
                self.emit_peer_group_changed(&state).await;
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.shutdown_cancel.cancelled() => break,
                _ = reconnect_notify.notified() => {
                    backoff = Duration::from_millis(250);
                }
                _ = tokio::time::sleep(backoff) => {
                    backoff = (backoff * 2).min(max_backoff);
                }
            }
        }
    }

    async fn handle_member_inbound_frame(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        expected_group_id: &str,
        cancel: &CancellationToken,
        tx: &mpsc::Sender<PeerWireFrame>,
        frame: PeerWireFrame,
    ) {
        match frame {
            PeerWireFrame::MembersSync { group, members } => {
                if cancel.is_cancelled()
                    || self.shutdown_cancel.is_cancelled()
                    || group.group_id != expected_group_id
                {
                    return;
                }
                let Ok(Some(mut stored)) = state.storage.get_active_peer_group().await else {
                    return;
                };
                if stored.role != PeerGroupRole::Member || stored.group_id != expected_group_id {
                    return;
                }

                // 切断・失効済みピアのスナップショットをキャッシュから掃除する。
                let online_ids: BTreeSet<String> = members
                    .iter()
                    .filter(|m| m.status == PeerMemberStatus::Online)
                    .map(|m| m.peer_id.clone())
                    .collect();
                self.remote_snapshots
                    .write()
                    .await
                    .retain(|pid, _| online_ids.contains(pid));
                *self.synced_members.write().await = members;

                // Owner から配信された候補 URL を検証の上マージ・永続化する（現在の接続 URL を先頭維持）。
                let validated_incoming: Vec<String> = group
                    .candidate_urls
                    .iter()
                    .filter_map(|u| validate_peer_coordinator_url(u).ok())
                    .collect();
                if !validated_incoming.is_empty() {
                    let updated_candidates = {
                        let mut guard = self.member_candidate_urls.write().await;
                        let merged = merge_members_sync_candidates(
                            &guard,
                            &validated_incoming,
                            MAX_CANDIDATE_URLS,
                        );
                        let changed = *guard != merged;
                        *guard = merged.clone();
                        (changed, merged)
                    };
                    if updated_candidates.0
                        || stored.candidate_urls != updated_candidates.1
                        || stored.name != group.name
                    {
                        stored.name = group.name;
                        stored.candidate_urls = updated_candidates.1;
                        stored.updated_at_ms = unix_time_ms();
                        let _ = state.storage.save_peer_group(&stored).await;
                    }
                }
                self.emit_peer_group_changed(state).await;
            }
            PeerWireFrame::Snapshot {
                peer_id,
                peer_name,
                workspaces,
                sessions,
                drivers,
                attentions,
                provider_connections,
            } => {
                self.apply_remote_snapshot(
                    &state.events,
                    CachedPeerSnapshot {
                        peer_id,
                        peer_name,
                        workspaces,
                        sessions,
                        drivers,
                        attentions,
                        provider_connections,
                    },
                    None,
                )
                .await;
                self.connected_notify.notify_waiters();
            }
            PeerWireFrame::LocalEvent {
                peer_id,
                peer_name,
                event,
            } => {
                self.apply_remote_local_event(&state.events, &peer_id, &peer_name, event, None)
                    .await;
            }
            PeerWireFrame::RpcRequest {
                request_id,
                from_peer_id,
                target_peer_id,
                method,
                params,
            } => {
                let local_id = self.local_peer_id().await;
                if target_peer_id != local_id {
                    let _ = tx.try_send(PeerWireFrame::RpcResponse {
                        request_id,
                        from_peer_id: local_id,
                        target_peer_id: from_peer_id,
                        result: None,
                        error: Some(JsonRpcError {
                            code: ErrorCode::PeerUnavailable,
                            message: "target_peer_id mismatch".to_owned(),
                            data: None,
                        }),
                    });
                    return;
                }
                let Ok(permit) = self.incoming_rpc_semaphore.clone().try_acquire_owned() else {
                    let _ = tx.try_send(PeerWireFrame::RpcResponse {
                        request_id,
                        from_peer_id: local_id,
                        target_peer_id: from_peer_id,
                        result: None,
                        error: Some(JsonRpcError {
                            code: ErrorCode::PeerUnavailable,
                            message: "peer RPC concurrency limit exceeded".to_owned(),
                            data: None,
                        }),
                    });
                    return;
                };
                let state_clone = Arc::clone(state);
                let tx_clone = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let (result, error) =
                        execute_incoming_peer_rpc(&state_clone, &method, params).await;
                    let _ = tokio::time::timeout(
                        PEER_WS_SEND_TIMEOUT,
                        tx_clone.send(PeerWireFrame::RpcResponse {
                            request_id,
                            from_peer_id: local_id,
                            target_peer_id: from_peer_id,
                            result,
                            error,
                        }),
                    )
                    .await;
                });
            }
            PeerWireFrame::RpcResponse {
                request_id,
                result,
                error,
                ..
            } => {
                self.resolve_pending_rpc(&request_id, None, result, error)
                    .await;
            }
        }
    }
}

// =============================================================================
// 専用ピアルート 3 種（メインルーター + LAN 専用リスナーの両方へマウント）
// =============================================================================

/// LAN 専用リスナー向けの最小ルーター（3 つのピアルートのみ。管理 RPC は一切公開しない）。
pub(crate) fn build_peer_only_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/peer/health", get(handle_peer_health))
        .route(
            "/api/peer/join",
            post(handle_peer_join).layer(DefaultBodyLimit::max(MAX_PEER_JOIN_BODY_BYTES)),
        )
        .route("/ws/peer", get(handle_peer_ws))
        .with_state(state)
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PeerHealthResponse {
    ok: bool,
    group_active: bool,
    #[serde(default)]
    supports_viewer_role: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    supports_client_only_member: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_proof: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    invite_proof: Option<String>,
}

fn default_join_response_role() -> PeerGroupRole {
    PeerGroupRole::Member
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PeerJoinRequest {
    invite_code: String,
    peer_id: String,
    display_name: String,
    /// クライアント側が期待するロール（省略可）。Hub 側付与ロールと不一致の場合は
    /// 登録・消費を行わずに事前拒否するための安全ガード（権限昇格には一切使用しない）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_role: Option<PeerGroupRole>,
    /// クライアント操作専用端末として参加するか（ワークスペース・セッションをホストしない）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    client_only: bool,
}

impl fmt::Debug for PeerJoinRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerJoinRequest")
            .field("invite_code", &"[redacted]")
            .field("peer_id", &self.peer_id)
            .field("display_name", &self.display_name)
            .field("expected_role", &self.expected_role)
            .field("client_only", &self.client_only)
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct PeerJoinResponse {
    group_id: String,
    group_name: String,
    owner_peer_id: String,
    owner_display_name: String,
    peer_token: String,
    #[serde(default = "default_join_response_role")]
    role: PeerGroupRole,
    members: Vec<PeerMemberSummary>,
    #[serde(default)]
    candidate_urls: Vec<String>,
}

impl fmt::Debug for PeerJoinResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerJoinResponse")
            .field("group_id", &self.group_id)
            .field("group_name", &self.group_name)
            .field("owner_peer_id", &self.owner_peer_id)
            .field("owner_display_name", &self.owner_display_name)
            .field("peer_token", &"[redacted]")
            .field("role", &self.role)
            .field("members", &self.members)
            .field("candidate_urls", &self.candidate_urls)
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PeerHttpErrorBody {
    code: ErrorCode,
    message: String,
}

fn peer_http_error(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(PeerHttpErrorBody {
            code,
            message: message.into(),
        }),
    )
        .into_response()
}

/// `GET /api/peer/health` — 最小限のヘルス応答（`x-nexum-peer-challenge` 指定時のみ秘密を含まないハッシュ証明を返す）。
pub(crate) async fn handle_peer_health(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<PeerHealthResponse> {
    let active_owner = match state.storage.get_active_peer_group().await {
        Ok(Some(g)) if g.role == PeerGroupRole::Owner => Some(g),
        _ => None,
    };
    let group_active = active_owner.is_some();
    let challenge = extract_peer_challenge(&headers);

    let (owner_proof, invite_proof) = match (active_owner.as_ref(), challenge) {
        (Some(group), Some(nonce)) => {
            let owner = Some(compute_owner_proof(&group.group_id, nonce));
            let now = unix_time_ms();
            let invite = {
                let guard = match state.peer_group.active_invite.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard
                    .as_ref()
                    .filter(|inv| inv.group_id == group.group_id && now <= inv.expires_at_ms)
                    .map(|inv| compute_invite_proof(&inv.code_sha256, nonce))
            };
            (owner, invite)
        }
        _ => (None, None),
    };

    Json(PeerHealthResponse {
        ok: true,
        group_active,
        supports_viewer_role: true,
        supports_client_only_member: true,
        owner_proof,
        invite_proof,
    })
}

/// `POST /api/peer/join` — レート制限付き単回招待コード検証・メンバー登録。
pub(crate) async fn handle_peer_join(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<PeerJoinRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let now = unix_time_ms();
    let client_key = auth::extract_client_key(Some(peer_addr), &headers);
    if let Err(retry_after_ms) = state
        .peer_group
        .join_rate_limiter
        .check_and_record(&client_key, now)
    {
        return peer_http_error(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::PeerInviteInvalid,
            format!("too many peer join attempts; retry after {retry_after_ms}ms"),
        );
    }

    let Json(req) = match body {
        Ok(req) => req,
        Err(err) => {
            return peer_http_error(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidParams,
                format!("invalid join payload: {err}"),
            );
        }
    };

    if !is_valid_peer_id(&req.peer_id) {
        return peer_http_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidParams,
            "invalid peer_id",
        );
    }
    let display_name = match validate_display_label(&req.display_name, "display_name") {
        Ok(name) => name,
        Err(err) => return peer_http_error(StatusCode::BAD_REQUEST, err.code, err.message),
    };

    let group = match state.storage.get_active_peer_group().await {
        Ok(Some(g)) if g.role == PeerGroupRole::Owner => g,
        _ => {
            return peer_http_error(
                StatusCode::UNAUTHORIZED,
                ErrorCode::PeerInviteInvalid,
                "no active owner peer group",
            );
        }
    };

    let local_identity = state.peer_group.local_identity.read().await.clone();
    if req.peer_id == local_identity.peer_id {
        return peer_http_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidParams,
            "peer_id collides with group owner",
        );
    }

    let trimmed_code = req.invite_code.trim();
    if trimmed_code.is_empty() || trimmed_code.len() > 256 {
        return peer_http_error(
            StatusCode::UNAUTHORIZED,
            ErrorCode::PeerInviteInvalid,
            "invite code is invalid",
        );
    }
    let incoming_hash = sha256_hex(trimmed_code.as_bytes());

    // 単回使用の招待コードを原子的に検証＆消費し、Hub 側で固定された付与ロールを確定する。
    // クライアント側の expected_role と不一致の場合は登録・消費せず事前拒否する。
    enum InviteConsumeOutcome {
        Granted(PeerGroupRole),
        RoleMismatch {
            expected: PeerGroupRole,
            granted: PeerGroupRole,
        },
        Invalid,
    }
    let consume_outcome = {
        let mut guard = match state.peer_group.active_invite.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.as_ref() {
            Some(inv) if inv.group_id == group.group_id => {
                if now > inv.expires_at_ms {
                    *guard = None;
                    InviteConsumeOutcome::Invalid
                } else if auth::constant_time_eq(
                    inv.code_sha256.as_bytes(),
                    incoming_hash.as_bytes(),
                ) {
                    if let Some(expected) = req.expected_role
                        && expected != inv.granted_role
                    {
                        InviteConsumeOutcome::RoleMismatch {
                            expected,
                            granted: inv.granted_role,
                        }
                    } else {
                        let role = inv.granted_role;
                        *guard = None;
                        InviteConsumeOutcome::Granted(role)
                    }
                } else {
                    InviteConsumeOutcome::Invalid
                }
            }
            _ => InviteConsumeOutcome::Invalid,
        }
    };

    let granted_role = match consume_outcome {
        InviteConsumeOutcome::Granted(role) => role,
        InviteConsumeOutcome::RoleMismatch { expected, granted } => {
            return peer_http_error(
                StatusCode::FORBIDDEN,
                ErrorCode::PeerInviteInvalid,
                format!(
                    "invite role mismatch: expected {}, invite grants {}",
                    expected.as_str(),
                    granted.as_str()
                ),
            );
        }
        InviteConsumeOutcome::Invalid => {
            return peer_http_error(
                StatusCode::UNAUTHORIZED,
                ErrorCode::PeerInviteInvalid,
                "invite code is invalid, expired, or already used",
            );
        }
    };

    // 防御的チェック: Owner ロールは招待経由で絶対に付与しない。
    if granted_role == PeerGroupRole::Owner {
        return peer_http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::InternalError,
            "invalid granted role on active invite",
        );
    }

    let peer_token = match generate_random_hex_32() {
        Ok(tok) => tok,
        Err(err) => {
            return peer_http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::InternalError,
                err,
            );
        }
    };
    let token_hash = sha256_hex(peer_token.as_bytes());

    let member = StoredPeerGroupMember {
        group_id: group.group_id.clone(),
        peer_id: req.peer_id.clone(),
        display_name,
        role: granted_role,
        is_client_only: granted_role == PeerGroupRole::Viewer || req.client_only,
        token_hash: Some(token_hash),
        revoked_at_ms: None,
        last_seen_at_ms: Some(now),
        created_at_ms: now,
    };

    // 既存 peer_id の上書き乗っ取り・切断を防ぐため、新規登録専用 INSERT（競合拒否）のみを許可する。
    if let Err(err) = state.storage.insert_new_peer_group_member(&member).await {
        return match err {
            nexum_storage::StorageError::Conflict(_) => peer_http_error(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "peer_id is already registered in this peer group",
            ),
            other => peer_http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::InternalError,
                format!("failed to persist peer member: {other}"),
            ),
        };
    }

    let mut members = filter_members_for_wire(
        state
            .peer_group
            .build_members_list(&state, &group)
            .await
            .unwrap_or_default(),
    );
    if granted_role == PeerGroupRole::Viewer {
        members = members
            .into_iter()
            .map(sanitize_member_summary_for_viewer)
            .collect();
    }
    let candidate_urls = state
        .peer_group
        .owner_advertised_candidate_urls(&group)
        .await;
    state
        .peer_group
        .broadcast_members_sync_with_candidates(&state, Some(&candidate_urls))
        .await;
    state.peer_group.emit_peer_group_changed(&state).await;

    (
        StatusCode::OK,
        Json(PeerJoinResponse {
            group_id: group.group_id,
            group_name: group.name,
            owner_peer_id: local_identity.peer_id,
            owner_display_name: local_identity.display_name,
            peer_token,
            role: granted_role,
            members,
            candidate_urls,
        }),
    )
        .into_response()
}

fn peer_ws_unauthorized(group_id: &str, challenge: Option<&str>) -> Response {
    let mut resp = StatusCode::UNAUTHORIZED.into_response();
    if let Some(nonce) = challenge {
        let proof = compute_revoked_proof(group_id, nonce);
        if let Ok(val) = HeaderValue::from_str(&proof) {
            resp.headers_mut().insert(
                axum::http::header::HeaderName::from_static(PEER_PROOF_HEADER_NAME),
                val,
            );
        }
    }
    resp
}

/// `GET /ws/peer` — `Authorization: Bearer <peer_token>` 厳格認証付き双方向ピア WS トンネル。
pub(crate) async fn handle_peer_ws(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let group = match state.storage.get_active_peer_group().await {
        Ok(Some(g)) if g.role == PeerGroupRole::Owner => g,
        Ok(_) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(err) => {
            warn!("failed to read active peer group during WS auth: {err}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let challenge = extract_peer_challenge(&headers);

    let Some(bearer) = extract_bearer_token(&headers) else {
        return peer_ws_unauthorized(&group.group_id, challenge);
    };

    let token_hash = sha256_hex(bearer.as_bytes());
    let member = match state
        .storage
        .find_active_peer_member_by_token_hash(&group.group_id, &token_hash)
        .await
    {
        Ok(Some(m))
            if m.revoked_at_ms.is_none()
                && m.token_hash.as_deref().is_some_and(|stored| {
                    auth::constant_time_eq(stored.as_bytes(), token_hash.as_bytes())
                }) =>
        {
            m
        }
        Ok(_) => return peer_ws_unauthorized(&group.group_id, challenge),
        Err(err) => {
            warn!("failed to verify peer token in SQLite during WS auth: {err}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    ws.max_message_size(MAX_PEER_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_PEER_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            handle_hub_peer_ws_connection(socket, state, group, member, token_hash)
        })
}

async fn handle_hub_peer_ws_connection(
    mut socket: WebSocket,
    state: Arc<AppState>,
    group: StoredPeerGroup,
    member: StoredPeerGroupMember,
    token_hash: String,
) {
    let peer_id = member.peer_id.clone();
    let peer_name = member.display_name.clone();
    let peer_role = member.role;
    let peer_client_only = member.is_client_only || member.role == PeerGroupRole::Viewer;
    let conn_id = state.peer_group.allocate_conn_id();
    let (tx, mut rx) = mpsc::channel::<PeerWireFrame>(PEER_WS_TX_CAPACITY);
    let resync_pending = Arc::new(AtomicBool::new(false));
    let resync_notify = Arc::new(Notify::new());
    let (revoke_tx, mut revoke_rx) = watch::channel(false);
    let conn_cancel = CancellationToken::new();

    // 同一 peer_id の古い接続があれば置換・停止する。
    {
        let mut conns = state.peer_group.hub_connections.write().await;
        if let Some(old) = conns.insert(
            peer_id.clone(),
            HubPeerConnection {
                conn_id,
                role: peer_role,
                client_only: peer_client_only,
                tx: tx.clone(),
                resync_pending: Arc::clone(&resync_pending),
                resync_notify: Arc::clone(&resync_notify),
                revoke_tx,
                cancel: conn_cancel.clone(),
            },
        ) {
            old.cancel.cancel();
        }
    }

    // TOCTOU 防御: hub_connections 登録直後にアクティブグループ・未失効・token_hash 一致を SQLite で再検証する。
    let still_valid = match state.storage.get_active_peer_group().await {
        Ok(Some(active_group))
            if active_group.group_id == group.group_id
                && active_group.role == PeerGroupRole::Owner =>
        {
            match state
                .storage
                .find_active_peer_member_by_token_hash(&group.group_id, &token_hash)
                .await
            {
                Ok(Some(m)) => {
                    m.peer_id == peer_id
                        && m.revoked_at_ms.is_none()
                        && m.token_hash.as_deref().is_some_and(|stored| {
                            auth::constant_time_eq(stored.as_bytes(), token_hash.as_bytes())
                        })
                }
                _ => false,
            }
        }
        _ => false,
    };
    if !still_valid {
        {
            let mut conns = state.peer_group.hub_connections.write().await;
            let mut snapshots = state.peer_group.remote_snapshots.write().await;
            if conns.get(&peer_id).is_some_and(|c| c.conn_id == conn_id) {
                conns.remove(&peer_id);
                snapshots.remove(&peer_id);
            }
        }
        let _ = tokio::time::timeout(
            PEER_WS_SEND_TIMEOUT,
            socket.send(AxumWsMessage::Close(Some(AxumCloseFrame {
                code: WS_CLOSE_CODE_PEER_REVOKED,
                reason: WS_CLOSE_REASON_PEER_REVOKED.into(),
            }))),
        )
        .await;
        return;
    }

    state
        .peer_group
        .touch_member_last_seen_throttled(&state, &group.group_id, &peer_id, true)
        .await;

    // 接続直後: 受信側が対象ピアをメンバーとして認識した後に Snapshot を受理できるよう、
    // 必ず MembersSync を先に配信してから Hub 自身および他オンラインメンバーの Snapshot を送る。
    state.peer_group.broadcast_members_sync(&state).await;

    for snap in build_hub_resync_snapshots(&state, &peer_id, peer_role).await {
        if matches!(tx.try_send(snap), Err(mpsc::error::TrySendError::Full(_))) {
            resync_pending.store(true, Ordering::Release);
            resync_notify.notify_one();
            break;
        }
    }

    state.peer_group.emit_peer_group_changed(&state).await;

    let mut ping_interval = tokio::time::interval(PEER_WS_PING_INTERVAL);
    ping_interval.tick().await;
    let mut last_rx_at = tokio::time::Instant::now();
    let shutdown_cancel = state.peer_group.shutdown_cancel.clone();

    loop {
        let idle_deadline = last_rx_at + PEER_WS_IDLE_TIMEOUT;
        tokio::select! {
            _ = shutdown_cancel.cancelled() => {
                let _ = tokio::time::timeout(
                    PEER_WS_SEND_TIMEOUT,
                    socket.send(AxumWsMessage::Close(None)),
                )
                .await;
                break;
            }
            _ = conn_cancel.cancelled() => {
                let _ = tokio::time::timeout(
                    PEER_WS_SEND_TIMEOUT,
                    socket.send(AxumWsMessage::Close(None)),
                )
                .await;
                break;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                debug!(peer_id = %peer_id, "hub peer WS idle watchdog triggered; closing half-open socket");
                let _ = tokio::time::timeout(
                    PEER_WS_SEND_TIMEOUT,
                    socket.send(AxumWsMessage::Close(None)),
                )
                .await;
                break;
            }
            changed = revoke_rx.changed() => {
                if changed.is_ok() && *revoke_rx.borrow() {
                    let _ = tokio::time::timeout(
                        PEER_WS_SEND_TIMEOUT,
                        socket.send(AxumWsMessage::Close(Some(AxumCloseFrame {
                            code: WS_CLOSE_CODE_PEER_REVOKED,
                            reason: WS_CLOSE_REASON_PEER_REVOKED.into(),
                        }))),
                    )
                    .await;
                    break;
                }
            }
            _ = ping_interval.tick() => {
                if !matches!(
                    tokio::time::timeout(
                        PEER_WS_SEND_TIMEOUT,
                        socket.send(AxumWsMessage::Ping(Vec::new().into())),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
            _ = resync_notify.notified(), if resync_pending.load(Ordering::Acquire) && rx.is_empty() => {
                if resync_pending.swap(false, Ordering::AcqRel) {
                    let snapshots = build_hub_resync_snapshots(&state, &peer_id, peer_role).await;
                    if !send_hub_frames(&mut socket, snapshots).await {
                        break;
                    }
                }
            }
            maybe_frame = rx.recv() => {
                let Some(frame) = maybe_frame else { break; };
                let Some(text) = serialize_outbound_peer_frame(frame) else {
                    continue;
                };
                if !matches!(
                    tokio::time::timeout(
                        PEER_WS_SEND_TIMEOUT,
                        socket.send(AxumWsMessage::Text(text.into())),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    break;
                }
                if rx.is_empty() && resync_pending.swap(false, Ordering::AcqRel) {
                    let snapshots = build_hub_resync_snapshots(&state, &peer_id, peer_role).await;
                    if !send_hub_frames(&mut socket, snapshots).await {
                        break;
                    }
                }
            }
            maybe_msg = socket.recv() => {
                match maybe_msg {
                    Some(Ok(AxumWsMessage::Text(text))) => {
                        last_rx_at = tokio::time::Instant::now();
                        if text.len() > MAX_PEER_WS_MESSAGE_BYTES {
                            break;
                        }
                        if let Ok(frame) = serde_json::from_str::<PeerWireFrame>(&text) {
                            handle_hub_inbound_frame(
                                &state,
                                &group.group_id,
                                &peer_id,
                                &peer_name,
                                peer_role,
                                peer_client_only,
                                conn_id,
                                &tx,
                                frame,
                            )
                            .await;
                        }
                    }
                    Some(Ok(AxumWsMessage::Ping(payload))) => {
                        last_rx_at = tokio::time::Instant::now();
                        if !matches!(
                            tokio::time::timeout(
                                PEER_WS_SEND_TIMEOUT,
                                socket.send(AxumWsMessage::Pong(payload)),
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    Some(Ok(AxumWsMessage::Pong(_))) => {
                        last_rx_at = tokio::time::Instant::now();
                        state
                            .peer_group
                            .touch_member_last_seen_throttled(
                                &state,
                                &group.group_id,
                                &peer_id,
                                false,
                            )
                            .await;
                    }
                    Some(Ok(AxumWsMessage::Close(_))) => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        debug!(peer_id = %peer_id, "hub peer WS read error: {err}");
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    // 同一 conn_id がまだ登録されている場合のみクリーンアップする（置換レース防止）。
    let removed = {
        let mut conns = state.peer_group.hub_connections.write().await;
        let mut snapshots = state.peer_group.remote_snapshots.write().await;
        if conns.get(&peer_id).is_some_and(|c| c.conn_id == conn_id) {
            conns.remove(&peer_id);
            snapshots.remove(&peer_id);
            true
        } else {
            false
        }
    };

    if removed {
        state.peer_group.clear_member_last_seen_throttle(&peer_id);
        state
            .peer_group
            .fail_pending_rpcs_for_peer(&peer_id, "peer disconnected")
            .await;
        state.peer_group.broadcast_members_sync(&state).await;
        state.peer_group.emit_peer_group_changed(&state).await;
    }
}

async fn build_hub_resync_snapshots(
    state: &AppState,
    exclude_peer_id: &str,
    peer_role: PeerGroupRole,
) -> Vec<PeerWireFrame> {
    let mut frames = Vec::new();
    let hub_snapshot = state.peer_group.build_local_snapshot_frame(state).await;
    if peer_role == PeerGroupRole::Viewer {
        if let Some(redacted) = redact_frame_for_viewer(hub_snapshot) {
            frames.push(redacted);
        }
    } else {
        frames.push(hub_snapshot);
    }

    let snaps = state.peer_group.remote_snapshots.read().await;
    for s in snaps.values().filter(|s| s.peer_id != exclude_peer_id) {
        let frame = PeerWireFrame::Snapshot {
            peer_id: s.peer_id.clone(),
            peer_name: s.peer_name.clone(),
            workspaces: s.workspaces.clone(),
            sessions: s.sessions.clone(),
            drivers: s.drivers.clone(),
            attentions: s.attentions.clone(),
            provider_connections: s.provider_connections.clone(),
        };
        if peer_role == PeerGroupRole::Viewer {
            if let Some(redacted) = redact_frame_for_viewer(frame) {
                frames.push(redacted);
            }
        } else {
            frames.push(frame);
        }
    }
    frames
}

async fn send_hub_frames(socket: &mut WebSocket, frames: Vec<PeerWireFrame>) -> bool {
    for frame in frames {
        let Some(text) = serialize_outbound_peer_frame(frame) else {
            continue;
        };
        if !matches!(
            tokio::time::timeout(
                PEER_WS_SEND_TIMEOUT,
                socket.send(AxumWsMessage::Text(text.into())),
            )
            .await,
            Ok(Ok(()))
        ) {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn handle_hub_inbound_frame(
    state: &Arc<AppState>,
    group_id: &str,
    auth_peer_id: &str,
    auth_peer_name: &str,
    auth_role: PeerGroupRole,
    auth_client_only: bool,
    conn_id: u64,
    reply_tx: &mpsc::Sender<PeerWireFrame>,
    frame: PeerWireFrame,
) {
    state
        .peer_group
        .touch_member_last_seen_throttled(state, group_id, auth_peer_id, false)
        .await;

    match frame {
        PeerWireFrame::Snapshot {
            peer_name,
            workspaces,
            sessions,
            drivers,
            attentions,
            provider_connections,
            ..
        } => {
            if auth_role == PeerGroupRole::Viewer || auth_client_only {
                warn!(
                    peer_id = %auth_peer_id,
                    "hub blocked Snapshot frame from client-only peer"
                );
                return;
            }
            if !validate_snapshot_ids(&workspaces, &sessions, &attentions) {
                warn!(
                    peer_id = %auth_peer_id,
                    "hub rejected Snapshot containing invalid or pre-scoped identifiers"
                );
                return;
            }
            let effective_name = validate_display_label(&peer_name, "peer_name")
                .unwrap_or_else(|_| auth_peer_name.to_owned());
            let mut capped_workspaces = workspaces;
            capped_workspaces.truncate(MAX_CACHED_PEER_WORKSPACES);
            let mut capped_sessions = sessions;
            capped_sessions.truncate(MAX_CACHED_PEER_SESSIONS);
            let mut capped_attentions = attentions;
            capped_attentions.truncate(MAX_CACHED_PEER_ATTENTIONS);
            let sanitized_providers = sanitize_peer_provider_connections(provider_connections);
            let fanout_frame = PeerWireFrame::Snapshot {
                peer_id: auth_peer_id.to_owned(),
                peer_name: effective_name.clone(),
                workspaces: capped_workspaces.clone(),
                sessions: capped_sessions.clone(),
                drivers: drivers.clone(),
                attentions: capped_attentions.clone(),
                provider_connections: sanitized_providers.clone(),
            };
            let applied = state
                .peer_group
                .apply_remote_snapshot(
                    &state.events,
                    CachedPeerSnapshot {
                        peer_id: auth_peer_id.to_owned(),
                        peer_name: effective_name,
                        workspaces: capped_workspaces,
                        sessions: capped_sessions,
                        drivers,
                        attentions: capped_attentions,
                        provider_connections: sanitized_providers,
                    },
                    Some(conn_id),
                )
                .await;
            if !applied {
                return;
            }
            // 他メンバー（PC3 等）が対象ピアをメンバーとして認識した後に Snapshot を受理できるよう、
            // MembersSync を先に配信してから Snapshot をファンアウトする。
            state.peer_group.broadcast_members_sync(state).await;
            state
                .peer_group
                .broadcast_to_hub_peers(fanout_frame, Some(auth_peer_id))
                .await;
            state.peer_group.emit_peer_group_changed(state).await;
        }
        PeerWireFrame::LocalEvent {
            peer_name, event, ..
        } => {
            if auth_role == PeerGroupRole::Viewer || auth_client_only {
                warn!(
                    peer_id = %auth_peer_id,
                    "hub blocked LocalEvent frame from client-only peer"
                );
                return;
            }
            if !validate_forward_event_ids(&event) {
                warn!(
                    peer_id = %auth_peer_id,
                    "hub rejected LocalEvent containing invalid or pre-scoped identifiers"
                );
                return;
            }
            let effective_name = validate_display_label(&peer_name, "peer_name")
                .unwrap_or_else(|_| auth_peer_name.to_owned());
            let fanout_frame = PeerWireFrame::LocalEvent {
                peer_id: auth_peer_id.to_owned(),
                peer_name: effective_name.clone(),
                event: event.clone(),
            };
            let applied = state
                .peer_group
                .apply_remote_local_event(
                    &state.events,
                    auth_peer_id,
                    &effective_name,
                    event,
                    Some(conn_id),
                )
                .await;
            if !applied {
                return;
            }
            state
                .peer_group
                .broadcast_to_hub_peers(fanout_frame, Some(auth_peer_id))
                .await;
        }
        PeerWireFrame::RpcRequest {
            request_id,
            target_peer_id,
            method,
            params,
            ..
        } => {
            let hub_peer_id = state.peer_group.local_peer_id().await;
            if auth_role == PeerGroupRole::Viewer && !is_viewer_allowed_peer_rpc_method(&method) {
                let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                    request_id,
                    from_peer_id: hub_peer_id,
                    target_peer_id: auth_peer_id.to_owned(),
                    result: None,
                    error: Some(JsonRpcError {
                        code: ErrorCode::PermissionDenied,
                        message: format!("method '{method}' is not allowed for viewer role"),
                        data: None,
                    }),
                });
                return;
            }
            if target_peer_id == hub_peer_id {
                let Ok(permit) = state
                    .peer_group
                    .incoming_rpc_semaphore
                    .clone()
                    .try_acquire_owned()
                else {
                    let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                        request_id,
                        from_peer_id: hub_peer_id,
                        target_peer_id: auth_peer_id.to_owned(),
                        result: None,
                        error: Some(JsonRpcError {
                            code: ErrorCode::PeerUnavailable,
                            message: "peer RPC concurrency limit exceeded".to_owned(),
                            data: None,
                        }),
                    });
                    return;
                };
                let state_clone = Arc::clone(state);
                let tx_clone = reply_tx.clone();
                let origin = auth_peer_id.to_owned();
                tokio::spawn(async move {
                    let _permit = permit;
                    let (mut result, mut error) =
                        execute_incoming_peer_rpc(&state_clone, &method, params).await;
                    if auth_role == PeerGroupRole::Viewer
                        && error.is_none()
                        && let Some(raw_val) = result.take()
                    {
                        match sanitize_viewer_rpc_result(&method, raw_val) {
                            Ok(sanitized) => result = Some(sanitized),
                            Err(err) => error = Some(err),
                        }
                    }
                    let _ = tokio::time::timeout(
                        PEER_WS_SEND_TIMEOUT,
                        tx_clone.send(PeerWireFrame::RpcResponse {
                            request_id,
                            from_peer_id: hub_peer_id,
                            target_peer_id: origin,
                            result,
                            error,
                        }),
                    )
                    .await;
                });
            } else {
                // 3-PC リレー: Member A -> Hub -> Member B
                if !is_allowed_peer_rpc_method(&method) {
                    let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                        request_id,
                        from_peer_id: hub_peer_id,
                        target_peer_id: auth_peer_id.to_owned(),
                        result: None,
                        error: Some(JsonRpcError {
                            code: ErrorCode::PermissionDenied,
                            message: format!("method '{method}' is not allowed over peer tunnel"),
                            data: None,
                        }),
                    });
                    return;
                }

                let target = state
                    .peer_group
                    .hub_connections
                    .read()
                    .await
                    .get(&target_peer_id)
                    .map(|c| (c.role, c.client_only, c.tx.clone()));
                let target_tx = match target {
                    Some((role, client_only, _))
                        if role == PeerGroupRole::Viewer || client_only =>
                    {
                        let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                            request_id,
                            from_peer_id: hub_peer_id,
                            target_peer_id: auth_peer_id.to_owned(),
                            result: None,
                            error: Some(JsonRpcError {
                                code: ErrorCode::PermissionDenied,
                                message: format!(
                                    "cannot relay peer RPC to client-only peer '{target_peer_id}'"
                                ),
                                data: None,
                            }),
                        });
                        return;
                    }
                    Some((_, _, tx)) => tx,
                    None => {
                        let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                            request_id,
                            from_peer_id: hub_peer_id,
                            target_peer_id: auth_peer_id.to_owned(),
                            result: None,
                            error: Some(JsonRpcError {
                                code: ErrorCode::PeerUnavailable,
                                message: format!("peer '{target_peer_id}' is offline"),
                                data: None,
                            }),
                        });
                        return;
                    }
                };

                let now_ms = unix_time_ms();
                let relay_request_id = new_id("prelay");
                let (capacity_exceeded, expired) = {
                    let mut relayed = state.peer_group.relayed_rpcs.lock().await;
                    let expired = prune_expired_relayed_rpcs_locked(&mut relayed, now_ms);
                    if relayed.len() >= MAX_IN_FLIGHT_PEER_RPCS {
                        (true, expired)
                    } else {
                        relayed.insert(
                            relay_request_id.clone(),
                            RelayedRpcEntry {
                                origin_peer_id: auth_peer_id.to_owned(),
                                origin_role: auth_role,
                                origin_request_id: request_id.clone(),
                                target_peer_id: target_peer_id.clone(),
                                method: method.clone(),
                                created_at_ms: now_ms,
                            },
                        );
                        (false, expired)
                    }
                };
                state.peer_group.notify_expired_relayed_rpcs(expired).await;
                if capacity_exceeded {
                    let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                        request_id,
                        from_peer_id: hub_peer_id,
                        target_peer_id: auth_peer_id.to_owned(),
                        result: None,
                        error: Some(JsonRpcError {
                            code: ErrorCode::PeerUnavailable,
                            message: "hub relay capacity exceeded".to_owned(),
                            data: None,
                        }),
                    });
                    return;
                }

                let relay_frame = PeerWireFrame::RpcRequest {
                    request_id: relay_request_id.clone(),
                    from_peer_id: auth_peer_id.to_owned(),
                    target_peer_id: target_peer_id.clone(),
                    method,
                    params,
                };
                if target_tx.try_send(relay_frame).is_err() {
                    state
                        .peer_group
                        .relayed_rpcs
                        .lock()
                        .await
                        .remove(&relay_request_id);
                    let _ = reply_tx.try_send(PeerWireFrame::RpcResponse {
                        request_id,
                        from_peer_id: hub_peer_id,
                        target_peer_id: auth_peer_id.to_owned(),
                        result: None,
                        error: Some(JsonRpcError {
                            code: ErrorCode::PeerUnavailable,
                            message: format!("failed to relay RPC to peer '{target_peer_id}'"),
                            data: None,
                        }),
                    });
                }
            }
        }
        PeerWireFrame::RpcResponse {
            request_id,
            target_peer_id,
            result,
            error,
            ..
        } => {
            if auth_role == PeerGroupRole::Viewer || auth_client_only {
                warn!(
                    peer_id = %auth_peer_id,
                    request_id = %request_id,
                    "hub blocked RpcResponse frame from client-only peer"
                );
                return;
            }
            let hub_peer_id = state.peer_group.local_peer_id().await;
            if target_peer_id == hub_peer_id {
                state
                    .peer_group
                    .resolve_pending_rpc(&request_id, Some(auth_peer_id), result, error)
                    .await;
            } else {
                let (matched_entry, expired) = {
                    let mut relayed = state.peer_group.relayed_rpcs.lock().await;
                    let expired = prune_expired_relayed_rpcs_locked(&mut relayed, unix_time_ms());
                    let is_authorized = relayed.get(&request_id).is_some_and(|entry| {
                        entry.target_peer_id == auth_peer_id
                            && entry.origin_peer_id == target_peer_id
                    });
                    let removed = if is_authorized {
                        relayed.remove(&request_id)
                    } else {
                        if relayed.contains_key(&request_id) {
                            warn!(
                                relay_request_id = %request_id,
                                auth_peer_id = %auth_peer_id,
                                target_peer_id = %target_peer_id,
                                "ignoring unauthorized relayed RpcResponse without removing entry"
                            );
                        }
                        None
                    };
                    (removed, expired)
                };
                state.peer_group.notify_expired_relayed_rpcs(expired).await;
                if let Some(entry) = matched_entry {
                    let (final_result, final_error) =
                        relay_rpc_response(entry.origin_role, &entry.method, result, error);
                    let origin_tx = state
                        .peer_group
                        .hub_connections
                        .read()
                        .await
                        .get(&entry.origin_peer_id)
                        .map(|c| c.tx.clone());
                    if let Some(tx) = origin_tx {
                        let _ = tx.try_send(PeerWireFrame::RpcResponse {
                            request_id: entry.origin_request_id,
                            from_peer_id: auth_peer_id.to_owned(),
                            target_peer_id: entry.origin_peer_id,
                            result: final_result,
                            error: final_error,
                        });
                    }
                }
            }
        }
        PeerWireFrame::MembersSync { .. } => {
            // メンバーからの MembersSync は無視（Owner のみが正本）。
        }
    }
}

/// 受信ピア RPC を厳格アローリスト + ループ防止 (`allow_peer_forward = false`) 付きでローカル実行する。
async fn execute_incoming_peer_rpc(
    state: &Arc<AppState>,
    method: &str,
    params: Value,
) -> (Option<Value>, Option<JsonRpcError>) {
    if !is_allowed_peer_rpc_method(method) {
        return (
            None,
            Some(JsonRpcError {
                code: ErrorCode::PermissionDenied,
                message: format!("method '{method}' is not allowed over peer tunnel"),
                data: None,
            }),
        );
    }

    let opt_params = if params.is_null() { None } else { Some(params) };
    match crate::rpc::dispatch_local_peer_rpc(state, method, opt_params).await {
        Ok(val) => (Some(val), None),
        Err(err) => (
            None,
            Some(JsonRpcError {
                code: err.code,
                message: err.message,
                data: None,
            }),
        ),
    }
}

// =============================================================================
// 6. 透過ピア RPC ルーティング用ヘルパー（`rpc.rs` から利用）
// =============================================================================

/// ワイヤ配信用（`MembersSync` / `POST /api/peer/join` 応答）のメンバー一覧から Viewer およびクライアント専用端末を除外する。
///
/// 旧バージョンの `Member` PC における `PeerGroupRole` デシリアライズ失敗を防ぎ、
/// ワークスペースをホストしない非 PC 端末を他ピアのサイドバー等へ混入させないための互換フィルタ。
fn filter_members_for_wire(members: Vec<PeerMemberSummary>) -> Vec<PeerMemberSummary> {
    members
        .into_iter()
        .filter(|m| m.role != PeerGroupRole::Viewer && !m.client_only)
        .collect()
}

/// Viewer 向けに `PeerMemberSummary` からドライバー構成メタデータを除外する。
fn sanitize_member_summary_for_viewer(mut member: PeerMemberSummary) -> PeerMemberSummary {
    member.drivers.clear();
    member
}

/// Viewer 向けに `WorkspaceRecord` からローカル絶対パス・Dock 内部レイアウトを除外する。
fn sanitize_workspace_for_viewer(mut ws: WorkspaceRecord) -> WorkspaceRecord {
    ws.root_path.clear();
    ws.dock_layout_json = None;
    ws
}

/// Viewer 向けに `SessionSummary` からローカル作業パス・外部セッション ID・生エラー文言を除外する。
fn sanitize_session_for_viewer(mut session: SessionSummary) -> SessionSummary {
    session.external_session_id = None;
    session.target = ExecutionTarget::Local {
        working_dir: String::new(),
    };
    session.worktree_path = None;
    session.last_error = session.last_error.map(|_| "session error".to_owned());
    session
}

/// Viewer 向けに `NormalizedAgentEvent` を許可リストでフィルタし、機密・内部詳細を除去する。
///
/// リアルタイム配信（`PeerForwardEvent::AgentEvent`）と履歴取得（`session.events` 応答）の
/// 双方で同一関数を適用し、機密露出の不整合を防ぐ。
fn sanitize_agent_event_for_viewer(event: NormalizedAgentEvent) -> Option<NormalizedAgentEvent> {
    match event {
        NormalizedAgentEvent::UserMessage {
            turn_id, content, ..
        } => Some(NormalizedAgentEvent::UserMessage {
            turn_id,
            content,
            attachments: None,
        }),
        NormalizedAgentEvent::TurnStarted { turn_id } => {
            Some(NormalizedAgentEvent::TurnStarted { turn_id })
        }
        NormalizedAgentEvent::TextDelta { turn_id, delta } => {
            Some(NormalizedAgentEvent::TextDelta { turn_id, delta })
        }
        NormalizedAgentEvent::ThoughtDelta { turn_id, delta } => {
            Some(NormalizedAgentEvent::ThoughtDelta { turn_id, delta })
        }
        NormalizedAgentEvent::ToolCallRequested {
            turn_id,
            call_id,
            tool_name,
            ..
        } => Some(NormalizedAgentEvent::ToolCallRequested {
            turn_id,
            call_id,
            tool_name,
            arguments_json: "{}".to_owned(),
        }),
        NormalizedAgentEvent::ToolCallCompleted {
            turn_id,
            call_id,
            is_error,
            ..
        } => Some(NormalizedAgentEvent::ToolCallCompleted {
            turn_id,
            call_id,
            is_error,
            summary: None,
        }),
        NormalizedAgentEvent::TurnFinished {
            turn_id,
            stop_reason,
        } => Some(NormalizedAgentEvent::TurnFinished {
            turn_id,
            stop_reason,
        }),
        NormalizedAgentEvent::ContextCompacted { summary } => {
            Some(NormalizedAgentEvent::ContextCompacted { summary })
        }
        NormalizedAgentEvent::SubagentLinked {
            child_session_id,
            role,
        } => Some(NormalizedAgentEvent::SubagentLinked {
            child_session_id,
            role,
        }),
        NormalizedAgentEvent::SessionError { code, .. } => {
            Some(NormalizedAgentEvent::SessionError {
                code,
                message: "session error".to_owned(),
            })
        }
        // 生のツール出力・Attention 詳細（payload_json）・リース情報（os_user）・内部/課金メタは除外
        NormalizedAgentEvent::ToolCallOutputDelta { .. }
        | NormalizedAgentEvent::AttentionRequired { .. }
        | NormalizedAgentEvent::LeaseRequired { .. }
        | NormalizedAgentEvent::ExternalSessionBound { .. }
        | NormalizedAgentEvent::UsageReported { .. } => None,
    }
}

fn relay_rpc_response(
    role: PeerGroupRole,
    method: &str,
    result: Option<Value>,
    error: Option<JsonRpcError>,
) -> (Option<Value>, Option<JsonRpcError>) {
    match (role, result, error) {
        (PeerGroupRole::Viewer, _, Some(err)) => (None, Some(err)),
        (PeerGroupRole::Viewer, Some(raw), None) => match sanitize_viewer_rpc_result(method, raw) {
            Ok(sanitized) => (Some(sanitized), None),
            Err(err) => (None, Some(err)),
        },
        (_, result, error) => (result, error),
    }
}

/// Viewer 向けに許可された読み取り RPC 応答（Hub 直接・3-PC リレー共通）を Fail-Closed でサニタイズする。
fn sanitize_viewer_rpc_result(method: &str, result: Value) -> Result<Value, JsonRpcError> {
    match method {
        "workspace.list" => {
            let mut parsed: WorkspaceListResult =
                serde_json::from_value(result).map_err(|_| JsonRpcError {
                    code: ErrorCode::InternalError,
                    message: "failed to sanitize viewer workspace.list response".to_owned(),
                    data: None,
                })?;
            parsed.workspaces = parsed
                .workspaces
                .into_iter()
                .map(sanitize_workspace_for_viewer)
                .collect();
            serde_json::to_value(parsed).map_err(|_| JsonRpcError {
                code: ErrorCode::InternalError,
                message: "failed to serialize sanitized workspace.list response".to_owned(),
                data: None,
            })
        }
        "session.list" => {
            let mut parsed: SessionListResult =
                serde_json::from_value(result).map_err(|_| JsonRpcError {
                    code: ErrorCode::InternalError,
                    message: "failed to sanitize viewer session.list response".to_owned(),
                    data: None,
                })?;
            parsed.sessions = parsed
                .sessions
                .into_iter()
                .map(sanitize_session_for_viewer)
                .collect();
            serde_json::to_value(parsed).map_err(|_| JsonRpcError {
                code: ErrorCode::InternalError,
                message: "failed to serialize sanitized session.list response".to_owned(),
                data: None,
            })
        }
        "session.events" => {
            let mut parsed: SessionEventsResult =
                serde_json::from_value(result).map_err(|_| JsonRpcError {
                    code: ErrorCode::InternalError,
                    message: "failed to sanitize viewer session.events response".to_owned(),
                    data: None,
                })?;
            let last_raw_seq_id = parsed.events.last().map(|ev| ev.seq_id);
            parsed.events = parsed
                .events
                .into_iter()
                .filter_map(|mut ev| {
                    ev.event = sanitize_agent_event_for_viewer(ev.event)?;
                    Some(ev)
                })
                .collect();
            if parsed.next_after_seq_id.is_none() {
                parsed.next_after_seq_id = last_raw_seq_id;
            }
            serde_json::to_value(parsed).map_err(|_| JsonRpcError {
                code: ErrorCode::InternalError,
                message: "failed to serialize sanitized session.events response".to_owned(),
                data: None,
            })
        }
        _ => Err(JsonRpcError {
            code: ErrorCode::PermissionDenied,
            message: format!("method '{method}' is not allowed for viewer role"),
            data: None,
        }),
    }
}

/// Viewer へ配信するフレームから不要な内部情報（ドライバー構成・ローカルパス・Attention 詳細・
/// 認証系プロバイダーメタデータ・機密エージェントイベント等）を除外・サニタイズする。
fn redact_frame_for_viewer(frame: PeerWireFrame) -> Option<PeerWireFrame> {
    match frame {
        PeerWireFrame::Snapshot {
            peer_id,
            peer_name,
            workspaces,
            sessions,
            ..
        } => Some(PeerWireFrame::Snapshot {
            peer_id,
            peer_name,
            workspaces: workspaces
                .into_iter()
                .map(sanitize_workspace_for_viewer)
                .collect(),
            sessions: sessions
                .into_iter()
                .map(sanitize_session_for_viewer)
                .collect(),
            drivers: Vec::new(),
            attentions: Vec::new(),
            provider_connections: None,
        }),
        PeerWireFrame::MembersSync { group, members } => Some(PeerWireFrame::MembersSync {
            group,
            members: members
                .into_iter()
                .map(sanitize_member_summary_for_viewer)
                .collect(),
        }),
        PeerWireFrame::LocalEvent {
            peer_id,
            peer_name,
            event,
        } => {
            let sanitized_event = match event {
                PeerForwardEvent::SessionUpdated { session } => PeerForwardEvent::SessionUpdated {
                    session: Box::new(sanitize_session_for_viewer(*session)),
                },
                PeerForwardEvent::SessionDeleted { session_id } => {
                    PeerForwardEvent::SessionDeleted { session_id }
                }
                PeerForwardEvent::AgentEvent {
                    session_id,
                    seq_id,
                    event,
                } => {
                    let safe_event = sanitize_agent_event_for_viewer(event)?;
                    PeerForwardEvent::AgentEvent {
                        session_id,
                        seq_id,
                        event: safe_event,
                    }
                }
                PeerForwardEvent::WorkspacesChanged => PeerForwardEvent::WorkspacesChanged,
                PeerForwardEvent::AttentionUpdated { .. } => return None,
            };
            Some(PeerWireFrame::LocalEvent {
                peer_id,
                peer_name,
                event: sanitized_event,
            })
        }
        PeerWireFrame::RpcResponse { .. } => Some(frame),
        PeerWireFrame::RpcRequest { .. } => None,
    }
}

/// Viewer（読み取り専用クライアント）に許可する最小限の読み取り RPC アローリスト（初版 3 種のみ）。
pub(crate) fn is_viewer_allowed_peer_rpc_method(method: &str) -> bool {
    matches!(method, "workspace.list" | "session.list" | "session.events")
}

/// ピアトンネル経由で実行を許可する RPC メソッドの厳格アローリスト。
pub(crate) fn is_allowed_peer_rpc_method(method: &str) -> bool {
    matches!(
        method,
        // Read / Browse
        "workspace.list"
            | "session.list"
            | "session.events"
            | "session.search"
            | "worktree.list"
            | "worktree.diff"
            | "driver.list"
            | "attention.list"
            | "fs.read_file"
            | "fs.list_dir"
            | "fs.preview_image"
            | "workspace.search_files"
            | "workspace.list_skills"
            // Interactive Mutations
            | "session.create"
            | "session.send_turn"
            | rpc_methods::SESSION_STEER
            | "session.cancel_turn"
            | "session.stop"
            | rpc_methods::SESSION_RESTART
            | "session.update"
            | "session.delete"
            | "session.set_completed"
            | "session.stage_attachment"
            | "attention.resolve"
            | "attention.dismiss"
            | "worktree.create"
            | "worktree.remove"
    )
}

/// リクエストパラメータからピアスコープ ID を検出し、転送先 `peer_id` と書き換え済みパラメータを返す。
///
/// - ローカル対象の場合は `Ok(None)` を返す。
/// - 複数 ID フィールド間で `peer_id` が不一致、または不正/二重接頭辞の場合は `Err(InvalidParams)` を返す。
pub(crate) fn extract_and_rewrite_peer_rpc_params(
    method: &str,
    params: &Option<Value>,
) -> Result<Option<(String, Value)>, RpcError> {
    let target_fields: &[&str] = match method {
        "session.create" => &["workspace_id", "parent_session_id"],
        "session.list"
        | "session.search"
        | "worktree.list"
        | "worktree.diff"
        | "worktree.create"
        | "worktree.remove"
        | "workspace.search_files"
        | "workspace.list_skills" => &["workspace_id"],
        "attention.list"
        | "fs.read_file"
        | "fs.list_dir"
        | "fs.preview_image"
        | "session.stage_attachment" => &["workspace_id", "session_id"],
        "session.events"
        | "session.send_turn"
        | rpc_methods::SESSION_STEER
        | "session.cancel_turn"
        | "session.stop"
        | rpc_methods::SESSION_RESTART
        | "session.update"
        | "session.delete"
        | "session.set_completed" => &["session_id"],
        "attention.resolve" | "attention.dismiss" => &["attention_id"],
        _ => return Ok(None),
    };

    let Some(Value::Object(obj)) = params else {
        return Ok(None);
    };

    let mut detected_peer_id: Option<String> = None;
    let mut has_unscoped_field = false;
    let mut rewritten = obj.clone();

    for &field in target_fields {
        let Some(val) = obj.get(field) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let Some(s) = val.as_str() else {
            continue;
        };
        if s.starts_with(PEER_ID_PREFIX) {
            let Some((peer_id, raw_id)) = parse_peer_scoped_id(s) else {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!("malformed peer-scoped identifier in '{field}'"),
                ));
            };
            if let Some(ref existing) = detected_peer_id {
                if existing != peer_id {
                    return Err(RpcError::new(
                        ErrorCode::InvalidParams,
                        format!(
                            "mismatched peer_id across parameters: '{existing}' vs '{peer_id}'"
                        ),
                    ));
                }
            } else {
                detected_peer_id = Some(peer_id.to_owned());
            }

            if method == "session.create"
                && field == "workspace_id"
                && raw_id == PEER_SCRATCH_WORKSPACE_SENTINEL
            {
                rewritten.remove("workspace_id");
            } else {
                rewritten.insert(field.to_owned(), Value::String(raw_id.to_owned()));
            }
        } else {
            has_unscoped_field = true;
        }
    }

    match detected_peer_id {
        None => Ok(None),
        Some(peer_id) => {
            if has_unscoped_field {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "cannot mix peer-scoped and local identifiers in the same request",
                ));
            }
            Ok(Some((peer_id, Value::Object(rewritten))))
        }
    }
}

/// リモートピアから受信した生 ID（`workspace_id`, `session_id`, `parent_session_id`, `attention_id`）の妥当性を検証する。
///
/// 空・空白文字・制御文字・`peer::` 接頭辞開始をすべて拒否する（クロスピア ID 偽装 / Confused Deputy 防御）。
pub(crate) fn is_valid_raw_remote_id(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with(PEER_ID_PREFIX)
        && !raw.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn validate_snapshot_ids(
    workspaces: &[WorkspaceRecord],
    sessions: &[SessionSummary],
    attentions: &[AttentionItem],
) -> bool {
    for ws in workspaces {
        if !is_valid_raw_remote_id(&ws.workspace_id) {
            return false;
        }
    }
    for s in sessions {
        if !is_valid_raw_remote_id(&s.session_id) || !is_valid_raw_remote_id(&s.workspace_id) {
            return false;
        }
        if let Some(ref parent) = s.parent_session_id
            && !is_valid_raw_remote_id(parent)
        {
            return false;
        }
    }
    for a in attentions {
        if !is_valid_raw_remote_id(&a.attention_id) || !is_valid_raw_remote_id(&a.workspace_id) {
            return false;
        }
        if !a.session_id.is_empty() && !is_valid_raw_remote_id(&a.session_id) {
            return false;
        }
    }
    true
}

fn validate_forward_event_ids(event: &PeerForwardEvent) -> bool {
    match event {
        PeerForwardEvent::SessionUpdated { session } => {
            is_valid_raw_remote_id(&session.session_id)
                && is_valid_raw_remote_id(&session.workspace_id)
                && session
                    .parent_session_id
                    .as_deref()
                    .is_none_or(is_valid_raw_remote_id)
        }
        PeerForwardEvent::SessionDeleted { session_id }
        | PeerForwardEvent::AgentEvent { session_id, .. } => is_valid_raw_remote_id(session_id),
        PeerForwardEvent::AttentionUpdated { item } => {
            is_valid_raw_remote_id(&item.attention_id)
                && is_valid_raw_remote_id(&item.workspace_id)
                && (item.session_id.is_empty() || is_valid_raw_remote_id(&item.session_id))
        }
        PeerForwardEvent::WorkspacesChanged => true,
    }
}

fn prune_expired_relayed_rpcs_locked(
    relayed: &mut HashMap<String, RelayedRpcEntry>,
    now_ms: u64,
) -> Vec<RelayedRpcEntry> {
    let timeout_ms = u64::try_from(PEER_RPC_TIMEOUT.as_millis()).unwrap_or(30_000);
    let expired_keys: Vec<String> = relayed
        .iter()
        .filter(|(_, entry)| now_ms.saturating_sub(entry.created_at_ms) >= timeout_ms)
        .map(|(k, _)| k.clone())
        .collect();
    let mut expired = Vec::with_capacity(expired_keys.len());
    for key in expired_keys {
        if let Some(entry) = relayed.remove(&key) {
            expired.push(entry);
        }
    }
    expired
}

fn serialize_outbound_peer_frame(frame: PeerWireFrame) -> Option<String> {
    let Ok(text) = serde_json::to_string(&frame) else {
        return None;
    };
    if text.len() <= MAX_PEER_WS_MESSAGE_BYTES {
        return Some(text);
    }

    match frame {
        PeerWireFrame::RpcResponse {
            request_id,
            from_peer_id,
            target_peer_id,
            ..
        } => {
            warn!(
                request_id = %request_id,
                bytes = text.len(),
                limit = MAX_PEER_WS_MESSAGE_BYTES,
                "outbound peer RpcResponse exceeded max frame size; replacing with error response"
            );
            let fallback = PeerWireFrame::RpcResponse {
                request_id,
                from_peer_id,
                target_peer_id,
                result: None,
                error: Some(JsonRpcError {
                    code: ErrorCode::InvalidParams,
                    message: format!(
                        "peer RPC response exceeds maximum frame size ({MAX_PEER_WS_MESSAGE_BYTES} bytes)"
                    ),
                    data: None,
                }),
            };
            serde_json::to_string(&fallback)
                .ok()
                .filter(|s| s.len() <= MAX_PEER_WS_MESSAGE_BYTES)
        }
        other => {
            warn!(
                bytes = text.len(),
                limit = MAX_PEER_WS_MESSAGE_BYTES,
                frame = ?std::mem::discriminant(&other),
                "dropping oversized outbound peer WS frame to preserve tunnel"
            );
            None
        }
    }
}

fn lan_listener_bind_ips(allow_non_loopback: bool) -> (Ipv4Addr, Ipv6Addr) {
    if allow_non_loopback {
        (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED)
    } else {
        (Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST)
    }
}

fn bind_ipv6_only_listener(bind_ip: Ipv6Addr, port: u16) -> Option<TcpListener> {
    let socket = match socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) {
        Ok(s) => s,
        Err(err) => {
            debug!(port, "IPv6 socket creation skipped for LAN listener: {err}");
            return None;
        }
    };
    if let Err(err) = socket.set_only_v6(true) {
        debug!(port, "IPV6_V6ONLY setup failed for LAN listener: {err}");
        return None;
    }
    if let Err(err) = socket.set_nonblocking(true) {
        debug!(
            port,
            "IPv6 nonblocking setup failed for LAN listener: {err}"
        );
        return None;
    }
    let addr = SocketAddr::new(IpAddr::V6(bind_ip), port);
    if let Err(err) = socket.bind(&addr.into()) {
        debug!(port, "IPv6 dual-stack bind skipped for LAN listener: {err}");
        return None;
    }
    if let Err(err) = socket.listen(128) {
        debug!(port, "IPv6 listen skipped for LAN listener: {err}");
        return None;
    }
    let std_listener: std::net::TcpListener = socket.into();
    match TcpListener::from_std(std_listener) {
        Ok(listener) => Some(listener),
        Err(err) => {
            debug!(port, "IPv6 tokio TcpListener conversion failed: {err}");
            None
        }
    }
}

async fn bind_lan_listener(
    lan_port: Option<u16>,
    allow_non_loopback: bool,
) -> Result<(TcpListener, Option<TcpListener>, u16), (Option<ErrorKind>, String)> {
    let bind_port = lan_port.unwrap_or(0);
    let (v4_ip, v6_ip) = lan_listener_bind_ips(allow_non_loopback);
    let bind_addr = SocketAddr::new(IpAddr::V4(v4_ip), bind_port);
    crate::ensure_port_not_in_use(bind_port)
        .await
        .map_err(|err| {
            (
                Some(err.kind()),
                format!("failed to bind LAN peer listener on {bind_addr}: {err}"),
            )
        })?;
    let v4_listener = TcpListener::bind(bind_addr).await.map_err(|err| {
        (
            Some(err.kind()),
            format!("failed to bind LAN peer listener on {bind_addr}: {err}"),
        )
    })?;
    let actual_port = v4_listener
        .local_addr()
        .map_err(|err| {
            (
                Some(err.kind()),
                format!("failed to read LAN listener local_addr: {err}"),
            )
        })?
        .port();
    let v6_listener = bind_ipv6_only_listener(v6_ip, actual_port);
    Ok((v4_listener, v6_listener, actual_port))
}

async fn read_response_bytes_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, RpcError> {
    if let Some(len) = resp.content_length()
        && len > u64::try_from(max_bytes).unwrap_or(u64::MAX)
    {
        return Err(RpcError::new(
            ErrorCode::PeerUnavailable,
            format!("peer coordinator response exceeds maximum allowed size ({max_bytes} bytes)"),
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        RpcError::new(
            ErrorCode::PeerUnavailable,
            format!("failed to read peer coordinator response: {err}"),
        )
    })? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(RpcError::new(
                ErrorCode::PeerUnavailable,
                format!(
                    "peer coordinator response exceeds maximum allowed size ({max_bytes} bytes)"
                ),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn validate_peer_join_response(
    join_resp: &PeerJoinResponse,
    local_peer_id: &str,
) -> Result<(), RpcError> {
    let gid = join_resp.group_id.trim();
    if gid.is_empty()
        || gid.chars().count() > 128
        || gid.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(RpcError::new(
            ErrorCode::InternalError,
            "invalid group_id in peer join response",
        ));
    }
    validate_display_label(&join_resp.group_name, "group_name")?;
    if !is_valid_peer_id(&join_resp.owner_peer_id) || join_resp.owner_peer_id == local_peer_id {
        return Err(RpcError::new(
            ErrorCode::InternalError,
            "invalid owner_peer_id in peer join response",
        ));
    }
    validate_display_label(&join_resp.owner_display_name, "owner_display_name")?;
    let tok = join_resp.peer_token.trim();
    if tok.is_empty()
        || tok.len() > 256
        || tok.chars().any(|c| c.is_whitespace() || c.is_control())
        || HeaderValue::from_str(&format!("Bearer {tok}")).is_err()
    {
        return Err(RpcError::new(
            ErrorCode::InternalError,
            "invalid peer_token in peer join response",
        ));
    }
    if join_resp.members.len() > MAX_JOIN_RESPONSE_MEMBERS {
        return Err(RpcError::new(
            ErrorCode::InternalError,
            "too many members in peer join response",
        ));
    }
    for m in &join_resp.members {
        if !is_valid_peer_id(&m.peer_id) {
            return Err(RpcError::new(
                ErrorCode::InternalError,
                "invalid member peer_id in peer join response",
            ));
        }
        validate_display_label(&m.display_name, "member display_name")?;
    }
    Ok(())
}

/// ピア RPC 応答 JSON 内の ID フィールド（`session_id` / `workspace_id` / `parent_session_id` / `attention_id`）を
/// `peer::<peer_id>::<raw_id>` へ再スコープする。
///
/// リモートピアが既に `peer::` で始まる ID や不正な ID を返した場合は `Err(RpcError)` で拒否する。
pub(crate) fn rescope_peer_rpc_result(peer_id: &str, value: Value) -> Result<Value, RpcError> {
    match value {
        Value::Object(mut map) => {
            for (k, v) in map.iter_mut() {
                let is_id_field = matches!(
                    k.as_str(),
                    "session_id" | "workspace_id" | "parent_session_id" | "attention_id"
                );
                if is_id_field {
                    match v {
                        Value::Null => continue,
                        Value::String(raw) => {
                            // ワークスペースレベルの AttentionItem は session_id が空文字列の場合がある。
                            if k == "session_id" && raw.is_empty() {
                                continue;
                            }
                            if !is_valid_raw_remote_id(raw) {
                                return Err(RpcError::new(
                                    ErrorCode::PeerUnavailable,
                                    format!(
                                        "remote peer returned invalid or pre-scoped identifier in '{k}'"
                                    ),
                                ));
                            }
                            *raw = format_peer_scoped_id(peer_id, raw);
                            continue;
                        }
                        _ => {
                            return Err(RpcError::new(
                                ErrorCode::PeerUnavailable,
                                format!("remote peer returned non-string identifier in '{k}'"),
                            ));
                        }
                    }
                }
                let taken = std::mem::replace(v, Value::Null);
                *v = rescope_peer_rpc_result(peer_id, taken)?;
            }
            Ok(Value::Object(map))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(rescope_peer_rpc_result(peer_id, item)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other),
    }
}

// =============================================================================
// 7. URL 検証（SSRF 防御）・招待 URI・スコーピング・LAN IPv4 検出ユーティリティ
// =============================================================================

/// ピアコーディネーター URL の厳格検証・正規化（SSRF / 平文インターネット送信防御）。
pub(crate) fn validate_peer_coordinator_url(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "coordinator URL must not be empty",
        ));
    }

    let parsed = Url::parse(trimmed).map_err(|err| {
        RpcError::new(
            ErrorCode::InvalidParams,
            format!("invalid coordinator URL: {err}"),
        )
    })?;

    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("unsupported coordinator URL scheme: {scheme}"),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "coordinator URL must not contain credentials",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "coordinator URL must not contain query or fragment",
        ));
    }

    let host = parsed.host().ok_or_else(|| {
        RpcError::new(ErrorCode::InvalidParams, "coordinator URL must have a host")
    })?;

    match &host {
        Host::Ipv4(v4) => {
            if is_forbidden_ipv4(*v4) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "coordinator URL points to forbidden link-local or unspecified IPv4 address",
                ));
            }
            if scheme == "http" && !is_allowed_http_ipv4(*v4) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "plaintext http:// coordinator URL is only allowed for private LAN, Tailscale CGNAT, or loopback IPv4",
                ));
            }
        }
        Host::Ipv6(v6) => {
            if is_forbidden_ipv6(*v6) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "coordinator URL points to forbidden link-local or unspecified IPv6 address",
                ));
            }
            if scheme == "http" && !is_allowed_http_ipv6(*v6) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "plaintext http:// coordinator URL is only allowed for loopback or ULA IPv6",
                ));
            }
        }
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "metadata.google.internal"
                || lower.ends_with(".metadata.google.internal")
                || lower == "metadata.goog"
            {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "coordinator URL points to forbidden cloud metadata host",
                ));
            }
            if scheme == "http" && !is_allowed_http_domain(&lower) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "plaintext http:// coordinator URL is not allowed for public Internet hosts; use https://",
                ));
            }
        }
    }

    let normalized = parsed.as_str().trim_end_matches('/').to_owned();
    Ok(normalized)
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    v4.octets()[0] == 0
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
}

fn is_cgnat_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

fn is_allowed_http_ipv4(v4: Ipv4Addr) -> bool {
    v4.is_private() || v4.is_loopback() || is_cgnat_ipv4(v4)
}

fn is_ula_ipv6(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_allowed_http_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !is_forbidden_ipv4(v4) && is_allowed_http_ipv4(v4),
        IpAddr::V6(v6) => !is_forbidden_ipv6(v6) && is_allowed_http_ipv6(v6),
    }
}

fn validate_resolved_peer_ips(
    host_label: &str,
    addrs: &[SocketAddr],
    require_http_allowed_ip: bool,
) -> Result<(), String> {
    if addrs.is_empty() {
        return Err(format!("DNS lookup returned no addresses for {host_label}"));
    }
    for addr in addrs {
        let ip = addr.ip();
        if is_forbidden_ip(ip) {
            return Err(format!("host '{host_label}' resolved to forbidden IP {ip}"));
        }
        if require_http_allowed_ip && !is_allowed_http_ip(ip) {
            return Err(format!(
                "plaintext http/ws host '{host_label}' resolved to non-private IP {ip}"
            ));
        }
    }
    Ok(())
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    let seg = v6.segments();
    let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
    // AWS IPv6 IMDS: fd00:ec2::254
    let is_aws_imds = v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
    // IPv4-mapped IPv6 (::ffff:a.b.c.d)
    let mapped_forbidden = v6.to_ipv4_mapped().is_some_and(is_forbidden_ipv4);
    // IPv4-compatible IPv6 (::a.b.c.d, ::0 と ::1 を除く)
    let compat_forbidden = seg[0..6] == [0, 0, 0, 0, 0, 0]
        && !(seg[6] == 0 && seg[7] <= 1)
        && is_forbidden_ipv4(Ipv4Addr::from(
            (u32::from(seg[6]) << 16) | u32::from(seg[7]),
        ));
    // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052)
    let nat64_forbidden = seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2..6] == [0, 0, 0, 0]
        && is_forbidden_ipv4(Ipv4Addr::from(
            (u32::from(seg[6]) << 16) | u32::from(seg[7]),
        ));
    v6.is_unspecified()
        || v6.is_multicast()
        || is_link_local
        || is_aws_imds
        || mapped_forbidden
        || compat_forbidden
        || nat64_forbidden
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_valid_peer_challenge(raw: &str) -> bool {
    (16..=64).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_peer_challenge(headers: &HeaderMap) -> Option<&str> {
    let mut iter = headers.get_all(PEER_CHALLENGE_HEADER_NAME).iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    let trimmed = first.to_str().ok()?.trim();
    is_valid_peer_challenge(trimmed).then_some(trimmed)
}

fn compute_owner_proof(group_id: &str, nonce: &str) -> String {
    sha256_hex(format!("nexum-peer-owner-v1:{group_id}:{nonce}").as_bytes())
}

fn compute_invite_proof(code_sha256: &str, nonce: &str) -> String {
    sha256_hex(format!("nexum-peer-invite-v1:{code_sha256}:{nonce}").as_bytes())
}

fn compute_revoked_proof(group_id: &str, nonce: &str) -> String {
    sha256_hex(format!("nexum-peer-revoked-v1:{group_id}:{nonce}").as_bytes())
}

fn should_bypass_proxy(target_url: &str) -> bool {
    let Ok(parsed) = Url::parse(target_url) else {
        return false;
    };
    match parsed.host() {
        Some(Host::Ipv4(v4)) => is_allowed_http_ipv4(v4),
        Some(Host::Ipv6(v6)) => is_allowed_http_ipv6(v6),
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            is_allowed_http_domain(&lower)
        }
        None => false,
    }
}

fn build_peer_http_client_pinned(
    target_url: &str,
    pinned_addr: SocketAddr,
    timeout: Duration,
) -> Result<reqwest::Client, RpcError> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Ok(parsed) = Url::parse(target_url)
        && let Some(Host::Domain(domain)) = parsed.host()
    {
        builder = builder.resolve(domain, pinned_addr);
    }
    if should_bypass_proxy(target_url) {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to build HTTP client: {err}"),
        )
    })
}

#[derive(Deserialize)]
struct PeerHealthProbeBody {
    ok: bool,
    group_active: bool,
    #[serde(default)]
    owner_proof: Option<String>,
    #[serde(default)]
    invite_proof: Option<String>,
}

async fn probe_peer_health_at_addr(
    target_url: &str,
    pinned_addr: SocketAddr,
    nonce: &str,
    timeout: Duration,
) -> Option<PeerHealthProbeBody> {
    let client = build_peer_http_client_pinned(target_url, pinned_addr, timeout).ok()?;
    let resp = client
        .get(format!("{target_url}/api/peer/health"))
        .header(PEER_CHALLENGE_HEADER_NAME, nonce)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<PeerHealthProbeBody>().await.ok()
}

struct InvitePreflightResult {
    verified: Vec<(String, SocketAddr)>,
    saw_owner_without_matching_invite: bool,
}

async fn preflight_verify_invite_candidates(
    candidates: &[String],
    invite_code_sha256: &str,
) -> InvitePreflightResult {
    let mut tasks = Vec::with_capacity(candidates.len());
    for url in candidates.iter().cloned() {
        let code_hash = invite_code_sha256.to_owned();
        tasks.push(tokio::spawn(async move {
            let Ok(addrs) = resolve_and_validate_ws_addrs(&url).await else {
                return (None, false);
            };
            let mut saw_owner = false;
            for addr in addrs {
                let Ok(nonce) = generate_random_hex_32() else {
                    continue;
                };
                let Some(body) =
                    probe_peer_health_at_addr(&url, addr, &nonce, PEER_HEALTH_PREFLIGHT_TIMEOUT)
                        .await
                else {
                    continue;
                };
                if !body.ok || !body.group_active {
                    continue;
                }
                let expected = compute_invite_proof(&code_hash, &nonce);
                if body.invite_proof.as_deref().is_some_and(|proof| {
                    auth::constant_time_eq(proof.as_bytes(), expected.as_bytes())
                }) {
                    return (Some((url, addr)), false);
                }
                if body.owner_proof.is_some() {
                    saw_owner = true;
                }
            }
            (None, saw_owner)
        }));
    }

    let mut verified = Vec::new();
    let mut saw_owner_without_matching_invite = false;
    for handle in tasks {
        if let Ok((matched, saw_owner)) = handle.await {
            if let Some(pair) = matched {
                verified.push(pair);
            } else if saw_owner {
                saw_owner_without_matching_invite = true;
            }
        }
    }
    InvitePreflightResult {
        verified,
        saw_owner_without_matching_invite,
    }
}

/// WS 接続前に DNS 解決と SSRF・平文保護検証を行い、接続先の検証済み `SocketAddr` 一覧を返す。
async fn resolve_and_validate_ws_addrs(coordinator_url: &str) -> Result<Vec<SocketAddr>, String> {
    let parsed = Url::parse(coordinator_url).map_err(|err| format!("invalid URL: {err}"))?;
    let require_http_allowed_ip = parsed.scheme() == "http";
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if require_http_allowed_ip { 80 } else { 443 });
    match parsed.host() {
        Some(Host::Ipv4(v4)) => {
            let addr = SocketAddr::new(IpAddr::V4(v4), port);
            validate_resolved_peer_ips(&v4.to_string(), &[addr], require_http_allowed_ip)?;
            Ok(vec![addr])
        }
        Some(Host::Ipv6(v6)) => {
            let addr = SocketAddr::new(IpAddr::V6(v6), port);
            validate_resolved_peer_ips(&v6.to_string(), &[addr], require_http_allowed_ip)?;
            Ok(vec![addr])
        }
        Some(Host::Domain(domain)) => {
            let addrs: Vec<SocketAddr> = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((domain, port)),
            )
            .await
            .map_err(|_| format!("DNS lookup timed out for {domain}"))?
            .map_err(|err| format!("DNS lookup failed for {domain}: {err}"))?
            .collect();
            validate_resolved_peer_ips(domain, &addrs, require_http_allowed_ip)?;
            Ok(addrs)
        }
        None => Err("coordinator URL has no host".to_owned()),
    }
}

enum PeerWsConnectError {
    Unauthorized { verified_revoked: bool },
    Failed(String),
}

async fn connect_peer_ws(
    coordinator_url: &str,
    expected_group_id: &str,
    peer_token: &SecretString,
    ws_config: WebSocketConfig,
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    PeerWsConnectError,
> {
    let addrs = resolve_and_validate_ws_addrs(coordinator_url)
        .await
        .map_err(PeerWsConnectError::Failed)?;
    let ws_url = http_to_ws_peer_url(coordinator_url).map_err(PeerWsConnectError::Failed)?;

    let mut verified_addr_and_stream = None;
    let mut last_err = String::new();

    // Bearer トークン送信前に、同一検証済み SocketAddr 上で Owner の本人性をチャレンジ・レスポンスで検証する。
    for addr in addrs {
        let probe_nonce = match generate_random_hex_32() {
            Ok(n) => n,
            Err(err) => {
                last_err = err;
                continue;
            }
        };
        let Some(health) = probe_peer_health_at_addr(
            coordinator_url,
            addr,
            &probe_nonce,
            PEER_WS_TCP_ADDR_TIMEOUT,
        )
        .await
        else {
            last_err = format!("peer health preflight failed on {addr}");
            continue;
        };
        if !health.ok || !health.group_active {
            last_err = format!("peer group not active on {addr}");
            continue;
        }
        let expected_owner_proof = compute_owner_proof(expected_group_id, &probe_nonce);
        let owner_verified = health.owner_proof.as_deref().is_some_and(|proof| {
            auth::constant_time_eq(proof.as_bytes(), expected_owner_proof.as_bytes())
        });
        if !owner_verified {
            last_err = format!("peer owner identity proof mismatch on {addr}");
            continue;
        }

        match tokio::time::timeout(PEER_WS_TCP_ADDR_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                verified_addr_and_stream = Some(stream);
                break;
            }
            Ok(Err(err)) => {
                last_err = format!("TCP connect to {addr} failed: {err}");
            }
            Err(_) => {
                last_err = format!("TCP connect to {addr} timed out");
            }
        }
    }

    let Some(stream) = verified_addr_and_stream else {
        return Err(PeerWsConnectError::Failed(if last_err.is_empty() {
            "no verified peer coordinator address reachable".to_owned()
        } else {
            last_err
        }));
    };

    let ws_nonce = generate_random_hex_32().map_err(PeerWsConnectError::Failed)?;
    let mut request = ws_url
        .into_client_request()
        .map_err(|err| PeerWsConnectError::Failed(err.to_string()))?;
    let auth_header = HeaderValue::from_str(&format!("Bearer {}", peer_token.expose_secret()))
        .map_err(|err| PeerWsConnectError::Failed(err.to_string()))?;
    request.headers_mut().insert(AUTHORIZATION, auth_header);
    if let Ok(challenge_val) = HeaderValue::from_str(&ws_nonce) {
        request.headers_mut().insert(
            HeaderName::from_static(PEER_CHALLENGE_HEADER_NAME),
            challenge_val,
        );
    }

    tokio_tungstenite::client_async_tls_with_config(request, stream, Some(ws_config), None)
        .await
        .map_err(|err| match err {
            TungsteniteError::Http(resp) if resp.status() == StatusCode::UNAUTHORIZED => {
                let expected_revoked_proof = compute_revoked_proof(expected_group_id, &ws_nonce);
                let verified_revoked = resp
                    .headers()
                    .get(PEER_PROOF_HEADER_NAME)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .is_some_and(|proof| {
                        auth::constant_time_eq(proof.as_bytes(), expected_revoked_proof.as_bytes())
                    });
                PeerWsConnectError::Unauthorized { verified_revoked }
            }
            other => PeerWsConnectError::Failed(other.to_string()),
        })
}

fn is_allowed_http_ipv6(v6: Ipv6Addr) -> bool {
    let mapped_allowed = v6.to_ipv4_mapped().is_some_and(is_allowed_http_ipv4);
    v6.is_loopback() || is_ula_ipv6(v6) || mapped_allowed
}

fn is_allowed_http_domain(lower: &str) -> bool {
    if lower.is_empty() {
        return false;
    }
    if !lower.contains('.') {
        return true;
    }
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".lan")
        || lower.ends_with(".home.arpa")
        || lower.ends_with(".internal")
        || lower.ends_with(".intranet")
        || lower.ends_with(".corp")
        || lower.ends_with(".home")
        || lower.ends_with(".localdomain")
        || lower.ends_with(".priv")
        || lower.ends_with(".vpn")
        || lower.ends_with(".ts.net")
        || lower.ends_with(".netbird.cloud")
        || lower.ends_with(".netbird.selfhosted")
        || lower.ends_with(".zt")
}

fn http_to_ws_peer_url(coordinator_url: &str) -> Result<String, String> {
    let normalized = coordinator_url.trim().trim_end_matches('/');
    if let Some(rest) = normalized.strip_prefix("https://") {
        Ok(format!("wss://{rest}/ws/peer"))
    } else if let Some(rest) = normalized.strip_prefix("http://") {
        Ok(format!("ws://{rest}/ws/peer"))
    } else {
        Err(format!("unsupported coordinator scheme: {coordinator_url}"))
    }
}

#[derive(Serialize, Deserialize)]
struct InviteUriPayload {
    v: u32,
    u: String,
    c: String,
    g: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    urls: Vec<String>,
}

impl fmt::Debug for InviteUriPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteUriPayload")
            .field("v", &self.v)
            .field("u", &self.u)
            .field("c", &"[redacted]")
            .field("g", &self.g)
            .field("urls", &self.urls)
            .finish()
    }
}

fn encode_invite_uri(
    join_url: &str,
    candidate_urls: &[String],
    invite_code: &str,
    group_name: &str,
) -> Result<String, RpcError> {
    let urls = merge_candidate_urls(&[join_url.to_owned()], candidate_urls, MAX_INVITE_URI_URLS);
    let payload = InviteUriPayload {
        v: 1,
        u: join_url.to_owned(),
        c: invite_code.to_owned(),
        g: group_name.to_owned(),
        urls,
    };
    let bytes = serde_json::to_vec(&payload).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to encode invite URI: {err}"),
        )
    })?;
    Ok(format!(
        "{INVITE_URI_PREFIX}{}",
        BASE64_URL_NO_PAD.encode(bytes)
    ))
}

fn decode_invite_uri(raw: &str) -> Result<InviteUriPayload, RpcError> {
    let trimmed = raw.trim();
    let encoded = trimmed
        .strip_prefix(INVITE_URI_PREFIX)
        .or_else(|| trimmed.strip_prefix(INVITE_URI_LEGACY_PREFIX))
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::PeerInviteInvalid,
                "invite URI must start with nexum-group://",
            )
        })?;
    let trimmed_b64 = encoded.trim_end_matches('=');
    let bytes = BASE64_URL_NO_PAD.decode(trimmed_b64).map_err(|_| {
        RpcError::new(
            ErrorCode::PeerInviteInvalid,
            "invite URI contains invalid base64url payload",
        )
    })?;
    let payload: InviteUriPayload = serde_json::from_slice(&bytes).map_err(|_| {
        RpcError::new(
            ErrorCode::PeerInviteInvalid,
            "invite URI contains invalid JSON payload",
        )
    })?;
    if payload.v != 1 || payload.u.trim().is_empty() || payload.c.trim().is_empty() {
        return Err(RpcError::new(
            ErrorCode::PeerInviteInvalid,
            "invite URI payload is incomplete or unsupported version",
        ));
    }
    Ok(payload)
}

/// `SecretStore::validate_provider_id` 準拠（`^[a-z0-9][a-z0-9_-]{0,63}$`）のピアトークンキーを生成する。
pub(crate) fn peer_token_secret_key(group_id: &str) -> String {
    let digest = Sha256::digest(format!("peer_group:{group_id}:token").as_bytes());
    format!("peer_group_{}", hex::encode(&digest[..16]))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

fn generate_random_hex_32() -> Result<String, String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).map_err(|err| format!("CSPRNG failed: {err}"))?;
    Ok(hex::encode(buf))
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let mut iter = headers.get_all(AUTHORIZATION).iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?.trim();
    let token = raw.strip_prefix("Bearer ")?.trim();
    if token.is_empty() || token.len() > 256 {
        None
    } else {
        Some(token)
    }
}

fn validate_display_label(raw: &str, field_name: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("{field_name} must not be empty"),
        ));
    }
    if trimmed.chars().count() > MAX_LABEL_CHARS {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("{field_name} must be at most {MAX_LABEL_CHARS} characters"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("{field_name} must not contain control characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn default_local_display_name() -> String {
    sysinfo::System::host_name()
        .ok()
        .map(|raw| {
            raw.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .chars()
                .take(MAX_LABEL_CHARS)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Desktop".to_owned())
}

/// 優先度付き候補 URL リストを重複排除・上限付きでマージする。
fn merge_candidate_urls(primary: &[String], secondary: &[String], limit: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(limit.min(primary.len() + secondary.len()));
    for raw in primary.iter().chain(secondary.iter()) {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// `MembersSync` 受信時の候補 URL マージ。
/// 現在の接続成功 URL（先頭）を維持しつつ、最新の Owner 通知候補を旧候補より優先して上限内に収める。
fn merge_members_sync_candidates(
    current: &[String],
    incoming: &[String],
    limit: usize,
) -> Vec<String> {
    let Some(head) = current.first() else {
        return merge_candidate_urls(incoming, &[], limit);
    };
    let rest = &current[1..];
    let prioritized = merge_candidate_urls(std::slice::from_ref(head), incoming, limit);
    merge_candidate_urls(&prioritized, rest, limit)
}

/// Owner の広告候補 URL を優先度順（`public_url` → 明示 `candidate_urls` → 検出済みローカル URL）で構築する。
fn build_advertised_candidate_urls(
    public_url: Option<&str>,
    explicit_candidates: &[String],
    detected_urls: &[String],
    limit: usize,
) -> Vec<String> {
    let mut primary = Vec::with_capacity(1 + explicit_candidates.len());
    if let Some(pub_url) = public_url.map(str::trim).filter(|s| !s.is_empty()) {
        primary.push(pub_url.to_owned());
    }
    primary.extend(explicit_candidates.iter().cloned());
    merge_candidate_urls(&primary, detected_urls, limit)
}

fn is_valid_rfc1123_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("localhost") {
        return false;
    }
    trimmed.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn hostname_candidate_urls(raw_hostname: &str, port: u16) -> Vec<String> {
    let host = raw_hostname
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if !is_valid_rfc1123_hostname(&host) || !is_allowed_http_domain(&host) {
        return Vec::new();
    }
    let mut urls = vec![format!("http://{host}:{port}")];
    if !host.contains('.') {
        urls.push(format!("http://{host}.local:{port}"));
    }
    urls
}

fn rank_local_endpoint_urls(
    v4_addrs: &BTreeSet<Ipv4Addr>,
    default_route_v4: Option<Ipv4Addr>,
    v6_addrs: &BTreeSet<Ipv6Addr>,
    hostname: Option<&str>,
    port: u16,
) -> Vec<String> {
    let mut cgnat = Vec::new();
    let mut default_rfc1918 = Vec::new();
    let mut other_rfc1918 = Vec::new();

    for &ip in v4_addrs {
        if is_forbidden_ipv4(ip) || ip.is_loopback() || !is_allowed_http_ipv4(ip) {
            continue;
        }
        let url = format!("http://{ip}:{port}");
        if is_cgnat_ipv4(ip) {
            cgnat.push(url);
        } else if default_route_v4 == Some(ip) {
            default_rfc1918.push(url);
        } else {
            other_rfc1918.push(url);
        }
    }

    let mut ula_v6 = Vec::new();
    for &ip in v6_addrs {
        if is_forbidden_ipv6(ip) || ip.is_loopback() || ip.to_ipv4_mapped().is_some() {
            continue;
        }
        if is_ula_ipv6(ip) {
            ula_v6.push(format!("http://[{ip}]:{port}"));
        }
    }

    let host_urls = hostname
        .map(|h| hostname_candidate_urls(h, port))
        .unwrap_or_default();

    let mut combined = Vec::with_capacity(
        cgnat.len() + default_rfc1918.len() + other_rfc1918.len() + ula_v6.len() + host_urls.len(),
    );
    combined.extend(cgnat);
    combined.extend(default_rfc1918);
    combined.extend(other_rfc1918);
    combined.extend(ula_v6);
    combined.extend(host_urls);
    merge_candidate_urls(&combined, &[], MAX_CANDIDATE_URLS)
}

/// `unsafe` なしでローカル到達可能アドレス（`sysinfo::Networks`・ホスト名 OS 解決・UDP ルートプローブ）を
/// 統合列挙し、優先度順の URL 一覧を返す。
async fn detect_local_reachable_urls(port: u16) -> Vec<String> {
    let mut v4_addrs = BTreeSet::new();
    let mut v6_addrs = BTreeSet::new();
    let mut default_route_v4 = None;

    // 1. sysinfo::Networks で全 NIC（VPN/仮想インタフェース含む）の IP を収集
    if let Ok(networks) = sysinfo::Networks::new_with_refreshed_list() {
        for (_if_name, data) in &networks {
            for ip_net in data.ip_networks() {
                match ip_net.addr {
                    IpAddr::V4(v4) => {
                        v4_addrs.insert(v4);
                    }
                    IpAddr::V6(v6) => {
                        v6_addrs.insert(v6);
                    }
                }
            }
        }
    }

    // 2. ローカルホスト名の OS 名前解決（Windows の L3 Wintun/Tailscale/WireGuard アダプタを含む）
    // macOS / Linux では sysinfo::Networks (getifaddrs) と UDP ルートプローブで全 NIC を即座に取得できるため、
    // mDNS (.local) 解決ハングを防ぐ目的で Windows に限定し非同期 250ms 上限を設ける。
    let host_name = sysinfo::System::host_name().ok();
    #[cfg(target_os = "windows")]
    if let Some(ref host) = host_name
        && let Ok(Ok(iter)) = tokio::time::timeout(
            Duration::from_millis(250),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
    {
        for sock_addr in iter {
            match sock_addr.ip() {
                IpAddr::V4(v4) => {
                    v4_addrs.insert(v4);
                }
                IpAddr::V6(v6) => {
                    v6_addrs.insert(v6);
                }
            }
        }
    }

    // 3. 拡張 UDP ルートプローブ（デフォルトルート + CGNAT + RFC1918 + IPv6 ULA）
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("192.0.2.1:80").is_ok()
        && let Ok(SocketAddr::V4(addr)) = sock.local_addr()
    {
        let ip = *addr.ip();
        if !is_forbidden_ipv4(ip) && !ip.is_loopback() && is_allowed_http_ipv4(ip) {
            default_route_v4 = Some(ip);
            v4_addrs.insert(ip);
        }
    }
    for target in [
        "100.64.0.1:80",
        "100.100.100.100:80",
        "10.255.255.255:1",
        "172.16.0.1:80",
        "192.168.0.1:80",
    ] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(target).is_ok()
            && let Ok(SocketAddr::V4(addr)) = sock.local_addr()
        {
            v4_addrs.insert(*addr.ip());
        }
    }
    for target in ["[fd00::1]:80", "[fc00::1]:80"] {
        if let Ok(sock) = UdpSocket::bind("[::]:0")
            && sock.connect(target).is_ok()
            && let Ok(SocketAddr::V6(addr)) = sock.local_addr()
        {
            v6_addrs.insert(*addr.ip());
        }
    }

    rank_local_endpoint_urls(
        &v4_addrs,
        default_route_v4,
        &v6_addrs,
        host_name.as_deref(),
        port,
    )
}

fn scope_workspace_record(peer_id: &str, ws: &WorkspaceRecord) -> WorkspaceRecord {
    let mut cloned = ws.clone();
    if !cloned.workspace_id.starts_with(PEER_ID_PREFIX) {
        cloned.workspace_id = format_peer_scoped_id(peer_id, &cloned.workspace_id);
    }
    cloned
}

fn scope_session_summary(peer_id: &str, session: &SessionSummary) -> SessionSummary {
    let mut cloned = session.clone();
    if !cloned.session_id.starts_with(PEER_ID_PREFIX) {
        cloned.session_id = format_peer_scoped_id(peer_id, &cloned.session_id);
    }
    if !cloned.workspace_id.starts_with(PEER_ID_PREFIX) {
        cloned.workspace_id = format_peer_scoped_id(peer_id, &cloned.workspace_id);
    }
    if let Some(ref mut parent_id) = cloned.parent_session_id
        && !parent_id.starts_with(PEER_ID_PREFIX)
    {
        *parent_id = format_peer_scoped_id(peer_id, parent_id);
    }
    cloned
}

fn scope_attention_item(peer_id: &str, item: &AttentionItem) -> AttentionItem {
    let mut cloned = item.clone();
    if !cloned.attention_id.starts_with(PEER_ID_PREFIX) {
        cloned.attention_id = format_peer_scoped_id(peer_id, &cloned.attention_id);
    }
    if !cloned.workspace_id.starts_with(PEER_ID_PREFIX) {
        cloned.workspace_id = format_peer_scoped_id(peer_id, &cloned.workspace_id);
    }
    if !cloned.session_id.is_empty() && !cloned.session_id.starts_with(PEER_ID_PREFIX) {
        cloned.session_id = format_peer_scoped_id(peer_id, &cloned.session_id);
    }
    cloned
}

/// テスト・補助用の簡易エラー JSON ビルダー（未使用警告を避けるため `#[cfg(test)]` 内で利用）。
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coordinator_urlのssrf検証と平文http制限が機能する() {
        // 許可される URL
        assert_eq!(
            validate_peer_coordinator_url("https://desktop.tailnet.ts.net/").unwrap(),
            "https://desktop.tailnet.ts.net"
        );
        assert_eq!(
            validate_peer_coordinator_url("http://192.168.1.10:39200").unwrap(),
            "http://192.168.1.10:39200"
        );
        assert_eq!(
            validate_peer_coordinator_url("http://10.0.0.5:8080").unwrap(),
            "http://10.0.0.5:8080"
        );
        assert_eq!(
            validate_peer_coordinator_url("http://100.64.12.34:39200").unwrap(),
            "http://100.64.12.34:39200"
        );
        assert_eq!(
            validate_peer_coordinator_url("http://127.0.0.1:39200").unwrap(),
            "http://127.0.0.1:39200"
        );
        assert_eq!(
            validate_peer_coordinator_url("http://my-pc.local:39200").unwrap(),
            "http://my-pc.local:39200"
        );

        // 拒否される URL
        assert!(validate_peer_coordinator_url("http://example.com").is_err());
        assert!(validate_peer_coordinator_url("http://8.8.8.8:8080").is_err());
        assert!(validate_peer_coordinator_url("http://169.254.169.254").is_err());
        assert!(validate_peer_coordinator_url("https://169.254.169.254").is_err());
        assert!(validate_peer_coordinator_url("https://metadata.google.internal").is_err());
        assert!(validate_peer_coordinator_url("https://user:pass@example.com").is_err());
        assert!(validate_peer_coordinator_url("https://example.com?foo=bar").is_err());
        assert!(validate_peer_coordinator_url("https://example.com#frag").is_err());
        assert!(validate_peer_coordinator_url("ftp://192.168.1.10").is_err());
    }

    #[test]
    fn 招待uriのエンコードとデコードが往復一致する() {
        let candidates = vec![
            "http://192.168.1.10:39200".to_owned(),
            "http://100.64.1.2:39200".to_owned(),
            "http://[fd00::1]:39200".to_owned(),
        ];
        let uri = encode_invite_uri(
            "http://192.168.1.10:39200",
            &candidates,
            "abc123",
            "My Group",
        )
        .unwrap();
        assert!(uri.starts_with("nexum-group://"));
        let decoded = decode_invite_uri(&uri).unwrap();
        assert_eq!(decoded.v, 1);
        assert_eq!(decoded.u, "http://192.168.1.10:39200");
        assert_eq!(decoded.c, "abc123");
        assert_eq!(decoded.g, "My Group");
        assert_eq!(decoded.urls, candidates);

        // レガシー接頭辞も許容する
        let legacy = uri.replacen("nexum-group://", "nexum-peer://", 1);
        assert_eq!(decode_invite_uri(&legacy).unwrap().c, "abc123");

        // urls フィールドを持たない旧形式 InviteUriPayload との後方互換
        let old_json = r#"{"v":1,"u":"http://192.168.1.10:39200","c":"oldcode","g":"Legacy"}"#;
        let old_uri = format!(
            "{INVITE_URI_PREFIX}{}",
            BASE64_URL_NO_PAD.encode(old_json.as_bytes())
        );
        let decoded_old = decode_invite_uri(&old_uri).unwrap();
        assert_eq!(decoded_old.u, "http://192.168.1.10:39200");
        assert_eq!(decoded_old.c, "oldcode");
        assert!(decoded_old.urls.is_empty());
    }

    #[test]
    fn 透過ピアrpcパラメータの書き換えとクロス不整合拒否が機能する() {
        let params = Some(json!({
            "workspace_id": "peer::pc2::__scratch__",
            "driver_id": "mock"
        }));
        let (peer_id, rewritten) = extract_and_rewrite_peer_rpc_params("session.create", &params)
            .unwrap()
            .unwrap();
        assert_eq!(peer_id, "pc2");
        assert!(rewritten.get("workspace_id").is_none());

        let mismatched = Some(json!({
            "workspace_id": "peer::pc_a::ws-1",
            "session_id": "peer::pc_b::sess-1",
            "path": "README.md"
        }));
        let err = extract_and_rewrite_peer_rpc_params("fs.read_file", &mismatched).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParams);
    }

    #[test]
    fn secret_storeキー名がvalidate_provider_id準拠である() {
        let key = peer_token_secret_key("pgrp_UPPER-1234567890");
        assert!(nexum_core::secrets::validate_provider_id(&key).is_ok());
    }

    #[test]
    fn 期限切れ招待コードとレート制限超過が拒否される() {
        let limiter = PeerJoinRateLimiter::new(2, 60_000);
        assert!(limiter.check_and_record("127.0.0.1", 1_000).is_ok());
        assert!(limiter.check_and_record("127.0.0.1", 2_000).is_ok());
        assert!(limiter.check_and_record("127.0.0.1", 3_000).is_err());
        // ウィンドウ経過後は再試行可能
        assert!(limiter.check_and_record("127.0.0.1", 62_000).is_ok());
    }

    #[test]
    fn ssrf防御がipv4_0帯域とipv6_imds_互換_nat64をすべて拒否する() {
        // IPv4: 0.0.0.0/8 は禁止
        assert!(is_forbidden_ipv4(Ipv4Addr::new(0, 0, 0, 0)));
        assert!(is_forbidden_ipv4(Ipv4Addr::new(0, 12, 34, 56)));
        assert!(!is_forbidden_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(validate_peer_coordinator_url("http://0.0.0.0:39200").is_err());
        assert!(validate_peer_coordinator_url("https://0.1.2.3:39200").is_err());

        // IPv6: AWS IMDS (fd00:ec2::254), IPv4互換 (::169.254.169.254), NAT64 (64:ff9b::a9fe:a9fe)
        let aws_imds: Ipv6Addr = "fd00:ec2::254".parse().unwrap();
        let compat_imds: Ipv6Addr = "::169.254.169.254".parse().unwrap();
        let nat64_imds: Ipv6Addr = "64:ff9b::a9fe:a9fe".parse().unwrap();
        let nat64_zero: Ipv6Addr = "64:ff9b::0:0".parse().unwrap();
        let loopback_v6: Ipv6Addr = "::1".parse().unwrap();

        assert!(is_forbidden_ipv6(aws_imds));
        assert!(is_forbidden_ipv6(compat_imds));
        assert!(is_forbidden_ipv6(nat64_imds));
        assert!(is_forbidden_ipv6(nat64_zero));
        assert!(!is_forbidden_ipv6(loopback_v6));

        assert!(validate_peer_coordinator_url("http://[fd00:ec2::254]").is_err());
        assert!(validate_peer_coordinator_url("https://[fd00:ec2::254]").is_err());
        assert!(validate_peer_coordinator_url("https://[::169.254.169.254]").is_err());
        assert!(validate_peer_coordinator_url("https://[64:ff9b::a9fe:a9fe]").is_err());
        assert!(validate_peer_coordinator_url("http://[::1]:39200").is_ok());
    }

    #[test]
    fn 生id検証とrescopeがpeer接頭辞付きconfused_deputyを拒否する() {
        assert!(is_valid_raw_remote_id("ws_abc-123"));
        assert!(!is_valid_raw_remote_id(""));
        assert!(!is_valid_raw_remote_id("peer::victim::ws-1"));
        assert!(!is_valid_raw_remote_id("ws with space"));
        assert!(!is_valid_raw_remote_id("ws\nnewline"));

        // 正常応答は再スコープされる
        let ok_res = rescope_peer_rpc_result(
            "pc2",
            json!({
                "session_id": "sess-1",
                "workspace_id": "ws-1",
                "parent_session_id": null,
                "nested": { "attention_id": "att-1", "session_id": "" }
            }),
        )
        .unwrap();
        assert_eq!(ok_res["session_id"], "peer::pc2::sess-1");
        assert_eq!(ok_res["workspace_id"], "peer::pc2::ws-1");
        assert!(ok_res["parent_session_id"].is_null());
        assert_eq!(ok_res["nested"]["attention_id"], "peer::pc2::att-1");
        assert_eq!(ok_res["nested"]["session_id"], "");

        // 既に peer:: が付いた ID を返す悪意ある応答は拒否される
        let poisoned = json!({
            "session_id": "peer::victim::sess-99",
            "workspace_id": "ws-1"
        });
        let err = rescope_peer_rpc_result("pc2", poisoned).unwrap_err();
        assert_eq!(err.code, ErrorCode::PeerUnavailable);
    }

    #[test]
    fn 透過ルーティングの追加フィールド書き換えと不整合拒否が機能する() {
        // session.create: workspace_id + parent_session_id 同一ピア
        let params = Some(json!({
            "workspace_id": "peer::pc2::ws-1",
            "parent_session_id": "peer::pc2::sess-parent",
            "driver_id": "mock"
        }));
        let (peer_id, rewritten) = extract_and_rewrite_peer_rpc_params("session.create", &params)
            .unwrap()
            .unwrap();
        assert_eq!(peer_id, "pc2");
        assert_eq!(rewritten["workspace_id"], "ws-1");
        assert_eq!(rewritten["parent_session_id"], "sess-parent");

        // session.create: parent_session_id が別ピアなら拒否
        let cross = Some(json!({
            "workspace_id": "peer::pc2::ws-1",
            "parent_session_id": "peer::pc3::sess-parent"
        }));
        assert_eq!(
            extract_and_rewrite_peer_rpc_params("session.create", &cross)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParams
        );

        // session.list: workspace_id
        let list_params = Some(json!({ "workspace_id": "peer::pc2::ws-1" }));
        let (p_list, rw_list) = extract_and_rewrite_peer_rpc_params("session.list", &list_params)
            .unwrap()
            .unwrap();
        assert_eq!(p_list, "pc2");
        assert_eq!(rw_list["workspace_id"], "ws-1");

        // session.search: アローリスト許可（Viewer は拒否）+ workspace_id 書き換え + hits 再スコープ
        assert!(is_allowed_peer_rpc_method("session.search"));
        assert!(!is_viewer_allowed_peer_rpc_method("session.search"));
        let search_params = Some(json!({
            "workspace_id": "peer::pc2::ws-1",
            "query": "needle",
            "limit": 10
        }));
        let (p_search, rw_search) =
            extract_and_rewrite_peer_rpc_params("session.search", &search_params)
                .unwrap()
                .unwrap();
        assert_eq!(p_search, "pc2");
        assert_eq!(rw_search["workspace_id"], "ws-1");
        assert_eq!(rw_search["query"], "needle");
        let rescoped_search = rescope_peer_rpc_result(
            "pc2",
            json!({
                "hits": [{
                    "session_id": "sess-dup",
                    "workspace_id": "ws-1",
                    "session_title": "Search Target",
                    "turn_id": "turn-1",
                    "role": "assistant",
                    "snippet": "matched needle",
                    "seq_id": 5,
                    "created_at_ms": 1_700_000_000_000u64
                }]
            }),
        )
        .unwrap();
        assert_eq!(
            rescoped_search["hits"][0]["session_id"],
            "peer::pc2::sess-dup"
        );
        assert_eq!(
            rescoped_search["hits"][0]["workspace_id"],
            "peer::pc2::ws-1"
        );

        // attention.list: workspace_id + session_id
        let att_params = Some(json!({
            "workspace_id": "peer::pc2::ws-1",
            "session_id": "peer::pc2::sess-1"
        }));
        let (p_att, rw_att) = extract_and_rewrite_peer_rpc_params("attention.list", &att_params)
            .unwrap()
            .unwrap();
        assert_eq!(p_att, "pc2");
        assert_eq!(rw_att["workspace_id"], "ws-1");
        assert_eq!(rw_att["session_id"], "sess-1");

        // session.restart: アローリスト許可 + session_id 書き換え
        assert!(is_allowed_peer_rpc_method(rpc_methods::SESSION_RESTART));
        let restart_params = Some(json!({ "session_id": "peer::pc2::sess-9" }));
        let (p_restart, rw_restart) =
            extract_and_rewrite_peer_rpc_params(rpc_methods::SESSION_RESTART, &restart_params)
                .unwrap()
                .unwrap();
        assert_eq!(p_restart, "pc2");
        assert_eq!(rw_restart["session_id"], "sess-9");
    }

    #[test]
    fn 内部秘密構造体のdebug出力が秘匿され巨大rpc応答がエラー差し替えされる() {
        let req = PeerJoinRequest {
            invite_code: "secret-invite-code-xyz".to_owned(),
            peer_id: "peer-1".to_owned(),
            display_name: "PC".to_owned(),
            expected_role: Some(PeerGroupRole::Member),
            client_only: false,
        };
        let req_dbg = format!("{req:?}");
        assert!(!req_dbg.contains("secret-invite-code-xyz"));
        assert!(req_dbg.contains("[redacted]"));

        let resp = PeerJoinResponse {
            group_id: "pgrp_1".to_owned(),
            group_name: "G".to_owned(),
            owner_peer_id: "peer-owner".to_owned(),
            owner_display_name: "Owner".to_owned(),
            peer_token: "super-secret-peer-token-123".to_owned(),
            role: PeerGroupRole::Viewer,
            members: Vec::new(),
            candidate_urls: vec!["http://100.64.1.2:39200".to_owned()],
        };
        let resp_dbg = format!("{resp:?}");
        assert!(!resp_dbg.contains("super-secret-peer-token-123"));
        assert!(resp_dbg.contains("[redacted]"));

        let inv = InviteUriPayload {
            v: 1,
            u: "http://127.0.0.1:39200".to_owned(),
            c: "secret-uri-code-999".to_owned(),
            g: "G".to_owned(),
            urls: vec!["http://127.0.0.1:39200".to_owned()],
        };
        let inv_dbg = format!("{inv:?}");
        assert!(!inv_dbg.contains("secret-uri-code-999"));
        assert!(inv_dbg.contains("[redacted]"));

        // 4 MiB 超 RpcResponse はエラー応答に差し替えられる
        let huge_payload = "A".repeat(MAX_PEER_WS_MESSAGE_BYTES + 1024);
        let serialized = serialize_outbound_peer_frame(PeerWireFrame::RpcResponse {
            request_id: "req-huge".to_owned(),
            from_peer_id: "peer-b".to_owned(),
            target_peer_id: "peer-a".to_owned(),
            result: Some(json!({ "blob": huge_payload })),
            error: None,
        })
        .expect("must fallback to error RpcResponse");
        assert!(serialized.len() <= MAX_PEER_WS_MESSAGE_BYTES);
        let parsed: PeerWireFrame = serde_json::from_str(&serialized).unwrap();
        match parsed {
            PeerWireFrame::RpcResponse {
                request_id,
                result,
                error,
                ..
            } => {
                assert_eq!(request_id, "req-huge");
                assert!(result.is_none());
                assert_eq!(error.unwrap().code, ErrorCode::InvalidParams);
            }
            _ => panic!("expected RpcResponse"),
        }
    }

    #[test]
    fn 汎用vpnドメインとシングルラベルホスト名とipv6_ulaが許可され公衆fqdn平文は拒否される() {
        // 許可される平文 http:// URL
        for allowed in [
            "http://100.64.0.1:48200",
            "http://100.127.255.254:48200",
            "http://192.168.10.20:48200",
            "http://10.1.2.3:48200",
            "http://172.16.5.6:48200",
            "http://[fd12:3456:789a::1]:48200",
            "http://[fc00::1]:48200",
            "http://devbox:48200",
            "http://devbox.local:48200",
            "http://host.localhost:48200",
            "http://node.lan:48200",
            "http://box.home.arpa:48200",
            "http://svc.internal:48200",
            "http://app.intranet:48200",
            "http://pc.corp:48200",
            "http://nas.home:48200",
            "http://wk.localdomain:48200",
            "http://peer.priv:48200",
            "http://peer.vpn:48200",
            "http://pc.tail123.ts.net:48200",
            "http://pc.netbird.cloud:48200",
            "http://pc.netbird.selfhosted:48200",
            "http://pc.zt:48200",
        ] {
            assert!(
                validate_peer_coordinator_url(allowed).is_ok(),
                "expected allowed URL: {allowed}"
            );
            assert!(
                should_bypass_proxy(allowed),
                "expected proxy bypass for local/VPN URL: {allowed}"
            );
        }

        // 拒否される平文 http:// 公衆 FQDN・公衆 IP
        for rejected in [
            "http://example.com:48200",
            "http://sub.example.org:48200",
            "http://1.1.1.1:48200",
            "http://[2001:db8::1]:48200",
            "http://[fe80::1]:48200",
        ] {
            assert!(
                validate_peer_coordinator_url(rejected).is_err(),
                "expected rejected URL: {rejected}"
            );
        }

        // HTTPS 公衆 FQDN は許可されプロキシバイパス対象外
        assert!(validate_peer_coordinator_url("https://hub.example.com").is_ok());
        assert!(!should_bypass_proxy("https://hub.example.com"));
    }

    #[test]
    fn dns解決先ip検証がhttp平文のグローバルipと禁止ipを遮断する() {
        let global_v4 = [SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            48200,
        )];
        assert!(validate_resolved_peer_ips("devbox", &global_v4, true).is_err());
        assert!(validate_resolved_peer_ips("hub.example.com", &global_v4, false).is_ok());

        let global_v6 = [SocketAddr::new(
            IpAddr::V6("2001:4860:4860::8888".parse().unwrap()),
            48200,
        )];
        assert!(validate_resolved_peer_ips("devbox", &global_v6, true).is_err());

        let private_and_global = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 48200),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 48200),
        ];
        assert!(validate_resolved_peer_ips("devbox", &private_and_global, true).is_err());

        let private_and_cgnat_and_ula = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 2)), 48200),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 48200),
            SocketAddr::new(IpAddr::V6("fd00::1".parse().unwrap()), 48200),
        ];
        assert!(validate_resolved_peer_ips("devbox", &private_and_cgnat_and_ula, true).is_ok());

        let link_local = [SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            80,
        )];
        assert!(validate_resolved_peer_ips("hub.example.com", &link_local, false).is_err());
    }

    #[test]
    fn ローカルエンドポイント優先順と候補urlマージが正しく機能する() {
        let mut v4 = BTreeSet::new();
        v4.insert(Ipv4Addr::new(192, 168, 1, 50));
        v4.insert(Ipv4Addr::new(10, 0, 0, 2));
        v4.insert(Ipv4Addr::new(100, 64, 10, 20));
        v4.insert(Ipv4Addr::new(169, 254, 1, 2)); // 除外
        v4.insert(Ipv4Addr::new(127, 0, 0, 1)); // 除外

        let mut v6 = BTreeSet::new();
        v6.insert("fd12::1".parse().unwrap());
        v6.insert("fe80::1".parse().unwrap()); // 除外
        v6.insert("::1".parse().unwrap()); // 除外

        let ranked = rank_local_endpoint_urls(
            &v4,
            Some(Ipv4Addr::new(192, 168, 1, 50)),
            &v6,
            Some("My-Workstation"),
            48200,
        );
        assert_eq!(
            ranked,
            vec![
                "http://100.64.10.20:48200",
                "http://192.168.1.50:48200",
                "http://10.0.0.2:48200",
                "http://[fd12::1]:48200",
                "http://my-workstation:48200",
                "http://my-workstation.local:48200",
            ]
        );

        let advertised = build_advertised_candidate_urls(
            Some("https://hub.example.ts.net"),
            &["http://100.64.99.1:48200".to_owned()],
            &ranked,
            4,
        );
        assert_eq!(
            advertised,
            vec![
                "https://hub.example.ts.net",
                "http://100.64.99.1:48200",
                "http://100.64.10.20:48200",
                "http://192.168.1.50:48200",
            ]
        );

        // 不正ホスト名（空白や先頭ハイフン等）は候補に含めない
        assert!(hostname_candidate_urls("-bad-host", 48200).is_empty());
        assert!(hostname_candidate_urls("host name", 48200).is_empty());
        assert!(hostname_candidate_urls("localhost", 48200).is_empty());
    }

    #[test]
    fn members_sync上限到達時に現在接続urlを維持しつつ新owner候補を優先して旧候補を押し出す() {
        let mut current: Vec<String> = (0..MAX_CANDIDATE_URLS)
            .map(|i| format!("http://192.168.1.{}:48200", 10 + i))
            .collect();
        let active_url = current[0].clone();
        let oldest_tail = current[MAX_CANDIDATE_URLS - 1].clone();
        let new_vpn_url = "http://100.64.200.5:48200".to_owned();
        let new_ula_url = "http://[fd00::99]:48200".to_owned();

        let merged = merge_members_sync_candidates(
            &current,
            &[new_vpn_url.clone(), new_ula_url.clone()],
            MAX_CANDIDATE_URLS,
        );
        assert_eq!(merged.len(), MAX_CANDIDATE_URLS);
        assert_eq!(merged[0], active_url);
        assert_eq!(merged[1], new_vpn_url);
        assert_eq!(merged[2], new_ula_url);
        assert!(!merged.contains(&oldest_tail));

        // 既存が空なら incoming をそのまま採用
        current.clear();
        assert_eq!(
            merge_members_sync_candidates(
                &current,
                std::slice::from_ref(&new_vpn_url),
                MAX_CANDIDATE_URLS,
            ),
            vec![new_vpn_url]
        );
    }

    #[test]
    fn チャレンジ検証とowner_invite_revoked各証明のドメイン分離が機能する() {
        assert!(is_valid_peer_challenge("0123456789abcdef"));
        assert!(is_valid_peer_challenge(&"a".repeat(64)));
        assert!(!is_valid_peer_challenge("0123456789abcde")); // 15文字（短すぎ）
        assert!(!is_valid_peer_challenge(&"a".repeat(65))); // 65文字（長すぎ）
        assert!(!is_valid_peer_challenge("0123456789abcdeg")); // 非16進

        let mut headers = HeaderMap::new();
        headers.insert(
            PEER_CHALLENGE_HEADER_NAME,
            HeaderValue::from_static("deadbeef0123456789abcdef01234567"),
        );
        assert_eq!(
            extract_peer_challenge(&headers),
            Some("deadbeef0123456789abcdef01234567")
        );
        headers.insert(
            PEER_CHALLENGE_HEADER_NAME,
            HeaderValue::from_static("not-a-valid-hex!"),
        );
        assert_eq!(extract_peer_challenge(&headers), None);

        let nonce = "deadbeef0123456789abcdef01234567";
        let owner_p = compute_owner_proof("pgrp_1", nonce);
        let revoked_p = compute_revoked_proof("pgrp_1", nonce);
        let invite_p = compute_invite_proof("pgrp_1", nonce);
        // 同一入力でもドメイン分離により互いに一致しない
        assert_ne!(owner_p, revoked_p);
        assert_ne!(owner_p, invite_p);
        assert_ne!(revoked_p, invite_p);
        // 別グループ・別ノンスとも一致しない
        assert_ne!(owner_p, compute_owner_proof("pgrp_2", nonce));
        assert_ne!(
            owner_p,
            compute_owner_proof("pgrp_1", "00000000000000000000000000000000")
        );
    }

    #[test]
    fn viewer宛てのリレーエラーに同梱された結果は破棄する() {
        let error = JsonRpcError {
            code: ErrorCode::PermissionDenied,
            message: "拒否".to_owned(),
            data: None,
        };
        let (result, error) = relay_rpc_response(
            PeerGroupRole::Viewer,
            "workspace.list",
            Some(serde_json::json!({"workspaces": [], "extra": "非公開"})),
            Some(error),
        );
        assert!(result.is_none());
        assert_eq!(error.unwrap().code, ErrorCode::PermissionDenied);
    }

    #[test]
    fn viewer用アローリストとフレーム秘匿およびメンバーフィルタが厳格に機能する() {
        // 許可される最小読み取り RPC（初版 3 種のみ）
        for allowed in ["workspace.list", "session.list", "session.events"] {
            assert!(
                is_viewer_allowed_peer_rpc_method(allowed),
                "viewer should allow {allowed}"
            );
            assert!(
                is_allowed_peer_rpc_method(allowed),
                "viewer-allowed method {allowed} must be subset of peer allowlist"
            );
        }

        // 拒否される変更系 14 種 + worktree.list 含むファイル/未使用読み取り系
        for denied in [
            "worktree.list",
            "session.create",
            "session.send_turn",
            rpc_methods::SESSION_STEER,
            "session.cancel_turn",
            "session.stop",
            rpc_methods::SESSION_RESTART,
            "session.update",
            "session.delete",
            "session.set_completed",
            "session.stage_attachment",
            "attention.resolve",
            "attention.dismiss",
            "worktree.create",
            "worktree.remove",
            "fs.read_file",
            "fs.list_dir",
            "fs.preview_image",
            "worktree.diff",
            "attention.list",
            "driver.list",
            "workspace.search_files",
            "workspace.list_skills",
            "peer_group.create_invite",
            "unknown.method",
        ] {
            assert!(
                !is_viewer_allowed_peer_rpc_method(denied),
                "viewer must deny {denied}"
            );
        }

        // sanitize_agent_event_for_viewer: 機密・内部イベントを確実に除去/マスクする
        assert!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::AttentionRequired {
                turn_id: "t1".to_owned(),
                attention_id: "att-1".to_owned(),
                reason: "secret".to_owned(),
                kind: Some(nexum_contracts::AttentionKind::SecretInput),
                title: Some("API Key".to_owned()),
                description: Some("Secret".to_owned()),
                payload_json: Some("{\"secret\":\"top-secret\"}".to_owned()),
                options: Vec::new(),
            })
            .is_none()
        );
        assert!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::LeaseRequired {
                turn_id: "t1".to_owned(),
                target_id: "ssh-1".to_owned(),
                os_user: "private-user".to_owned(),
                scope: "repo".to_owned(),
            })
            .is_none()
        );
        assert!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::ToolCallOutputDelta {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                delta: "SECRET_ENV=12345".to_owned(),
            })
            .is_none()
        );
        assert!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::ExternalSessionBound {
                external_session_id: "ext-1".to_owned(),
            })
            .is_none()
        );
        assert!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::UsageReported {
                turn_id: Some("t1".to_owned()),
                input_tokens: 10,
                output_tokens: 20,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                cost_microdollars: Some(100),
            })
            .is_none()
        );
        assert_eq!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::ToolCallRequested {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                tool_name: "read_file".to_owned(),
                arguments_json: "{\"path\":\"/secret/.env\"}".to_owned(),
            }),
            Some(NormalizedAgentEvent::ToolCallRequested {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                tool_name: "read_file".to_owned(),
                arguments_json: "{}".to_owned(),
            })
        );
        assert_eq!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::ToolCallCompleted {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                is_error: false,
                summary: Some("/private/path/output.log: SECRET=123".to_owned()),
            }),
            Some(NormalizedAgentEvent::ToolCallCompleted {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                is_error: false,
                summary: None,
            })
        );
        assert_eq!(
            sanitize_agent_event_for_viewer(NormalizedAgentEvent::SessionError {
                code: "internal_error".to_owned(),
                message: "/private/path/secret.key failed".to_owned(),
            }),
            Some(NormalizedAgentEvent::SessionError {
                code: "internal_error".to_owned(),
                message: "session error".to_owned(),
            })
        );

        // filter_members_for_wire は Viewer および client_only 端末を除外し Owner/通常 Member を維持する
        let filtered = filter_members_for_wire(vec![
            PeerMemberSummary {
                peer_id: "pc-owner".to_owned(),
                display_name: "Owner".to_owned(),
                role: PeerGroupRole::Owner,
                is_self: true,
                status: PeerMemberStatus::Online,
                last_seen_at_ms: Some(1),
                workspace_count: 1,
                session_count: 1,
                drivers: Vec::new(),
                client_only: false,
            },
            PeerMemberSummary {
                peer_id: "pc-member".to_owned(),
                display_name: "Member".to_owned(),
                role: PeerGroupRole::Member,
                is_self: false,
                status: PeerMemberStatus::Online,
                last_seen_at_ms: Some(2),
                workspace_count: 0,
                session_count: 0,
                drivers: Vec::new(),
                client_only: false,
            },
            PeerMemberSummary {
                peer_id: "ios-member".to_owned(),
                display_name: "Client Member".to_owned(),
                role: PeerGroupRole::Member,
                is_self: false,
                status: PeerMemberStatus::Online,
                last_seen_at_ms: Some(3),
                workspace_count: 0,
                session_count: 0,
                drivers: Vec::new(),
                client_only: true,
            },
            PeerMemberSummary {
                peer_id: "ios-viewer".to_owned(),
                display_name: "Viewer".to_owned(),
                role: PeerGroupRole::Viewer,
                is_self: false,
                status: PeerMemberStatus::Online,
                last_seen_at_ms: Some(4),
                workspace_count: 0,
                session_count: 0,
                drivers: Vec::new(),
                client_only: true,
            },
        ]);
        assert_eq!(filtered.len(), 2);
        assert!(
            filtered
                .iter()
                .all(|m| m.role != PeerGroupRole::Viewer && !m.client_only)
        );

        // redact_frame_for_viewer は Snapshot の attentions / provider_connections と AttentionUpdated / RpcRequest を落とす
        let sample_attention = AttentionItem {
            attention_id: "att-1".to_owned(),
            workspace_id: "ws-1".to_owned(),
            session_id: "sess-1".to_owned(),
            turn_id: None,
            kind: nexum_contracts::AttentionKind::ToolApproval,
            status: nexum_contracts::AttentionStatus::Pending,
            title: "Approve".to_owned(),
            description: Some("Secret details".to_owned()),
            payload_json: None,
            options: Vec::new(),
            blocked_downstream_count: 0,
            resolution_summary: None,
            created_at_ms: 1,
            resolved_at_ms: None,
        };
        let snap = redact_frame_for_viewer(PeerWireFrame::Snapshot {
            peer_id: "pc-owner".to_owned(),
            peer_name: "Owner".to_owned(),
            workspaces: Vec::new(),
            sessions: Vec::new(),
            drivers: Vec::new(),
            attentions: vec![sample_attention.clone()],
            provider_connections: Some(Vec::new()),
        })
        .expect("snapshot should remain");
        match snap {
            PeerWireFrame::Snapshot {
                attentions,
                provider_connections,
                ..
            } => {
                assert!(attentions.is_empty());
                assert!(provider_connections.is_none());
            }
            other => panic!("unexpected frame: {other:?}"),
        }

        assert!(
            redact_frame_for_viewer(PeerWireFrame::LocalEvent {
                peer_id: "pc-owner".to_owned(),
                peer_name: "Owner".to_owned(),
                event: PeerForwardEvent::AttentionUpdated {
                    item: Box::new(sample_attention),
                },
            })
            .is_none()
        );

        assert!(
            redact_frame_for_viewer(PeerWireFrame::RpcRequest {
                request_id: "req-1".to_owned(),
                from_peer_id: "pc-owner".to_owned(),
                target_peer_id: "ios-viewer".to_owned(),
                method: "session.list".to_owned(),
                params: json!({}),
            })
            .is_none()
        );
    }

    #[test]
    fn 契約互換ゴールデンjsonフィクスチャがワイヤ型のシリアライズと完全一致する() {
        fn assert_golden<T>(fixture_name: &str, raw_json: &str, expected: &T)
        where
            T: Serialize + for<'de> Deserialize<'de>,
        {
            let fixture_value: Value = serde_json::from_str(raw_json)
                .unwrap_or_else(|err| panic!("failed to parse fixture {fixture_name}: {err}"));
            let serialized_value = serde_json::to_value(expected)
                .unwrap_or_else(|err| panic!("failed to serialize expected {fixture_name}: {err}"));
            assert_eq!(
                serialized_value, fixture_value,
                "serialized value diverged from golden fixture {fixture_name}"
            );
            let decoded: T = serde_json::from_value(fixture_value.clone())
                .unwrap_or_else(|err| panic!("failed to decode fixture {fixture_name}: {err}"));
            let reencoded = serde_json::to_value(&decoded)
                .unwrap_or_else(|err| panic!("failed to re-encode fixture {fixture_name}: {err}"));
            assert_eq!(
                reencoded, fixture_value,
                "round-trip diverged for golden fixture {fixture_name}"
            );
        }

        assert_golden(
            "peer_health_response.json",
            include_str!("../tests/fixtures/peer_viewer_wire/peer_health_response.json"),
            &PeerHealthResponse {
                ok: true,
                group_active: true,
                supports_viewer_role: true,
                supports_client_only_member: false,
                owner_proof: Some(
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
                ),
                invite_proof: Some(
                    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_owned(),
                ),
            },
        );

        assert_golden(
            "peer_join_request.json",
            include_str!("../tests/fixtures/peer_viewer_wire/peer_join_request.json"),
            &PeerJoinRequest {
                invite_code: "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
                    .to_owned(),
                peer_id: "viewer-ios-001".to_owned(),
                display_name: "Pocket Viewer".to_owned(),
                expected_role: None,
                client_only: false,
            },
        );

        assert_golden(
            "peer_join_response.json",
            include_str!("../tests/fixtures/peer_viewer_wire/peer_join_response.json"),
            &PeerJoinResponse {
                group_id: "pgrp_demo_001".to_owned(),
                group_name: "Studio Group".to_owned(),
                owner_peer_id: "peer-owner-001".to_owned(),
                owner_display_name: "Desktop Hub".to_owned(),
                peer_token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_owned(),
                role: PeerGroupRole::Viewer,
                members: vec![
                    PeerMemberSummary {
                        peer_id: "peer-owner-001".to_owned(),
                        display_name: "Desktop Hub".to_owned(),
                        role: PeerGroupRole::Owner,
                        is_self: true,
                        status: PeerMemberStatus::Online,
                        last_seen_at_ms: Some(1_700_000_000_000),
                        workspace_count: 1,
                        session_count: 1,
                        drivers: Vec::new(),
                        client_only: false,
                    },
                    PeerMemberSummary {
                        peer_id: "peer-member-002".to_owned(),
                        display_name: "Workstation B".to_owned(),
                        role: PeerGroupRole::Member,
                        is_self: false,
                        status: PeerMemberStatus::Online,
                        last_seen_at_ms: Some(1_700_000_000_500),
                        workspace_count: 0,
                        session_count: 0,
                        drivers: Vec::new(),
                        client_only: false,
                    },
                ],
                candidate_urls: vec![
                    "https://hub.example.test".to_owned(),
                    "http://192.0.2.10:48200".to_owned(),
                ],
            },
        );

        assert_golden(
            "wire_members_sync.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_members_sync.json"),
            &PeerWireFrame::MembersSync {
                group: PeerGroupRecord {
                    group_id: "pgrp_demo_001".to_owned(),
                    name: "Studio Group".to_owned(),
                    role: PeerGroupRole::Owner,
                    coordinator_url: "https://hub.example.test".to_owned(),
                    candidate_urls: vec![
                        "https://hub.example.test".to_owned(),
                        "http://192.0.2.10:48200".to_owned(),
                    ],
                    public_url: Some("https://hub.example.test".to_owned()),
                    lan_enabled: true,
                    lan_port: Some(48200),
                    created_at_ms: 1_700_000_000_000,
                    updated_at_ms: 1_700_000_001_000,
                },
                members: vec![PeerMemberSummary {
                    peer_id: "peer-owner-001".to_owned(),
                    display_name: "Desktop Hub".to_owned(),
                    role: PeerGroupRole::Owner,
                    is_self: true,
                    status: PeerMemberStatus::Online,
                    last_seen_at_ms: Some(1_700_000_001_000),
                    workspace_count: 1,
                    session_count: 1,
                    drivers: Vec::new(),
                    client_only: false,
                }],
            },
        );

        let raw_workspace = WorkspaceRecord {
            workspace_id: "ws-001".to_owned(),
            name: "sample-repo".to_owned(),
            root_path: "/srv/repos/sample-repo".to_owned(),
            is_git_repo: true,
            dock_layout_json: Some("{\"layout\":\"internal\"}".to_owned()),
            sort_order: 0,
            is_collapsed: false,
            is_scratch: None,
            root_missing: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_500,
        };
        let raw_session = SessionSummary {
            session_id: "sess-001".to_owned(),
            workspace_id: "ws-001".to_owned(),
            driver_id: "mock-driver".to_owned(),
            external_session_id: Some("ext-internal-01".to_owned()),
            parent_session_id: None,
            title: "Build status check".to_owned(),
            status: nexum_contracts::SessionStatus::Idle,
            target: ExecutionTarget::Local {
                working_dir: "/srv/repos/sample-repo".to_owned(),
            },
            worktree_path: Some("/srv/repos/sample-repo/.wt".to_owned()),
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
            created_at_ms: 1_700_000_000_100,
            updated_at_ms: 1_700_000_000_600,
        };

        let viewer_snapshot = redact_frame_for_viewer(PeerWireFrame::Snapshot {
            peer_id: "peer-owner-001".to_owned(),
            peer_name: "Desktop Hub".to_owned(),
            workspaces: vec![raw_workspace.clone()],
            sessions: vec![raw_session.clone()],
            drivers: Vec::new(),
            attentions: Vec::new(),
            provider_connections: Some(Vec::new()),
        })
        .expect("redacted snapshot");
        assert_golden(
            "wire_snapshot.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_snapshot.json"),
            &viewer_snapshot,
        );

        let mut running_session = raw_session.clone();
        running_session.status = nexum_contracts::SessionStatus::Running;
        running_session.updated_at_ms = 1_700_000_002_000;
        let viewer_session_updated = redact_frame_for_viewer(PeerWireFrame::LocalEvent {
            peer_id: "peer-owner-001".to_owned(),
            peer_name: "Desktop Hub".to_owned(),
            event: PeerForwardEvent::SessionUpdated {
                session: Box::new(running_session),
            },
        })
        .expect("redacted session updated");
        assert_golden(
            "wire_local_event_session_updated.json",
            include_str!(
                "../tests/fixtures/peer_viewer_wire/wire_local_event_session_updated.json"
            ),
            &viewer_session_updated,
        );

        assert_golden(
            "wire_local_event_session_deleted.json",
            include_str!(
                "../tests/fixtures/peer_viewer_wire/wire_local_event_session_deleted.json"
            ),
            &PeerWireFrame::LocalEvent {
                peer_id: "peer-owner-001".to_owned(),
                peer_name: "Desktop Hub".to_owned(),
                event: PeerForwardEvent::SessionDeleted {
                    session_id: "sess-001".to_owned(),
                },
            },
        );

        assert_golden(
            "wire_local_event_agent_event.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_local_event_agent_event.json"),
            &PeerWireFrame::LocalEvent {
                peer_id: "peer-owner-001".to_owned(),
                peer_name: "Desktop Hub".to_owned(),
                event: PeerForwardEvent::AgentEvent {
                    session_id: "sess-001".to_owned(),
                    seq_id: Some(6),
                    event: NormalizedAgentEvent::TextDelta {
                        turn_id: "turn-001".to_owned(),
                        delta: "Hello from Hub".to_owned(),
                    },
                },
            },
        );

        assert_golden(
            "wire_local_event_workspaces_changed.json",
            include_str!(
                "../tests/fixtures/peer_viewer_wire/wire_local_event_workspaces_changed.json"
            ),
            &PeerWireFrame::LocalEvent {
                peer_id: "peer-owner-001".to_owned(),
                peer_name: "Desktop Hub".to_owned(),
                event: PeerForwardEvent::WorkspacesChanged,
            },
        );

        assert_golden(
            "wire_rpc_request.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_rpc_request.json"),
            &PeerWireFrame::RpcRequest {
                request_id: "prpc-viewer-001".to_owned(),
                from_peer_id: "viewer-ios-001".to_owned(),
                target_peer_id: "peer-owner-001".to_owned(),
                method: "session.events".to_owned(),
                params: json!({
                    "session_id": "sess-001",
                    "limit": 100
                }),
            },
        );

        // 実応答型 + Viewer サニタイズ経路を通して非空 session.events / workspace.list / session.list を検証する
        let raw_events_result = SessionEventsResult {
            events: vec![
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 1,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::UserMessage {
                        turn_id: "turn-001".to_owned(),
                        content: "Summarize the build status".to_owned(),
                        attachments: None,
                    },
                    created_at_ms: 1_700_000_001_000,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 2,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::TurnStarted {
                        turn_id: "turn-001".to_owned(),
                    },
                    created_at_ms: 1_700_000_001_100,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 3,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::ThoughtDelta {
                        turn_id: "turn-001".to_owned(),
                        delta: "Checking latest status".to_owned(),
                    },
                    created_at_ms: 1_700_000_001_200,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 4,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::ToolCallRequested {
                        turn_id: "turn-001".to_owned(),
                        call_id: "call-001".to_owned(),
                        tool_name: "run_tests".to_owned(),
                        arguments_json: "{\"secret\":\"must-be-stripped\"}".to_owned(),
                    },
                    created_at_ms: 1_700_000_001_300,
                },
                // 機密イベント（ToolCallOutputDelta / AttentionRequired / LeaseRequired）はサニタイズで除去される
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 90,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::ToolCallOutputDelta {
                        turn_id: "turn-001".to_owned(),
                        call_id: "call-001".to_owned(),
                        delta: "SECRET_TOKEN=raw".to_owned(),
                    },
                    created_at_ms: 1_700_000_001_350,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 91,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::AttentionRequired {
                        turn_id: "turn-001".to_owned(),
                        attention_id: "att-secret".to_owned(),
                        reason: "approval".to_owned(),
                        kind: Some(nexum_contracts::AttentionKind::ToolApproval),
                        title: Some("Secret".to_owned()),
                        description: Some("Secret".to_owned()),
                        payload_json: Some("{\"secret\":\"hidden\"}".to_owned()),
                        options: Vec::new(),
                    },
                    created_at_ms: 1_700_000_001_360,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 92,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::LeaseRequired {
                        turn_id: "turn-001".to_owned(),
                        target_id: "ssh-host".to_owned(),
                        os_user: "private-user".to_owned(),
                        scope: "repo".to_owned(),
                    },
                    created_at_ms: 1_700_000_001_370,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 5,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::ToolCallCompleted {
                        turn_id: "turn-001".to_owned(),
                        call_id: "call-001".to_owned(),
                        is_error: false,
                        summary: Some("All tests passed".to_owned()),
                    },
                    created_at_ms: 1_700_000_001_400,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 6,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::TextDelta {
                        turn_id: "turn-001".to_owned(),
                        delta: "Build is green.".to_owned(),
                    },
                    created_at_ms: 1_700_000_001_500,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 7,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::TurnFinished {
                        turn_id: "turn-001".to_owned(),
                        stop_reason: nexum_contracts::TurnStopReason::Completed,
                    },
                    created_at_ms: 1_700_000_001_600,
                },
            ],
            has_more: false,
            older_item_count: None,
            oldest_seq_id: Some(1),
            next_after_seq_id: None,
        };
        let sanitized_events = sanitize_viewer_rpc_result(
            "session.events",
            serde_json::to_value(&raw_events_result).expect("serialize raw events"),
        )
        .expect("sanitize session.events");
        assert_golden(
            "wire_rpc_response_ok.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_rpc_response_ok.json"),
            &PeerWireFrame::RpcResponse {
                request_id: "prpc-viewer-001".to_owned(),
                from_peer_id: "peer-owner-001".to_owned(),
                target_peer_id: "viewer-ios-001".to_owned(),
                result: Some(sanitized_events),
                error: None,
            },
        );

        let sanitized_ws_list = sanitize_viewer_rpc_result(
            "workspace.list",
            serde_json::to_value(&WorkspaceListResult {
                workspaces: vec![raw_workspace],
            })
            .expect("serialize workspace.list"),
        )
        .expect("sanitize workspace.list");
        assert_golden(
            "wire_rpc_response_workspace_list.json",
            include_str!(
                "../tests/fixtures/peer_viewer_wire/wire_rpc_response_workspace_list.json"
            ),
            &PeerWireFrame::RpcResponse {
                request_id: "prpc-viewer-ws-001".to_owned(),
                from_peer_id: "peer-owner-001".to_owned(),
                target_peer_id: "viewer-ios-001".to_owned(),
                result: Some(sanitized_ws_list),
                error: None,
            },
        );

        let sanitized_sess_list = sanitize_viewer_rpc_result(
            "session.list",
            serde_json::to_value(&SessionListResult {
                sessions: vec![raw_session],
            })
            .expect("serialize session.list"),
        )
        .expect("sanitize session.list");
        assert_golden(
            "wire_rpc_response_session_list.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_rpc_response_session_list.json"),
            &PeerWireFrame::RpcResponse {
                request_id: "prpc-viewer-sess-001".to_owned(),
                from_peer_id: "peer-owner-001".to_owned(),
                target_peer_id: "viewer-ios-001".to_owned(),
                result: Some(sanitized_sess_list),
                error: None,
            },
        );

        assert_golden(
            "wire_rpc_response_err.json",
            include_str!("../tests/fixtures/peer_viewer_wire/wire_rpc_response_err.json"),
            &PeerWireFrame::RpcResponse {
                request_id: "prpc-viewer-002".to_owned(),
                from_peer_id: "peer-owner-001".to_owned(),
                target_peer_id: "viewer-ios-001".to_owned(),
                result: None,
                error: Some(JsonRpcError {
                    code: ErrorCode::PermissionDenied,
                    message: "method 'session.send_turn' is not allowed for viewer role".to_owned(),
                    data: None,
                }),
            },
        );
    }

    #[test]
    fn サニタイズ後空ページでもnext_after_seq_idが保持されseq_idが転送される() {
        let raw = SessionEventsResult {
            events: vec![
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 21,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::ToolCallOutputDelta {
                        turn_id: "turn-001".to_owned(),
                        call_id: "call-1".to_owned(),
                        delta: "secret output".to_owned(),
                    },
                    created_at_ms: 1_700_000_000_001,
                },
                nexum_contracts::PersistedSessionEvent {
                    seq_id: 25,
                    session_id: "sess-001".to_owned(),
                    turn_id: Some("turn-001".to_owned()),
                    event: NormalizedAgentEvent::LeaseRequired {
                        turn_id: "turn-001".to_owned(),
                        target_id: "ssh-1".to_owned(),
                        os_user: "private".to_owned(),
                        scope: "repo".to_owned(),
                    },
                    created_at_ms: 1_700_000_000_002,
                },
            ],
            has_more: true,
            older_item_count: None,
            oldest_seq_id: Some(21),
            next_after_seq_id: None,
        };
        let sanitized: SessionEventsResult = serde_json::from_value(
            sanitize_viewer_rpc_result(
                "session.events",
                serde_json::to_value(&raw).expect("serialize"),
            )
            .expect("sanitize"),
        )
        .expect("decode");
        assert!(sanitized.events.is_empty());
        assert!(sanitized.has_more);
        assert_eq!(sanitized.next_after_seq_id, Some(25));

        // redact_frame_for_viewer が AgentEvent の seq_id を保持し、旧形式(seq_id 省略)も後方互換でデコードできること
        let frame = redact_frame_for_viewer(PeerWireFrame::LocalEvent {
            peer_id: "peer-owner-001".to_owned(),
            peer_name: "Hub".to_owned(),
            event: PeerForwardEvent::AgentEvent {
                session_id: "sess-001".to_owned(),
                seq_id: Some(42),
                event: NormalizedAgentEvent::ToolCallCompleted {
                    turn_id: "turn-001".to_owned(),
                    call_id: "call-1".to_owned(),
                    is_error: false,
                    summary: Some("should be hidden".to_owned()),
                },
            },
        })
        .expect("agent event should remain");
        match frame {
            PeerWireFrame::LocalEvent {
                event:
                    PeerForwardEvent::AgentEvent {
                        seq_id,
                        event: NormalizedAgentEvent::ToolCallCompleted { summary, .. },
                        ..
                    },
                ..
            } => {
                assert_eq!(seq_id, Some(42));
                assert!(summary.is_none());
            }
            other => panic!("unexpected frame: {other:?}"),
        }

        let legacy: PeerForwardEvent = serde_json::from_value(json!({
            "event_kind": "agent_event",
            "session_id": "sess-001",
            "event": { "kind": "turn_started", "turn_id": "turn-001" }
        }))
        .expect("legacy agent_event without seq_id should decode");
        match legacy {
            PeerForwardEvent::AgentEvent { seq_id, .. } => assert_eq!(seq_id, None),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn 送信キュー満杯時にhubとmemberのresync_pendingが立つ() {
        let storage = nexum_storage::SqliteStorage::open_in_memory()
            .await
            .expect("in-memory sqlite");
        let manager = PeerGroupManager::initialize(&storage)
            .await
            .expect("init manager");

        // Hub -> Peer (Viewer / Member) で TrySendError::Full 発生時に resync_pending が立つこと
        let (v_tx, _v_rx) = mpsc::channel::<PeerWireFrame>(1);
        let v_resync = Arc::new(AtomicBool::new(false));
        let v_notify = Arc::new(Notify::new());
        let (v_rev_tx, _v_rev_rx) = watch::channel(false);
        v_tx.try_send(PeerWireFrame::LocalEvent {
            peer_id: "owner".to_owned(),
            peer_name: "Owner".to_owned(),
            event: PeerForwardEvent::WorkspacesChanged,
        })
        .expect("fill viewer queue");

        let (m_tx, _m_rx) = mpsc::channel::<PeerWireFrame>(1);
        let m_resync = Arc::new(AtomicBool::new(false));
        let m_notify = Arc::new(Notify::new());
        let (m_rev_tx, _m_rev_rx) = watch::channel(false);
        m_tx.try_send(PeerWireFrame::LocalEvent {
            peer_id: "owner".to_owned(),
            peer_name: "Owner".to_owned(),
            event: PeerForwardEvent::WorkspacesChanged,
        })
        .expect("fill member queue");

        {
            let mut conns = manager.hub_connections.write().await;
            conns.insert(
                "viewer-1".to_owned(),
                HubPeerConnection {
                    conn_id: 1,
                    role: PeerGroupRole::Viewer,
                    client_only: true,
                    tx: v_tx,
                    resync_pending: Arc::clone(&v_resync),
                    resync_notify: Arc::clone(&v_notify),
                    revoke_tx: v_rev_tx,
                    cancel: CancellationToken::new(),
                },
            );
            conns.insert(
                "member-1".to_owned(),
                HubPeerConnection {
                    conn_id: 2,
                    role: PeerGroupRole::Member,
                    client_only: false,
                    tx: m_tx,
                    resync_pending: Arc::clone(&m_resync),
                    resync_notify: Arc::clone(&m_notify),
                    revoke_tx: m_rev_tx,
                    cancel: CancellationToken::new(),
                },
            );
        }

        manager
            .broadcast_to_hub_peers(
                PeerWireFrame::LocalEvent {
                    peer_id: "owner".to_owned(),
                    peer_name: "Owner".to_owned(),
                    event: PeerForwardEvent::WorkspacesChanged,
                },
                None,
            )
            .await;
        assert!(v_resync.load(Ordering::Acquire));
        assert!(m_resync.load(Ordering::Acquire));

        // Member -> Hub で TrySendError::Full 発生時に outbound resync_pending が立つこと
        let (out_tx, _out_rx) = mpsc::channel::<PeerWireFrame>(1);
        let out_resync = Arc::new(AtomicBool::new(false));
        let out_notify = Arc::new(Notify::new());
        out_tx
            .try_send(PeerWireFrame::LocalEvent {
                peer_id: "member-1".to_owned(),
                peer_name: "Member".to_owned(),
                event: PeerForwardEvent::WorkspacesChanged,
            })
            .expect("fill outbound queue");
        *manager.outbound_tx.write().await = Some(OutboundHubChannel {
            conn_gen: 1,
            tx: out_tx,
            resync_pending: Arc::clone(&out_resync),
            resync_notify: Arc::clone(&out_notify),
        });

        let sent = manager
            .send_to_hub(PeerWireFrame::LocalEvent {
                peer_id: "member-1".to_owned(),
                peer_name: "Member".to_owned(),
                event: PeerForwardEvent::WorkspacesChanged,
            })
            .await;
        assert!(!sent);
        assert!(out_resync.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn 失効済みまたは旧conn_idのsnapshotとlocal_eventはremote_snapshotsを再汚染しない() {
        let storage = nexum_storage::SqliteStorage::open_in_memory()
            .await
            .expect("in-memory sqlite");
        let events = EventBus::new(storage.clone(), 0);
        let manager = PeerGroupManager::initialize(&storage)
            .await
            .expect("init manager");

        let peer_id = "peer-remote-001".to_owned();
        let (tx, _rx) = mpsc::channel::<PeerWireFrame>(4);
        let (revoke_tx, _revoke_rx) = watch::channel(false);
        {
            let mut conns = manager.hub_connections.write().await;
            conns.insert(
                peer_id.clone(),
                HubPeerConnection {
                    conn_id: 10,
                    role: PeerGroupRole::Member,
                    client_only: false,
                    tx,
                    resync_pending: Arc::new(AtomicBool::new(false)),
                    resync_notify: Arc::new(Notify::new()),
                    revoke_tx,
                    cancel: CancellationToken::new(),
                },
            );
        }

        let make_ws = |ws_id: &str| WorkspaceRecord {
            workspace_id: ws_id.to_owned(),
            name: ws_id.to_owned(),
            root_path: "/tmp/ws".to_owned(),
            is_git_repo: true,
            dock_layout_json: None,
            sort_order: 0,
            is_collapsed: false,
            is_scratch: None,
            root_missing: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        };
        let make_session = |sess_id: &str| SessionSummary {
            session_id: sess_id.to_owned(),
            workspace_id: "ws-active".to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: sess_id.to_owned(),
            status: nexum_contracts::SessionStatus::Idle,
            target: ExecutionTarget::Local {
                working_dir: "/tmp/ws".to_owned(),
            },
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
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        };

        // 有効な conn_id=10 の Snapshot は受理されること
        assert!(
            manager
                .apply_remote_snapshot(
                    &events,
                    CachedPeerSnapshot {
                        peer_id: peer_id.clone(),
                        peer_name: "PC2".to_owned(),
                        workspaces: vec![make_ws("ws-active")],
                        sessions: Vec::new(),
                        drivers: Vec::new(),
                        attentions: Vec::new(),
                        provider_connections: None,
                    },
                    Some(10),
                )
                .await
        );
        assert_eq!(
            manager
                .remote_snapshots
                .read()
                .await
                .get(&peer_id)
                .expect("active snapshot stored")
                .workspaces[0]
                .workspace_id,
            "ws-active"
        );

        // 旧世代 conn_id=9 の Snapshot / LocalEvent は破棄されキャッシュを上書きしないこと
        assert!(
            !manager
                .apply_remote_snapshot(
                    &events,
                    CachedPeerSnapshot {
                        peer_id: peer_id.clone(),
                        peer_name: "PC2-stale".to_owned(),
                        workspaces: vec![make_ws("ws-stale")],
                        sessions: Vec::new(),
                        drivers: Vec::new(),
                        attentions: Vec::new(),
                        provider_connections: None,
                    },
                    Some(9),
                )
                .await
        );
        assert!(
            !manager
                .apply_remote_local_event(
                    &events,
                    &peer_id,
                    "PC2-stale",
                    PeerForwardEvent::SessionUpdated {
                        session: Box::new(make_session("sess-stale")),
                    },
                    Some(9),
                )
                .await
        );
        {
            let snaps = manager.remote_snapshots.read().await;
            let snap = snaps.get(&peer_id).expect("snapshot remains intact");
            assert_eq!(snap.workspaces[0].workspace_id, "ws-active");
            assert!(snap.sessions.is_empty());
        }

        // 失効相当の原子的削除（hub_connections -> remote_snapshots）
        {
            let mut conns = manager.hub_connections.write().await;
            let mut snapshots = manager.remote_snapshots.write().await;
            conns.remove(&peer_id);
            snapshots.remove(&peer_id);
        }

        // 失効直後に遅延到着した conn_id=10 の Snapshot / LocalEvent は破棄され再汚染しないこと
        assert!(
            !manager
                .apply_remote_snapshot(
                    &events,
                    CachedPeerSnapshot {
                        peer_id: peer_id.clone(),
                        peer_name: "PC2".to_owned(),
                        workspaces: vec![make_ws("ws-revoked-ghost")],
                        sessions: Vec::new(),
                        drivers: Vec::new(),
                        attentions: Vec::new(),
                        provider_connections: None,
                    },
                    Some(10),
                )
                .await
        );
        assert!(
            !manager
                .apply_remote_local_event(
                    &events,
                    &peer_id,
                    "PC2",
                    PeerForwardEvent::SessionUpdated {
                        session: Box::new(make_session("sess-revoked-ghost")),
                    },
                    Some(10),
                )
                .await
        );
        assert!(
            !manager.remote_snapshots.read().await.contains_key(&peer_id),
            "revoked peer snapshot must not be reinserted"
        );
    }

    #[tokio::test]
    async fn collect_scoped_remote_recordsはrevokedピアを除外しonlineとofflineは維持する() {
        let storage = nexum_storage::SqliteStorage::open_in_memory()
            .await
            .expect("in-memory sqlite");
        let manager = PeerGroupManager::initialize(&storage)
            .await
            .expect("init manager");

        let make_snap = |peer_id: &str, name: &str| CachedPeerSnapshot {
            peer_id: peer_id.to_owned(),
            peer_name: name.to_owned(),
            workspaces: vec![WorkspaceRecord {
                workspace_id: format!("ws-{peer_id}"),
                name: name.to_owned(),
                root_path: "/tmp/ws".to_owned(),
                is_git_repo: true,
                dock_layout_json: None,
                sort_order: 0,
                is_collapsed: false,
                is_scratch: None,
                root_missing: None,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_000_000,
            }],
            sessions: vec![SessionSummary {
                session_id: format!("sess-{peer_id}"),
                workspace_id: format!("ws-{peer_id}"),
                driver_id: "mock".to_owned(),
                external_session_id: None,
                parent_session_id: None,
                title: name.to_owned(),
                status: nexum_contracts::SessionStatus::Idle,
                target: ExecutionTarget::Local {
                    working_dir: "/tmp/ws".to_owned(),
                },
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
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_000_000,
            }],
            drivers: Vec::new(),
            attentions: vec![AttentionItem {
                attention_id: format!("att-{peer_id}"),
                session_id: format!("sess-{peer_id}"),
                workspace_id: format!("ws-{peer_id}"),
                turn_id: None,
                kind: nexum_contracts::AttentionKind::ToolApproval,
                status: nexum_contracts::AttentionStatus::Pending,
                title: "check".to_owned(),
                description: None,
                payload_json: None,
                options: Vec::new(),
                blocked_downstream_count: 0,
                resolution_summary: None,
                created_at_ms: 1_700_000_000_000,
                resolved_at_ms: None,
            }],
            provider_connections: None,
        };

        {
            let mut snaps = manager.remote_snapshots.write().await;
            snaps.insert(
                "peer-online".to_owned(),
                make_snap("peer-online", "OnlinePeer"),
            );
            snaps.insert(
                "peer-offline".to_owned(),
                make_snap("peer-offline", "OfflinePeer"),
            );
            snaps.insert(
                "peer-revoked".to_owned(),
                make_snap("peer-revoked", "RevokedPeer"),
            );
        }

        let revoked = BTreeSet::from(["peer-revoked"]);
        let (workspaces, sessions, attentions) = manager
            .collect_scoped_remote_records("peer-owner", &revoked)
            .await;

        assert!(workspaces.iter().all(|w| w.peer_id != "peer-revoked"));
        assert!(sessions.iter().all(|s| s.peer_id != "peer-revoked"));
        assert!(attentions.iter().all(|a| a.peer_id != "peer-revoked"));

        assert!(workspaces.iter().any(|w| w.peer_id == "peer-online"));
        assert!(workspaces.iter().any(|w| w.peer_id == "peer-offline"));
        assert!(sessions.iter().any(|s| s.peer_id == "peer-online"));
        assert!(sessions.iter().any(|s| s.peer_id == "peer-offline"));
        assert!(attentions.iter().any(|a| a.peer_id == "peer-online"));
        assert!(attentions.iter().any(|a| a.peer_id == "peer-offline"));
    }

    #[test]
    fn lan_listener_bind_ipsとdaemon_options既定値はテスト時にループバックへ限定される() {
        assert_eq!(
            lan_listener_bind_ips(false),
            (Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST)
        );
        assert_eq!(
            lan_listener_bind_ips(true),
            (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED)
        );
        assert!(!crate::DaemonOptions::default().allow_peer_lan_non_loopback);
    }
}
