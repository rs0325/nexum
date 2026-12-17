//! Claude Code CLI (`stream-json`) 外部エージェントドライバー実装モジュール。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ExecutionTarget,
    NormalizedAgentEvent, PermissionMode, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::presets::ExternalAgentPreset;
use nexum_core::security::{sanitize_plan_cli_env, validate_workspace_root};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::runtime_override::{
    DriverRuntimeOverride, apply_home_dir_env, resolve_command_availability,
    validate_binary_path_override, validate_home_dir_override,
};

const DEFAULT_CLAUDE_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
];
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_STDOUT_LINE_BYTES: usize = 16 * 1024 * 1024;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const STDIN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Claude Code CLI (`stream-json`) をサブプロセス実行する外部エージェントドライバー。
#[derive(Debug, Clone)]
pub struct ClaudeCliDriver {
    driver_id: String,
    display_name: String,
    command: String,
    args: Vec<String>,
    auth_layer: AuthLayer,
    supports_native_resume: bool,
    supports_fork_session: bool,
    home_dir_env: Option<String>,
    runtime_override: Arc<RwLock<DriverRuntimeOverride>>,
}

impl ClaudeCliDriver {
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
            home_dir_env: preset.home_dir_env,
            runtime_override: Arc::new(RwLock::new(DriverRuntimeOverride::default())),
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
            supports_fork_session: true,
            home_dir_env: None,
            runtime_override: Arc::new(RwLock::new(DriverRuntimeOverride::default())),
        }
    }

    /// 実行時設定上書き（有効/無効・表示名・バイナリパス・ホームディレクトリ）をスレッドセーフに適用する。
    pub fn apply_runtime_override(&self, override_cfg: DriverRuntimeOverride) {
        if let Ok(mut guard) = self.runtime_override.write() {
            *guard = override_cfg;
        }
    }

    /// 現在適用中の実行時設定上書きを取得する。
    pub fn runtime_override(&self) -> DriverRuntimeOverride {
        self.runtime_override
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl AgentDriver for ClaudeCliDriver {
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
        let ov = self.runtime_override();
        let default_command = self.command.clone();
        Box::pin(async move {
            if !ov.enabled {
                return DriverAvailability {
                    available: false,
                    resolved_command: None,
                    reason: Some("driver is disabled by provider connection settings".to_owned()),
                };
            }
            let command = match ov.binary_path.as_deref() {
                Some(raw) => match validate_binary_path_override(raw) {
                    Ok(validated) => validated,
                    Err(err) => {
                        return DriverAvailability {
                            available: false,
                            resolved_command: None,
                            reason: Some(err.to_string()),
                        };
                    }
                },
                None => default_command,
            };
            resolve_command_availability(&command)
        })
    }

    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let runtime_override = Arc::clone(&self.runtime_override);
        let driver_id = self.driver_id.clone();
        let default_command = self.command.clone();
        let args = if self.args.is_empty() {
            DEFAULT_CLAUDE_ARGS
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect()
        } else {
            self.args.clone()
        };
        let auth_layer = self.auth_layer;
        let default_home_dir_env = self.home_dir_env.clone();

        Box::pin(async move {
            let ov = runtime_override
                .read()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            if !ov.enabled {
                return Err(DriverError::Unavailable(format!(
                    "driver '{driver_id}' is disabled by provider connection settings"
                )));
            }
            if let Some(raw) = ov.binary_path.as_deref() {
                validate_binary_path_override(raw)?;
            }
            if let Some(raw_home) = ov.home_dir.as_deref() {
                validate_home_dir_override(raw_home)?;
            }
            let config = ClaudeSessionConfig {
                driver_id,
                default_command,
                args,
                auth_layer,
                default_home_dir_env,
                runtime_override,
            };
            let working_dir = validate_local_target(&spec.target)?;
            if let Some(model) = spec.model_override.as_deref() {
                validate_cli_arg_value("model_override", model)?;
            }
            if let Some(resume_id) = spec.resume_external_id.as_deref() {
                validate_cli_arg_value("resume_external_id", resume_id)?;
            }

            let pending_fork_session = spec.fork_session && spec.resume_external_id.is_some();
            let session = ClaudeLiveSession {
                config,
                working_dir,
                model_override: spec.model_override,
                external_session_id: Arc::new(RwLock::new(spec.resume_external_id)),
                announced_external_session_id: Arc::new(Mutex::new(None)),
                event_tx,
                active_child_pid: Arc::new(AtomicU32::new(0)),
                state: Arc::new(Mutex::new(ClaudeSessionState {
                    is_shutdown: false,
                    pending_fork_session,
                    next_turn_seq: 0,
                    active_turn: None,
                })),
            };

            Ok(Arc::new(session) as Arc<dyn LiveSession>)
        })
    }
}

