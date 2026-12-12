//! JSON-RPC 2.0 ハンドラ群（M0 システム制御 + M1/M2 全 25 メソッド）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use nexum_contracts::{
    AttentionDismissParams, AttentionDismissResult, AttentionListParams, AttentionListResult,
    AttentionResolveParams, AttentionResolveResult, AttentionStatus, CanvasGetGraphParams,
    CanvasGetGraphResult, CanvasLayout, CanvasSaveLayoutParams, CanvasSaveLayoutResult,
    DaemonEvent, DriverListResult, ErrorCode, ExecutionTarget, JSONRPC_VERSION, JsonRpcRequest,
    JsonRpcResponse, PtyCreateParams, PtyKillParams, PtyKillResult, PtyListParams, PtyListResult,
    PtyResizeParams, PtyResizeResult, SessionCancelTurnParams, SessionCancelTurnResult,
    SessionCreateParams, SessionEventsParams, SessionEventsResult, SessionListParams,
    SessionListResult, SessionSearchParams, SessionSearchResult, SessionSendTurnParams,
    SessionStatus, SessionStopParams, SessionStopResult, SessionSummary, SystemInfoResult,
    SystemPingResult, SystemShutdownResult, WorkflowEdge, WorkflowEdgeKind, WorkflowNode,
    WorkflowNodeTone, WorkspaceCreateParams, WorkspaceDeleteParams, WorkspaceDeleteResult,
    WorkspaceListResult, WorkspaceRecord, WorkspaceUpdateLayoutParams, WorkspaceUpdateLayoutResult,
    WorktreeCreateParams, WorktreeDiffParams, WorktreeListParams, WorktreeListResult,
    WorktreeRemoveParams, WorktreeRemoveResult,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::security::{validate_confined_workdir, validate_workspace_root};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::orchestrator::{OrchestratorError, path_is_within, paths_equal};
use crate::{AppState, auth};

const MAX_DOCK_LAYOUT_BYTES: usize = 1024 * 1024;
const DEFAULT_SESSION_EVENTS_LIMIT: u32 = 500;
const DEFAULT_SEARCH_LIMIT: u32 = 50;

struct RpcError {
    code: ErrorCode,
    message: String,
}

impl RpcError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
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

/// `POST /api/rpc` エンドポイント。
pub(crate) async fn handle_rpc(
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

    let result = dispatch_method(&state, &req.method, req.params).await;
    let response = match result {
        Ok(value) => JsonRpcResponse::ok(req.id, value),
        Err(err) => JsonRpcResponse::err(req.id, err.code, err.message, None),
    };

    (StatusCode::OK, Json(response)).into_response()
}

async fn dispatch_method(
    state: &Arc<AppState>,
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
            let shutdown_tx = state.shutdown_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = shutdown_tx.send(true);
            });
            to_json_value(SystemShutdownResult {
                shutting_down: true,
            })
        }

        // ワークスペース管理
        "workspace.list" => handle_workspace_list(state).await,
        "workspace.create" => handle_workspace_create(state, parse_params(params)?).await,
        "workspace.delete" => handle_workspace_delete(state, parse_params(params)?).await,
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

        // Visual Workflow Canvas 管理
        "canvas.get_graph" => handle_canvas_get_graph(state, parse_params(params)?).await,
        "canvas.save_layout" => handle_canvas_save_layout(state, parse_params(params)?).await,

        // ドライバー一覧
        "driver.list" => {
            let drivers = state.drivers.list_descriptors().await;
            to_json_value(DriverListResult { drivers })
        }

        // セッション管理
        "session.list" => handle_session_list(state, parse_optional_params(params)?).await,
        "session.create" => handle_session_create(state, parse_params(params)?).await,
        "session.send_turn" => handle_session_send_turn(state, parse_params(params)?).await,
        "session.cancel_turn" => handle_session_cancel_turn(state, parse_params(params)?).await,
        "session.stop" => handle_session_stop(state, parse_params(params)?).await,
        "session.events" => handle_session_events(state, parse_params(params)?).await,
        "session.search" => handle_session_search(state, parse_params(params)?).await,

        // ローカル PTY 管理
        "pty.create" => handle_pty_create(state, parse_params(params)?).await,
        "pty.list" => handle_pty_list(state, parse_optional_params(params)?),
        "pty.resize" => handle_pty_resize(state, parse_params(params)?).await,
        "pty.kill" => handle_pty_kill(state, parse_params(params)?),

        _ => Err(RpcError::new(
            ErrorCode::MethodNotFound,
            format!("method not found: {method}"),
        )),
    }
}

async fn handle_workspace_list(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let workspaces = state.storage.list_workspaces().await?;
    to_json_value(WorkspaceListResult { workspaces })
}

