//! JSON-RPC 2.0 ハンドラ群（M0 システム制御 + M1/M2 全 25 メソッド）。

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nexum_contracts::{
    AttentionCreateTaskParams, AttentionCreateTaskResult, AttentionDecision,
    AttentionDismissParams, AttentionDismissResult, AttentionKind, AttentionListParams,
    AttentionListResult, AttentionResolveParams, AttentionResolveResult, AttentionStatus,
    CanvasGetGraphParams, CanvasGetGraphResult, CanvasLayout, CanvasSaveLayoutParams,
    CanvasSaveLayoutResult, DaemonEvent, DriverListResult, ErrorCode, ExecutionTarget,
    HarnessDeleteParams, HarnessDeleteResult, HarnessGetParams, HarnessGetResult,
    HarnessInspectPromptParams, HarnessInspectPromptResult, HarnessListParams, HarnessListResult,
    HarnessSaveParams, HarnessSaveResult, HarnessScope, JSONRPC_VERSION, JsonRpcRequest,
    JsonRpcResponse, NormalizedAgentEvent, ProviderAuthScheme, ProviderConnectionConfig,
    ProviderConnectionTestParams, ProviderConnectionUpdateParams, ProviderConnectionsRefreshParams,
    ProviderKeyStatus, PtyCreateParams, PtyKillParams, PtyKillResult, PtyListParams, PtyListResult,
    PtyResizeParams, PtyResizeResult, SecretDeleteProviderKeyParams, SecretDeleteProviderKeyResult,
    SecretListProviderKeysParams, SecretListProviderKeysResult, SecretSetProviderKeyParams,
    SecretSetProviderKeyResult, SessionCancelTurnParams, SessionCancelTurnResult,
    SessionCompactParams, SessionCompactResult, SessionCompactionsParams, SessionCompactionsResult,
    SessionCreateParams, SessionEventsParams, SessionListParams, SessionListResult,
    SessionRestartParams, SessionSearchParams, SessionSearchResult, SessionSendTurnParams,
    SessionStatus, SessionSteerParams, SessionStopParams, SessionStopResult, SessionSummary,
    SystemInfoResult, SystemPingResult, SystemProcessTerminateParams,
    SystemResourcesSnapshotParams, SystemShutdownParams, SystemShutdownResult,
    WorkflowCancelParams, WorkflowCancelResult, WorkflowEdge, WorkflowEdgeKind, WorkflowListParams,
    WorkflowListResult, WorkflowNode, WorkflowNodeTone, WorkflowRunParams, WorkflowRunResult,
    WorkflowStatusParams, WorkflowStatusResult, WorkspaceCreateParams, WorkspaceDeleteParams,
    WorkspaceDeleteResult, WorkspaceListResult, WorkspaceRebindParams, WorkspaceRecord,
    WorkspaceUpdateLayoutParams, WorkspaceUpdateLayoutResult, WorktreeCreateParams,
    WorktreeDiffParams, WorktreeListParams, WorktreeListResult, WorktreeRemoveParams,
    WorktreeRemoveResult, rpc_methods,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::secrets::{SecretStoreError, SecretString, validate_provider_id};
use nexum_core::security::{validate_confined_workdir, validate_workspace_root};
use nexum_harness::config::{HarnessRepository, validate_harness_config};
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::ports::HarnessError;
use nexum_harness::prompt::{PromptBuildInput, build_system_prompt, resolve_model_route};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::value::RawValue;

use crate::orchestrator::{OrchestratorError, path_is_within, paths_equal};
use crate::{AppState, ShutdownMode, auth};

const MAX_DOCK_LAYOUT_BYTES: usize = 1024 * 1024;
const DEFAULT_SESSION_EVENTS_LIMIT: u32 = 2000;
const DEFAULT_SEARCH_LIMIT: u32 = 50;

enum RpcOutput {
    Value(Value),
    Raw(Box<RawValue>),
}

impl RpcOutput {
    fn into_value(self) -> Result<Value, RpcError> {
        match self {
            Self::Value(value) => Ok(value),
            Self::Raw(raw) => serde_json::from_str(raw.get()).map_err(|err| {
                RpcError::new(
                    ErrorCode::InternalError,
                    format!("failed to parse raw RPC output: {err}"),
                )
            }),
        }
    }
}

#[derive(Serialize)]
struct RawJsonRpcSuccessResponse<'a> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: &'a RawValue,
}

#[derive(Debug)]
pub(crate) struct RpcError {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
}

impl RpcError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<OrchestratorError> for RpcError {
    fn from(err: OrchestratorError) -> Self {
        Self {
            code: err.code,
            message: err.message,
        }
    }
}

impl From<nexum_storage::StorageError> for RpcError {
    fn from(err: nexum_storage::StorageError) -> Self {
        Self {
            code: err.error_code(),
            message: err.to_string(),
        }
    }
}

impl From<nexum_core::security::SecurityError> for RpcError {
    fn from(err: nexum_core::security::SecurityError) -> Self {
        Self {
            code: err.error_code(),
            message: err.to_string(),
        }
    }
}

impl From<nexum_drivers::worktree::WorktreeError> for RpcError {
    fn from(err: nexum_drivers::worktree::WorktreeError) -> Self {
        Self {
            code: err.error_code(),
            message: err.to_string(),
        }
    }
}

impl From<nexum_drivers::pty::PtyError> for RpcError {
    fn from(err: nexum_drivers::pty::PtyError) -> Self {
        Self {
            code: err.error_code(),
            message: err.to_string(),
        }
    }
}

impl From<HarnessError> for RpcError {
    fn from(err: HarnessError) -> Self {
        Self {
            code: err.error_code(),
            message: err.to_string(),
        }
    }
}

impl From<nexum_core::driver::DriverError> for RpcError {
    fn from(err: nexum_core::driver::DriverError) -> Self {
        Self {
            code: err.error_code(),
            message: err.to_string(),
        }
    }
}

impl From<SecretStoreError> for RpcError {
    fn from(err: SecretStoreError) -> Self {
        let code = match err {
            SecretStoreError::BackendUnavailable(_) => ErrorCode::SecretStoreUnavailable,
            SecretStoreError::NotFound(_) => ErrorCode::SecretNotConfigured,
            SecretStoreError::InvalidProviderId(_) => ErrorCode::InvalidParams,
            SecretStoreError::Internal(_) => ErrorCode::InternalError,
        };
        Self {
            code,
            message: err.to_string(),
        }
    }
}

/// `POST /api/rpc` エンドポイント。
pub(crate) async fn handle_rpc(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<JsonRpcRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let auth_ctx =
        match auth::authenticate_http_request(&state, Some(peer_addr), &headers, &Method::POST)
            .await
        {
            Ok(ctx) => ctx,
            Err(rejection) => {
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    rejection.error_code(),
                    rejection.message(),
                    None,
                );
                return (rejection.status_code(), Json(resp)).into_response();
            }
        };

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

    let result = dispatch_method(&state, &auth_ctx, &req.method, req.params).await;
    match result {
        Ok(RpcOutput::Value(value)) => {
            (StatusCode::OK, Json(JsonRpcResponse::ok(req.id, value))).into_response()
        }
        Ok(RpcOutput::Raw(raw)) => {
            let envelope = RawJsonRpcSuccessResponse {
                jsonrpc: JSONRPC_VERSION,
                id: &req.id,
                result: raw.as_ref(),
            };
            match serde_json::to_vec(&envelope) {
                Ok(body) => (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    )],
                    body,
                )
                    .into_response(),
                Err(err) => {
                    let resp = JsonRpcResponse::err(
                        req.id,
                        ErrorCode::InternalError,
                        format!("failed to serialize raw response: {err}"),
                        None,
                    );
                    (StatusCode::OK, Json(resp)).into_response()
                }
            }
        }
        Err(err) => (
            StatusCode::OK,
            Json(JsonRpcResponse::err(req.id, err.code, err.message, None)),
        )
            .into_response(),
    }
}

/// ピア WS トンネル経由で受信した RPC を、厳格アローリスト + ループ防止付きでローカル実行する。
pub(crate) async fn dispatch_local_peer_rpc(
    state: &Arc<AppState>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    if !crate::peer_group::is_allowed_peer_rpc_method(method) {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            format!("method '{method}' is not allowed over peer tunnel"),
        ));
    }
    dispatch_method_core(state, &auth::AuthContext::Loopback, method, params)
        .await?
        .into_value()
}

fn require_loopback_peer_group_admin(
    auth_ctx: &auth::AuthContext,
    method: &str,
) -> Result<(), RpcError> {
    if !matches!(auth_ctx, auth::AuthContext::Loopback) {
        return Err(RpcError::new(
            ErrorCode::Unauthorized,
            format!("{method} is only permitted from loopback"),
        ));
    }
    Ok(())
}

async fn dispatch_method(
    state: &Arc<AppState>,
    auth_ctx: &auth::AuthContext,
    method: &str,
    params: Option<Value>,
) -> Result<RpcOutput, RpcError> {
    if let Some((target_peer_id, rewritten_params)) =
        crate::peer_group::extract_and_rewrite_peer_rpc_params(method, &params)?
    {
        let raw_result = state
            .peer_group
            .forward_rpc(state, &target_peer_id, method, rewritten_params)
            .await?;
        return crate::peer_group::rescope_peer_rpc_result(&target_peer_id, raw_result)
            .map(RpcOutput::Value);
    }

    // v1.6: デスクトップ PC グループ接続（ローカル管理 RPC のみ。ピアトンネルからは到達不可）
    match method {
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_STATUS => {
            return to_json_value(state.peer_group.rpc_status(state).await?).map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_CREATE => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(
                state
                    .peer_group
                    .rpc_create(state, parse_params(params)?)
                    .await?,
            )
            .map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_UPDATE_SETTINGS => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(
                state
                    .peer_group
                    .rpc_update_settings(state, parse_params(params)?)
                    .await?,
            )
            .map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_CREATE_INVITE => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(
                state
                    .peer_group
                    .rpc_create_invite(state, parse_optional_params(params)?)
                    .await?,
            )
            .map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_JOIN => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(
                state
                    .peer_group
                    .rpc_join(state, parse_params(params)?)
                    .await?,
            )
            .map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_LEAVE => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(state.peer_group.rpc_leave(state).await?).map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_REVOKE_MEMBER => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(
                state
                    .peer_group
                    .rpc_revoke_member(state, parse_params(params)?)
                    .await?,
            )
            .map(RpcOutput::Value);
        }
        nexum_contracts::peer_group::rpc_methods::PEER_GROUP_RECONNECT => {
            require_loopback_peer_group_admin(auth_ctx, method)?;
            return to_json_value(state.peer_group.rpc_reconnect(state).await?)
                .map(RpcOutput::Value);
        }
        _ => {}
    }

    dispatch_method_core(state, auth_ctx, method, params).await
}

