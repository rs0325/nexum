//! ACP (`agent-client-protocol`) 外部エージェントドライバー実装モジュール。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::Responder;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, Implementation, InitializeRequest, LoadSessionRequest,
    NewSessionRequest, PermissionOption, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, SelectedPermissionOutcome, SessionId, SessionNotification, SessionUpdate,
    StopReason, ToolCallContent, ToolCallStatus,
};
use agent_client_protocol::{Agent, ByteStreams, Client};
use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, AuthLayer,
    DriverAvailability, DriverCapabilities, DriverTurnInput, ExecutionTarget, NormalizedAgentEvent,
    TurnStopReason,
};
use nexum_core::brand::BrandConfig;
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::presets::ExternalAgentPreset;
use nexum_core::security::{sanitize_plan_cli_env, validate_workspace_root};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

const MAX_STDERR_BYTES: usize = 64 * 1024;
const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const PERMISSION_EVENT_SEND_TIMEOUT: Duration = Duration::from_millis(200);
/// ACP 権限要求の既定待機タイムアウト（15 分）。
pub const DEFAULT_PERMISSION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// ACP (`agent-client-protocol` v1) を用いて外部エージェント CLI と通信するドライバー。
#[derive(Debug, Clone)]
pub struct AcpDriver {
    driver_id: String,
    display_name: String,
    command: String,
    args: Vec<String>,
    auth_layer: AuthLayer,
    supports_native_resume: bool,
    supports_fork_session: bool,
    permission_timeout: Duration,
}

impl AcpDriver {
    /// プリセット定義（`presets/drivers/external-agents.toml`）からドライバーを生成する。
    pub fn from_preset(preset: ExternalAgentPreset) -> Self {
        Self {
            driver_id: preset.id,
            display_name: preset.display_name,
            command: preset.command,
            args: preset.args,
            auth_layer: preset.auth_layer,
            supports_native_resume: preset.supports_native_resume,
            supports_fork_session: preset.supports_fork_session,
            permission_timeout: DEFAULT_PERMISSION_TIMEOUT,
        }
    }

    /// テストやカスタム構成向けにコマンドと引数を明示指定してドライバーを生成する。
    pub fn new(
        driver_id: impl Into<String>,
        display_name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            driver_id: driver_id.into(),
            display_name: display_name.into(),
            command: command.into(),
            args,
            auth_layer: AuthLayer::PlanCli,
            supports_native_resume: true,
            supports_fork_session: false,
            permission_timeout: DEFAULT_PERMISSION_TIMEOUT,
        }
    }

    /// 権限要求の待機タイムアウトを上書きする（主にテスト用）。
    pub fn with_permission_timeout(mut self, timeout: Duration) -> Self {
        self.permission_timeout = timeout;
        self
    }
}