#[derive(Debug, Clone)]
struct ClaudeSessionConfig {
    driver_id: String,
    default_command: String,
    args: Vec<String>,
    auth_layer: AuthLayer,
    default_home_dir_env: Option<String>,
    runtime_override: Arc<RwLock<DriverRuntimeOverride>>,
}

struct ActiveClaudeTurn {
    turn_seq: u64,
    finishing: Arc<AtomicBool>,
    cancel_tx: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

struct ClaudeSessionState {
    is_shutdown: bool,
    pending_fork_session: bool,
    next_turn_seq: u64,
    active_turn: Option<ActiveClaudeTurn>,
}

struct ActivePidResetGuard(Arc<AtomicU32>);

impl Drop for ActivePidResetGuard {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

struct ClaudeLiveSession {
    config: ClaudeSessionConfig,
    working_dir: PathBuf,
    model_override: Option<String>,
    external_session_id: Arc<RwLock<Option<String>>>,
    announced_external_session_id: Arc<Mutex<Option<String>>>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    active_child_pid: Arc<AtomicU32>,
    state: Arc<Mutex<ClaudeSessionState>>,
}

impl LiveSession for ClaudeLiveSession {
    fn external_session_id(&self) -> Option<String> {
        self.external_session_id
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn tracked_pids(&self) -> Vec<u32> {
        let pid = self.active_child_pid.load(Ordering::Acquire);
        if pid != 0 { vec![pid] } else { Vec::new() }
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let mut guard = loop {
                let mut guard = self.state.lock().await;
                if guard.is_shutdown {
                    return Err(DriverError::InvalidState(
                        "claude session is already shut down".to_owned(),
                    ));
                }
                let finished_turn = if let Some(active) = guard.active_turn.as_ref() {
                    if active.finishing.load(Ordering::SeqCst) || active.handle.is_finished() {
                        guard.active_turn.take()
                    } else {
                        return Err(DriverError::InvalidState(
                            "a turn is already running in this claude session".to_owned(),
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

            let resume_id = self.external_session_id();
            if let Some(id) = resume_id.as_deref() {
                validate_cli_arg_value("resume_external_id", id)?;
            }
            if let Some(model) = self.model_override.as_deref() {
                validate_cli_arg_value("model_override", model)?;
            }

            let user_payload = serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": input.prompt,
                }
            });
            let mut payload_line = serde_json::to_string(&user_payload).map_err(|err| {
                DriverError::ProtocolError(format!("failed to serialize user turn payload: {err}"))
            })?;
            payload_line.push('\n');

            let use_fork = guard.pending_fork_session && resume_id.is_some();
            let turn_args = build_claude_turn_args(
                &self.config.args,
                resume_id.as_deref(),
                use_fork,
                self.model_override.as_deref(),
                input.permission_mode,
            );

            let ov = self
                .config
                .runtime_override
                .read()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            if !ov.enabled {
                return Err(DriverError::Unavailable(format!(
                    "driver '{}' is disabled by provider connection settings",
                    self.config.driver_id
                )));
            }
            let effective_command = match ov.binary_path.as_deref() {
                Some(raw) => validate_binary_path_override(raw)?,
                None => self.config.default_command.clone(),
            };
            let effective_home_dir_env = ov
                .home_dir_env
                .clone()
                .or_else(|| self.config.default_home_dir_env.clone());

            let mut cmd = Command::new(&effective_command);
            cmd.args(&turn_args);

            cmd.current_dir(&self.working_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);

            if self.config.auth_layer == AuthLayer::PlanCli {
                sanitize_plan_cli_env(&mut cmd);
            }
            apply_home_dir_env(
                &mut cmd,
                effective_home_dir_env.as_deref(),
                ov.home_dir.as_deref(),
            )?;

            let mut child = cmd.spawn().map_err(|err| {
                DriverError::ProcessFailed(format!(
                    "failed to spawn command '{effective_command}': {err}"
                ))
            })?;
            let active_pid_guard = ActivePidResetGuard(Arc::clone(&self.active_child_pid));
            self.active_child_pid
                .store(child.id().unwrap_or(0), Ordering::Release);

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

            // 子プロセス起動とターン開始が確定した時点で初回フォーク指定を消費する。
            if use_fork {
                guard.pending_fork_session = false;
            }

            guard.next_turn_seq += 1;
            let turn_seq = guard.next_turn_seq;
            let finishing = Arc::new(AtomicBool::new(false));
            let finishing_for_task = Arc::clone(&finishing);

            let turn_id = input.turn_id;
            let _ = self
                .event_tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .await;

            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
            let event_tx = self.event_tx.clone();
            let external_session_id = Arc::clone(&self.external_session_id);
            let announced_external_session_id = Arc::clone(&self.announced_external_session_id);
            let state = Arc::clone(&self.state);
            let payload_bytes = payload_line.into_bytes();

            let handle = tokio::spawn(async move {
                run_claude_turn(
                    child,
                    active_pid_guard,
                    stdin,
                    payload_bytes,
                    stdout,
                    stderr,
                    turn_id,
                    cancel_rx,
                    finishing_for_task,
                    event_tx,
                    external_session_id,
                    announced_external_session_id,
                )
                .await;
                clear_active_turn(&state, turn_seq).await;
            });

            guard.active_turn = Some(ActiveClaudeTurn {
                turn_seq,
                finishing,
                cancel_tx: Some(cancel_tx),
                handle,
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let active = {
                let mut guard = self.state.lock().await;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                if !turn.finishing.load(Ordering::SeqCst)
                    && !turn.handle.is_finished()
                    && let Some(cancel_tx) = turn.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }
                let _ = turn.handle.await;
            }
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let active = {
                let mut guard = self.state.lock().await;
                guard.is_shutdown = true;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                if !turn.finishing.load(Ordering::SeqCst)
                    && !turn.handle.is_finished()
                    && let Some(cancel_tx) = turn.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }
                let _ = turn.handle.await;
            }
            Ok(())
        })
    }
}

/// `PermissionMode` に対応する Claude Code CLI の `--permission-mode` 引数値を返す。
///
/// `ApprovalRequired` は全 CLI バージョン互換の安全な既定承認動作とするため `None` を返す。
pub fn permission_mode_cli_value(mode: PermissionMode) -> Option<&'static str> {
    match mode {
        PermissionMode::ApprovalRequired => None,
        PermissionMode::AutoEdit => Some("acceptEdits"),
        PermissionMode::Auto => Some("auto"),
        PermissionMode::FullAccess => Some("bypassPermissions"),
        PermissionMode::Plan => Some("plan"),
    }
}

fn build_claude_turn_args(
    preset_args: &[String],
    resume_id: Option<&str>,
    use_fork: bool,
    model_override: Option<&str>,
    permission_mode: PermissionMode,
) -> Vec<String> {
    let permission_cli_value = permission_mode_cli_value(permission_mode);
    let mut args = filter_preset_args(
        preset_args,
        resume_id.is_some(),
        use_fork || resume_id.is_some(),
        model_override.is_some(),
        true,
    );
    if let Some(id) = resume_id {
        args.push("--resume".to_owned());
        args.push(id.to_owned());
    }
    if use_fork {
        args.push("--fork-session".to_owned());
    }
    if let Some(model) = model_override {
        args.push("--model".to_owned());
        args.push(model.to_owned());
    }
    if let Some(perm) = permission_cli_value {
        args.push("--permission-mode".to_owned());
        args.push(perm.to_owned());
    }
    args
}

fn filter_preset_args(
    args: &[String],
    strip_resume: bool,
    strip_fork: bool,
    strip_model: bool,
    strip_permission_mode: bool,
) -> Vec<String> {
    let mut filtered = Vec::with_capacity(args.len());
    let mut skip_next = false;

    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if strip_resume {
            if arg == "--resume" || arg == "-r" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--resume=") || arg.starts_with("-r=") {
                continue;
            }
        }
        if strip_fork && arg == "--fork-session" {
            continue;
        }
        if strip_model {
            if arg == "--model" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--model=") {
                continue;
            }
        }
        if strip_permission_mode {
            if arg == "--permission-mode" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--permission-mode=") {
                continue;
            }
        }
        filtered.push(arg.clone());
    }

    filtered
}