async fn dispatch_method_core(
    state: &Arc<AppState>,
    auth_ctx: &auth::AuthContext,
    method: &str,
    params: Option<Value>,
) -> Result<RpcOutput, RpcError> {
    if method == "session.events" {
        return handle_session_events(state, parse_params(params)?).await;
    }
    dispatch_value_method(state, auth_ctx, method, params)
        .await
        .map(RpcOutput::Value)
}

async fn dispatch_value_method(
    state: &Arc<AppState>,
    auth_ctx: &auth::AuthContext,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    match method {
        // M0 システム制御
        "system.ping" => to_json_value(SystemPingResult {
            pong: true,
            server_time_ms: unix_time_ms(),
        }),
        "system.info" => to_json_value(SystemInfoResult {
            app_name: state.brand.app_name.clone(),
            daemon_name: state.brand.daemon_name.clone(),
            version: state.version.clone(),
            pid: std::process::id(),
            uptime_ms: state.uptime_ms(),
        }),
        "system.shutdown" => {
            if !matches!(auth_ctx, auth::AuthContext::Loopback) {
                return Err(RpcError::new(
                    ErrorCode::PermissionDenied,
                    "system.shutdown is only permitted from loopback",
                ));
            }
            let parsed: SystemShutdownParams = parse_optional_params(params)?;
            let mode = if parsed.preserve_workers == Some(true) {
                ShutdownMode::PreserveWorkers
            } else {
                ShutdownMode::TerminateWorkers
            };
            let shutdown_tx = state.shutdown_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = shutdown_tx.send(Some(mode));
            });
            to_json_value(SystemShutdownResult {
                shutting_down: true,
            })
        }
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT => {
            handle_system_resources_snapshot(state, parse_optional_params(params)?).await
        }
        rpc_methods::SYSTEM_PROCESS_TERMINATE => {
            handle_system_process_terminate(state, parse_params(params)?).await
        }

        // ワークスペース管理
        "workspace.list" => handle_workspace_list(state).await,
        "workspace.create" => handle_workspace_create(state, parse_params(params)?).await,
        "workspace.delete" => handle_workspace_delete(state, parse_params(params)?).await,
        rpc_methods::WORKSPACE_REBIND => {
            // リモート利用者にホストのローカルパスを付け替えさせない。
            require_loopback(auth_ctx, rpc_methods::WORKSPACE_REBIND)?;
            handle_workspace_rebind(state, parse_params(params)?).await
        }
        "workspace.update_layout" => {
            handle_workspace_update_layout(state, parse_params(params)?).await
        }

        // Git worktree 管理
        "worktree.list" => handle_worktree_list(state, parse_params(params)?).await,
        "worktree.create" => handle_worktree_create(state, parse_params(params)?).await,
        "worktree.remove" => handle_worktree_remove(state, parse_params(params)?).await,
        "worktree.diff" => handle_worktree_diff(state, parse_params(params)?).await,

        // Attention Inbox 管理
        "attention.list" => handle_attention_list(state, parse_optional_params(params)?).await,
        "attention.resolve" => handle_attention_resolve(state, parse_params(params)?).await,
        "attention.dismiss" => handle_attention_dismiss(state, parse_params(params)?).await,
        "attention.create_task" => handle_attention_create_task(state, parse_params(params)?).await,

        // Visual Workflow Canvas 管理
        "canvas.get_graph" => handle_canvas_get_graph(state, parse_params(params)?).await,
        "canvas.save_layout" => handle_canvas_save_layout(state, parse_params(params)?).await,

        // ドライバー一覧
        "driver.list" => {
            let drivers = state.drivers.list_descriptors().await;
            to_json_value(DriverListResult { drivers })
        }

        // v1.6 プロバイダー接続設定・ライブ検出・利用可能モデルカタログ
        rpc_methods::PROVIDER_CONNECTIONS_LIST => {
            handle_provider_connections_list(state, auth_ctx).await
        }
        rpc_methods::PROVIDER_CONNECTIONS_REFRESH => {
            require_loopback(auth_ctx, rpc_methods::PROVIDER_CONNECTIONS_REFRESH)?;
            handle_provider_connections_refresh(state, parse_optional_params(params)?).await
        }
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE => {
            require_loopback(auth_ctx, rpc_methods::PROVIDER_CONNECTIONS_UPDATE)?;
            handle_provider_connection_update(state, parse_params(params)?).await
        }
        rpc_methods::PROVIDER_CONNECTIONS_TEST => {
            require_loopback(auth_ctx, rpc_methods::PROVIDER_CONNECTIONS_TEST)?;
            handle_provider_connection_test(state, parse_params(params)?).await
        }
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE_CLI => {
            require_loopback(auth_ctx, rpc_methods::PROVIDER_CONNECTIONS_UPDATE_CLI)?;
            crate::provider_connections::handle_update_cli(state, parse_params(params)?).await
        }

        // セッション管理
        "session.list" => handle_session_list(state, parse_optional_params(params)?).await,
        "session.create" => handle_session_create(state, parse_params(params)?).await,
        "session.send_turn" => handle_session_send_turn(state, parse_params(params)?).await,
        rpc_methods::SESSION_STEER => handle_session_steer(state, parse_params(params)?).await,
        "session.cancel_turn" => handle_session_cancel_turn(state, parse_params(params)?).await,
        "session.stop" => handle_session_stop(state, parse_params(params)?).await,
        rpc_methods::SESSION_RESTART => handle_session_restart(state, parse_params(params)?).await,
        "session.search" => handle_session_search(state, parse_params(params)?).await,

        // ローカル PTY 管理
        "pty.create" => handle_pty_create(state, parse_params(params)?).await,
        "pty.list" => handle_pty_list(state, parse_optional_params(params)?),
        "pty.resize" => handle_pty_resize(state, parse_params(params)?).await,
        "pty.kill" => handle_pty_kill(state, parse_params(params)?).await,

        // M3: ハーネス管理・Prompt Inspector
        "harness.list" => handle_harness_list(state, parse_optional_params(params)?).await,
        "harness.get" => handle_harness_get(state, parse_params(params)?).await,
        "harness.save" => handle_harness_save(state, parse_params(params)?).await,
        "harness.delete" => handle_harness_delete(state, parse_params(params)?).await,
        "harness.inspect_prompt" => {
            handle_harness_inspect_prompt(state, parse_params(params)?).await
        }

        // M3: プロバイダ API キー管理（平文非返却・DB 非保存）
        "secret.set_provider_key" => {
            handle_secret_set_provider_key(state, parse_params(params)?).await
        }
        "secret.list_provider_keys" => {
            handle_secret_list_provider_keys(state, parse_optional_params(params)?).await
        }
        "secret.delete_provider_key" => {
            handle_secret_delete_provider_key(state, parse_params(params)?).await
        }

        // M3: ステージ DAG ワークフロー
        "workflow.run" => handle_workflow_run(state, parse_params(params)?).await,
        "workflow.status" => handle_workflow_status(state, parse_params(params)?).await,
        "workflow.list" => handle_workflow_list(state, parse_params(params)?).await,
        "workflow.cancel" => handle_workflow_cancel(state, parse_params(params)?).await,

        // M3: 手動コンパクション & 履歴
        "session.compact" => handle_session_compact(state, parse_params(params)?).await,
        "session.compactions" => handle_session_compactions(state, parse_params(params)?).await,

        _ => {
            if let Some(v15_result) =
                crate::rpc_v15::try_dispatch_v15_method(state, method, params.clone()).await
            {
                v15_result
            } else if let Some(fs_result) = crate::fs_browser::try_dispatch_fs_browser_method(
                state,
                auth_ctx,
                method,
                params.clone(),
            )
            .await
            {
                fs_result
            } else if let Some(glossary_result) = crate::glossary::try_dispatch_glossary_method(
                state,
                auth_ctx,
                method,
                params.clone(),
            )
            .await
            {
                glossary_result
            } else if let Some(m5_result) =
                crate::rpc_m5::try_dispatch_m5_method(state, auth_ctx, method, params.clone()).await
            {
                m5_result
            } else if let Some(m4_result) =
                crate::rpc_m4::try_dispatch_m4_method(state, method, params).await
            {
                m4_result
            } else {
                Err(RpcError::new(
                    ErrorCode::MethodNotFound,
                    format!("method not found: {method}"),
                ))
            }
        }
    }
}

async fn handle_system_resources_snapshot(
    state: &Arc<AppState>,
    params: SystemResourcesSnapshotParams,
) -> Result<Value, RpcError> {
    let result = state.resource_monitor.snapshot(state, params).await?;
    to_json_value(result)
}

async fn handle_system_process_terminate(
    state: &Arc<AppState>,
    params: SystemProcessTerminateParams,
) -> Result<Value, RpcError> {
    let result = state
        .resource_monitor
        .terminate_managed_process(state, params)
        .await?;
    to_json_value(result)
}