impl AgentDriver for AcpDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: self.supports_native_resume,
            supports_fork_session: self.supports_fork_session,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: self.auth_layer,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        let command = self.command.clone();
        Box::pin(async move { resolve_command_availability(&command) })
    }

    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let command = self.command.clone();
        let args = self.args.clone();
        let auth_layer = self.auth_layer;
        let permission_timeout = self.permission_timeout;

        Box::pin(async move {
            let working_dir = validate_local_target(&spec.target)?;
            if let Some(model) = spec.model_override.as_deref() {
                validate_cli_arg_value("model_override", model)?;
            }
            if let Some(resume_id) = spec.resume_external_id.as_deref() {
                validate_cli_arg_value("resume_external_id", resume_id)?;
            }

            let mut cmd = Command::new(&command);
            cmd.args(&args)
                .current_dir(&working_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);

            if auth_layer == AuthLayer::PlanCli {
                sanitize_plan_cli_env(&mut cmd);
            }

            let mut child = cmd.spawn().map_err(|err| {
                DriverError::ProcessFailed(format!("failed to spawn command '{command}': {err}"))
            })?;
            let child_pid = Arc::new(AtomicU32::new(child.id().unwrap_or(0)));

            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| DriverError::Io("failed to capture child stdin".to_owned()))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| DriverError::Io("failed to capture child stdout".to_owned()))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| DriverError::Io("failed to capture child stderr".to_owned()))?;

            let stderr_handle = tokio::spawn(drain_bounded(stderr, MAX_STDERR_BYTES));
            let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());

            let active_turn_id = Arc::new(RwLock::new(None::<String>));
            let is_shutting_down = Arc::new(AtomicBool::new(false));
            let is_cancelling_turn = Arc::new(AtomicBool::new(false));
            let pending_permissions: PendingPermissionMap =
                Arc::new(std::sync::Mutex::new(HashMap::new()));

            let notif_turn_id = Arc::clone(&active_turn_id);
            let notif_event_tx = event_tx.clone();
            let req_turn_id = Arc::clone(&active_turn_id);
            let req_shutting_down = Arc::clone(&is_shutting_down);
            let req_cancelling_turn = Arc::clone(&is_cancelling_turn);
            let req_pending_permissions = Arc::clone(&pending_permissions);
            let req_event_tx = event_tx.clone();
            let conn_pending_permissions = Arc::clone(&pending_permissions);

            let (ready_tx, ready_rx) = oneshot::channel::<
                Result<(String, agent_client_protocol::v1::ConnectionTo<Agent>), DriverError>,
            >();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

            let resume_external_id = spec.resume_external_id.clone();
            let cwd_for_init = working_dir.clone();
            let client_name = BrandConfig::load().cli_name;
            let acp_client_name = format!("{client_name}-acp-client");

            let ready_tx_slot = Arc::new(std::sync::Mutex::new(Some(ready_tx)));
            let conn_ready_tx = Arc::clone(&ready_tx_slot);

            let conn_handle = tokio::spawn(async move {
                let inner_ready_tx = Arc::clone(&conn_ready_tx);
                let client_info = Implementation::new(client_name, env!("CARGO_PKG_VERSION"));

                let res = Client
                    .v1()
                    .name(acp_client_name)
                    .on_receive_notification(
                        async move |notif: SessionNotification, _cx| {
                            let turn_id = notif_turn_id.read().ok().and_then(|guard| guard.clone());
                            handle_session_update(
                                notif.update,
                                turn_id.as_deref(),
                                &notif_event_tx,
                            )
                            .await;
                            Ok(())
                        },
                        agent_client_protocol::on_receive_notification!(),
                    )
                    .on_receive_request(
                        async move |req: RequestPermissionRequest,
                                    responder: Responder<RequestPermissionResponse>,
                                    _cx| {
                            handle_permission_request(
                                req,
                                responder,
                                &req_turn_id,
                                &req_shutting_down,
                                &req_cancelling_turn,
                                &req_pending_permissions,
                                &req_event_tx,
                                permission_timeout,
                            )
                            .await;
                            Ok(())
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .connect_with(transport, async move |cx| {
                        let init_resp = match cx
                            .send_request(
                                InitializeRequest::new(ProtocolVersion::V1)
                                    .client_info(client_info),
                            )
                            .block_task()
                            .await
                        {
                            Ok(resp) => resp,
                            Err(err) => {
                                if let Some(tx) = inner_ready_tx
                                    .lock()
                                    .ok()
                                    .and_then(|mut guard| guard.take())
                                {
                                    let _ = tx.send(Err(DriverError::ProtocolError(format!(
                                        "ACP initialize failed: {err}"
                                    ))));
                                }
                                return Err(err);
                            }
                        };

                        let external_session_id = establish_acp_session(
                            &cx,
                            &init_resp.agent_capabilities,
                            resume_external_id.as_deref(),
                            &cwd_for_init,
                        )
                        .await;

                        match external_session_id {
                            Ok(session_id) => {
                                if let Some(tx) = inner_ready_tx
                                    .lock()
                                    .ok()
                                    .and_then(|mut guard| guard.take())
                                {
                                    let _ = tx.send(Ok((session_id, cx.clone())));
                                }
                                tokio::select! {
                                    _ = shutdown_rx => {}
                                    _ = cx.incoming_closed() => {}
                                    _ = cx.terminated() => {}
                                }
                                Ok(())
                            }
                            Err(err) => {
                                if let Some(tx) = inner_ready_tx
                                    .lock()
                                    .ok()
                                    .and_then(|mut guard| guard.take())
                                {
                                    let _ = tx.send(Err(err));
                                }
                                Ok(())
                            }
                        }
                    })
                    .await;

                cancel_all_pending_permissions(&conn_pending_permissions);

                if let Err(err) = res
                    && let Some(tx) = conn_ready_tx.lock().ok().and_then(|mut guard| guard.take())
                {
                    let _ = tx.send(Err(DriverError::ProtocolError(format!(
                        "ACP connection failed: {err}"
                    ))));
                }
            });

            let init_result = match tokio::time::timeout(INIT_TIMEOUT, ready_rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(DriverError::ProtocolError(
                    "ACP connection task terminated before initialization completed".to_owned(),
                )),
                Err(_) => Err(DriverError::ProtocolError(
                    "ACP initialization timed out".to_owned(),
                )),
            };

            let (external_session_id, connection) = match init_result {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = shutdown_tx.send(());
                    conn_handle.abort();
                    let _ = conn_handle.await;
                    reap_child(&mut child).await;
                    let _ = drain_stderr_with_timeout(stderr_handle).await;
                    return Err(err);
                }
            };

            let _ = event_tx
                .send(NormalizedAgentEvent::ExternalSessionBound {
                    external_session_id: external_session_id.clone(),
                })
                .await;

            let session = AcpLiveSession {
                external_session_id,
                connection,
                active_turn_id,
                is_shutting_down,
                is_cancelling_turn,
                pending_permissions,
                event_tx,
                child_pid,
                state: Arc::new(Mutex::new(AcpSessionState {
                    is_shutdown: false,
                    next_turn_seq: 0,
                    active_turn: None,
                    shutdown_tx: Some(shutdown_tx),
                    conn_handle: Some(conn_handle),
                    child: Some(child),
                    stderr_handle: Some(stderr_handle),
                })),
            };

            Ok(Arc::new(session) as Arc<dyn LiveSession>)
        })
    }
}

