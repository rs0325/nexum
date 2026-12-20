//! `nexumd` ⇄ `nexum-worker` ブリッジ層。
//!
//! - `RemoteWorkerLiveSession`: デタッチ Session ワーカーの `LiveSession` 実装
//! - `DaemonWorkerCallbackHandler`: 内蔵ハーネス用双方向コールバック（DB MCP / Subagent / RemoteExec）
//! - `DaemonPtyManager`: `WorkerMode::InProcess` / `WorkerMode::Detached` 透過 PTY マネージャ

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use nexum_contracts::{
    AttentionDecision, DriverTurnInput, ErrorCode, LeaseToken, PtyInfo, SessionCompactionRecord,
};
use nexum_core::driver::{BoxFuture, DriverError, LiveSession};
use nexum_core::id::new_id;
use nexum_core::lease::RemoteTargetExecPort;
use nexum_drivers::pty::{
    PTY_MAX_WRITE_BYTES, PtyAttachment, PtyError, PtyLifecycleEvent, PtyManager,
    ScrollbackRingBuffer, TrackedPtyEntry, clamp_pty_size,
};
use nexum_harness::ports::{BuiltinMcpToolBridge, SubagentSpawnRequest, SubagentSpawner};
use nexum_storage::SqliteStorage;
use nexum_worker::{
    PtyAttachSnapshot, SecretSyncEntry, ShadowRuntimeManager, WorkerCallbackHandler,
    WorkerCallbackRequest, WorkerCallbackResponse, WorkerClient, WorkerClientEvent, WorkerError,
    WorkerMetadata, WorkerMode, is_pid_alive, read_worker_metadata, remove_worker_dir_safely,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;

use crate::events::EventBus;
use crate::orchestrator::SessionOrchestrator;
use crate::workflow::DaemonSubagentSpawner;

const WORKER_DETACH_TIMEOUT: Duration = Duration::from_secs(2);
const WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const PTY_OUTPUT_BROADCAST_CAPACITY: usize = 256;
const PTY_LIFECYCLE_BROADCAST_CAPACITY: usize = 128;

/// 旧 `runtime_key` を持つワーカー終了時に ShadowRuntime GC を起動するためのコールバック型。
pub type OldRuntimeExitHook = Arc<dyn Fn(String) + Send + Sync>;

/// デタッチ Session ワーカーを `LiveSession` 契約へ適合させるラッパ。
pub struct RemoteWorkerLiveSession {
    session_id: String,
    worker_id: String,
    worker_dir: Option<PathBuf>,
    worker_pid: u32,
    runtime_key: String,
    client: Arc<WorkerClient>,
    external_session_id: Arc<StdMutex<Option<String>>>,
    reported_child_pids: Arc<StdMutex<Vec<u32>>>,
}

impl RemoteWorkerLiveSession {
    /// 接続済み `WorkerClient` から `RemoteWorkerLiveSession` を構築する。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        worker_id: String,
        worker_dir: Option<PathBuf>,
        worker_pid: u32,
        runtime_key: String,
        client: Arc<WorkerClient>,
        external_session_id: Option<String>,
        initial_child_pids: Vec<u32>,
    ) -> Self {
        Self {
            session_id,
            worker_id,
            worker_dir,
            worker_pid,
            runtime_key,
            client,
            external_session_id: Arc::new(StdMutex::new(external_session_id)),
            reported_child_pids: Arc::new(StdMutex::new(initial_child_pids)),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn worker_pid(&self) -> u32 {
        self.worker_pid
    }

    pub fn runtime_key(&self) -> &str {
        &self.runtime_key
    }

    pub fn worker_dir(&self) -> Option<&Path> {
        self.worker_dir.as_deref()
    }

    pub fn client(&self) -> &Arc<WorkerClient> {
        &self.client
    }

    /// ワーカーから通知された直下子プロセス PID リストのスナップショットを返す。
    pub fn reported_child_pids(&self) -> Vec<u32> {
        self.reported_child_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// ワーカーから通知された直下子プロセス PID リストを更新する。
    pub fn update_reported_child_pids(&self, pids: Vec<u32>) {
        let mut guard = self
            .reported_child_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = pids;
    }

    /// 外部セッション ID を更新する。
    pub fn update_external_session_id(&self, external_id: String) {
        let mut guard = self
            .external_session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(external_id);
    }

    /// `preserve_workers: true` 終了時: ワーカーを生かしたまま IPC ソケットのみ安全切断する。
    pub async fn prepare_detach(&self) -> Result<(), WorkerError> {
        match tokio::time::timeout(WORKER_DETACH_TIMEOUT, self.client.prepare_detach()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                self.client.close();
                Err(err)
            }
            Err(_) => {
                self.client.close();
                Ok(())
            }
        }
    }

    /// アイドル継続セッションのワーカーをグレースフル回収する。
    pub async fn retire_idle(&self) -> Result<(), WorkerError> {
        let res =
            match tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, self.client.retire_idle()).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err)) => Err(err),
                Err(_) => Ok(()),
            };
        self.client.close();
        let child_pids = self.reported_child_pids();
        if let Some(dir) = self.worker_dir.as_deref()
            && (is_worker_pid_alive(self.worker_pid)
                || child_pids
                    .iter()
                    .any(|&pid| pid != 0 && is_worker_pid_alive(pid)))
        {
            reap_abandoned_worker(dir, self.worker_pid, &child_pids).await;
        }
        res
    }

    /// 内蔵ハーネスセッションの手動コンテキスト圧縮を IPC 経由で実行する。
    pub async fn manual_compact(
        &self,
        custom_instructions: Option<String>,
    ) -> Result<Option<SessionCompactionRecord>, WorkerError> {
        self.client.manual_compact(custom_instructions).await
    }

    /// プロバイダ API キーをワーカー内 `InMemorySecretStore` へ同期する。
    pub async fn sync_secrets(&self, entries: Vec<SecretSyncEntry>) -> Result<(), WorkerError> {
        self.client.sync_secrets(entries).await
    }

    /// セッション → ワークスペースルート対応表をワーカーへ同期する。
    pub async fn sync_workspace_roots(
        &self,
        workspace_roots: BTreeMap<String, String>,
    ) -> Result<(), WorkerError> {
        self.client.sync_workspace_roots(workspace_roots).await
    }
}

