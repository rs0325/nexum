//! M4 統合アダプタ層（共有台帳抽象・TargetResolver・DbProfileResolver・SQL 承認ゲート・
//! 内蔵 DB MCP ブリッジ・Reaper / PostgreSQL LISTEN ループ・リース自動解放ヘルパー）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use nexum_contracts::{
    AttentionItem, AttentionKind, AttentionOption, AttentionOptionTone, AttentionStatus,
    CloudPresetDescriptor, DaemonEvent, DbProfileRecord, ErrorCode, ExecutionTarget, LeaseRecord,
    LeaseState, LeaseToken, RemoteAuditAction, RemoteAuditListParams, RemoteAuditLog,
    RemoteAuditOutcome, RemoteTargetRecord, RemoteTargetUpdateParams, SessionStatus,
    SessionSummary,
};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::lease::{
    LeaseFenceObserver, RemoteExecOutput, RemoteTargetExecPort, SqlApprovalDecision,
    SqlApprovalRequest, SqlApprovalRequester,
};
use nexum_db_inspector::{DbMcpToolHandler, DbProfileResolver};
use nexum_harness::ports::{
    BuiltinMcpToolBridge, HarnessError, ToolDefinition, ToolExecutionOutput,
};
use nexum_lease::{LeaseEngine, LeaseListFilter, mask_audit_summary};
use nexum_remote::{FencedRemoteManager, RawCloudPreset, RawCloudPresetProfile, TargetResolver};
use nexum_storage::{PostgresSharedStorage, SqliteStorage, StorageError};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::events::EventBus;

/// SQLite 既定モードまたは PostgreSQL 共有台帳モードを透過切替するストア。
#[derive(Clone)]
pub enum SharedLedgerStore {
    Sqlite(SqliteStorage),
    Postgres(PostgresSharedStorage),
}

impl SharedLedgerStore {
    pub async fn create_remote_target(
        &self,
        record: &RemoteTargetRecord,
    ) -> Result<RemoteTargetRecord, StorageError> {
        match self {
            Self::Sqlite(s) => s.create_remote_target(record).await,
            Self::Postgres(p) => p.create_remote_target(record).await,
        }
    }

    pub async fn get_remote_target(
        &self,
        target_id: &str,
    ) -> Result<Option<RemoteTargetRecord>, StorageError> {
        match self {
            Self::Sqlite(s) => s.get_remote_target(target_id).await,
            Self::Postgres(p) => p.get_remote_target(target_id).await,
        }
    }