async fn establish_acp_session(
    cx: &agent_client_protocol::v1::ConnectionTo<Agent>,
    capabilities: &agent_client_protocol::v1::schema::AgentCapabilities,
    resume_external_id: Option<&str>,
    cwd: &Path,
) -> Result<String, DriverError> {
    if let Some(resume_id) = resume_external_id {
        if capabilities.load_session
            && cx
                .send_request(LoadSessionRequest::new(resume_id.to_owned(), cwd))
                .block_task()
                .await
                .is_ok()
        {
            return Ok(resume_id.to_owned());
        }

        if capabilities.session_capabilities.resume.is_some()
            && cx
                .send_request(ResumeSessionRequest::new(resume_id.to_owned(), cwd))
                .block_task()
                .await
                .is_ok()
        {
            return Ok(resume_id.to_owned());
        }
    }

    let response = cx
        .send_request(NewSessionRequest::new(cwd))
        .block_task()
        .await
        .map_err(|err| DriverError::ProtocolError(format!("ACP session/new failed: {err}")))?;
    Ok(response.session_id.to_string())
}

type PendingPermissionMap = Arc<std::sync::Mutex<HashMap<String, PendingAcpPermission>>>;

struct PendingAcpPermission {
    responder: Responder<RequestPermissionResponse>,
    options: Vec<PermissionOption>,
    timeout_handle: Option<JoinHandle<()>>,
}