impl LiveSession for RemoteWorkerLiveSession {
    fn external_session_id(&self) -> Option<String> {
        self.external_session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn tracked_pids(&self) -> Vec<u32> {
        let reported = self
            .reported_child_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pids = Vec::with_capacity(reported.len() + 1);
        if self.worker_pid != 0 {
            pids.push(self.worker_pid);
        }
        for &pid in reported.iter() {
            if pid != 0 && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        pids
    }

    fn send_turn(&self, input: DriverTurnInput) -> BoxFuture<'_, Result<(), DriverError>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move {
            client
                .send_turn(input)
                .await
                .map_err(map_worker_driver_error)
        })
    }

    fn steer_turn(&self, input: DriverTurnInput) -> BoxFuture<'_, Result<(), DriverError>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move {
            client
                .steer_turn(input)
                .await
                .map_err(map_worker_driver_error)
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move { client.cancel_turn().await.map_err(map_worker_driver_error) })
    }

    fn resolve_attention(
        &self,
        attention_id: &str,
        decision: AttentionDecision,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        let client = Arc::clone(&self.client);
        let attention_id = attention_id.to_owned();
        Box::pin(async move {
            client
                .resolve_attention(attention_id, decision)
                .await
                .map_err(|err| map_worker_attention_error(&err))
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        let client = Arc::clone(&self.client);
        let worker_dir = self.worker_dir.clone();
        let worker_pid = self.worker_pid;
        let reported_child_pids = self.reported_child_pids();
        Box::pin(async move {
            let res = match tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, client.shutdown()).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err)) => Err(DriverError::Internal(err.to_string())),
                Err(_) => Ok(()),
            };
            client.close();
            if let Some(dir) = worker_dir.as_deref()
                && (is_worker_pid_alive(worker_pid)
                    || reported_child_pids
                        .iter()
                        .any(|&pid| pid != 0 && is_worker_pid_alive(pid)))
            {
                reap_abandoned_worker(dir, worker_pid, &reported_child_pids).await;
            }
            res
        })
    }
}

/// ワーカーが返した構造化エラーコード文字列を `ErrorCode` へ復元する。
///
/// 旧バージョンのワーカーが返す `"driver_error"` や未知コードは安全に `InternalError` へフォールバックする。
pub(crate) fn parse_worker_error_code(raw: Option<&str>) -> ErrorCode {
    raw.and_then(|s| serde_json::from_value::<ErrorCode>(Value::String(s.to_owned())).ok())
        .unwrap_or(ErrorCode::InternalError)
}

/// `WorkerError` から対応する構造化 `ErrorCode` を取り出す。
pub(crate) fn worker_error_code(err: &WorkerError) -> ErrorCode {
    match err {
        WorkerError::CommandFailed { code, .. } => parse_worker_error_code(Some(code.as_str())),
        _ => ErrorCode::InternalError,
    }
}

fn map_worker_driver_error(err: WorkerError) -> DriverError {
    match err {
        WorkerError::CommandFailed { code, message } => {
            if code == "unsupported_capability" {
                return DriverError::Unsupported(message);
            }
            match parse_worker_error_code(Some(code.as_str())) {
                ErrorCode::Conflict => DriverError::InvalidState(message),
                ErrorCode::DriverUnavailable => DriverError::Unavailable(message),
                ErrorCode::UnsupportedTarget => DriverError::UnsupportedTarget(message),
                ErrorCode::InternalError if code != "internal_error" => {
                    DriverError::Internal(format!("{code}: {message}"))
                }
                other => DriverError::Coded {
                    code: other,
                    message,
                },
            }
        }
        other => DriverError::Internal(other.to_string()),
    }
}

fn map_worker_attention_error(err: &WorkerError) -> DriverError {
    if let WorkerError::CommandFailed { code, message } = err {
        let parsed = parse_worker_error_code(Some(code.as_str()));
        if parsed != ErrorCode::InternalError {
            return map_worker_driver_error(WorkerError::CommandFailed {
                code: code.clone(),
                message: message.clone(),
            });
        }
    }
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("no pending")
        || lower.contains("no longer waiting")
        || lower.contains("not pending")
        || lower.contains("incompatible")
        || lower.contains("unknown")
        || lower.contains("unsupported")
        || lower.contains("not supported")
    {
        DriverError::InvalidState(msg)
    } else {
        DriverError::Internal(msg)
    }
}

/// ワーカー内内蔵ハーネスからの双方向コールバックを `nexumd` 本体へディスパッチするハンドラ。
pub struct DaemonWorkerCallbackHandler {
    storage: SqliteStorage,
    events: EventBus,
    orchestrator: SessionOrchestrator,
    builtin_mcp_bridge: Option<Arc<dyn BuiltinMcpToolBridge>>,
    remote_exec_port: Option<Arc<dyn RemoteTargetExecPort>>,
}