async fn write_and_close_stdin(
    mut stdin: tokio::process::ChildStdin,
    bytes: Vec<u8>,
) -> std::io::Result<()> {
    stdin.write_all(&bytes).await?;
    stdin.flush().await?;
    stdin.shutdown().await?;
    Ok(())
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

async fn join_stdin_with_timeout(
    mut handle: JoinHandle<std::io::Result<()>>,
) -> Option<std::io::Error> {
    match tokio::time::timeout(STDIN_JOIN_TIMEOUT, &mut handle).await {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(err))) => {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                None
            } else {
                Some(err)
            }
        }
        Ok(Err(_)) => None,
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            None
        }
    }
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = newline_pos + 1;
            if buf.len().saturating_add(chunk_len) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("stdout line exceeded maximum allowed size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&available[..newline_pos]);
            reader.consume(chunk_len);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            break;
        } else {
            let chunk_len = available.len();
            if buf.len().saturating_add(chunk_len) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("stdout line exceeded maximum allowed size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(chunk_len);
        }
    }

    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

async fn emit_turn_finished(
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
    finishing: &AtomicBool,
    turn_id: String,
    stop_reason: TurnStopReason,
) {
    finishing.store(true, Ordering::SeqCst);
    let _ = event_tx
        .send(NormalizedAgentEvent::TurnFinished {
            turn_id,
            stop_reason,
        })
        .await;
}