struct ActiveAcpTurn {
    turn_seq: u64,
    finishing: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
    force_cancel_tx: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

struct AcpSessionState {
    is_shutdown: bool,
    next_turn_seq: u64,
    active_turn: Option<ActiveAcpTurn>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    conn_handle: Option<JoinHandle<()>>,
    child: Option<Child>,
    stderr_handle: Option<JoinHandle<String>>,
}

struct AcpLiveSession {
    external_session_id: String,
    connection: agent_client_protocol::v1::ConnectionTo<Agent>,
    active_turn_id: Arc<RwLock<Option<String>>>,
    is_shutting_down: Arc<AtomicBool>,
    is_cancelling_turn: Arc<AtomicBool>,
    pending_permissions: PendingPermissionMap,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    child_pid: Arc<AtomicU32>,
    state: Arc<Mutex<AcpSessionState>>,
}

impl LiveSession for AcpLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some(self.external_session_id.clone())
    }

    fn tracked_pids(&self) -> Vec<u32> {
        if self.is_shutting_down.load(Ordering::Acquire) {
            return Vec::new();
        }
        let pid = self.child_pid.load(Ordering::Acquire);
        if pid != 0 { vec![pid] } else { Vec::new() }
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let mut guard = loop {
                let mut guard = self.state.lock().await;
                if guard.is_shutdown {
                    return Err(DriverError::InvalidState(
                        "acp session is already shut down".to_owned(),
                    ));
                }
                let finished_turn = if let Some(active) = guard.active_turn.as_ref() {
                    if active.finishing.load(Ordering::SeqCst) || active.handle.is_finished() {
                        guard.active_turn.take()
                    } else {
                        return Err(DriverError::InvalidState(
                            "a turn is already running in this acp session".to_owned(),
                        ));
                    }
                } else {
                    None
                };
                if let Some(turn) = finished_turn {
                    drop(guard);
                    let _ = turn.handle.await;
                    continue;
                }
                break guard;
            };

            guard.next_turn_seq += 1;
            let turn_seq = guard.next_turn_seq;
            let finishing = Arc::new(AtomicBool::new(false));
            let finishing_for_task = Arc::clone(&finishing);

            let turn_id = input.turn_id;
            self.is_cancelling_turn.store(false, Ordering::SeqCst);
            if let Ok(mut turn_guard) = self.active_turn_id.write() {
                *turn_guard = Some(turn_id.clone());
            }

            let _ = self
                .event_tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .await;

            let cancel_requested = Arc::new(AtomicBool::new(false));
            let cancel_flag = Arc::clone(&cancel_requested);
            let (force_cancel_tx, force_cancel_rx) = oneshot::channel::<()>();

            let connection = self.connection.clone();
            let session_id = SessionId::new(self.external_session_id.clone());
            let active_turn_id = Arc::clone(&self.active_turn_id);
            let is_cancelling_turn = Arc::clone(&self.is_cancelling_turn);
            let pending_permissions = Arc::clone(&self.pending_permissions);
            let event_tx = self.event_tx.clone();
            let state = Arc::downgrade(&self.state);
            let prompt_blocks = vec![ContentBlock::from(input.prompt)];

            let handle = tokio::spawn(async move {
                let prompt_fut = connection
                    .send_request(PromptRequest::new(session_id, prompt_blocks))
                    .block_task();

                tokio::select! {
                    biased;
                    _ = force_cancel_rx => {
                        clear_active_turn_id(&active_turn_id);
                        cancel_all_pending_permissions(&pending_permissions);
                        finishing_for_task.store(true, Ordering::SeqCst);
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id,
                                stop_reason: TurnStopReason::Cancelled,
                            })
                            .await;
                    }
                    result = prompt_fut => {
                        clear_active_turn_id(&active_turn_id);
                        cancel_all_pending_permissions(&pending_permissions);
                        match result {
                            Ok(response) => {
                                let stop_reason = match response.stop_reason {
                                    StopReason::Cancelled => TurnStopReason::Cancelled,
                                    StopReason::Refusal => {
                                        let _ = event_tx
                                            .send(NormalizedAgentEvent::SessionError {
                                                code: "acp_refusal".to_owned(),
                                                message: "agent refused to continue the turn".to_owned(),
                                            })
                                            .await;
                                        TurnStopReason::Error
                                    }
                                    _ => TurnStopReason::Completed,
                                };
                                finishing_for_task.store(true, Ordering::SeqCst);
                                let _ = event_tx
                                    .send(NormalizedAgentEvent::TurnFinished {
                                        turn_id,
                                        stop_reason,
                                    })
                                    .await;
                            }
                            Err(err) => {
                                if cancel_flag.load(Ordering::SeqCst) {
                                    finishing_for_task.store(true, Ordering::SeqCst);
                                    let _ = event_tx
                                        .send(NormalizedAgentEvent::TurnFinished {
                                            turn_id,
                                            stop_reason: TurnStopReason::Cancelled,
                                        })
                                        .await;
                                } else {
                                    let _ = event_tx
                                        .send(NormalizedAgentEvent::SessionError {
                                            code: "acp_prompt_error".to_owned(),
                                            message: err.to_string(),
                                        })
                                        .await;
                                    finishing_for_task.store(true, Ordering::SeqCst);
                                    let _ = event_tx
                                        .send(NormalizedAgentEvent::TurnFinished {
                                            turn_id,
                                            stop_reason: TurnStopReason::Error,
                                        })
                                        .await;
                                }
                            }
                        }
                    }
                }

                is_cancelling_turn.store(false, Ordering::SeqCst);
                clear_active_turn(&state, turn_seq).await;
            });

            guard.active_turn = Some(ActiveAcpTurn {
                turn_seq,
                finishing,
                cancel_requested,
                force_cancel_tx: Some(force_cancel_tx),
                handle,
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            self.is_cancelling_turn.store(true, Ordering::SeqCst);
            cancel_all_pending_permissions(&self.pending_permissions);

            let active = {
                let mut guard = self.state.lock().await;
                guard.active_turn.take()
            };

            if let Some(turn) = active {
                let forced_timeout = cancel_active_turn(
                    &self.connection,
                    &self.external_session_id,
                    &self.pending_permissions,
                    turn,
                )
                .await;
                if forced_timeout {
                    // タイムアウトによる強制キャンセル時はプロトコル同期喪失とみなし、
                    // セッションを使用不可にして子プロセスを回収する。
                    self.is_shutting_down.store(true, Ordering::SeqCst);
                    cancel_all_pending_permissions(&self.pending_permissions);
                    let (shutdown_tx, conn_handle, child, stderr_handle) = {
                        let mut guard = self.state.lock().await;
                        guard.is_shutdown = true;
                        (
                            guard.shutdown_tx.take(),
                            guard.conn_handle.take(),
                            guard.child.take(),
                            guard.stderr_handle.take(),
                        )
                    };
                    teardown_session_resources(
                        shutdown_tx,
                        conn_handle,
                        child,
                        stderr_handle,
                        &self.child_pid,
                    )
                    .await;
                }
            }
            self.is_cancelling_turn.store(false, Ordering::SeqCst);
            Ok(())
        })
    }

    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let (pending, outcome) = {
                let mut map = self
                    .pending_permissions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(entry) = map.get(attention_id) else {
                    return Err(DriverError::InvalidState(format!(
                        "no pending ACP permission request for attention_id '{attention_id}'"
                    )));
                };
                // 事前検証が失敗した場合は Responder を消費せずマップに保持する。
                let outcome = resolve_permission_outcome(&entry.options, &decision)?;
                let pending = map.remove(attention_id).expect("entry just verified");
                (pending, outcome)
            };

            if let Some(handle) = pending.timeout_handle {
                handle.abort();
            }

            let final_outcome = if pending.responder.cancellation().is_cancelled() {
                RequestPermissionOutcome::Cancelled
            } else {
                outcome
            };

            pending
                .responder
                .respond(RequestPermissionResponse::new(final_outcome))
                .map_err(|err| {
                    DriverError::ProtocolError(format!(
                        "failed to send ACP permission response: {err}"
                    ))
                })?;

            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            self.is_shutting_down.store(true, Ordering::SeqCst);
            cancel_all_pending_permissions(&self.pending_permissions);

            let (active, shutdown_tx, conn_handle, child, stderr_handle) = {
                let mut guard = self.state.lock().await;
                guard.is_shutdown = true;
                (
                    guard.active_turn.take(),
                    guard.shutdown_tx.take(),
                    guard.conn_handle.take(),
                    guard.child.take(),
                    guard.stderr_handle.take(),
                )
            };

            if let Some(turn) = active {
                let _ = cancel_active_turn(
                    &self.connection,
                    &self.external_session_id,
                    &self.pending_permissions,
                    turn,
                )
                .await;
            }

            teardown_session_resources(
                shutdown_tx,
                conn_handle,
                child,
                stderr_handle,
                &self.child_pid,
            )
            .await;
            cancel_all_pending_permissions(&self.pending_permissions);

            Ok(())
        })
    }
}