    pub async fn list_remote_targets(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<RemoteTargetRecord>, StorageError> {
        match self {
            Self::Sqlite(s) => s.list_remote_targets(workspace_id).await,
            Self::Postgres(p) => p.list_remote_targets(workspace_id).await,
        }
    }

    pub async fn update_remote_target(
        &self,
        params: &RemoteTargetUpdateParams,
        updated_at_ms: u64,
    ) -> Result<RemoteTargetRecord, StorageError> {
        match self {
            Self::Sqlite(s) => s.update_remote_target(params, updated_at_ms).await,
            Self::Postgres(p) => p.update_remote_target(params, updated_at_ms).await,
        }
    }

    pub async fn delete_remote_target(&self, target_id: &str) -> Result<bool, StorageError> {
        match self {
            Self::Sqlite(s) => s.delete_remote_target(target_id).await,
            Self::Postgres(p) => p.delete_remote_target(target_id).await,
        }
    }

    pub async fn insert_remote_audit_log(
        &self,
        entry: &RemoteAuditLog,
    ) -> Result<RemoteAuditLog, StorageError> {
        match self {
            Self::Sqlite(s) => s.insert_remote_audit_log(entry).await,
            Self::Postgres(p) => p.insert_remote_audit_log(entry).await,
        }
    }

    pub async fn list_remote_audit_logs(
        &self,
        params: &RemoteAuditListParams,
    ) -> Result<(Vec<RemoteAuditLog>, bool), StorageError> {
        match self {
            Self::Sqlite(s) => s.list_remote_audit_logs(params).await,
            Self::Postgres(p) => p.list_remote_audit_logs(params).await,
        }
    }

    pub async fn close_postgres_if_shared(&self) {
        if let Self::Postgres(p) = self {
            p.close().await;
        }
    }
}

impl TargetResolver for SharedLedgerStore {
    fn get_target<'a>(
        &'a self,
        target_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteTargetRecord>, DriverError>> {
        let id = target_id.to_owned();
        Box::pin(async move {
            self.get_remote_target(&id)
                .await
                .map_err(|err| DriverError::Coded {
                    code: err.error_code(),
                    message: err.to_string(),
                })
        })
    }
}

/// 監査ログを秘密情報マスク付きで永続化し `RemoteAuditLogged` イベントを配信する。
#[allow(clippy::too_many_arguments)]
pub async fn record_and_publish_audit(
    ledger: &SharedLedgerStore,
    events: &EventBus,
    target_id: &str,
    os_user: &str,
    scope: &str,
    lease_id: Option<&str>,
    lease_epoch: Option<u64>,
    workspace_id: Option<&str>,
    session_id: Option<&str>,
    action: RemoteAuditAction,
    raw_summary: &str,
    outcome: RemoteAuditOutcome,
    duration_ms: Option<u64>,
) {
    let entry = RemoteAuditLog {
        audit_id: new_id("aud"),
        target_id: target_id.to_owned(),
        os_user: os_user.to_owned(),
        scope: scope.to_owned(),
        lease_id: lease_id.map(str::to_owned),
        lease_epoch,
        workspace_id: workspace_id.map(str::to_owned),
        session_id: session_id.map(str::to_owned),
        action,
        command_or_path_masked: mask_audit_summary(raw_summary),
        outcome,
        duration_ms,
        created_at_ms: unix_time_ms(),
    };
    if let Ok(saved) = ledger.insert_remote_audit_log(&entry).await {
        let _ = events
            .publish_daemon_event(
                session_id,
                DaemonEvent::RemoteAuditLogged {
                    entry: Box::new(saved),
                },
            )
            .await;
    }
}

/// `SqliteStorage` 上の `db_profiles` を解決する `DbProfileResolver` 実装。
pub struct StorageDbProfileResolver {
    storage: SqliteStorage,
}

impl StorageDbProfileResolver {
    pub fn new(storage: SqliteStorage) -> Self {
        Self { storage }
    }
}

impl DbProfileResolver for StorageDbProfileResolver {
    fn resolve_profile<'a>(
        &'a self,
        profile_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<DbProfileRecord>, DriverError>> {
        let id = profile_id.to_owned();
        Box::pin(async move {
            self.storage
                .get_db_profile(&id)
                .await
                .map_err(|err| DriverError::Coded {
                    code: err.error_code(),
                    message: err.to_string(),
                })
        })
    }
}

/// `DbMcpToolHandler` を `nexum-harness` の `BuiltinMcpToolBridge` へ接続するアダプタ。
pub struct DaemonDbMcpBridge {
    handler: Arc<DbMcpToolHandler>,
}

impl DaemonDbMcpBridge {
    pub fn new(handler: Arc<DbMcpToolHandler>) -> Self {
        Self { handler }
    }
}

#[async_trait]
impl BuiltinMcpToolBridge for DaemonDbMcpBridge {
    fn tool_definitions(&self) -> Vec<ToolDefinition> {
        DbMcpToolHandler::tool_definitions()
            .into_iter()
            .map(|def| ToolDefinition {
                name: def.name.to_owned(),
                description: def.description.to_owned(),
                input_schema: def.input_schema,
            })
            .collect()
    }