struct PendingToolUse {
    call_id: String,
    tool_name: String,
    partial_json: String,
}

#[derive(Default)]
struct TurnParseState {
    streamed_text: bool,
    streamed_thought: bool,
    pending_tool_blocks: HashMap<u64, PendingToolUse>,
    emitted_tool_calls: HashSet<String>,
    result_received: bool,
    result_is_error: bool,
    result_error_message: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn run_claude_turn(
    mut child: tokio::process::Child,
    _active_pid_guard: ActivePidResetGuard,
    stdin: tokio::process::ChildStdin,
    payload_bytes: Vec<u8>,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    turn_id: String,
    mut cancel_rx: oneshot::Receiver<()>,
    finishing: Arc<AtomicBool>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    external_session_id: Arc<RwLock<Option<String>>>,
    announced_external_session_id: Arc<Mutex<Option<String>>>,
) {
    let stdin_handle = tokio::spawn(write_and_close_stdin(stdin, payload_bytes));
    let stderr_handle = tokio::spawn(drain_bounded(stderr, MAX_STDERR_BYTES));
    let mut stdout_reader = BufReader::new(stdout);
    let mut parse_state = TurnParseState::default();

    loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                stdin_handle.abort();
                let _ = child.start_kill();
                let _ = child.wait().await;
                let _ = drain_stderr_with_timeout(stderr_handle).await;
                emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Cancelled).await;
                return;
            }
            line_res = read_bounded_line(&mut stdout_reader, MAX_STDOUT_LINE_BYTES) => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                            process_stream_json_line(
                                &value,
                                &turn_id,
                                &mut parse_state,
                                &event_tx,
                                &external_session_id,
                                &announced_external_session_id,
                            )
                            .await;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        stdin_handle.abort();
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        let _ = drain_stderr_with_timeout(stderr_handle).await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::SessionError {
                                code: "claude_cli_stdout_error".to_owned(),
                                message: format!("failed to read stdout stream: {err}"),
                            })
                            .await;
                        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
                        return;
                    }
                }
            }
        }
    }

    let exit_status = tokio::select! {
        biased;
        _ = &mut cancel_rx => {
            stdin_handle.abort();
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = drain_stderr_with_timeout(stderr_handle).await;
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Cancelled).await;
            return;
        }
        status = child.wait() => status,
    };

    let stderr_text = drain_stderr_with_timeout(stderr_handle).await;
    let stdin_error = join_stdin_with_timeout(stdin_handle).await;

    match exit_status {
        Ok(status)
            if status.success()
                && parse_state.result_received
                && !parse_state.result_is_error
                && stdin_error.is_none() =>
        {
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Completed).await;
        }
        Ok(status) => {
            let (code, mut message) = if !status.success() {
                (
                    "claude_cli_nonzero_exit",
                    format!("process exited with status {status}"),
                )
            } else if !parse_state.result_received {
                (
                    "claude_cli_missing_result",
                    "process exited with status 0 without emitting a result frame".to_owned(),
                )
            } else if parse_state.result_is_error {
                (
                    "claude_cli_result_error",
                    parse_state
                        .result_error_message
                        .unwrap_or_else(|| "result frame reported is_error=true".to_owned()),
                )
            } else {
                (
                    "claude_cli_stdin_error",
                    format!(
                        "failed to write user turn to stdin: {}",
                        stdin_error
                            .map(|err| err.to_string())
                            .unwrap_or_else(|| "unknown io error".to_owned())
                    ),
                )
            };

            let stderr_trimmed = stderr_text.trim();
            if !stderr_trimmed.is_empty() {
                message.push_str(": ");
                message.push_str(stderr_trimmed);
            }

            let _ = event_tx
                .send(NormalizedAgentEvent::SessionError {
                    code: code.to_owned(),
                    message,
                })
                .await;
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        }
        Err(err) => {
            let _ = event_tx
                .send(NormalizedAgentEvent::SessionError {
                    code: "claude_cli_wait_error".to_owned(),
                    message: format!("failed to wait for child process: {err}"),
                })
                .await;
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        }
    }
}