impl DaemonWorkerCallbackHandler {
    pub fn new(
        storage: SqliteStorage,
        events: EventBus,
        orchestrator: SessionOrchestrator,
        builtin_mcp_bridge: Option<Arc<dyn BuiltinMcpToolBridge>>,
        remote_exec_port: Option<Arc<dyn RemoteTargetExecPort>>,
    ) -> Self {
        Self {
            storage,
            events,
            orchestrator,
            builtin_mcp_bridge,
            remote_exec_port,
        }
    }
}

#[async_trait]
impl WorkerCallbackHandler for DaemonWorkerCallbackHandler {
    async fn handle_callback(&self, request: WorkerCallbackRequest) -> WorkerCallbackResponse {
        match request {
            WorkerCallbackRequest::CallBuiltinMcp {
                callback_id,
                tool_name,
                arguments,
            } => {
                let Some(bridge) = self.builtin_mcp_bridge.as_ref() else {
                    return WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some("builtin MCP bridge is not configured".to_owned()),
                    };
                };
                let call_id = arguments
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("cb_call");
                let session_id = arguments.get("session_id").and_then(Value::as_str);
                let inner_args = arguments
                    .get("arguments")
                    .cloned()
                    .unwrap_or(Value::Object(serde_json::Map::new()));

                match bridge
                    .call_tool(&tool_name, call_id, inner_args, session_id)
                    .await
                {
                    Ok(output) => WorkerCallbackResponse {
                        callback_id,
                        ok: true,
                        payload: serde_json::to_value(output).ok(),
                        error: None,
                    },
                    Err(err) => WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some(err.to_string()),
                    },
                }
            }
            WorkerCallbackRequest::SpawnSubagent {
                callback_id,
                params,
            } => {
                let Some(parent_session_id) = params
                    .get("parent_session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    return WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some("missing parent_session_id in SpawnSubagent".to_owned()),
                    };
                };
                let req_val = params.get("request").cloned().unwrap_or(Value::Null);
                let spawn_req: SubagentSpawnRequest = match serde_json::from_value(req_val) {
                    Ok(req) => req,
                    Err(err) => {
                        return WorkerCallbackResponse {
                            callback_id,
                            ok: false,
                            payload: None,
                            error: Some(format!("invalid SubagentSpawnRequest: {err}")),
                        };
                    }
                };
                let spawner = DaemonSubagentSpawner::new(
                    parent_session_id,
                    self.storage.clone(),
                    self.events.clone(),
                    self.orchestrator.clone(),
                );
                match spawner.spawn_subagent(spawn_req).await {
                    Ok(result) => WorkerCallbackResponse {
                        callback_id,
                        ok: true,
                        payload: serde_json::to_value(result).ok(),
                        error: None,
                    },
                    Err(err) => WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some(err.to_string()),
                    },
                }
            }
            WorkerCallbackRequest::ExecRemoteTarget {
                callback_id,
                params,
            } => {
                let Some(remote_port) = self.remote_exec_port.as_ref() else {
                    return WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some("remote target exec port is not configured".to_owned()),
                    };
                };
                let Some(target_id) = params.get("target_id").and_then(Value::as_str) else {
                    return WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some("missing target_id".to_owned()),
                    };
                };
                let os_user = params.get("os_user").and_then(Value::as_str).unwrap_or("");
                let scope = params.get("scope").and_then(Value::as_str).unwrap_or("");
                let command = params.get("command").and_then(Value::as_str).unwrap_or("");
                let working_dir = params.get("working_dir").and_then(Value::as_str);
                let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64);
                let token_val = params.get("token").cloned().unwrap_or(Value::Null);
                let token: LeaseToken = match serde_json::from_value(token_val) {
                    Ok(t) => t,
                    Err(err) => {
                        return WorkerCallbackResponse {
                            callback_id,
                            ok: false,
                            payload: None,
                            error: Some(format!("invalid LeaseToken: {err}")),
                        };
                    }
                };

                match remote_port
                    .exec_fenced(
                        target_id,
                        os_user,
                        scope,
                        &token,
                        command,
                        working_dir,
                        timeout_ms,
                    )
                    .await
                {
                    Ok(output) => WorkerCallbackResponse {
                        callback_id,
                        ok: true,
                        payload: Some(json!({
                            "exit_code": output.exit_code,
                            "stdout": output.stdout,
                            "stderr": output.stderr,
                            "duration_ms": output.duration_ms,
                            "truncated": output.truncated,
                        })),
                        error: None,
                    },
                    Err(err) => WorkerCallbackResponse {
                        callback_id,
                        ok: false,
                        payload: None,
                        error: Some(err.to_string()),
                    },
                }
            }
        }
    }
}

// =============================================================================
// DaemonPtyManager（WorkerMode::InProcess / Detached 透過管理）
// =============================================================================

struct DetachedPtyEntry {
    worker_dir: Option<PathBuf>,
    runtime_key: String,
    worker_pid: u32,
    root_pid: AtomicU32,
    info: StdMutex<PtyInfo>,
    scrollback: StdMutex<ScrollbackRingBuffer>,
    output_tx: broadcast::Sender<Bytes>,
    exit_tx: watch::Sender<Option<Option<i32>>>,
    client: Arc<WorkerClient>,
    detaching: AtomicBool,
    pump_task: StdMutex<Option<JoinHandle<()>>>,
}

