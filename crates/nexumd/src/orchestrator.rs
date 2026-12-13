//! セッションライフサイクルおよびバックグラウンド完走オーケストレータ。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AttentionItem, AttentionKind, AttentionStatus, DaemonEvent, DriverTurnInput,
    ErrorCode, ExecutionTarget, NormalizedAgentEvent, SessionSendTurnResult, SessionStatus,
    TurnStopReason, WorkflowEdge, WorkflowEdgeKind,
};
use nexum_core::driver::{DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_db_inspector::DbInspectorService;
use nexum_lease::LeaseEngine;
use nexum_storage::{SessionMessageEntry, SqliteStorage, StorageError};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::drivers::DriverRegistry;
use crate::events::EventBus;
use crate::m4::{DaemonSqlApprovalRequester, SharedLedgerStore, release_leases_for_session};
use crate::rpc_m4::is_sql_write_approval;

const EVENT_CHANNEL_CAPACITY: usize = 256;
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const CONSUMER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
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
    working_dir: String,
    worktree_path: Option<String>,
    live: Mutex<Option<Arc<dyn LiveSession>>>,
    turn_in_progress: Arc<AtomicBool>,
    turn_gate: Arc<Mutex<()>>,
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
    session_locks: KeyedLockMap,
    attention_locks: KeyedLockMap,
    pending_forks: Arc<Mutex<HashSet<String>>>,
    pending_handover_forks: Arc<Mutex<HashSet<String>>>,
    lease_context: Option<(Arc<LeaseEngine>, SharedLedgerStore)>,
    sql_approval_context: Option<(Arc<DaemonSqlApprovalRequester>, Arc<DbInspectorService>)>,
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
            attention_locks: Arc::new(Mutex::new(HashMap::new())),
            pending_forks: Arc::new(Mutex::new(HashSet::new())),
            pending_handover_forks: Arc::new(Mutex::new(HashSet::new())),
            lease_context: None,
            sql_approval_context: None,
        }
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
        let entries: Vec<(String, Arc<ActiveSessionEntry>)> = {
            let guard = self.active_sessions.lock().await;
            guard
                .iter()
                .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
                .collect()
        };

        let mut result = HashMap::with_capacity(entries.len());
        for (session_id, entry) in entries {
            let live = {
                let guard = entry.live.lock().await;
                guard.clone()
            };
            if let Some(live) = live {
                result.insert(session_id, live.tracked_pids());
            }
        }
        result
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

        // TurnFinished 永続化〜状態更新〜turn_in_progress 解放までの遷移と完全に線形化し、
        // SQLite 経由で TurnFinished / Idle を観測した直後の次ターン送信が Conflict になる競合を防ぐ。
        // turn_gate は compare_exchange 直後に即座に解放し、events.publisher 等とロック順序が交差しないようにする。
        let turn_acquired = {
            let _turn_gate = entry.turn_gate.lock().await;
            entry
                .turn_in_progress
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        };
        if !turn_acquired {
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

        // 層 1 フォークセッション（`session.fork` の非ネイティブ経路で明示登録されたもののみ）の
        // 初回ターンに限り、親セッション履歴（ラッパー・行プレフィックス込み最大 32 KiB 厳密上限）を
        // DriverTurnInput.prompt の先頭にのみ前置注入する（UI UserMessage・DB session_messages は汚さない）。
        let is_pending_handover = self
            .pending_handover_forks
            .lock()
            .await
            .contains(session_id);
        let driver_prompt = if is_pending_handover
            && session.harness_role.is_none()
            && session.workflow_run_id.is_none()
            && session.external_session_id.is_none()
            && let Some(parent_id) = session.parent_session_id.as_deref()
        {
            let parent_messages = self
                .storage
                .list_session_messages_tail(parent_id, FORK_HANDOVER_CONTEXT_MAX_BYTES)
                .await
                .unwrap_or_default();
            if let Some(handover_block) =
                build_fork_handover_block(&parent_messages, FORK_HANDOVER_CONTEXT_MAX_BYTES)
            {
                let mut combined = String::with_capacity(handover_block.len() + prompt.len());
                combined.push_str(&handover_block);
                combined.push_str(&prompt);
                combined
            } else {
                prompt.clone()
            }
        } else {
            prompt.clone()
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
                prompt: driver_prompt,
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

        // 初回ターン送信が成功した後にのみ引き継ぎ待機マークを解除する（送信失敗時の再送で履歴を失わないため）。
        if is_pending_handover {
            self.pending_handover_forks.lock().await.remove(session_id);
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
        self.expire_session_attentions(session_id, "turn cancelled")
            .await;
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

        let existing = {
            let guard = self.active_sessions.lock().await;
            guard.get(session_id).cloned()
        };

        if let Some(entry) = existing {
            entry.stopping.store(true, Ordering::SeqCst);
            // stopping 標示直後・shutdown_entry 前に先行して Pending を Expired 化し、
            // 停止進行中の attention.resolve がドライバ未配送の虚偽 Resolved を返す競合を防ぐ。
            self.expire_session_attentions(session_id, "session stopped")
                .await;
            self.remove_entry_if_same(session_id, &entry).await;
            shutdown_entry(&entry).await;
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

        Ok(true)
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

    /// 指定セッションの未解決注意項目をすべて `Expired` 化し、各更新をイベント配信する。
    pub async fn expire_session_attentions(&self, session_id: &str, reason: &str) {
        expire_session_attentions_inner(
            &self.storage,
            &self.events,
            &self.attention_locks,
            self.sql_approval_context.as_ref(),
            session_id,
            reason,
        )
        .await;
    }

    /// 待機中の注意項目を解決する（稼働中 `LiveSession` へのインメモリ直接配送を先行実行）。
    ///
    /// `SecretInput` / `SecretResponse` の平文は DB・イベント・ログへ一切保存しない。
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
            match entry {
                Some(entry) => entry.live.lock().await.clone(),
                None => None,
            }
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
            match entry {
                Some(entry) => entry.live.lock().await.clone(),
                None => None,
            }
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
        let turn_gate = Arc::new(Mutex::new(()));
        let stopping = Arc::new(AtomicBool::new(false));
        let entry = Arc::new(ActiveSessionEntry {
            workspace_id: session.workspace_id.clone(),
            working_dir,
            worktree_path: session.worktree_path.clone(),
            live: Mutex::new(None),
            turn_in_progress: Arc::clone(&turn_in_progress),
            turn_gate: Arc::clone(&turn_gate),
            stopping: Arc::clone(&stopping),
            consumer_handle: Mutex::new(None),
        });

        let (event_tx, event_rx) = mpsc::channel::<NormalizedAgentEvent>(EVENT_CHANNEL_CAPACITY);
        let consumer_handle = self.spawn_event_consumer(
            session.workspace_id.clone(),
            session.session_id.clone(),
            event_rx,
            Arc::downgrade(&entry),
            turn_in_progress,
            turn_gate,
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
            harness_name: session.harness_name.clone(),
            harness_role: session.harness_role.clone(),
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

    #[allow(clippy::too_many_arguments)]
    fn spawn_event_consumer(
        &self,
        workspace_id: String,
        session_id: String,
        mut event_rx: mpsc::Receiver<NormalizedAgentEvent>,
        entry_weak: Weak<ActiveSessionEntry>,
        turn_in_progress: Arc<AtomicBool>,
        turn_gate: Arc<Mutex<()>>,
        stopping: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let storage = self.storage.clone();
        let events = self.events.clone();
        let active_sessions = Arc::clone(&self.active_sessions);
        let attention_locks = Arc::clone(&self.attention_locks);
        let lease_context = self.lease_context.clone();
        let sql_approval_context = self.sql_approval_context.clone();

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

                        if let Some(content) = assistant_buffers.remove(&turn_id_owned)
                            && !content.is_empty()
                        {
                            let msg_seq = events.current_seq_id().saturating_add(1);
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

                        let expire_reason = match stop {
                            TurnStopReason::Cancelled => "turn cancelled",
                            TurnStopReason::Error => "turn failed",
                            TurnStopReason::Completed => "turn finished",
                        };
                        expire_session_attentions_inner(
                            &storage,
                            &events,
                            &attention_locks,
                            sql_approval_context.as_ref(),
                            &session_id,
                            expire_reason,
                        )
                        .await;

                        let is_stopping = stopping.load(Ordering::Acquire);
                        let status_update = if !is_stopping {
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
                            Some((next_status, next_error))
                        } else {
                            None
                        };

                        // per-session turn_gate → events.publisher の一方向ロック順序で
                        // TurnFinished 永続化 → SessionStatus 更新 → turn_in_progress 解放 → WS 配信を
                        // 厳密に直列化し、SQLite ポーリングや WS 経由で完了を観測した直後の
                        // 次ターン送信との Conflict 競合および状態上書きを構造的に防止する。
                        {
                            let _turn_gate = turn_gate.lock().await;
                            let _ = events
                                .finalize_turn_and_publish(
                                    &session_id,
                                    event,
                                    status_update
                                        .as_ref()
                                        .map(|(status, err)| (*status, err.as_deref())),
                                    &turn_in_progress,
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
                expire_session_attentions_inner(
                    &storage,
                    &events,
                    &attention_locks,
                    sql_approval_context.as_ref(),
                    &session_id,
                    UNEXPECTED_TERMINATION_ERROR,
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

async fn expire_session_attentions_inner(
    storage: &SqliteStorage,
    events: &EventBus,
    attention_locks: &KeyedLockMap,
    sql_approval_context: Option<&(Arc<DaemonSqlApprovalRequester>, Arc<DbInspectorService>)>,
    session_id: &str,
    reason: &str,
) {
    let lock = acquire_weak_lock(attention_locks, session_id).await;
    let _guard = lock.lock().await;
    let now = unix_time_ms();
    if let Ok(expired) = retry_sqlite_busy(|| {
        let storage = storage.clone();
        async move {
            storage
                .expire_pending_attentions_for_session(session_id, now, reason)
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

/// デーモン側（LeaseConflict / SQL 承認ゲート / Workflow HumanGate）が直接管理する Attention Item か判定する。
fn is_daemon_managed_attention(item: &AttentionItem) -> bool {
    if item.kind == AttentionKind::LeaseConflict {
        return true;
    }
    let Some(raw) = item.payload_json.as_deref() else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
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
}