async fn handle_workspace_list(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let mut workspaces = state.storage.list_workspaces().await?;
    for ws in &mut workspaces {
        mark_root_missing(ws).await;
    }
    to_json_value(WorkspaceListResult { workspaces })
}

/// ルートディレクトリが消失していれば `root_missing` を立て、存在すれば外す。
/// Scratch は利用時に自動再作成されるため消失扱いにしない。
pub(crate) async fn mark_root_missing(ws: &mut WorkspaceRecord) {
    ws.root_missing =
        (!ws.is_scratch_workspace() && !is_existing_dir(&ws.root_path).await).then_some(true);
}

pub(crate) async fn is_existing_dir(path: &str) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// 消失したワークスペースのルートを既存ディレクトリへ付け替え、配下セッションの実行先も更新する。
async fn handle_workspace_rebind(
    state: &Arc<AppState>,
    params: WorkspaceRebindParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    if workspace.is_scratch_workspace() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "scratch workspace cannot be rebound",
        ));
    }

    let canonical = validate_workspace_root(Path::new(&params.new_root_path))?;
    let root_path_str = canonical.to_string_lossy().into_owned();
    ensure_workspace_idle(state, &params.workspace_id, "rebinding").await?;
    // 判定後に開始したターンを巻き込まないよう、アイドルなランタイムだけを破棄する。
    if !state
        .orchestrator
        .shutdown_idle_workspace_sessions(&params.workspace_id)
        .await
    {
        return Err(running_sessions_conflict(&params.workspace_id, "rebinding"));
    }

    let is_git_repo = state
        .worktrees
        .is_git_repository(&canonical)
        .await
        .unwrap_or(false);
    let new_name = if params.update_name == Some(true) {
        canonical
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        None
    };

    let existing_dirs = collect_rebind_existing_dirs(state, &workspace, &root_path_str).await?;
    let (rebound, sessions) = state
        .storage
        .rebind_workspace(
            &params.workspace_id,
            &root_path_str,
            is_git_repo,
            new_name.as_deref(),
            &existing_dirs,
            unix_time_ms(),
        )
        .await?;

    // DB 更新までの間に旧ディレクトリで起動したアイドルランタイムも破棄し、次回ターンで新ルートから起動させる。
    state
        .orchestrator
        .shutdown_idle_workspace_sessions(&params.workspace_id)
        .await;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::WorkspaceUpdated {
                workspace: rebound.clone(),
            },
        )
        .await;
    for session in sessions {
        let session_id = session.session_id.clone();
        let _ = state
            .events
            .publish_daemon_event(
                Some(&session_id),
                DaemonEvent::SessionUpdated {
                    session: Box::new(session),
                },
            )
            .await;
    }
    state
        .orchestrator
        .sync_workspace_roots_to_active_workers()
        .await;

    to_json_value(rebound)
}

/// 再割り当て対象セッションの付け替え候補とワークツリーのうち、実在するディレクトリを
/// SQLite の書込みトランザクション外で非同期に判定する。
async fn collect_rebind_existing_dirs(
    state: &Arc<AppState>,
    workspace: &WorkspaceRecord,
    new_root: &str,
) -> Result<HashSet<String>, RpcError> {
    let old_root = workspace.root_path.as_str();
    let sessions = state
        .storage
        .list_sessions(Some(&workspace.workspace_id))
        .await?;
    let mut candidates = HashSet::new();
    for session in sessions {
        if let ExecutionTarget::Local { working_dir } = &session.target {
            candidates.insert(nexum_storage::rebased_working_dir(
                working_dir,
                old_root,
                new_root,
            ));
        }
        if let Some(worktree) = session.worktree_path {
            candidates.insert(worktree);
        }
    }
    let mut existing = HashSet::new();
    for candidate in candidates {
        if is_existing_dir(&candidate).await {
            existing.insert(candidate);
        }
    }
    Ok(existing)
}

fn running_sessions_conflict(workspace_id: &str, action: &str) -> RpcError {
    RpcError::new(
        ErrorCode::Conflict,
        format!("workspace {workspace_id} has running sessions; stop them before {action}"),
    )
}

/// 稼働中セッション・ワークフロー・PTY があるワークスペースへの操作を拒否する。
async fn ensure_workspace_idle(
    state: &Arc<AppState>,
    workspace_id: &str,
    action: &str,
) -> Result<(), RpcError> {
    if state
        .orchestrator
        .has_running_session_in_workspace(workspace_id)
        .await
    {
        return Err(running_sessions_conflict(workspace_id, action));
    }
    if state
        .workflows
        .has_active_workflow_in_workspace(workspace_id)
        .await?
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "workspace {workspace_id} has active workflow runs; cancel them before {action}"
            ),
        ));
    }
    if state
        .pty_manager
        .list_ptys(Some(workspace_id))
        .iter()
        .any(|pty| pty.alive)
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "workspace {workspace_id} has active PTY terminals; close them before {action}"
            ),
        ));
    }
    Ok(())
}

/// Scratch（ワークスペースなし）用の一時ワークスペース ID 定数。
pub const SCRATCH_WORKSPACE_ID: &str = "ws_scratch";
const SCRATCH_WORKSPACE_ALIAS: &str = "__scratch__";
const SCRATCH_WORKSPACE_DEFAULT_NAME: &str = "ワークスペースなし";

/// Scratch（ワークスペースなし）用の一時ワークスペースを冪等に取得または作成する。
pub async fn ensure_scratch_workspace(state: &AppState) -> Result<WorkspaceRecord, RpcError> {
    if let Some(existing) = state.storage.get_scratch_workspace().await? {
        let _ = tokio::fs::create_dir_all(&existing.root_path).await;
        return Ok(existing);
    }

    let scratch_dir = state.data_dir.join("scratch-workspace");
    tokio::fs::create_dir_all(&scratch_dir)
        .await
        .map_err(|err| {
            RpcError::new(
                ErrorCode::InternalError,
                format!("failed to create scratch workspace directory: {err}"),
            )
        })?;

    let canonical = validate_workspace_root(&scratch_dir)?;
    let root_path_str = canonical.to_string_lossy().into_owned();

    if let Some(existing_by_path) = state
        .storage
        .get_workspace_by_root_path(&root_path_str)
        .await?
        && existing_by_path.is_scratch_workspace()
    {
        return Ok(existing_by_path);
    }

    let workspace_id = match state.storage.get_workspace(SCRATCH_WORKSPACE_ID).await? {
        Some(existing) if existing.is_scratch_workspace() => return Ok(existing),
        Some(_) => new_id("ws"),
        None => SCRATCH_WORKSPACE_ID.to_owned(),
    };

    let now = unix_time_ms();
    let record = WorkspaceRecord {
        workspace_id,
        name: SCRATCH_WORKSPACE_DEFAULT_NAME.to_owned(),
        root_path: root_path_str,
        is_git_repo: false,
        dock_layout_json: None,
        sort_order: -1,
        is_collapsed: false,
        is_scratch: Some(true),
        root_missing: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let persisted = match state.storage.create_workspace(&record).await {
        Ok(ws) => ws,
        Err(err) => {
            // 同時呼び出しのレース時は既存 Scratch ワークスペースを再取得して冪等に解決する。
            if let Some(existing) = state.storage.get_scratch_workspace().await? {
                return Ok(existing);
            }
            return Err(err.into());
        }
    };

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::WorkspaceUpdated {
                workspace: persisted.clone(),
            },
        )
        .await;
    state
        .orchestrator
        .sync_workspace_roots_to_active_workers()
        .await;

    Ok(persisted)
}

async fn handle_workspace_create(
    state: &Arc<AppState>,
    params: WorkspaceCreateParams,
) -> Result<Value, RpcError> {
    if params.is_scratch == Some(true) && params.root_path.trim().is_empty() {
        let scratch = ensure_scratch_workspace(state).await?;
        return to_json_value(scratch);
    }

    let canonical = validate_workspace_root(Path::new(&params.root_path))?;
    let root_path_str = canonical.to_string_lossy().into_owned();
    let is_git_repo = state
        .worktrees
        .is_git_repository(&canonical)
        .await
        .unwrap_or(false);

    let name = params
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            canonical
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| root_path_str.clone());

    let now = unix_time_ms();
    let record = WorkspaceRecord {
        workspace_id: new_id("ws"),
        name,
        root_path: root_path_str,
        is_git_repo,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        is_scratch: params.is_scratch,
        root_missing: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let persisted = state.storage.create_workspace(&record).await?;
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::WorkspaceUpdated {
                workspace: persisted.clone(),
            },
        )
        .await;
    state
        .orchestrator
        .sync_workspace_roots_to_active_workers()
        .await;

    to_json_value(persisted)
}