/// `WorkerMode::InProcess` と `WorkerMode::Detached` を透過統合する PTY マネージャ。
#[derive(Clone)]
pub struct DaemonPtyManager {
    in_process: PtyManager,
    worker_mode: WorkerMode,
    data_dir: PathBuf,
    runtime_manager: Option<Arc<ShadowRuntimeManager>>,
    detached_ptys: Arc<StdMutex<HashMap<String, Arc<DetachedPtyEntry>>>>,
    lifecycle_tx: broadcast::Sender<PtyLifecycleEvent>,
    on_old_runtime_exit: Arc<StdMutex<Option<OldRuntimeExitHook>>>,
}

impl DaemonPtyManager {
    /// `WorkerMode` に応じた `DaemonPtyManager` を構築する。
    pub fn new(
        worker_mode: WorkerMode,
        data_dir: PathBuf,
        runtime_manager: Option<Arc<ShadowRuntimeManager>>,
    ) -> Self {
        let in_process = PtyManager::new();
        let (lifecycle_tx, _) = broadcast::channel(PTY_LIFECYCLE_BROADCAST_CAPACITY);

        // インプロセス PtyManager のライフサイクルイベントを統合チャネルへ転送する。
        let mut ip_rx = in_process.subscribe_lifecycle();
        let fwd_tx = lifecycle_tx.clone();
        tokio::spawn(async move {
            loop {
                match ip_rx.recv().await {
                    Ok(ev) => {
                        let _ = fwd_tx.send(ev);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Self {
            in_process,
            worker_mode,
            data_dir,
            runtime_manager,
            detached_ptys: Arc::new(StdMutex::new(HashMap::new())),
            lifecycle_tx,
            on_old_runtime_exit: Arc::new(StdMutex::new(None)),
        }
    }

    /// 旧 `runtime_key` ワーカー終了時の GC トリガーフックを登録する。
    pub fn set_old_runtime_exit_hook(&self, hook: OldRuntimeExitHook) {
        let mut guard = self
            .on_old_runtime_exit
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(hook);
    }

    /// PTY ライフサイクルイベント（終了通知）を購読する。
    pub fn subscribe_lifecycle(&self) -> broadcast::Receiver<PtyLifecycleEvent> {
        self.lifecycle_tx.subscribe()
    }

    /// 新規 PTY を作成する（`Detached` 時は専用 PTY ワーカーを起動）。
    pub async fn create_pty(
        &self,
        workspace_id: String,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
        shell: Option<String>,
    ) -> Result<PtyInfo, PtyError> {
        self.create_pty_with_session(workspace_id, None, cwd, cols, rows, shell)
            .await
    }

    /// 任意のセッション ID 紐づけ付きで新規 PTY を作成する（`Detached` 時は専用 PTY ワーカーを起動）。
    pub async fn create_pty_with_session(
        &self,
        workspace_id: String,
        session_id: Option<String>,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
        shell: Option<String>,
    ) -> Result<PtyInfo, PtyError> {
        let Some(runtime_manager) = self.runtime_manager.as_ref() else {
            return self.in_process.create_pty_with_session(
                workspace_id,
                session_id,
                cwd,
                cols,
                rows,
                shell,
            );
        };
        if !matches!(self.worker_mode, WorkerMode::Detached { .. }) {
            return self.in_process.create_pty_with_session(
                workspace_id,
                session_id,
                cwd,
                cols,
                rows,
                shell,
            );
        }

        // シェル指定と作業ディレクトリの事前検証
        if let Some(ref s) = shell {
            nexum_core::security::validate_pty_shell(Some(s.as_str()))
                .map_err(|_| PtyError::InvalidShell(s.clone()))?;
        }
        if !cwd.is_dir() {
            return Err(PtyError::InvalidCwd(cwd.to_string_lossy().into_owned()));
        }

        let pty_id = new_id("pty");
        let (clamped_cols, clamped_rows) = clamp_pty_size(cols, rows);
        let (client, attach_info, event_rx) =
            WorkerClient::spawn_pty_worker(&self.data_dir, runtime_manager, &pty_id, None)
                .await
                .map_err(|err| PtyError::SpawnFailed(err.to_string()))?;

        let start_payload = json!({
            "pty_id": pty_id,
            "workspace_id": workspace_id,
            "session_id": session_id,
            "shell": shell,
            "cwd": cwd.to_string_lossy().into_owned(),
            "cols": clamped_cols,
            "rows": clamped_rows,
        });
        let snapshot: PtyAttachSnapshot =
            match client.send_raw_command("start_pty", start_payload).await {
                Ok(resp) if resp.ok => match resp
                    .payload
                    .ok_or_else(|| "start_pty response missing PtyAttachSnapshot".to_owned())
                    .and_then(|val| {
                        serde_json::from_value::<PtyAttachSnapshot>(val)
                            .map_err(|err| format!("invalid PtyAttachSnapshot: {err}"))
                    }) {
                    Ok(snap) => snap,
                    Err(msg) => {
                        let _ = client.shutdown().await;
                        return Err(PtyError::SpawnFailed(msg));
                    }
                },
                Ok(resp) => {
                    let _ = client.shutdown().await;
                    let msg = resp
                        .message
                        .unwrap_or_else(|| "start_pty worker command failed".to_owned());
                    return Err(PtyError::SpawnFailed(msg));
                }
                Err(err) => {
                    let _ = client.shutdown().await;
                    return Err(PtyError::SpawnFailed(err.to_string()));
                }
            };

        let info = snapshot.info.clone();
        self.register_detached_pty(client, attach_info.metadata.runtime_key, snapshot, event_rx);
        Ok(info)
    }

    /// 起動フェーズ①: 既存 PTY ワーカーへ再アタッチし、64 KiB スクロールバックと状態を復元する。
    ///
    /// 生存中なら `Ok(true)`、不在中に終了済みなら `PtyExited` を発行して `Ok(false)` を返す。
    pub async fn reattach_pty_worker(
        &self,
        worker_dir: &Path,
        meta: &WorkerMetadata,
    ) -> Result<bool, WorkerError> {
        let (client, attach_info, mut event_rx) =
            WorkerClient::attach_existing_worker(worker_dir, 0, None).await?;

        let Some(snapshot) = attach_info.pty_snapshot() else {
            client.close();
            return Err(WorkerError::Protocol(
                "PTY worker welcome missing PtyAttachSnapshot".to_owned(),
            ));
        };

        if snapshot.exited {
            let pty_id = snapshot.info.pty_id.clone();
            let exit_code = snapshot.exit_code;
            let _ = client.ack(attach_info.latest_worker_seq.max(1)).await;
            let wait_disconnect = async {
                while let Some(ev) = event_rx.recv().await {
                    if matches!(ev, WorkerClientEvent::Disconnected) {
                        break;
                    }
                }
            };
            if tokio::time::timeout(Duration::from_millis(500), wait_disconnect)
                .await
                .is_err()
            {
                let _ = tokio::time::timeout(Duration::from_millis(500), client.shutdown()).await;
            }
            client.close();
            let _ = self
                .lifecycle_tx
                .send(PtyLifecycleEvent::Exited { pty_id, exit_code });
            self.trigger_old_runtime_gc_if_needed(&meta.runtime_key);
            return Ok(false);
        }

        self.register_detached_pty(client, meta.runtime_key.clone(), snapshot, event_rx);
        Ok(true)
    }

    fn register_detached_pty(
        &self,
        client: WorkerClient,
        runtime_key: String,
        snapshot: PtyAttachSnapshot,
        mut event_rx: mpsc::UnboundedReceiver<WorkerClientEvent>,
    ) {
        let pty_id = snapshot.info.pty_id.clone();
        let worker_dir = client.worker_dir().map(Path::to_path_buf);
        let worker_pid = snapshot.worker_pid.max(client.worker_pid());
        let root_pid = snapshot.root_pid.unwrap_or(0);

        let mut scrollback = ScrollbackRingBuffer::with_default_limit();
        if !snapshot.scrollback.is_empty() {
            scrollback.push(&snapshot.scrollback);
        }

        let (output_tx, _) = broadcast::channel(PTY_OUTPUT_BROADCAST_CAPACITY);
        let (exit_tx, _) = watch::channel(None);
        let client = Arc::new(client);

        let entry = Arc::new(DetachedPtyEntry {
            worker_dir,
            runtime_key: runtime_key.clone(),
            worker_pid,
            root_pid: AtomicU32::new(root_pid),
            info: StdMutex::new(snapshot.info),
            scrollback: StdMutex::new(scrollback),
            output_tx,
            exit_tx,
            client: Arc::clone(&client),
            detaching: AtomicBool::new(false),
            pump_task: StdMutex::new(None),
        });

        let entry_for_pump = Arc::clone(&entry);
        let lifecycle_tx = self.lifecycle_tx.clone();
        let pty_id_for_pump = pty_id.clone();
        let mgr_for_gc = self.clone();
        let runtime_key_for_pump = runtime_key;

        let handle = tokio::spawn(async move {
            while let Some(ev) = event_rx.recv().await {
                match ev {
                    WorkerClientEvent::PtyChunk { data, .. } => {
                        if !data.is_empty() {
                            {
                                let mut sb = entry_for_pump
                                    .scrollback
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                sb.push(&data);
                            }
                            let _ = entry_for_pump.output_tx.send(data);
                        }
                    }
                    WorkerClientEvent::PtyExited {
                        worker_seq,
                        exit_code,
                    } => {
                        {
                            let mut info = entry_for_pump
                                .info
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            info.alive = false;
                        }
                        entry_for_pump.root_pid.store(0, Ordering::Release);
                        let _ = entry_for_pump.exit_tx.send(Some(exit_code));
                        let _ = entry_for_pump.client.ack(worker_seq).await;
                        if !entry_for_pump.detaching.load(Ordering::Acquire) {
                            let _ = lifecycle_tx.send(PtyLifecycleEvent::Exited {
                                pty_id: pty_id_for_pump.clone(),
                                exit_code,
                            });
                            mgr_for_gc.trigger_old_runtime_gc_if_needed(&runtime_key_for_pump);
                        }
                        break;
                    }
                    WorkerClientEvent::Disconnected => {
                        if !entry_for_pump.detaching.load(Ordering::Acquire) {
                            {
                                let mut info = entry_for_pump
                                    .info
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                info.alive = false;
                            }
                            let root_pid = entry_for_pump.root_pid.swap(0, Ordering::AcqRel);
                            let child_pids = if root_pid != 0 {
                                vec![root_pid]
                            } else {
                                Vec::new()
                            };
                            let _ = entry_for_pump.exit_tx.send(Some(None));
                            let _ = lifecycle_tx.send(PtyLifecycleEvent::Exited {
                                pty_id: pty_id_for_pump.clone(),
                                exit_code: None,
                            });
                            if let Some(dir) = entry_for_pump.worker_dir.as_deref() {
                                reap_abandoned_worker(dir, entry_for_pump.worker_pid, &child_pids)
                                    .await;
                            }
                            mgr_for_gc.trigger_old_runtime_gc_if_needed(&runtime_key_for_pump);
                        }
                        break;
                    }
                    WorkerClientEvent::SessionEvent(_) => {}
                }
            }
        });

        *entry.pump_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        self.detached_ptys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pty_id, entry);
    }

    fn trigger_old_runtime_gc_if_needed(&self, worker_runtime_key: &str) {
        let Some(rt_mgr) = self.runtime_manager.as_ref() else {
            return;
        };
        let is_old = rt_mgr
            .cached_runtime_key()
            .is_none_or(|current| current != worker_runtime_key);
        if is_old
            && let Some(hook) = self
                .on_old_runtime_exit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        {
            hook(worker_runtime_key.to_owned());
        }
    }

    /// 指定 `pty_id` の `PtyInfo` を取得する。
    pub fn get_pty_info(&self, pty_id: &str) -> Option<PtyInfo> {
        {
            let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(pty_id) {
                return Some(entry.info.lock().unwrap_or_else(|e| e.into_inner()).clone());
            }
        }
        self.in_process
            .list_ptys(None)
            .into_iter()
            .find(|p| p.pty_id == pty_id)
    }

    /// 登録済み PTY 一覧を返す（ワークスペース絞り込み対応）。
    pub fn list_ptys(&self, workspace_id: Option<&str>) -> Vec<PtyInfo> {
        let mut list = self.in_process.list_ptys(workspace_id);
        let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
        for entry in guard.values() {
            let info = entry.info.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if workspace_id.is_none_or(|ws| info.workspace_id == ws) {
                list.push(info);
            }
        }
        list.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.pty_id.cmp(&b.pty_id))
        });
        list
    }

    /// リソースモニター用の追跡 PTY 一覧を返す（`[worker_pid, shell_pid]` 重複排除登録）。
    pub fn list_tracked_ptys(&self, workspace_id: Option<&str>) -> Vec<TrackedPtyEntry> {
        let mut list = self.in_process.list_tracked_ptys(workspace_id);
        let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
        for entry in guard.values() {
            let info = entry.info.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if workspace_id.is_some_and(|ws| info.workspace_id != ws) {
                continue;
            }
            let shell_pid = entry.root_pid.load(Ordering::Acquire);
            let mut root_pids = Vec::with_capacity(2);
            if info.alive && entry.worker_pid != 0 {
                root_pids.push(entry.worker_pid);
            }
            if info.alive && shell_pid != 0 && !root_pids.contains(&shell_pid) {
                root_pids.push(shell_pid);
            }
            let primary_pid = root_pids.first().copied();
            let session_id = info.session_id.clone();
            list.push(TrackedPtyEntry {
                info,
                root_pid: primary_pid,
                root_pids,
                session_id,
            });
        }
        list
    }

    /// PTY 出力ストリームと 64 KiB スクロールバックスナップショットを原子取得する。
    pub fn attach(&self, pty_id: &str) -> Result<PtyAttachment, PtyError> {
        let detached = {
            let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(pty_id).cloned()
        };
        if let Some(entry) = detached {
            let scrollback = {
                let sb = entry.scrollback.lock().unwrap_or_else(|e| e.into_inner());
                sb.snapshot()
            };
            let output_rx = entry.output_tx.subscribe();
            let exit_rx = entry.exit_tx.subscribe();
            let info = entry.info.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return Ok(PtyAttachment {
                info,
                scrollback,
                output_rx,
                exit_rx,
            });
        }
        self.in_process.attach(pty_id)
    }

    /// PTY へ入力バイト列を書き込む。
    pub async fn write_input(&self, pty_id: &str, data: &[u8]) -> Result<(), PtyError> {
        let detached = {
            let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(pty_id).cloned()
        };
        if let Some(entry) = detached {
            if data.len() > PTY_MAX_WRITE_BYTES {
                return Err(PtyError::InputTooLarge {
                    len: data.len(),
                    max: PTY_MAX_WRITE_BYTES,
                });
            }
            if !entry.info.lock().unwrap_or_else(|e| e.into_inner()).alive {
                return Err(PtyError::AlreadyExited(pty_id.to_owned()));
            }
            return entry
                .client
                .write_pty_input(data)
                .await
                .map_err(|err| PtyError::Io(err.to_string()));
        }
        self.in_process.write_input(pty_id, data)
    }

    /// PTY サイズを変更する。
    pub async fn resize(&self, pty_id: &str, cols: u16, rows: u16) -> Result<PtyInfo, PtyError> {
        let detached = {
            let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(pty_id).cloned()
        };
        if let Some(entry) = detached {
            let (clamped_cols, clamped_rows) = clamp_pty_size(cols, rows);
            entry
                .client
                .resize_pty(clamped_cols, clamped_rows)
                .await
                .map_err(|err| PtyError::Io(err.to_string()))?;
            let mut info = entry.info.lock().unwrap_or_else(|e| e.into_inner());
            info.cols = clamped_cols;
            info.rows = clamped_rows;
            return Ok(info.clone());
        }
        self.in_process.resize(pty_id, cols, rows)
    }

    /// PTY を終了する。
    pub async fn kill(&self, pty_id: &str) -> Result<bool, PtyError> {
        let detached = {
            let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(pty_id).cloned()
        };
        if let Some(entry) = detached {
            let was_alive = entry.info.lock().unwrap_or_else(|e| e.into_inner()).alive;
            entry.detaching.store(true, Ordering::Release);
            let _ = tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, entry.client.shutdown()).await;
            {
                let mut info = entry.info.lock().unwrap_or_else(|e| e.into_inner());
                info.alive = false;
            }
            entry.root_pid.store(0, Ordering::Release);
            let _ = entry.exit_tx.send(Some(None));
            if let Some(handle) = entry
                .pump_task
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                handle.abort();
            }
            if was_alive {
                let _ = self.lifecycle_tx.send(PtyLifecycleEvent::Exited {
                    pty_id: pty_id.to_owned(),
                    exit_code: None,
                });
            }
            self.trigger_old_runtime_gc_if_needed(&entry.runtime_key);
            return Ok(was_alive);
        }
        self.in_process.kill(pty_id)
    }

    /// 終了済み PTY エントリを管理テーブルから除去する。
    pub fn remove_exited_pty(&self, pty_id: &str) {
        let mut guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(pty_id)
            && !entry.info.lock().unwrap_or_else(|e| e.into_inner()).alive
        {
            guard.remove(pty_id);
        }
        drop(guard);
        self.in_process.remove_exited_pty(pty_id);
    }

    /// 現在アタッチ中の全デタッチ PTY ワーカーの `runtime_key` 集合を返す（ShadowRuntime GC 保護用）。
    pub fn attached_runtime_keys(&self) -> HashSet<String> {
        let guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .filter(|e| e.info.lock().unwrap_or_else(|e| e.into_inner()).alive)
            .map(|e| e.runtime_key.clone())
            .collect()
    }

    /// `preserve_workers: true` 終了時: 全デタッチ PTY ワーカーへ `PrepareDetach` を送ってソケットのみ閉じる。
    pub async fn detach_all_workers(&self) {
        let entries: Vec<Arc<DetachedPtyEntry>> = {
            let mut guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };

        for entry in entries {
            entry.detaching.store(true, Ordering::Release);
            let _ =
                tokio::time::timeout(WORKER_DETACH_TIMEOUT, entry.client.prepare_detach()).await;
            entry.client.close();
            if let Some(handle) = entry
                .pump_task
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                handle.abort();
            }
        }

        // インプロセス PTY が存在すれば通常終了する。
        let ip = self.in_process.clone();
        let _ = tokio::task::spawn_blocking(move || ip.shutdown_all()).await;
    }

    /// `preserve_workers: false` 終了時: 全デタッチ PTY ワーカーおよびインプロセス PTY を完全停止する。
    pub async fn shutdown_all(&self) {
        let entries: Vec<Arc<DetachedPtyEntry>> = {
            let mut guard = self.detached_ptys.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };

        let mut wait_pids: Vec<(u32, Option<PathBuf>)> = Vec::with_capacity(entries.len());
        for entry in entries {
            entry.detaching.store(true, Ordering::Release);
            let _ = tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, entry.client.shutdown()).await;
            entry.client.close();
            if let Some(handle) = entry
                .pump_task
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                handle.abort();
            }
            wait_pids.push((entry.worker_pid, entry.worker_dir.clone()));
        }

        // ワーカープロセスが完全に終了して `<worker_dir>` を掃除し終えるまで短時間待機する。
        wait_for_workers_to_exit(&wait_pids, WORKER_SHUTDOWN_TIMEOUT).await;

        let ip = self.in_process.clone();
        let _ = tokio::task::spawn_blocking(move || ip.shutdown_all()).await;
    }
}