async fn teardown_session_resources(
    shutdown_tx: Option<oneshot::Sender<()>>,
    conn_handle: Option<JoinHandle<()>>,
    child: Option<Child>,
    stderr_handle: Option<JoinHandle<String>>,
    child_pid: &AtomicU32,
) {
    if let Some(tx) = shutdown_tx {
        let _ = tx.send(());
    }

    if let Some(mut handle) = conn_handle
        && tokio::time::timeout(SHUTDOWN_GRACE_TIMEOUT, &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }

    if let Some(mut child) = child {
        reap_child(&mut child).await;
    }
    child_pid.store(0, Ordering::Release);

    if let Some(handle) = stderr_handle {
        let _ = drain_stderr_with_timeout(handle).await;
    }
}

async fn drain_stderr_with_timeout(mut handle: JoinHandle<String>) -> String {
    match tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut handle).await {
        Ok(Ok(text)) => text,
        Ok(Err(_)) => String::new(),
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            String::new()
        }
    }
}

/// アクティブなターンをキャンセルする。タイムアウトで強制中断した場合は `true` を返す。
async fn cancel_active_turn(
    connection: &agent_client_protocol::v1::ConnectionTo<Agent>,
    external_session_id: &str,
    pending_permissions: &PendingPermissionMap,
    mut turn: ActiveAcpTurn,
) -> bool {
    // ACP v1 仕様: session/cancel 送信前に未解決の権限要求をすべて Cancelled 応答で解放する。
    cancel_all_pending_permissions(pending_permissions);

    if turn.finishing.load(Ordering::SeqCst) || turn.handle.is_finished() {
        let _ = turn.handle.await;
        return false;
    }

    turn.cancel_requested.store(true, Ordering::SeqCst);
    let _ = connection.send_notification(CancelNotification::new(SessionId::new(
        external_session_id.to_owned(),
    )));

    if tokio::time::timeout(CANCEL_WAIT_TIMEOUT, &mut turn.handle)
        .await
        .is_err()
    {
        cancel_all_pending_permissions(pending_permissions);
        if let Some(tx) = turn.force_cancel_tx.take() {
            let _ = tx.send(());
        }
        let _ = turn.handle.await;
        return true;
    }
    false
}

/// ACP `session/request_permission` をノンブロッキングで捕捉し、AttentionRequired を送出する。
#[allow(clippy::too_many_arguments)]
async fn handle_permission_request(
    req: RequestPermissionRequest,
    responder: Responder<RequestPermissionResponse>,
    active_turn_id: &Arc<RwLock<Option<String>>>,
    is_shutting_down: &Arc<AtomicBool>,
    is_cancelling_turn: &Arc<AtomicBool>,
    pending_permissions: &PendingPermissionMap,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
    permission_timeout: Duration,
) {
    if is_shutting_down.load(Ordering::SeqCst) || is_cancelling_turn.load(Ordering::SeqCst) {
        let _ = responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
        return;
    }

    let Some(turn_id) = active_turn_id.read().ok().and_then(|guard| guard.clone()) else {
        let _ = responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
        return;
    };

    let should_reject = || {
        is_shutting_down.load(Ordering::SeqCst)
            || is_cancelling_turn.load(Ordering::SeqCst)
            || active_turn_id
                .read()
                .ok()
                .and_then(|guard| guard.clone())
                .as_deref()
                != Some(turn_id.as_str())
    };

    let attention_id = new_id("att");
    let attention_options: Vec<AttentionOption> = req
        .options
        .iter()
        .map(|opt| AttentionOption {
            option_id: opt.option_id.to_string(),
            label: opt.name.clone(),
            description: None,
            tone: map_permission_option_tone(opt.kind),
        })
        .collect();

    let tool_call_id = req.tool_call.tool_call_id.to_string();
    let title = req
        .tool_call
        .fields
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| tool_call_id.clone());
    let reason = format!("ACP tool permission required: {title}");
    let description = Some(format!("Tool call '{tool_call_id}' requires approval."));
    let payload_json = serde_json::to_string(&serde_json::json!({
        "toolCallId": tool_call_id,
        "title": req.tool_call.fields.title,
        "kind": req.tool_call.fields.kind,
        "status": req.tool_call.fields.status,
        "rawInput": req.tool_call.fields.raw_input,
        "locations": req.tool_call.fields.locations,
    }))
    .ok();

    // マップ登録前の最終確認: シャットダウン・キャンセル・ターン切替中なら即 Cancelled を返す。
    if should_reject() {
        let _ = responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
        return;
    }

    {
        // ロックを保持したままタイムアウト監視タスクを spawn してからマップへ登録することで、
        // permission_timeout == Duration::ZERO 時でも map.insert より先に map.remove が走るレースを防ぐ。
        let mut map = pending_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let timeout_permissions = Arc::clone(pending_permissions);
        let timeout_attention_id = attention_id.clone();
        let timeout_handle = tokio::spawn(async move {
            tokio::time::sleep(permission_timeout).await;
            let expired = timeout_permissions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&timeout_attention_id);
            if let Some(pending) = expired {
                let _ = pending.responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ));
            }
        });
        map.insert(
            attention_id.clone(),
            PendingAcpPermission {
                responder,
                options: req.options,
                timeout_handle: Some(timeout_handle),
            },
        );
    }

    // マップ登録直後の再確認: cancel_turn / ターン終了との TOCTOU レースで滑り込んだ場合は即回収する。
    if should_reject() {
        let removed = pending_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&attention_id);
        if let Some(pending) = removed {
            if let Some(handle) = pending.timeout_handle {
                handle.abort();
            }
            let _ = pending.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }
        return;
    }

    let event = NormalizedAgentEvent::AttentionRequired {
        turn_id,
        attention_id: attention_id.clone(),
        reason,
        kind: Some(AttentionKind::ToolApproval),
        title: Some(title),
        description,
        payload_json,
        options: attention_options,
    };

    let sent = match event_tx.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(ev)) => {
            matches!(
                tokio::time::timeout(PERMISSION_EVENT_SEND_TIMEOUT, event_tx.send(ev)).await,
                Ok(Ok(()))
            )
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    };

    if !sent {
        let removed = pending_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&attention_id);
        if let Some(pending) = removed {
            if let Some(handle) = pending.timeout_handle {
                handle.abort();
            }
            let _ = pending.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }
    }
}