async fn handle_workspace_delete(
    state: &Arc<AppState>,
    params: WorkspaceDeleteParams,
) -> Result<Value, RpcError> {
    let workspace = state.storage.get_workspace(&params.workspace_id).await?;
    if workspace.is_none() {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("workspace not found: {}", params.workspace_id),
        ));
    }

    ensure_workspace_idle(state, &params.workspace_id, "deleting").await?;

    state
        .orchestrator
        .shutdown_workspace_sessions(&params.workspace_id)
        .await;

    // ワークスペース配下の全稼働/待機リースを解放し、LeaseFenceObserver 経由で SSH/トンネルを即時切断する。
    crate::m4::release_leases_for_workspace(
        &state.lease_engine,
        &state.ledger,
        &state.events,
        &params.workspace_id,
        "workspace deleted",
    )
    .await;

    // 削除対象ワークスペース限定の remote_targets / db_profiles を事前収集する。
    let ws_targets: Vec<_> = state
        .ledger
        .list_remote_targets(Some(&params.workspace_id))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.workspace_id.as_deref() == Some(params.workspace_id.as_str()))
        .collect();
    let ws_db_profiles = state
        .storage
        .list_db_profiles(&params.workspace_id)
        .await
        .unwrap_or_default();

    let deleted = state.storage.delete_workspace(&params.workspace_id).await?;
    if deleted {
        for target in &ws_targets {
            // PostgreSQL 共有モードでは SQLite の ON DELETE CASCADE が効かないため明示削除して孤児を防止する。
            let _ = state.ledger.delete_remote_target(&target.target_id).await;
            crate::rpc_m4::cleanup_remote_target_secrets(state, target);
        }
        for profile in &ws_db_profiles {
            if let Some(key_ref) = profile.password_keyring_ref.as_deref() {
                let _ = state.secret_store.delete_provider_key(key_ref);
            }
            let _ = state.secret_store.delete_provider_key(
                &crate::m4::db_profile_password_keyring_ref(&profile.profile_id),
            );
        }
        for pty in state.pty_manager.list_ptys(Some(&params.workspace_id)) {
            if !pty.alive {
                state.pty_manager.remove_exited_pty(&pty.pty_id);
            }
        }
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::WorkspaceDeleted {
                    workspace_id: params.workspace_id,
                },
            )
            .await;
        state
            .orchestrator
            .sync_workspace_roots_to_active_workers()
            .await;
    }

    to_json_value(WorkspaceDeleteResult { deleted })
}

async fn handle_workspace_update_layout(
    state: &Arc<AppState>,
    params: WorkspaceUpdateLayoutParams,
) -> Result<Value, RpcError> {
    if params.dock_layout_json.len() > MAX_DOCK_LAYOUT_BYTES {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("dock_layout_json exceeds maximum {MAX_DOCK_LAYOUT_BYTES} bytes"),
        ));
    }

    serde_json::from_str::<Value>(&params.dock_layout_json).map_err(|err| {
        RpcError::new(
            ErrorCode::InvalidParams,
            format!("dock_layout_json is not valid JSON: {err}"),
        )
    })?;

    let updated = state
        .storage
        .update_workspace_layout(
            &params.workspace_id,
            &params.dock_layout_json,
            unix_time_ms(),
        )
        .await?;
    if !updated {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("workspace not found: {}", params.workspace_id),
        ));
    }

    if let Some(workspace) = state.storage.get_workspace(&params.workspace_id).await? {
        let _ = state
            .events
            .publish_daemon_event(None, DaemonEvent::WorkspaceUpdated { workspace })
            .await;
    }

    to_json_value(WorkspaceUpdateLayoutResult { updated })
}

async fn handle_worktree_list(
    state: &Arc<AppState>,
    params: WorktreeListParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let listed = state
        .worktrees
        .list_worktrees(Path::new(&workspace.root_path))
        .await?;
    // 外部で削除された（prunable な）ワークツリーは一覧から除き、UI に消失として扱わせる。
    let mut worktrees = Vec::with_capacity(listed.len());
    for worktree in listed {
        if is_existing_dir(&worktree.path).await {
            worktrees.push(worktree);
        }
    }
    to_json_value(WorktreeListResult { worktrees })
}

async fn handle_worktree_create(
    state: &Arc<AppState>,
    params: WorktreeCreateParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let created = state
        .worktrees
        .create_worktree(
            Path::new(&workspace.root_path),
            &state.worktrees_root(),
            &workspace.workspace_id,
            &params.branch,
            params.base_ref.as_deref(),
            params.create_branch,
        )
        .await?;
    to_json_value(created)
}

async fn handle_worktree_remove(
    state: &Arc<AppState>,
    params: WorktreeRemoveParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let target_path = Path::new(&params.worktree_path);

    if state
        .orchestrator
        .has_running_session_in_path(&workspace.workspace_id, target_path)
        .await
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            "worktree has running sessions; stop them before removing",
        ));
    }

    let has_alive_pty_in_wt = state
        .pty_manager
        .list_ptys(Some(&workspace.workspace_id))
        .iter()
        .any(|pty| pty.alive && path_is_within(Path::new(&pty.cwd), target_path));
    if has_alive_pty_in_wt {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            "worktree has active PTY terminals; close them before removing",
        ));
    }

    // アイドル常駐中の LiveSession が対象 worktree のディレクトリハンドルを保持している場合に備え、
    // git worktree remove 実行前にシャットダウン・回収する（稼働中セッションがあれば Conflict）。
    state
        .orchestrator
        .shutdown_sessions_in_path(&workspace.workspace_id, target_path)
        .await?;

    state
        .worktrees
        .remove_worktree(
            Path::new(&workspace.root_path),
            &state.worktrees_root(),
            &workspace.workspace_id,
            target_path,
            params.force,
        )
        .await?;

    to_json_value(WorktreeRemoveResult { removed: true })
}

async fn handle_worktree_diff(
    state: &Arc<AppState>,
    params: WorktreeDiffParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let target_path = match params.worktree_path.as_deref() {
        Some(raw_path) => {
            let worktrees = state
                .worktrees
                .list_worktrees(Path::new(&workspace.root_path))
                .await?;
            let matched = worktrees
                .iter()
                .find(|wt| paths_equal(Path::new(raw_path), Path::new(&wt.path)))
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::PathDenied,
                        format!("worktree_path is not a registered worktree: {raw_path}"),
                    )
                })?;
            PathBuf::from(&matched.path)
        }
        None => PathBuf::from(&workspace.root_path),
    };

    let diff = state
        .worktrees
        .diff_worktree(&target_path, params.staged)
        .await?;
    to_json_value(diff)
}

async fn handle_attention_list(
    state: &Arc<AppState>,
    params: AttentionListParams,
) -> Result<Value, RpcError> {
    let items = state
        .storage
        .list_attention_items(
            params.workspace_id.as_deref(),
            params.session_id.as_deref(),
            params.status,
            params.limit.unwrap_or(0),
        )
        .await?;
    to_json_value(AttentionListResult { items })
}

async fn handle_attention_resolve(
    state: &Arc<AppState>,
    params: AttentionResolveParams,
) -> Result<Value, RpcError> {
    let decision_snapshot = params.decision.clone();
    let approved_gate = matches!(
        &params.decision,
        AttentionDecision::Approve | AttentionDecision::ApproveAlways
    ) || matches!(
        &params.decision,
        AttentionDecision::SelectOption { option_id } if option_id == "approve"
    );
    let item = state
        .orchestrator
        .resolve_attention(&params.attention_id, params.decision)
        .await?;
    if item.kind == AttentionKind::StageOrBudgetGate {
        state
            .workflows
            .notify_gate_decision(&item.attention_id, approved_gate)
            .await;
    }
    crate::rpc_m4::handle_m4_attention_resolved(state, &item, &decision_snapshot).await?;
    to_json_value(AttentionResolveResult { item })
}

async fn handle_attention_dismiss(
    state: &Arc<AppState>,
    params: AttentionDismissParams,
) -> Result<Value, RpcError> {
    let reason_snapshot = params.reason.clone();
    let item = state
        .orchestrator
        .dismiss_attention(&params.attention_id, params.reason)
        .await?;
    if item.kind == AttentionKind::StageOrBudgetGate {
        state
            .workflows
            .notify_gate_decision(&item.attention_id, false)
            .await;
    }
    crate::rpc_m4::handle_m4_attention_dismissed(state, &item, reason_snapshot).await;
    to_json_value(AttentionDismissResult { item })
}

async fn handle_attention_create_task(
    state: &Arc<AppState>,
    params: AttentionCreateTaskParams,
) -> Result<Value, RpcError> {
    let item = state.orchestrator.create_attention_task(params).await?;
    to_json_value(AttentionCreateTaskResult { item })
}

async fn handle_canvas_get_graph(
    state: &Arc<AppState>,
    params: CanvasGetGraphParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let sessions = state
        .storage
        .list_sessions(Some(&workspace.workspace_id))
        .await?;
    let pending_attentions = state
        .storage
        .list_attention_items(
            Some(&workspace.workspace_id),
            None,
            Some(AttentionStatus::Pending),
            1000,
        )
        .await?;
    let mut edges = state
        .storage
        .list_workflow_edges(&workspace.workspace_id)
        .await?;
    let layout = state
        .storage
        .get_canvas_layout(&workspace.workspace_id)
        .await?;

    // pending_attentions は優先度ソート済みのため、セッションごとの先頭要素が最優先 active_attention_id となる。
    let mut session_attentions: HashMap<&str, (Option<String>, u32)> = HashMap::new();
    for item in &pending_attentions {
        let entry = session_attentions
            .entry(item.session_id.as_str())
            .or_insert_with(|| (None, 0));
        if entry.0.is_none() {
            entry.0 = Some(item.attention_id.clone());
        }
        entry.1 = entry.1.saturating_add(1);
    }

    let lease_badges =
        crate::rpc_m4::build_session_lease_badges(state, &workspace.workspace_id).await;

    let mut nodes = Vec::with_capacity(sessions.len());
    let mut session_ids = HashSet::with_capacity(sessions.len());
    for session in &sessions {
        if session.driver_id == "system" {
            continue;
        }
        session_ids.insert(session.session_id.as_str());
        let (active_attention_id, pending_attention_count) = session_attentions
            .get(session.session_id.as_str())
            .cloned()
            .unwrap_or((None, 0));

        let lease_badge = lease_badges.get(&session.session_id).cloned();
        let base_tone = match session.status {
            SessionStatus::Running => WorkflowNodeTone::Running,
            SessionStatus::Error => WorkflowNodeTone::Error,
            SessionStatus::Idle | SessionStatus::Stopped => WorkflowNodeTone::Done,
        };
        let tone = crate::rpc_m4::resolve_node_tone_with_lease(
            base_tone,
            pending_attention_count,
            lease_badge.as_ref(),
        );

        nodes.push(WorkflowNode {
            node_id: session.session_id.clone(),
            node_type: "session".to_owned(),
            session_id: Some(session.session_id.clone()),
            title: session.title.clone(),
            subtitle: Some(session.driver_id.clone()),
            tone,
            session_status: session.status,
            worktree_path: session.worktree_path.clone(),
            active_attention_id,
            pending_attention_count,
            position: layout
                .as_ref()
                .and_then(|l| l.positions.get(&session.session_id).copied()),
            lease_badge,
        });
    }

    let mut existing_edges: HashSet<(String, String, u8)> = edges
        .iter()
        .map(|edge| {
            (
                edge.source_node_id.clone(),
                edge.target_node_id.clone(),
                workflow_edge_kind_key(edge.kind),
            )
        })
        .collect();

    for session in &sessions {
        if let Some(parent_id) = session.parent_session_id.as_deref()
            && parent_id != session.session_id
            && session_ids.contains(parent_id)
            && existing_edges.insert((
                parent_id.to_owned(),
                session.session_id.clone(),
                workflow_edge_kind_key(WorkflowEdgeKind::ParentChild),
            ))
        {
            edges.push(WorkflowEdge {
                edge_id: format!("derived:{parent_id}:{}", session.session_id),
                workspace_id: workspace.workspace_id.clone(),
                source_node_id: parent_id.to_owned(),
                target_node_id: session.session_id.clone(),
                kind: WorkflowEdgeKind::ParentChild,
                label: None,
                created_at_ms: session.created_at_ms,
            });
        }
    }

    to_json_value(CanvasGetGraphResult {
        workspace_id: workspace.workspace_id,
        nodes,
        edges,
        layout,
    })
}