    fn handles_tool(&self, tool_name: &str) -> bool {
        DbMcpToolHandler::handles_tool(tool_name)
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: Value,
        session_id: Option<&str>,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        let resp = self
            .handler
            .call_tool(tool_name, arguments, session_id)
            .await;
        let content = serde_json::to_string(&resp.content)
            .unwrap_or_else(|_| "{\"error\":\"failed to serialize DB tool response\"}".to_owned());
        Ok(ToolExecutionOutput {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            content,
            is_error: resp.is_error,
            summary: Some(if resp.is_error {
                format!("{tool_name} error")
            } else {
                format!("{tool_name} ok")
            }),
        })
    }
}

/// `attention_items.session_id` 外部キー制約を満たすため、未指定時にワークスペース用システムアンカーセッションを確保する。
pub async fn ensure_attention_session_id(
    storage: &SqliteStorage,
    workspace_id: &str,
    preferred_session_id: Option<&str>,
) -> Result<String, StorageError> {
    if let Some(sid) = preferred_session_id
        && let Some(sess) = storage.get_session(sid).await?
        && sess.workspace_id == workspace_id
    {
        return Ok(sid.to_owned());
    }

    let anchor_id = format!("sys_attn_{workspace_id}");
    if storage.get_session(&anchor_id).await?.is_some() {
        return Ok(anchor_id);
    }

    let workspace_root = storage
        .get_workspace(workspace_id)
        .await?
        .map(|ws| ws.root_path)
        .unwrap_or_else(|| ".".to_owned());
    let now = unix_time_ms();
    let target = ExecutionTarget::Local {
        working_dir: workspace_root,
    };
    let anchor = SessionSummary {
        session_id: anchor_id.clone(),
        workspace_id: workspace_id.to_owned(),
        driver_id: "system".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: "System".to_owned(),
        status: SessionStatus::Stopped,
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
        created_at_ms: now,
        updated_at_ms: now,
    };
    let _ = storage.create_session(&anchor, &target, None, None).await;
    Ok(anchor_id)
}

/// `ExecutionTarget::SshLease` 実行時に `lease_id` へ紐づく実際の `scope`（サブスコープ含む）を
/// `LeaseEngine` から解決・検証して `FencedRemoteManager` へ転送するアダプタ。
pub struct LeaseScopedRemoteExecPort {
    lease_engine: Arc<LeaseEngine>,
    remote_manager: Arc<FencedRemoteManager>,
}

impl LeaseScopedRemoteExecPort {
    pub fn new(lease_engine: Arc<LeaseEngine>, remote_manager: Arc<FencedRemoteManager>) -> Self {
        Self {
            lease_engine,
            remote_manager,
        }
    }
}

impl RemoteTargetExecPort for LeaseScopedRemoteExecPort {
    fn exec_fenced<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        scope: &'a str,
        token: &'a LeaseToken,
        command: &'a str,
        working_dir: Option<&'a str>,
        timeout_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, DriverError>> {
        let target_id = target_id.to_owned();
        let os_user = os_user.to_owned();
        let requested_scope = scope.to_owned();
        let token = token.clone();
        let command = command.to_owned();
        let working_dir = working_dir.map(ToOwned::to_owned);

        Box::pin(async move {
            let lease_record = self
                .lease_engine
                .get_lease(&token.lease_id)
                .await
                .map_err(|err| err.into_driver_error())?
                .ok_or_else(|| DriverError::Coded {
                    code: ErrorCode::LeaseFencingRejected,
                    message: format!("lease not found: {}", token.lease_id),
                })?;

            // リクエスト側で `"*"` が既定指定された場合はリース実体の `scope`（サブスコープ含む）を使用する。
            let effective_scope = if requested_scope == "*" || requested_scope.trim().is_empty() {
                lease_record.key.scope.clone()
            } else {
                requested_scope
            };

            if let Some(scope_dir) = effective_scope.strip_prefix("workdir:")
                && let Some(wd) = working_dir.as_deref()
            {
                let norm_scope = scope_dir.trim_end_matches('/');
                let norm_scope = if norm_scope.is_empty() {
                    "/"
                } else {
                    norm_scope
                };
                let norm_wd = wd.trim_end_matches('/');
                let norm_wd = if norm_wd.is_empty() { "/" } else { norm_wd };
                let within = norm_wd == norm_scope
                    || (norm_scope == "/" && norm_wd.starts_with('/'))
                    || norm_wd
                        .strip_prefix(norm_scope)
                        .is_some_and(|rest| rest.starts_with('/'));
                if !within {
                    return Err(DriverError::Coded {
                        code: ErrorCode::PathDenied,
                        message: format!(
                            "working_dir '{wd}' is outside lease subscope '{effective_scope}'"
                        ),
                    });
                }
            }

            self.remote_manager
                .exec_fenced(
                    &target_id,
                    &os_user,
                    &effective_scope,
                    &token,
                    &command,
                    working_dir.as_deref(),
                    timeout_ms,
                )
                .await
        })
    }
}

/// `nexum-db-inspector` からの `WriteGated` SQL 承認要求を `AttentionInbox` へ起票・解決待機するアダプタ。
pub struct DaemonSqlApprovalRequester {
    storage: SqliteStorage,
    events: EventBus,
    waiters: Arc<StdMutex<HashMap<String, oneshot::Sender<SqlApprovalDecision>>>>,
}

struct SqlApprovalWaiterGuard {
    waiters: Arc<StdMutex<HashMap<String, oneshot::Sender<SqlApprovalDecision>>>>,
    attention_id: String,
}

impl Drop for SqlApprovalWaiterGuard {
    fn drop(&mut self) {
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.attention_id);
    }
}