fn map_permission_option_tone(kind: PermissionOptionKind) -> AttentionOptionTone {
    match kind {
        PermissionOptionKind::AllowOnce => AttentionOptionTone::ApproveOnce,
        PermissionOptionKind::AllowAlways => AttentionOptionTone::ApproveAlways,
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
            AttentionOptionTone::Deny
        }
        _ => AttentionOptionTone::Neutral,
    }
}

fn resolve_permission_outcome(
    options: &[PermissionOption],
    decision: &AttentionDecision,
) -> Result<RequestPermissionOutcome, DriverError> {
    match decision {
        AttentionDecision::Approve => options
            .iter()
            .find(|opt| opt.kind == PermissionOptionKind::AllowOnce)
            .or_else(|| {
                options
                    .iter()
                    .find(|opt| opt.kind == PermissionOptionKind::AllowAlways)
            })
            .map(|opt| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    opt.option_id.clone(),
                ))
            })
            .ok_or_else(|| {
                DriverError::InvalidState(
                    "no allow option available for ACP permission request".to_owned(),
                )
            }),
        AttentionDecision::ApproveAlways => options
            .iter()
            .find(|opt| opt.kind == PermissionOptionKind::AllowAlways)
            .or_else(|| {
                options
                    .iter()
                    .find(|opt| opt.kind == PermissionOptionKind::AllowOnce)
            })
            .map(|opt| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    opt.option_id.clone(),
                ))
            })
            .ok_or_else(|| {
                DriverError::InvalidState(
                    "no allow option available for ACP permission request".to_owned(),
                )
            }),
        AttentionDecision::Deny { .. } => {
            let rejected = options
                .iter()
                .find(|opt| opt.kind == PermissionOptionKind::RejectOnce)
                .or_else(|| {
                    options
                        .iter()
                        .find(|opt| opt.kind == PermissionOptionKind::RejectAlways)
                });
            match rejected {
                Some(opt) => Ok(RequestPermissionOutcome::Selected(
                    SelectedPermissionOutcome::new(opt.option_id.clone()),
                )),
                None => Ok(RequestPermissionOutcome::Cancelled),
            }
        }
        AttentionDecision::SelectOption { option_id } => options
            .iter()
            .find(|opt| opt.option_id.0.as_ref() == option_id.as_str())
            .map(|opt| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    opt.option_id.clone(),
                ))
            })
            .ok_or_else(|| {
                DriverError::InvalidState(format!("unknown ACP permission option_id '{option_id}'"))
            }),
        AttentionDecision::TextResponse { .. } | AttentionDecision::SecretResponse { .. } => {
            Err(DriverError::InvalidState(
                "text/secret response is incompatible with ACP permission request".to_owned(),
            ))
        }
    }
}

fn cancel_all_pending_permissions(pending_permissions: &PendingPermissionMap) {
    let drained: Vec<PendingAcpPermission> = {
        let mut map = pending_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.drain().map(|(_, pending)| pending).collect()
    };

    for pending in drained {
        if let Some(handle) = pending.timeout_handle {
            handle.abort();
        }
        let _ = pending.responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }
}