fn workflow_edge_kind_key(kind: WorkflowEdgeKind) -> u8 {
    match kind {
        WorkflowEdgeKind::ParentChild => 0,
        WorkflowEdgeKind::StageDependency => 1,
    }
}

async fn handle_canvas_save_layout(
    state: &Arc<AppState>,
    params: CanvasSaveLayoutParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let layout = CanvasLayout {
        workspace_id: workspace.workspace_id,
        positions: params.positions,
        viewport: params.viewport,
        updated_at_ms: unix_time_ms(),
    };
    let saved = state.storage.upsert_canvas_layout(&layout).await?;
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::CanvasLayoutUpdated {
                layout: Box::new(saved.clone()),
            },
        )
        .await;
    to_json_value(CanvasSaveLayoutResult { layout: saved })
}

async fn handle_session_list(
    state: &Arc<AppState>,
    params: SessionListParams,
) -> Result<Value, RpcError> {
    let mut sessions = state
        .storage
        .list_sessions_filtered(
            params.workspace_id.as_deref(),
            params.project_id.as_deref(),
            params.include_completed.unwrap_or(true),
        )
        .await?;
    sessions.retain(|s| s.driver_id != "system");
    to_json_value(SessionListResult { sessions })
}

async fn handle_session_create(
    state: &Arc<AppState>,
    params: SessionCreateParams,
) -> Result<Value, RpcError> {
    let workspace = match params
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != SCRATCH_WORKSPACE_ALIAS)
    {
        Some(workspace_id) => get_workspace_or_not_found(state, workspace_id).await?,
        None => ensure_scratch_workspace(state).await?,
    };

    // 認証二層分離: 外部 PlanCli / Mock ドライバーへ内蔵ハーネス設定・役割を混在指定することを禁止
    if params.driver_id != BUILTIN_HARNESS_DRIVER_ID
        && (params.harness_name.is_some() || params.harness_role.is_some())
    {
        return Err(RpcError::new(
            ErrorCode::AuthBoundaryViolation,
            format!(
                "external driver '{}' must not specify harness_name or harness_role",
                params.driver_id
            ),
        ));
    }

    if !state.drivers.is_enabled(&params.driver_id) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!(
                "driver '{}' is disabled in provider connection settings",
                params.driver_id
            ),
        ));
    }

    let driver = state.drivers.get(&params.driver_id).ok_or_else(|| {
        RpcError::new(
            ErrorCode::DriverUnavailable,
            format!("driver not found: {}", params.driver_id),
        )
    })?;

    let worktree_paths: Vec<PathBuf> = if workspace.is_git_repo {
        state
            .worktrees
            .list_worktrees(Path::new(&workspace.root_path))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|wt| PathBuf::from(wt.path))
            .collect()
    } else {
        Vec::new()
    };

    let mut allowed_roots = vec![PathBuf::from(&workspace.root_path)];
    allowed_roots.extend(worktree_paths.iter().cloned());

    let validated_worktree = match params.worktree_path.as_deref() {
        Some(raw_wt) => {
            let confined = validate_confined_workdir(Path::new(raw_wt), &allowed_roots)?;
            if !worktree_paths.iter().any(|wt| paths_equal(&confined, wt)) {
                return Err(RpcError::new(
                    ErrorCode::PathDenied,
                    format!("worktree_path is not a registered worktree: {raw_wt}"),
                ));
            }
            Some(confined.to_string_lossy().into_owned())
        }
        None => None,
    };

    let effective_working_dir = match params.working_dir.as_deref() {
        Some(raw_wd) => {
            let confined = match validated_worktree.as_deref() {
                Some(wt) => {
                    let wt_roots = [PathBuf::from(wt)];
                    validate_confined_workdir(Path::new(raw_wd), &wt_roots)?
                }
                None => validate_confined_workdir(Path::new(raw_wd), &allowed_roots)?,
            };
            confined.to_string_lossy().into_owned()
        }
        None => validated_worktree
            .clone()
            .unwrap_or_else(|| workspace.root_path.clone()),
    };

    let validated_parent_session_id = match params
        .parent_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(parent_id) => {
            let parent = state.storage.get_session(parent_id).await?.ok_or_else(|| {
                RpcError::new(
                    ErrorCode::NotFound,
                    format!("parent session not found: {parent_id}"),
                )
            })?;
            if parent.workspace_id != workspace.workspace_id {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!("parent session '{parent_id}' belongs to a different workspace"),
                ));
            }
            Some(parent.session_id)
        }
        None => None,
    };

    let validated_project_id = match params
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(proj_id) => {
            if state.storage.get_project(proj_id).await?.is_none() {
                return Err(RpcError::new(
                    ErrorCode::NotFound,
                    format!("project not found: {proj_id}"),
                ));
            }
            Some(proj_id.to_owned())
        }
        None => None,
    };

    let validated_reasoning_effort =
        nexum_storage::validate_reasoning_effort(params.reasoning_effort.as_deref())?;

    let default_driver_display_name = state
        .drivers
        .display_name(&params.driver_id)
        .unwrap_or_else(|| driver.display_name().to_owned());

    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{default_driver_display_name} Session"));

    let now = unix_time_ms();
    let session_id = new_id("ses");
    let target = ExecutionTarget::Local {
        working_dir: effective_working_dir,
    };

    let summary = SessionSummary {
        session_id: session_id.clone(),
        workspace_id: workspace.workspace_id,
        driver_id: params.driver_id,
        external_session_id: params.resume_external_id.clone(),
        parent_session_id: validated_parent_session_id.clone(),
        title,
        status: SessionStatus::Idle,
        target: target.clone(),
        worktree_path: validated_worktree,
        model_override: params.model_override.clone(),
        reasoning_effort: validated_reasoning_effort,
        permission_mode: Some(params.permission_mode.unwrap_or_default()),
        project_id: validated_project_id,
        sort_order: 0,
        project_sort_order: 0,
        completed_at_ms: None,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
        harness_name: params.harness_name.clone(),
        harness_role: params.harness_role.clone(),
        workflow_run_id: params.workflow_run_id.clone(),
        workflow_stage_id: params.workflow_stage_id.clone(),
        last_error: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let persisted = state
        .storage
        .create_session(
            &summary,
            &target,
            validated_parent_session_id.as_deref(),
            params.model_override.as_deref(),
        )
        .await?;

    if let Some(parent_id) = validated_parent_session_id.as_deref() {
        state
            .orchestrator
            .record_parent_child_edge(&persisted.workspace_id, parent_id, &persisted.session_id)
            .await?;
    }

    if params.fork_session == Some(true) && params.resume_external_id.is_some() {
        state.orchestrator.mark_pending_fork(&session_id).await;
    }

    let _ = state
        .events
        .publish_daemon_event(
            Some(&persisted.session_id),
            DaemonEvent::SessionUpdated {
                session: Box::new(persisted.clone()),
            },
        )
        .await;
    state
        .orchestrator
        .sync_workspace_roots_to_active_workers()
        .await;

    if let Some(rt_mgr) = state.orchestrator.shadow_runtime_manager()
        && rt_mgr.cached_runtime_key().is_none()
    {
        tokio::spawn(async move {
            let _ = rt_mgr.ensure_staged().await;
        });
    }

    to_json_value(persisted)
}

async fn validate_and_resolve_turn_input(
    state: &Arc<AppState>,
    session_id: &str,
    prompt: &str,
    attachments: Option<Vec<nexum_contracts::PromptAttachmentInput>>,
    reasoning_effort: Option<&str>,
) -> Result<
    (
        Option<String>,
        Vec<nexum_contracts::StagedAttachment>,
        Option<String>,
    ),
    RpcError,
> {
    let attachment_inputs = attachments.unwrap_or_default();
    if prompt.trim().is_empty() && attachment_inputs.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "prompt must not be empty",
        ));
    }

    let validated_reasoning_effort = nexum_storage::validate_reasoning_effort(reasoning_effort)?;

    let (resolved_attachments, attached_context_prefix) =
        crate::rpc_v15::resolve_turn_attachments(state, session_id, &attachment_inputs).await?;

    Ok((
        validated_reasoning_effort,
        resolved_attachments,
        attached_context_prefix,
    ))
}