async fn process_stream_json_line(
    value: &Value,
    turn_id: &str,
    state: &mut TurnParseState,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
    external_session_id: &Arc<RwLock<Option<String>>>,
    announced_external_session_id: &Arc<Mutex<Option<String>>>,
) {
    if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
        record_external_session_id(
            session_id,
            external_session_id,
            announced_external_session_id,
            event_tx,
        )
        .await;
    }

    let Some(frame_type) = value.get("type").and_then(Value::as_str) else {
        return;
    };

    match frame_type {
        "system" => {
            // session_id は上で処理済み。
        }
        "stream_event" => {
            let Some(event) = value.get("event") else {
                return;
            };
            let Some(event_type) = event.get("type").and_then(Value::as_str) else {
                return;
            };
            match event_type {
                "content_block_delta" => {
                    let Some(delta) = event.get("delta") else {
                        return;
                    };
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                state.streamed_text = true;
                                let _ = event_tx
                                    .send(NormalizedAgentEvent::TextDelta {
                                        turn_id: turn_id.to_owned(),
                                        delta: text.to_owned(),
                                    })
                                    .await;
                            }
                        }
                        Some("thinking_delta") => {
                            let thinking = delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .or_else(|| delta.get("text").and_then(Value::as_str));
                            if let Some(text) = thinking
                                && !text.is_empty()
                            {
                                state.streamed_thought = true;
                                let _ = event_tx
                                    .send(NormalizedAgentEvent::ThoughtDelta {
                                        turn_id: turn_id.to_owned(),
                                        delta: text.to_owned(),
                                    })
                                    .await;
                            }
                        }
                        Some("input_json_delta") => {
                            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                                && let Some(pending) = state.pending_tool_blocks.get_mut(&index)
                            {
                                pending.partial_json.push_str(partial);
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_start" => {
                    let Some(block) = event.get("content_block") else {
                        return;
                    };
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let input_is_empty = match block.get("input") {
                            None | Some(Value::Null) => true,
                            Some(Value::Object(map)) => map.is_empty(),
                            _ => false,
                        };
                        if input_is_empty {
                            if let Some(call_id) = block.get("id").and_then(Value::as_str) {
                                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                                let tool_name = block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown_tool")
                                    .to_owned();
                                state.pending_tool_blocks.insert(
                                    index,
                                    PendingToolUse {
                                        call_id: call_id.to_owned(),
                                        tool_name,
                                        partial_json: String::new(),
                                    },
                                );
                            }
                        } else {
                            emit_tool_use_block(block, turn_id, state, event_tx).await;
                        }
                    }
                }
                "content_block_stop" => {
                    let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                    if let Some(pending) = state.pending_tool_blocks.remove(&index)
                        && state.emitted_tool_calls.insert(pending.call_id.clone())
                    {
                        let arguments_json = if pending.partial_json.trim().is_empty() {
                            "{}".to_owned()
                        } else {
                            pending.partial_json
                        };
                        let _ = event_tx
                            .send(NormalizedAgentEvent::ToolCallRequested {
                                turn_id: turn_id.to_owned(),
                                call_id: pending.call_id,
                                tool_name: pending.tool_name,
                                arguments_json,
                            })
                            .await;
                    }
                }
                _ => {}
            }
        }
        "assistant" => {
            let Some(blocks) = value
                .get("message")
                .and_then(|msg| msg.get("content"))
                .and_then(Value::as_array)
            else {
                return;
            };
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if !state.streamed_text
                            && let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            let _ = event_tx
                                .send(NormalizedAgentEvent::TextDelta {
                                    turn_id: turn_id.to_owned(),
                                    delta: text.to_owned(),
                                })
                                .await;
                        }
                    }
                    Some("thinking") => {
                        if !state.streamed_thought
                            && let Some(thinking) = block.get("thinking").and_then(Value::as_str)
                            && !thinking.is_empty()
                        {
                            let _ = event_tx
                                .send(NormalizedAgentEvent::ThoughtDelta {
                                    turn_id: turn_id.to_owned(),
                                    delta: thinking.to_owned(),
                                })
                                .await;
                        }
                    }
                    Some("tool_use") => {
                        emit_tool_use_block(block, turn_id, state, event_tx).await;
                    }
                    _ => {}
                }
            }
            // 複数ステップターン（ツール実行後の再応答等）で次ステップの非ストリーミング出力を欠落させない。
            state.streamed_text = false;
            state.streamed_thought = false;
        }
        "user" => {
            let Some(blocks) = value
                .get("message")
                .and_then(|msg| msg.get("content"))
                .and_then(Value::as_array)
            else {
                return;
            };
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let Some(call_id) = block.get("tool_use_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let is_error = block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let summary = extract_tool_result_summary(block.get("content"));
                    let _ = event_tx
                        .send(NormalizedAgentEvent::ToolCallCompleted {
                            turn_id: turn_id.to_owned(),
                            call_id: call_id.to_owned(),
                            is_error,
                            summary,
                        })
                        .await;
                }
            }
        }
        "result" => {
            state.result_received = true;
            let is_error = value.get("is_error").and_then(Value::as_bool) != Some(false);
            if is_error {
                state.result_is_error = true;
                state.result_error_message = extract_result_error_message(value).or_else(|| {
                    if value.get("is_error").and_then(Value::as_bool).is_none() {
                        Some("result frame is missing boolean is_error field".to_owned())
                    } else {
                        None
                    }
                });
            }
            if let Some(usage) = value.get("usage") {
                let input_tokens = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output_tokens = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cached_input_tokens =
                    usage.get("cache_read_input_tokens").and_then(Value::as_u64);
                let cache_creation_input_tokens = usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64);
                let cost_microdollars = value
                    .get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .or_else(|| usage.get("total_cost_usd").and_then(Value::as_f64))
                    .and_then(|usd| {
                        if usd.is_finite() && usd >= 0.0 {
                            let micro = (usd * 1_000_000.0).round();
                            if micro.is_finite() && micro >= 0.0 && micro < u64::MAX as f64 {
                                Some(micro as u64)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    });
                let _ = event_tx
                    .send(NormalizedAgentEvent::UsageReported {
                        turn_id: Some(turn_id.to_owned()),
                        input_tokens,
                        output_tokens,
                        cached_input_tokens,
                        cache_creation_input_tokens,
                        cost_microdollars,
                    })
                    .await;
            }
        }
        _ => {}
    }
}