impl DaemonSqlApprovalRequester {
    pub fn new(storage: SqliteStorage, events: EventBus) -> Self {
        Self {
            storage,
            events,
            waiters: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// テスト・監視用: 現在待機中の SQL 承認 waiter 数を返す。
    pub fn pending_waiter_count(&self) -> usize {
        self.waiters.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// `attention.resolve` / `attention.dismiss` / `expire_session_attentions` の解決結果を待機中の `nexum_db_query` へ通知する。
    pub async fn notify_resolution(
        &self,
        attention_id: &str,
        approved: bool,
        reason: Option<String>,
    ) {
        let sender = {
            let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(attention_id)
        };
        if let Some(tx) = sender {
            let decision = if approved {
                SqlApprovalDecision::ApprovedOnce {
                    attention_id: attention_id.to_owned(),
                }
            } else {
                SqlApprovalDecision::Denied { reason }
            };
            let _ = tx.send(decision);
        }
    }

    /// デーモン終了時に全待機中リクエストを拒否解除する。
    pub async fn shutdown_all(&self) {
        let drained: Vec<oneshot::Sender<SqlApprovalDecision>> = {
            let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in drained {
            let _ = tx.send(SqlApprovalDecision::Denied {
                reason: Some("daemon shutting down".to_owned()),
            });
        }
    }
}

impl SqlApprovalRequester for DaemonSqlApprovalRequester {
    fn request_sql_approval<'a>(
        &'a self,
        request: SqlApprovalRequest,
    ) -> BoxFuture<'a, Result<SqlApprovalDecision, DriverError>> {
        Box::pin(async move {
            let session_id = ensure_attention_session_id(
                &self.storage,
                &request.workspace_id,
                request.session_id.as_deref(),
            )
            .await
            .map_err(|err| DriverError::Coded {
                code: err.error_code(),
                message: err.to_string(),
            })?;

            let attention_id = new_id("att");
            let payload = json!({
                "kind": "sql_write_approval",
                "profile_id": request.profile_id,
                "profile_name": request.profile_name,
                "sql": request.sql,
                "sql_sha256": request.sql_sha256,
                "classification": request.classification,
            });
            let item = AttentionItem {
                attention_id: attention_id.clone(),
                workspace_id: request.workspace_id.clone(),
                session_id: session_id.clone(),
                turn_id: None,
                kind: AttentionKind::ToolApproval,
                status: AttentionStatus::Pending,
                title: format!("Approve SQL write on {}", request.profile_name),
                description: Some(request.sql.clone()),
                payload_json: Some(payload.to_string()),
                options: vec![
                    AttentionOption {
                        option_id: "approve".to_owned(),
                        label: "Approve once".to_owned(),
                        description: Some("Execute this exact SQL statement once".to_owned()),
                        tone: AttentionOptionTone::ApproveOnce,
                    },
                    AttentionOption {
                        option_id: "deny".to_owned(),
                        label: "Deny".to_owned(),
                        description: Some("Reject SQL execution".to_owned()),
                        tone: AttentionOptionTone::Deny,
                    },
                ],
                blocked_downstream_count: 0,
                resolution_summary: None,
                created_at_ms: unix_time_ms(),
                resolved_at_ms: None,
            };

            let (rx, _waiter_guard) = if request.wait_for_resolution {
                let (tx, rx) = oneshot::channel();
                self.waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(attention_id.clone(), tx);
                let guard = SqlApprovalWaiterGuard {
                    waiters: Arc::clone(&self.waiters),
                    attention_id: attention_id.clone(),
                };
                (Some(rx), Some(guard))
            } else {
                (None, None)
            };

            let created = self
                .storage
                .create_attention_item(&item)
                .await
                .map_err(|err| DriverError::Coded {
                    code: err.error_code(),
                    message: err.to_string(),
                })?;

            let _ = self
                .events
                .publish_daemon_event(
                    Some(&session_id),
                    DaemonEvent::AttentionCreated {
                        item: Box::new(created),
                    },
                )
                .await;

            if let Some(rx) = rx {
                match rx.await {
                    Ok(decision) => Ok(decision),
                    Err(_) => Ok(SqlApprovalDecision::Denied {
                        reason: Some("SQL approval waiter cancelled".to_owned()),
                    }),
                }
            } else {
                Ok(SqlApprovalDecision::Pending { attention_id })
            }
        })
    }
}

/// フォーク境界 #3 (`nexum_extensions::extra_cloud_connectors()`) の記述子を `RawCloudPreset` へ変換する。
pub fn cloud_preset_descriptor_to_raw(desc: CloudPresetDescriptor) -> RawCloudPreset {
    let supports_sftp = desc.profiles.iter().any(|p| p.supports_sftp);
    RawCloudPreset {
        preset_id: desc.preset_id,
        display_name: desc.display_name,
        description: desc.description,
        transport_mode: None,
        auth_layer: desc.auth_layer,
        supports_sftp,
        required_binaries: desc.required_binaries,
        unsupported_notice_i18n_key: desc.unsupported_notice_i18n_key,
        profiles: desc
            .profiles
            .into_iter()
            .map(|p| RawCloudPresetProfile {
                profile_id: p.profile_id,
                display_name: p.display_name,
                transport: p.transport,
                supports_sftp: p.supports_sftp,
                command: p.command,
                args: p.args_template,
                required_params: p.required_params,
                default_port: p.default_port,
                jupyter_remote_host: None,
                jupyter_remote_port: None,
            })
            .collect(),
    }
}

/// 指定リースの更新と対応キューのスナップショットを `EventBus` へ配信する。
pub async fn publish_lease_and_queue_events(
    engine: &LeaseEngine,
    events: &EventBus,
    leases: &[LeaseRecord],
) {
    let mut seen_principals = std::collections::HashSet::new();
    for lease in leases {
        let _ = events
            .publish_daemon_event(
                lease.session_id.as_deref(),
                DaemonEvent::LeaseUpdated {
                    lease: Box::new(lease.clone()),
                },
            )
            .await;
        seen_principals.insert((lease.key.target_id.clone(), lease.key.os_user.clone()));
    }
    for (target_id, os_user) in seen_principals {
        if let Ok(queue) = engine.get_queue_snapshot(&target_id, &os_user).await {
            let _ = events
                .publish_daemon_event(
                    None,
                    DaemonEvent::LeaseQueueUpdated {
                        queue: Box::new(queue),
                    },
                )
                .await;
        }
    }
}

/// 指定 `session_id` が保持・待機中の全リースを解放し、後続待機者を昇格・イベント配信する。
pub async fn release_leases_for_session(
    engine: &LeaseEngine,
    ledger: &SharedLedgerStore,
    events: &EventBus,
    session_id: &str,
    reason: &str,
) {
    let filter = LeaseListFilter {
        session_id: Some(session_id.to_owned()),
        include_ended: false,
        ..Default::default()
    };
    let Ok(leases) = engine.list_leases(&filter).await else {
        return;
    };
    let now = unix_time_ms();
    for lease in leases {
        if !matches!(
            lease.state,
            LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
        ) {
            continue;
        }
        let expected_epoch = if lease.state == LeaseState::Queued {
            None
        } else {
            Some(lease.lease_epoch)
        };
        if let Ok(outcome) = engine
            .release(&lease.lease_id, expected_epoch, Some(reason), now)
            .await
        {
            record_and_publish_audit(
                ledger,
                events,
                &outcome.released.key.target_id,
                &outcome.released.key.os_user,
                &outcome.released.key.scope,
                Some(&outcome.released.lease_id),
                Some(outcome.released.lease_epoch),
                outcome.released.workspace_id.as_deref(),
                outcome.released.session_id.as_deref(),
                RemoteAuditAction::LeaseRelease,
                reason,
                RemoteAuditOutcome::Ok,
                None,
            )
            .await;

            let mut changed = vec![outcome.released];
            changed.extend(outcome.promoted);
            publish_lease_and_queue_events(engine, events, &changed).await;
        }
    }
}

/// 指定 `workspace_id` に紐づく全稼働・待機リースを解放し、`LeaseFenceObserver` 切断およびイベント配信を行う。
pub async fn release_leases_for_workspace(
    engine: &LeaseEngine,
    ledger: &SharedLedgerStore,
    events: &EventBus,
    workspace_id: &str,
    reason: &str,
) {
    let filter = LeaseListFilter {
        workspace_id: Some(workspace_id.to_owned()),
        include_ended: false,
        ..Default::default()
    };
    let Ok(leases) = engine.list_leases(&filter).await else {
        return;
    };
    let now = unix_time_ms();
    for lease in leases {
        if !matches!(
            lease.state,
            LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
        ) {
            continue;
        }
        let expected_epoch = if lease.state == LeaseState::Queued {
            None
        } else {
            Some(lease.lease_epoch)
        };
        if let Ok(outcome) = engine
            .release(&lease.lease_id, expected_epoch, Some(reason), now)
            .await
        {
            record_and_publish_audit(
                ledger,
                events,
                &outcome.released.key.target_id,
                &outcome.released.key.os_user,
                &outcome.released.key.scope,
                Some(&outcome.released.lease_id),
                Some(outcome.released.lease_epoch),
                outcome.released.workspace_id.as_deref(),
                outcome.released.session_id.as_deref(),
                RemoteAuditAction::LeaseRelease,
                reason,
                RemoteAuditOutcome::Ok,
                None,
            )
            .await;

            let mut changed = vec![outcome.released];
            changed.extend(outcome.promoted);
            publish_lease_and_queue_events(engine, events, &changed).await;
        }
    }
}

/// 1 秒間隔で `LeaseEngine::tick` を駆動し、期限切れ・昇格イベントを `EventBus` へ配信する Reaper タスクを起動する。
pub fn spawn_daemon_lease_reaper(
    engine: Arc<LeaseEngine>,
    ledger: SharedLedgerStore,
    events: EventBus,
    interval: Duration,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let now = unix_time_ms();
                    match engine.tick(now).await {
                        Ok(outcome) => {
                            let mut changed: Vec<LeaseRecord> = Vec::new();
                            for rec in &outcome.transitioned_to_grace {
                                changed.push(rec.clone());
                            }
                            for inv in &outcome.expired {
                                record_and_publish_audit(
                                    &ledger,
                                    &events,
                                    &inv.target_id,
                                    &inv.os_user,
                                    &inv.record.key.scope,
                                    Some(&inv.lease_id),
                                    Some(inv.invalidated_epoch),
                                    inv.record.workspace_id.as_deref(),
                                    inv.record.session_id.as_deref(),
                                    RemoteAuditAction::LeaseExpire,
                                    "lease expired by reaper",
                                    RemoteAuditOutcome::Ok,
                                    None,
                                )
                                .await;
                                changed.push(inv.record.clone());
                            }
                            for rec in &outcome.promoted {
                                changed.push(rec.clone());
                            }
                            if !changed.is_empty() {
                                publish_lease_and_queue_events(&engine, &events, &changed).await;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "daemon lease reaper tick failed");
                        }
                    }
                }
            }
        }
    })
}