async fn reap_child(child: &mut Child) {
    if tokio::time::timeout(SHUTDOWN_GRACE_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

async fn handle_session_update(
    update: SessionUpdate,
    turn_id: Option<&str>,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
) {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            let Some(turn_id) = turn_id else {
                return;
            };
            if let Some(text) = extract_content_block_text(&chunk.content)
                && !text.is_empty()
            {
                let _ = event_tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: turn_id.to_owned(),
                        delta: text,
                    })
                    .await;
            }
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            let Some(turn_id) = turn_id else {
                return;
            };
            if let Some(text) = extract_content_block_text(&chunk.content)
                && !text.is_empty()
            {
                let _ = event_tx
                    .send(NormalizedAgentEvent::ThoughtDelta {
                        turn_id: turn_id.to_owned(),
                        delta: text,
                    })
                    .await;
            }
        }
        SessionUpdate::ToolCall(tc) => {
            let Some(turn_id) = turn_id else {
                return;
            };
            let call_id = tc.tool_call_id.to_string();
            let tool_name = tc.name.unwrap_or_else(|| tc.title.clone());
            let arguments_json = tc
                .raw_input
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "{}".to_owned());

            let _ = event_tx
                .send(NormalizedAgentEvent::ToolCallRequested {
                    turn_id: turn_id.to_owned(),
                    call_id: call_id.clone(),
                    tool_name,
                    arguments_json,
                })
                .await;

            for item in &tc.content {
                if let Some(delta) = extract_tool_call_content_text(item) {
                    let _ = event_tx
                        .send(NormalizedAgentEvent::ToolCallOutputDelta {
                            turn_id: turn_id.to_owned(),
                            call_id: call_id.clone(),
                            delta,
                        })
                        .await;
                }
            }

            if matches!(
                tc.status,
                ToolCallStatus::Completed | ToolCallStatus::Failed
            ) {
                let summary = tc
                    .raw_output
                    .as_ref()
                    .map(format_json_summary)
                    .or_else(|| (!tc.title.is_empty()).then_some(tc.title));
                let _ = event_tx
                    .send(NormalizedAgentEvent::ToolCallCompleted {
                        turn_id: turn_id.to_owned(),
                        call_id,
                        is_error: tc.status == ToolCallStatus::Failed,
                        summary,
                    })
                    .await;
            }
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let Some(turn_id) = turn_id else {
                return;
            };
            let call_id = update.tool_call_id.to_string();
            let mut last_content_text = None;

            if let Some(contents) = update.fields.content.as_ref() {
                for item in contents {
                    if let Some(delta) = extract_tool_call_content_text(item) {
                        last_content_text = Some(delta.clone());
                        let _ = event_tx
                            .send(NormalizedAgentEvent::ToolCallOutputDelta {
                                turn_id: turn_id.to_owned(),
                                call_id: call_id.clone(),
                                delta,
                            })
                            .await;
                    }
                }
            } else if let Some(raw_output) = update.fields.raw_output.as_ref()
                && !matches!(
                    update.fields.status,
                    Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
                )
            {
                let _ = event_tx
                    .send(NormalizedAgentEvent::ToolCallOutputDelta {
                        turn_id: turn_id.to_owned(),
                        call_id: call_id.clone(),
                        delta: format_json_summary(raw_output),
                    })
                    .await;
            }

            if let Some(status) = update.fields.status
                && matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed)
            {
                let summary = update
                    .fields
                    .raw_output
                    .as_ref()
                    .map(format_json_summary)
                    .or(last_content_text)
                    .or(update.fields.title);
                let _ = event_tx
                    .send(NormalizedAgentEvent::ToolCallCompleted {
                        turn_id: turn_id.to_owned(),
                        call_id,
                        is_error: status == ToolCallStatus::Failed,
                        summary,
                    })
                    .await;
            }
        }
        SessionUpdate::UsageUpdate(usage) => {
            let _ = event_tx
                .send(NormalizedAgentEvent::UsageReported {
                    turn_id: turn_id.map(str::to_owned),
                    input_tokens: usage.used,
                    output_tokens: 0,
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    cost_microdollars: None,
                })
                .await;
        }
        _ => {}
    }
}

fn extract_content_block_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        _ => None,
    }
}

fn extract_tool_call_content_text(item: &ToolCallContent) -> Option<String> {
    match item {
        ToolCallContent::Content(content) => {
            extract_content_block_text(&content.content).filter(|text| !text.is_empty())
        }
        _ => None,
    }
}