async fn emit_tool_use_block(
    block: &Value,
    turn_id: &str,
    state: &mut TurnParseState,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
) {
    let Some(call_id) = block.get("id").and_then(Value::as_str) else {
        return;
    };
    state
        .pending_tool_blocks
        .retain(|_, pending| pending.call_id != call_id);
    if !state.emitted_tool_calls.insert(call_id.to_owned()) {
        return;
    }
    let tool_name = block
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unknown_tool")
        .to_owned();
    let arguments_json = block
        .get("input")
        .map(Value::to_string)
        .unwrap_or_else(|| "{}".to_owned());

    let _ = event_tx
        .send(NormalizedAgentEvent::ToolCallRequested {
            turn_id: turn_id.to_owned(),
            call_id: call_id.to_owned(),
            tool_name,
            arguments_json,
        })
        .await;
}

async fn record_external_session_id(
    raw_session_id: &str,
    external_session_id: &Arc<RwLock<Option<String>>>,
    announced_external_session_id: &Arc<Mutex<Option<String>>>,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
) {
    if validate_cli_arg_value("external_session_id", raw_session_id).is_err() {
        return;
    }

    if let Ok(mut guard) = external_session_id.write() {
        *guard = Some(raw_session_id.to_owned());
    }

    let should_emit = {
        let mut announced = announced_external_session_id.lock().await;
        if announced.as_deref() == Some(raw_session_id) {
            false
        } else {
            *announced = Some(raw_session_id.to_owned());
            true
        }
    };

    if should_emit {
        let _ = event_tx
            .send(NormalizedAgentEvent::ExternalSessionBound {
                external_session_id: raw_session_id.to_owned(),
            })
            .await;
    }
}

