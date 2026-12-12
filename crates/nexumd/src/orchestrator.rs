//! セッションライフサイクルおよびバックグラウンド完走オーケストレータ。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use nexum_contracts::{
    DaemonEvent, DriverTurnInput, ErrorCode, ExecutionTarget, NormalizedAgentEvent,
    SessionSendTurnResult, SessionStatus, TurnStopReason,
};
use nexum_core::driver::{LiveSession, SessionStartSpec};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_storage::SqliteStorage;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::drivers::DriverRegistry;
use crate::events::EventBus;

const EVENT_CHANNEL_CAPACITY: usize = 256;
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const CONSUMER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_ASSISTANT_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MAX_ASSISTANT_BUFFER_ENTRIES: usize = 64;
const UNEXPECTED_TERMINATION_ERROR: &str = "agent session terminated unexpectedly";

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
    working_dir: String,
    worktree_path: Option<String>,
    live: Mutex<Option<Arc<dyn LiveSession>>>,
    turn_in_progress: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    consumer_handle: Mutex<Option<JoinHandle<()>>>,
}

/// WebSocket クライアント 0 本でも全セッションをバックグラウンドで完走・永続化するオーケストレータ。
#[derive(Clone)]
pub struct SessionOrchestrator {
    storage: SqliteStorage,
    events: EventBus,
    drivers: DriverRegistry,
    active_sessions: Arc<Mutex<HashMap<String, Arc<ActiveSessionEntry>>>>,
    session_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    pending_forks: Arc<Mutex<HashSet<String>>>,
}

impl SessionOrchestrator {
    /// 新しい `SessionOrchestrator` を生成する。
    pub fn new(storage: SqliteStorage, events: EventBus, drivers: DriverRegistry) -> Self {
        Self {
            storage,
            events,
            drivers,
            active_sessions: Arc::new(Mutex::new(HashMap::new())),
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            pending_forks: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    async fn session_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.session_locks.lock().await;
        if let Some(weak) = map.get(session_id)
            && let Some(lock) = weak.upgrade()
        {
            return lock;
        }
        if map.len() > 256 {
            map.retain(|_, v| v.strong_count() > 0);
        }
        let lock = Arc::new(Mutex::new(()));
        map.insert(session_id.to_owned(), Arc::downgrade(&lock));
        lock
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

    /// セッションへ新規ターンを送信する（未起動ならドライバーを起動しバックグラウンドコンシューマを開始）。
    pub async fn send_turn(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<SessionSendTurnResult, OrchestratorError> {
        if prompt.trim().is_empty() {
            return Err(OrchestratorError::new(
                ErrorCode::InvalidParams,
                "prompt must not be empty",
            ));
        }

        // 同一 session_id に対する起動・送信・停止のみを直列化し、異なるセッション同士は並列実行を維持する。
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

        let entry = self.ensure_live_session_locked(&session).await?;

        if entry
            .turn_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!("a turn is already running for session {session_id}"),
            ));
        }

        let live = {
            let guard = entry.live.lock().await;
            guard.clone()
        };
        let Some(live) = live else {
            entry.turn_in_progress.store(false, Ordering::Release);
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
            return Err(OrchestratorError::new(
                ErrorCode::Conflict,
                format!("session {session_id} is shutting down"),
            ));
        };

        let turn_id = new_id("turn");
        let user_env = match self
            .events
            .publish_agent_event(
                session_id,
                NormalizedAgentEvent::UserMessage {
                    turn_id: turn_id.clone(),
                    content: prompt.clone(),
                },
            )
            .await
        {
            Ok(env) => env,
            Err(err) => {
                entry.turn_in_progress.store(false, Ordering::Release);
                return Err(OrchestratorError::new(err.error_code(), err.to_string()));
            }
        };

        if let Err(err) = self
            .storage
            .insert_session_message(
                session_id,
                &turn_id,
                "user",
                &prompt,
                user_env.seq_id,
                user_env.timestamp_ms,
            )
            .await
        {
            entry.turn_in_progress.store(false, Ordering::Release);
            return Err(OrchestratorError::new(err.error_code(), err.to_string()));
        }

        self.update_and_emit_status(session_id, SessionStatus::Running, None)
            .await
            .inspect_err(|_| {
                entry.turn_in_progress.store(false, Ordering::Release);
            })?;

        if let Err(driver_err) = live
            .send_turn(DriverTurnInput {
                turn_id: turn_id.clone(),
                prompt,
            })
            .await
        {
            entry.turn_in_progress.store(false, Ordering::Release);
            drop(live);
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
            let msg = driver_err.to_string();
            let _ = self
                .update_and_emit_status(session_id, SessionStatus::Error, Some(&msg))
                .await;
            return Err(OrchestratorError::new(driver_err.error_code(), msg));
        }

        Ok(SessionSendTurnResult {
            turn_id,
            accepted_seq_id: user_env.seq_id,
        })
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

        if !entry.turn_in_progress.load(Ordering::Acquire) {
            return Ok(false);
        }

        let live = {
            let guard = entry.live.lock().await;
            guard.clone()
        };
        let Some(live) = live else {
            return Ok(false);
        };

        live.cancel_turn()
            .await
            .map_err(|err| OrchestratorError::new(err.error_code(), err.to_string()))?;
        Ok(true)
    }

