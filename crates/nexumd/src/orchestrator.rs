//! セッションライフサイクルおよびバックグラウンド完走オーケストレータ。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::time::Duration;

use nexum_contracts::{
    AttentionCreateTaskParams, AttentionDecision, AttentionItem, AttentionKind, AttentionOption,
    AttentionOptionTone, AttentionStatus, DaemonEvent, DriverTurnInput, ErrorCode, ExecutionTarget,
    NormalizedAgentEvent, ProviderPresetDescriptor, SessionCompactionRecord, SessionRestartResult,
    SessionSendTurnResult, SessionStatus, SessionSteerDelivery, SessionSteerResult, SessionSummary,
    SessionUpdateParams, StagedAttachment, TurnStopReason, WorkflowEdge, WorkflowEdgeKind,
    WorkflowRunStatus,
};
use nexum_core::driver::{AgentDriver, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::lease::RemoteTargetExecPort;
use nexum_core::presets::load_builtin_external_agents;
use nexum_core::secrets::SecretStore;
use nexum_db_inspector::DbInspectorService;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::driver::NexumHarnessDriver;
use nexum_harness::ports::BuiltinMcpToolBridge;
use nexum_lease::LeaseEngine;
use nexum_storage::{SessionMessageEntry, SqliteStorage, StorageError};
use nexum_worker::{
    SecretSyncEntry, ShadowRuntimeManager, WorkerClient, WorkerClientEvent, WorkerError,
    WorkerKind, WorkerMetadata, WorkerMode, WorkerSequencedEvent, WorkerSessionEvent,
    remove_worker_dir_safely, scan_worker_dirs,
};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::assistant_request::detect_assistant_request;
use crate::drivers::DriverRegistry;
use crate::events::EventBus;
use crate::m4::{DaemonSqlApprovalRequester, SharedLedgerStore, release_leases_for_session};
use crate::rpc_m4::is_sql_write_approval;
use crate::worker_bridge::{
    DaemonWorkerCallbackHandler, OldRuntimeExitHook, RemoteWorkerLiveSession, is_worker_pid_alive,
    parse_worker_error_code, reap_abandoned_worker, wait_for_workers_to_exit, worker_error_code,
};

const EVENT_CHANNEL_CAPACITY: usize = 256;
// `RemoteWorkerLiveSession::shutdown` の内部 IPC タイムアウト（3 秒）と回収処理が
// 先に完走できるよう、外側の `SESSION_SHUTDOWN_TIMEOUT` は余裕を持たせる。
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
const CONSUMER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const REATTACH_REPLAY_EVENT_TIMEOUT: Duration = Duration::from_millis(250);
const IDLE_WORKER_RETIRE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_ASSISTANT_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MAX_ASSISTANT_BUFFER_ENTRIES: usize = 64;
const FORK_HANDOVER_CONTEXT_MAX_BYTES: usize = 32 * 1024;
const UNEXPECTED_TERMINATION_ERROR: &str = "agent session terminated unexpectedly";

type KeyedLockMap = Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>;

/// オーケストレータ操作の構造化エラー。
#[derive(Debug, Clone)]
pub struct OrchestratorError {
    pub code: ErrorCode,
    pub message: String,
}

impl OrchestratorError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

struct ActiveSessionEntry {
    workspace_id: String,
    driver_id: String,
    model_override: Option<String>,
    reasoning_effort: StdRwLock<Option<String>>,
    needs_runtime_recreate: Arc<AtomicBool>,
    working_dir: String,
    worktree_path: Option<String>,
    is_detached_worker: bool,
    remote_worker: StdRwLock<Option<Arc<RemoteWorkerLiveSession>>>,
    live: StdRwLock<Option<Arc<dyn LiveSession>>>,
    starting: Arc<AtomicBool>,
    starting_cancel: CancellationToken,
    active_turn_id: Arc<StdMutex<Option<String>>>,
    pending_send_turn_id: Arc<StdMutex<Option<String>>>,
    pending_send_settled: Arc<Notify>,
    turn_in_progress: Arc<AtomicBool>,
    turn_gate: Arc<Mutex<()>>,
    stopping: Arc<AtomicBool>,
    detaching: Arc<AtomicBool>,
    idle_generation: Arc<AtomicU64>,
    consumer_handle: Mutex<Option<JoinHandle<()>>>,
}

impl ActiveSessionEntry {
    fn reasoning_effort(&self) -> Option<String> {
        self.reasoning_effort
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_reasoning_effort(&self, effort: Option<String>) {
        *self
            .reasoning_effort
            .write()
            .unwrap_or_else(|e| e.into_inner()) = effort;
    }

    fn live(&self) -> Option<Arc<dyn LiveSession>> {
        self.live.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn take_live(&self) -> Option<Arc<dyn LiveSession>> {
        self.live.write().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn set_live(&self, live: Arc<dyn LiveSession>) {
        *self.live.write().unwrap_or_else(|e| e.into_inner()) = Some(live);
    }

    fn remote_worker(&self) -> Option<Arc<RemoteWorkerLiveSession>> {
        self.remote_worker
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_remote_worker(&self, rw: Arc<RemoteWorkerLiveSession>) {
        *self
            .remote_worker
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(rw);
    }
}

/// デタッチワーカー実行に必要な依存コンテキスト。
#[derive(Clone)]
pub struct WorkerRuntimeContext {
    pub data_dir: PathBuf,
    pub worker_mode: WorkerMode,
    pub runtime_manager: Option<Arc<ShadowRuntimeManager>>,
    pub secret_store: Arc<dyn SecretStore>,
    pub providers: Vec<ProviderPresetDescriptor>,
    pub provider_endpoint_overrides: Arc<StdRwLock<HashMap<String, String>>>,
    pub disabled_providers: Arc<StdRwLock<HashSet<String>>>,
    pub builtin_mcp_bridge: Arc<dyn BuiltinMcpToolBridge>,
    pub remote_exec_port: Arc<dyn RemoteTargetExecPort>,
    pub harness_driver: Arc<NexumHarnessDriver>,
}

/// 起動フェーズ①で Session ワーカーを再アタッチした結果。
#[derive(Debug, Clone)]
pub struct ReattachedSessionOutcome {
    pub session_id: String,
    pub still_alive: bool,
}

/// WebSocket クライアント 0 本でも全セッションをバックグラウンドで完走・永続化するオーケストレータ。
#[derive(Clone)]
pub struct SessionOrchestrator {
    storage: SqliteStorage,
    events: EventBus,
    drivers: DriverRegistry,
    active_sessions: Arc<Mutex<HashMap<String, Arc<ActiveSessionEntry>>>>,
    session_locks: KeyedLockMap,
    attention_locks: KeyedLockMap,
    pending_forks: Arc<Mutex<HashSet<String>>>,
    pending_handover_forks: Arc<Mutex<HashSet<String>>>,
    pending_self_handover_upto_seq: Arc<Mutex<HashMap<String, u64>>>,
    lease_context: Option<(Arc<LeaseEngine>, SharedLedgerStore)>,
    sql_approval_context: Option<(Arc<DaemonSqlApprovalRequester>, Arc<DbInspectorService>)>,
    worker_ctx: Option<WorkerRuntimeContext>,
    worker_capable_driver_ids: Arc<HashSet<String>>,
    on_old_runtime_exit: Arc<StdMutex<Option<OldRuntimeExitHook>>>,
}

impl SessionOrchestrator {
    /// 新しい `SessionOrchestrator` を生成する。
    pub fn new(storage: SqliteStorage, events: EventBus, drivers: DriverRegistry) -> Self {
        let mut worker_capable = HashSet::new();
        for preset in load_builtin_external_agents() {
            worker_capable.insert(preset.id);
        }
        worker_capable.insert(BUILTIN_HARNESS_DRIVER_ID.to_owned());
        worker_capable.insert("mock".to_owned());
        for ext in nexum_extensions::extra_drivers() {
            worker_capable.insert(ext.driver_id().to_owned());
        }

        Self {
            storage,
            events,
            drivers,
            active_sessions: Arc::new(Mutex::new(HashMap::new())),
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            attention_locks: Arc::new(Mutex::new(HashMap::new())),
            pending_forks: Arc::new(Mutex::new(HashSet::new())),
            pending_handover_forks: Arc::new(Mutex::new(HashSet::new())),
            pending_self_handover_upto_seq: Arc::new(Mutex::new(HashMap::new())),
            lease_context: None,
            sql_approval_context: None,
            worker_ctx: None,
            worker_capable_driver_ids: Arc::new(worker_capable),
            on_old_runtime_exit: Arc::new(StdMutex::new(None)),
        }
    }

    /// デタッチワーカー実行コンテキストを設定する。
    pub fn with_worker_context(mut self, ctx: WorkerRuntimeContext) -> Self {
        self.worker_ctx = Some(ctx);
        self
    }

    /// 構成済みの `ShadowRuntimeManager` を返す（`InProcess` 時は `None`）。
    pub fn shadow_runtime_manager(&self) -> Option<Arc<ShadowRuntimeManager>> {
        self.worker_ctx
            .as_ref()
            .and_then(|ctx| ctx.runtime_manager.clone())
    }

    /// 旧 `runtime_key` ワーカー終了時に ShadowRuntime GC を起動するフックを登録する。
    pub fn set_old_runtime_exit_hook(&self, hook: OldRuntimeExitHook) {
        let mut guard = self
            .on_old_runtime_exit
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(hook);
    }

    /// セッション停止・異常終了時の自動リース解放を有効化する。
    pub fn with_lease_context(
        mut self,
        lease_engine: Arc<LeaseEngine>,
        ledger: SharedLedgerStore,
    ) -> Self {
        self.lease_context = Some((lease_engine, ledger));
        self
    }

    /// セッション注意項目の失効時に SQL 承認待機へ連動通知するためのコンテキストを設定する。
    pub fn with_sql_approval_context(
        mut self,
        requester: Arc<DaemonSqlApprovalRequester>,
        db_inspector: Arc<DbInspectorService>,
    ) -> Self {
        self.sql_approval_context = Some((requester, db_inspector));
        self
    }

    async fn session_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        acquire_weak_lock(&self.session_locks, session_id).await
    }

    async fn attention_session_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        acquire_weak_lock(&self.attention_locks, session_id).await
    }

    /// 現在のイベント最高水位を返す。
    pub fn current_seq_id(&self) -> u64 {
        self.events.current_seq_id()
    }

    /// 初回起動時にフォーク再開を行うセッションとしてマークする。
    pub async fn mark_pending_fork(&self, session_id: &str) {
        self.pending_forks
            .lock()
            .await
            .insert(session_id.to_owned());
    }

    /// 層 1 フォーク（非ネイティブ再開）の初回ターンで親会話コンテキストを注入するセッションとしてマークする。
    pub async fn mark_pending_handover_fork(&self, session_id: &str) {
        self.pending_handover_forks
            .lock()
            .await
            .insert(session_id.to_owned());
    }

    /// 現在メモリ上に保持している全ライブセッションの追跡ルート PID 一覧を収集する。
    ///
    /// `active_sessions` マップロックはエントリ参照の複製直後に解放し、
    /// 他セッションの操作をブロックしない。
    pub async fn collect_live_session_pids(&self) -> HashMap<String, Vec<u32>> {
        self.collect_live_session_resource_info()
            .await
            .into_iter()
            .map(|(sid, (pids, _))| (sid, pids))
            .collect()
    }

    /// 現在メモリ上に保持している全ライブセッションの `(tracked_pids, is_detached_worker)` を収集する。
    pub async fn collect_live_session_resource_info(&self) -> HashMap<String, (Vec<u32>, bool)> {
        let entries: Vec<(String, Arc<ActiveSessionEntry>)> = {
            let guard = self.active_sessions.lock().await;
            guard
                .iter()
                .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
                .collect()
        };

        let mut result = HashMap::with_capacity(entries.len());
        for (session_id, entry) in entries {
            if let Some(live) = entry.live() {
                result.insert(session_id, (live.tracked_pids(), entry.is_detached_worker));
            }
        }
        result
    }

    /// 現在アタッチ中の全デタッチ Session ワーカーの `runtime_key` 集合を返す（ShadowRuntime GC 保護用）。
    pub async fn attached_runtime_keys(&self) -> HashSet<String> {
        let guard = self.active_sessions.lock().await;
        guard
            .values()
            .filter_map(|entry| entry.remote_worker().map(|rw| rw.runtime_key().to_owned()))
            .collect()
    }

    /// 指定ワークスペースに実行中のセッションが存在するか判定する。
    pub async fn has_running_session_in_workspace(&self, workspace_id: &str) -> bool {
        {
            let guard = self.active_sessions.lock().await;
            if guard.values().any(|entry| {
                entry.workspace_id == workspace_id && entry.turn_in_progress.load(Ordering::Acquire)
            }) {
                return true;
            }
        }

        self.storage
            .list_sessions(Some(workspace_id))
            .await
            .map(|sessions| sessions.iter().any(|s| s.status == SessionStatus::Running))
            .unwrap_or(false)
    }

    /// 指定 worktree パス配下を使用中の稼働セッションが存在するか判定する。
    pub async fn has_running_session_in_path(
        &self,
        workspace_id: &str,
        target_path: &Path,
    ) -> bool {
        {
            let guard = self.active_sessions.lock().await;
            for entry in guard.values() {
                if entry.workspace_id != workspace_id
                    || !entry.turn_in_progress.load(Ordering::Acquire)
                {
                    continue;
                }
                if path_is_within(Path::new(&entry.working_dir), target_path)
                    || entry
                        .worktree_path
                        .as_deref()
                        .is_some_and(|wt| path_is_within(Path::new(wt), target_path))
                {
                    return true;
                }
            }
        }

        if let Ok(sessions) = self.storage.list_sessions(Some(workspace_id)).await {
            for session in sessions {
                if session.status != SessionStatus::Running {
                    continue;
                }
                if let ExecutionTarget::Local { working_dir } = &session.target
                    && path_is_within(Path::new(working_dir), target_path)
                {
                    return true;
                }
                if session
                    .worktree_path
                    .as_deref()
                    .is_some_and(|wt| path_is_within(Path::new(wt), target_path))
                {
                    return true;
                }
            }
        }

        false
    }

    /// 指定セッションが現在推論ターン実行中か判定する。
    pub async fn is_session_running(&self, session_id: &str) -> bool {
        let guard = self.active_sessions.lock().await;
        guard
            .get(session_id)
            .is_some_and(|entry| entry.turn_in_progress.load(Ordering::Acquire))
    }

    /// セッション単位ロック下で稼働確認・停止・ランタイム回収・DB 削除を直列実行し、
    /// `send_turn` との競合窓口を最小化する。
    pub async fn stop_and_delete_session(
        &self,
        session_id: &str,
        force_stop: bool,
    ) -> Result<nexum_contracts::SessionSummary, OrchestratorError> {
        if force_stop {
            let starting_entry = {
                let guard = self.active_sessions.lock().await;
                guard.get(session_id).cloned()
            };
            if let Some(entry) = starting_entry
                && entry.starting.load(Ordering::Acquire)
            {
                entry.stopping.store(true, Ordering::SeqCst);
                entry.starting_cancel.cancel();
            }
        }

        let lock = self.session_lock(session_id).await;
        let _session_guard = lock.lock().await;

        let session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {session_id}"),
                )
            })?;

        if session.driver_id == "system" {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                format!("cannot delete system session '{session_id}'"),
            ));
        }

        let has_active_workflow = self
            .storage
            .has_active_workflow_for_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        if has_active_workflow {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!(
                    "cannot delete session '{session_id}' while it belongs to an active workflow run"
                ),
            ));
        }

        let existing = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };
        let is_running = existing
            .as_ref()
            .is_some_and(|entry| entry.turn_in_progress.load(Ordering::Acquire))
            || session.status == SessionStatus::Running;

        if is_running && !force_stop {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!(
                    "session '{session_id}' is currently running; pass force_stop=true to stop and delete"
                ),
            ));
        }

        if let Some(entry) = existing {
            entry.stopping.store(true, Ordering::SeqCst);
            entry.starting_cancel.cancel();
            self.expire_all_session_attentions(session_id, "session deleted")
                .await;
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
        }
        self.expire_all_session_attentions(session_id, "session deleted")
            .await;

        if let Some((lease_engine, ledger)) = &self.lease_context {
            release_leases_for_session(
                lease_engine,
                ledger,
                &self.events,
                session_id,
                "session deleted",
            )
            .await;
        }

        let deleted = self
            .storage
            .delete_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        if !deleted {
            return Err(OrchestratorError::new(
                ErrorCode::NotFound,
                format!("session not found: {session_id}"),
            ));
        }

        Ok(session)
    }

    /// セッション削除前にアイドル常駐ワーカー・未解決注意項目・保持中 SSH リースを安全回収する。
    pub async fn cleanup_session_runtime(&self, session_id: &str) {
        let lock = self.session_lock(session_id).await;
        let _session_guard = lock.lock().await;

        let existing = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };
        if let Some(entry) = existing {
            entry.stopping.store(true, Ordering::SeqCst);
            entry.starting_cancel.cancel();
            self.expire_all_session_attentions(session_id, "session deleted")
                .await;
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
        } else {
            self.expire_all_session_attentions(session_id, "session deleted")
                .await;
        }

        if let Some((lease_engine, ledger)) = &self.lease_context {
            release_leases_for_session(
                lease_engine,
                ledger,
                &self.events,
                session_id,
                "session deleted",
            )
            .await;
        }
    }

    /// セッションへ新規ターンを送信する（未起動ならドライバーを起動しバックグラウンドコンシューマを開始）。
    pub async fn send_turn(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<SessionSendTurnResult, OrchestratorError> {
        self.send_turn_with_attachments(session_id, prompt, Vec::new(), None)
            .await
    }

    /// 添付コンテキスト付きでセッションへ新規ターンを送信する。
    pub async fn send_turn_with_attachments(
        &self,
        session_id: &str,
        prompt: String,
        attachments: Vec<StagedAttachment>,
        attached_context_prefix: Option<String>,
    ) -> Result<SessionSendTurnResult, OrchestratorError> {
        if prompt.trim().is_empty() && attachments.is_empty() {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "prompt must not be empty",
            ));
        }

        // 同一 session_id に対する起動・送信・停止のみを直列化し、異なるセッション同士は並列実行を維持する。
        let lock = self.session_lock(session_id).await;
        let session_guard = Arc::clone(&lock).lock_owned().await;

        let (result, _session_guard) = self
            .send_turn_with_attachments_locked(
                session_id,
                prompt,
                attachments,
                attached_context_prefix,
                None,
                lock,
                session_guard,
            )
            .await?;
        Ok(result)
    }

    /// 実行中ターンへ途中入力を注入する（`Idle` や終了レース時は新規ターンへ自動昇格）。
    pub async fn steer_turn(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<SessionSteerResult, OrchestratorError> {
        self.steer_turn_with_attachments(session_id, prompt, Vec::new(), None)
            .await
    }

    /// 添付コンテキスト付きで実行中ターンへ途中入力を注入する。
    ///
    /// ロック順序不変条件: `session_lock(session_id)` を最初に獲得し、
    /// その内側でのみ `attention_session_lock(session_id)` を短時間獲得する。
    pub async fn steer_turn_with_attachments(
        &self,
        session_id: &str,
        prompt: String,
        attachments: Vec<StagedAttachment>,
        attached_context_prefix: Option<String>,
    ) -> Result<SessionSteerResult, OrchestratorError> {
        if prompt.trim().is_empty() && attachments.is_empty() {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "prompt must not be empty",
            ));
        }

        let lock = self.session_lock(session_id).await;
        let session_guard = Arc::clone(&lock).lock_owned().await;

        let session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {session_id}"),
                )
            })?;

        if session.driver_id == "system" || session.driver_id.starts_with("import:") {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                format!("{} sessions do not accept turn steering", session.driver_id),
            ));
        }

        let existing = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };

        // ケース B: コールドスタート起動中または停止処理中はセッションを破壊せず Conflict を返す。
        if let Some(ref entry) = existing
            && (entry.starting.load(Ordering::Acquire) || entry.stopping.load(Ordering::Acquire))
        {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                "session is starting or stopping",
            ));
        }

        // ケース A: 既に Idle またはエントリ不在なら同一 session_guard のまま新規ターンへ昇格する。
        let Some(entry) = existing else {
            return self
                .promote_steer_to_new_turn_locked(
                    session_id,
                    prompt,
                    attachments,
                    attached_context_prefix,
                    lock,
                    session_guard,
                )
                .await;
        };

        if !entry.turn_in_progress.load(Ordering::Acquire) {
            return self
                .promote_steer_to_new_turn_locked(
                    session_id,
                    prompt,
                    attachments,
                    attached_context_prefix,
                    lock,
                    session_guard,
                )
                .await;
        }

        // ケース C: ターン実行中。active_turn_id / live 不在なら収束待ちのうえフォールバックする。
        let active_turn_id = entry
            .active_turn_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let live = entry.live();

        let (Some(active_turn_id), Some(live)) = (active_turn_id, live) else {
            if wait_for_turn_idle(&entry).await {
                return self
                    .promote_steer_to_new_turn_locked(
                        session_id,
                        prompt,
                        attachments,
                        attached_context_prefix,
                        lock,
                        session_guard,
                    )
                    .await;
            }
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                "session turn is finishing",
            ));
        };

        let driver_prompt = if let Some(ref att_prefix) = attached_context_prefix {
            let mut combined = String::with_capacity(att_prefix.len() + prompt.len());
            combined.push_str(att_prefix);
            combined.push_str(&prompt);
            combined
        } else {
            prompt.clone()
        };

        // 二重永続化防止: UserMessage を DB / EventBus へ永続化するより先に live.steer_turn を呼ぶ。
        let steer_res = live
            .steer_turn(DriverTurnInput {
                reasoning_effort: session.reasoning_effort.clone(),
                turn_id: active_turn_id.clone(),
                prompt: driver_prompt,
                permission_mode: session.effective_permission_mode(),
                attachments: attachments.clone(),
            })
            .await;

        match steer_res {
            Ok(()) => {
                if session.reasoning_effort.is_some() {
                    entry.set_reasoning_effort(session.reasoning_effort.clone());
                }
                let stored_content = user_message_search_content(&prompt, &attachments);
                let user_attachments = if attachments.is_empty() {
                    None
                } else {
                    Some(attachments)
                };
                let user_env = self
                    .events
                    .publish_agent_event(
                        session_id,
                        NormalizedAgentEvent::UserMessage {
                            turn_id: active_turn_id.clone(),
                            content: prompt.clone(),
                            attachments: user_attachments,
                        },
                    )
                    .await
                    .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

                self.storage
                    .insert_session_message(
                        session_id,
                        &active_turn_id,
                        "user",
                        &stored_content,
                        user_env.seq_id,
                        user_env.timestamp_ms,
                    )
                    .await
                    .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

                self.resolve_pending_reply_as_turn_attentions(session_id, None, None)
                    .await;

                Ok(SessionSteerResult {
                    turn_id: active_turn_id,
                    accepted_seq_id: user_env.seq_id,
                    delivery: SessionSteerDelivery::Steered,
                })
            }
            Err(DriverError::InvalidState(_)) => {
                // ドライバー側でちょうどターンが終了したレース: コンシューマが turn_in_progress を
                // 落とすのを短時間待機し、収束したら同一 session_guard のまま新規ターンへ昇格する。
                // いずれの場合も shutdown_entry は呼ばず稼働中セッションを壊さない。
                drop(live);
                if wait_for_turn_idle(&entry).await {
                    self.promote_steer_to_new_turn_locked(
                        session_id,
                        prompt,
                        attachments,
                        attached_context_prefix,
                        lock,
                        session_guard,
                    )
                    .await
                } else {
                    Err(OrchestratorError::new(
                        ErrorCode::Conflict,
                        "session turn state changed during steer",
                    ))
                }
            }
            Err(DriverError::Unsupported(msg)) => {
                Err(OrchestratorError::new(ErrorCode::Conflict, msg))
            }
            Err(driver_err) => Err(OrchestratorError::new(
                driver_err.error_code(),
                driver_err.to_string(),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn promote_steer_to_new_turn_locked(
        &self,
        session_id: &str,
        prompt: String,
        attachments: Vec<StagedAttachment>,
        attached_context_prefix: Option<String>,
        session_lock: Arc<Mutex<()>>,
        session_guard: OwnedMutexGuard<()>,
    ) -> Result<SessionSteerResult, OrchestratorError> {
        let (res, _session_guard) = self
            .send_turn_with_attachments_locked(
                session_id,
                prompt,
                attachments,
                attached_context_prefix,
                None,
                session_lock,
                session_guard,
            )
            .await?;
        Ok(SessionSteerResult {
            turn_id: res.turn_id,
            accepted_seq_id: res.accepted_seq_id,
            delivery: SessionSteerDelivery::StartedNewTurn,
        })
    }

    /// チャット欄からの直接返信・途中ステアリング受理時に未解決の `reply_as_turn` 質問を自動クローズする。
    /// ロック順序不変条件: 呼び出し元が `session_lock(session_id)` を保持していること。
    async fn resolve_pending_reply_as_turn_attentions(
        &self,
        session_id: &str,
        resolved_via_attention_id: Option<&str>,
        exclude_turn_id: Option<&str>,
    ) {
        let att_lock = self.attention_session_lock(session_id).await;
        let _att_guard = att_lock.lock().await;
        if let Ok(pending_items) = self
            .storage
            .list_attention_items(None, Some(session_id), Some(AttentionStatus::Pending), 100)
            .await
        {
            let resolved_at = unix_time_ms();
            for item in pending_items {
                if is_reply_as_turn_attention(&item)
                    && Some(item.attention_id.as_str()) != resolved_via_attention_id
                    && (exclude_turn_id.is_none() || item.turn_id.as_deref() != exclude_turn_id)
                    && let Ok(updated) = retry_sqlite_busy(|| {
                        let storage = self.storage.clone();
                        let att_id = item.attention_id.clone();
                        async move {
                            storage
                                .resolve_attention_item(
                                    &att_id,
                                    AttentionStatus::Resolved,
                                    Some("answered in session chat"),
                                    resolved_at,
                                )
                                .await
                        }
                    })
                    .await
                {
                    let _ = self
                        .events
                        .publish_daemon_event(
                            Some(session_id),
                            DaemonEvent::AttentionUpdated {
                                item: Box::new(updated),
                            },
                        )
                        .await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_turn_with_attachments_locked(
        &self,
        session_id: &str,
        prompt: String,
        attachments: Vec<StagedAttachment>,
        attached_context_prefix: Option<String>,
        resolved_via_attention_id: Option<&str>,
        session_lock: Arc<Mutex<()>>,
        session_guard: OwnedMutexGuard<()>,
    ) -> Result<(SessionSendTurnResult, OwnedMutexGuard<()>), OrchestratorError> {
        if prompt.trim().is_empty() && attachments.is_empty() {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "prompt must not be empty",
            ));
        }

        // Phase 1（session_lock 保持）: セッション検証と既存エントリ確認。
        let session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {session_id}"),
                )
            })?;

        if !self.drivers.is_enabled(&session.driver_id) {
            return Err(OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                format!(
                    "driver '{}' is disabled in provider connection settings",
                    session.driver_id
                ),
            ));
        }

        let (entry, session_guard) = self
            .acquire_entry_for_turn_locked(&session, session_lock, session_guard)
            .await?;

        let Some(live) = entry.live() else {
            entry.turn_in_progress.store(false, Ordering::Release);
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!("session {session_id} is shutting down"),
            ));
        };

        if entry.starting_cancel.is_cancelled() {
            entry.turn_in_progress.store(false, Ordering::Release);
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                "session startup cancelled",
            ));
        }

        // 層 1 フォークセッション（`session.fork` の非ネイティブ経路）または
        // Direct Self-Handover（`sessions.self_handover_upto_seq_id` が非 NULL）の
        // 初回ターンに限り、直近履歴（ラッパー・行プレフィックス込み最大 32 KiB 厳密上限）を
        // DriverTurnInput.prompt の先頭にのみ前置注入する（UI UserMessage・DB session_messages は汚さない）。
        let is_pending_handover = self
            .pending_handover_forks
            .lock()
            .await
            .contains(session_id);
        let db_self_handover_upto_seq = match self
            .storage
            .get_session_self_handover_upto_seq(session_id)
            .await
        {
            Ok(seq) => seq,
            Err(err) => {
                entry.turn_in_progress.store(false, Ordering::Release);
                return Err(OrchestratorError::new(err.error_code(), err.to_string()));
            }
        };
        let mem_self_handover_upto_seq = self
            .pending_self_handover_upto_seq
            .lock()
            .await
            .get(session_id)
            .copied();
        let self_handover_upto_seq = match (db_self_handover_upto_seq, mem_self_handover_upto_seq) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };

        let prior_messages = if is_pending_handover
            && session.harness_role.is_none()
            && session.workflow_run_id.is_none()
            && session.external_session_id.is_none()
            && let Some(parent_id) = session.parent_session_id.as_deref()
        {
            self.storage
                .list_session_messages_tail(parent_id, FORK_HANDOVER_CONTEXT_MAX_BYTES)
                .await
                .unwrap_or_default()
        } else if let Some(upto_seq) = self_handover_upto_seq
            && session.harness_role.is_none()
            && session.workflow_run_id.is_none()
        {
            self.storage
                .list_session_messages_tail_up_to_seq(
                    session_id,
                    upto_seq,
                    FORK_HANDOVER_CONTEXT_MAX_BYTES,
                )
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let base_prompt = if let Some(att_prefix) = attached_context_prefix {
            let mut combined = String::with_capacity(att_prefix.len() + prompt.len());
            combined.push_str(&att_prefix);
            combined.push_str(&prompt);
            combined
        } else {
            prompt.clone()
        };

        let driver_prompt = if let Some(handover_block) =
            build_fork_handover_block(&prior_messages, FORK_HANDOVER_CONTEXT_MAX_BYTES)
        {
            let mut combined = String::with_capacity(handover_block.len() + base_prompt.len());
            combined.push_str(&handover_block);
            combined.push_str(&base_prompt);
            combined
        } else {
            base_prompt
        };

        let turn_id = new_id("turn");

        if entry.starting_cancel.is_cancelled() {
            entry.turn_in_progress.store(false, Ordering::Release);
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                "session startup cancelled",
            ));
        }

        // アイドル自動回収タイマーを無効化する。
        entry.idle_generation.fetch_add(1, Ordering::AcqRel);

        // R2 + R4: turn_gate を保持しない状態で pending_send_turn_id をセットしてドライバー受理を先行実行する。
        // これにより (a) デッドロックを回避しつつ、(b) 対象ターンの早着 TextDelta/TurnFinished を
        // UserMessage 永続化完了まで待機させ、(c) 旧ターン遅延 TurnFinished を is_stale_turn と厳密判定する。
        let pending_guard = PendingSendGuard::new(
            Arc::clone(&entry.pending_send_turn_id),
            Arc::clone(&entry.pending_send_settled),
            turn_id.clone(),
        );

        if let Err(driver_err) = live
            .send_turn(DriverTurnInput {
                reasoning_effort: session.reasoning_effort.clone(),
                turn_id: turn_id.clone(),
                prompt: driver_prompt,
                permission_mode: session.effective_permission_mode(),
                attachments: attachments.clone(),
            })
            .await
        {
            pending_guard.settle();
            let msg = driver_err.to_string();
            // 実行中競合（未 shutdown の InvalidState / Conflict）はセッションを破棄せず
            // SessionStatus::Error へも遷移させず、稼働中セッションを維持したまま Conflict を返す。
            if is_driver_busy_conflict(&driver_err) {
                let has_active_turn = entry
                    .active_turn_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                if !has_active_turn {
                    entry.turn_in_progress.store(false, Ordering::Release);
                }
                return Err(OrchestratorError::new(ErrorCode::Conflict, msg));
            }

            drop(live);
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
            let _ = self
                .storage
                .bind_session_worker(session_id, None, unix_time_ms())
                .await;
            let leftover_turn = entry
                .active_turn_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(failed_turn_id) = leftover_turn {
                let _gate = entry.turn_gate.lock().await;
                let _ = self
                    .events
                    .finalize_turn_and_publish(
                        session_id,
                        NormalizedAgentEvent::TurnFinished {
                            turn_id: failed_turn_id.clone(),
                            stop_reason: TurnStopReason::Error,
                        },
                        Some(&failed_turn_id),
                        Some((SessionStatus::Error, Some(&msg))),
                        None,
                        false,
                        Some(&entry.turn_in_progress),
                    )
                    .await;
            } else {
                let _ = self
                    .storage
                    .set_session_active_turn(session_id, None, unix_time_ms())
                    .await;
                let _ = self
                    .update_and_emit_status(session_id, SessionStatus::Error, Some(&msg))
                    .await;
            }
            return Err(OrchestratorError::new(driver_err.error_code(), msg));
        }

        if session.reasoning_effort.is_some() {
            entry.set_reasoning_effort(session.reasoning_effort.clone());
        }

        // ドライバー受理成功後に turn_gate 下で UserMessage 永続化・active_turn_id 設定・Running 遷移を行う。
        // 完了後に pending_guard.settle() で待機中コンシューマを起床させ、UserMessage.seq_id < TextDelta/TurnFinished.seq_id を保証する。
        let stored_content = user_message_search_content(&prompt, &attachments);
        let user_attachments = if attachments.is_empty() {
            None
        } else {
            Some(attachments)
        };
        let mut user_persisted = false;
        let persist_result: Result<nexum_contracts::WsServerEnvelope, OrchestratorError> = {
            let _turn_gate = entry.turn_gate.lock().await;

            let user_env = self
                .events
                .publish_agent_event(
                    session_id,
                    NormalizedAgentEvent::UserMessage {
                        turn_id: turn_id.clone(),
                        content: prompt.clone(),
                        attachments: user_attachments,
                    },
                )
                .await
                .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()));

            match user_env {
                Ok(env) => {
                    user_persisted = true;
                    if let Err(err) = self
                        .storage
                        .insert_session_message(
                            session_id,
                            &turn_id,
                            "user",
                            &stored_content,
                            env.seq_id,
                            env.timestamp_ms,
                        )
                        .await
                    {
                        Err(OrchestratorError::new(err.error_code(), err.to_string()))
                    } else {
                        let turn_started_ts = unix_time_ms();
                        *entry
                            .active_turn_id
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(turn_id.clone());
                        if let Err(err) = self
                            .storage
                            .set_session_active_turn(session_id, Some(&turn_id), turn_started_ts)
                            .await
                        {
                            Err(OrchestratorError::new(err.error_code(), err.to_string()))
                        } else {
                            let _ = self
                                .storage
                                .touch_session_turn_started(session_id, turn_started_ts)
                                .await;
                            match self
                                .update_and_emit_status(session_id, SessionStatus::Running, None)
                                .await
                            {
                                Ok(()) => Ok(env),
                                Err(err) => Err(err),
                            }
                        }
                    }
                }
                Err(err) => Err(err),
            }
        };

        let user_env = match persist_result {
            Ok(env) => {
                pending_guard.settle();
                env
            }
            Err(persist_err) => {
                // R4: live.send_turn 受理後の DB 永続化失敗時は、新規送信を禁止（turn_in_progress=true）
                // したまま当該ターンのキャンセル・セッション停止・状態回復を確実に実施する。
                let _ = live.cancel_turn().await;
                drop(live);
                self.remove_entry_if_same(session_id, &entry).await;
                shutdown_entry(&entry).await;
                pending_guard.settle();
                *entry
                    .active_turn_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                let _ = self
                    .storage
                    .bind_session_worker(session_id, None, unix_time_ms())
                    .await;
                if user_persisted {
                    // UserMessage 永続化済みの場合は TurnFinished(Error) + SessionStatus::Error +
                    // active_turn_id クリアを原子補完する。補完自体も失敗した場合は R3 起動回収で
                    // 検出できるよう DB 上の active_turn_id を消去せず残す。
                    let _gate = entry.turn_gate.lock().await;
                    let _ = self
                        .events
                        .finalize_turn_and_publish(
                            session_id,
                            NormalizedAgentEvent::TurnFinished {
                                turn_id: turn_id.clone(),
                                stop_reason: TurnStopReason::Error,
                            },
                            Some(&turn_id),
                            Some((SessionStatus::Error, Some(&persist_err.message))),
                            None,
                            false,
                            None,
                        )
                        .await;
                } else {
                    let _ = self
                        .storage
                        .set_session_active_turn(session_id, None, unix_time_ms())
                        .await;
                }
                entry.turn_in_progress.store(false, Ordering::Release);
                return Err(persist_err);
            }
        };

        // 初回ターン送信が成功した後にのみ引き継ぎ待機マークを解除する（送信失敗時の再送で履歴を失わないため）。
        if is_pending_handover {
            self.pending_handover_forks.lock().await.remove(session_id);
        }
        if self_handover_upto_seq.is_some() {
            self.pending_self_handover_upto_seq
                .lock()
                .await
                .remove(session_id);
            let _ = self
                .storage
                .clear_session_self_handover(session_id, unix_time_ms())
                .await;
        }

        // チャット欄からの直接返信で次ターンが送信された場合、前ターン以前の未解決 reply_as_turn 質問を自動クローズする。
        // 当該ターン自身が早着起票した質問は誤クローズしないよう turn_id で除外する。
        // ロック順序不変条件: session_guard 保持中 → attention_session_lock を短時間獲得。
        self.resolve_pending_reply_as_turn_attentions(
            session_id,
            resolved_via_attention_id,
            Some(&turn_id),
        )
        .await;

        Ok((
            SessionSendTurnResult {
                turn_id,
                accepted_seq_id: user_env.seq_id,
            },
            session_guard,
        ))
    }

    /// 実行中のターンをキャンセルする。未起動・非実行中なら `Ok(false)` を返す。
    pub async fn cancel_turn(&self, session_id: &str) -> Result<bool, OrchestratorError> {
        let session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        if session.is_none() {
            return Err(OrchestratorError::new(
                ErrorCode::NotFound,
                format!("session not found: {session_id}"),
            ));
        }

        let entry = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };

        let Some(entry) = entry else {
            return Ok(false);
        };

        if entry.starting.load(Ordering::Acquire) {
            entry.starting_cancel.cancel();
            // TOCTOU 対策: cancel() 直前に Phase 3 が完了して starting=false / live=Some へ
            // 遷移していた場合は、そのまま下の live.cancel_turn() へフォールスルーする。
            if entry.starting.load(Ordering::Acquire) || entry.live().is_none() {
                self.expire_session_attentions(session_id, "turn cancelled")
                    .await;
                return Ok(true);
            }
        }

        if !entry.turn_in_progress.load(Ordering::Acquire) {
            return Ok(false);
        }

        let Some(live) = entry.live() else {
            return Ok(false);
        };

        live.cancel_turn()
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        self.expire_session_attentions(session_id, "turn cancelled")
            .await;
        Ok(true)
    }

    /// セッションの背後プロセスを停止し、ステータスを `Stopped` へ更新する（履歴は DB に保持）。
    pub async fn stop_session(&self, session_id: &str) -> Result<bool, OrchestratorError> {
        // コールドスタート待機中であれば session_lock 獲得前に即座に起動キャンセルを発火する。
        {
            let starting_entry = {
                let guard = self.active_sessions.lock().await;
                guard.get(session_id).cloned()
            };
            if let Some(entry) = starting_entry
                && entry.starting.load(Ordering::Acquire)
            {
                entry.stopping.store(true, Ordering::SeqCst);
                entry.starting_cancel.cancel();
            }
        }

        let lock = self.session_lock(session_id).await;
        let _session_guard = lock.lock().await;

        let session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        if session.is_none() {
            return Err(OrchestratorError::new(
                ErrorCode::NotFound,
                format!("session not found: {session_id}"),
            ));
        }

        let existing = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };

        if let Some(entry) = existing {
            entry.stopping.store(true, Ordering::SeqCst);
            entry.starting_cancel.cancel();
            // stopping 標示直後・shutdown_entry 前に先行して Pending を Expired 化し、
            // 停止進行中の attention.resolve がドライバ未配送の虚偽 Resolved を返す競合を防ぐ。
            self.expire_session_attentions(session_id, "session stopped")
                .await;
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;

            // shutdown() 中にドライバが自ら TurnFinished を送出しなかった場合のみ補完発火する。
            let leftover_turn = entry
                .active_turn_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(tid) = leftover_turn {
                let _gate = entry.turn_gate.lock().await;
                let _ = self
                    .events
                    .finalize_turn_and_publish(
                        session_id,
                        NormalizedAgentEvent::TurnFinished {
                            turn_id: tid.clone(),
                            stop_reason: TurnStopReason::Cancelled,
                        },
                        Some(&tid),
                        None,
                        None,
                        false,
                        Some(&entry.turn_in_progress),
                    )
                    .await;
            }
        }

        // shutdown_entry 中にコンシューマが追加した残存分も確実に回収する。
        self.expire_session_attentions(session_id, "session stopped")
            .await;

        // セッションが保持・待機中の全 SSH リースを自動解放し、後続待機者を即座に昇格させる。
        if let Some((lease_engine, ledger)) = &self.lease_context {
            release_leases_for_session(
                lease_engine,
                ledger,
                &self.events,
                session_id,
                "session stopped",
            )
            .await;
        }

        self.update_and_emit_status(session_id, SessionStatus::Stopped, None)
            .await?;
        let now = unix_time_ms();
        let _ = self
            .storage
            .set_session_active_turn(session_id, None, now)
            .await;
        let _ = self
            .storage
            .bind_session_worker(session_id, None, now)
            .await;

        Ok(true)
    }

    async fn validate_session_restartable(
        &self,
        session_id: &str,
    ) -> Result<Arc<dyn AgentDriver>, OrchestratorError> {
        let session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {session_id}"),
                )
            })?;

        if session.driver_id == "system" || session.driver_id.starts_with("import:") {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                format!(
                    "sessions using driver '{}' cannot be restarted",
                    session.driver_id
                ),
            ));
        }

        if let Some(run_id) = session.workflow_run_id.as_deref()
            && let Some(run) = self
                .storage
                .get_workflow_run_detail(run_id)
                .await
                .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            && !matches!(
                run.status,
                WorkflowRunStatus::Completed
                    | WorkflowRunStatus::Failed
                    | WorkflowRunStatus::Cancelled
            )
        {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!("session {session_id} belongs to active workflow run {run_id}"),
            ));
        }

        if !self.drivers.is_enabled(&session.driver_id) {
            return Err(OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                format!(
                    "driver '{}' is disabled in provider connection settings",
                    session.driver_id
                ),
            ));
        }
        let driver = self.drivers.get(&session.driver_id).ok_or_else(|| {
            OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                format!("driver not registered: {}", session.driver_id),
            )
        })?;
        let availability = driver.check_availability().await;
        if !availability.available {
            return Err(OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                availability.reason.unwrap_or_else(|| {
                    format!("driver '{}' is currently unavailable", session.driver_id)
                }),
            ));
        }
        Ok(driver)
    }

    /// セッション個別の背後ランタイム（ワーカー／外部 CLI／内蔵ハーネス）を再起動し、
    /// MCP 設定や CLI 環境の変更を会話履歴・`external_session_id` を維持したまま反映する。
    pub async fn restart_session(
        &self,
        session_id: &str,
    ) -> Result<SessionRestartResult, OrchestratorError> {
        // コールドスタート中断を発火する前に再起動可否を事前検証し、
        // 拒否されるべき RPC で進行中の起動処理を誤中断しないようにする。
        let _ = self.validate_session_restartable(session_id).await?;

        // コールドスタート待機中であれば session_lock 獲得前に即座に起動キャンセルを発火する。
        {
            let starting_entry = {
                let guard = self.active_sessions.lock().await;
                guard.get(session_id).cloned()
            };
            if let Some(entry) = starting_entry
                && entry.starting.load(Ordering::Acquire)
            {
                entry.stopping.store(true, Ordering::SeqCst);
                entry.starting_cancel.cancel();
            }
        }

        let lock = self.session_lock(session_id).await;
        let session_guard = Arc::clone(&lock).lock_owned().await;

        // session_lock 獲得後に変動し得る条件（セッション・workflow_run・ドライバー状態）を再確認する。
        let driver = self.validate_session_restartable(session_id).await?;

        // 既存ランタイムがある場合は停止順序を厳守し、旧ワーカー／外部 CLI の完全終了を確認する。
        let existing = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };
        if let Some(entry) = existing {
            let was_turn_in_progress = entry.turn_in_progress.load(Ordering::Acquire)
                || entry
                    .active_turn_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();

            entry.stopping.store(true, Ordering::SeqCst);
            entry.starting_cancel.cancel();

            // 実行中ターン中断時はブロッキング Pending Attention のみを失効し、
            // Idle 中の reply_as_turn 質問と非ブロッキング AgentTask は保持する。
            if was_turn_in_progress {
                expire_session_attentions_inner(
                    &self.storage,
                    &self.events,
                    &self.attention_locks,
                    self.sql_approval_context.as_ref(),
                    session_id,
                    "session restarted",
                    false,
                    true,
                    None,
                    true,
                )
                .await;
            }

            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;

            // 旧ランタイム終了確認後、未終了ターンがあれば TurnFinished(Cancelled) を厳密に 1 回だけ記録する。
            let leftover_turn = entry
                .active_turn_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(tid) = leftover_turn {
                let _gate = entry.turn_gate.lock().await;
                let _ = self
                    .events
                    .finalize_turn_and_publish(
                        session_id,
                        NormalizedAgentEvent::TurnFinished {
                            turn_id: tid.clone(),
                            stop_reason: TurnStopReason::Cancelled,
                        },
                        Some(&tid),
                        None,
                        None,
                        false,
                        Some(&entry.turn_in_progress),
                    )
                    .await;
            }

            if was_turn_in_progress {
                expire_session_attentions_inner(
                    &self.storage,
                    &self.events,
                    &self.attention_locks,
                    self.sql_approval_context.as_ref(),
                    session_id,
                    "session restarted",
                    false,
                    true,
                    None,
                    true,
                )
                .await;
            }
        }

        if let Some((lease_engine, ledger)) = &self.lease_context {
            release_leases_for_session(
                lease_engine,
                ledger,
                &self.events,
                session_id,
                "session restarted",
            )
            .await;
        }

        let now = unix_time_ms();
        let _ = self
            .storage
            .set_session_active_turn(session_id, None, now)
            .await;
        let _ = self
            .storage
            .bind_session_worker(session_id, None, now)
            .await;

        // 旧ランタイム終了直前に更新された external_session_id を含め最新スナップショットを再取得する。
        let latest_session = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {session_id}"),
                )
            })?;

        // 非ネイティブ再開ドライバー（内蔵ハーネス等）で既存会話がある場合は次ターンへの自己ハンドオーバーを予約する。
        // ネイティブ再開対応かつ external_session_id 保有時は二重注入を防ぐため設定しない。
        let caps = driver.capabilities();
        if !caps.supports_native_resume
            && latest_session.harness_role.is_none()
            && latest_session.workflow_run_id.is_none()
            && let Ok((events, _)) = self.storage.list_session_events(session_id, None, 1).await
            && let Some(first_event) = events.first()
        {
            let latest_seq = self.events.current_seq_id().max(first_event.seq_id);
            self.pending_self_handover_upto_seq
                .lock()
                .await
                .insert(session_id.to_owned(), latest_seq);
        }

        // 常駐ランタイム型（acp:*, codex, nexum-harness 等）は即時ウォーム起動して MCP/CLI 設定を即検証し、
        // ターン都度起動型（claude-cli 等）は外部 CLI のダミー起動をせず新ワーカー／設定状態の再準備のみ行う。
        let (new_entry, _session_guard) = match self
            .start_fresh_entry_locked(&latest_session, lock, session_guard, false)
            .await
        {
            Ok(started) => started,
            Err(err) => {
                if err.code != ErrorCode::Conflict {
                    let _ = self
                        .update_and_emit_status(
                            session_id,
                            SessionStatus::Error,
                            Some(err.message.as_str()),
                        )
                        .await;
                }
                return Err(err);
            }
        };

        self.schedule_idle_worker_retirement(
            session_id.to_owned(),
            Arc::downgrade(&new_entry),
            Arc::clone(&new_entry.idle_generation),
        );

        self.update_and_emit_status(session_id, SessionStatus::Idle, None)
            .await?;

        let updated = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {session_id}"),
                )
            })?;

        Ok(SessionRestartResult {
            session: updated,
            restarted_runtime: true,
        })
    }

    /// 親子セッションのワークフローエッジを登録し、上流の未解決注意項目の下流ブロック数を再計算・配信する。
    pub async fn record_parent_child_edge(
        &self,
        workspace_id: &str,
        parent_session_id: &str,
        child_session_id: &str,
    ) -> Result<(), OrchestratorError> {
        if parent_session_id == child_session_id {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "parent_session_id cannot equal child_session_id",
            ));
        }

        let edge = WorkflowEdge {
            edge_id: new_id("edge"),
            workspace_id: workspace_id.to_owned(),
            source_node_id: parent_session_id.to_owned(),
            target_node_id: child_session_id.to_owned(),
            kind: WorkflowEdgeKind::ParentChild,
            label: None,
            created_at_ms: unix_time_ms(),
        };

        retry_sqlite_busy(|| {
            let storage = self.storage.clone();
            let edge = edge.clone();
            async move {
                storage
                    .upsert_workflow_edge(&edge, Some(parent_session_id), Some(child_session_id))
                    .await
            }
        })
        .await
        .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        self.recompute_and_emit_blocked_counts(workspace_id).await
    }

    /// ワークスペース内の未解決注意項目の `blocked_downstream_count` を再計算し、変化分をイベント配信する。
    pub async fn recompute_and_emit_blocked_counts(
        &self,
        workspace_id: &str,
    ) -> Result<(), OrchestratorError> {
        recompute_and_emit_blocked_counts_inner(
            &self.storage,
            &self.events,
            &self.attention_locks,
            workspace_id,
        )
        .await
    }

    /// 指定セッションの未解決注意項目を `Expired` 化し、各更新をイベント配信する。
    ///
    /// 非ブロッキング起票の `AgentTask` はターン終了・停止後も受信箱に残すため除外する。
    pub async fn expire_session_attentions(&self, session_id: &str, reason: &str) {
        expire_session_attentions_inner(
            &self.storage,
            &self.events,
            &self.attention_locks,
            self.sql_approval_context.as_ref(),
            session_id,
            reason,
            false,
            false,
            None,
            true,
        )
        .await;
    }

    /// セッション削除時専用: 非ブロッキング `AgentTask` を含むすべての未解決注意項目を `Expired` 化する。
    async fn expire_all_session_attentions(&self, session_id: &str, reason: &str) {
        expire_session_attentions_inner(
            &self.storage,
            &self.events,
            &self.attention_locks,
            self.sql_approval_context.as_ref(),
            session_id,
            reason,
            true,
            false,
            None,
            true,
        )
        .await;
    }

    /// `attention.create_task` RPC 経由で非ブロッキングの確認タスク（`AttentionKind::AgentTask`）を起票する。
    pub async fn create_attention_task(
        &self,
        params: AttentionCreateTaskParams,
    ) -> Result<AttentionItem, OrchestratorError> {
        let session = self
            .storage
            .get_session(&params.session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("session not found: {}", params.session_id),
                )
            })?;

        let title = params.title.trim();
        if title.is_empty() {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "title must not be empty",
            ));
        }
        if title.chars().count() > 240 {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "title must be at most 240 characters",
            ));
        }

        let description = params
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(desc) = description.as_deref()
            && desc.chars().count() > 4000
        {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "description must be at most 4000 characters",
            ));
        }

        let options = match params.options {
            Some(opts) if !opts.is_empty() => {
                if opts.len() > 8 {
                    return Err(OrchestratorError::new(
                        ErrorCode::InvalidParams,
                        "options must contain at most 8 items",
                    ));
                }
                let mut seen_ids = HashSet::with_capacity(opts.len());
                let mut validated = Vec::with_capacity(opts.len());
                for opt in opts {
                    let option_id = opt.option_id.trim();
                    if option_id.is_empty() {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            "option_id must not be empty",
                        ));
                    }
                    if option_id.chars().count() > 64 {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            "option_id must be at most 64 characters",
                        ));
                    }
                    if !seen_ids.insert(option_id.to_owned()) {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            format!("duplicate option_id: {option_id}"),
                        ));
                    }
                    let label = opt.label.trim();
                    if label.is_empty() {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            "option label must not be empty",
                        ));
                    }
                    if label.chars().count() > 120 {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            "option label must be at most 120 characters",
                        ));
                    }
                    let opt_desc = opt
                        .description
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(d) = opt_desc.as_deref()
                        && d.chars().count() > 500
                    {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            "option description must be at most 500 characters",
                        ));
                    }
                    validated.push(AttentionOption {
                        option_id: option_id.to_owned(),
                        label: label.to_owned(),
                        description: opt_desc,
                        tone: opt.tone,
                    });
                }
                validated
            }
            _ => vec![AttentionOption {
                option_id: "acknowledge".to_owned(),
                label: "Acknowledge".to_owned(),
                description: None,
                tone: AttentionOptionTone::ApproveOnce,
            }],
        };

        let item = AttentionItem {
            attention_id: new_id("att"),
            workspace_id: session.workspace_id,
            session_id: session.session_id,
            turn_id: params
                .turn_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            kind: AttentionKind::AgentTask,
            status: AttentionStatus::Pending,
            title: title.to_owned(),
            description,
            payload_json: Some(r#"{"non_blocking":true}"#.to_owned()),
            options,
            blocked_downstream_count: 0,
            resolution_summary: None,
            created_at_ms: unix_time_ms(),
            resolved_at_ms: None,
        };

        let created = retry_sqlite_busy(|| {
            let storage = self.storage.clone();
            let item = item.clone();
            async move { storage.create_attention_item(&item).await }
        })
        .await
        .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        let _ = self
            .events
            .publish_daemon_event(
                Some(&created.session_id),
                DaemonEvent::AttentionCreated {
                    item: Box::new(created.clone()),
                },
            )
            .await;

        Ok(created)
    }

    /// 待機中の注意項目を解決する（稼働中 `LiveSession` へのインメモリ直接配送を先行実行）。
    ///
    /// `SecretInput` / `SecretResponse` の平文は DB・イベント・ログへ一切保存しない。
    /// `reply_as_turn` 型の `ClarificationQuestion`（ACP `ask_question`）または `AgentTask`
    /// （アシスタント応答テキスト自動検出）の場合は、`session_lock → attention_session_lock` の
    /// 順序を守り、次ターン送信が必要な操作（`TextResponse` 等）のみ送信成功後に `Resolved` へ
    /// 遷移させる（送信失敗時は `Pending` のままエラーを返す）。
    /// `AgentTask` に対する確認済み（`SelectOption("acknowledge")` / `Approve` / `Deny`）は
    /// 次ターンを送信せず即座に `Resolved` へ更新する。
    pub async fn resolve_attention(
        &self,
        attention_id: &str,
        decision: AttentionDecision,
    ) -> Result<AttentionItem, OrchestratorError> {
        let initial = self
            .storage
            .get_attention_item(attention_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("attention item not found: {attention_id}"),
                )
            })?;

        if is_reply_as_turn_attention(&initial) {
            // ロック順序不変条件: 必ず session_lock → attention_session_lock の順で獲得する。
            let session_lock = self.session_lock(&initial.session_id).await;
            let session_guard = Arc::clone(&session_lock).lock_owned().await;

            let att_lock = self.attention_session_lock(&initial.session_id).await;
            let (reply_prompt_opt, resolution_summary) = {
                let _att_guard = att_lock.lock().await;
                let item = self
                    .storage
                    .get_attention_item(attention_id)
                    .await
                    .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
                    .ok_or_else(|| {
                        OrchestratorError::new(
                            ErrorCode::NotFound,
                            format!("attention item not found: {attention_id}"),
                        )
                    })?;

                if item.status != AttentionStatus::Pending {
                    return Err(OrchestratorError::new(
                        ErrorCode::Conflict,
                        format!("attention item is already resolved: {attention_id}"),
                    ));
                }

                validate_decision_for_item(&item, &decision)?;

                let immediate_summary = match (item.kind, &decision) {
                    (_, AttentionDecision::Deny { .. }) => {
                        Some(decision.to_safe_resolution_summary(item.kind))
                    }
                    (
                        AttentionKind::AgentTask,
                        AttentionDecision::Approve | AttentionDecision::ApproveAlways,
                    ) => Some(decision.to_safe_resolution_summary(item.kind)),
                    (AttentionKind::AgentTask, AttentionDecision::SelectOption { option_id })
                        if option_id == "acknowledge" || !is_reply_as_turn_attention(&item) =>
                    {
                        Some(decision.to_safe_resolution_summary(item.kind))
                    }
                    _ => None,
                };

                if let Some(summary) = immediate_summary {
                    let resolved_at = unix_time_ms();
                    let updated = retry_sqlite_busy(|| {
                        let storage = self.storage.clone();
                        let summary = summary.clone();
                        async move {
                            storage
                                .resolve_attention_item(
                                    attention_id,
                                    AttentionStatus::Resolved,
                                    Some(&summary),
                                    resolved_at,
                                )
                                .await
                        }
                    })
                    .await
                    .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

                    let _ = self
                        .events
                        .publish_daemon_event(
                            Some(&updated.session_id),
                            DaemonEvent::AttentionUpdated {
                                item: Box::new(updated.clone()),
                            },
                        )
                        .await;
                    return Ok(updated);
                }

                match &decision {
                    AttentionDecision::SelectOption { option_id } => {
                        let selected = item
                            .options
                            .iter()
                            .find(|opt| opt.option_id == *option_id)
                            .ok_or_else(|| {
                                OrchestratorError::new(
                                    ErrorCode::InvalidParams,
                                    format!("unknown option_id '{option_id}' for reply"),
                                )
                            })?;
                        (
                            Some(selected.label.clone()),
                            format!("option selected: {option_id}"),
                        )
                    }
                    AttentionDecision::TextResponse { text } => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            return Err(OrchestratorError::new(
                                ErrorCode::InvalidParams,
                                "text response must not be empty",
                            ));
                        }
                        (
                            Some(trimmed.to_owned()),
                            "text response submitted".to_owned(),
                        )
                    }
                    _ => {
                        return Err(OrchestratorError::new(
                            ErrorCode::InvalidParams,
                            "decision kind is incompatible with reply_as_turn attention",
                        ));
                    }
                }
            };

            let reply_prompt = reply_prompt_opt.expect("non-deny branch produces reply prompt");
            let (_turn_res, _session_guard) = self
                .send_turn_with_attachments_locked(
                    &initial.session_id,
                    reply_prompt,
                    Vec::new(),
                    None,
                    Some(attention_id),
                    session_lock,
                    session_guard,
                )
                .await?;

            // send_turn 成功後にのみ attention_session_lock を再獲得し Resolved へ更新する。
            // ロック順序: _session_guard 保持中 → att_lock。
            let _att_guard = att_lock.lock().await;
            let resolved_at = unix_time_ms();
            let updated = retry_sqlite_busy(|| {
                let storage = self.storage.clone();
                let summary = resolution_summary.clone();
                async move {
                    storage
                        .resolve_attention_item(
                            attention_id,
                            AttentionStatus::Resolved,
                            Some(&summary),
                            resolved_at,
                        )
                        .await
                }
            })
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

            let _ = self
                .events
                .publish_daemon_event(
                    Some(&updated.session_id),
                    DaemonEvent::AttentionUpdated {
                        item: Box::new(updated.clone()),
                    },
                )
                .await;

            return Ok(updated);
        }

        let lock = self.attention_session_lock(&initial.session_id).await;
        let _guard = lock.lock().await;

        let item = self
            .storage
            .get_attention_item(attention_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("attention item not found: {attention_id}"),
                )
            })?;

        if item.status != AttentionStatus::Pending {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!("attention item is already resolved: {attention_id}"),
            ));
        }

        validate_decision_for_item(&item, &decision)?;

        let live = {
            let entry = {
                let guard = self.active_sessions.lock().await;
                guard.get(&item.session_id).cloned()
            };
            entry.and_then(|e| e.live())
        };

        if !is_daemon_managed_attention(&item)
            && let Some(live) = live
            && let Err(driver_err) = live.resolve_attention(attention_id, decision.clone()).await
        {
            return Err(map_attention_driver_error(&driver_err, item.kind));
        }

        let summary = decision.to_safe_resolution_summary(item.kind);
        let resolved_at = unix_time_ms();
        let updated = retry_sqlite_busy(|| {
            let storage = self.storage.clone();
            let summary = summary.clone();
            async move {
                storage
                    .resolve_attention_item(
                        attention_id,
                        AttentionStatus::Resolved,
                        Some(&summary),
                        resolved_at,
                    )
                    .await
            }
        })
        .await
        .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        let _ = self
            .events
            .publish_daemon_event(
                Some(&updated.session_id),
                DaemonEvent::AttentionUpdated {
                    item: Box::new(updated.clone()),
                },
            )
            .await;

        Ok(updated)
    }

    /// 待機中の注意項目を却下（`Dismissed`）し、稼働中 `LiveSession` があれば待機を安全解除する。
    pub async fn dismiss_attention(
        &self,
        attention_id: &str,
        reason: Option<String>,
    ) -> Result<AttentionItem, OrchestratorError> {
        let initial = self
            .storage
            .get_attention_item(attention_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("attention item not found: {attention_id}"),
                )
            })?;

        // ロック順序不変条件: reply_as_turn 型は session_lock → attention_session_lock の順で獲得する。
        let _session_guard = if is_reply_as_turn_attention(&initial) {
            let s_lock = self.session_lock(&initial.session_id).await;
            Some(s_lock.lock_owned().await)
        } else {
            None
        };

        let lock = self.attention_session_lock(&initial.session_id).await;
        let _guard = lock.lock().await;

        let item = self
            .storage
            .get_attention_item(attention_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
            .ok_or_else(|| {
                OrchestratorError::new(
                    ErrorCode::NotFound,
                    format!("attention item not found: {attention_id}"),
                )
            })?;

        if item.status != AttentionStatus::Pending {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!("attention item is already resolved: {attention_id}"),
            ));
        }

        let live = {
            let entry = {
                let guard = self.active_sessions.lock().await;
                guard.get(&item.session_id).cloned()
            };
            entry.and_then(|e| e.live())
        };

        if !is_daemon_managed_attention(&item)
            && let Some(live) = live
        {
            let _ = live
                .resolve_attention(
                    attention_id,
                    AttentionDecision::Deny {
                        reason: reason.clone(),
                    },
                )
                .await;
        }

        let summary = if item.kind == AttentionKind::SecretInput {
            "denied".to_owned()
        } else {
            AttentionDecision::Deny { reason }.to_safe_resolution_summary(item.kind)
        };

        let resolved_at = unix_time_ms();
        let updated = retry_sqlite_busy(|| {
            let storage = self.storage.clone();
            let summary = summary.clone();
            async move {
                storage
                    .resolve_attention_item(
                        attention_id,
                        AttentionStatus::Dismissed,
                        Some(&summary),
                        resolved_at,
                    )
                    .await
            }
        })
        .await
        .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        let _ = self
            .events
            .publish_daemon_event(
                Some(&updated.session_id),
                DaemonEvent::AttentionUpdated {
                    item: Box::new(updated.clone()),
                },
            )
            .await;

        Ok(updated)
    }

    /// 指定 worktree パス配下を保持するアイドル状態の `LiveSession` をシャットダウン・回収する。
    /// 稼働中（`Running`）セッションが残っている場合は `ErrorCode::Conflict` を返す。
    pub async fn shutdown_sessions_in_path(
        &self,
        workspace_id: &str,
        target_path: &Path,
    ) -> Result<(), OrchestratorError> {
        let entries: Vec<Arc<ActiveSessionEntry>> = {
            let mut guard = self.active_sessions.lock().await;
            let mut keys_to_remove = Vec::new();
            for (key, entry) in guard.iter() {
                if entry.workspace_id != workspace_id {
                    continue;
                }
                let matches_path = path_is_within(Path::new(&entry.working_dir), target_path)
                    || entry
                        .worktree_path
                        .as_deref()
                        .is_some_and(|wt| path_is_within(Path::new(wt), target_path));
                if !matches_path {
                    continue;
                }
                if entry.turn_in_progress.load(Ordering::Acquire) {
                    return Err(OrchestratorError::new(
                        ErrorCode::Conflict,
                        "worktree has running sessions; stop them before removing",
                    ));
                }
                keys_to_remove.push(key.clone());
            }
            keys_to_remove
                .into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };

        for entry in entries {
            shutdown_entry(&entry).await;
        }
        Ok(())
    }

    /// 指定ワークスペースに紐づく全ライブハンドルを停止・破棄する（ワークスペース削除前クリーンアップ）。
    pub async fn shutdown_workspace_sessions(&self, workspace_id: &str) {
        let entries: Vec<Arc<ActiveSessionEntry>> = {
            let mut guard = self.active_sessions.lock().await;
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| entry.workspace_id == workspace_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };

        for entry in entries {
            shutdown_entry(&entry).await;
        }
    }

    /// 指定ワークスペースのアイドルなライブハンドルだけを停止・破棄する。
    ///
    /// 判定と取り外しを `active_sessions` ロック下で一括に行い、並行して開始したターンを
    /// 強制終了しない。推論ターン実行中のハンドルが残った場合は `false` を返す。
    pub async fn shutdown_idle_workspace_sessions(&self, workspace_id: &str) -> bool {
        let (entries, all_idle) = {
            let mut guard = self.active_sessions.lock().await;
            let mut all_idle = true;
            let mut keys = Vec::new();
            for (key, entry) in guard.iter() {
                if entry.workspace_id != workspace_id {
                    continue;
                }
                if entry.turn_in_progress.load(Ordering::Acquire) {
                    all_idle = false;
                } else {
                    keys.push(key.clone());
                }
            }
            let entries: Vec<Arc<ActiveSessionEntry>> = keys
                .into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect();
            (entries, all_idle)
        };

        for entry in entries {
            shutdown_entry(&entry).await;
        }
        all_idle
    }

    /// セッション単位ロック下で `session.update` を反映する。
    ///
    /// メタデータのみの更新も同じロックで直列化する。ドライバー切替・モデル変更・ワークツリー解除は
    /// 推論ターン実行中なら `Conflict` で拒否し、DB 更新後にアイドルランタイムを破棄して次回
    /// `send_turn` で更新後の設定により再起動させる。ドライバー切替時はネイティブ再開待ちのフォーク
    /// マークを外し、自身の会話があれば `self_handover_upto_seq_id` へ、初回ターン前なら親会話の
    /// ハンドオーバーへ引き継ぎを切り替える。
    pub async fn update_session_with_runtime_sync(
        &self,
        params: &SessionUpdateParams,
    ) -> Result<SessionSummary, OrchestratorError> {
        let session_id = params.session_id.as_str();
        let lock = self.session_lock(session_id).await;
        let _session_guard = lock.lock().await;

        let storage_err =
            |err: StorageError| OrchestratorError::new(err.error_code(), err.to_string());
        let not_found = || {
            OrchestratorError::new(
                ErrorCode::NotFound,
                format!("session not found: {session_id}"),
            )
        };
        let existing = self
            .storage
            .get_session(session_id)
            .await
            .map_err(storage_err)?
            .ok_or_else(not_found)?;
        let is_running =
            existing.status == SessionStatus::Running || self.is_session_running(session_id).await;
        let driver_changed = params
            .driver_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|d| d != existing.driver_id);
        let clearing_worktree = params.clear_worktree_path == Some(true);
        let model_changed = params.update_model
            && params
                .model_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                != existing.model_override.as_deref();
        let next_reasoning_effort = params
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let effort_reset_to_default = params.update_reasoning_effort
            && existing.reasoning_effort.is_some()
            && next_reasoning_effort.is_none();
        if (driver_changed || clearing_worktree || model_changed) && is_running {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!(
                    "session {session_id} is running; stop it before switching driver, model or worktree"
                ),
            ));
        }

        let updated = self
            .storage
            .update_session(params, unix_time_ms())
            .await
            .map_err(storage_err)?
            .ok_or_else(not_found)?;

        if driver_changed {
            // ネイティブ再開待ちのフォークは新ドライバーで再開できないため、自身の会話が未発生なら
            // 親会話のハンドオーバーへ切り替える。自身の会話があれば自己ハンドオーバーを優先する。
            let was_pending_native_fork = self.pending_forks.lock().await.remove(session_id);
            let own_handover = self
                .storage
                .get_session_self_handover_upto_seq(session_id)
                .await
                .map_err(storage_err)?;
            let mut handover_forks = self.pending_handover_forks.lock().await;
            if own_handover.is_some() {
                handover_forks.remove(session_id);
            } else if was_pending_native_fork && updated.parent_session_id.is_some() {
                handover_forks.insert(session_id.to_owned());
            }
        }
        if driver_changed
            || clearing_worktree
            || model_changed
            || (effort_reset_to_default && !is_running)
        {
            let evicted = self.active_sessions.lock().await.remove(session_id);
            if let Some(entry) = evicted {
                shutdown_entry(&entry).await;
                let _ = self
                    .storage
                    .bind_session_worker(session_id, None, unix_time_ms())
                    .await;
            }
        } else if effort_reset_to_default && is_running {
            let guard = self.active_sessions.lock().await;
            if let Some(entry) = guard.get(session_id) {
                entry.needs_runtime_recreate.store(true, Ordering::Release);
            }
        }
        Ok(updated)
    }

    /// 稼働中の全ライブセッションおよびデタッチワーカーをタイムアウト保護付きでグレースフル終了する。
    pub async fn shutdown_all(&self) {
        self.shutdown_all_workers().await;
    }

    /// `preserve_workers: false` 終了時: 全 Session ワーカー（およびインプロセスセッション）を完全停止し、
    /// ワーカープロセスの OS 消滅と `<worker_dir>` 掃除を確認する。
    pub async fn shutdown_all_workers(&self) {
        let entries: Vec<Arc<ActiveSessionEntry>> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, entry)| entry).collect()
        };

        let mut wait_pids: Vec<(u32, Option<PathBuf>)> = Vec::new();
        for entry in entries {
            if let Some(rw) = entry.remote_worker() {
                wait_pids.push((rw.worker_pid(), rw.worker_dir().map(Path::to_path_buf)));
            }
            shutdown_entry(&entry).await;
        }
        wait_for_workers_to_exit(&wait_pids, SESSION_SHUTDOWN_TIMEOUT).await;
    }

    /// `preserve_workers: true` 終了時: 全デタッチ Session ワーカーへ `PrepareDetach` を送信して
    /// IPC ソケットのみを安全切断し、ワーカープロセス・DB 状態・保留注意項目を一切変更せず維持する。
    pub async fn detach_all_workers(&self) {
        let entries: Vec<Arc<ActiveSessionEntry>> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, entry)| entry).collect()
        };

        for entry in entries {
            if let Some(rw) = entry.remote_worker() {
                entry.detaching.store(true, Ordering::SeqCst);
                let _ = rw.prepare_detach().await;
                let handle = entry.consumer_handle.lock().await.take();
                if let Some(mut handle) = handle {
                    let timed_out = tokio::select! {
                        _ = &mut handle => false,
                        _ = tokio::time::sleep(CONSUMER_SHUTDOWN_TIMEOUT) => true,
                    };
                    if timed_out {
                        handle.abort();
                        let _ = handle.await;
                    }
                }
            } else {
                shutdown_entry(&entry).await;
            }
        }
    }

    /// 内蔵ハーネスセッションの手動コンテキスト圧縮を実行する。
    ///
    /// デタッチワーカー稼働中のセッションは IPC `ManualCompact` へルーティングし、
    /// 未起動または `InProcess` 時はローカル `NexumHarnessDriver::manual_compact` を使用する。
    pub async fn manual_compact_session(
        &self,
        session_id: &str,
        custom_instructions: Option<&str>,
    ) -> Result<Option<SessionCompactionRecord>, OrchestratorError> {
        let remote_worker = {
            let guard = self.active_sessions.lock().await;
            guard
                .get(session_id)
                .and_then(|entry| entry.remote_worker())
        };

        if let Some(rw) = remote_worker {
            return rw
                .manual_compact(custom_instructions.map(str::to_owned))
                .await
                .map_err(|err| OrchestratorError::new(worker_error_code(&err), err.to_string()));
        }

        let Some(ctx) = self.worker_ctx.as_ref() else {
            return Err(OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                "built-in harness driver is not configured",
            ));
        };
        let next_seq_hint = self.events.current_seq_id().saturating_add(1);
        ctx.harness_driver
            .manual_compact(session_id, custom_instructions, next_seq_hint)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))
    }

    /// 稼働中の全デタッチ `nexum-harness` ワーカーへ最新のプロバイダ API キーをインメモリ同期する。
    pub async fn sync_secrets_to_active_workers(&self) {
        let Some(ctx) = self.worker_ctx.as_ref() else {
            return;
        };
        let entries = self.collect_secret_sync_entries(ctx).await;
        let targets: Vec<Arc<RemoteWorkerLiveSession>> = {
            let guard = self.active_sessions.lock().await;
            guard
                .values()
                .filter(|entry| entry.driver_id == BUILTIN_HARNESS_DRIVER_ID)
                .filter_map(|entry| entry.remote_worker())
                .collect()
        };
        for rw in targets {
            let _ = rw.sync_secrets(entries.clone()).await;
        }
    }

    /// 稼働中の全デタッチ `nexum-harness` ワーカーへ最新のワークスペースルート対応表を同期する。
    pub async fn sync_workspace_roots_to_active_workers(&self) {
        let roots = self.collect_workspace_roots_map().await;
        let targets: Vec<Arc<RemoteWorkerLiveSession>> = {
            let guard = self.active_sessions.lock().await;
            guard
                .values()
                .filter(|entry| entry.driver_id == BUILTIN_HARNESS_DRIVER_ID)
                .filter_map(|entry| entry.remote_worker())
                .collect()
        };
        for rw in targets {
            let _ = rw.sync_workspace_roots(roots.clone()).await;
        }
    }

    /// 起動フェーズ①: 生存中のデタッチ Session ワーカーへ再アタッチし、不在中の未 Ack イベントを
    /// すべて SQLite へ原子永続化・`Ack` 送信してからライブ管理テーブルへ復元する。
    pub async fn reattach_session_worker(
        &self,
        worker_dir: &Path,
        meta: &WorkerMetadata,
    ) -> Result<ReattachedSessionOutcome, WorkerError> {
        let session_id = meta.owner.id.clone();
        let session = self
            .storage
            .get_session(&session_id)
            .await
            .map_err(|err| WorkerError::Protocol(format!("storage error loading session: {err}")))?
            .ok_or_else(|| {
                WorkerError::Protocol(format!("session not found in DB for worker: {session_id}"))
            })?;

        let (bound_worker_id, last_acked_worker_seq, active_turn_id) = self
            .storage
            .get_session_worker_cursor(&session_id)
            .await
            .map_err(|err| WorkerError::Protocol(format!("storage error loading cursor: {err}")))?
            .unwrap_or((None, 0, None));

        if let Some(ref bound) = bound_worker_id
            && bound != &meta.worker_id
        {
            return Err(WorkerError::Protocol(format!(
                "worker_id mismatch for session {session_id}: db={bound}, dir={}",
                meta.worker_id
            )));
        }
        if bound_worker_id.is_none() {
            let _ = self
                .storage
                .bind_session_worker(&session_id, Some(&meta.worker_id), unix_time_ms())
                .await;
        }

        let callback_handler = self.build_callback_handler();
        let (client, attach_info, mut worker_event_rx) = WorkerClient::attach_existing_worker(
            worker_dir,
            last_acked_worker_seq,
            Some(callback_handler),
        )
        .await?;

        let client = Arc::new(client);
        let snap = attach_info.session_snapshot().unwrap_or_default();
        let worker_pid = snap.worker_pid.max(client.worker_pid());

        // 内蔵ハーネスセッションには再アタッチ直後に秘密情報とワークスペースルートを再供給する。
        if session.driver_id == BUILTIN_HARNESS_DRIVER_ID {
            if let Some(ctx) = self.worker_ctx.as_ref() {
                let secrets = self.collect_secret_sync_entries(ctx).await;
                let _ = client.sync_secrets(secrets).await;
            }
            let roots = self.collect_workspace_roots_map().await;
            let _ = client.sync_workspace_roots(roots).await;
        }

        // ターン途中で再起動した場合、再起動前に永続化済みの TextDelta から assistant_buffers を復元する。
        let mut assistant_buffers: HashMap<String, String> = HashMap::new();
        if let Some(ref tid) = active_turn_id
            && let Ok(deltas) = self
                .storage
                .list_session_text_deltas_for_turn(&session_id, tid)
                .await
            && !deltas.is_empty()
        {
            let mut buf = String::new();
            for d in deltas {
                append_bounded_utf8(&mut buf, &d, MAX_ASSISTANT_BUFFER_BYTES);
            }
            if !buf.is_empty() {
                assistant_buffers.insert(tid.clone(), buf);
            }
        }

        let remote_worker = Arc::new(RemoteWorkerLiveSession::new(
            session_id.clone(),
            meta.worker_id.clone(),
            Some(worker_dir.to_path_buf()),
            worker_pid,
            meta.runtime_key.clone(),
            Arc::clone(&client),
            snap.external_session_id
                .clone()
                .or_else(|| session.external_session_id.clone()),
            snap.tracked_pids.clone(),
        ));

        let working_dir = match &session.target {
            ExecutionTarget::Local { working_dir } => working_dir.clone(),
            ExecutionTarget::SshLease { working_dir, .. } => working_dir.clone(),
        };
        let turn_in_progress = Arc::new(AtomicBool::new(session.status == SessionStatus::Running));
        let turn_gate = Arc::new(Mutex::new(()));
        let active_turn_id_state = Arc::new(StdMutex::new(active_turn_id.clone()));
        let pending_send_turn_id = Arc::new(StdMutex::new(None));
        let pending_send_settled = Arc::new(Notify::new());
        let stopping = Arc::new(AtomicBool::new(false));
        let detaching = Arc::new(AtomicBool::new(false));
        let idle_generation = Arc::new(AtomicU64::new(0));

        let mut last_error_msg: Option<String> = None;
        let mut worker_terminated = snap.session_terminated;
        let mut disconnected = false;

        // 不在中にワーカーへ蓄積された未 Ack イベント（last_acked_worker_seq < seq <= latest_worker_seq）を
        // Phase 2 リカバリ開始前に同期リプレイして SQLite へ完全反映する。
        let target_replay_seq = attach_info.latest_worker_seq;
        let mut highest_seen_seq = last_acked_worker_seq;
        while highest_seen_seq < target_replay_seq {
            match tokio::time::timeout(REATTACH_REPLAY_EVENT_TIMEOUT, worker_event_rx.recv()).await
            {
                Ok(Some(WorkerClientEvent::SessionEvent(seq_ev))) => {
                    highest_seen_seq = highest_seen_seq.max(seq_ev.worker_seq);
                    match self
                        .process_worker_session_event(
                            &session.workspace_id,
                            &session_id,
                            &remote_worker,
                            seq_ev,
                            &mut assistant_buffers,
                            &mut last_error_msg,
                            &turn_in_progress,
                            &turn_gate,
                            &active_turn_id_state,
                            &pending_send_turn_id,
                            &pending_send_settled,
                            &stopping,
                        )
                        .await
                    {
                        WorkerEventProcessOutcome::Continue { .. } => {}
                        WorkerEventProcessOutcome::Terminated => {
                            worker_terminated = true;
                            break;
                        }
                        WorkerEventProcessOutcome::PersistFailedDisconnected => {
                            client.close();
                            return Err(WorkerError::Protocol(
                                "failed to persist replayed worker event".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Some(WorkerClientEvent::Disconnected)) | Ok(None) => {
                    worker_terminated = true;
                    disconnected = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(_) => {
                    // タイムアウト時は後続の非同期コンシューマへ引き継ぐ。
                    break;
                }
            }
        }

        if worker_terminated {
            if !disconnected {
                if target_replay_seq > 0 {
                    let _ = client.ack(target_replay_seq).await;
                }
                let wait_disconnect = async {
                    while let Some(ev) = worker_event_rx.recv().await {
                        if matches!(ev, WorkerClientEvent::Disconnected) {
                            break;
                        }
                    }
                };
                if tokio::time::timeout(Duration::from_millis(500), wait_disconnect)
                    .await
                    .is_err()
                {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(500), client.shutdown()).await;
                }
            }
            client.close();
            let _ = self
                .storage
                .bind_session_worker(&session_id, None, unix_time_ms())
                .await;
            self.trigger_old_runtime_gc_if_needed(&meta.runtime_key);
            return Ok(ReattachedSessionOutcome {
                session_id,
                still_alive: false,
            });
        }

        let live_arc: Arc<dyn LiveSession> = Arc::clone(&remote_worker) as Arc<dyn LiveSession>;
        let entry = Arc::new(ActiveSessionEntry {
            workspace_id: session.workspace_id.clone(),
            driver_id: session.driver_id.clone(),
            model_override: session.model_override.clone(),
            reasoning_effort: StdRwLock::new(session.reasoning_effort.clone()),
            needs_runtime_recreate: Arc::new(AtomicBool::new(false)),
            working_dir,
            worktree_path: session.worktree_path.clone(),
            is_detached_worker: true,
            remote_worker: StdRwLock::new(Some(Arc::clone(&remote_worker))),
            live: StdRwLock::new(Some(live_arc)),
            starting: Arc::new(AtomicBool::new(false)),
            starting_cancel: CancellationToken::new(),
            active_turn_id: Arc::clone(&active_turn_id_state),
            pending_send_turn_id: Arc::clone(&pending_send_turn_id),
            pending_send_settled: Arc::clone(&pending_send_settled),
            turn_in_progress: Arc::clone(&turn_in_progress),
            turn_gate: Arc::clone(&turn_gate),
            stopping: Arc::clone(&stopping),
            detaching: Arc::clone(&detaching),
            idle_generation: Arc::clone(&idle_generation),
            consumer_handle: Mutex::new(None),
        });

        let consumer_handle = self.spawn_worker_event_consumer(
            session.workspace_id.clone(),
            session_id.clone(),
            Arc::clone(&remote_worker),
            worker_event_rx,
            Arc::downgrade(&entry),
            turn_in_progress,
            turn_gate,
            active_turn_id_state,
            pending_send_turn_id,
            pending_send_settled,
            stopping,
            detaching,
            idle_generation,
            assistant_buffers,
            last_error_msg,
        );
        *entry.consumer_handle.lock().await = Some(consumer_handle);

        {
            let mut guard = self.active_sessions.lock().await;
            guard.insert(session_id.clone(), Arc::clone(&entry));
        }

        // 不在中にターン完了して既に Idle 状態ならアイドル回収タイマーを仕掛けておく。
        if !entry.turn_in_progress.load(Ordering::Acquire) {
            self.schedule_idle_worker_retirement(
                session_id.clone(),
                Arc::downgrade(&entry),
                Arc::clone(&entry.idle_generation),
            );
        }

        Ok(ReattachedSessionOutcome {
            session_id,
            still_alive: true,
        })
    }

    fn build_callback_handler(&self) -> Arc<dyn nexum_worker::WorkerCallbackHandler> {
        let (mcp_bridge, remote_port) = match self.worker_ctx.as_ref() {
            Some(ctx) => (
                Some(Arc::clone(&ctx.builtin_mcp_bridge)),
                Some(Arc::clone(&ctx.remote_exec_port)),
            ),
            None => (None, None),
        };
        Arc::new(DaemonWorkerCallbackHandler::new(
            self.storage.clone(),
            self.events.clone(),
            self.clone(),
            mcp_bridge,
            remote_port,
        ))
    }

    async fn collect_secret_sync_entries(
        &self,
        ctx: &WorkerRuntimeContext,
    ) -> Vec<SecretSyncEntry> {
        let mut provider_ids: HashSet<String> = ctx
            .providers
            .iter()
            .map(|p| p.provider_id.clone())
            .collect();
        if let Ok(reg) = self.storage.list_provider_key_registry().await {
            for (pid, _) in reg {
                provider_ids.insert(pid);
            }
        }
        let mut sorted_ids: Vec<String> = provider_ids.into_iter().collect();
        sorted_ids.sort();

        let mut entries = Vec::new();
        for pid in sorted_ids {
            let value = ctx
                .secret_store
                .get_provider_key(&pid)
                .ok()
                .flatten()
                .map(|s| s.expose_secret().to_owned())
                .unwrap_or_default();
            entries.push(SecretSyncEntry {
                provider_id: pid,
                secret_value: value,
            });
        }
        entries
    }

    async fn collect_workspace_roots_map(&self) -> BTreeMap<String, String> {
        let mut ws_roots: HashMap<String, String> = HashMap::new();
        if let Ok(workspaces) = self.storage.list_workspaces().await {
            for ws in workspaces {
                ws_roots.insert(ws.workspace_id, ws.root_path);
            }
        }
        let mut session_roots = BTreeMap::new();
        if let Ok(sessions) = self.storage.list_sessions(None).await {
            for s in sessions {
                if let Some(root) = ws_roots.get(&s.workspace_id) {
                    session_roots.insert(s.session_id, root.clone());
                }
            }
        }
        session_roots
    }

    fn trigger_old_runtime_gc_if_needed(&self, worker_runtime_key: &str) {
        let Some(ctx) = self.worker_ctx.as_ref() else {
            return;
        };
        let Some(rt_mgr) = ctx.runtime_manager.as_ref() else {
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

    fn schedule_idle_worker_retirement(
        &self,
        session_id: String,
        entry_weak: Weak<ActiveSessionEntry>,
        idle_generation: Arc<AtomicU64>,
    ) {
        let expected_gen = idle_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let orchestrator = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_WORKER_RETIRE_TTL).await;
            if idle_generation.load(Ordering::Acquire) != expected_gen {
                return;
            }
            let Some(entry) = entry_weak.upgrade() else {
                return;
            };
            if entry.turn_in_progress.load(Ordering::Acquire)
                || entry.stopping.load(Ordering::Acquire)
                || entry.detaching.load(Ordering::Acquire)
            {
                return;
            }
            let has_pending_attention = orchestrator
                .storage
                .list_attention_items(None, Some(&session_id), Some(AttentionStatus::Pending), 1)
                .await
                .map(|items| !items.is_empty())
                .unwrap_or(true);
            if has_pending_attention {
                return;
            }

            let lock = orchestrator.session_lock(&session_id).await;
            let _guard = lock.lock().await;
            if idle_generation.load(Ordering::Acquire) != expected_gen
                || entry.turn_in_progress.load(Ordering::Acquire)
                || entry.stopping.load(Ordering::Acquire)
                || entry.detaching.load(Ordering::Acquire)
            {
                return;
            }

            entry.stopping.store(true, Ordering::SeqCst);
            orchestrator.remove_entry_if_same(&session_id, &entry).await;
            if let Some(rw) = entry.remote_worker() {
                let runtime_key = rw.runtime_key().to_owned();
                let _ = rw.retire_idle().await;
                orchestrator.trigger_old_runtime_gc_if_needed(&runtime_key);
            }
            let handle = entry.consumer_handle.lock().await.take();
            if let Some(mut handle) = handle {
                let timed_out = tokio::select! {
                    _ = &mut handle => false,
                    _ = tokio::time::sleep(CONSUMER_SHUTDOWN_TIMEOUT) => true,
                };
                if timed_out {
                    handle.abort();
                    let _ = handle.await;
                }
            }
            let _ = orchestrator
                .storage
                .bind_session_worker(&session_id, None, unix_time_ms())
                .await;
        });
    }

    async fn remove_entry_if_same(&self, session_id: &str, target: &Arc<ActiveSessionEntry>) {
        let mut guard = self.active_sessions.lock().await;
        if guard
            .get(session_id)
            .is_some_and(|existing| Arc::ptr_eq(existing, target))
        {
            guard.remove(session_id);
        }
    }

    async fn acquire_entry_for_turn_locked(
        &self,
        session: &nexum_contracts::SessionSummary,
        session_lock: Arc<Mutex<()>>,
        session_guard: OwnedMutexGuard<()>,
    ) -> Result<(Arc<ActiveSessionEntry>, OwnedMutexGuard<()>), OrchestratorError> {
        if !self.drivers.is_enabled(&session.driver_id) {
            return Err(OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                format!(
                    "driver '{}' is disabled in provider connection settings",
                    session.driver_id
                ),
            ));
        }

        // Phase 1（session_lock 保持）: 既存エントリの確認・再利用、またはプレースホルダ登録。
        let existing_reuse: Option<Arc<ActiveSessionEntry>>;
        let stale: Option<Arc<ActiveSessionEntry>>;
        {
            let mut guard = self.active_sessions.lock().await;
            match guard.get(&session.session_id) {
                Some(existing) if existing.starting.load(Ordering::Acquire) => {
                    return Err(OrchestratorError::new(
                        ErrorCode::Conflict,
                        format!(
                            "a turn is already running for session {}",
                            session.session_id
                        ),
                    ));
                }
                Some(existing)
                    if existing.driver_id == session.driver_id
                        && existing.model_override == session.model_override
                        && !existing.needs_runtime_recreate.load(Ordering::Acquire)
                        && !(existing.reasoning_effort().is_some()
                            && session.reasoning_effort.is_none()) =>
                {
                    existing_reuse = Some(Arc::clone(existing));
                    stale = None;
                }
                Some(existing) if existing.turn_in_progress.load(Ordering::Acquire) => {
                    return Err(OrchestratorError::new(
                        ErrorCode::Conflict,
                        format!(
                            "a turn is already running for session {}",
                            session.session_id
                        ),
                    ));
                }
                Some(_) => {
                    existing_reuse = None;
                    stale = guard.remove(&session.session_id);
                }
                None => {
                    existing_reuse = None;
                    stale = None;
                }
            }
        }

        if let Some(entry) = existing_reuse {
            // TurnFinished 永続化〜状態更新〜turn_in_progress 解放までの遷移と完全に線形化し、
            // SQLite 経由で TurnFinished / Idle を観測した直後の次ターン送信が Conflict になる競合を防ぐ。
            // R4: active_turn_id.is_none() も併せて確認する。
            let turn_acquired = {
                let _turn_gate = entry.turn_gate.lock().await;
                let no_active_turn = entry
                    .active_turn_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none();
                no_active_turn
                    && entry
                        .turn_in_progress
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
            };
            if !turn_acquired {
                return Err(OrchestratorError::new(
                    ErrorCode::Conflict,
                    format!(
                        "a turn is already running for session {}",
                        session.session_id
                    ),
                ));
            }
            return Ok((entry, session_guard));
        }

        if let Some(entry) = stale {
            shutdown_entry(&entry).await;
            let _ = self
                .storage
                .bind_session_worker(&session.session_id, None, unix_time_ms())
                .await;
        }

        self.start_fresh_entry_locked(session, session_lock, session_guard, true)
            .await
    }

    async fn start_fresh_entry_locked(
        &self,
        session: &nexum_contracts::SessionSummary,
        session_lock: Arc<Mutex<()>>,
        session_guard: OwnedMutexGuard<()>,
        initial_turn_in_progress: bool,
    ) -> Result<(Arc<ActiveSessionEntry>, OwnedMutexGuard<()>), OrchestratorError> {
        let driver = self.drivers.get(&session.driver_id).ok_or_else(|| {
            OrchestratorError::new(
                ErrorCode::DriverUnavailable,
                format!("driver not registered: {}", session.driver_id),
            )
        })?;

        let fork_session = self
            .pending_forks
            .lock()
            .await
            .contains(&session.session_id);

        let working_dir = match &session.target {
            ExecutionTarget::Local { working_dir } => working_dir.clone(),
            ExecutionTarget::SshLease { working_dir, .. } => working_dir.clone(),
        };

        let use_detached_worker = self.worker_ctx.as_ref().is_some_and(|ctx| {
            matches!(ctx.worker_mode, WorkerMode::Detached { .. })
                && ctx.runtime_manager.is_some()
                && self.worker_capable_driver_ids.contains(&session.driver_id)
        });

        let turn_in_progress = Arc::new(AtomicBool::new(initial_turn_in_progress));
        let turn_gate = Arc::new(Mutex::new(()));
        let active_turn_id = Arc::new(StdMutex::new(None));
        let pending_send_turn_id = Arc::new(StdMutex::new(None));
        let pending_send_settled = Arc::new(Notify::new());
        let stopping = Arc::new(AtomicBool::new(false));
        let detaching = Arc::new(AtomicBool::new(false));
        let idle_generation = Arc::new(AtomicU64::new(0));
        let starting = Arc::new(AtomicBool::new(true));
        let starting_cancel = CancellationToken::new();

        let entry = Arc::new(ActiveSessionEntry {
            workspace_id: session.workspace_id.clone(),
            driver_id: session.driver_id.clone(),
            model_override: session.model_override.clone(),
            reasoning_effort: StdRwLock::new(session.reasoning_effort.clone()),
            needs_runtime_recreate: Arc::new(AtomicBool::new(false)),
            working_dir,
            worktree_path: session.worktree_path.clone(),
            is_detached_worker: use_detached_worker,
            remote_worker: StdRwLock::new(None),
            live: StdRwLock::new(None),
            starting: Arc::clone(&starting),
            starting_cancel: starting_cancel.clone(),
            active_turn_id: Arc::clone(&active_turn_id),
            pending_send_turn_id: Arc::clone(&pending_send_turn_id),
            pending_send_settled: Arc::clone(&pending_send_settled),
            turn_in_progress: Arc::clone(&turn_in_progress),
            turn_gate: Arc::clone(&turn_gate),
            stopping: Arc::clone(&stopping),
            detaching: Arc::clone(&detaching),
            idle_generation: Arc::clone(&idle_generation),
            consumer_handle: Mutex::new(None),
        });

        {
            let mut guard = self.active_sessions.lock().await;
            guard.insert(session.session_id.clone(), Arc::clone(&entry));
        }

        // Phase 1（session_lock 保持中）に同一セッションの孤児ワーカーのみ先行回収しておく。
        if use_detached_worker
            && let Some(ctx) = self.worker_ctx.as_ref()
            && let Ok(discovered_dirs) = scan_worker_dirs(&ctx.data_dir)
        {
            for discovered in discovered_dirs {
                if let Some(meta) = discovered.metadata.as_ref()
                    && meta.owner.kind == WorkerKind::Session
                    && meta.owner.id == session.session_id
                {
                    reap_abandoned_worker(&discovered.worker_dir, meta.pid, &[]).await;
                }
            }
        }

        // Phase 1 終了: コールドスタート中は session_lock を解放し、cancel_turn / stop_session /
        // stop_and_delete_session が即座に starting_cancel を発火できるようにする。
        drop(session_guard);

        let cleanup_placeholder = |entry: &Arc<ActiveSessionEntry>| {
            entry.starting.store(false, Ordering::Release);
            entry.turn_in_progress.store(false, Ordering::Release);
        };

        // Phase 2（session_lock 非保持）: ワーカーまたはインプロセスドライバを起動する。
        if use_detached_worker {
            let ctx = self.worker_ctx.as_ref().expect("checked above");
            let runtime_manager = ctx.runtime_manager.as_ref().expect("checked above");

            // 1. ワーカー起動（キャンセル時は spawn_session_worker_cancellable が自プロセスと自ディレクトリのみを回収）。
            let callback_handler = self.build_callback_handler();
            let (client, attach_info, worker_event_rx) =
                match WorkerClient::spawn_session_worker_cancellable(
                    &ctx.data_dir,
                    runtime_manager,
                    &session.session_id,
                    &session.driver_id,
                    Some(callback_handler),
                    starting_cancel.cancelled(),
                )
                .await
                {
                    Ok(spawned) => spawned,
                    Err(err) => {
                        let _session_guard = Arc::clone(&session_lock).lock_owned().await;
                        cleanup_placeholder(&entry);
                        self.remove_entry_if_same(&session.session_id, &entry).await;
                        if starting_cancel.is_cancelled() {
                            return Err(OrchestratorError::new(
                                ErrorCode::Conflict,
                                "session startup cancelled",
                            ));
                        }
                        return Err(OrchestratorError::new(
                            ErrorCode::InternalError,
                            format!("failed to spawn detached session worker: {err}"),
                        ));
                    }
                };

            let client = Arc::new(client);
            let worker_pid = attach_info.metadata.pid.max(client.worker_pid());

            // 2. 起動済み自ワーカーへの secrets 同期・start_session 実行（キャンセル時はこの自ワーカーのみ回収）。
            let init_result: Result<Option<String>, OrchestratorError> = tokio::select! {
                biased;
                _ = starting_cancel.cancelled() => {
                    Err(OrchestratorError::new(
                        ErrorCode::Conflict,
                        "session startup cancelled",
                    ))
                }
                res = async {
                    if session.driver_id == BUILTIN_HARNESS_DRIVER_ID {
                        let secrets = self.collect_secret_sync_entries(ctx).await;
                        if let Err(err) = client.sync_secrets(secrets).await {
                            let _ = client.shutdown().await;
                            return Err(OrchestratorError::new(
                                ErrorCode::InternalError,
                                format!("failed to sync secrets to worker: {err}"),
                            ));
                        }
                    }

                    let workspace_roots = self.collect_workspace_roots_map().await;
                    let builtin_mcp_tools = ctx.builtin_mcp_bridge.tool_definitions();
                    let endpoint_overrides_snapshot: BTreeMap<String, String> = ctx
                        .provider_endpoint_overrides
                        .read()
                        .map(|guard| guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                        .unwrap_or_default();
                    let disabled_providers_snapshot: BTreeSet<String> = ctx
                        .disabled_providers
                        .read()
                        .map(|guard| guard.iter().cloned().collect())
                        .unwrap_or_default();
                    let driver_override = self.drivers.get_override(&session.driver_id);
                    let start_payload = serde_json::json!({
                        "session_id": session.session_id,
                        "driver_id": session.driver_id,
                        "target": session.target,
                        "resume_external_id": session.external_session_id,
                        "fork_session": fork_session,
                        "model_override": session.model_override,
                        "reasoning_effort": session.reasoning_effort,
                        "harness_name": session.harness_name,
                        "harness_role": session.harness_role,
                        "permission_mode": session.effective_permission_mode(),
                        "provider_endpoint_overrides": endpoint_overrides_snapshot,
                        "disabled_providers": disabled_providers_snapshot,
                        "driver_override": driver_override,
                        "workspace_roots": workspace_roots,
                        "builtin_mcp_tools": builtin_mcp_tools,
                    });
                    match client
                        .send_raw_command("start_session", start_payload)
                        .await
                    {
                        Ok(resp) if resp.ok => Ok(resp
                            .payload
                            .as_ref()
                            .and_then(|v| v.get("external_session_id"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)),
                        Ok(resp) => {
                            let _ = client.shutdown().await;
                            let msg = resp
                                .message
                                .unwrap_or_else(|| "worker start_session returned error".to_owned());
                            let code = parse_worker_error_code(resp.error_code.as_deref());
                            Err(OrchestratorError::new(
                                code,
                                format!("worker start_session failed: {msg}"),
                            ))
                        }
                        Err(err) => {
                            let _ = client.shutdown().await;
                            Err(OrchestratorError::new(
                                ErrorCode::InternalError,
                                format!("worker start_session failed: {err}"),
                            ))
                        }
                    }
                } => res,
            };

            let external_id = match init_result {
                Ok(val) => val,
                Err(err) => {
                    // 自分が起動した自ワーカーのみを確実に回収する（他ワーカーへの誤爆を防ぐ）。
                    client.close();
                    if let Some(dir) = client.worker_dir() {
                        reap_abandoned_worker(dir, worker_pid, &[]).await;
                    }
                    let _session_guard = Arc::clone(&session_lock).lock_owned().await;
                    cleanup_placeholder(&entry);
                    self.remove_entry_if_same(&session.session_id, &entry).await;
                    return Err(err);
                }
            };

            // Phase 3（session_lock 再獲得）: キャンセル再確認後、ライブ登録とコンシューマ起動。
            let session_guard = Arc::clone(&session_lock).lock_owned().await;
            if starting_cancel.is_cancelled() || entry.stopping.load(Ordering::Acquire) {
                client.close();
                if let Some(dir) = client.worker_dir() {
                    reap_abandoned_worker(dir, worker_pid, &[]).await;
                }
                cleanup_placeholder(&entry);
                self.remove_entry_if_same(&session.session_id, &entry).await;
                return Err(OrchestratorError::new(
                    ErrorCode::Conflict,
                    "session startup cancelled",
                ));
            }

            if let Err(err) = self
                .storage
                .bind_session_worker(
                    &session.session_id,
                    Some(client.worker_id()),
                    unix_time_ms(),
                )
                .await
            {
                let _ = client.shutdown().await;
                cleanup_placeholder(&entry);
                self.remove_entry_if_same(&session.session_id, &entry).await;
                return Err(OrchestratorError::new(err.error_code(), err.to_string()));
            }

            let remote_worker = Arc::new(RemoteWorkerLiveSession::new(
                session.session_id.clone(),
                client.worker_id().to_owned(),
                client.worker_dir().map(Path::to_path_buf),
                worker_pid,
                attach_info.metadata.runtime_key,
                Arc::clone(&client),
                external_id.or_else(|| session.external_session_id.clone()),
                Vec::new(),
            ));

            let live_arc: Arc<dyn LiveSession> = Arc::clone(&remote_worker) as Arc<dyn LiveSession>;
            entry.set_remote_worker(Arc::clone(&remote_worker));
            entry.set_live(live_arc);
            entry.starting.store(false, Ordering::Release);

            let consumer_handle = self.spawn_worker_event_consumer(
                session.workspace_id.clone(),
                session.session_id.clone(),
                remote_worker,
                worker_event_rx,
                Arc::downgrade(&entry),
                turn_in_progress,
                turn_gate,
                active_turn_id,
                pending_send_turn_id,
                pending_send_settled,
                stopping,
                detaching,
                idle_generation,
                HashMap::new(),
                None,
            );
            *entry.consumer_handle.lock().await = Some(consumer_handle);

            if fork_session {
                self.pending_forks.lock().await.remove(&session.session_id);
            }

            return Ok((entry, session_guard));
        }

        // インプロセス経路 Phase 2（session_lock 非保持）
        let (event_tx, event_rx) = mpsc::channel::<NormalizedAgentEvent>(EVENT_CHANNEL_CAPACITY);
        let spec = SessionStartSpec {
            reasoning_effort: session.reasoning_effort.clone(),
            session_id: session.session_id.clone(),
            driver_id: session.driver_id.clone(),
            target: session.target.clone(),
            resume_external_id: session.external_session_id.clone(),
            fork_session,
            model_override: session.model_override.clone(),
            harness_name: session.harness_name.clone(),
            harness_role: session.harness_role.clone(),
            permission_mode: session.effective_permission_mode(),
        };

        let start_result = tokio::select! {
            biased;
            _ = starting_cancel.cancelled() => {
                Err(OrchestratorError::new(
                    ErrorCode::Conflict,
                    "session startup cancelled",
                ))
            }
            res = driver.start_session(spec, event_tx) => {
                res.map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))
            }
        };

        let live = match start_result {
            Ok(live) => live,
            Err(err) => {
                let _session_guard = Arc::clone(&session_lock).lock_owned().await;
                cleanup_placeholder(&entry);
                self.remove_entry_if_same(&session.session_id, &entry).await;
                return Err(err);
            }
        };

        // インプロセス経路 Phase 3（session_lock 再獲得）
        let session_guard = Arc::clone(&session_lock).lock_owned().await;
        if starting_cancel.is_cancelled() || entry.stopping.load(Ordering::Acquire) {
            let _ = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, live.shutdown()).await;
            drop(live);
            cleanup_placeholder(&entry);
            self.remove_entry_if_same(&session.session_id, &entry).await;
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                "session startup cancelled",
            ));
        }

        let consumer_handle = self.spawn_event_consumer(
            session.workspace_id.clone(),
            session.session_id.clone(),
            event_rx,
            Arc::downgrade(&entry),
            turn_in_progress,
            turn_gate,
            active_turn_id,
            pending_send_turn_id,
            pending_send_settled,
            stopping,
        );
        *entry.consumer_handle.lock().await = Some(consumer_handle);
        entry.set_live(live);
        entry.starting.store(false, Ordering::Release);

        if fork_session {
            self.pending_forks.lock().await.remove(&session.session_id);
        }

        Ok((entry, session_guard))
    }

    /// デタッチ Session ワーカーの 1 イベントを原子永続化・状態反映・`Ack` 送信する。
    #[allow(clippy::too_many_arguments)]
    async fn process_worker_session_event(
        &self,
        workspace_id: &str,
        session_id: &str,
        remote_worker: &Arc<RemoteWorkerLiveSession>,
        mut seq_ev: WorkerSequencedEvent,
        assistant_buffers: &mut HashMap<String, String>,
        last_error_msg: &mut Option<String>,
        turn_in_progress: &Arc<AtomicBool>,
        turn_gate: &Arc<Mutex<()>>,
        active_turn_id: &Arc<StdMutex<Option<String>>>,
        pending_send_turn_id: &Arc<StdMutex<Option<String>>>,
        pending_send_settled: &Arc<Notify>,
        stopping: &Arc<AtomicBool>,
    ) -> WorkerEventProcessOutcome {
        let worker_id = remote_worker.worker_id();
        let worker_seq = seq_ev.worker_seq;
        let created_at_ms = seq_ev.created_at_ms;
        let mut terminated = false;
        let mut should_ack = true;
        let mut active_turn_finished = false;

        if let WorkerSessionEvent::Normalized { ref event } = seq_ev.event
            && let Some(ev_turn_id) = event.turn_id()
        {
            // R2 + R4: 対象 turn_id が send_turn 受理〜UserMessage 永続化中なら完了を待機し、
            // UserMessage.seq_id < TextDelta/TurnFinished.seq_id の順序を保証する。
            wait_for_pending_send_if_matches(
                pending_send_turn_id,
                pending_send_settled,
                ev_turn_id,
            )
            .await;
        }

        if let WorkerSessionEvent::Normalized { event } = &mut seq_ev.event {
            crate::rpc_v15::stage_agent_media(
                self.worker_ctx.as_ref().map(|ctx| ctx.data_dir.as_path()),
                session_id,
                event,
            )
            .await;
        }
        match seq_ev.event {
            WorkerSessionEvent::Normalized { event } => match &event {
                NormalizedAgentEvent::ExternalSessionBound {
                    external_session_id,
                } => {
                    remote_worker.update_external_session_id(external_session_id.clone());
                    let ext_id = external_session_id.clone();
                    match self
                        .events
                        .publish_worker_agent_event(
                            session_id,
                            worker_id,
                            worker_seq,
                            created_at_ms,
                            event,
                        )
                        .await
                    {
                        Ok(Some(_)) => {
                            let _ = self
                                .storage
                                .bind_external_session_id(session_id, &ext_id, unix_time_ms())
                                .await;
                            if let Ok(Some(summary)) = self.storage.get_session(session_id).await {
                                let _ = self
                                    .events
                                    .publish_daemon_event(
                                        Some(session_id),
                                        DaemonEvent::SessionUpdated {
                                            session: Box::new(summary),
                                        },
                                    )
                                    .await;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            remote_worker.client().close();
                            return WorkerEventProcessOutcome::PersistFailedDisconnected;
                        }
                    }
                }
                NormalizedAgentEvent::TextDelta { turn_id, delta } => {
                    let turn_id_owned = turn_id.clone();
                    let delta_owned = delta.clone();
                    match self
                        .events
                        .publish_worker_agent_event(
                            session_id,
                            worker_id,
                            worker_seq,
                            created_at_ms,
                            event,
                        )
                        .await
                    {
                        Ok(Some(_)) => {
                            if let Some(buf) = assistant_buffers.get_mut(&turn_id_owned) {
                                append_bounded_utf8(buf, &delta_owned, MAX_ASSISTANT_BUFFER_BYTES);
                            } else if assistant_buffers.len() < MAX_ASSISTANT_BUFFER_ENTRIES {
                                let mut buf = String::new();
                                append_bounded_utf8(
                                    &mut buf,
                                    &delta_owned,
                                    MAX_ASSISTANT_BUFFER_BYTES,
                                );
                                assistant_buffers.insert(turn_id_owned, buf);
                                let _ = self
                                    .storage
                                    .touch_session_output(session_id, created_at_ms)
                                    .await;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            remote_worker.client().close();
                            return WorkerEventProcessOutcome::PersistFailedDisconnected;
                        }
                    }
                }
                NormalizedAgentEvent::AttentionRequired {
                    turn_id,
                    attention_id,
                    reason,
                    kind,
                    title,
                    description,
                    payload_json,
                    options,
                } => {
                    let turn_id_owned = turn_id.clone();
                    let attention_id_owned = attention_id.clone();
                    let reason_owned = reason.clone();
                    let kind_val = kind.unwrap_or(AttentionKind::ToolApproval);
                    let title_owned = title.clone().unwrap_or(reason_owned);
                    let description_owned = description.clone();
                    let payload_json_owned = payload_json.clone();
                    let options_owned = options.clone();

                    match self
                        .events
                        .publish_worker_agent_event(
                            session_id,
                            worker_id,
                            worker_seq,
                            created_at_ms,
                            event,
                        )
                        .await
                    {
                        Ok(Some(_)) => {
                            let lock = acquire_weak_lock(&self.attention_locks, session_id).await;
                            let _guard = lock.lock().await;

                            let blocked_downstream_count = self
                                .storage
                                .count_downstream_dependents(workspace_id, session_id)
                                .await
                                .unwrap_or(0);

                            let item = AttentionItem {
                                attention_id: attention_id_owned,
                                workspace_id: workspace_id.to_owned(),
                                session_id: session_id.to_owned(),
                                turn_id: Some(turn_id_owned),
                                kind: kind_val,
                                status: AttentionStatus::Pending,
                                title: title_owned,
                                description: description_owned,
                                payload_json: payload_json_owned,
                                options: options_owned,
                                blocked_downstream_count,
                                resolution_summary: None,
                                created_at_ms: unix_time_ms(),
                                resolved_at_ms: None,
                            };

                            if let Ok(created) = retry_sqlite_busy(|| {
                                let storage = self.storage.clone();
                                let item = item.clone();
                                async move { storage.create_attention_item(&item).await }
                            })
                            .await
                            {
                                let _ = self
                                    .events
                                    .publish_daemon_event(
                                        Some(session_id),
                                        DaemonEvent::AttentionCreated {
                                            item: Box::new(created),
                                        },
                                    )
                                    .await;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            remote_worker.client().close();
                            return WorkerEventProcessOutcome::PersistFailedDisconnected;
                        }
                    }
                }
                NormalizedAgentEvent::SubagentLinked {
                    child_session_id,
                    role,
                } => {
                    let child_id = child_session_id.clone();
                    let label = role.clone();

                    match self
                        .events
                        .publish_worker_agent_event(
                            session_id,
                            worker_id,
                            worker_seq,
                            created_at_ms,
                            event,
                        )
                        .await
                    {
                        Ok(Some(_)) => {
                            if child_id != session_id
                                && let Ok(Some(child_session)) =
                                    self.storage.get_session(&child_id).await
                                && child_session.workspace_id == workspace_id
                            {
                                let edge = WorkflowEdge {
                                    edge_id: new_id("edge"),
                                    workspace_id: workspace_id.to_owned(),
                                    source_node_id: session_id.to_owned(),
                                    target_node_id: child_id.clone(),
                                    kind: WorkflowEdgeKind::ParentChild,
                                    label,
                                    created_at_ms: unix_time_ms(),
                                };
                                if retry_sqlite_busy(|| {
                                    let storage = self.storage.clone();
                                    let edge = edge.clone();
                                    let src = session_id.to_owned();
                                    let dst = child_id.clone();
                                    async move {
                                        storage
                                            .upsert_workflow_edge(&edge, Some(&src), Some(&dst))
                                            .await
                                    }
                                })
                                .await
                                .is_ok()
                                {
                                    let _ = recompute_and_emit_blocked_counts_inner(
                                        &self.storage,
                                        &self.events,
                                        &self.attention_locks,
                                        workspace_id,
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            remote_worker.client().close();
                            return WorkerEventProcessOutcome::PersistFailedDisconnected;
                        }
                    }
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    let err_text = format!("{code}: {message}");
                    match self
                        .events
                        .publish_worker_agent_event(
                            session_id,
                            worker_id,
                            worker_seq,
                            created_at_ms,
                            event,
                        )
                        .await
                    {
                        Ok(Some(_)) => {
                            *last_error_msg = Some(err_text);
                        }
                        Ok(None) => {}
                        Err(_) => {
                            remote_worker.client().close();
                            return WorkerEventProcessOutcome::PersistFailedDisconnected;
                        }
                    }
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } => {
                    let turn_id_owned = turn_id.clone();
                    let stop = *stop_reason;

                    let expire_reason = match stop {
                        TurnStopReason::Cancelled => "turn cancelled",
                        TurnStopReason::Error => "turn failed",
                        TurnStopReason::Completed => "turn finished",
                    };

                    // 重複リプレイ時は DB の last_acked_worker_seq を事前確認し、副作用を完全にスキップする。
                    let already_processed = self
                        .storage
                        .get_session_worker_cursor(session_id)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|(_, acked_seq, _)| worker_seq <= acked_seq);
                    if already_processed {
                        let _turn_gate = turn_gate.lock().await;
                        assistant_buffers.remove(&turn_id_owned);
                        let mut active_guard =
                            active_turn_id.lock().unwrap_or_else(|e| e.into_inner());
                        let matched_active =
                            active_guard.as_deref() == Some(turn_id_owned.as_str());
                        if matched_active {
                            *active_guard = None;
                        }
                        let pending_mismatch = pending_send_turn_id
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_deref()
                            .is_some_and(|pending| pending != turn_id_owned.as_str());
                        if matched_active && !pending_mismatch {
                            turn_in_progress.store(false, Ordering::Release);
                        }
                    } else {
                        let pending_assistant_content = assistant_buffers
                            .get(&turn_id_owned)
                            .filter(|c| !c.is_empty())
                            .cloned();

                        // R1 + R2: turn_gate 下で active_turn_id / pending_send_turn_id と厳密照合し、
                        // 単一トランザクションで TurnFinished + assistant メッセージ冪等保存 + 状態更新を実行する。
                        let finalize_outcome = {
                            let _turn_gate = turn_gate.lock().await;
                            let current_active = active_turn_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let pending_send = pending_send_turn_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let is_stale_turn = current_active
                                .as_deref()
                                .is_some_and(|cur| cur != turn_id_owned.as_str())
                                || pending_send
                                    .as_deref()
                                    .is_some_and(|pending| pending != turn_id_owned.as_str());

                            let is_stopping = stopping.load(Ordering::Acquire);
                            let status_update = if !is_stale_turn && !is_stopping {
                                let (next_status, next_error) = match stop {
                                    TurnStopReason::Completed | TurnStopReason::Cancelled => {
                                        (SessionStatus::Idle, None)
                                    }
                                    TurnStopReason::Error => (
                                        SessionStatus::Error,
                                        Some(
                                            last_error_msg
                                                .clone()
                                                .unwrap_or_else(|| "turn failed".to_owned()),
                                        ),
                                    ),
                                };
                                Some((next_status, next_error))
                            } else {
                                None
                            };

                            let res = self
                                .events
                                .finalize_worker_turn_and_publish(
                                    session_id,
                                    worker_id,
                                    worker_seq,
                                    created_at_ms,
                                    event,
                                    if is_stale_turn {
                                        None
                                    } else {
                                        Some(turn_id_owned.as_str())
                                    },
                                    status_update
                                        .as_ref()
                                        .map(|(status, err)| (*status, err.as_deref())),
                                    pending_assistant_content.as_deref(),
                                    !is_stale_turn,
                                    if is_stale_turn {
                                        None
                                    } else {
                                        Some(turn_in_progress.as_ref())
                                    },
                                )
                                .await;

                            match res {
                                Ok(env_opt) => {
                                    assistant_buffers.remove(&turn_id_owned);
                                    if !is_stale_turn {
                                        *last_error_msg = None;
                                        let mut active_guard = active_turn_id
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if active_guard.as_deref() == Some(turn_id_owned.as_str()) {
                                            *active_guard = None;
                                        }
                                        active_turn_finished = true;
                                    }
                                    Ok((env_opt.is_some(), is_stale_turn))
                                }
                                Err(err) => Err(err),
                            }
                        };

                        match finalize_outcome {
                            Ok((inserted, is_stale_turn)) => {
                                if inserted {
                                    let keep_reply_as_turn = stop == TurnStopReason::Completed;
                                    expire_session_attentions_inner(
                                        &self.storage,
                                        &self.events,
                                        &self.attention_locks,
                                        self.sql_approval_context.as_ref(),
                                        session_id,
                                        expire_reason,
                                        false,
                                        keep_reply_as_turn,
                                        Some(&turn_id_owned),
                                        !is_stale_turn,
                                    )
                                    .await;

                                    if !is_stale_turn
                                        && stop == TurnStopReason::Completed
                                        && let Some(ref content) = pending_assistant_content
                                    {
                                        maybe_create_assistant_request_attention(
                                            &self.storage,
                                            &self.events,
                                            &self.attention_locks,
                                            session_id,
                                            &turn_id_owned,
                                            content,
                                        )
                                        .await;
                                    }
                                }
                            }
                            Err(_) => {
                                // R1: DB 永続化失敗時は ACK せず、後続 seq による累積 ACK 追い越しを
                                // 防ぐため IPC 接続を閉じて未 ACK イベントをワーカー側リングバッファに保全する。
                                remote_worker.client().close();
                                return WorkerEventProcessOutcome::PersistFailedDisconnected;
                            }
                        }
                    }
                }
                _ => {
                    if self
                        .events
                        .publish_worker_agent_event(
                            session_id,
                            worker_id,
                            worker_seq,
                            created_at_ms,
                            event,
                        )
                        .await
                        .is_err()
                    {
                        remote_worker.client().close();
                        return WorkerEventProcessOutcome::PersistFailedDisconnected;
                    }
                }
            },
            WorkerSessionEvent::CompactionRecorded { mut record } => {
                if record.seq_id == 0 {
                    record.seq_id = self.events.current_seq_id().max(1);
                }
                // 既に manual_compact RPC 側または前回リプレイで保存済みの場合は UNIQUE 制約エラーを冪等に無視する。
                let _ = self.storage.insert_session_compaction(&record).await;
                // SQLite の last_acked_worker_seq を進めないため、先行プルーニング防止のため ack を送らない。
                should_ack = false;
            }
            WorkerSessionEvent::TrackedPidsUpdated { pids } => {
                remote_worker.update_reported_child_pids(pids);
                // SQLite の last_acked_worker_seq を進めないため、先行プルーニング防止のため ack を送らない。
                should_ack = false;
            }
            WorkerSessionEvent::SessionTerminated { reason } => {
                if !reason.is_empty() && last_error_msg.is_none() {
                    *last_error_msg = Some(reason);
                }
                terminated = true;
            }
        }

        if should_ack {
            let _ = remote_worker.client().ack(worker_seq).await;
        }
        if terminated {
            WorkerEventProcessOutcome::Terminated
        } else {
            WorkerEventProcessOutcome::Continue {
                active_turn_finished,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_worker_event_consumer(
        &self,
        workspace_id: String,
        session_id: String,
        mut remote_worker: Arc<RemoteWorkerLiveSession>,
        mut worker_event_rx: mpsc::UnboundedReceiver<WorkerClientEvent>,
        entry_weak: Weak<ActiveSessionEntry>,
        turn_in_progress: Arc<AtomicBool>,
        turn_gate: Arc<Mutex<()>>,
        active_turn_id: Arc<StdMutex<Option<String>>>,
        pending_send_turn_id: Arc<StdMutex<Option<String>>>,
        pending_send_settled: Arc<Notify>,
        stopping: Arc<AtomicBool>,
        detaching: Arc<AtomicBool>,
        idle_generation: Arc<AtomicU64>,
        mut assistant_buffers: HashMap<String, String>,
        mut last_error_msg: Option<String>,
    ) -> JoinHandle<()> {
        let orchestrator = self.clone();
        let storage = self.storage.clone();
        let events = self.events.clone();
        let active_sessions = Arc::clone(&self.active_sessions);
        let attention_locks = Arc::clone(&self.attention_locks);
        let lease_context = self.lease_context.clone();
        let sql_approval_context = self.sql_approval_context.clone();

        tokio::spawn(async move {
            const PERSIST_RECOVERY_MAX_ATTEMPTS: usize = 20;
            const PERSIST_RECOVERY_INITIAL_BACKOFF_MS: u64 = 50;
            const PERSIST_RECOVERY_MAX_BACKOFF_MS: u64 = 2_000;

            'reconnect: loop {
                let mut persist_failed = false;
                while let Some(ev) = worker_event_rx.recv().await {
                    match ev {
                        WorkerClientEvent::SessionEvent(seq_ev) => {
                            match orchestrator
                                .process_worker_session_event(
                                    &workspace_id,
                                    &session_id,
                                    &remote_worker,
                                    seq_ev,
                                    &mut assistant_buffers,
                                    &mut last_error_msg,
                                    &turn_in_progress,
                                    &turn_gate,
                                    &active_turn_id,
                                    &pending_send_turn_id,
                                    &pending_send_settled,
                                    &stopping,
                                )
                                .await
                            {
                                WorkerEventProcessOutcome::Continue {
                                    active_turn_finished,
                                } => {
                                    if active_turn_finished && !stopping.load(Ordering::Acquire) {
                                        orchestrator.schedule_idle_worker_retirement(
                                            session_id.clone(),
                                            entry_weak.clone(),
                                            Arc::clone(&idle_generation),
                                        );
                                    }
                                }
                                WorkerEventProcessOutcome::Terminated => {
                                    break;
                                }
                                WorkerEventProcessOutcome::PersistFailedDisconnected => {
                                    persist_failed = true;
                                    break;
                                }
                            }
                        }
                        WorkerClientEvent::Disconnected => {
                            break;
                        }
                        WorkerClientEvent::PtyChunk { .. }
                        | WorkerClientEvent::PtyExited { .. } => {}
                    }
                }

                // `preserve_workers: true` デタッチ終了時はワーカーも DB 状態もそのまま保持して抜ける。
                if detaching.load(Ordering::Acquire) {
                    return;
                }

                // R1: DB 永続化失敗による意図的切断時は、turn_in_progress=true / active_turn_id を
                // 保持したまま指数バックオフで既存ワーカーへ再接続し、未 ACK リプレイで自動復旧する。
                if persist_failed {
                    if stopping.load(Ordering::Acquire) {
                        return;
                    }
                    let Some(worker_dir) = remote_worker.worker_dir().map(Path::to_path_buf) else {
                        break 'reconnect;
                    };
                    let mut backoff_ms = PERSIST_RECOVERY_INITIAL_BACKOFF_MS;
                    let mut reconnected = false;
                    for _ in 0..PERSIST_RECOVERY_MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        backoff_ms = (backoff_ms * 2).min(PERSIST_RECOVERY_MAX_BACKOFF_MS);

                        if detaching.load(Ordering::Acquire) || stopping.load(Ordering::Acquire) {
                            return;
                        }
                        let Some(entry) = entry_weak.upgrade() else {
                            return;
                        };
                        if !is_worker_pid_alive(remote_worker.worker_pid()) {
                            break;
                        }
                        let Ok(cursor) = storage.get_session_worker_cursor(&session_id).await
                        else {
                            continue;
                        };
                        let Some((bound_worker_id, last_acked_worker_seq, _)) = cursor else {
                            break;
                        };
                        if bound_worker_id.as_deref() != Some(remote_worker.worker_id()) {
                            // 別ワーカーへ切り替わっているかバインド解除済みなら再接続不能
                            continue;
                        }
                        let callback_handler = orchestrator.build_callback_handler();
                        let Ok((client, attach_info, next_rx)) =
                            WorkerClient::attach_existing_worker(
                                &worker_dir,
                                last_acked_worker_seq,
                                Some(callback_handler),
                            )
                            .await
                        else {
                            continue;
                        };

                        let client = Arc::new(client);
                        let snap = attach_info.session_snapshot().unwrap_or_default();
                        let worker_pid = snap.worker_pid.max(client.worker_pid());
                        if entry.driver_id == BUILTIN_HARNESS_DRIVER_ID {
                            if let Some(ctx) = orchestrator.worker_ctx.as_ref() {
                                let secrets = orchestrator.collect_secret_sync_entries(ctx).await;
                                let _ = client.sync_secrets(secrets).await;
                            }
                            let roots = orchestrator.collect_workspace_roots_map().await;
                            let _ = client.sync_workspace_roots(roots).await;
                        }

                        let next_remote = Arc::new(RemoteWorkerLiveSession::new(
                            session_id.clone(),
                            remote_worker.worker_id().to_owned(),
                            Some(worker_dir.clone()),
                            worker_pid,
                            remote_worker.runtime_key().to_owned(),
                            Arc::clone(&client),
                            snap.external_session_id
                                .clone()
                                .or_else(|| remote_worker.external_session_id()),
                            snap.tracked_pids,
                        ));
                        let live_arc: Arc<dyn LiveSession> =
                            Arc::clone(&next_remote) as Arc<dyn LiveSession>;
                        entry.set_remote_worker(Arc::clone(&next_remote));
                        entry.set_live(live_arc);
                        remote_worker = next_remote;
                        worker_event_rx = next_rx;
                        reconnected = true;
                        break;
                    }
                    if reconnected {
                        continue 'reconnect;
                    }
                }

                break 'reconnect;
            }

            let runtime_key = remote_worker.runtime_key().to_owned();
            let worker_pid = remote_worker.worker_pid();
            let is_stopping = stopping.load(Ordering::Acquire);

            // 正常停止（is_stopping == true）時の残留回収は shutdown_entry / retire_idle に一本化し、
            // ここでは予期しない異常切断（!is_stopping）のみ即時回収を行う。
            if !is_stopping {
                let child_pids = remote_worker.reported_child_pids();
                if let Some(dir) = remote_worker.worker_dir() {
                    reap_abandoned_worker(dir, worker_pid, &child_pids).await;
                }
            } else if let Some(dir) = remote_worker.worker_dir()
                && !is_worker_pid_alive(worker_pid)
            {
                remove_worker_dir_safely(dir);
            }
            orchestrator.trigger_old_runtime_gc_if_needed(&runtime_key);

            if !is_stopping {
                let has_active_turn = turn_in_progress.load(Ordering::Acquire)
                    || active_turn_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some()
                    || storage
                        .get_session_worker_cursor(&session_id)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|(_, _, tid)| tid)
                        .is_some();

                // Idle 中の切断では reply_as_turn 質問を保持し、ターン実行中の異常終了時のみ失効させる。
                expire_session_attentions_inner(
                    &storage,
                    &events,
                    &attention_locks,
                    sql_approval_context.as_ref(),
                    &session_id,
                    UNEXPECTED_TERMINATION_ERROR,
                    false,
                    !has_active_turn,
                    None,
                    true,
                )
                .await;

                if let Some((lease_engine, ledger)) = &lease_context {
                    release_leases_for_session(
                        lease_engine,
                        ledger,
                        &events,
                        &session_id,
                        UNEXPECTED_TERMINATION_ERROR,
                    )
                    .await;
                }

                if let Some(self_entry) = entry_weak.upgrade() {
                    let mut guard = active_sessions.lock().await;
                    if guard
                        .get(&session_id)
                        .is_some_and(|existing| Arc::ptr_eq(existing, &self_entry))
                    {
                        guard.remove(&session_id);
                    }
                }

                let now = unix_time_ms();
                let _ = storage.bind_session_worker(&session_id, None, now).await;

                {
                    let _turn_gate = turn_gate.lock().await;
                    // Error 遷移通知時点で FTS5 検索可能となるよう、未フラッシュ出力を先に永続化する。
                    let msg_seq = events.current_seq_id().max(1);
                    for (turn_id, content) in assistant_buffers.drain() {
                        if !content.is_empty() {
                            let _ = storage
                                .insert_session_message(
                                    &session_id,
                                    &turn_id,
                                    "assistant",
                                    &content,
                                    msg_seq,
                                    unix_time_ms(),
                                )
                                .await;
                        }
                    }

                    let mut unfinished_turn = active_turn_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if unfinished_turn.is_none() {
                        unfinished_turn = storage
                            .get_session_worker_cursor(&session_id)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|(_, _, tid)| tid);
                    }

                    if let Some(tid) = unfinished_turn {
                        let error_msg = last_error_msg
                            .take()
                            .unwrap_or_else(|| UNEXPECTED_TERMINATION_ERROR.to_owned());
                        let _ = events
                            .finalize_turn_and_publish(
                                &session_id,
                                NormalizedAgentEvent::TurnFinished {
                                    turn_id: tid.clone(),
                                    stop_reason: TurnStopReason::Error,
                                },
                                Some(&tid),
                                Some((SessionStatus::Error, Some(&error_msg))),
                                None,
                                false,
                                Some(&turn_in_progress),
                            )
                            .await;
                    } else if turn_in_progress.swap(false, Ordering::AcqRel) {
                        let _ = storage
                            .set_session_active_turn(&session_id, None, unix_time_ms())
                            .await;
                        let error_msg = last_error_msg
                            .take()
                            .unwrap_or_else(|| UNEXPECTED_TERMINATION_ERROR.to_owned());
                        let _ = storage
                            .update_session_status(
                                &session_id,
                                SessionStatus::Error,
                                Some(&error_msg),
                                unix_time_ms(),
                            )
                            .await;
                        if let Ok(Some(summary)) = storage.get_session(&session_id).await {
                            let _ = events
                                .publish_daemon_event(
                                    Some(&session_id),
                                    DaemonEvent::SessionUpdated {
                                        session: Box::new(summary),
                                    },
                                )
                                .await;
                        }
                    } else {
                        let _ = storage
                            .set_session_active_turn(&session_id, None, unix_time_ms())
                            .await;
                    }
                }
            } else {
                turn_in_progress.store(false, Ordering::Release);
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_event_consumer(
        &self,
        workspace_id: String,
        session_id: String,
        mut event_rx: mpsc::Receiver<NormalizedAgentEvent>,
        entry_weak: Weak<ActiveSessionEntry>,
        turn_in_progress: Arc<AtomicBool>,
        turn_gate: Arc<Mutex<()>>,
        active_turn_id: Arc<StdMutex<Option<String>>>,
        pending_send_turn_id: Arc<StdMutex<Option<String>>>,
        pending_send_settled: Arc<Notify>,
        stopping: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let storage = self.storage.clone();
        let events = self.events.clone();
        let active_sessions = Arc::clone(&self.active_sessions);
        let attention_locks = Arc::clone(&self.attention_locks);
        let lease_context = self.lease_context.clone();
        let sql_approval_context = self.sql_approval_context.clone();

        let data_dir = self.worker_ctx.as_ref().map(|ctx| ctx.data_dir.clone());
        tokio::spawn(async move {
            let mut assistant_buffers: HashMap<String, String> = HashMap::new();
            let mut last_error_msg: Option<String> = None;

            while let Some(mut event) = event_rx.recv().await {
                crate::rpc_v15::stage_agent_media(data_dir.as_deref(), &session_id, &mut event)
                    .await;
                if let Some(ev_turn_id) = event.turn_id() {
                    // R2 + R4: 対象 turn_id が send_turn 受理〜UserMessage 永続化中なら完了を待機し、
                    // UserMessage.seq_id < TextDelta/TurnFinished.seq_id の順序を保証する。
                    wait_for_pending_send_if_matches(
                        &pending_send_turn_id,
                        &pending_send_settled,
                        ev_turn_id,
                    )
                    .await;
                }
                match &event {
                    NormalizedAgentEvent::ExternalSessionBound {
                        external_session_id,
                    } => {
                        let _ = storage
                            .bind_external_session_id(
                                &session_id,
                                external_session_id,
                                unix_time_ms(),
                            )
                            .await;
                        let _ = events.publish_agent_event(&session_id, event).await;
                        if let Ok(Some(summary)) = storage.get_session(&session_id).await {
                            let _ = events
                                .publish_daemon_event(
                                    Some(&session_id),
                                    DaemonEvent::SessionUpdated {
                                        session: Box::new(summary),
                                    },
                                )
                                .await;
                        }
                    }
                    NormalizedAgentEvent::TextDelta { turn_id, delta } => {
                        let first_chunk = !assistant_buffers.contains_key(turn_id);
                        if let Some(buf) = assistant_buffers.get_mut(turn_id) {
                            append_bounded_utf8(buf, delta, MAX_ASSISTANT_BUFFER_BYTES);
                        } else if assistant_buffers.len() < MAX_ASSISTANT_BUFFER_ENTRIES {
                            let mut buf = String::new();
                            append_bounded_utf8(&mut buf, delta, MAX_ASSISTANT_BUFFER_BYTES);
                            assistant_buffers.insert(turn_id.clone(), buf);
                        }
                        if first_chunk {
                            let _ = storage
                                .touch_session_output(&session_id, unix_time_ms())
                                .await;
                        }
                        let _ = events.publish_agent_event(&session_id, event).await;
                    }
                    NormalizedAgentEvent::AttentionRequired {
                        turn_id,
                        attention_id,
                        reason,
                        kind,
                        title,
                        description,
                        payload_json,
                        options,
                    } => {
                        let turn_id_owned = turn_id.clone();
                        let attention_id_owned = attention_id.clone();
                        let reason_owned = reason.clone();
                        let kind_val = kind.unwrap_or(AttentionKind::ToolApproval);
                        let title_owned = title.clone().unwrap_or(reason_owned);
                        let description_owned = description.clone();
                        let payload_json_owned = payload_json.clone();
                        let options_owned = options.clone();

                        let _ = events.publish_agent_event(&session_id, event).await;

                        {
                            let lock = acquire_weak_lock(&attention_locks, &session_id).await;
                            let _guard = lock.lock().await;

                            let blocked_downstream_count = storage
                                .count_downstream_dependents(&workspace_id, &session_id)
                                .await
                                .unwrap_or(0);

                            let item = AttentionItem {
                                attention_id: attention_id_owned,
                                workspace_id: workspace_id.clone(),
                                session_id: session_id.clone(),
                                turn_id: Some(turn_id_owned),
                                kind: kind_val,
                                status: AttentionStatus::Pending,
                                title: title_owned,
                                description: description_owned,
                                payload_json: payload_json_owned,
                                options: options_owned,
                                blocked_downstream_count,
                                resolution_summary: None,
                                created_at_ms: unix_time_ms(),
                                resolved_at_ms: None,
                            };

                            if let Ok(created) = retry_sqlite_busy(|| {
                                let storage = storage.clone();
                                let item = item.clone();
                                async move { storage.create_attention_item(&item).await }
                            })
                            .await
                            {
                                let _ = events
                                    .publish_daemon_event(
                                        Some(&session_id),
                                        DaemonEvent::AttentionCreated {
                                            item: Box::new(created),
                                        },
                                    )
                                    .await;
                            }
                        }
                    }
                    NormalizedAgentEvent::SubagentLinked {
                        child_session_id,
                        role,
                    } => {
                        let child_id = child_session_id.clone();
                        let label = role.clone();

                        let _ = events.publish_agent_event(&session_id, event).await;

                        if child_id != session_id
                            && let Ok(Some(child_session)) = storage.get_session(&child_id).await
                            && child_session.workspace_id == workspace_id
                        {
                            let edge = WorkflowEdge {
                                edge_id: new_id("edge"),
                                workspace_id: workspace_id.clone(),
                                source_node_id: session_id.clone(),
                                target_node_id: child_id.clone(),
                                kind: WorkflowEdgeKind::ParentChild,
                                label,
                                created_at_ms: unix_time_ms(),
                            };
                            if retry_sqlite_busy(|| {
                                let storage = storage.clone();
                                let edge = edge.clone();
                                let src = session_id.clone();
                                let dst = child_id.clone();
                                async move {
                                    storage
                                        .upsert_workflow_edge(&edge, Some(&src), Some(&dst))
                                        .await
                                }
                            })
                            .await
                            .is_ok()
                            {
                                let _ = recompute_and_emit_blocked_counts_inner(
                                    &storage,
                                    &events,
                                    &attention_locks,
                                    &workspace_id,
                                )
                                .await;
                            }
                        }
                    }
                    NormalizedAgentEvent::SessionError { code, message } => {
                        last_error_msg = Some(format!("{code}: {message}"));
                        let _ = events.publish_agent_event(&session_id, event).await;
                    }
                    NormalizedAgentEvent::TurnFinished {
                        turn_id,
                        stop_reason,
                    } => {
                        let turn_id_owned = turn_id.clone();
                        let stop = *stop_reason;

                        let expire_reason = match stop {
                            TurnStopReason::Cancelled => "turn cancelled",
                            TurnStopReason::Error => "turn failed",
                            TurnStopReason::Completed => "turn finished",
                        };

                        let pending_assistant_content = assistant_buffers
                            .get(&turn_id_owned)
                            .filter(|c| !c.is_empty())
                            .cloned();

                        // R1 + R2: per-session turn_gate 下で active_turn_id / pending_send_turn_id と
                        // 厳密照合し、単一トランザクションで TurnFinished + assistant メッセージ冪等保存 + 状態更新を実行する。
                        let finalize_outcome = {
                            let _turn_gate = turn_gate.lock().await;
                            let current_active = active_turn_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let pending_send = pending_send_turn_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let is_stale_turn = current_active
                                .as_deref()
                                .is_some_and(|cur| cur != turn_id_owned.as_str())
                                || pending_send
                                    .as_deref()
                                    .is_some_and(|pending| pending != turn_id_owned.as_str());

                            let is_stopping = stopping.load(Ordering::Acquire);
                            let status_update = if !is_stale_turn && !is_stopping {
                                let (next_status, next_error) = match stop {
                                    TurnStopReason::Completed | TurnStopReason::Cancelled => {
                                        (SessionStatus::Idle, None)
                                    }
                                    TurnStopReason::Error => (
                                        SessionStatus::Error,
                                        Some(
                                            last_error_msg
                                                .clone()
                                                .unwrap_or_else(|| "turn failed".to_owned()),
                                        ),
                                    ),
                                };
                                Some((next_status, next_error))
                            } else {
                                None
                            };

                            match events
                                .finalize_turn_and_publish(
                                    &session_id,
                                    event,
                                    if is_stale_turn {
                                        None
                                    } else {
                                        Some(turn_id_owned.as_str())
                                    },
                                    status_update
                                        .as_ref()
                                        .map(|(status, err)| (*status, err.as_deref())),
                                    pending_assistant_content.as_deref(),
                                    !is_stale_turn,
                                    if is_stale_turn {
                                        None
                                    } else {
                                        Some(turn_in_progress.as_ref())
                                    },
                                )
                                .await
                            {
                                Ok(_) => {
                                    assistant_buffers.remove(&turn_id_owned);
                                    if !is_stale_turn {
                                        last_error_msg = None;
                                        let mut active_guard = active_turn_id
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if active_guard.as_deref() == Some(turn_id_owned.as_str()) {
                                            *active_guard = None;
                                        }
                                    }
                                    Ok(is_stale_turn)
                                }
                                Err(err) => Err(err),
                            }
                        };

                        if let Ok(is_stale_turn) = finalize_outcome {
                            let keep_reply_as_turn = stop == TurnStopReason::Completed;
                            expire_session_attentions_inner(
                                &storage,
                                &events,
                                &attention_locks,
                                sql_approval_context.as_ref(),
                                &session_id,
                                expire_reason,
                                false,
                                keep_reply_as_turn,
                                Some(&turn_id_owned),
                                !is_stale_turn,
                            )
                            .await;

                            if !is_stale_turn
                                && stop == TurnStopReason::Completed
                                && let Some(ref content) = pending_assistant_content
                            {
                                maybe_create_assistant_request_attention(
                                    &storage,
                                    &events,
                                    &attention_locks,
                                    &session_id,
                                    &turn_id_owned,
                                    content,
                                )
                                .await;
                            }
                        }
                    }
                    _ => {
                        let _ = events.publish_agent_event(&session_id, event).await;
                    }
                }
            }

            // 異常終了（stop_session 経由でないチャネルクローズ）時のクリーンアップと状態復旧。
            if !stopping.load(Ordering::Acquire) {
                let has_active_turn = turn_in_progress.load(Ordering::Acquire)
                    || active_turn_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some()
                    || storage
                        .get_session_worker_cursor(&session_id)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|(_, _, tid)| tid)
                        .is_some();

                // Idle 中の切断では reply_as_turn 質問を保持し、ターン実行中の異常終了時のみ失効させる。
                expire_session_attentions_inner(
                    &storage,
                    &events,
                    &attention_locks,
                    sql_approval_context.as_ref(),
                    &session_id,
                    UNEXPECTED_TERMINATION_ERROR,
                    false,
                    !has_active_turn,
                    None,
                    true,
                )
                .await;

                if let Some((lease_engine, ledger)) = &lease_context {
                    release_leases_for_session(
                        lease_engine,
                        ledger,
                        &events,
                        &session_id,
                        UNEXPECTED_TERMINATION_ERROR,
                    )
                    .await;
                }

                if let Some(self_entry) = entry_weak.upgrade() {
                    let mut guard = active_sessions.lock().await;
                    if guard
                        .get(&session_id)
                        .is_some_and(|existing| Arc::ptr_eq(existing, &self_entry))
                    {
                        guard.remove(&session_id);
                    }
                }

                {
                    let _turn_gate = turn_gate.lock().await;
                    // Error 遷移通知時点で FTS5 検索可能となるよう、未フラッシュ出力を先に永続化する。
                    let msg_seq = events.current_seq_id().max(1);
                    for (turn_id, content) in assistant_buffers.drain() {
                        if !content.is_empty() {
                            let _ = storage
                                .insert_session_message(
                                    &session_id,
                                    &turn_id,
                                    "assistant",
                                    &content,
                                    msg_seq,
                                    unix_time_ms(),
                                )
                                .await;
                        }
                    }

                    let mut unfinished_turn = active_turn_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if unfinished_turn.is_none() {
                        unfinished_turn = storage
                            .get_session_worker_cursor(&session_id)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|(_, _, tid)| tid);
                    }

                    if let Some(tid) = unfinished_turn {
                        let error_msg = last_error_msg
                            .take()
                            .unwrap_or_else(|| UNEXPECTED_TERMINATION_ERROR.to_owned());
                        let _ = events
                            .finalize_turn_and_publish(
                                &session_id,
                                NormalizedAgentEvent::TurnFinished {
                                    turn_id: tid.clone(),
                                    stop_reason: TurnStopReason::Error,
                                },
                                Some(&tid),
                                Some((SessionStatus::Error, Some(&error_msg))),
                                None,
                                false,
                                Some(&turn_in_progress),
                            )
                            .await;
                    } else if turn_in_progress.swap(false, Ordering::AcqRel) {
                        let _ = storage
                            .set_session_active_turn(&session_id, None, unix_time_ms())
                            .await;
                        let error_msg = last_error_msg
                            .take()
                            .unwrap_or_else(|| UNEXPECTED_TERMINATION_ERROR.to_owned());
                        let _ = storage
                            .update_session_status(
                                &session_id,
                                SessionStatus::Error,
                                Some(&error_msg),
                                unix_time_ms(),
                            )
                            .await;
                        if let Ok(Some(summary)) = storage.get_session(&session_id).await {
                            let _ = events
                                .publish_daemon_event(
                                    Some(&session_id),
                                    DaemonEvent::SessionUpdated {
                                        session: Box::new(summary),
                                    },
                                )
                                .await;
                        }
                    } else {
                        let _ = storage
                            .set_session_active_turn(&session_id, None, unix_time_ms())
                            .await;
                    }
                }
            } else {
                turn_in_progress.store(false, Ordering::Release);
            }
        })
    }

    async fn update_and_emit_status(
        &self,
        session_id: &str,
        status: SessionStatus,
        last_error: Option<&str>,
    ) -> Result<(), OrchestratorError> {
        self.storage
            .update_session_status(session_id, status, last_error, unix_time_ms())
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

        if let Some(summary) = self
            .storage
            .get_session(session_id)
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?
        {
            self.events
                .publish_daemon_event(
                    Some(session_id),
                    DaemonEvent::SessionUpdated {
                        session: Box::new(summary),
                    },
                )
                .await
                .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        }
        Ok(())
    }
}

async fn acquire_weak_lock(locks: &KeyedLockMap, key: &str) -> Arc<Mutex<()>> {
    let mut map = locks.lock().await;
    if let Some(weak) = map.get(key)
        && let Some(lock) = weak.upgrade()
    {
        return lock;
    }
    if map.len() > 256 {
        map.retain(|_, v| v.strong_count() > 0);
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(key.to_owned(), Arc::downgrade(&lock));
    lock
}

async fn retry_sqlite_busy<T, F, Fut>(mut op: F) -> Result<T, StorageError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, StorageError>>,
{
    const MAX_ATTEMPTS: usize = 20;
    let mut attempt = 0usize;
    loop {
        match op().await {
            Ok(val) => return Ok(val),
            Err(StorageError::Database(msg))
                if attempt + 1 < MAX_ATTEMPTS
                    && (msg.contains("database is locked")
                        || msg.contains("database table is locked")) =>
            {
                attempt += 1;
                let delay_ms = 5u64.saturating_mul((attempt as u64).min(5));
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn recompute_and_emit_blocked_counts_inner(
    storage: &SqliteStorage,
    events: &EventBus,
    attention_locks: &KeyedLockMap,
    workspace_id: &str,
) -> Result<(), OrchestratorError> {
    let changed = retry_sqlite_busy(|| {
        let storage = storage.clone();
        async move { storage.recompute_pending_blocked_counts(workspace_id).await }
    })
    .await
    .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;

    for item in changed {
        let lock = acquire_weak_lock(attention_locks, &item.session_id).await;
        let _guard = lock.lock().await;
        if let Ok(Some(latest)) = storage.get_attention_item(&item.attention_id).await
            && latest.status == AttentionStatus::Pending
        {
            let sid = latest.session_id.clone();
            let _ = events
                .publish_daemon_event(
                    Some(&sid),
                    DaemonEvent::AttentionUpdated {
                        item: Box::new(latest),
                    },
                )
                .await;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn expire_session_attentions_inner(
    storage: &SqliteStorage,
    events: &EventBus,
    attention_locks: &KeyedLockMap,
    sql_approval_context: Option<&(Arc<DaemonSqlApprovalRequester>, Arc<DbInspectorService>)>,
    session_id: &str,
    reason: &str,
    include_persistent_tasks: bool,
    keep_reply_as_turn: bool,
    target_turn_id: Option<&str>,
    include_unscoped_turn: bool,
) {
    let lock = acquire_weak_lock(attention_locks, session_id).await;
    let _guard = lock.lock().await;
    let now = unix_time_ms();
    if let Ok(expired) = retry_sqlite_busy(|| {
        let storage = storage.clone();
        async move {
            storage
                .expire_pending_attentions_with_policy_and_turn(
                    session_id,
                    now,
                    reason,
                    include_persistent_tasks,
                    keep_reply_as_turn,
                    target_turn_id,
                    include_unscoped_turn,
                )
                .await
        }
    })
    .await
    {
        for item in expired {
            if is_sql_write_approval(&item)
                && let Some((requester, db_inspector)) = sql_approval_context
            {
                let _ = db_inspector.mark_approval_denied(&item.attention_id);
                requester
                    .notify_resolution(&item.attention_id, false, Some(reason.to_owned()))
                    .await;
            }
            let _ = events
                .publish_daemon_event(
                    Some(session_id),
                    DaemonEvent::AttentionUpdated {
                        item: Box::new(item),
                    },
                )
                .await;
        }
    }
}

enum WorkerEventProcessOutcome {
    Continue { active_turn_finished: bool },
    Terminated,
    PersistFailedDisconnected,
}

/// `send_turn` のドライバー受理〜`UserMessage` 永続化・`active_turn_id` 設定区間を追跡し、
/// 終了・早期 return・パニック時に確実に解除と待機コンシューマ起床を行う RAII ガード。
struct PendingSendGuard {
    pending_send_turn_id: Arc<StdMutex<Option<String>>>,
    pending_send_settled: Arc<Notify>,
    armed: bool,
}

impl PendingSendGuard {
    fn new(
        pending_send_turn_id: Arc<StdMutex<Option<String>>>,
        pending_send_settled: Arc<Notify>,
        turn_id: String,
    ) -> Self {
        *pending_send_turn_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(turn_id);
        Self {
            pending_send_turn_id,
            pending_send_settled,
            armed: true,
        }
    }

    fn settle(mut self) {
        self.clear();
        self.armed = false;
    }

    fn clear(&self) {
        *self
            .pending_send_turn_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.pending_send_settled.notify_waiters();
    }
}

impl Drop for PendingSendGuard {
    fn drop(&mut self) {
        if self.armed {
            self.clear();
        }
    }
}

async fn wait_for_pending_send_if_matches(
    pending_send_turn_id: &Arc<StdMutex<Option<String>>>,
    pending_send_settled: &Arc<Notify>,
    turn_id: &str,
) {
    loop {
        let notified = pending_send_settled.notified();
        let matches = pending_send_turn_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            == Some(turn_id);
        if !matches {
            return;
        }
        notified.await;
    }
}

/// `live.send_turn` の失敗が実行中競合（未 shutdown の `InvalidState` / `Conflict`）か判定する。
fn is_driver_busy_conflict(err: &DriverError) -> bool {
    match err {
        DriverError::InvalidState(msg) => {
            let lower = msg.to_ascii_lowercase();
            !(lower.contains("shut down")
                || lower.contains("shutdown")
                || lower.contains("closed")
                || lower.contains("terminated")
                || lower.contains("stopped"))
        }
        DriverError::Coded { code, .. } => *code == ErrorCode::Conflict,
        _ => false,
    }
}

fn validate_decision_for_item(
    item: &AttentionItem,
    decision: &AttentionDecision,
) -> Result<(), OrchestratorError> {
    if is_sql_write_approval(item) {
        return match decision {
            AttentionDecision::Approve | AttentionDecision::Deny { .. } => Ok(()),
            AttentionDecision::SelectOption { option_id }
                if option_id == "approve" || option_id == "deny" =>
            {
                Ok(())
            }
            AttentionDecision::ApproveAlways => Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "approve_always is not permitted for SQL write approval",
            )),
            _ => Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "only approve, deny, or select_option(approve|deny) is accepted for SQL write approval",
            )),
        };
    }

    match item.kind {
        AttentionKind::ToolApproval => match decision {
            AttentionDecision::Approve
            | AttentionDecision::ApproveAlways
            | AttentionDecision::Deny { .. } => Ok(()),
            AttentionDecision::SelectOption { option_id } => {
                if !item.options.is_empty()
                    && !item.options.iter().any(|opt| opt.option_id == *option_id)
                {
                    return Err(OrchestratorError::new(
                        ErrorCode::InvalidParams,
                        format!("unknown option_id '{option_id}' for tool_approval"),
                    ));
                }
                Ok(())
            }
            AttentionDecision::TextResponse { .. } | AttentionDecision::SecretResponse { .. } => {
                Err(OrchestratorError::new(
                    ErrorCode::InvalidParams,
                    "text/secret response is incompatible with tool_approval",
                ))
            }
        },
        AttentionKind::ClarificationQuestion => match decision {
            AttentionDecision::TextResponse { .. } | AttentionDecision::Deny { .. } => Ok(()),
            AttentionDecision::SelectOption { option_id } => {
                if !item.options.is_empty()
                    && !item.options.iter().any(|opt| opt.option_id == *option_id)
                {
                    return Err(OrchestratorError::new(
                        ErrorCode::InvalidParams,
                        format!("unknown option_id '{option_id}' for clarification_question"),
                    ));
                }
                Ok(())
            }
            AttentionDecision::Approve
            | AttentionDecision::ApproveAlways
            | AttentionDecision::SecretResponse { .. } => Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "decision kind is incompatible with clarification_question",
            )),
        },
        AttentionKind::SecretInput => match decision {
            AttentionDecision::SecretResponse { .. } | AttentionDecision::Deny { .. } => Ok(()),
            _ => Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "only secret_response or deny is accepted for secret_input",
            )),
        },
        AttentionKind::LeaseConflict | AttentionKind::StageOrBudgetGate => match decision {
            AttentionDecision::SecretResponse { .. } => Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "secret_response is incompatible with this attention kind",
            )),
            _ => Ok(()),
        },
        AttentionKind::AgentTask => match decision {
            AttentionDecision::SecretResponse { .. } => Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "secret_response is incompatible with agent_task",
            )),
            AttentionDecision::SelectOption { option_id } => {
                if !item.options.is_empty()
                    && !item.options.iter().any(|opt| opt.option_id == *option_id)
                {
                    return Err(OrchestratorError::new(
                        ErrorCode::InvalidParams,
                        format!("unknown option_id '{option_id}' for agent_task"),
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        },
    }
}

fn map_attention_driver_error(err: &DriverError, kind: AttentionKind) -> OrchestratorError {
    let code = match err {
        DriverError::InvalidState(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("no pending")
                || lower.contains("no longer waiting")
                || lower.contains("not pending")
            {
                ErrorCode::Conflict
            } else if lower.contains("incompatible")
                || lower.contains("unknown")
                || lower.contains("only ")
                || lower.contains("unsupported")
                || lower.contains("not supported")
                || lower.contains("no allow option")
            {
                ErrorCode::InvalidParams
            } else {
                ErrorCode::Conflict
            }
        }
        other => other.error_code(),
    };

    let message = if kind == AttentionKind::SecretInput {
        "failed to deliver secret input decision to driver".to_owned()
    } else {
        err.to_string()
    };

    OrchestratorError::new(code, message)
}

/// ターン終了直後レース時に、コンシューマが `turn_in_progress` を `false` に落とすのを最大 1 秒（10ms 間隔）待機する。
async fn wait_for_turn_idle(entry: &ActiveSessionEntry) -> bool {
    const POLL_INTERVAL: Duration = Duration::from_millis(10);
    const MAX_ATTEMPTS: usize = 100;

    for _ in 0..MAX_ATTEMPTS {
        if entry.stopping.load(Ordering::Acquire) {
            return false;
        }
        if !entry.turn_in_progress.load(Ordering::Acquire) {
            return true;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    !entry.turn_in_progress.load(Ordering::Acquire) && !entry.stopping.load(Ordering::Acquire)
}

async fn shutdown_entry(entry: &ActiveSessionEntry) {
    entry.stopping.store(true, Ordering::SeqCst);
    entry.starting_cancel.cancel();
    entry.turn_in_progress.store(false, Ordering::Release);

    let live = entry.take_live();
    let shutdown_failed_or_timed_out = if let Some(live) = live {
        let outcome = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, live.shutdown()).await;
        // event_tx 参照を即座に解放し、コンシューマの event_rx を正常クローズさせる。
        drop(live);
        !matches!(outcome, Ok(Ok(())))
    } else {
        false
    };

    if shutdown_failed_or_timed_out && let Some(rw) = entry.remote_worker() {
        rw.client().close();
        let worker_pid = rw.worker_pid();
        let child_pids = rw.reported_child_pids();
        if let Some(dir) = rw.worker_dir()
            && (is_worker_pid_alive(worker_pid)
                || child_pids.iter().any(|&p| p != 0 && is_worker_pid_alive(p)))
        {
            reap_abandoned_worker(dir, worker_pid, &child_pids).await;
        }
    }

    let handle = entry.consumer_handle.lock().await.take();
    if let Some(mut handle) = handle {
        let timed_out = tokio::select! {
            _ = &mut handle => false,
            _ = tokio::time::sleep(CONSUMER_SHUTDOWN_TIMEOUT) => true,
        };
        if timed_out {
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn append_bounded_utf8(buf: &mut String, delta: &str, max_bytes: usize) {
    if buf.len() >= max_bytes || delta.is_empty() {
        return;
    }
    let remaining = max_bytes - buf.len();
    if delta.len() <= remaining {
        buf.push_str(delta);
        return;
    }
    let mut end = remaining;
    while end > 0 && !delta.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&delta[..end]);
}

/// 2 つのパスが正規化後に同一ディレクトリを指すかをクロスプラットフォームに判定する。
pub(crate) fn paths_equal(a: &Path, b: &Path) -> bool {
    let norm_a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let norm_b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());

    #[cfg(windows)]
    {
        normalize_windows_key(&norm_a) == normalize_windows_key(&norm_b)
    }

    #[cfg(not(windows))]
    {
        norm_a == norm_b
    }
}

/// `candidate` が `base` と一致するか、またはその配下にあるかをクロスプラットフォームに判定する。
pub(crate) fn path_is_within(candidate: &Path, base: &Path) -> bool {
    let norm_cand = std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let norm_base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());

    #[cfg(windows)]
    {
        let c = normalize_windows_key(&norm_cand);
        let b = normalize_windows_key(&norm_base);
        if c == b {
            return true;
        }
        if b.ends_with('\\') {
            c.starts_with(&b)
        } else {
            let prefix = format!("{b}\\");
            c.starts_with(&prefix)
        }
    }

    #[cfg(not(windows))]
    {
        norm_cand.starts_with(&norm_base)
    }
}

#[cfg(windows)]
fn normalize_windows_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    let stripped = if let Some(rest) = s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| s.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        s
    };
    let lower = stripped.to_lowercase();
    let trimmed = lower.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else {
        trimmed.to_owned()
    }
}

/// アシスタント応答テキストからユーザーへの依頼・確認待ち・質問を検出し、
/// 重複・ノイズ抑止条件を満たす場合のみ非ブロッキング `AgentTask` を Inbox へ自動起票する。
async fn maybe_create_assistant_request_attention(
    storage: &SqliteStorage,
    events: &EventBus,
    attention_locks: &KeyedLockMap,
    session_id: &str,
    turn_id: &str,
    assistant_content: &str,
) {
    let Some(detected) = detect_assistant_request(assistant_content) else {
        return;
    };

    let Ok(Some(session)) = storage.get_session(session_id).await else {
        return;
    };

    // トップレベル対話セッションのみ対象とし、子サブエージェントおよびワークフロー実行は除外する。
    if session.parent_session_id.is_some() || session.workflow_run_id.is_some() {
        return;
    }

    let lock = acquire_weak_lock(attention_locks, session_id).await;
    let _guard = lock.lock().await;

    let Ok(pending_items) = storage
        .list_attention_items(None, Some(session_id), Some(AttentionStatus::Pending), 100)
        .await
    else {
        return;
    };

    // 同一 turn_id の未解決項目、または構造化質問・承認の Pending 項目が既にあれば起票しない。
    let has_blocking_or_same_turn = pending_items.iter().any(|item| {
        item.turn_id.as_deref() == Some(turn_id)
            || matches!(
                item.kind,
                AttentionKind::ClarificationQuestion
                    | AttentionKind::ToolApproval
                    | AttentionKind::SecretInput
                    | AttentionKind::StageOrBudgetGate
                    | AttentionKind::LeaseConflict
            )
    });
    if has_blocking_or_same_turn {
        return;
    }

    let payload_json = serde_json::json!({
        "non_blocking": true,
        "reply_as_turn": true,
        "source": "assistant_response",
        "category": detected.category.as_str(),
    })
    .to_string();

    let item = AttentionItem {
        attention_id: new_id("att"),
        workspace_id: session.workspace_id,
        session_id: session.session_id,
        turn_id: Some(turn_id.to_owned()),
        kind: AttentionKind::AgentTask,
        status: AttentionStatus::Pending,
        title: detected.title,
        description: Some(detected.description),
        payload_json: Some(payload_json),
        options: if detected.options.is_empty() {
            vec![AttentionOption {
                option_id: "acknowledge".to_owned(),
                label: "Acknowledge".to_owned(),
                description: None,
                tone: AttentionOptionTone::ApproveOnce,
            }]
        } else {
            detected
                .options
                .into_iter()
                .enumerate()
                .map(|(idx, opt)| AttentionOption {
                    option_id: format!("opt_{idx}"),
                    label: opt.label,
                    description: opt.description,
                    tone: AttentionOptionTone::Neutral,
                })
                .collect()
        },
        blocked_downstream_count: 0,
        resolution_summary: None,
        created_at_ms: unix_time_ms(),
        resolved_at_ms: None,
    };

    if let Ok(created) = retry_sqlite_busy(|| {
        let storage = storage.clone();
        let item = item.clone();
        async move { storage.create_attention_item(&item).await }
    })
    .await
    {
        let _ = events
            .publish_daemon_event(
                Some(session_id),
                DaemonEvent::AttentionCreated {
                    item: Box::new(created),
                },
            )
            .await;
    }
}

/// 次ターン送信で回答する `ClarificationQuestion`（ACP `ask_question` 等）または
/// 非ブロッキング `AgentTask`（アシスタント応答テキスト自動起票）か判定する。
fn is_reply_as_turn_attention(item: &AttentionItem) -> bool {
    matches!(
        item.kind,
        AttentionKind::ClarificationQuestion | AttentionKind::AgentTask
    ) && item
        .payload_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|v| v.get("reply_as_turn").and_then(serde_json::Value::as_bool))
        == Some(true)
}

/// デーモン側（LeaseConflict / SQL 承認ゲート / Workflow HumanGate / 非ブロッキング AgentTask /
/// 次ターン返信型 ClarificationQuestion）が直接管理する Attention Item か判定する。
fn is_daemon_managed_attention(item: &AttentionItem) -> bool {
    if item.kind == AttentionKind::LeaseConflict || is_reply_as_turn_attention(item) {
        return true;
    }
    let Some(raw) = item.payload_json.as_deref() else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    if item.kind == AttentionKind::AgentTask
        && val.get("non_blocking").and_then(serde_json::Value::as_bool) == Some(true)
    {
        return true;
    }
    if item.kind == AttentionKind::StageOrBudgetGate && val.get("workflow_run_id").is_some() {
        return true;
    }
    if item.kind == AttentionKind::ToolApproval
        && val.get("kind").and_then(serde_json::Value::as_str) == Some("sql_write_approval")
    {
        return true;
    }
    false
}

/// 本文が空かつ添付ありのターンでも FTS 検索とフォーク引き継ぎ文脈に履歴が残るよう、
/// `session_messages` 保存用のテキストを補完する。
fn user_message_search_content(prompt: &str, attachments: &[StagedAttachment]) -> String {
    if !prompt.trim().is_empty() || attachments.is_empty() {
        return prompt.to_owned();
    }
    let names: Vec<&str> = attachments
        .iter()
        .map(|att| {
            let name = att.display_name.trim();
            if !name.is_empty() {
                name
            } else {
                att.staged_path.as_str()
            }
        })
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        "[attachment]".to_owned()
    } else {
        format!("[attachment: {}]", names.join(", "))
    }
}

/// 親セッションの履歴行から `<prior_conversation_context>` ブロックを組み立てる。
///
/// ラッパー文字列（`<prior_conversation_context>\n` と `</prior_conversation_context>\n\n`）および
/// 各行の `[role] \n` フォーマット分を含めた全体バイト数を必ず `max_bytes` 以下に厳密収束させる。
fn build_fork_handover_block(
    parent_messages: &[SessionMessageEntry],
    max_bytes: usize,
) -> Option<String> {
    const PREFIX: &str = "<prior_conversation_context>\n";
    const SUFFIX: &str = "</prior_conversation_context>\n\n";

    if parent_messages.is_empty() {
        return None;
    }
    let wrapper_bytes = PREFIX.len() + SUFFIX.len();
    if max_bytes <= wrapper_bytes {
        return None;
    }
    let body_budget = max_bytes - wrapper_bytes;

    let mut selected_rev: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;

    for msg in parent_messages.iter().rev() {
        let line_prefix_len = msg.role.len() + 3; // "[" + role + "] "
        let line_total_len = line_prefix_len + msg.content.len() + 1; // + "\n"
        if used_bytes + line_total_len <= body_budget {
            let mut line = String::with_capacity(line_total_len);
            line.push('[');
            line.push_str(&msg.role);
            line.push_str("] ");
            line.push_str(&msg.content);
            line.push('\n');
            used_bytes += line.len();
            selected_rev.push(line);
        } else {
            // 最新 1 件だけで上限を超える場合でも UTF-8 境界で安全に切り詰めて最新履歴を残す。
            if selected_rev.is_empty() && body_budget > line_prefix_len + 1 {
                let avail_content_bytes = body_budget - line_prefix_len - 1;
                let mut end = avail_content_bytes.min(msg.content.len());
                while end > 0 && !msg.content.is_char_boundary(end) {
                    end -= 1;
                }
                if end > 0 {
                    let mut line = String::with_capacity(line_prefix_len + end + 1);
                    line.push('[');
                    line.push_str(&msg.role);
                    line.push_str("] ");
                    line.push_str(&msg.content[..end]);
                    line.push('\n');
                    used_bytes += line.len();
                    selected_rev.push(line);
                }
            }
            break;
        }
    }

    if selected_rev.is_empty() {
        return None;
    }

    let mut block = String::with_capacity(wrapper_bytes + used_bytes);
    block.push_str(PREFIX);
    for line in selected_rev.into_iter().rev() {
        block.push_str(&line);
    }
    block.push_str(SUFFIX);
    debug_assert!(block.len() <= max_bytes);
    Some(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_msg(id: i64, role: &str, content: &str) -> SessionMessageEntry {
        SessionMessageEntry {
            message_id: id,
            session_id: "ses_parent".to_owned(),
            turn_id: format!("turn_{id}"),
            role: role.to_owned(),
            content: content.to_owned(),
            seq_id: id as u64,
            created_at_ms: 1_700_000_000_000 + id as u64,
        }
    }

    #[test]
    fn fork_handover_blockはラッパーと行プレフィックス込みで32kib以下に厳密収束する() {
        let messages: Vec<SessionMessageEntry> = (1..=400)
            .map(|i| sample_msg(i, "assistant", &"あ".repeat(60)))
            .collect();
        let block = build_fork_handover_block(&messages, FORK_HANDOVER_CONTEXT_MAX_BYTES)
            .expect("handover block should be produced");
        assert!(block.len() <= FORK_HANDOVER_CONTEXT_MAX_BYTES);
        assert!(block.starts_with("<prior_conversation_context>\n"));
        assert!(block.ends_with("</prior_conversation_context>\n\n"));

        // 単一メッセージが 32 KiB を超える場合でも UTF-8 境界で切り詰めて厳密上限内に収める
        let huge = vec![sample_msg(1, "user", &"漢".repeat(15_000))];
        let block_huge = build_fork_handover_block(&huge, FORK_HANDOVER_CONTEXT_MAX_BYTES)
            .expect("huge single message should still produce truncated block");
        assert!(block_huge.len() <= FORK_HANDOVER_CONTEXT_MAX_BYTES);
    }

    #[tokio::test]
    async fn attention_create_taskと非ブロッキングagent_taskのresolveが409にならず成功する() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let drivers = DriverRegistry::with_builtin_and_extra(Vec::new());
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_1".to_owned(),
            name: "WS 1".to_owned(),
            root_path: "/repos/ws1".to_owned(),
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
            working_dir: "/repos/ws1".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_1".to_owned(),
            workspace_id: "ws_1".to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Session 1".to_owned(),
            status: SessionStatus::Idle,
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

        // 1. attention.create_task で非ブロッキング AgentTask を起票
        let created = orchestrator
            .create_attention_task(AttentionCreateTaskParams {
                session_id: "ses_1".to_owned(),
                title: "変更内容の確認".to_owned(),
                description: Some("テストが全て通過しました".to_owned()),
                options: None,
                turn_id: None,
            })
            .await
            .expect("create_attention_task should succeed");
        assert_eq!(created.kind, AttentionKind::AgentTask);
        assert_eq!(created.status, AttentionStatus::Pending);
        assert_eq!(
            created.payload_json.as_deref(),
            Some(r#"{"non_blocking":true}"#)
        );
        assert_eq!(created.options.len(), 1);
        assert_eq!(created.options[0].option_id, "acknowledge");
        assert_eq!(created.options[0].label, "Acknowledge");

        // 2. ターン終了時の expire_session_attentions を跨いでも Pending のまま残存する
        orchestrator
            .expire_session_attentions("ses_1", "turn finished")
            .await;
        let still_pending = storage
            .get_attention_item(&created.attention_id)
            .await
            .expect("get attention")
            .expect("attention exists");
        assert_eq!(still_pending.status, AttentionStatus::Pending);

        // 3. 待機中ライブセッションが無い状態でも TextResponse で 409 Conflict にならず解決でき、二重解決は 409 Conflict
        let resolved = orchestrator
            .resolve_attention(
                &created.attention_id,
                AttentionDecision::TextResponse {
                    text: "確認しました".to_owned(),
                },
            )
            .await
            .expect("resolving non-blocking AgentTask must not return Conflict");
        assert_eq!(resolved.status, AttentionStatus::Resolved);
        assert_eq!(resolved.resolution_summary.as_deref(), Some("確認しました"));

        let dup_err = orchestrator
            .resolve_attention(
                &created.attention_id,
                AttentionDecision::TextResponse {
                    text: "再確認".to_owned(),
                },
            )
            .await
            .expect_err("duplicate resolve must fail with Conflict");
        assert_eq!(dup_err.code, ErrorCode::Conflict);

        // 4. 空タイトルおよび不正な選択肢は InvalidParams で拒否される
        let err = orchestrator
            .create_attention_task(AttentionCreateTaskParams {
                session_id: "ses_1".to_owned(),
                title: "   ".to_owned(),
                description: None,
                options: None,
                turn_id: None,
            })
            .await
            .expect_err("empty title must fail");
        assert_eq!(err.code, ErrorCode::InvalidParams);

        let invalid_option_cases = vec![
            vec![AttentionOption {
                option_id: "   ".to_owned(),
                label: "OK".to_owned(),
                description: None,
                tone: AttentionOptionTone::Neutral,
            }],
            vec![AttentionOption {
                option_id: "a".repeat(65),
                label: "OK".to_owned(),
                description: None,
                tone: AttentionOptionTone::Neutral,
            }],
            vec![
                AttentionOption {
                    option_id: "dup".to_owned(),
                    label: "First".to_owned(),
                    description: None,
                    tone: AttentionOptionTone::Neutral,
                },
                AttentionOption {
                    option_id: " dup ".to_owned(),
                    label: "Second".to_owned(),
                    description: None,
                    tone: AttentionOptionTone::Neutral,
                },
            ],
            vec![AttentionOption {
                option_id: "ok".to_owned(),
                label: "   ".to_owned(),
                description: None,
                tone: AttentionOptionTone::Neutral,
            }],
            vec![AttentionOption {
                option_id: "ok".to_owned(),
                label: "b".repeat(121),
                description: None,
                tone: AttentionOptionTone::Neutral,
            }],
            vec![AttentionOption {
                option_id: "ok".to_owned(),
                label: "OK".to_owned(),
                description: Some("c".repeat(501)),
                tone: AttentionOptionTone::Neutral,
            }],
        ];
        for opts in invalid_option_cases {
            let opt_err = orchestrator
                .create_attention_task(AttentionCreateTaskParams {
                    session_id: "ses_1".to_owned(),
                    title: "選択肢検証".to_owned(),
                    description: None,
                    options: Some(opts),
                    turn_id: None,
                })
                .await
                .expect_err("invalid option must fail");
            assert_eq!(opt_err.code, ErrorCode::InvalidParams);
        }

        storage.close().await;
    }

    struct ScriptedReplyDriver {
        replies: Arc<StdMutex<std::collections::VecDeque<String>>>,
        received_prompts: Arc<StdMutex<Vec<String>>>,
    }

    struct ScriptedReplySession {
        event_tx: nexum_core::driver::DriverEventSender,
        replies: Arc<StdMutex<std::collections::VecDeque<String>>>,
        received_prompts: Arc<StdMutex<Vec<String>>>,
    }

    impl LiveSession for ScriptedReplySession {
        fn external_session_id(&self) -> Option<String> {
            None
        }

        fn send_turn<'a>(
            &'a self,
            input: DriverTurnInput,
        ) -> nexum_core::driver::BoxFuture<'a, Result<(), DriverError>> {
            let tx = self.event_tx.clone();
            let replies = Arc::clone(&self.replies);
            let received = Arc::clone(&self.received_prompts);
            Box::pin(async move {
                received
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(input.prompt.clone());
                let reply = replies
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
                    .unwrap_or_else(|| "完了しました。".to_owned());
                let turn_id = input.turn_id.clone();
                tokio::spawn(async move {
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnStarted {
                            turn_id: turn_id.clone(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: turn_id.clone(),
                            delta: reply,
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id,
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                });
                Ok(())
            })
        }

        fn cancel_turn(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
            Box::pin(async { Ok(()) })
        }

        fn shutdown(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl nexum_core::driver::AgentDriver for ScriptedReplyDriver {
        fn driver_id(&self) -> &str {
            "scripted-test"
        }

        fn display_name(&self) -> &str {
            "Scripted Test Driver"
        }

        fn capabilities(&self) -> nexum_contracts::DriverCapabilities {
            nexum_contracts::DriverCapabilities {
                supports_streaming: true,
                supports_native_resume: false,
                supports_fork_session: false,
                supports_cancel: true,
                supports_remote_target: false,
                auth_layer: nexum_contracts::AuthLayer::Mock,
                supports_mid_turn_steer: false,
            }
        }

        fn check_availability(
            &self,
        ) -> nexum_core::driver::BoxFuture<'_, nexum_contracts::DriverAvailability> {
            Box::pin(async {
                nexum_contracts::DriverAvailability {
                    available: true,
                    resolved_command: None,
                    reason: None,
                }
            })
        }

        fn start_session<'a>(
            &'a self,
            _spec: SessionStartSpec,
            event_tx: nexum_core::driver::DriverEventSender,
        ) -> nexum_core::driver::BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
            let replies = Arc::clone(&self.replies);
            let received = Arc::clone(&self.received_prompts);
            Box::pin(async move {
                Ok(Arc::new(ScriptedReplySession {
                    event_tx,
                    replies,
                    received_prompts: received,
                }) as Arc<dyn LiveSession>)
            })
        }
    }

    async fn wait_until_idle(storage: &SqliteStorage, session_id: &str) {
        for _ in 0..100 {
            if let Ok(Some(s)) = storage.get_session(session_id).await
                && s.status == SessionStatus::Idle
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("session {session_id} did not become idle in time");
    }

    // Idle の保存後に確認依頼が作られるため、一覧への反映まで待つ。
    async fn wait_for_pending_requests(
        storage: &SqliteStorage,
        session_id: &str,
        count: usize,
    ) -> Vec<AttentionItem> {
        for _ in 0..100 {
            let items = storage
                .list_attention_items(None, Some(session_id), Some(AttentionStatus::Pending), 10)
                .await
                .expect("list pending requests");
            if items.len() >= count {
                return items;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("確認依頼が一覧に反映されませんでした: {session_id}");
    }

    #[tokio::test]
    async fn assistant_request_auto_created_and_resolved_via_text_ack_and_chat() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let replies = Arc::new(StdMutex::new(std::collections::VecDeque::from([
            "準備完了です。以下のコマンドを実行してください。\n```bash\n./gradlew runClient\n```"
                .to_owned(),
            "修正を反映しました。実機確認をお願いします。".to_owned(),
            "方式 A と方式 B のどちらにしますか？".to_owned(),
            "完了しました。他にあればお知らせください。".to_owned(),
            "どちらにしますか？\n- 方式甲：短期\n- 方式乙：長期".to_owned(),
            "完了しました。".to_owned(),
        ])));
        let received_prompts = Arc::new(StdMutex::new(Vec::<String>::new()));
        let driver = Arc::new(ScriptedReplyDriver {
            replies,
            received_prompts: Arc::clone(&received_prompts),
        });
        let drivers = DriverRegistry::with_builtin_and_extra(vec![driver]);
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_req".to_owned(),
            name: "WS Req".to_owned(),
            root_path: "/repos/ws-req".to_owned(),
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
            working_dir: "/repos/ws-req".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_req".to_owned(),
            workspace_id: "ws_req".to_owned(),
            driver_id: "scripted-test".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Req Session".to_owned(),
            status: SessionStatus::Idle,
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

        // 1. ターン 1: コマンド実行依頼が自動起票される
        orchestrator
            .send_turn("ses_req", "起動準備をして".to_owned())
            .await
            .expect("send turn 1");
        wait_until_idle(&storage, "ses_req").await;

        let pending_1 = wait_for_pending_requests(&storage, "ses_req", 1).await;
        assert_eq!(pending_1.len(), 1);
        let att_1 = &pending_1[0];
        assert_eq!(att_1.kind, AttentionKind::AgentTask);
        assert!(att_1.title.starts_with("コマンド実行依頼: "));
        assert!(att_1.title.contains("./gradlew runClient"));
        assert_eq!(att_1.options.len(), 1);
        assert_eq!(att_1.options[0].option_id, "acknowledge");
        let payload_1: serde_json::Value =
            serde_json::from_str(att_1.payload_json.as_deref().expect("payload")).expect("json");
        assert_eq!(payload_1["non_blocking"], true);
        assert_eq!(payload_1["reply_as_turn"], true);
        assert_eq!(payload_1["source"], "assistant_response");
        assert_eq!(payload_1["category"], "command");

        // 2. Inbox から TextResponse 返信 → 次ターン自動送信（ターン 2）され Resolved になる
        let resolved_1 = orchestrator
            .resolve_attention(
                &att_1.attention_id,
                AttentionDecision::TextResponse {
                    text: "実行しました".to_owned(),
                },
            )
            .await
            .expect("resolve via TextResponse");
        assert_eq!(resolved_1.status, AttentionStatus::Resolved);
        wait_until_idle(&storage, "ses_req").await;

        {
            let prompts = received_prompts.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(prompts.len(), 2);
            assert_eq!(prompts[1], "実行しました");
        }

        // ターン 2 の実機確認依頼が自動起票されている
        let pending_2 = wait_for_pending_requests(&storage, "ses_req", 1).await;
        assert_eq!(pending_2.len(), 1);
        let att_2 = &pending_2[0];
        assert!(att_2.title.starts_with("動作確認依頼: "));

        // 3. 「確認済み」（SelectOption("acknowledge")）押下 → 次ターン送信せず即座に Resolved
        let resolved_2 = orchestrator
            .resolve_attention(
                &att_2.attention_id,
                AttentionDecision::SelectOption {
                    option_id: "acknowledge".to_owned(),
                },
            )
            .await
            .expect("resolve via acknowledge");
        assert_eq!(resolved_2.status, AttentionStatus::Resolved);
        assert_eq!(
            received_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            2,
            "acknowledge must NOT send a new turn"
        );

        // 4. ターン 3: 質問が自動起票され、チャットからの直接送信で自動 Resolved になる
        orchestrator
            .send_turn("ses_req", "次の方針を教えて".to_owned())
            .await
            .expect("send turn 3");
        wait_until_idle(&storage, "ses_req").await;

        let pending_3 = wait_for_pending_requests(&storage, "ses_req", 1).await;
        assert_eq!(pending_3.len(), 1);
        let att_3 = &pending_3[0];
        assert!(att_3.title.starts_with("確認・質問: "));

        // チャット欄から直接返信（ターン 4: 定型クロージングのみの応答が返る）
        orchestrator
            .send_turn("ses_req", "方式 A でお願いします".to_owned())
            .await
            .expect("send turn 4");
        wait_until_idle(&storage, "ses_req").await;

        let att_3_after = storage
            .get_attention_item(&att_3.attention_id)
            .await
            .expect("get att_3")
            .expect("att_3 exists");
        assert_eq!(att_3_after.status, AttentionStatus::Resolved);
        assert_eq!(
            att_3_after.resolution_summary.as_deref(),
            Some("answered in session chat")
        );

        // ターン 4 は定型クロージングのみなので新規起票されない
        let pending_4 = storage
            .list_attention_items(None, Some("ses_req"), Some(AttentionStatus::Pending), 10)
            .await
            .expect("list pending 4");
        assert!(pending_4.is_empty());

        orchestrator
            .send_turn("ses_req", "候補を教えて".to_owned())
            .await
            .unwrap();
        wait_until_idle(&storage, "ses_req").await;
        let pending = wait_for_pending_requests(&storage, "ses_req", 1).await;
        assert_eq!(pending[0].options[1].description.as_deref(), Some("長期"));
        let resolved = orchestrator
            .resolve_attention(
                &pending[0].attention_id,
                AttentionDecision::SelectOption {
                    option_id: "opt_1".to_owned(),
                },
            )
            .await
            .unwrap();
        assert_eq!(resolved.status, AttentionStatus::Resolved);
        wait_until_idle(&storage, "ses_req").await;
        assert_eq!(received_prompts.lock().unwrap().last().unwrap(), "方式乙");

        orchestrator.shutdown_all().await;
        storage.close().await;
    }

    #[tokio::test]
    async fn assistant_request_approve_deny_no_turn_and_manual_task_preserved_on_chat() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let replies = Arc::new(StdMutex::new(std::collections::VecDeque::from([
            "修正しました。実機確認をお願いします。".to_owned(),
            "方式 A と方式 B のどちらにしますか？".to_owned(),
            "完了しました。他にあればお知らせください。".to_owned(),
        ])));
        let received_prompts = Arc::new(StdMutex::new(Vec::<String>::new()));
        let driver = Arc::new(ScriptedReplyDriver {
            replies,
            received_prompts: Arc::clone(&received_prompts),
        });
        let drivers = DriverRegistry::with_builtin_and_extra(vec![driver]);
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_reg".to_owned(),
            name: "WS Reg".to_owned(),
            root_path: "/repos/ws-reg".to_owned(),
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
            working_dir: "/repos/ws-reg".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_reg".to_owned(),
            workspace_id: "ws_reg".to_owned(),
            driver_id: "scripted-test".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Reg Session".to_owned(),
            status: SessionStatus::Idle,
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

        // 手動 attention.create_task（reply_as_turn なし）を起票
        let manual_task = orchestrator
            .create_attention_task(AttentionCreateTaskParams {
                session_id: "ses_reg".to_owned(),
                title: "手動確認タスク".to_owned(),
                description: Some("チャット返信で消えないこと".to_owned()),
                options: None,
                turn_id: None,
            })
            .await
            .expect("create manual task");

        // 1. ターン 1 で自動起票された AgentTask に Approve を送っても次ターンは送信されず Resolved になる
        orchestrator
            .send_turn("ses_reg", "確認して".to_owned())
            .await
            .expect("send turn 1");
        wait_until_idle(&storage, "ses_reg").await;

        let auto_1 = wait_for_pending_requests(&storage, "ses_reg", 2)
            .await
            .into_iter()
            .find(|i| i.attention_id != manual_task.attention_id)
            .expect("auto attention 1 should exist");
        let res_approve = orchestrator
            .resolve_attention(&auto_1.attention_id, AttentionDecision::Approve)
            .await
            .expect("Approve should succeed");
        assert_eq!(res_approve.status, AttentionStatus::Resolved);
        assert_eq!(
            received_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1,
            "Approve on assistant_response AgentTask must NOT send a new turn"
        );

        // 2. ターン 2 で自動起票された AgentTask に Deny を送っても次ターンは送信されず Resolved になる
        orchestrator
            .send_turn("ses_reg", "次を確認".to_owned())
            .await
            .expect("send turn 2");
        wait_until_idle(&storage, "ses_reg").await;

        let auto_2 = wait_for_pending_requests(&storage, "ses_reg", 2)
            .await
            .into_iter()
            .find(|i| i.attention_id != manual_task.attention_id)
            .expect("auto attention 2 should exist");
        let res_deny = orchestrator
            .resolve_attention(
                &auto_2.attention_id,
                AttentionDecision::Deny {
                    reason: Some("不要".to_owned()),
                },
            )
            .await
            .expect("Deny should succeed");
        assert_eq!(res_deny.status, AttentionStatus::Resolved);
        assert_eq!(
            received_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            2,
            "Deny on assistant_response AgentTask must NOT send a new turn"
        );

        // 3. チャット直接返信（ターン 3）後も、手動 attention.create_task は Pending のまま保護される
        orchestrator
            .send_turn("ses_reg", "チャットから直接返信".to_owned())
            .await
            .expect("send turn 3");
        wait_until_idle(&storage, "ses_reg").await;

        let manual_after = storage
            .get_attention_item(&manual_task.attention_id)
            .await
            .expect("get manual task")
            .expect("manual task exists");
        assert_eq!(
            manual_after.status,
            AttentionStatus::Pending,
            "manual create_attention_task must NOT be auto-resolved by chat send_turn"
        );

        orchestrator.shutdown_all().await;
        storage.close().await;
    }

    #[tokio::test]
    async fn assistant_request_suppressed_for_subagent_workflow_and_existing_attention() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let attention_locks: KeyedLockMap = Arc::new(Mutex::new(HashMap::new()));

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_sup".to_owned(),
            name: "WS Sup".to_owned(),
            root_path: "/repos/ws-sup".to_owned(),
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
            working_dir: "/repos/ws-sup".to_owned(),
        };
        let make_session =
            |id: &str, parent: Option<&str>, workflow_run: Option<&str>| SessionSummary {
                session_id: id.to_owned(),
                workspace_id: "ws_sup".to_owned(),
                driver_id: "mock".to_owned(),
                external_session_id: None,
                parent_session_id: parent.map(str::to_owned),
                title: id.to_owned(),
                status: SessionStatus::Idle,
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
                workflow_run_id: workflow_run.map(str::to_owned),
                workflow_stage_id: None,
                last_error: None,
                created_at_ms: 1,
                updated_at_ms: 1,
            };

        let parent = make_session("ses_parent", None, None);
        let child = make_session("ses_child", Some("ses_parent"), None);
        let wf = make_session("ses_wf", None, Some("wfr_1"));
        let top = make_session("ses_top", None, None);
        storage
            .create_session(&parent, &target, None, None)
            .await
            .expect("create parent");
        storage
            .create_session(&child, &target, Some("ses_parent"), None)
            .await
            .expect("create child");
        storage
            .create_session(&wf, &target, None, None)
            .await
            .expect("create wf");
        storage
            .create_session(&top, &target, None, None)
            .await
            .expect("create top");

        let request_text = "修正しました。実機確認をお願いします。";

        // 子サブエージェントは起票されない
        maybe_create_assistant_request_attention(
            &storage,
            &events,
            &attention_locks,
            "ses_child",
            "turn_1",
            request_text,
        )
        .await;
        assert!(
            storage
                .list_attention_items(None, Some("ses_child"), Some(AttentionStatus::Pending), 10)
                .await
                .expect("list child")
                .is_empty()
        );

        // ワークフロー実行セッションは起票されない
        maybe_create_assistant_request_attention(
            &storage,
            &events,
            &attention_locks,
            "ses_wf",
            "turn_1",
            request_text,
        )
        .await;
        assert!(
            storage
                .list_attention_items(None, Some("ses_wf"), Some(AttentionStatus::Pending), 10)
                .await
                .expect("list wf")
                .is_empty()
        );

        // トップレベルセッションで構造化 ClarificationQuestion が既にある場合は起票されない
        let structured = AttentionItem {
            attention_id: "att_structured".to_owned(),
            workspace_id: "ws_sup".to_owned(),
            session_id: "ses_top".to_owned(),
            turn_id: Some("turn_prev".to_owned()),
            kind: AttentionKind::ClarificationQuestion,
            status: AttentionStatus::Pending,
            title: "構造化質問".to_owned(),
            description: None,
            payload_json: Some(r#"{"reply_as_turn":true}"#.to_owned()),
            options: Vec::new(),
            blocked_downstream_count: 0,
            resolution_summary: None,
            created_at_ms: 10,
            resolved_at_ms: None,
        };
        storage
            .create_attention_item(&structured)
            .await
            .expect("create structured");

        maybe_create_assistant_request_attention(
            &storage,
            &events,
            &attention_locks,
            "ses_top",
            "turn_2",
            request_text,
        )
        .await;
        let top_items = storage
            .list_attention_items(None, Some("ses_top"), Some(AttentionStatus::Pending), 10)
            .await
            .expect("list top");
        assert_eq!(top_items.len(), 1);
        assert_eq!(top_items[0].attention_id, "att_structured");

        // 構造化質問を解決後、同一 turn_id の重複起票が抑止されることも確認
        storage
            .resolve_attention_item("att_structured", AttentionStatus::Resolved, Some("ok"), 20)
            .await
            .expect("resolve structured");
        maybe_create_assistant_request_attention(
            &storage,
            &events,
            &attention_locks,
            "ses_top",
            "turn_3",
            request_text,
        )
        .await;
        maybe_create_assistant_request_attention(
            &storage,
            &events,
            &attention_locks,
            "ses_top",
            "turn_3",
            request_text,
        )
        .await;
        let top_after = storage
            .list_attention_items(None, Some("ses_top"), Some(AttentionStatus::Pending), 10)
            .await
            .expect("list top after");
        assert_eq!(top_after.len(), 1);

        storage.close().await;
    }

    #[tokio::test]
    async fn r1_event_busのturn完了永続化失敗時はturn_in_progressを解放しない() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_r1".to_owned(),
            name: "WS R1".to_owned(),
            root_path: "/repos/ws-r1".to_owned(),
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
            working_dir: "/repos/ws-r1".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_r1".to_owned(),
            workspace_id: "ws_r1".to_owned(),
            driver_id: "mock".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "R1".to_owned(),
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
            .bind_session_worker("ses_r1", Some("wrk_real"), 10)
            .await
            .expect("bind worker");

        let flag = AtomicBool::new(true);
        // ワーカー ID 不一致で DB コミット失敗 -> turn_in_progress は true のまま維持される
        let err = events
            .finalize_worker_turn_and_publish(
                "ses_r1",
                "wrk_wrong",
                1,
                100,
                NormalizedAgentEvent::TurnFinished {
                    turn_id: "turn_1".to_owned(),
                    stop_reason: TurnStopReason::Completed,
                },
                Some("turn_1"),
                Some((SessionStatus::Idle, None)),
                None,
                true,
                Some(&flag),
            )
            .await
            .expect_err("mismatched worker must fail");
        assert!(matches!(err, StorageError::Conflict(_)));
        assert!(
            flag.load(Ordering::Acquire),
            "turn_in_progress must remain true on worker DB commit failure"
        );

        // インプロセス経路でも DB コミット失敗（存在しない session_id の FK 違反）で解放しない
        let inproc_err = events
            .finalize_turn_and_publish(
                "ses_missing",
                NormalizedAgentEvent::TurnFinished {
                    turn_id: "turn_1".to_owned(),
                    stop_reason: TurnStopReason::Completed,
                },
                Some("turn_1"),
                Some((SessionStatus::Idle, None)),
                None,
                true,
                Some(&flag),
            )
            .await
            .expect_err("missing session must fail");
        let _ = inproc_err;
        assert!(
            flag.load(Ordering::Acquire),
            "turn_in_progress must remain true on in-process DB commit failure"
        );

        storage.close().await;
    }

    #[tokio::test]
    async fn r2_旧ターンの遅延turn_finished到着で進行中ターン状態とattentionが破壊されない() {
        struct StaleTurnTestLive {
            tx: mpsc::Sender<NormalizedAgentEvent>,
        }
        impl LiveSession for StaleTurnTestLive {
            fn external_session_id(&self) -> Option<String> {
                None
            }
            fn send_turn(
                &self,
                input: DriverTurnInput,
            ) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                let tx = self.tx.clone();
                Box::pin(async move {
                    // 進行中ターン (input.turn_id) の Pending Attention を起票した上で、
                    // 旧ターン (turn_old) の遅延 TextDelta と TurnFinished を送出する。
                    let _ = tx
                        .send(NormalizedAgentEvent::AttentionRequired {
                            turn_id: input.turn_id.clone(),
                            attention_id: "att_current_turn".to_owned(),
                            reason: "approval needed".to_owned(),
                            kind: Some(AttentionKind::ToolApproval),
                            title: Some("Current Turn Approval".to_owned()),
                            description: None,
                            payload_json: None,
                            options: Vec::new(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: "turn_old".to_owned(),
                            delta: "stale turn output text".to_owned(),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: "turn_old".to_owned(),
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                    Ok(())
                })
            }
            fn cancel_turn(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
            fn shutdown(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct StaleTurnTestDriver;
        impl nexum_core::driver::AgentDriver for StaleTurnTestDriver {
            fn driver_id(&self) -> &str {
                "stale-turn-test"
            }
            fn display_name(&self) -> &str {
                "Stale Turn Test"
            }
            fn capabilities(&self) -> nexum_contracts::DriverCapabilities {
                nexum_contracts::DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: nexum_contracts::AuthLayer::Mock,
                    supports_mid_turn_steer: false,
                }
            }
            fn check_availability(
                &self,
            ) -> nexum_core::driver::BoxFuture<'_, nexum_contracts::DriverAvailability>
            {
                Box::pin(async {
                    nexum_contracts::DriverAvailability {
                        available: true,
                        resolved_command: Some("builtin:stale-turn-test".to_owned()),
                        reason: None,
                    }
                })
            }
            fn start_session(
                &self,
                _spec: SessionStartSpec,
                event_tx: mpsc::Sender<NormalizedAgentEvent>,
            ) -> nexum_core::driver::BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>>
            {
                Box::pin(async move {
                    Ok(Arc::new(StaleTurnTestLive { tx: event_tx }) as Arc<dyn LiveSession>)
                })
            }
        }

        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let drivers = DriverRegistry::with_builtin_and_extra(vec![Arc::new(StaleTurnTestDriver)]);
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_r2".to_owned(),
            name: "WS R2".to_owned(),
            root_path: "/repos/ws-r2".to_owned(),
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
            working_dir: "/repos/ws-r2".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_r2".to_owned(),
            workspace_id: "ws_r2".to_owned(),
            driver_id: "stale-turn-test".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "R2".to_owned(),
            status: SessionStatus::Idle,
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

        let sent = orchestrator
            .send_turn("ses_r2", "current prompt".to_owned())
            .await
            .expect("send turn");

        // 旧ターンの TurnFinished が DB へ記録されるまで待機
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let (evs, _) = storage
                .list_session_events("ses_r2", None, 50)
                .await
                .expect("list events");
            if evs.iter().any(|e| {
                matches!(
                    &e.event,
                    NormalizedAgentEvent::TurnFinished { turn_id, .. } if turn_id == "turn_old"
                )
            }) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 進行中ターンは Running・active_turn_id=sent.turn_id・turn_in_progress=true のまま維持される
        let current = storage
            .get_session("ses_r2")
            .await
            .expect("get session")
            .expect("exists");
        assert_eq!(current.status, SessionStatus::Running);
        assert!(orchestrator.is_session_running("ses_r2").await);
        assert_eq!(
            storage
                .get_session_worker_cursor("ses_r2")
                .await
                .expect("cursor")
                .and_then(|(_, _, tid)| tid),
            Some(sent.turn_id.clone())
        );

        // 進行中ターンの Pending Attention も失効していないこと
        let att = storage
            .get_attention_item("att_current_turn")
            .await
            .expect("get attention")
            .expect("exists");
        assert_eq!(att.status, AttentionStatus::Pending);

        // 旧ターンの FTS は記録されていること
        assert!(
            storage
                .has_assistant_message_for_turn("ses_r2", "turn_old")
                .await
                .expect("stale FTS saved")
        );

        orchestrator.shutdown_all().await;
        storage.close().await;
    }

    #[tokio::test]
    async fn r4_実行中競合でセッション非破壊conflictおよび即時完了ドライバでデッドロックしない() {
        struct R4Live {
            tx: mpsc::Sender<NormalizedAgentEvent>,
            fail_busy_once: Arc<AtomicBool>,
            immediate_finish: Arc<AtomicBool>,
            shutdown_count: Arc<AtomicU64>,
        }
        impl LiveSession for R4Live {
            fn external_session_id(&self) -> Option<String> {
                None
            }
            fn send_turn(
                &self,
                input: DriverTurnInput,
            ) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                let tx = self.tx.clone();
                let fail_busy_once = Arc::clone(&self.fail_busy_once);
                let immediate_finish = Arc::clone(&self.immediate_finish);
                Box::pin(async move {
                    if fail_busy_once.swap(false, Ordering::AcqRel) {
                        return Err(DriverError::InvalidState(
                            "turn already in progress".to_owned(),
                        ));
                    }
                    if immediate_finish.load(Ordering::Acquire) {
                        let _ = tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id: input.turn_id,
                                stop_reason: TurnStopReason::Completed,
                            })
                            .await;
                    }
                    Ok(())
                })
            }
            fn cancel_turn(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
            fn shutdown(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                let sc = Arc::clone(&self.shutdown_count);
                Box::pin(async move {
                    sc.fetch_add(1, Ordering::AcqRel);
                    Ok(())
                })
            }
        }
        struct R4Driver {
            fail_busy_once: Arc<AtomicBool>,
            immediate_finish: Arc<AtomicBool>,
            start_count: Arc<AtomicU64>,
            shutdown_count: Arc<AtomicU64>,
        }
        impl nexum_core::driver::AgentDriver for R4Driver {
            fn driver_id(&self) -> &str {
                "r4-test"
            }
            fn display_name(&self) -> &str {
                "R4 Test"
            }
            fn capabilities(&self) -> nexum_contracts::DriverCapabilities {
                nexum_contracts::DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: nexum_contracts::AuthLayer::Mock,
                    supports_mid_turn_steer: false,
                }
            }
            fn check_availability(
                &self,
            ) -> nexum_core::driver::BoxFuture<'_, nexum_contracts::DriverAvailability>
            {
                Box::pin(async {
                    nexum_contracts::DriverAvailability {
                        available: true,
                        resolved_command: Some("builtin:r4-test".to_owned()),
                        reason: None,
                    }
                })
            }
            fn start_session(
                &self,
                _spec: SessionStartSpec,
                event_tx: mpsc::Sender<NormalizedAgentEvent>,
            ) -> nexum_core::driver::BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>>
            {
                let start_count = Arc::clone(&self.start_count);
                let fail_busy_once = Arc::clone(&self.fail_busy_once);
                let immediate_finish = Arc::clone(&self.immediate_finish);
                let shutdown_count = Arc::clone(&self.shutdown_count);
                Box::pin(async move {
                    start_count.fetch_add(1, Ordering::AcqRel);
                    Ok(Arc::new(R4Live {
                        tx: event_tx,
                        fail_busy_once,
                        immediate_finish,
                        shutdown_count,
                    }) as Arc<dyn LiveSession>)
                })
            }
        }

        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let fail_busy_once = Arc::new(AtomicBool::new(true));
        let immediate_finish = Arc::new(AtomicBool::new(true));
        let start_count = Arc::new(AtomicU64::new(0));
        let shutdown_count = Arc::new(AtomicU64::new(0));
        let driver = Arc::new(R4Driver {
            fail_busy_once: Arc::clone(&fail_busy_once),
            immediate_finish: Arc::clone(&immediate_finish),
            start_count: Arc::clone(&start_count),
            shutdown_count: Arc::clone(&shutdown_count),
        });
        let drivers = DriverRegistry::with_builtin_and_extra(vec![driver]);
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_r4".to_owned(),
            name: "WS R4".to_owned(),
            root_path: "/repos/ws-r4".to_owned(),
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
            working_dir: "/repos/ws-r4".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_r4".to_owned(),
            workspace_id: "ws_r4".to_owned(),
            driver_id: "r4-test".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "R4".to_owned(),
            status: SessionStatus::Idle,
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

        // 1. 実行中競合 (InvalidState) -> 非破壊 Conflict、Error 遷移なし、UserMessage ゴミなし
        let conflict_err = orchestrator
            .send_turn("ses_r4", "busy prompt".to_owned())
            .await
            .expect_err("must return conflict");
        assert_eq!(conflict_err.code, ErrorCode::Conflict);
        assert_eq!(shutdown_count.load(Ordering::Acquire), 0);
        assert_eq!(
            storage
                .get_session("ses_r4")
                .await
                .expect("get session")
                .expect("exists")
                .status,
            SessionStatus::Idle
        );
        let (evs_after_conflict, _) = storage
            .list_session_events("ses_r4", None, 20)
            .await
            .expect("list events");
        assert!(
            evs_after_conflict.is_empty(),
            "rejected send_turn must not persist UserMessage"
        );

        // 2. 続く send_turn: 既存ランタイムを再利用（start_count == 1）かつ即時 TurnFinished でも
        //    デッドロックせず Idle へ収束し、UserMessage.seq_id < TurnFinished.seq_id を厳密維持する
        let ok = tokio::time::timeout(
            Duration::from_secs(3),
            orchestrator.send_turn("ses_r4", "second prompt".to_owned()),
        )
        .await
        .expect("send_turn must not deadlock")
        .expect("second turn succeeds");
        assert_eq!(
            start_count.load(Ordering::Acquire),
            1,
            "existing session must be reused without restart after non-destructive Conflict"
        );
        wait_until_idle(&storage, "ses_r4").await;

        let (evs_after_ok, _) = storage
            .list_session_events("ses_r4", None, 20)
            .await
            .expect("list events after ok");
        let user_seq = evs_after_ok
            .iter()
            .find(|e| {
                matches!(
                    &e.event,
                    NormalizedAgentEvent::UserMessage { turn_id, .. } if *turn_id == ok.turn_id
                )
            })
            .expect("UserMessage must exist")
            .seq_id;
        let finish_seq = evs_after_ok
            .iter()
            .find(|e| {
                matches!(
                    &e.event,
                    NormalizedAgentEvent::TurnFinished { turn_id, .. } if *turn_id == ok.turn_id
                )
            })
            .expect("TurnFinished must exist")
            .seq_id;
        assert!(
            user_seq < finish_seq,
            "UserMessage.seq_id ({user_seq}) must be strictly less than TurnFinished.seq_id ({finish_seq})"
        );

        orchestrator.shutdown_all().await;
        storage.close().await;
    }

    #[tokio::test]
    async fn r2_r4_send_turn実行中の旧ターン遅延turn_finishedでturn_in_progressが解除されない() {
        struct PendingSendRaceLive {
            tx: mpsc::Sender<NormalizedAgentEvent>,
        }
        impl LiveSession for PendingSendRaceLive {
            fn external_session_id(&self) -> Option<String> {
                None
            }
            fn send_turn(
                &self,
                _input: DriverTurnInput,
            ) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                let tx = self.tx.clone();
                Box::pin(async move {
                    // live.send_turn() 実行中（active_turn_id 設定前・pending_send_turn_id 設定中）に
                    // 旧ターン T1 の遅延 TurnFinished が到着するレースを再現する。
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: "turn_stale_during_send".to_owned(),
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    Ok(())
                })
            }
            fn cancel_turn(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
            fn shutdown(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct PendingSendRaceDriver;
        impl nexum_core::driver::AgentDriver for PendingSendRaceDriver {
            fn driver_id(&self) -> &str {
                "pending-send-race"
            }
            fn display_name(&self) -> &str {
                "Pending Send Race"
            }
            fn capabilities(&self) -> nexum_contracts::DriverCapabilities {
                nexum_contracts::DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: nexum_contracts::AuthLayer::Mock,
                    supports_mid_turn_steer: false,
                }
            }
            fn check_availability(
                &self,
            ) -> nexum_core::driver::BoxFuture<'_, nexum_contracts::DriverAvailability>
            {
                Box::pin(async {
                    nexum_contracts::DriverAvailability {
                        available: true,
                        resolved_command: Some("builtin:pending-send-race".to_owned()),
                        reason: None,
                    }
                })
            }
            fn start_session(
                &self,
                _spec: SessionStartSpec,
                event_tx: mpsc::Sender<NormalizedAgentEvent>,
            ) -> nexum_core::driver::BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>>
            {
                Box::pin(async move {
                    Ok(Arc::new(PendingSendRaceLive { tx: event_tx }) as Arc<dyn LiveSession>)
                })
            }
        }

        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let drivers = DriverRegistry::with_builtin_and_extra(vec![Arc::new(PendingSendRaceDriver)]);
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_race".to_owned(),
            name: "WS Race".to_owned(),
            root_path: "/repos/ws-race".to_owned(),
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
            working_dir: "/repos/ws-race".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_race".to_owned(),
            workspace_id: "ws_race".to_owned(),
            driver_id: "pending-send-race".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "Race".to_owned(),
            status: SessionStatus::Idle,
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

        let sent = orchestrator
            .send_turn("ses_race", "new turn during stale finish".to_owned())
            .await
            .expect("send turn");
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert!(
            orchestrator.is_session_running("ses_race").await,
            "turn_in_progress must remain true despite stale TurnFinished during live.send_turn"
        );
        let current = storage
            .get_session("ses_race")
            .await
            .expect("get session")
            .expect("exists");
        assert_eq!(current.status, SessionStatus::Running);
        assert_eq!(
            storage
                .get_session_worker_cursor("ses_race")
                .await
                .expect("cursor")
                .and_then(|(_, _, tid)| tid),
            Some(sent.turn_id)
        );

        orchestrator.shutdown_all().await;
        storage.close().await;
    }

    #[tokio::test]
    async fn r8_reasoning_effort伝達と実行中更新および既定リセット時のランタイム再作成が動作する() {
        struct R8Live {
            tx: mpsc::Sender<NormalizedAgentEvent>,
            recorded_turn_efforts: Arc<StdMutex<Vec<Option<String>>>>,
            recorded_steer_efforts: Arc<StdMutex<Vec<Option<String>>>>,
            auto_finish: Arc<AtomicBool>,
        }
        impl LiveSession for R8Live {
            fn external_session_id(&self) -> Option<String> {
                None
            }
            fn send_turn(
                &self,
                input: DriverTurnInput,
            ) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                let tx = self.tx.clone();
                let recorded = Arc::clone(&self.recorded_turn_efforts);
                let auto_finish = Arc::clone(&self.auto_finish);
                Box::pin(async move {
                    recorded
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(input.reasoning_effort);
                    if auto_finish.load(Ordering::Acquire) {
                        let _ = tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id: input.turn_id,
                                stop_reason: TurnStopReason::Completed,
                            })
                            .await;
                    }
                    Ok(())
                })
            }
            fn steer_turn(
                &self,
                input: DriverTurnInput,
            ) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                let tx = self.tx.clone();
                let recorded = Arc::clone(&self.recorded_steer_efforts);
                Box::pin(async move {
                    recorded
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(input.reasoning_effort);
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: input.turn_id,
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                    Ok(())
                })
            }
            fn cancel_turn(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
            fn shutdown(&self) -> nexum_core::driver::BoxFuture<'_, Result<(), DriverError>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct R8Driver {
            start_efforts: Arc<StdMutex<Vec<Option<String>>>>,
            turn_efforts: Arc<StdMutex<Vec<Option<String>>>>,
            steer_efforts: Arc<StdMutex<Vec<Option<String>>>>,
            auto_finish: Arc<AtomicBool>,
        }
        impl nexum_core::driver::AgentDriver for R8Driver {
            fn driver_id(&self) -> &str {
                "r8-test"
            }
            fn display_name(&self) -> &str {
                "R8 Test"
            }
            fn capabilities(&self) -> nexum_contracts::DriverCapabilities {
                nexum_contracts::DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: nexum_contracts::AuthLayer::Mock,
                    supports_mid_turn_steer: true,
                }
            }
            fn check_availability(
                &self,
            ) -> nexum_core::driver::BoxFuture<'_, nexum_contracts::DriverAvailability>
            {
                Box::pin(async {
                    nexum_contracts::DriverAvailability {
                        available: true,
                        resolved_command: Some("builtin:r8-test".to_owned()),
                        reason: None,
                    }
                })
            }
            fn start_session(
                &self,
                spec: SessionStartSpec,
                event_tx: mpsc::Sender<NormalizedAgentEvent>,
            ) -> nexum_core::driver::BoxFuture<'_, Result<Arc<dyn LiveSession>, DriverError>>
            {
                let start_efforts = Arc::clone(&self.start_efforts);
                let turn_efforts = Arc::clone(&self.turn_efforts);
                let steer_efforts = Arc::clone(&self.steer_efforts);
                let auto_finish = Arc::clone(&self.auto_finish);
                Box::pin(async move {
                    start_efforts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(spec.reasoning_effort);
                    Ok(Arc::new(R8Live {
                        tx: event_tx,
                        recorded_turn_efforts: turn_efforts,
                        recorded_steer_efforts: steer_efforts,
                        auto_finish,
                    }) as Arc<dyn LiveSession>)
                })
            }
        }

        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("open memory db");
        let events = EventBus::new(storage.clone(), 0);
        let start_efforts = Arc::new(StdMutex::new(Vec::new()));
        let turn_efforts = Arc::new(StdMutex::new(Vec::new()));
        let steer_efforts = Arc::new(StdMutex::new(Vec::new()));
        let auto_finish = Arc::new(AtomicBool::new(false));
        let driver = Arc::new(R8Driver {
            start_efforts: Arc::clone(&start_efforts),
            turn_efforts: Arc::clone(&turn_efforts),
            steer_efforts: Arc::clone(&steer_efforts),
            auto_finish: Arc::clone(&auto_finish),
        });
        let drivers = DriverRegistry::with_builtin_and_extra(vec![driver]);
        let orchestrator = SessionOrchestrator::new(storage.clone(), events, drivers);

        let ws = nexum_contracts::WorkspaceRecord {
            workspace_id: "ws_r8".to_owned(),
            name: "WS R8".to_owned(),
            root_path: "/repos/ws-r8".to_owned(),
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
            working_dir: "/repos/ws-r8".to_owned(),
        };
        let ses = SessionSummary {
            session_id: "ses_r8".to_owned(),
            workspace_id: "ws_r8".to_owned(),
            driver_id: "r8-test".to_owned(),
            external_session_id: None,
            parent_session_id: None,
            title: "R8".to_owned(),
            status: SessionStatus::Idle,
            target: target.clone(),
            worktree_path: None,
            model_override: None,
            reasoning_effort: Some("medium".to_owned()),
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

        // 1. ターン 1 送信 (medium) -> 実行中状態になる
        orchestrator
            .send_turn("ses_r8", "turn 1".to_owned())
            .await
            .expect("send turn 1");

        // 2. 実行中に reasoning_effort を high へ更新 -> Conflict にならず成功
        orchestrator
            .update_session_with_runtime_sync(&SessionUpdateParams {
                session_id: "ses_r8".to_owned(),
                title: None,
                driver_id: None,
                update_model: false,
                model_override: None,
                update_reasoning_effort: true,
                reasoning_effort: Some("high".to_owned()),
                update_permission_mode: None,
                permission_mode: None,
                clear_worktree_path: None,
                update_project: false,
                project_id: None,
            })
            .await
            .expect("updating reasoning_effort while running must not conflict");

        // 3. 実行中 steer_turn -> high が伝達され、ターン完了
        let steered = orchestrator
            .steer_turn("ses_r8", "steer with high".to_owned())
            .await
            .expect("steer turn");
        assert_eq!(steered.delivery, SessionSteerDelivery::Steered);
        wait_until_idle(&storage, "ses_r8").await;

        // 4. 同一値 (high) の再設定ではランタイム再起動されない
        orchestrator
            .update_session_with_runtime_sync(&SessionUpdateParams {
                session_id: "ses_r8".to_owned(),
                title: None,
                driver_id: None,
                update_model: false,
                model_override: None,
                update_reasoning_effort: true,
                reasoning_effort: Some("high".to_owned()),
                update_permission_mode: None,
                permission_mode: None,
                clear_worktree_path: None,
                update_project: false,
                project_id: None,
            })
            .await
            .expect("same reasoning_effort update");
        auto_finish.store(true, Ordering::Release);
        orchestrator
            .send_turn("ses_r8", "turn 2 same effort".to_owned())
            .await
            .expect("send turn 2");
        wait_until_idle(&storage, "ses_r8").await;
        assert_eq!(
            start_efforts.lock().unwrap().len(),
            1,
            "same reasoning_effort must not restart runtime"
        );

        // 5. アイドル中に Some("high") -> None リセット -> 即時破棄され次ターンで None 起動
        orchestrator
            .update_session_with_runtime_sync(&SessionUpdateParams {
                session_id: "ses_r8".to_owned(),
                title: None,
                driver_id: None,
                update_model: false,
                model_override: None,
                update_reasoning_effort: true,
                reasoning_effort: None,
                update_permission_mode: None,
                permission_mode: None,
                clear_worktree_path: None,
                update_project: false,
                project_id: None,
            })
            .await
            .expect("reset reasoning_effort to None while idle");
        orchestrator
            .send_turn("ses_r8", "turn 3 default effort".to_owned())
            .await
            .expect("send turn 3");
        wait_until_idle(&storage, "ses_r8").await;

        // 6. 実行中に Some("low") -> None リセット -> 次ターン開始前にランタイム再作成される
        orchestrator
            .update_session_with_runtime_sync(&SessionUpdateParams {
                session_id: "ses_r8".to_owned(),
                title: None,
                driver_id: None,
                update_model: false,
                model_override: None,
                update_reasoning_effort: true,
                reasoning_effort: Some("low".to_owned()),
                update_permission_mode: None,
                permission_mode: None,
                clear_worktree_path: None,
                update_project: false,
                project_id: None,
            })
            .await
            .expect("set low");
        auto_finish.store(false, Ordering::Release);
        orchestrator
            .send_turn("ses_r8", "turn 4 low running".to_owned())
            .await
            .expect("send turn 4");
        orchestrator
            .update_session_with_runtime_sync(&SessionUpdateParams {
                session_id: "ses_r8".to_owned(),
                title: None,
                driver_id: None,
                update_model: false,
                model_override: None,
                update_reasoning_effort: true,
                reasoning_effort: None,
                update_permission_mode: None,
                permission_mode: None,
                clear_worktree_path: None,
                update_project: false,
                project_id: None,
            })
            .await
            .expect("reset to None while running");
        let _ = orchestrator
            .steer_turn("ses_r8", "finish turn 4".to_owned())
            .await
            .expect("steer finish turn 4");
        wait_until_idle(&storage, "ses_r8").await;
        auto_finish.store(true, Ordering::Release);
        orchestrator
            .send_turn("ses_r8", "turn 5 recreated".to_owned())
            .await
            .expect("send turn 5");
        wait_until_idle(&storage, "ses_r8").await;

        assert_eq!(
            *start_efforts.lock().unwrap(),
            vec![Some("medium".to_owned()), None, None]
        );
        assert_eq!(
            *turn_efforts.lock().unwrap(),
            vec![
                Some("medium".to_owned()),
                Some("high".to_owned()),
                None,
                Some("low".to_owned()),
                None,
            ]
        );
        assert_eq!(
            *steer_efforts.lock().unwrap(),
            vec![Some("high".to_owned()), None]
        );

        orchestrator.shutdown_all().await;
        storage.close().await;
    }
}