async fn persist_reasoning_effort_update(
    state: &Arc<AppState>,
    session_id: &str,
    effort: String,
) -> Result<(), RpcError> {
    let update_params = nexum_contracts::SessionUpdateParams {
        session_id: session_id.to_owned(),
        title: None,
        update_project: false,
        project_id: None,
        update_model: false,
        model_override: None,
        update_reasoning_effort: true,
        reasoning_effort: Some(effort),
        update_permission_mode: None,
        permission_mode: None,
        clear_worktree_path: None,
        driver_id: None,
    };
    let updated = state
        .orchestrator
        .update_session_with_runtime_sync(&update_params)
        .await?;
    let updated_session_id = updated.session_id.clone();
    let _ = state
        .events
        .publish_daemon_event(
            Some(&updated_session_id),
            DaemonEvent::SessionUpdated {
                session: Box::new(updated),
            },
        )
        .await;
    Ok(())
}

async fn handle_session_send_turn(
    state: &Arc<AppState>,
    params: SessionSendTurnParams,
) -> Result<Value, RpcError> {
    let (validated_reasoning_effort, resolved_attachments, attached_context_prefix) =
        validate_and_resolve_turn_input(
            state,
            &params.session_id,
            &params.prompt,
            params.attachments,
            params.reasoning_effort.as_deref(),
        )
        .await?;

    // 空入力・添付の解決・境界検証がすべて成功した後にのみ `reasoning_effort` を永続化・配信する。
    if let Some(effort) = validated_reasoning_effort {
        persist_reasoning_effort_update(state, &params.session_id, effort).await?;
    }

    let result = state
        .orchestrator
        .send_turn_with_attachments(
            &params.session_id,
            params.prompt,
            resolved_attachments,
            attached_context_prefix,
        )
        .await?;
    to_json_value(result)
}

async fn handle_session_steer(
    state: &Arc<AppState>,
    params: SessionSteerParams,
) -> Result<Value, RpcError> {
    let (validated_reasoning_effort, resolved_attachments, attached_context_prefix) =
        validate_and_resolve_turn_input(
            state,
            &params.session_id,
            &params.prompt,
            params.attachments,
            params.reasoning_effort.as_deref(),
        )
        .await?;

    let result = state
        .orchestrator
        .steer_turn_with_attachments(
            &params.session_id,
            params.prompt,
            resolved_attachments,
            attached_context_prefix,
        )
        .await?;

    // 拒否経路で DB / WS 副作用を残さないよう、steer 受理確定後にのみ reasoning_effort を永続化・配信する。
    if let Some(effort) = validated_reasoning_effort {
        persist_reasoning_effort_update(state, &params.session_id, effort).await?;
    }

    to_json_value(result)
}

async fn handle_session_cancel_turn(
    state: &Arc<AppState>,
    params: SessionCancelTurnParams,
) -> Result<Value, RpcError> {
    let cancelled = state.orchestrator.cancel_turn(&params.session_id).await?;
    to_json_value(SessionCancelTurnResult { cancelled })
}

async fn handle_session_stop(
    state: &Arc<AppState>,
    params: SessionStopParams,
) -> Result<Value, RpcError> {
    let stopped = state.orchestrator.stop_session(&params.session_id).await?;
    to_json_value(SessionStopResult { stopped })
}

async fn handle_session_restart(
    state: &Arc<AppState>,
    params: SessionRestartParams,
) -> Result<Value, RpcError> {
    let result = state
        .orchestrator
        .restart_session(&params.session_id)
        .await?;
    to_json_value(result)
}

async fn handle_session_events(
    state: &Arc<AppState>,
    params: SessionEventsParams,
) -> Result<RpcOutput, RpcError> {
    let session = state.storage.get_session(&params.session_id).await?;
    if session.is_none() {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("session not found: {}", params.session_id),
        ));
    }

    let limit = params.limit.unwrap_or(DEFAULT_SESSION_EVENTS_LIMIT);
    let page = state
        .storage
        .list_session_events_raw(
            &params.session_id,
            params.after_seq_id,
            params.before_seq_id,
            params.tail_items,
            limit,
            nexum_storage::DEFAULT_SESSION_EVENTS_MAX_BYTES,
        )
        .await?;

    let raw = serde_json::value::to_raw_value(&page).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize session events response: {err}"),
        )
    })?;
    Ok(RpcOutput::Raw(raw))
}

async fn handle_session_search(
    state: &Arc<AppState>,
    params: SessionSearchParams,
) -> Result<Value, RpcError> {
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    let hits = state
        .storage
        .search_messages(params.workspace_id.as_deref(), &params.query, limit)
        .await?;

    to_json_value(SessionSearchResult { hits })
}

async fn handle_pty_create(
    state: &Arc<AppState>,
    params: PtyCreateParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let allowed_roots = allowed_roots_for_workspace(state, &workspace).await;

    let cwd = match params.cwd.as_deref() {
        Some(raw_cwd) => validate_confined_workdir(Path::new(raw_cwd), &allowed_roots)?,
        None => PathBuf::from(&workspace.root_path),
    };

    let validated_session_id = match params
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(session_id) => {
            let session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::InvalidParams,
                        format!("session not found for PTY: {session_id}"),
                    )
                })?;
            if session.workspace_id != workspace.workspace_id {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!(
                        "session '{session_id}' does not belong to workspace '{}'",
                        workspace.workspace_id
                    ),
                ));
            }
            Some(session.session_id)
        }
        None => None,
    };

    let info = state
        .pty_manager
        .create_pty_with_session(
            workspace.workspace_id,
            validated_session_id,
            cwd,
            params.cols,
            params.rows,
            params.shell,
        )
        .await?;

    let _ = state
        .events
        .publish_daemon_event(None, DaemonEvent::PtyUpdated { pty: info.clone() })
        .await;

    to_json_value(info)
}

fn handle_pty_list(state: &Arc<AppState>, params: PtyListParams) -> Result<Value, RpcError> {
    let ptys = state.pty_manager.list_ptys(params.workspace_id.as_deref());
    to_json_value(PtyListResult { ptys })
}

async fn handle_pty_resize(
    state: &Arc<AppState>,
    params: PtyResizeParams,
) -> Result<Value, RpcError> {
    let updated = state
        .pty_manager
        .resize(&params.pty_id, params.cols, params.rows)
        .await?;

    let _ = state
        .events
        .publish_daemon_event(None, DaemonEvent::PtyUpdated { pty: updated })
        .await;

    to_json_value(PtyResizeResult { resized: true })
}

async fn handle_pty_kill(state: &Arc<AppState>, params: PtyKillParams) -> Result<Value, RpcError> {
    let killed = state.pty_manager.kill(&params.pty_id).await?;
    to_json_value(PtyKillResult { killed })
}

// -----------------------------------------------------------------------------
// M3: ハーネス管理・Prompt Inspector
// -----------------------------------------------------------------------------

async fn handle_harness_list(
    state: &Arc<AppState>,
    params: HarnessListParams,
) -> Result<Value, RpcError> {
    let ws_root = match params.workspace_id.as_deref() {
        Some(ws_id) => {
            let ws = get_workspace_or_not_found(state, ws_id).await?;
            Some(PathBuf::from(ws.root_path))
        }
        None => None,
    };
    let harnesses = HarnessRepository::new(ws_root).list()?;
    to_json_value(HarnessListResult {
        harnesses,
        providers: state.providers.clone(),
    })
}

async fn handle_harness_get(
    state: &Arc<AppState>,
    params: HarnessGetParams,
) -> Result<Value, RpcError> {
    let ws_root = match params.workspace_id.as_deref() {
        Some(ws_id) => {
            let ws = get_workspace_or_not_found(state, ws_id).await?;
            Some(PathBuf::from(ws.root_path))
        }
        None => None,
    };
    let loaded = HarnessRepository::new(ws_root).get(&params.name)?;
    to_json_value(HarnessGetResult {
        summary: loaded.summary,
        config: loaded.config,
        raw_toml: loaded.raw_toml,
    })
}

async fn handle_harness_save(
    state: &Arc<AppState>,
    params: HarnessSaveParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let repo = HarnessRepository::new(Some(PathBuf::from(&workspace.root_path)));
    let saved = repo.save(&params.name, &params.source, params.validate_only)?;

    if !params.validate_only {
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::HarnessUpdated {
                    workspace_id: workspace.workspace_id,
                    summary: Box::new(saved.summary.clone()),
                },
            )
            .await;
    }

    to_json_value(HarnessSaveResult {
        summary: saved.summary,
        config: saved.config,
        raw_toml: saved.raw_toml,
        warnings: saved.warnings,
    })
}

async fn handle_harness_delete(
    state: &Arc<AppState>,
    params: HarnessDeleteParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let repo = HarnessRepository::new(Some(PathBuf::from(&workspace.root_path)));
    let deleted = repo.delete(&params.name)?;

    if deleted {
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::HarnessDeleted {
                    workspace_id: workspace.workspace_id,
                    name: params.name,
                },
            )
            .await;
    }

    to_json_value(HarnessDeleteResult { deleted })
}