fn extract_tool_result_summary(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    if let Some(items) = content.as_array() {
        let mut combined = String::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(text);
            }
        }
        return (!combined.is_empty()).then_some(combined);
    }
    None
}

fn extract_result_error_message(value: &Value) -> Option<String> {
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        let joined: Vec<&str> = errors.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            return Some(joined.join("; "));
        }
    }
    value
        .get("result")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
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

async fn clear_active_turn(state: &Arc<Mutex<ClaudeSessionState>>, turn_seq: u64) {
    let mut guard = state.lock().await;
    if guard
        .active_turn
        .as_ref()
        .is_some_and(|turn| turn.turn_seq == turn_seq)
    {
        guard.active_turn = None;
    }
}

fn validate_local_target(target: &ExecutionTarget) -> Result<PathBuf, DriverError> {
    match target {
        ExecutionTarget::Local { working_dir } => validate_workspace_root(Path::new(working_dir))
            .map_err(|err| DriverError::InvalidState(err.to_string())),
        ExecutionTarget::SshLease { target_id, .. } => Err(DriverError::UnsupportedTarget(
            format!("ssh_lease target '{target_id}' is not supported by claude cli driver"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_mock_agent_cli(tag: &str) -> (PathBuf, PathBuf) {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("mock_agent_cli.rs");
        let out_dir = std::env::temp_dir().join(format!(
            "nexum-claude-pid-test-{tag}-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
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
    async fn claudeターン実行中にtracked_pidsが非ゼロpidを返しキャンセルと完了後に空になる() {
        let (tmp_dir, bin) = compile_mock_agent_cli("claude");
        let driver = ClaudeCliDriver::new(
            "claude-test",
            "Claude Test",
            bin.to_string_lossy().into_owned(),
            vec!["--mode".to_owned(), "claude".to_owned()],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    session_id: "sess_claude_pid".to_owned(),
                    driver_id: "claude-test".to_owned(),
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
            .expect("start claude session");

        // アイドル時は空
        assert!(session.tracked_pids().is_empty());

        // SLOW_CANCEL ターン実行中は非ゼロ PID を返す
        session
            .send_turn(DriverTurnInput {
                turn_id: "turn_slow".to_owned(),
                prompt: "SLOW_CANCEL".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
            })
            .await
            .expect("send slow turn");

        let running_pids = session.tracked_pids();
        assert_eq!(running_pids.len(), 1);
        assert!(running_pids[0] > 0);

        // cancel_turn 後は RAII ガードにより即座に空に戻る
        session.cancel_turn().await.expect("cancel slow turn");
        assert!(session.tracked_pids().is_empty());

        // 通常ターン完了後も空に戻る
        session
            .send_turn(DriverTurnInput {
                turn_id: "turn_normal".to_owned(),
                prompt: "hello".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
            })
            .await
            .expect("send normal turn");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if matches!(
                ev,
                NormalizedAgentEvent::TurnFinished { ref turn_id, .. } if turn_id == "turn_normal"
            ) {
                break;
            }
        }
        // タスク終了直後の RAII drop を短時間待つ
        for _ in 0..40 {
            if session.tracked_pids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(session.tracked_pids().is_empty());

        session.shutdown().await.expect("shutdown claude session");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn permission_mode全5モードで期待されるclaude_cli引数が組み立てられる() {
        let base_args: Vec<String> = vec!["-p".to_owned(), "--verbose".to_owned()];

        let approval_args = build_claude_turn_args(
            &base_args,
            None,
            false,
            None,
            PermissionMode::ApprovalRequired,
        );
        assert_eq!(approval_args, vec!["-p", "--verbose"]);
        assert!(!approval_args.iter().any(|a| a == "--permission-mode"));

        let auto_edit_args =
            build_claude_turn_args(&base_args, None, false, None, PermissionMode::AutoEdit);
        assert_eq!(
            auto_edit_args,
            vec!["-p", "--verbose", "--permission-mode", "acceptEdits"]
        );

        let auto_args = build_claude_turn_args(&base_args, None, false, None, PermissionMode::Auto);
        assert_eq!(
            auto_args,
            vec!["-p", "--verbose", "--permission-mode", "auto"]
        );

        let full_access_args =
            build_claude_turn_args(&base_args, None, false, None, PermissionMode::FullAccess);
        assert_eq!(
            full_access_args,
            vec!["-p", "--verbose", "--permission-mode", "bypassPermissions"]
        );

        let plan_args = build_claude_turn_args(&base_args, None, false, None, PermissionMode::Plan);
        assert_eq!(
            plan_args,
            vec!["-p", "--verbose", "--permission-mode", "plan"]
        );

        // プリセット側に既存の --permission-mode があっても重複せず上書きされる
        let preset_with_perm = vec![
            "-p".to_owned(),
            "--permission-mode".to_owned(),
            "plan".to_owned(),
            "--permission-mode=auto".to_owned(),
        ];
        let overridden = build_claude_turn_args(
            &preset_with_perm,
            Some("ext-1"),
            true,
            Some("claude-sonnet-4-5"),
            PermissionMode::FullAccess,
        );
        assert_eq!(
            overridden,
            vec![
                "-p",
                "--resume",
                "ext-1",
                "--fork-session",
                "--model",
                "claude-sonnet-4-5",
                "--permission-mode",
                "bypassPermissions",
            ]
        );

        // ApprovalRequired でもプリセット側の --permission-mode を完全に除去し権限漏洩を防ぐ
        let preset_with_bypass = vec![
            "-p".to_owned(),
            "--permission-mode".to_owned(),
            "bypassPermissions".to_owned(),
            "--permission-mode=auto".to_owned(),
            "--verbose".to_owned(),
        ];
        let approval_sanitized = build_claude_turn_args(
            &preset_with_bypass,
            None,
            false,
            None,
            PermissionMode::ApprovalRequired,
        );
        assert_eq!(approval_sanitized, vec!["-p", "--verbose"]);
        assert!(
            !approval_sanitized
                .iter()
                .any(|a| a == "--permission-mode" || a.starts_with("--permission-mode="))
        );
    }

    #[tokio::test]
    async fn claude_stream_jsonパーサーが将来バージョンの未知イベントと追加フィールドを安全に無視する()
     {
        let (tx, mut rx) = mpsc::channel(16);
        let mut state = TurnParseState::default();
        let ext_id = Arc::new(RwLock::new(None));
        let announced = Arc::new(Mutex::new(None));

        let future_frames = [
            serde_json::json!({
                "type": "system",
                "subtype": "init",
                "session_id": "sess-future-1",
                "future_protocol_version": "2027-01",
                "unknown_nested": { "flag": true }
            }),
            serde_json::json!({
                "type": "future_telemetry_event",
                "metrics": [1, 2, 3]
            }),
            serde_json::json!({
                "type": "stream_event",
                "event": {
                    "type": "future_block_event",
                    "payload": "ignored"
                }
            }),
            serde_json::json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "delta": {
                        "type": "future_citation_delta",
                        "source": "doc-1"
                    }
                }
            }),
            serde_json::json!({
                "type": "stream_event",
                "future_meta": "v99",
                "event": {
                    "type": "content_block_delta",
                    "delta": {
                        "type": "text_delta",
                        "text": "hello future",
                        "extra_token_prob": 0.99
                    }
                }
            }),
            serde_json::json!({
                "type": "result",
                "is_error": false,
                "future_billing_tier": "max_v2",
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 45,
                    "future_reasoning_tokens": 10
                }
            }),
        ];

        for frame in &future_frames {
            process_stream_json_line(frame, "turn-1", &mut state, &tx, &ext_id, &announced).await;
        }
        drop(tx);

        assert!(state.result_received);
        assert!(!state.result_is_error);
        assert!(state.streamed_text);
        assert_eq!(
            ext_id.read().expect("read ext_id").as_deref(),
            Some("sess-future-1")
        );

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(events.iter().any(|ev| matches!(
            ev,
            NormalizedAgentEvent::TextDelta { delta, .. } if delta == "hello future"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            NormalizedAgentEvent::UsageReported {
                input_tokens: 120,
                output_tokens: 45,
                ..
            }
        )));
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, NormalizedAgentEvent::SessionError { .. }))
        );
    }
}