async fn handle_workspace_create(
    state: &Arc<AppState>,
    params: WorkspaceCreateParams,
) -> Result<Value, RpcError> {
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

    if state
        .orchestrator
        .has_running_session_in_workspace(&params.workspace_id)
        .await
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "workspace {} has running sessions; stop them before deleting",
                params.workspace_id
            ),
        ));
    }

    let has_alive_pty = state
        .pty_manager
        .list_ptys(Some(&params.workspace_id))
        .iter()
        .any(|pty| pty.alive);
    if has_alive_pty {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "workspace {} has active PTY terminals; close them before deleting",
                params.workspace_id
            ),
        ));
    }

    state
        .orchestrator
        .shutdown_workspace_sessions(&params.workspace_id)
        .await;

    let deleted = state.storage.delete_workspace(&params.workspace_id).await?;
    if deleted {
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
    let worktrees = state
        .worktrees
        .list_worktrees(Path::new(&workspace.root_path))
        .await?;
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
    let item = state
        .orchestrator
        .resolve_attention(&params.attention_id, params.decision)
        .await?;
    to_json_value(AttentionResolveResult { item })
}

async fn handle_attention_dismiss(
    state: &Arc<AppState>,
    params: AttentionDismissParams,
) -> Result<Value, RpcError> {
    let item = state
        .orchestrator
        .dismiss_attention(&params.attention_id, params.reason)
        .await?;
    to_json_value(AttentionDismissResult { item })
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

    let mut nodes = Vec::with_capacity(sessions.len());
    let mut session_ids = HashSet::with_capacity(sessions.len());
    for session in &sessions {
        session_ids.insert(session.session_id.as_str());
        let (active_attention_id, pending_attention_count) = session_attentions
            .get(session.session_id.as_str())
            .cloned()
            .unwrap_or((None, 0));

        let tone = if pending_attention_count > 0 {
            WorkflowNodeTone::Attention
        } else {
            match session.status {
                SessionStatus::Running => WorkflowNodeTone::Running,
                SessionStatus::Error => WorkflowNodeTone::Error,
                SessionStatus::Idle | SessionStatus::Stopped => WorkflowNodeTone::Done,
            }
        };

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
    let sessions = state
        .storage
        .list_sessions(params.workspace_id.as_deref())
        .await?;
    to_json_value(SessionListResult { sessions })
}

async fn handle_session_create(
    state: &Arc<AppState>,
    params: SessionCreateParams,
) -> Result<Value, RpcError> {
    let workspace = get_workspace_or_not_found(state, &params.workspace_id).await?;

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

    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{} Session", driver.display_name()));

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

    to_json_value(persisted)
}

async fn handle_session_send_turn(
    state: &Arc<AppState>,
    params: SessionSendTurnParams,
) -> Result<Value, RpcError> {
    let result = state
        .orchestrator
        .send_turn(&params.session_id, params.prompt)
        .await?;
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

async fn handle_session_events(
    state: &Arc<AppState>,
    params: SessionEventsParams,
) -> Result<Value, RpcError> {
    let session = state.storage.get_session(&params.session_id).await?;
    if session.is_none() {
        return Err(RpcError::new(
            ErrorCode::NotFound,
            format!("session not found: {}", params.session_id),
        ));
    }

    let limit = params.limit.unwrap_or(DEFAULT_SESSION_EVENTS_LIMIT);
    let (events, has_more) = state
        .storage
        .list_session_events(&params.session_id, params.after_seq_id, limit)
        .await?;

    to_json_value(SessionEventsResult { events, has_more })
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

    let info = state.pty_manager.create_pty(
        workspace.workspace_id,
        cwd,
        params.cols,
        params.rows,
        params.shell,
    )?;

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
        .resize(&params.pty_id, params.cols, params.rows)?;

    let _ = state
        .events
        .publish_daemon_event(None, DaemonEvent::PtyUpdated { pty: updated })
        .await;

    to_json_value(PtyResizeResult { resized: true })
}

fn handle_pty_kill(state: &Arc<AppState>, params: PtyKillParams) -> Result<Value, RpcError> {
    let killed = state.pty_manager.kill(&params.pty_id)?;
    to_json_value(PtyKillResult { killed })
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

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    let value = params
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing required params object"))?;
    serde_json::from_value(value).map_err(|err| {
        RpcError::new(
            ErrorCode::InvalidParams,
            format!("invalid RPC params: {err}"),
        )
    })
}

fn parse_optional_params<T: DeserializeOwned + Default>(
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

fn to_json_value<T: Serialize>(payload: T) -> Result<Value, RpcError> {
    serde_json::to_value(payload).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize response: {err}"),
        )
    })
}