fn format_json_summary(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn clear_active_turn_id(active_turn_id: &Arc<RwLock<Option<String>>>) {
    if let Ok(mut guard) = active_turn_id.write() {
        *guard = None;
    }
}

async fn clear_active_turn(state: &Weak<Mutex<AcpSessionState>>, turn_seq: u64) {
    let Some(state) = state.upgrade() else {
        return;
    };
    let mut guard = state.lock().await;
    if guard
        .active_turn
        .as_ref()
        .is_some_and(|turn| turn.turn_seq == turn_seq)
    {
        guard.active_turn = None;
    }
}

async fn drain_bounded<R: tokio::io::AsyncRead + Unpin>(mut reader: R, limit: usize) -> String {
    let mut captured = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if captured.len() < limit {
                    let remaining = limit - captured.len();
                    let take = remaining.min(n);
                    captured.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

fn validate_local_target(target: &ExecutionTarget) -> Result<PathBuf, DriverError> {
    match target {
        ExecutionTarget::Local { working_dir } => validate_workspace_root(Path::new(working_dir))
            .map_err(|err| DriverError::InvalidState(err.to_string())),
        ExecutionTarget::SshLease { target_id, .. } => Err(DriverError::UnsupportedTarget(
            format!("ssh_lease target '{target_id}' is not supported by acp driver"),
        )),
    }
}

fn validate_cli_arg_value(field: &str, value: &str) -> Result<(), DriverError> {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(DriverError::InvalidState(format!(
            "invalid {field}: must be non-empty, not start with '-', and contain no control or whitespace characters"
        )));
    }
    Ok(())
}

fn resolve_command_availability(command: &str) -> DriverAvailability {
    if command.trim().is_empty() {
        return DriverAvailability {
            available: false,
            resolved_command: None,
            reason: Some("command is empty".to_owned()),
        };
    }

    if let Some(resolved) = find_executable(command) {
        DriverAvailability {
            available: true,
            resolved_command: Some(resolved.to_string_lossy().into_owned()),
            reason: None,
        }
    } else {
        DriverAvailability {
            available: false,
            resolved_command: None,
            reason: Some(format!("executable '{command}' was not found on PATH")),
        }
    }
}

fn find_executable(command: &str) -> Option<PathBuf> {
    let candidate = Path::new(command);
    let has_separator = command.contains('/') || command.contains('\\') || candidate.is_absolute();
    if has_separator {
        return check_candidate_path(candidate);
    }

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        if let Some(found) = check_candidate_path(&dir.join(command)) {
            return Some(found);
        }
    }
    None
}

#[cfg(windows)]
fn windows_pathext_entries() -> Vec<String> {
    let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_owned()
            } else {
                format!(".{ext}")
            }
        })
        .collect();
    if exts.is_empty() {
        exts = [".COM", ".EXE", ".BAT", ".CMD"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    }
    exts
}

fn check_candidate_path(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let pathext = windows_pathext_entries();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let dot_ext = format!(".{ext}");
            if pathext.iter().any(|p| p.eq_ignore_ascii_case(&dot_ext)) {
                return path.is_file().then(|| path.to_path_buf());
            }
        }

        for ext in &pathext {
            let mut with_ext = path.as_os_str().to_os_string();
            with_ext.push(ext);
            let with_ext_path = PathBuf::from(with_ext);
            if with_ext_path.is_file() {
                return Some(with_ext_path);
            }
        }

        None
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path).ok()?;
        if metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0) {
            return Some(path.to_path_buf());
        }
        None
    }

    #[cfg(not(any(windows, unix)))]
    {
        path.is_file().then(|| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_mock_agent_cli(tag: &str) -> (PathBuf, PathBuf) {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("mock_agent_cli.rs");
        let out_dir = std::env::temp_dir().join(format!(
            "nexum-acp-pid-test-{tag}-{}-{}",
            std::process::id(),
            new_id("tmp")
        ));
        std::fs::create_dir_all(&out_dir).expect("create temp dir for mock cli");
        let bin_name = if cfg!(windows) {
            "mock_agent_cli.exe"
        } else {
            "mock_agent_cli"
        };
        let out_bin = out_dir.join(bin_name);
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
        let output = std::process::Command::new(rustc)
            .arg("--edition")
            .arg("2021")
            .arg(&src)
            .arg("-o")
            .arg(&out_bin)
            .output()
            .expect("invoke rustc");
        assert!(
            output.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        (out_dir, out_bin)
    }

    #[tokio::test]
    async fn acpセッション稼働中にtracked_pidsが非ゼロpidを返しshutdown後に空になる() {
        let (tmp_dir, bin) = compile_mock_agent_cli("acp");
        let driver = AcpDriver::new(
            "acp-test",
            "ACP Test",
            bin.to_string_lossy().into_owned(),
            vec!["--mode".to_owned(), "acp".to_owned()],
        );
        let (tx, _rx) = mpsc::channel(32);
        let session = driver
            .start_session(
                SessionStartSpec {
                    session_id: "sess_acp_pid".to_owned(),
                    driver_id: "acp-test".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: nexum_contracts::PermissionMode::default(),
                },
                tx,
            )
            .await
            .expect("start acp session");

        let pids = session.tracked_pids();
        assert_eq!(pids.len(), 1);
        assert!(pids[0] > 0);

        session.shutdown().await.expect("shutdown acp session");
        assert!(session.tracked_pids().is_empty());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