async fn handle_harness_inspect_prompt(
    state: &Arc<AppState>,
    params: HarnessInspectPromptParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let ws_root = PathBuf::from(&workspace.root_path);

    let working_dir = match params.working_dir.as_deref() {
        Some(raw_wd) => {
            let allowed_roots = allowed_roots_for_workspace(state, &workspace).await;
            validate_confined_workdir(Path::new(raw_wd), &allowed_roots)?
        }
        None => ws_root.clone(),
    };

    let (config, scope) = match params.config_override {
        Some(override_cfg) => {
            validate_harness_config(&override_cfg, Some(&ws_root))?;
            (*override_cfg, HarnessScope::Workspace)
        }
        None => {
            let name = params.harness_name.as_deref().unwrap_or("default");
            let loaded = HarnessRepository::new(Some(ws_root.clone())).get(name)?;
            (loaded.config, loaded.summary.scope)
        }
    };

    let git_branch = if workspace.is_git_repo {
        state
            .worktrees
            .list_worktrees(&ws_root)
            .await
            .ok()
            .and_then(|wts| {
                wts.into_iter()
                    .find(|wt| paths_equal(Path::new(&wt.path), &working_dir))
                    .and_then(|wt| wt.branch)
            })
    } else {
        None
    };

    let target = ExecutionTarget::Local {
        working_dir: working_dir.to_string_lossy().into_owned(),
    };

    let prompt_output = build_system_prompt(&PromptBuildInput {
        workspace_root: &ws_root,
        working_dir: &working_dir,
        target,
        git_branch,
        config: &config,
        role: params.role.as_deref(),
        harness_scope: scope,
    })?;

    let resolved_model = resolve_model_route(&config.models, params.role.as_deref(), None);

    to_json_value(HarnessInspectPromptResult {
        combined_prompt: prompt_output.combined_prompt,
        total_estimated_tokens: prompt_output.total_estimated_tokens,
        sections: prompt_output.sections,
        resolved_model,
    })
}

// -----------------------------------------------------------------------------
// M3: プロバイダ API キー管理（平文非返却・DB 非保存）
// -----------------------------------------------------------------------------

fn build_provider_key_status(
    state: &AppState,
    provider_id: &str,
    configured: bool,
    updated_at_ms: Option<u64>,
) -> ProviderKeyStatus {
    if let Some(preset) = state
        .providers
        .iter()
        .find(|p| p.provider_id == provider_id)
    {
        ProviderKeyStatus {
            provider_id: preset.provider_id.clone(),
            display_name: preset.display_name.clone(),
            auth_scheme: preset.auth_scheme,
            configured,
            updated_at_ms,
        }
    } else {
        ProviderKeyStatus {
            provider_id: provider_id.to_owned(),
            display_name: provider_id.to_owned(),
            auth_scheme: ProviderAuthScheme::KeyringApiKey,
            configured,
            updated_at_ms,
        }
    }
}

async fn handle_secret_set_provider_key(
    state: &Arc<AppState>,
    params: SecretSetProviderKeyParams,
) -> Result<Value, RpcError> {
    validate_provider_id(&params.provider_id)?;
    if params.api_key.trim().is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "api_key must not be empty",
        ));
    }

    state
        .secret_store
        .set_provider_key(&params.provider_id, SecretString::new(params.api_key))?;
    let now = unix_time_ms();
    state
        .storage
        .upsert_provider_key_registry(&params.provider_id, now)
        .await?;

    let status = build_provider_key_status(state, &params.provider_id, true, Some(now));
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderKeyUpdated {
                status: status.clone(),
            },
        )
        .await;
    state.orchestrator.sync_secrets_to_active_workers().await;
    state.provider_connections.invalidate_cache().await;
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderConnectionsChanged { checked_at_ms: now },
        )
        .await;

    to_json_value(SecretSetProviderKeyResult { status })
}

async fn handle_secret_list_provider_keys(
    state: &Arc<AppState>,
    _params: SecretListProviderKeysParams,
) -> Result<Value, RpcError> {
    let (backend_available, backend_reason) = match state.secret_store.is_available() {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err.to_string())),
    };

    let registry_map: HashMap<String, u64> = state
        .storage
        .list_provider_key_registry()
        .await?
        .into_iter()
        .collect();

    let mut statuses = Vec::with_capacity(state.providers.len() + registry_map.len());
    let mut seen: HashSet<String> = HashSet::new();

    for preset in &state.providers {
        seen.insert(preset.provider_id.clone());
        let configured = if backend_available {
            state
                .secret_store
                .get_provider_key(&preset.provider_id)
                .ok()
                .flatten()
                .is_some_and(|s| !s.is_empty())
        } else {
            false
        };
        let updated_at_ms = if configured {
            registry_map.get(&preset.provider_id).copied()
        } else {
            None
        };
        statuses.push(ProviderKeyStatus {
            provider_id: preset.provider_id.clone(),
            display_name: preset.display_name.clone(),
            auth_scheme: preset.auth_scheme,
            configured,
            updated_at_ms,
        });
    }

    let mut extra_ids: Vec<(&String, &u64)> = registry_map
        .iter()
        .filter(|(pid, _)| !seen.contains(*pid))
        .collect();
    extra_ids.sort_by(|a, b| a.0.cmp(b.0));

    for (pid, updated_at) in extra_ids {
        let configured = if backend_available {
            state
                .secret_store
                .get_provider_key(pid)
                .ok()
                .flatten()
                .is_some_and(|s| !s.is_empty())
        } else {
            false
        };
        statuses.push(build_provider_key_status(
            state,
            pid,
            configured,
            configured.then_some(*updated_at),
        ));
    }

    to_json_value(SecretListProviderKeysResult {
        providers: statuses,
        backend_available,
        backend_reason,
    })
}

async fn handle_secret_delete_provider_key(
    state: &Arc<AppState>,
    params: SecretDeleteProviderKeyParams,
) -> Result<Value, RpcError> {
    validate_provider_id(&params.provider_id)?;
    let deleted_secret = state
        .secret_store
        .delete_provider_key(&params.provider_id)?;
    let deleted_registry = state
        .storage
        .delete_provider_key_registry(&params.provider_id)
        .await?;
    let deleted = deleted_secret || deleted_registry;

    let status = build_provider_key_status(state, &params.provider_id, false, None);
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderKeyUpdated {
                status: status.clone(),
            },
        )
        .await;
    state.orchestrator.sync_secrets_to_active_workers().await;
    state.provider_connections.invalidate_cache().await;
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderConnectionsChanged {
                checked_at_ms: unix_time_ms(),
            },
        )
        .await;

    to_json_value(SecretDeleteProviderKeyResult { deleted, status })
}

// -----------------------------------------------------------------------------
// v1.6: プロバイダー接続設定・CLI/認証状態ライブ検出・利用可能モデルカタログ
// -----------------------------------------------------------------------------

fn require_loopback(auth_ctx: &auth::AuthContext, method: &str) -> Result<(), RpcError> {
    if !matches!(auth_ctx, auth::AuthContext::Loopback) {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            format!("{method} is only permitted from loopback"),
        ));
    }
    Ok(())
}

async fn handle_provider_connections_list(
    state: &Arc<AppState>,
    auth_ctx: &auth::AuthContext,
) -> Result<Value, RpcError> {
    let mut result = state.provider_connections.list_connections().await;
    if *auth_ctx != auth::AuthContext::Loopback {
        crate::provider_connections::redact_list_result_for_remote(&mut result);
    }
    to_json_value(result)
}

async fn handle_provider_connections_refresh(
    state: &Arc<AppState>,
    params: ProviderConnectionsRefreshParams,
) -> Result<Value, RpcError> {
    if let Some(pid) = params.provider_id.as_deref()
        && !state.provider_connections.is_known_provider(pid)
    {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("unknown provider_id: {pid}"),
        ));
    }
    if params.provider_id.is_none() {
        state.provider_connections.invalidate_cache().await;
    }
    let result = state
        .provider_connections
        .refresh_connections(params.provider_id.as_deref())
        .await;
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderConnectionsChanged {
                checked_at_ms: result.checked_at_ms,
            },
        )
        .await;
    to_json_value(result)
}