/// ワーカー PID が OS 上で生存しているかを返す（macOS / BSD のゾンビプロセス `Z` を除外）。
pub fn is_worker_pid_alive(pid: u32) -> bool {
    is_pid_alive(pid) && !is_zombie_process(pid)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_zombie_process(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    let stat = String::from_utf8_lossy(&output.stdout);
    let trimmed = stat.trim();
    trimmed.is_empty() || trimmed.starts_with('Z')
}

#[cfg(not(all(unix, not(target_os = "linux"))))]
fn is_zombie_process(_pid: u32) -> bool {
    false
}

/// 異常切断・タイムアウトで放棄されたワーカープロセスツリーを確実に回収し、`worker_dir` を清掃する。
///
/// 1. `worker_pid` が生存かつ `worker.json` が読める場合、1 秒上限で一時再接続し `shutdown` を試みる。
/// 2. その後も `worker_pid` または `reported_child_pids` が生存していれば、`worker.json` の起動時刻と
///    `worker_dir` 引数による身元検証付きの `terminate_worker_process_tree` で強制終了する。
/// 3. 最後に `remove_worker_dir_safely` でソケット・メタデータディレクトリを清掃する。
pub async fn reap_abandoned_worker(
    worker_dir: &Path,
    worker_pid: u32,
    reported_child_pids: &[u32],
) {
    let meta = read_worker_metadata(worker_dir).ok();
    let expected_started_at_ms = meta.as_ref().map(|m| m.started_at_ms);

    if is_worker_pid_alive(worker_pid)
        && meta.is_some()
        && let Ok(Ok((client, _, _))) = tokio::time::timeout(
            Duration::from_secs(1),
            WorkerClient::attach_existing_worker(worker_dir, 0, None),
        )
        .await
    {
        let _ = tokio::time::timeout(Duration::from_secs(1), client.shutdown()).await;
        client.close();

        let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        while is_worker_pid_alive(worker_pid) && tokio::time::Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    let any_alive = is_worker_pid_alive(worker_pid)
        || reported_child_pids
            .iter()
            .any(|&pid| pid != 0 && is_worker_pid_alive(pid));
    if any_alive {
        let child_pids = reported_child_pids.to_vec();
        let worker_dir_owned = worker_dir.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            crate::resources::terminate_worker_process_tree(
                worker_pid,
                &child_pids,
                expected_started_at_ms,
                Some(worker_dir_owned.as_path()),
            );
        })
        .await;

        let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while is_worker_pid_alive(worker_pid) && tokio::time::Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    remove_worker_dir_safely(worker_dir);
}

/// シャットダウン対象ワーカー PID が OS 上から消滅するまで最大 `timeout` 待機する。
pub async fn wait_for_workers_to_exit(workers: &[(u32, Option<PathBuf>)], timeout: Duration) {
    if workers.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let any_alive = workers.iter().any(|(pid, _)| is_worker_pid_alive(*pid));
        if !any_alive {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for (pid, dir) in workers {
        if let Some(dir) = dir.as_deref()
            && !is_worker_pid_alive(*pid)
            && dir.exists()
        {
            remove_worker_dir_safely(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worker_error_code_restores_known_codes_and_falls_back_safely() {
        assert_eq!(
            parse_worker_error_code(Some("unauthorized")),
            ErrorCode::Unauthorized
        );
        assert_eq!(
            parse_worker_error_code(Some("secret_not_configured")),
            ErrorCode::SecretNotConfigured
        );
        assert_eq!(
            parse_worker_error_code(Some("driver_unavailable")),
            ErrorCode::DriverUnavailable
        );
        assert_eq!(
            parse_worker_error_code(Some("conflict")),
            ErrorCode::Conflict
        );
        assert_eq!(
            parse_worker_error_code(Some("driver_error")),
            ErrorCode::InternalError
        );
        assert_eq!(parse_worker_error_code(None), ErrorCode::InternalError);
    }

    #[test]
    fn map_worker_driver_error_preserves_structured_driver_error_codes() {
        let unauth = map_worker_driver_error(WorkerError::CommandFailed {
            code: "unauthorized".to_owned(),
            message: "Authentication required".to_owned(),
        });
        assert_eq!(unauth.error_code(), ErrorCode::Unauthorized);

        let missing_key = map_worker_driver_error(WorkerError::CommandFailed {
            code: "secret_not_configured".to_owned(),
            message: "secret missing".to_owned(),
        });
        assert_eq!(missing_key.error_code(), ErrorCode::SecretNotConfigured);

        let unavail = map_worker_driver_error(WorkerError::CommandFailed {
            code: "driver_unavailable".to_owned(),
            message: "cli missing".to_owned(),
        });
        assert!(matches!(unavail, DriverError::Unavailable(_)));
        assert_eq!(unavail.error_code(), ErrorCode::DriverUnavailable);

        let conflict = map_worker_driver_error(WorkerError::CommandFailed {
            code: "conflict".to_owned(),
            message: "busy".to_owned(),
        });
        assert!(matches!(conflict, DriverError::InvalidState(_)));
        assert_eq!(conflict.error_code(), ErrorCode::Conflict);

        let legacy = map_worker_driver_error(WorkerError::CommandFailed {
            code: "driver_error".to_owned(),
            message: "old worker".to_owned(),
        });
        assert_eq!(legacy.error_code(), ErrorCode::InternalError);

        let unsupported = map_worker_driver_error(WorkerError::CommandFailed {
            code: "unsupported_capability".to_owned(),
            message: "mid-turn steering is not supported".to_owned(),
        });
        assert!(matches!(unsupported, DriverError::Unsupported(_)));
        assert_eq!(unsupported.error_code(), ErrorCode::Conflict);
    }

    #[test]
    fn worker_error_code_and_attention_mapping_handle_structured_and_legacy_errors() {
        assert_eq!(
            worker_error_code(&WorkerError::CommandFailed {
                code: "unauthorized".to_owned(),
                message: "auth required".to_owned(),
            }),
            ErrorCode::Unauthorized
        );
        assert_eq!(
            worker_error_code(&WorkerError::Protocol("broken pipe".to_owned())),
            ErrorCode::InternalError
        );

        let att_conflict = map_worker_attention_error(&WorkerError::CommandFailed {
            code: "conflict".to_owned(),
            message: "already resolved".to_owned(),
        });
        assert!(matches!(att_conflict, DriverError::InvalidState(_)));

        let att_unavail = map_worker_attention_error(&WorkerError::CommandFailed {
            code: "driver_unavailable".to_owned(),
            message: "cli missing".to_owned(),
        });
        assert!(matches!(att_unavail, DriverError::Unavailable(_)));

        let att_legacy = map_worker_attention_error(&WorkerError::CommandFailed {
            code: "driver_error".to_owned(),
            message: "attention is no longer waiting".to_owned(),
        });
        assert!(matches!(att_legacy, DriverError::InvalidState(_)));

        let att_internal = map_worker_attention_error(&WorkerError::CommandFailed {
            code: "driver_error".to_owned(),
            message: "unexpected crash".to_owned(),
        });
        assert!(matches!(att_internal, DriverError::Internal(_)));
    }
}