/// PostgreSQL 共有モード時に `LISTEN nexum_lease_events` を購読し、他ノードの失効・昇格をローカルへ反映するタスクを起動する。
///
/// 接続失敗や切断時は `cancel` を監視しつつ指数バックオフ（500ms -> 30s）で自動再接続する。
pub fn spawn_postgres_lease_listener(
    pg: PostgresSharedStorage,
    engine: Arc<LeaseEngine>,
    observer: Arc<dyn LeaseFenceObserver>,
    events: EventBus,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
    const MAX_BACKOFF: Duration = Duration::from_secs(30);

    tokio::spawn(async move {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            let mut listener = tokio::select! {
                _ = cancel.cancelled() => break,
                res = pg.listen_lease_events() => match res {
                    Ok(l) => {
                        backoff = INITIAL_BACKOFF;
                        l
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            retry_in_ms = backoff.as_millis() as u64,
                            "failed to connect PostgreSQL lease event listener; retrying"
                        );
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                }
            };

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    res = listener.recv() => {
                        match res {
                            Ok(notif) => {
                                backoff = INITIAL_BACKOFF;
                                if matches!(
                                    notif.event_kind.as_str(),
                                    "revoked" | "expired" | "released"
                                ) {
                                    let invalidated =
                                        notif.invalidated_epoch.unwrap_or(notif.fencing_epoch);
                                    if invalidated > 0 {
                                        observer
                                            .on_fence_invalidated(
                                                &notif.target_id,
                                                &notif.os_user,
                                                &notif.lease_id,
                                                invalidated,
                                                notif.fencing_epoch,
                                            )
                                            .await;
                                    }
                                }
                                let mut changed = Vec::new();
                                if let Ok(Some(rec)) = engine.get_lease(&notif.lease_id).await {
                                    changed.push(rec);
                                }
                                for promoted_id in &notif.promoted_lease_ids {
                                    if let Ok(Some(rec)) = engine.get_lease(promoted_id).await {
                                        changed.push(rec);
                                    }
                                }
                                if !changed.is_empty() {
                                    publish_lease_and_queue_events(&engine, &events, &changed).await;
                                } else if let Ok(queue) = engine.get_queue_snapshot(&notif.target_id, &notif.os_user).await {
                                    let _ = events
                                        .publish_daemon_event(
                                            None,
                                            DaemonEvent::LeaseQueueUpdated {
                                                queue: Box::new(queue),
                                            },
                                        )
                                        .await;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    retry_in_ms = backoff.as_millis() as u64,
                                    "PostgreSQL lease listener recv error; reconnecting"
                                );
                                tokio::select! {
                                    _ = cancel.cancelled() => return,
                                    _ = tokio::time::sleep(backoff) => {}
                                }
                                backoff = (backoff * 2).min(MAX_BACKOFF);
                                break;
                            }
                        }
                    }
                }
            }
        }
    })
}

/// `db_profiles` パスワード用の OS キーリング参照キー名を生成する（`validate_provider_id` 準拠）。
pub fn db_profile_password_keyring_ref(profile_id: &str) -> String {
    format!("db_pw_{}", profile_id.to_ascii_lowercase())
}

/// `remote_targets` 秘密鍵 PEM 用の OS キーリング参照キー名を生成する（`validate_provider_id` 準拠）。
pub fn remote_target_key_keyring_ref(target_id: &str) -> String {
    format!("rem_key_{}", target_id.to_ascii_lowercase())
}

/// `remote_targets` パスフレーズ用の OS キーリング参照キー名を生成する（`validate_provider_id` 準拠）。
pub fn remote_target_passphrase_keyring_ref(target_id: &str) -> String {
    format!("rem_pass_{}", target_id.to_ascii_lowercase())
}