async fn handle_provider_connection_update(
    state: &Arc<AppState>,
    params: ProviderConnectionUpdateParams,
) -> Result<Value, RpcError> {
    let kind = state
        .provider_connections
        .provider_kind(&params.provider_id)
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("unknown provider_id: {}", params.provider_id),
            )
        })?;

    // clear_* と対応する通常値の同時指定を拒否する。
    if params.clear_display_name == Some(true) && params.display_name.is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "cannot specify both display_name and clear_display_name=true",
        ));
    }
    if params.clear_binary_path == Some(true) && params.binary_path.is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "cannot specify both binary_path and clear_binary_path=true",
        ));
    }
    if params.clear_home_dir == Some(true) && params.home_dir.is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "cannot specify both home_dir and clear_home_dir=true",
        ));
    }
    if params.clear_endpoint_override == Some(true) && params.endpoint_override.is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "cannot specify both endpoint_override and clear_endpoint_override=true",
        ));
    }

    // プロバイダー種別と不適合なフィールド指定を拒否する。
    match kind {
        nexum_contracts::ProviderConnectionKind::PlanCli => {
            if params.endpoint_override.is_some() || params.clear_endpoint_override == Some(true) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "endpoint_override is not supported for plan_cli providers",
                ));
            }
        }
        nexum_contracts::ProviderConnectionKind::ApiKey
        | nexum_contracts::ProviderConnectionKind::CloudIam
        | nexum_contracts::ProviderConnectionKind::Local => {
            if params.binary_path.is_some()
                || params.clear_binary_path == Some(true)
                || params.home_dir.is_some()
                || params.clear_home_dir == Some(true)
            {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "binary_path and home_dir are only supported for plan_cli providers",
                ));
            }
        }
    }

    if let Some(raw_bin) = params.binary_path.as_deref() {
        nexum_drivers::validate_binary_path_override(raw_bin)
            .map_err(|err| RpcError::new(ErrorCode::InvalidParams, err.to_string()))?;
    }
    if let Some(raw_home) = params.home_dir.as_deref() {
        nexum_drivers::validate_home_dir_override(raw_home)
            .map_err(|err| RpcError::new(ErrorCode::InvalidParams, err.to_string()))?;
    }
    if let Some(raw_ep) = params.endpoint_override.as_deref() {
        let local_only = state
            .provider_connections
            .builtin_auth_scheme(&params.provider_id)
            == Some(ProviderAuthScheme::NoneLocalOnly);
        nexum_core::security::validate_provider_endpoint_url(raw_ep, local_only)
            .map_err(|err| RpcError::new(ErrorCode::InvalidParams, err.to_string()))?;
    }

    let existing = state
        .storage
        .get_provider_connection(&params.provider_id)
        .await?;
    let now = unix_time_ms();

    let mut next = existing.unwrap_or_else(|| ProviderConnectionConfig {
        provider_id: params.provider_id.clone(),
        enabled: true,
        display_name: None,
        binary_path: None,
        home_dir: None,
        usage_access_enabled: true,
        endpoint_override: None,
        updated_at_ms: now,
    });

    if let Some(enabled) = params.enabled {
        next.enabled = enabled;
    }
    if params.clear_display_name == Some(true) {
        next.display_name = None;
    } else if let Some(display_name) = params.display_name {
        next.display_name = Some(display_name);
    }
    if params.clear_binary_path == Some(true) {
        next.binary_path = None;
    } else if let Some(binary_path) = params.binary_path {
        next.binary_path = Some(binary_path);
    }
    if params.clear_home_dir == Some(true) {
        next.home_dir = None;
    } else if let Some(home_dir) = params.home_dir {
        next.home_dir = Some(home_dir);
    }
    if let Some(usage_access_enabled) = params.usage_access_enabled {
        next.usage_access_enabled = usage_access_enabled;
    }
    if params.clear_endpoint_override == Some(true) {
        next.endpoint_override = None;
    } else if let Some(endpoint_override) = params.endpoint_override {
        next.endpoint_override = Some(endpoint_override);
    }
    next.updated_at_ms = now;

    state.storage.upsert_provider_connection(&next).await?;
    state.drivers.apply_provider_override(&next);
    // 内蔵ハーネス（GenaiTransport）および Detached ワーカー共有コンテキストへ即時反映する。
    if let Ok(mut ep_guard) = state.provider_endpoint_overrides.write() {
        if let Some(ep) = next.endpoint_override.as_ref() {
            ep_guard.insert(next.provider_id.clone(), ep.clone());
        } else if let Some(base_ep) = state
            .base_provider_endpoint_overrides
            .get(&next.provider_id)
        {
            ep_guard.insert(next.provider_id.clone(), base_ep.clone());
        } else {
            ep_guard.remove(&next.provider_id);
        }
    }
    if let Ok(mut disabled_guard) = state.disabled_providers.write() {
        if next.enabled {
            disabled_guard.remove(&next.provider_id);
        } else {
            disabled_guard.insert(next.provider_id.clone());
        }
    }
    state.provider_connections.invalidate_cache().await;

    let view = state
        .provider_connections
        .probe_single_provider(&params.provider_id)
        .await
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("unknown provider_id: {}", params.provider_id),
            )
        })?;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderConnectionsChanged {
                checked_at_ms: view.checked_at_ms,
            },
        )
        .await;

    to_json_value(view)
}

async fn handle_provider_connection_test(
    state: &Arc<AppState>,
    params: ProviderConnectionTestParams,
) -> Result<Value, RpcError> {
    let result = state
        .provider_connections
        .test_connection(&params.provider_id)
        .await
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("unknown provider_id: {}", params.provider_id),
            )
        })?;
    to_json_value(result)
}

// -----------------------------------------------------------------------------
// M3: ステージ DAG ワークフロー
// -----------------------------------------------------------------------------

async fn handle_workflow_run(
    state: &Arc<AppState>,
    params: WorkflowRunParams,
) -> Result<Value, RpcError> {
    let run = state
        .workflows
        .start_workflow(
            &params.workspace_id,
            &params.harness_name,
            &params.goal_prompt,
        )
        .await?;
    to_json_value(WorkflowRunResult { run })
}

async fn handle_workflow_status(
    state: &Arc<AppState>,
    params: WorkflowStatusParams,
) -> Result<Value, RpcError> {
    let run = state
        .storage
        .get_workflow_run_detail(&params.workflow_run_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workflow run not found: {}", params.workflow_run_id),
            )
        })?;
    to_json_value(WorkflowStatusResult { run })
}

async fn handle_workflow_list(
    state: &Arc<AppState>,
    params: WorkflowListParams,
) -> Result<Value, RpcError> {
    let _ = get_workspace_or_not_found(state, &params.workspace_id).await?;
    let runs = state
        .storage
        .list_workflow_runs(&params.workspace_id, params.limit.unwrap_or(0))
        .await?;
    to_json_value(WorkflowListResult { runs })
}

async fn handle_workflow_cancel(
    state: &Arc<AppState>,
    params: WorkflowCancelParams,
) -> Result<Value, RpcError> {
    let (cancelled, run) = state
        .workflows
        .cancel_workflow(&params.workflow_run_id)
        .await?;
    to_json_value(WorkflowCancelResult { cancelled, run })
}

// -----------------------------------------------------------------------------
// M3: 手動コンパクション & 履歴参照
// -----------------------------------------------------------------------------

async fn handle_session_compact(
    state: &Arc<AppState>,
    params: SessionCompactParams,
) -> Result<Value, RpcError> {
    let session = state
        .storage
        .get_session(&params.session_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("session not found: {}", params.session_id),
            )
        })?;

    if session.driver_id != BUILTIN_HARNESS_DRIVER_ID {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!(
                "session.compact is only supported for '{}' sessions",
                BUILTIN_HARNESS_DRIVER_ID
            ),
        ));
    }

    if session.status == SessionStatus::Running {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "cannot compact session {} while a turn is running",
                params.session_id
            ),
        ));
    }

    let record_opt = state
        .orchestrator
        .manual_compact_session(&params.session_id, params.custom_instructions.as_deref())
        .await?;

    let Some(mut record) = record_opt else {
        return to_json_value(SessionCompactResult {
            compacted: false,
            record: None,
        });
    };

    if let Ok(env) = state
        .events
        .publish_agent_event(
            &params.session_id,
            NormalizedAgentEvent::ContextCompacted {
                summary: record.summary_text.clone(),
            },
        )
        .await
    {
        record.seq_id = env.seq_id;
    }

    // デタッチワーカーからの CompactionRecorded イベントと重複しても冪等に成功させる。
    let _ = state.storage.insert_session_compaction(&record).await;

    to_json_value(SessionCompactResult {
        compacted: true,
        record: Some(record),
    })
}

async fn handle_session_compactions(
    state: &Arc<AppState>,
    params: SessionCompactionsParams,
) -> Result<Value, RpcError> {
    let session = state.storage.get_session(&params.session_id).await?;
    if session.is_none() {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("session not found: {}", params.session_id),
        ));
    }
    let records = state
        .storage
        .list_session_compactions(&params.session_id)
        .await?;
    to_json_value(SessionCompactionsResult { records })
}

async fn get_workspace_or_not_found(
    state: &Arc<AppState>,
    workspace_id: &str,
) -> Result<WorkspaceRecord, RpcError> {
    state
        .storage
        .get_workspace(workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {workspace_id}"),
            )
        })
}

async fn allowed_roots_for_workspace(
    state: &Arc<AppState>,
    workspace: &WorkspaceRecord,
) -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from(&workspace.root_path)];
    if workspace.is_git_repo
        && let Ok(worktrees) = state
            .worktrees
            .list_worktrees(Path::new(&workspace.root_path))
            .await
    {
        for wt in worktrees {
            roots.push(PathBuf::from(wt.path));
        }
    }
    roots
}

pub(crate) fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    let value = params
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing required params object"))?;
    serde_json::from_value(value).map_err(|err| {
        RpcError::new(
            ErrorCode::InvalidParams,
            format!("invalid RPC params: {err}"),
        )
    })
}

pub(crate) fn parse_optional_params<T: DeserializeOwned + Default>(
    params: Option<Value>,
) -> Result<T, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value).map_err(|err| {
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("invalid RPC params: {err}"),
            )
        }),
    }
}

pub(crate) fn to_json_value<T: Serialize>(payload: T) -> Result<Value, RpcError> {
    serde_json::to_value(payload).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize response: {err}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_group管理rpcはloopback以外をunauthorizedで拒否する() {
        let remote_ctx = auth::AuthContext::RemotePasskey {
            device_id: "dev-1".to_owned(),
            remote_session_id: "rsess-1".to_owned(),
        };
        let mutating_methods = [
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_CREATE,
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_UPDATE_SETTINGS,
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_CREATE_INVITE,
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_JOIN,
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_LEAVE,
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_REVOKE_MEMBER,
            nexum_contracts::peer_group::rpc_methods::PEER_GROUP_RECONNECT,
        ];
        for method in mutating_methods {
            assert!(
                require_loopback_peer_group_admin(&auth::AuthContext::Loopback, method).is_ok()
            );
            let err = require_loopback_peer_group_admin(&remote_ctx, method).unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::Unauthorized,
                "expected Unauthorized for {method}"
            );
        }
    }

    #[test]
    fn remote_auth_is_denied_for_mutating_provider_connection_rpcs() {
        let remote = auth::AuthContext::RemotePasskey {
            device_id: "dev-1".to_owned(),
            remote_session_id: "rsess-1".to_owned(),
        };

        for method in [
            rpc_methods::PROVIDER_CONNECTIONS_REFRESH,
            rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
            rpc_methods::PROVIDER_CONNECTIONS_TEST,
            rpc_methods::PROVIDER_CONNECTIONS_UPDATE_CLI,
        ] {
            let err = require_loopback(&remote, method).expect_err("remote must be denied");
            assert_eq!(err.code, ErrorCode::PermissionDenied);
            assert!(require_loopback(&auth::AuthContext::Loopback, method).is_ok());
        }
    }

    #[test]
    fn default_session_events_limit_is_raised_to_2000() {
        assert_eq!(DEFAULT_SESSION_EVENTS_LIMIT, 2000);
    }
}