    /// セッションの背後プロセスを停止し、ステータスを `Stopped` へ更新する（履歴は DB に保持）。
    pub async fn stop_session(&self, session_id: &str) -> Result<bool, OrchestratorError> {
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

        let removed = {
            let mut guard = self.active_sessions.lock().await;
            guard.remove(session_id)
        };

        if let Some(entry) = removed {
            shutdown_entry(&entry).await;
        }

        self.update_and_emit_status(session_id, SessionStatus::Stopped, None)
            .await?;

        Ok(true)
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

    /// 稼働中の全ライブセッションをタイムアウト保護付きでグレースフル終了する。
    pub async fn shutdown_all(&self) {
        let entries: Vec<Arc<ActiveSessionEntry>> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, entry)| entry).collect()
        };

        for entry in entries {
            shutdown_entry(&entry).await;
        }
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

    async fn ensure_live_session_locked(
        &self,
        session: &nexum_contracts::SessionSummary,
    ) -> Result<Arc<ActiveSessionEntry>, OrchestratorError> {
        {
            let guard = self.active_sessions.lock().await;
            if let Some(existing) = guard.get(&session.session_id) {
                return Ok(Arc::clone(existing));
            }
        }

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

        let turn_in_progress = Arc::new(AtomicBool::new(false));
        let stopping = Arc::new(AtomicBool::new(false));
        let entry = Arc::new(ActiveSessionEntry {
            workspace_id: session.workspace_id.clone(),
            working_dir,
            worktree_path: session.worktree_path.clone(),
            live: Mutex::new(None),
            turn_in_progress: Arc::clone(&turn_in_progress),
            stopping: Arc::clone(&stopping),
            consumer_handle: Mutex::new(None),
        });

        let (event_tx, event_rx) = mpsc::channel::<NormalizedAgentEvent>(EVENT_CHANNEL_CAPACITY);
        let consumer_handle = self.spawn_event_consumer(
            session.session_id.clone(),
            event_rx,
            Arc::downgrade(&entry),
            turn_in_progress,
            stopping,
        );
        *entry.consumer_handle.lock().await = Some(consumer_handle);

        let spec = SessionStartSpec {
            session_id: session.session_id.clone(),
            driver_id: session.driver_id.clone(),
            target: session.target.clone(),
            resume_external_id: session.external_session_id.clone(),
            fork_session,
            model_override: session.model_override.clone(),
        };

        let live = match driver.start_session(spec, event_tx).await {
            Ok(live) => live,
            Err(err) => {
                // event_tx は start_session 内で drop 済み。stopping=true にしてコンシューマ終了まで待機する。
                shutdown_entry(&entry).await;
                return Err(OrchestratorError::new(err.error_code(), err.to_string()));
            }
        };

        *entry.live.lock().await = Some(live);

        if fork_session {
            self.pending_forks.lock().await.remove(&session.session_id);
        }

        let mut guard = self.active_sessions.lock().await;
        guard.insert(session.session_id.clone(), Arc::clone(&entry));
        Ok(entry)
    }

    fn spawn_event_consumer(
        &self,
        session_id: String,
        mut event_rx: mpsc::Receiver<NormalizedAgentEvent>,
        entry_weak: Weak<ActiveSessionEntry>,
        turn_in_progress: Arc<AtomicBool>,
        stopping: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let storage = self.storage.clone();
        let events = self.events.clone();
        let active_sessions = Arc::clone(&self.active_sessions);

        tokio::spawn(async move {
            let mut assistant_buffers: HashMap<String, String> = HashMap::new();
            let mut last_error_msg: Option<String> = None;

            while let Some(event) = event_rx.recv().await {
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
                        if let Some(buf) = assistant_buffers.get_mut(turn_id) {
                            append_bounded_utf8(buf, delta, MAX_ASSISTANT_BUFFER_BYTES);
                        } else if assistant_buffers.len() < MAX_ASSISTANT_BUFFER_ENTRIES {
                            let mut buf = String::new();
                            append_bounded_utf8(&mut buf, delta, MAX_ASSISTANT_BUFFER_BYTES);
                            assistant_buffers.insert(turn_id.clone(), buf);
                        }
                        let _ = events.publish_agent_event(&session_id, event).await;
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

                        let published = events.publish_agent_event(&session_id, event).await;
                        let msg_seq = published
                            .as_ref()
                            .map(|env| env.seq_id)
                            .unwrap_or_else(|_| events.current_seq_id().max(1));

                        if let Some(content) = assistant_buffers.remove(&turn_id_owned)
                            && !content.is_empty()
                        {
                            let _ = storage
                                .insert_session_message(
                                    &session_id,
                                    &turn_id_owned,
                                    "assistant",
                                    &content,
                                    msg_seq,
                                    unix_time_ms(),
                                )
                                .await;
                        }

                        turn_in_progress.store(false, Ordering::Release);

                        // stop_session 進行中はステータス更新・SessionUpdated 発行をスキップし、
                        // stop_session が単独で Stopped へ遷移させる。
                        if stopping.load(Ordering::Acquire) {
                            continue;
                        }

                        let (next_status, next_error) = match stop {
                            TurnStopReason::Completed | TurnStopReason::Cancelled => {
                                last_error_msg = None;
                                (SessionStatus::Idle, None)
                            }
                            TurnStopReason::Error => (
                                SessionStatus::Error,
                                Some(
                                    last_error_msg
                                        .take()
                                        .unwrap_or_else(|| "turn failed".to_owned()),
                                ),
                            ),
                        };

                        let _ = storage
                            .update_session_status(
                                &session_id,
                                next_status,
                                next_error.as_deref(),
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
                    }
                    _ => {
                        let _ = events.publish_agent_event(&session_id, event).await;
                    }
                }
            }

            // 異常終了（stop_session 経由でないチャネルクローズ）時のクリーンアップと状態復旧。
            if !stopping.load(Ordering::Acquire) {
                if let Some(self_entry) = entry_weak.upgrade() {
                    let mut guard = active_sessions.lock().await;
                    if guard
                        .get(&session_id)
                        .is_some_and(|existing| Arc::ptr_eq(existing, &self_entry))
                    {
                        guard.remove(&session_id);
                    }
                }

                if turn_in_progress.swap(false, Ordering::AcqRel) {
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

async fn shutdown_entry(entry: &ActiveSessionEntry) {
    entry.stopping.store(true, Ordering::SeqCst);
    entry.turn_in_progress.store(false, Ordering::Release);

    let live = entry.live.lock().await.take();
    if let Some(live) = live {
        let _ = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, live.shutdown()).await;
        // event_tx 参照を即座に解放し、コンシューマの event_rx を正常クローズさせる。
        drop(live);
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
