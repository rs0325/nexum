//! Claude Code CLI (`stream-json`) 外部エージェントドライバー実装モジュール。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, AuthLayer,
    DriverAvailability, DriverCapabilities, DriverTurnInput, ExecutionTarget, NormalizedAgentEvent,
    PermissionMode, PromptAttachmentKind, StagedAttachment, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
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
const MAX_INLINE_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_TOTAL_INLINE_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const STDIN_CHANNEL_CAPACITY: usize = 64;
const STEER_CHANNEL_CAPACITY: usize = 16;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const STDIN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);
const POST_EXIT_STDOUT_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const POST_EXIT_MAX_NON_JSON_LINES: usize = 256;
const POST_EXIT_MAX_TOTAL_LINES: usize = 4096;
const DEFAULT_POST_RESULT_EXIT_GRACE: Duration = Duration::from_secs(5);
const DEFAULT_POST_RESULT_BG_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const POST_KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const PERMISSION_EVENT_SEND_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_CONCURRENT_CONTROL_TASKS: usize = 64;
/// Claude Code CLI 制御プロトコル権限要求・質問の既定待機タイムアウト。
///
/// ユーザー回答を待つ途中で自動拒否・クローズされないよう既定は無制限（`None`）とし、
/// ターンキャンセルまたはセッション停止時に即時解放する。
pub const DEFAULT_PERMISSION_TIMEOUT: Option<Duration> = None;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct PendingAttentionEntry {
    turn_seq: u64,
    tx: oneshot::Sender<AttentionDecision>,
}

type PendingAttentionMap = Arc<std::sync::Mutex<HashMap<String, PendingAttentionEntry>>>;
type ApprovedAlwaysToolsMap = Arc<std::sync::Mutex<HashSet<String>>>;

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
    permission_timeout: Option<Duration>,
    post_result_exit_grace: Duration,
    post_result_bg_idle_timeout: Duration,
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
            permission_timeout: DEFAULT_PERMISSION_TIMEOUT,
            post_result_exit_grace: DEFAULT_POST_RESULT_EXIT_GRACE,
            post_result_bg_idle_timeout: DEFAULT_POST_RESULT_BG_IDLE_TIMEOUT,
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
            permission_timeout: DEFAULT_PERMISSION_TIMEOUT,
            post_result_exit_grace: DEFAULT_POST_RESULT_EXIT_GRACE,
            post_result_bg_idle_timeout: DEFAULT_POST_RESULT_BG_IDLE_TIMEOUT,
            runtime_override: Arc::new(RwLock::new(DriverRuntimeOverride::default())),
        }
    }

    /// 権限要求・ユーザー質問の待機タイムアウトを上書きする（主にテスト用）。
    pub fn with_permission_timeout(mut self, timeout: Duration) -> Self {
        self.permission_timeout = Some(timeout);
        self
    }

    #[cfg(test)]
    fn with_post_result_exit_grace(mut self, timeout: Duration) -> Self {
        self.post_result_exit_grace = timeout;
        self
    }

    #[cfg(test)]
    fn with_post_result_bg_idle_timeout(mut self, timeout: Duration) -> Self {
        self.post_result_bg_idle_timeout = timeout;
        self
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
            supports_mid_turn_steer: true,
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
        let permission_timeout = self.permission_timeout;
        let post_result_exit_grace = self.post_result_exit_grace;
        let post_result_bg_idle_timeout = self.post_result_bg_idle_timeout;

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
            let reasoning_effort =
                normalize_claude_reasoning_effort(spec.reasoning_effort.as_deref())?
                    .map(str::to_owned);

            let pending_fork_session = spec.fork_session && spec.resume_external_id.is_some();
            let session = ClaudeLiveSession {
                config,
                working_dir,
                model_override: spec.model_override,
                reasoning_effort,
                external_session_id: Arc::new(RwLock::new(spec.resume_external_id)),
                announced_external_session_id: Arc::new(Mutex::new(None)),
                event_tx,
                active_child_pid: Arc::new(AtomicU32::new(0)),
                permission_timeout,
                post_result_exit_grace,
                post_result_bg_idle_timeout,
                pending_attentions: Arc::new(std::sync::Mutex::new(HashMap::new())),
                approved_always_tools: Arc::new(std::sync::Mutex::new(HashSet::new())),
                is_shutting_down: Arc::new(AtomicBool::new(false)),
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

type SteerWriteDoneMsg = (
    u64,
    Result<(), String>,
    oneshot::Sender<Result<(), DriverError>>,
);

enum StdinWriteItem {
    FireAndForget(String),
    Steer {
        line: String,
        steer_gen: u64,
        steer_ack: oneshot::Sender<Result<(), DriverError>>,
        done_tx: mpsc::UnboundedSender<SteerWriteDoneMsg>,
    },
}

struct ClaudeSteerRequest {
    payload_line: String,
    ack: oneshot::Sender<Result<(), DriverError>>,
}

struct ActiveClaudeTurn {
    turn_seq: u64,
    finishing: Arc<AtomicBool>,
    cancelling: Arc<AtomicBool>,
    cancel_tx: Option<oneshot::Sender<()>>,
    steer_tx: mpsc::Sender<ClaudeSteerRequest>,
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
    reasoning_effort: Option<String>,
    external_session_id: Arc<RwLock<Option<String>>>,
    announced_external_session_id: Arc<Mutex<Option<String>>>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    active_child_pid: Arc<AtomicU32>,
    permission_timeout: Option<Duration>,
    post_result_exit_grace: Duration,
    post_result_bg_idle_timeout: Duration,
    pending_attentions: PendingAttentionMap,
    approved_always_tools: ApprovedAlwaysToolsMap,
    is_shutting_down: Arc<AtomicBool>,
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
            if self.is_shutting_down.load(Ordering::Acquire) {
                return Err(DriverError::InvalidState(
                    "claude session is already shut down".to_owned(),
                ));
            }
            let payload_line = build_claude_user_payload_line_async(&input).await?;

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
            let turn_reasoning_effort = match input.reasoning_effort.as_deref() {
                Some(raw) => normalize_claude_reasoning_effort(Some(raw))?,
                None => self.reasoning_effort.as_deref(),
            };

            let use_fork = guard.pending_fork_session && resume_id.is_some();
            let turn_args = build_claude_turn_args(
                &self.config.args,
                resume_id.as_deref(),
                use_fork,
                self.model_override.as_deref(),
                turn_reasoning_effort,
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
            let cancelling = Arc::new(AtomicBool::new(false));
            let cancelling_for_task = Arc::clone(&cancelling);

            let turn_id = input.turn_id;
            let permission_mode = input.permission_mode;
            let _ = self
                .event_tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .await;

            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
            let (steer_tx, steer_rx) = mpsc::channel::<ClaudeSteerRequest>(STEER_CHANNEL_CAPACITY);
            let event_tx = self.event_tx.clone();
            let external_session_id = Arc::clone(&self.external_session_id);
            let announced_external_session_id = Arc::clone(&self.announced_external_session_id);
            let pending_attentions = Arc::clone(&self.pending_attentions);
            let approved_always_tools = Arc::clone(&self.approved_always_tools);
            let is_shutting_down = Arc::clone(&self.is_shutting_down);
            let permission_timeout = self.permission_timeout;
            let post_result_exit_grace = self.post_result_exit_grace;
            let post_result_bg_idle_timeout = self.post_result_bg_idle_timeout;
            let state = Arc::clone(&self.state);

            let handle = tokio::spawn(async move {
                run_claude_turn(
                    child,
                    active_pid_guard,
                    stdin,
                    payload_line,
                    stdout,
                    stderr,
                    turn_id,
                    turn_seq,
                    permission_mode,
                    permission_timeout,
                    post_result_exit_grace,
                    post_result_bg_idle_timeout,
                    cancel_rx,
                    steer_rx,
                    finishing_for_task,
                    event_tx,
                    external_session_id,
                    announced_external_session_id,
                    pending_attentions,
                    approved_always_tools,
                    is_shutting_down,
                    cancelling_for_task,
                )
                .await;
                clear_active_turn(&state, turn_seq).await;
            });

            guard.active_turn = Some(ActiveClaudeTurn {
                turn_seq,
                finishing,
                cancelling,
                cancel_tx: Some(cancel_tx),
                steer_tx,
                handle,
            });
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let steer_tx = {
                let guard = self.state.lock().await;
                if guard.is_shutdown || self.is_shutting_down.load(Ordering::Acquire) {
                    return Err(DriverError::InvalidState(
                        "claude session is already shut down".to_owned(),
                    ));
                }
                let Some(active) = guard.active_turn.as_ref() else {
                    return Err(DriverError::InvalidState(
                        "no active claude turn to steer".to_owned(),
                    ));
                };
                if active.finishing.load(Ordering::Acquire)
                    || active.cancelling.load(Ordering::Acquire)
                    || active.handle.is_finished()
                {
                    return Err(DriverError::InvalidState(
                        "no active claude turn to steer".to_owned(),
                    ));
                }
                active.steer_tx.clone()
            };

            let payload_line = build_claude_user_payload_line_async(&input).await?;
            let (ack_tx, ack_rx) = oneshot::channel::<Result<(), DriverError>>();
            steer_tx
                .send(ClaudeSteerRequest {
                    payload_line,
                    ack: ack_tx,
                })
                .await
                .map_err(|_| {
                    DriverError::InvalidState(
                        "claude turn is no longer accepting steering".to_owned(),
                    )
                })?;

            ack_rx.await.map_err(|_| {
                DriverError::InvalidState(
                    "claude turn finished before acknowledging steer".to_owned(),
                )
            })?
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let active = {
                let mut guard = self.state.lock().await;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                turn.cancelling.store(true, Ordering::SeqCst);
                // 子プロセスを終了する前に当該ターンの待機中注意項目を拒否・解放する。
                cancel_pending_attentions_for_turn(
                    &self.pending_attentions,
                    turn.turn_seq,
                    "Turn cancelled",
                );
                if !turn.finishing.load(Ordering::SeqCst)
                    && !turn.handle.is_finished()
                    && let Some(cancel_tx) = turn.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }
                let _ = turn.handle.await;
                cancel_pending_attentions_for_turn(
                    &self.pending_attentions,
                    turn.turn_seq,
                    "Turn cancelled",
                );
            }
            Ok(())
        })
    }

    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        let id = attention_id.to_owned();
        Box::pin(async move {
            let entry = {
                let mut map = self
                    .pending_attentions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                map.remove(&id)
            };
            let Some(entry) = entry else {
                return Err(DriverError::InvalidState(format!(
                    "no pending Claude control request for attention_id '{id}'"
                )));
            };
            entry.tx.send(decision).map_err(|_| {
                DriverError::InvalidState(format!(
                    "Claude control request is no longer waiting for attention_id '{id}'"
                ))
            })?;
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            self.is_shutting_down.store(true, Ordering::SeqCst);
            // 子プロセス終了前に待機中の全注意項目を拒否・解放する。
            cancel_all_pending_attentions(&self.pending_attentions, "Session shutting down");

            let active = {
                let mut guard = self.state.lock().await;
                guard.is_shutdown = true;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                turn.cancelling.store(true, Ordering::SeqCst);
                if !turn.finishing.load(Ordering::SeqCst)
                    && !turn.handle.is_finished()
                    && let Some(cancel_tx) = turn.cancel_tx.take()
                {
                    let _ = cancel_tx.send(());
                }
                let _ = turn.handle.await;
            }
            cancel_all_pending_attentions(&self.pending_attentions, "Session shutting down");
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

fn normalize_claude_reasoning_effort(
    raw: Option<&str>,
) -> Result<Option<&'static str>, DriverError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    validate_cli_arg_value("reasoning_effort", trimmed)?;
    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extra" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    };
    Ok(mapped)
}

fn build_claude_turn_args(
    preset_args: &[String],
    resume_id: Option<&str>,
    use_fork: bool,
    model_override: Option<&str>,
    reasoning_effort: Option<&str>,
    permission_mode: PermissionMode,
) -> Vec<String> {
    let permission_cli_value = permission_mode_cli_value(permission_mode);
    let mut args = filter_preset_args(
        preset_args,
        resume_id.is_some(),
        use_fork || resume_id.is_some(),
        model_override.is_some(),
        reasoning_effort.is_some(),
        true,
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
    if let Some(effort) = reasoning_effort {
        args.push("--effort".to_owned());
        args.push(effort.to_owned());
    }
    if let Some(perm) = permission_cli_value {
        args.push("--permission-mode".to_owned());
        args.push(perm.to_owned());
    }
    args.push("--permission-prompt-tool".to_owned());
    args.push("stdio".to_owned());
    args
}

fn filter_preset_args(
    args: &[String],
    strip_resume: bool,
    strip_fork: bool,
    strip_model: bool,
    strip_effort: bool,
    strip_permission_mode: bool,
    strip_permission_prompt_tool: bool,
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
        if strip_effort {
            if arg == "--effort" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--effort=") {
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
        if strip_permission_prompt_tool {
            if arg == "--permission-prompt-tool" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--permission-prompt-tool=") {
                continue;
            }
        }
        filtered.push(arg.clone());
    }

    filtered
}

fn resolve_supported_image_media_type(attachment: &StagedAttachment) -> Option<&'static str> {
    if let Some(mime) = attachment.mime_type.as_deref() {
        return match mime.trim().to_ascii_lowercase().as_str() {
            "image/png" => Some("image/png"),
            "image/jpeg" => Some("image/jpeg"),
            "image/gif" => Some("image/gif"),
            "image/webp" => Some("image/webp"),
            _ => None,
        };
    }
    let ext = Path::new(&attachment.staged_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

fn read_bounded_file_bytes(path: &str, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;

    if max_bytes == 0 {
        return None;
    }
    let pre_meta = std::fs::metadata(path).ok()?;
    if !pre_meta.is_file() || pre_meta.len() == 0 || pre_meta.len() > max_bytes as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() || bytes.len() > max_bytes {
        return None;
    }
    Some(bytes)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

async fn build_claude_user_payload_line_async(
    input: &DriverTurnInput,
) -> Result<String, DriverError> {
    let has_image = input
        .attachments
        .iter()
        .any(|att| att.kind == PromptAttachmentKind::Image);
    if !has_image {
        return build_claude_user_payload_line(input);
    }
    let cloned = input.clone();
    tokio::task::spawn_blocking(move || build_claude_user_payload_line(&cloned))
        .await
        .map_err(|err| {
            DriverError::Internal(format!("failed to join claude payload builder task: {err}"))
        })?
}

fn build_claude_user_payload_line(input: &DriverTurnInput) -> Result<String, DriverError> {
    build_claude_user_payload_line_with_limits(
        input,
        MAX_INLINE_IMAGE_BYTES,
        MAX_TOTAL_INLINE_IMAGE_BYTES,
    )
}

fn build_claude_user_payload_line_with_limits(
    input: &DriverTurnInput,
    max_single_image_bytes: usize,
    max_total_image_bytes: usize,
) -> Result<String, DriverError> {
    let mut content_blocks: Vec<Value> = Vec::with_capacity(input.attachments.len() + 1);
    let mut fallback_refs: Vec<&StagedAttachment> = Vec::new();
    let mut total_inline_bytes: usize = 0;

    for att in &input.attachments {
        if att.kind == PromptAttachmentKind::Image {
            let remaining = max_total_image_bytes.saturating_sub(total_inline_bytes);
            let allowed_bytes = max_single_image_bytes.min(remaining);
            if let Some(media_type) = resolve_supported_image_media_type(att)
                && let Some(bytes) = read_bounded_file_bytes(&att.staged_path, allowed_bytes)
            {
                total_inline_bytes = total_inline_bytes.saturating_add(bytes.len());
                let encoded = encode_base64(&bytes);
                content_blocks.push(serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": encoded,
                    }
                }));
            } else {
                fallback_refs.push(att);
            }
        } else if !att.staged_path.is_empty() {
            fallback_refs.push(att);
        }
    }

    let missing_fallback_refs: Vec<&StagedAttachment> = fallback_refs
        .into_iter()
        .filter(|att| !input.prompt.contains(&att.staged_path))
        .collect();

    let prompt_text = if missing_fallback_refs.is_empty() {
        input.prompt.clone()
    } else {
        let mut text = String::from("<attached_context>\n");
        for att in missing_fallback_refs {
            text.push_str(&format!("- {}: {}\n", att.display_name, att.staged_path));
        }
        text.push_str("</attached_context>\n");
        if !input.prompt.is_empty() {
            text.push('\n');
            text.push_str(&input.prompt);
        }
        text
    };

    let user_payload = if content_blocks.is_empty() {
        serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": prompt_text,
            }
        })
    } else {
        if !prompt_text.is_empty() {
            content_blocks.push(serde_json::json!({
                "type": "text",
                "text": prompt_text,
            }));
        }
        serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": content_blocks,
            }
        })
    };

    let mut payload_line = serde_json::to_string(&user_payload).map_err(|err| {
        DriverError::ProtocolError(format!("failed to serialize user turn payload: {err}"))
    })?;
    payload_line.push('\n');
    Ok(payload_line)
}

async fn run_stdin_writer(
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::Receiver<StdinWriteItem>,
) -> std::io::Result<()> {
    while let Some(item) = rx.recv().await {
        match item {
            StdinWriteItem::FireAndForget(mut line) => {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await?;
            }
            StdinWriteItem::Steer {
                mut line,
                steer_gen,
                steer_ack,
                done_tx,
            } => {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if let Err(err) = stdin.write_all(line.as_bytes()).await {
                    let _ = done_tx.send((
                        steer_gen,
                        Err(format!(
                            "failed to write steer payload to claude stdin: {err}"
                        )),
                        steer_ack,
                    ));
                    return Err(err);
                }
                if let Err(err) = stdin.flush().await {
                    let _ = done_tx.send((
                        steer_gen,
                        Err(format!(
                            "failed to write steer payload to claude stdin: {err}"
                        )),
                        steer_ack,
                    ));
                    return Err(err);
                }
                let _ = done_tx.send((steer_gen, Ok(()), steer_ack));
            }
        }
    }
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

fn is_ignorable_stdin_close_error(err: &std::io::Error) -> bool {
    let is_common_close = matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof
    );
    #[cfg(windows)]
    {
        is_common_close || matches!(err.raw_os_error(), Some(109 | 232 | 233))
    }
    #[cfg(not(windows))]
    {
        is_common_close
    }
}

async fn join_stdin_with_timeout(
    mut handle: JoinHandle<std::io::Result<()>>,
) -> Option<std::io::Error> {
    match tokio::time::timeout(STDIN_JOIN_TIMEOUT, &mut handle).await {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(err))) => {
            if is_ignorable_stdin_close_error(&err) {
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
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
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
                buf.clear();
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
                buf.clear();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("stdout line exceeded maximum allowed size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(chunk_len);
        }
    }

    let line_bytes = std::mem::take(buf);
    String::from_utf8(line_bytes)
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

#[derive(Debug, Clone)]
enum TrackedBgToolCall {
    Launcher,
    Stopper { target_id: Option<String> },
    OutputReader { target_id: Option<String> },
}

#[derive(Default)]
struct TurnParseState {
    streamed_text: bool,
    streamed_thought: bool,
    saw_message_start: bool,
    pending_tool_blocks: HashMap<u64, PendingToolUse>,
    emitted_tool_calls: HashSet<String>,
    tracked_tool_calls: HashMap<String, TrackedBgToolCall>,
    pending_bg_task_ids: HashSet<String>,
    completed_bg_task_ids: HashSet<String>,
    pending_bg_anon_count: usize,
    in_flight_steer_writes: usize,
    next_steer_gen: u64,
    last_written_steer_gen: u64,
    responded_steer_gen: u64,
    result_received: bool,
    result_is_error: bool,
    result_error_message: Option<String>,
}

impl TurnParseState {
    fn has_pending_bg_tasks(&self) -> bool {
        !self.pending_bg_task_ids.is_empty() || self.pending_bg_anon_count > 0
    }

    fn begin_steer_write(&mut self) -> u64 {
        self.in_flight_steer_writes = self.in_flight_steer_writes.saturating_add(1);
        self.next_steer_gen = self.next_steer_gen.saturating_add(1);
        self.next_steer_gen
    }

    fn finish_steer_write(&mut self, steer_gen: u64, ok: bool) {
        self.in_flight_steer_writes = self.in_flight_steer_writes.saturating_sub(1);
        if ok && steer_gen > self.last_written_steer_gen {
            self.last_written_steer_gen = steer_gen;
        }
    }

    fn mark_assistant_activity(&mut self, is_new_message_boundary: bool, was_post_result: bool) {
        if is_new_message_boundary {
            self.saw_message_start = true;
        }
        if self.next_steer_gen <= self.responded_steer_gen {
            return;
        }
        if was_post_result || is_new_message_boundary || !self.saw_message_start {
            self.responded_steer_gen = self.next_steer_gen;
        }
    }

    fn has_unresponded_steer(&self) -> bool {
        self.in_flight_steer_writes > 0 || self.last_written_steer_gen > self.responded_steer_gen
    }

    fn register_bg_task(&mut self, task_id: Option<String>) {
        match task_id.filter(|id| !id.is_empty()) {
            Some(id) => {
                self.completed_bg_task_ids.remove(&id);
                self.pending_bg_task_ids.insert(id);
            }
            None => {
                self.pending_bg_anon_count = self.pending_bg_anon_count.saturating_add(1);
            }
        }
    }

    fn complete_bg_task(&mut self, task_id: Option<&str>) {
        if let Some(id) = task_id.filter(|s| !s.is_empty()) {
            if self.pending_bg_task_ids.remove(id) {
                self.completed_bg_task_ids.insert(id.to_owned());
            } else if !self.completed_bg_task_ids.contains(id) && self.pending_bg_anon_count > 0 {
                self.completed_bg_task_ids.insert(id.to_owned());
                self.pending_bg_anon_count -= 1;
            }
        } else if self.pending_bg_anon_count > 0 {
            self.pending_bg_anon_count -= 1;
        } else if self.pending_bg_task_ids.len() == 1
            && let Some(only_id) = self.pending_bg_task_ids.drain().next()
        {
            self.completed_bg_task_ids.insert(only_id);
        }
    }

    fn reset_result_on_activity(&mut self) {
        if self.result_received {
            self.result_received = false;
            self.result_is_error = false;
            self.result_error_message = None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostResultTimerMode {
    ExitGrace,
    BgIdleTimeout,
}

enum TurnLoopExit {
    StdoutEof,
    ChildExited(std::io::Result<std::process::ExitStatus>),
    PostResultTimeout(PostResultTimerMode),
}

fn is_bg_capable_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "bash" | "powershell" | "agent" | "task"
    )
}

fn is_bg_stopper_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "taskstop" | "killshell"
    )
}

fn is_bg_output_reader_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "taskoutput" | "bashoutput"
    )
}

fn extract_target_task_id_from_input(input: &Value) -> Option<String> {
    for key in ["task_id", "taskId", "shell_id", "bash_id", "id"] {
        if let Some(id) = input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    None
}

fn track_tool_use_call(state: &mut TurnParseState, call_id: &str, tool_name: &str, input: &Value) {
    if is_bg_capable_tool(tool_name)
        && input.get("run_in_background").and_then(Value::as_bool) == Some(true)
    {
        state
            .tracked_tool_calls
            .insert(call_id.to_owned(), TrackedBgToolCall::Launcher);
    } else if is_bg_stopper_tool(tool_name) {
        let target_id = extract_target_task_id_from_input(input);
        state
            .tracked_tool_calls
            .insert(call_id.to_owned(), TrackedBgToolCall::Stopper { target_id });
    } else if is_bg_output_reader_tool(tool_name) {
        let target_id = extract_target_task_id_from_input(input);
        state.tracked_tool_calls.insert(
            call_id.to_owned(),
            TrackedBgToolCall::OutputReader { target_id },
        );
    }
}

fn clean_extracted_task_id(raw: &str) -> Option<String> {
    let token = raw
        .trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '=' | '"' | '\'' | '`')
        })
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}' | '<' | '>'
                )
        })
        .next()?
        .trim_end_matches('.');
    (!token.is_empty()).then(|| token.to_owned())
}

fn extract_task_id_from_json_value(value: &Value) -> Option<String> {
    for key in [
        "backgroundTaskId",
        "background_task_id",
        "task_id",
        "taskId",
        "agentId",
        "agent_id",
        "shell_id",
        "bash_id",
    ] {
        if let Some(id) = value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    None
}

fn extract_xml_tag_values(text: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut results = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let after_open = &rest[start + open.len()..];
        let Some(end) = after_open.find(&close) else {
            break;
        };
        let value = after_open[..end].trim();
        if !value.is_empty() {
            results.push(value.to_owned());
        }
        rest = &after_open[end + close.len()..];
    }
    results
}

fn extract_bg_task_id_from_text(text: &str) -> Option<String> {
    if let Ok(parsed) = serde_json::from_str::<Value>(text.trim())
        && let Some(id) = extract_task_id_from_json_value(&parsed)
    {
        return Some(id);
    }

    if let Some(id) = extract_xml_tag_values(text, "task-id").into_iter().next() {
        return Some(id);
    }

    const MARKERS: &[&str] = &[
        "Command running in background with ID:",
        "agentId:",
        "agent_id:",
        "backgroundTaskId:",
        "background_task_id:",
        "task_id:",
        "taskId:",
        "\"backgroundTaskId\"",
        "\"background_task_id\"",
        "\"task_id\"",
        "\"taskId\"",
        "\"agentId\"",
        "\"agent_id\"",
    ];

    for marker in MARKERS {
        if let Some(pos) = text.find(marker) {
            let after = &text[pos + marker.len()..];
            if let Some(id) = clean_extracted_task_id(after) {
                return Some(id);
            }
        }
    }
    None
}

fn extract_bg_task_id_from_tool_result(
    block: &Value,
    frame_tool_use_result: Option<&Value>,
    summary: Option<&str>,
) -> Option<String> {
    if let Some(id) = extract_task_id_from_json_value(block) {
        return Some(id);
    }
    if let Some(content) = block.get("content")
        && let Some(id) = extract_task_id_from_json_value(content)
    {
        return Some(id);
    }
    if let Some(tool_use_result) = frame_tool_use_result
        && let Some(id) = extract_task_id_from_json_value(tool_use_result)
    {
        return Some(id);
    }
    summary.and_then(extract_bg_task_id_from_text)
}

fn extract_task_notification_ids(text: &str) -> (bool, Vec<String>) {
    const OPEN_TAG: &str = "<task-notification>";
    const CLOSE_TAG: &str = "</task-notification>";

    if !text.contains(OPEN_TAG) {
        return (false, Vec::new());
    }
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN_TAG) {
        let after_open = &rest[start + OPEN_TAG.len()..];
        let (block_body, next_rest) = match after_open.find(CLOSE_TAG) {
            Some(end) => (&after_open[..end], &after_open[end + CLOSE_TAG.len()..]),
            None => (after_open, ""),
        };
        ids.extend(extract_xml_tag_values(block_body, "task-id"));
        rest = next_rest;
    }
    (true, ids)
}

fn apply_task_notification_text(state: &mut TurnParseState, text: &str, allow_result_reset: bool) {
    let (is_notif, ids) = extract_task_notification_ids(text);
    if !is_notif {
        return;
    }
    if allow_result_reset {
        state.reset_result_on_activity();
    }
    if ids.is_empty() {
        state.complete_bg_task(None);
    } else {
        for id in ids {
            state.complete_bg_task(Some(&id));
        }
    }
}

fn apply_task_notification_frame(
    state: &mut TurnParseState,
    value: &Value,
    allow_result_reset: bool,
) {
    if allow_result_reset {
        state.reset_result_on_activity();
    }
    let bg_id = extract_task_id_from_json_value(value).or_else(|| {
        value
            .get("message")
            .or_else(|| value.get("summary"))
            .or_else(|| value.get("content"))
            .and_then(Value::as_str)
            .and_then(extract_bg_task_id_from_text)
    });
    state.complete_bg_task(bg_id.as_deref());
}

fn is_terminal_status_label(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "failed"
            | "killed"
            | "stopped"
            | "error"
            | "cancelled"
            | "canceled"
            | "exited"
    )
}

fn is_bg_output_terminal_status(summary: &str) -> bool {
    if let Ok(parsed) = serde_json::from_str::<Value>(summary.trim())
        && let Some(status) = parsed.get("status").and_then(Value::as_str)
    {
        return is_terminal_status_label(status);
    }

    let xml_statuses = extract_xml_tag_values(summary, "status");
    if let Some(last_status) = xml_statuses.last() {
        return is_terminal_status_label(last_status);
    }

    let lower = summary.to_ascii_lowercase();
    const TERMINAL_MARKERS: &[&str] = &[
        "status: completed",
        "status: failed",
        "status: killed",
        "status: stopped",
        "status: error",
        "exited with code",
        "process exited",
        "has completed",
        "is no longer running",
    ];
    TERMINAL_MARKERS.iter().any(|marker| lower.contains(marker))
}

async fn cleanup_control_tasks(
    control_tasks: &mut HashMap<String, JoinHandle<()>>,
    pending_attentions: &PendingAttentionMap,
    turn_seq: u64,
    reason: &str,
) {
    // 制御タスクを先に中断・回収することで、result 受信後の遅延 deny フレーム送信を防ぎつつ
    // PendingAttentionGuard に後始末を委ねる。
    for (_, handle) in control_tasks.drain() {
        handle.abort();
        let _ = handle.await;
    }
    cancel_pending_attentions_for_turn(pending_attentions, turn_seq, reason);
}

#[allow(clippy::too_many_arguments)]
async fn drain_stdout_after_exit<R: AsyncBufRead + Unpin>(
    stdout_reader: &mut R,
    line_buf: &mut Vec<u8>,
    turn_id: &str,
    parse_state: &mut TurnParseState,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
    external_session_id: &Arc<RwLock<Option<String>>>,
    announced_external_session_id: &Arc<Mutex<Option<String>>>,
) -> std::io::Result<()> {
    let mut non_json_lines = 0usize;
    let mut total_lines = 0usize;
    while !parse_state.result_received && total_lines < POST_EXIT_MAX_TOTAL_LINES {
        match tokio::time::timeout(
            POST_EXIT_STDOUT_DRAIN_TIMEOUT,
            read_bounded_line(stdout_reader, line_buf, MAX_STDOUT_LINE_BYTES),
        )
        .await
        {
            Ok(Ok(Some(line))) => {
                total_lines += 1;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                    if matches!(
                        value.get("type").and_then(Value::as_str),
                        Some("control_request" | "control_cancel_request")
                    ) {
                        continue;
                    }
                    process_stream_json_line(
                        &value,
                        turn_id,
                        parse_state,
                        event_tx,
                        external_session_id,
                        announced_external_session_id,
                        false,
                    )
                    .await;
                } else {
                    non_json_lines += 1;
                    if non_json_lines >= POST_EXIT_MAX_NON_JSON_LINES {
                        break;
                    }
                }
            }
            Ok(Ok(None)) | Err(_) => break,
            Ok(Err(err)) => return Err(err),
        }
    }
    Ok(())
}

fn close_and_drain_steer_rx(steer_rx: &mut mpsc::Receiver<ClaudeSteerRequest>) {
    steer_rx.close();
    while let Ok(req) = steer_rx.try_recv() {
        let _ = req.ack.send(Err(DriverError::InvalidState(
            "claude turn is finishing".to_owned(),
        )));
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_claude_turn(
    mut child: tokio::process::Child,
    _active_pid_guard: ActivePidResetGuard,
    stdin: tokio::process::ChildStdin,
    initial_user_line: String,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    turn_id: String,
    turn_seq: u64,
    permission_mode: PermissionMode,
    permission_timeout: Option<Duration>,
    post_result_exit_grace: Duration,
    post_result_bg_idle_timeout: Duration,
    mut cancel_rx: oneshot::Receiver<()>,
    mut steer_rx: mpsc::Receiver<ClaudeSteerRequest>,
    finishing: Arc<AtomicBool>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    external_session_id: Arc<RwLock<Option<String>>>,
    announced_external_session_id: Arc<Mutex<Option<String>>>,
    pending_attentions: PendingAttentionMap,
    approved_always_tools: ApprovedAlwaysToolsMap,
    is_shutting_down: Arc<AtomicBool>,
    is_cancelling_turn: Arc<AtomicBool>,
) {
    let (stdin_tx, stdin_rx) = mpsc::channel::<StdinWriteItem>(STDIN_CHANNEL_CAPACITY);
    let (steer_write_done_tx, mut steer_write_done_rx) =
        mpsc::unbounded_channel::<SteerWriteDoneMsg>();
    let stdin_handle = tokio::spawn(run_stdin_writer(stdin, stdin_rx));
    let _ = stdin_tx
        .send(StdinWriteItem::FireAndForget(initial_user_line))
        .await;
    let mut stdin_tx_opt = Some(stdin_tx);
    let mut control_tasks: HashMap<String, JoinHandle<()>> = HashMap::new();

    let stderr_handle = tokio::spawn(drain_bounded(stderr, MAX_STDERR_BYTES));
    let mut stdout_reader = BufReader::new(stdout);
    let mut stdout_line_buf = Vec::new();
    let mut parse_state = TurnParseState::default();
    let mut post_result_timer: Option<(
        PostResultTimerMode,
        std::pin::Pin<Box<tokio::time::Sleep>>,
    )> = None;

    let loop_exit = loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                close_and_drain_steer_rx(&mut steer_rx);
                cleanup_control_tasks(
                    &mut control_tasks,
                    &pending_attentions,
                    turn_seq,
                    "Turn cancelled",
                )
                .await;
                let _ = stdin_tx_opt.take();
                stdin_handle.abort();
                let _ = stdin_handle.await;
                drop(stdout_reader);
                let _ = child.start_kill();
                let _ = tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait()).await;
                let _ = drain_stderr_with_timeout(stderr_handle).await;
                drop(_active_pid_guard);
                emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Cancelled).await;
                return;
            }
            mode = async {
                if let Some((mode, ref mut sleep)) = post_result_timer {
                    sleep.as_mut().await;
                    mode
                } else {
                    std::future::pending::<PostResultTimerMode>().await
                }
            } => {
                break TurnLoopExit::PostResultTimeout(mode);
            }
            status_res = child.wait() => {
                break TurnLoopExit::ChildExited(status_res);
            }
            Some((steer_gen, write_res, steer_ack)) = steer_write_done_rx.recv() => {
                parse_state.finish_steer_write(steer_gen, write_res.is_ok());
                let ack_result = match write_res {
                    Ok(()) => Ok(()),
                    Err(msg) => Err(DriverError::InvalidState(msg)),
                };
                let _ = steer_ack.send(ack_result);
                if parse_state.result_received
                    && !parse_state.result_is_error
                    && !parse_state.has_pending_bg_tasks()
                    && !parse_state.has_unresponded_steer()
                {
                    if stdin_tx_opt.is_some() {
                        cleanup_control_tasks(
                            &mut control_tasks,
                            &pending_attentions,
                            turn_seq,
                            "Turn completed",
                        )
                        .await;
                        let _ = stdin_tx_opt.take();
                        close_and_drain_steer_rx(&mut steer_rx);
                    }
                    if !matches!(
                        post_result_timer.as_ref(),
                        Some((PostResultTimerMode::ExitGrace, _))
                    ) {
                        post_result_timer = Some((
                            PostResultTimerMode::ExitGrace,
                            Box::pin(tokio::time::sleep(post_result_exit_grace)),
                        ));
                    }
                }
            }
            line_res = read_bounded_line(&mut stdout_reader, &mut stdout_line_buf, MAX_STDOUT_LINE_BYTES) => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                            if matches!(
                                value.get("type").and_then(Value::as_str),
                                Some("control_request" | "control_cancel_request")
                            ) {
                                if value.get("type").and_then(Value::as_str) == Some("control_request")
                                    && stdin_tx_opt.is_some()
                                {
                                    let was_post_result = parse_state.result_received;
                                    parse_state.reset_result_on_activity();
                                    if was_post_result {
                                        parse_state.mark_assistant_activity(false, true);
                                    }
                                    post_result_timer = None;
                                }
                                if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
                                    record_external_session_id(
                                        session_id,
                                        &external_session_id,
                                        &announced_external_session_id,
                                        &event_tx,
                                    )
                                    .await;
                                }
                                control_tasks.retain(|_, h| !h.is_finished());
                                match parse_control_request(&value) {
                                    Some(ParsedControlFrame::CanUseTool(req)) => {
                                        if let Some(tx) = stdin_tx_opt.as_ref().cloned() {
                                            if !control_tasks.contains_key(&req.request_id)
                                                && control_tasks.len() >= MAX_CONCURRENT_CONTROL_TASKS
                                            {
                                                send_control_response_nonblocking(
                                                    tx,
                                                    build_control_error_response(
                                                        &req.request_id,
                                                        "Too many concurrent control_request tasks",
                                                    ),
                                                );
                                            } else {
                                                let req_id = req.request_id.clone();
                                                let task_turn_id = turn_id.clone();
                                                let task_event_tx = event_tx.clone();
                                                let task_pending = Arc::clone(&pending_attentions);
                                                let task_approved = Arc::clone(&approved_always_tools);
                                                let task_shutting_down = Arc::clone(&is_shutting_down);
                                                let task_cancelling = Arc::clone(&is_cancelling_turn);
                                                let handle = tokio::spawn(async move {
                                                    handle_control_request(
                                                        req,
                                                        task_turn_id,
                                                        turn_seq,
                                                        permission_mode,
                                                        permission_timeout,
                                                        tx,
                                                        task_event_tx,
                                                        task_pending,
                                                        task_approved,
                                                        task_shutting_down,
                                                        task_cancelling,
                                                    )
                                                    .await;
                                                });
                                                if let Some(old_handle) =
                                                    control_tasks.insert(req_id, handle)
                                                {
                                                    old_handle.abort();
                                                    let _ = old_handle.await;
                                                }
                                            }
                                        }
                                    }
                                    Some(ParsedControlFrame::Unsupported {
                                        request_id,
                                        subtype,
                                    }) => {
                                        if let Some(tx) = stdin_tx_opt.as_ref().cloned() {
                                            send_control_response_nonblocking(
                                                tx,
                                                build_control_error_response(
                                                    &request_id,
                                                    &format!(
                                                        "Unsupported control_request subtype: {subtype}"
                                                    ),
                                                ),
                                            );
                                        }
                                    }
                                    Some(ParsedControlFrame::Cancel { request_id }) => {
                                        if let Some(handle) = control_tasks.remove(&request_id) {
                                            handle.abort();
                                            let _ = handle.await;
                                        }
                                    }
                                    None => {}
                                }
                                continue;
                            }

                            process_stream_json_line(
                                &value,
                                &turn_id,
                                &mut parse_state,
                                &event_tx,
                                &external_session_id,
                                &announced_external_session_id,
                                true,
                            )
                            .await;

                            if parse_state.result_received {
                                let should_wait_post_result = !parse_state.result_is_error
                                    && (parse_state.has_pending_bg_tasks()
                                        || parse_state.has_unresponded_steer());
                                let desired_mode = if !should_wait_post_result {
                                    if stdin_tx_opt.is_some() {
                                        cleanup_control_tasks(
                                            &mut control_tasks,
                                            &pending_attentions,
                                            turn_seq,
                                            "Turn completed",
                                        )
                                        .await;
                                        let _ = stdin_tx_opt.take();
                                        close_and_drain_steer_rx(&mut steer_rx);
                                    }
                                    PostResultTimerMode::ExitGrace
                                } else {
                                    PostResultTimerMode::BgIdleTimeout
                                };

                                let needs_timer = !matches!(
                                    post_result_timer.as_ref(),
                                    Some((mode, _)) if *mode == desired_mode
                                );
                                if needs_timer {
                                    let duration = match desired_mode {
                                        PostResultTimerMode::ExitGrace => post_result_exit_grace,
                                        PostResultTimerMode::BgIdleTimeout => {
                                            post_result_bg_idle_timeout
                                        }
                                    };
                                    post_result_timer = Some((
                                        desired_mode,
                                        Box::pin(tokio::time::sleep(duration)),
                                    ));
                                }
                            } else {
                                post_result_timer = None;
                            }
                        }
                    }
                    Ok(None) => break TurnLoopExit::StdoutEof,
                    Err(err) => {
                        close_and_drain_steer_rx(&mut steer_rx);
                        cleanup_control_tasks(
                            &mut control_tasks,
                            &pending_attentions,
                            turn_seq,
                            "Turn error",
                        )
                        .await;
                        let _ = stdin_tx_opt.take();
                        stdin_handle.abort();
                        let _ = stdin_handle.await;
                        drop(stdout_reader);
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait()).await;
                        let _ = drain_stderr_with_timeout(stderr_handle).await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::SessionError {
                                code: "claude_cli_stdout_error".to_owned(),
                                message: format!("failed to read stdout stream: {err}"),
                            })
                            .await;
                        drop(_active_pid_guard);
                        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
                        return;
                    }
                }
            }
            Some(req) = steer_rx.recv(), if stdin_tx_opt.is_some()
                && !finishing.load(Ordering::Acquire)
                && !is_cancelling_turn.load(Ordering::Acquire)
                && !is_shutting_down.load(Ordering::Acquire) =>
            {
                if let Some(stdin_tx) = stdin_tx_opt.as_ref() {
                    let steer_gen = parse_state.begin_steer_write();
                    match stdin_tx.try_send(StdinWriteItem::Steer {
                        line: req.payload_line,
                        steer_gen,
                        steer_ack: req.ack,
                        done_tx: steer_write_done_tx.clone(),
                    }) {
                        Ok(()) => {
                            if parse_state.result_received {
                                parse_state.reset_result_on_activity();
                                post_result_timer = None;
                            }
                        }
                        Err(mpsc::error::TrySendError::Closed(item)) => {
                            parse_state.finish_steer_write(steer_gen, false);
                            if let StdinWriteItem::Steer { steer_ack, .. } = item {
                                let _ = steer_ack.send(Err(DriverError::InvalidState(
                                    "claude stdin writer is closed".to_owned(),
                                )));
                            }
                            let _ = stdin_tx_opt.take();
                            close_and_drain_steer_rx(&mut steer_rx);
                        }
                        Err(mpsc::error::TrySendError::Full(item)) => {
                            parse_state.finish_steer_write(steer_gen, false);
                            if let StdinWriteItem::Steer { steer_ack, .. } = item {
                                let _ = steer_ack.send(Err(DriverError::InvalidState(
                                    "claude stdin queue is full".to_owned(),
                                )));
                            }
                        }
                    }
                } else {
                    let _ = req.ack.send(Err(DriverError::InvalidState(
                        "claude turn stdin is already closed".to_owned(),
                    )));
                }
            }
        }
    };

    close_and_drain_steer_rx(&mut steer_rx);
    cleanup_control_tasks(
        &mut control_tasks,
        &pending_attentions,
        turn_seq,
        "Turn ended",
    )
    .await;
    let _ = stdin_tx_opt.take();

    let mut killed_after_result = false;
    let mut drain_stdout_error: Option<std::io::Error> = None;
    let exit_status: Option<std::io::Result<std::process::ExitStatus>> = match loop_exit {
        TurnLoopExit::StdoutEof => {
            drop(stdout_reader);
            if parse_state.result_received {
                let grace_sleep = tokio::time::sleep(post_result_exit_grace);
                tokio::pin!(grace_sleep);
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        stdin_handle.abort();
                        let _ = stdin_handle.await;
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait()).await;
                        let _ = drain_stderr_with_timeout(stderr_handle).await;
                        drop(_active_pid_guard);
                        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Cancelled).await;
                        return;
                    }
                    status = child.wait() => Some(status),
                    _ = &mut grace_sleep => {
                        let _ = child.start_kill();
                        killed_after_result = true;
                        tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait()).await.ok()
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        stdin_handle.abort();
                        let _ = stdin_handle.await;
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait()).await;
                        let _ = drain_stderr_with_timeout(stderr_handle).await;
                        drop(_active_pid_guard);
                        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Cancelled).await;
                        return;
                    }
                    status = child.wait() => Some(status),
                }
            }
        }
        TurnLoopExit::ChildExited(status_res) => {
            // claude 本体プロセスが終了済みのため、バッファ済みの残余 stdout 行のみ短時間ドレインして
            // 孫プロセスがパイプハンドルを保持していても即座に終了判定へ進む。
            if let Err(err) = drain_stdout_after_exit(
                &mut stdout_reader,
                &mut stdout_line_buf,
                &turn_id,
                &mut parse_state,
                &event_tx,
                &external_session_id,
                &announced_external_session_id,
            )
            .await
            {
                drain_stdout_error = Some(err);
            }
            drop(stdout_reader);
            Some(status_res)
        }
        TurnLoopExit::PostResultTimeout(PostResultTimerMode::ExitGrace) => {
            drop(stdout_reader);
            let _ = child.start_kill();
            killed_after_result = true;
            tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait())
                .await
                .ok()
        }
        TurnLoopExit::PostResultTimeout(PostResultTimerMode::BgIdleTimeout) => {
            drop(stdout_reader);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(POST_KILL_WAIT_TIMEOUT, child.wait()).await;
            let _ = join_stdin_with_timeout(stdin_handle).await;
            let stderr_text = drain_stderr_with_timeout(stderr_handle).await;
            let (code, mut message) = if !parse_state.has_pending_bg_tasks()
                && parse_state.has_unresponded_steer()
            {
                (
                    "claude_cli_steer_timeout",
                    "steered follow-up did not receive a response before idle timeout".to_owned(),
                )
            } else {
                (
                    "claude_cli_bg_timeout",
                    "background task did not complete before idle timeout".to_owned(),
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
            drop(_active_pid_guard);
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
            return;
        }
    };

    let stdin_error = join_stdin_with_timeout(stdin_handle).await;

    let completed_ok = if killed_after_result {
        parse_state.result_received && !parse_state.result_is_error && stdin_error.is_none()
    } else {
        matches!(&exit_status, Some(Ok(status)) if status.success())
            && parse_state.result_received
            && !parse_state.result_is_error
            && stdin_error.is_none()
    };

    if completed_ok {
        // 正常な result を受信済みのため、孫プロセスが stderr を継承していても待機せず即時回収する。
        stderr_handle.abort();
        let _ = stderr_handle.await;
        drop(_active_pid_guard);
        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Completed).await;
        return;
    }

    let stderr_text = drain_stderr_with_timeout(stderr_handle).await;

    if let Some(err) = drain_stdout_error {
        let mut message = format!("failed to read stdout stream: {err}");
        let stderr_trimmed = stderr_text.trim();
        if !stderr_trimmed.is_empty() {
            message.push_str(": ");
            message.push_str(stderr_trimmed);
        }
        let _ = event_tx
            .send(NormalizedAgentEvent::SessionError {
                code: "claude_cli_stdout_error".to_owned(),
                message,
            })
            .await;
        drop(_active_pid_guard);
        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        return;
    }

    if parse_state.result_is_error {
        let mut message = parse_state
            .result_error_message
            .unwrap_or_else(|| "result frame reported is_error=true".to_owned());
        let stderr_trimmed = stderr_text.trim();
        if !stderr_trimmed.is_empty() {
            message.push_str(": ");
            message.push_str(stderr_trimmed);
        }
        let _ = event_tx
            .send(NormalizedAgentEvent::SessionError {
                code: "claude_cli_result_error".to_owned(),
                message,
            })
            .await;
        drop(_active_pid_guard);
        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        return;
    }

    if let Some(err) = stdin_error
        && (killed_after_result || matches!(&exit_status, Some(Ok(status)) if status.success()))
        && parse_state.result_received
    {
        let mut message = format!("failed to write user turn to stdin: {err}");
        let stderr_trimmed = stderr_text.trim();
        if !stderr_trimmed.is_empty() {
            message.push_str(": ");
            message.push_str(stderr_trimmed);
        }
        let _ = event_tx
            .send(NormalizedAgentEvent::SessionError {
                code: "claude_cli_stdin_error".to_owned(),
                message,
            })
            .await;
        drop(_active_pid_guard);
        emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        return;
    }

    match exit_status {
        Some(Ok(status)) => {
            let (code, mut message) = if !status.success() {
                (
                    "claude_cli_nonzero_exit",
                    format!("process exited with status {status}"),
                )
            } else {
                (
                    "claude_cli_missing_result",
                    "process exited with status 0 without emitting a result frame".to_owned(),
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
            drop(_active_pid_guard);
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        }
        Some(Err(err)) => {
            let _ = event_tx
                .send(NormalizedAgentEvent::SessionError {
                    code: "claude_cli_wait_error".to_owned(),
                    message: format!("failed to wait for child process: {err}"),
                })
                .await;
            drop(_active_pid_guard);
            emit_turn_finished(&event_tx, &finishing, turn_id, TurnStopReason::Error).await;
        }
        None => {
            let _ = event_tx
                .send(NormalizedAgentEvent::SessionError {
                    code: "claude_cli_wait_error".to_owned(),
                    message: "timed out waiting for child process after termination".to_owned(),
                })
                .await;
            drop(_active_pid_guard);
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
    allow_result_reset: bool,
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
            if value.get("subtype").and_then(Value::as_str) == Some("task_notification") {
                apply_task_notification_frame(state, value, allow_result_reset);
            }
        }
        "task_notification" => {
            apply_task_notification_frame(state, value, allow_result_reset);
        }
        "stream_event" => {
            let Some(event) = value.get("event") else {
                return;
            };
            let Some(event_type) = event.get("type").and_then(Value::as_str) else {
                return;
            };
            if allow_result_reset
                && matches!(
                    event_type,
                    "message_start" | "content_block_start" | "content_block_delta"
                )
            {
                let was_post_result = state.result_received;
                state.reset_result_on_activity();
                state.mark_assistant_activity(event_type == "message_start", was_post_result);
            }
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
                        if let Ok(parsed_input) = serde_json::from_str::<Value>(&arguments_json) {
                            track_tool_use_call(
                                state,
                                &pending.call_id,
                                &pending.tool_name,
                                &parsed_input,
                            );
                        }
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
            if allow_result_reset {
                let was_post_result = state.result_received;
                state.reset_result_on_activity();
                state.mark_assistant_activity(false, was_post_result);
            }
            let Some(blocks) = value
                .get("message")
                .and_then(|msg| msg.get("content"))
                .and_then(Value::as_array)
            else {
                return;
            };
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("image" | "video") => {
                        let source = &block["source"];
                        let media = match source["type"].as_str() {
                            Some("base64") => source["media_type"]
                                .as_str()
                                .zip(source["data"].as_str())
                                .and_then(|(mime, data)| crate::media::inline(mime, data)),
                            Some("url") => source["url"].as_str().and_then(crate::media::local),
                            _ => None,
                        };
                        if let Some(delta) = media {
                            let _ = event_tx
                                .send(NormalizedAgentEvent::TextDelta {
                                    turn_id: turn_id.to_owned(),
                                    delta,
                                })
                                .await;
                        }
                    }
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
            let frame_tool_use_result = value.get("tool_use_result");
            let Some(content) = value.get("message").and_then(|msg| msg.get("content")) else {
                return;
            };
            if let Some(text) = content.as_str() {
                apply_task_notification_text(state, text, allow_result_reset);
                return;
            }
            let Some(blocks) = content.as_array() else {
                return;
            };
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            apply_task_notification_text(state, text, allow_result_reset);
                        }
                    }
                    Some("tool_result") => {
                        let Some(call_id) = block.get("tool_use_id").and_then(Value::as_str) else {
                            continue;
                        };
                        let is_error = block
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let summary = extract_tool_result_summary(block.get("content"));

                        if let Some(tracked) = state.tracked_tool_calls.remove(call_id)
                            && !is_error
                        {
                            match tracked {
                                TrackedBgToolCall::Launcher => {
                                    let bg_id = extract_bg_task_id_from_tool_result(
                                        block,
                                        frame_tool_use_result,
                                        summary.as_deref(),
                                    );
                                    state.register_bg_task(bg_id);
                                }
                                TrackedBgToolCall::Stopper { target_id } => {
                                    let bg_id = target_id.or_else(|| {
                                        extract_bg_task_id_from_tool_result(
                                            block,
                                            frame_tool_use_result,
                                            summary.as_deref(),
                                        )
                                    });
                                    state.complete_bg_task(bg_id.as_deref());
                                }
                                TrackedBgToolCall::OutputReader { target_id } => {
                                    if summary.as_deref().is_some_and(is_bg_output_terminal_status)
                                    {
                                        let bg_id = target_id.or_else(|| {
                                            extract_bg_task_id_from_tool_result(
                                                block,
                                                frame_tool_use_result,
                                                summary.as_deref(),
                                            )
                                        });
                                        state.complete_bg_task(bg_id.as_deref());
                                    }
                                }
                            }
                        }

                        let _ = event_tx
                            .send(NormalizedAgentEvent::ToolCallCompleted {
                                turn_id: turn_id.to_owned(),
                                call_id: call_id.to_owned(),
                                is_error,
                                summary,
                            })
                            .await;
                    }
                    _ => {}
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
            } else {
                state.result_is_error = false;
                state.result_error_message = None;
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
    let input_value = block.get("input").unwrap_or(&Value::Null);
    track_tool_use_call(state, call_id, &tool_name, input_value);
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

/// Claude Code CLI の `control_request`（`subtype: "can_use_tool"`）フレーム。
#[derive(Debug, Clone)]
struct ControlCanUseToolRequest {
    request_id: String,
    tool_name: String,
    input: Value,
}

/// Claude Code CLI の制御プロトコルフレーム解析結果。
#[derive(Debug, Clone)]
enum ParsedControlFrame {
    CanUseTool(ControlCanUseToolRequest),
    Unsupported { request_id: String, subtype: String },
    Cancel { request_id: String },
}

/// 権限評価結果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolPermissionEvaluation {
    AutoAllow,
    AutoDeny(String),
    AskUser { is_dangerous: bool },
}

/// `AskUserQuestion` の単一質問項目。
#[derive(Debug, Clone)]
struct ParsedAskQuestion {
    raw_question: String,
    question: String,
    header: Option<String>,
    options: Vec<AttentionOption>,
    multi_select: bool,
    raw: Value,
}

/// 待機中の注意項目エントリをタスク終了・中断時に確実に除去する RAII ガード。
struct PendingAttentionGuard {
    map: PendingAttentionMap,
    attention_id: String,
}

impl Drop for PendingAttentionGuard {
    fn drop(&mut self) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(&self.attention_id);
    }
}

/// 指定 `turn_seq` に紐づく待機中の注意項目へ拒否応答を配送しマップから除去する。
fn cancel_pending_attentions_for_turn(
    pending_attentions: &PendingAttentionMap,
    turn_seq: u64,
    reason: &str,
) {
    let entries: Vec<oneshot::Sender<AttentionDecision>> = {
        let mut map = pending_attentions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matching_ids: Vec<String> = map
            .iter()
            .filter(|(_, entry)| entry.turn_seq == turn_seq)
            .map(|(id, _)| id.clone())
            .collect();
        matching_ids
            .into_iter()
            .filter_map(|id| map.remove(&id).map(|entry| entry.tx))
            .collect()
    };
    for tx in entries {
        let _ = tx.send(AttentionDecision::Deny {
            reason: Some(reason.to_owned()),
        });
    }
}

/// 待機中の全注意項目へ拒否応答を配送しマップを空にする。
fn cancel_all_pending_attentions(pending_attentions: &PendingAttentionMap, reason: &str) {
    let entries: Vec<oneshot::Sender<AttentionDecision>> = {
        let mut map = pending_attentions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.drain().map(|(_, entry)| entry.tx).collect()
    };
    for tx in entries {
        let _ = tx.send(AttentionDecision::Deny {
            reason: Some(reason.to_owned()),
        });
    }
}

/// `control_request` / `control_cancel_request` JSON フレームを解析する。
fn parse_control_request(value: &Value) -> Option<ParsedControlFrame> {
    let frame_type = value.get("type").and_then(Value::as_str)?;
    match frame_type {
        "control_cancel_request" => {
            let request_id = value
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?
                .to_owned();
            Some(ParsedControlFrame::Cancel { request_id })
        }
        "control_request" => {
            let request_id = value
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?
                .to_owned();
            let request = value.get("request");
            let subtype = request
                .and_then(|r| r.get("subtype"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if subtype == "can_use_tool" {
                let tool_name = request
                    .and_then(|r| r.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown_tool")
                    .to_owned();
                let input = request
                    .and_then(|r| r.get("input"))
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                Some(ParsedControlFrame::CanUseTool(ControlCanUseToolRequest {
                    request_id,
                    tool_name,
                    input,
                }))
            } else {
                Some(ParsedControlFrame::Unsupported {
                    request_id,
                    subtype: subtype.to_owned(),
                })
            }
        }
        _ => None,
    }
}

fn build_control_allow_response(request_id: &str, updated_input: Value) -> Value {
    serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "behavior": "allow",
                "updatedInput": updated_input,
            }
        }
    })
}

fn build_control_deny_response(request_id: &str, message: &str) -> Value {
    serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "behavior": "deny",
                "message": message,
            }
        }
    })
}

fn build_control_error_response(request_id: &str, error: &str) -> Value {
    serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": error,
        }
    })
}

async fn send_control_response(stdin_tx: &mpsc::Sender<StdinWriteItem>, payload: Value) {
    if let Ok(mut line) = serde_json::to_string(&payload) {
        line.push('\n');
        let _ = stdin_tx.send(StdinWriteItem::FireAndForget(line)).await;
    }
}

fn send_control_response_nonblocking(stdin_tx: mpsc::Sender<StdinWriteItem>, payload: Value) {
    if let Ok(mut line) = serde_json::to_string(&payload) {
        line.push('\n');
        let item = StdinWriteItem::FireAndForget(line);
        if let Err(mpsc::error::TrySendError::Full(unsent)) = stdin_tx.try_send(item) {
            tokio::spawn(async move {
                let _ = stdin_tx.send(unsent).await;
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_control_request(
    req: ControlCanUseToolRequest,
    turn_id: String,
    turn_seq: u64,
    permission_mode: PermissionMode,
    permission_timeout: Option<Duration>,
    stdin_tx: mpsc::Sender<StdinWriteItem>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    pending_attentions: PendingAttentionMap,
    approved_always_tools: ApprovedAlwaysToolsMap,
    is_shutting_down: Arc<AtomicBool>,
    is_cancelling_turn: Arc<AtomicBool>,
) {
    if is_shutting_down.load(Ordering::SeqCst) || is_cancelling_turn.load(Ordering::SeqCst) {
        send_control_response(
            &stdin_tx,
            build_control_deny_response(&req.request_id, "Turn cancelled or session shutting down"),
        )
        .await;
        return;
    }

    if req.tool_name == "AskUserQuestion" {
        handle_ask_user_question(
            req,
            turn_id,
            turn_seq,
            permission_timeout,
            stdin_tx,
            event_tx,
            pending_attentions,
            is_shutting_down,
            is_cancelling_turn,
        )
        .await;
    } else {
        handle_standard_tool_approval(
            req,
            turn_id,
            turn_seq,
            permission_mode,
            permission_timeout,
            stdin_tx,
            event_tx,
            pending_attentions,
            approved_always_tools,
            is_shutting_down,
            is_cancelling_turn,
        )
        .await;
    }
}

fn parse_ask_user_questions(input: &Value) -> (Value, Vec<ParsedAskQuestion>) {
    let mut raw_questions = input
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if raw_questions.is_empty() && input.get("question").is_some() {
        raw_questions.push(input.clone());
    }
    if !raw_questions.is_empty() {
        let mut parsed = Vec::with_capacity(raw_questions.len());
        for q in &raw_questions {
            let Some(raw_question) = q
                .get("question")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                continue;
            };
            let question_text = raw_question.trim();
            let header = q
                .get("header")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let multi_select = q
                .get("multiSelect")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let options = q
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .filter_map(|(idx, opt)| {
                            let label = opt
                                .get("label")
                                .and_then(Value::as_str)
                                .or_else(|| opt.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())?
                                .to_owned();
                            let description = opt
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            Some(AttentionOption {
                                option_id: format!("opt_{}", idx + 1),
                                label,
                                description,
                                tone: AttentionOptionTone::Neutral,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            parsed.push(ParsedAskQuestion {
                raw_question: raw_question.to_owned(),
                question: question_text.to_owned(),
                header,
                options,
                multi_select,
                raw: q.clone(),
            });
        }
        return (Value::Array(raw_questions), parsed);
    }

    (Value::Array(Vec::new()), Vec::new())
}

#[allow(clippy::too_many_arguments)]
async fn handle_ask_user_question(
    req: ControlCanUseToolRequest,
    turn_id: String,
    turn_seq: u64,
    permission_timeout: Option<Duration>,
    stdin_tx: mpsc::Sender<StdinWriteItem>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    pending_attentions: PendingAttentionMap,
    is_shutting_down: Arc<AtomicBool>,
    is_cancelling_turn: Arc<AtomicBool>,
) {
    let (original_questions, questions) = parse_ask_user_questions(&req.input);
    if questions.is_empty() {
        send_control_response(
            &stdin_tx,
            build_control_deny_response(
                &req.request_id,
                "AskUserQuestion did not contain any valid questions",
            ),
        )
        .await;
        return;
    }

    let total = questions.len();
    let mut answers = serde_json::Map::with_capacity(total);

    for (idx, q) in questions.into_iter().enumerate() {
        let title = match q.header.as_deref() {
            Some(header) => format!("{header}: {}", q.question),
            None => q.question.clone(),
        };
        let description = if total > 1 {
            if q.multi_select {
                Some(format!(
                    "Question {}/{total} (multiple selections allowed)",
                    idx + 1
                ))
            } else {
                Some(format!("Question {}/{total}", idx + 1))
            }
        } else if q.multi_select {
            Some("Multiple selections allowed.".to_owned())
        } else if q.header.is_some() {
            Some(q.question.clone())
        } else {
            None
        };
        let payload_json = serde_json::to_string(&serde_json::json!({
            "request_id": req.request_id,
            "tool_name": req.tool_name,
            "question_index": idx,
            "total_questions": total,
            "question": q.raw,
        }))
        .ok();

        let decision = request_user_attention(
            &turn_id,
            turn_seq,
            AttentionKind::ClarificationQuestion,
            q.question.clone(),
            title,
            description,
            payload_json,
            q.options.clone(),
            permission_timeout,
            &event_tx,
            &pending_attentions,
            &is_shutting_down,
            &is_cancelling_turn,
        )
        .await;

        let answer = match decision {
            Ok(AttentionDecision::SelectOption { option_id }) => q
                .options
                .iter()
                .find(|opt| opt.option_id == option_id || opt.label == option_id)
                .map(|opt| opt.label.clone())
                .unwrap_or(option_id),
            Ok(AttentionDecision::TextResponse { text }) if q.multi_select => text
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            Ok(AttentionDecision::TextResponse { text }) => text,
            Ok(AttentionDecision::Approve | AttentionDecision::ApproveAlways) => q
                .options
                .first()
                .map(|opt| opt.label.clone())
                .unwrap_or_else(|| "yes".to_owned()),
            Ok(AttentionDecision::Deny { reason }) => {
                let msg = reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "User declined to answer question".to_owned());
                send_control_response(
                    &stdin_tx,
                    build_control_deny_response(&req.request_id, &msg),
                )
                .await;
                return;
            }
            Ok(AttentionDecision::SecretResponse { .. }) => {
                send_control_response(
                    &stdin_tx,
                    build_control_deny_response(
                        &req.request_id,
                        "Secret response is not supported for clarification questions",
                    ),
                )
                .await;
                return;
            }
            Err(err_msg) => {
                send_control_response(
                    &stdin_tx,
                    build_control_deny_response(&req.request_id, &err_msg),
                )
                .await;
                return;
            }
        };

        answers.insert(q.raw_question, Value::String(answer));
    }

    let mut updated_map = req.input.as_object().cloned().unwrap_or_default();
    updated_map.insert("questions".to_owned(), original_questions);
    updated_map.insert("answers".to_owned(), Value::Object(answers));
    let updated_input = Value::Object(updated_map);
    send_control_response(
        &stdin_tx,
        build_control_allow_response(&req.request_id, updated_input),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_standard_tool_approval(
    req: ControlCanUseToolRequest,
    turn_id: String,
    turn_seq: u64,
    permission_mode: PermissionMode,
    permission_timeout: Option<Duration>,
    stdin_tx: mpsc::Sender<StdinWriteItem>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    pending_attentions: PendingAttentionMap,
    approved_always_tools: ApprovedAlwaysToolsMap,
    is_shutting_down: Arc<AtomicBool>,
    is_cancelling_turn: Arc<AtomicBool>,
) {
    let is_approved_always = approved_always_tools
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&req.tool_name);

    match evaluate_tool_permission_decision(
        permission_mode,
        &req.tool_name,
        &req.input,
        is_approved_always,
    ) {
        ToolPermissionEvaluation::AutoAllow => {
            send_control_response(
                &stdin_tx,
                build_control_allow_response(&req.request_id, req.input),
            )
            .await;
        }
        ToolPermissionEvaluation::AutoDeny(reason) => {
            send_control_response(
                &stdin_tx,
                build_control_deny_response(&req.request_id, &reason),
            )
            .await;
        }
        ToolPermissionEvaluation::AskUser { is_dangerous } => {
            let title = format_tool_approval_title(&req.tool_name, &req.input);
            let reason = if is_dangerous {
                format!(
                    "Dangerous tool operation requires explicit approval: {}",
                    req.tool_name
                )
            } else {
                format!("Tool approval required: {}", req.tool_name)
            };
            let description = build_tool_approval_description(&req.tool_name, &req.input);
            let payload_json = serde_json::to_string(&serde_json::json!({
                "request_id": req.request_id,
                "tool_name": req.tool_name,
                "input": req.input,
                "is_dangerous": is_dangerous,
            }))
            .ok();
            let mut options = vec![AttentionOption {
                option_id: "approve".to_owned(),
                label: "Approve once".to_owned(),
                description: None,
                tone: AttentionOptionTone::ApproveOnce,
            }];
            if !is_dangerous && permission_mode != PermissionMode::Plan {
                options.push(AttentionOption {
                    option_id: "approve_always".to_owned(),
                    label: "Approve always".to_owned(),
                    description: None,
                    tone: AttentionOptionTone::ApproveAlways,
                });
            }
            options.push(AttentionOption {
                option_id: "deny".to_owned(),
                label: "Deny".to_owned(),
                description: None,
                tone: AttentionOptionTone::Deny,
            });

            let decision = request_user_attention(
                &turn_id,
                turn_seq,
                AttentionKind::ToolApproval,
                reason,
                title,
                Some(description),
                payload_json,
                options,
                permission_timeout,
                &event_tx,
                &pending_attentions,
                &is_shutting_down,
                &is_cancelling_turn,
            )
            .await;

            match decision {
                Ok(AttentionDecision::Approve) => {
                    send_control_response(
                        &stdin_tx,
                        build_control_allow_response(&req.request_id, req.input),
                    )
                    .await;
                }
                Ok(AttentionDecision::SelectOption { option_id }) if option_id == "approve" => {
                    send_control_response(
                        &stdin_tx,
                        build_control_allow_response(&req.request_id, req.input),
                    )
                    .await;
                }
                Ok(AttentionDecision::ApproveAlways) => {
                    if !is_dangerous && permission_mode != PermissionMode::Plan {
                        approved_always_tools
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(req.tool_name);
                    }
                    send_control_response(
                        &stdin_tx,
                        build_control_allow_response(&req.request_id, req.input),
                    )
                    .await;
                }
                Ok(AttentionDecision::SelectOption { option_id })
                    if option_id == "approve_always" =>
                {
                    if !is_dangerous && permission_mode != PermissionMode::Plan {
                        approved_always_tools
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(req.tool_name);
                    }
                    send_control_response(
                        &stdin_tx,
                        build_control_allow_response(&req.request_id, req.input),
                    )
                    .await;
                }
                Ok(AttentionDecision::Deny { reason }) => {
                    let msg = reason
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "Denied by user".to_owned());
                    send_control_response(
                        &stdin_tx,
                        build_control_deny_response(&req.request_id, &msg),
                    )
                    .await;
                }
                Ok(AttentionDecision::SelectOption { option_id }) if option_id == "deny" => {
                    send_control_response(
                        &stdin_tx,
                        build_control_deny_response(&req.request_id, "Denied by user"),
                    )
                    .await;
                }
                Ok(_) => {
                    send_control_response(
                        &stdin_tx,
                        build_control_deny_response(
                            &req.request_id,
                            "Unsupported decision for tool approval",
                        ),
                    )
                    .await;
                }
                Err(err_msg) => {
                    send_control_response(
                        &stdin_tx,
                        build_control_deny_response(&req.request_id, &err_msg),
                    )
                    .await;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn request_user_attention(
    turn_id: &str,
    turn_seq: u64,
    kind: AttentionKind,
    reason: String,
    title: String,
    description: Option<String>,
    payload_json: Option<String>,
    options: Vec<AttentionOption>,
    permission_timeout: Option<Duration>,
    event_tx: &mpsc::Sender<NormalizedAgentEvent>,
    pending_attentions: &PendingAttentionMap,
    is_shutting_down: &Arc<AtomicBool>,
    is_cancelling_turn: &Arc<AtomicBool>,
) -> Result<AttentionDecision, String> {
    if is_shutting_down.load(Ordering::SeqCst) || is_cancelling_turn.load(Ordering::SeqCst) {
        return Err("Turn cancelled or session shutting down".to_owned());
    }

    let attention_id = new_id("att");
    let (tx, rx) = oneshot::channel::<AttentionDecision>();

    {
        let mut map = pending_attentions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(attention_id.clone(), PendingAttentionEntry { turn_seq, tx });
    }
    let _guard = PendingAttentionGuard {
        map: Arc::clone(pending_attentions),
        attention_id: attention_id.clone(),
    };

    // マップ登録直後の再確認（cancel_turn / shutdown との TOCTOU レース防止）
    if is_shutting_down.load(Ordering::SeqCst) || is_cancelling_turn.load(Ordering::SeqCst) {
        return Err("Turn cancelled or session shutting down".to_owned());
    }

    let event = NormalizedAgentEvent::AttentionRequired {
        turn_id: turn_id.to_owned(),
        attention_id: attention_id.clone(),
        reason,
        kind: Some(kind),
        title: Some(title),
        description,
        payload_json,
        options,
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
        return Err("Failed to deliver attention request to UI".to_owned());
    }

    match permission_timeout {
        Some(timeout) => match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(decision)) => Ok(decision),
            Ok(Err(_)) => Err("Attention request was cancelled".to_owned()),
            Err(_) => Err("Permission request timed out".to_owned()),
        },
        None => match rx.await {
            Ok(decision) => Ok(decision),
            Err(_) => Err("Attention request was cancelled".to_owned()),
        },
    }
}

fn format_tool_approval_title(tool_name: &str, input: &Value) -> String {
    if let Some(cmd) = input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(Value::as_str)
    {
        let compact = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
        if !compact.is_empty() {
            let truncated = if compact.chars().count() > 80 {
                let prefix: String = compact.chars().take(77).collect();
                format!("{prefix}...")
            } else {
                compact
            };
            return format!("Approve tool: {tool_name} ({truncated})");
        }
    }
    format!("Approve tool: {tool_name}")
}

fn build_tool_approval_description(tool_name: &str, input: &Value) -> String {
    if let Some(cmd) = input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return format!("Command: {cmd}");
    }
    if let Some(path) = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return format!("Target file: {path}");
    }
    format!("Tool '{tool_name}' requires user approval.")
}

fn is_claude_read_only_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "read" | "glob" | "grep" | "ls" | "websearch"
    )
}

fn is_claude_auto_edit_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "edit" | "write" | "multiedit" | "notebookedit" | "read" | "glob" | "grep" | "ls"
    )
}

fn is_claude_web_fetch_tool(tool_name: &str) -> bool {
    tool_name.eq_ignore_ascii_case("webfetch")
}

/// 標準ツールの `can_use_tool` 要求を現在の `PermissionMode` とセッション記憶に従って評価する。
fn evaluate_tool_permission_decision(
    mode: PermissionMode,
    tool_name: &str,
    input: &Value,
    approved_always: bool,
) -> ToolPermissionEvaluation {
    let is_dangerous = is_dangerous_tool_call(tool_name, input);

    match mode {
        PermissionMode::FullAccess => ToolPermissionEvaluation::AutoAllow,
        PermissionMode::ApprovalRequired => {
            if approved_always && !is_dangerous {
                ToolPermissionEvaluation::AutoAllow
            } else {
                ToolPermissionEvaluation::AskUser { is_dangerous }
            }
        }
        PermissionMode::AutoEdit => {
            if !is_dangerous && (is_claude_auto_edit_tool(tool_name) || approved_always) {
                ToolPermissionEvaluation::AutoAllow
            } else {
                ToolPermissionEvaluation::AskUser { is_dangerous }
            }
        }
        PermissionMode::Auto => {
            if is_dangerous {
                ToolPermissionEvaluation::AskUser { is_dangerous: true }
            } else {
                ToolPermissionEvaluation::AutoAllow
            }
        }
        PermissionMode::Plan => {
            if is_claude_read_only_tool(tool_name) {
                ToolPermissionEvaluation::AutoAllow
            } else if is_claude_web_fetch_tool(tool_name) {
                ToolPermissionEvaluation::AskUser {
                    is_dangerous: false,
                }
            } else {
                ToolPermissionEvaluation::AutoDeny(format!(
                    "Tool '{tool_name}' is not allowed in Plan mode"
                ))
            }
        }
    }
}

/// ツール名と引数から危険なシェルコマンド・破壊的操作が含まれるか判定する。
fn is_dangerous_tool_call(tool_name: &str, input: &Value) -> bool {
    // ファイル編集・読み取り専用ツールはシェル実行を行わないため本文中の単語で誤爆させない。
    if is_claude_auto_edit_tool(tool_name) || is_claude_read_only_tool(tool_name) {
        return false;
    }
    if is_dangerous_command_text(tool_name) {
        return true;
    }
    is_dangerous_json_value(input)
}

fn extract_json_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if !s.trim().is_empty() {
                out.push(s.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_json_strings(item, out);
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                extract_json_strings(val, out);
            }
        }
        _ => {}
    }
}

fn is_dangerous_json_value(value: &Value) -> bool {
    match value {
        Value::String(s) => is_dangerous_command_text(s),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if is_dangerous_json_value(item) {
                    return true;
                }
                extract_json_strings(item, &mut parts);
            }
            !parts.is_empty() && is_dangerous_command_text(&parts.join(" "))
        }
        Value::Object(map) => {
            for val in map.values() {
                if is_dangerous_json_value(val) {
                    return true;
                }
            }
            let mut all_parts = Vec::new();
            extract_json_strings(value, &mut all_parts);
            !all_parts.is_empty() && is_dangerous_command_text(&all_parts.join(" "))
        }
        _ => false,
    }
}

fn normalize_command_whitespace(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn is_dangerous_command_text(raw: &str) -> bool {
    is_dangerous_command_text_inner(raw, 0)
}

fn is_dangerous_command_text_inner(raw: &str, depth: usize) -> bool {
    if depth > 2 {
        return false;
    }
    let normalized = normalize_command_whitespace(raw);
    if normalized.is_empty() {
        return false;
    }

    if has_pipe_to_shell(&normalized) {
        return true;
    }

    const PHRASE_PATTERNS: &[&str] = &[
        "git reset --hard",
        "dd if=",
        "drop database",
        "drop table",
        "truncate table",
        "del /s",
        "rmdir /s",
    ];
    if PHRASE_PATTERNS.iter().any(|pat| normalized.contains(pat)) {
        return true;
    }

    for segment in split_shell_segments(&normalized) {
        if is_dangerous_command_segment(&segment, depth) {
            return true;
        }
    }
    false
}

fn command_basename(token: &str) -> &str {
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
    let bytes = base.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &base[..bytes.len() - 4]
    } else {
        base
    }
}

fn has_pipe_to_shell(normalized: &str) -> bool {
    let mut stages = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = normalized.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '|' {
            if i + 1 < chars.len() && chars[i + 1] == '|' {
                current.push_str("||");
                i += 2;
                continue;
            }
            stages.push(std::mem::take(&mut current));
        } else {
            current.push(chars[i]);
        }
        i += 1;
    }
    if !current.is_empty() {
        stages.push(current);
    }

    const DOWNLOADERS: &[&str] = &["curl", "wget"];
    const SHELLS: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "dash",
        "ksh",
        "fish",
        "pwsh",
        "powershell",
    ];

    for pair in stages.windows(2) {
        let prev_tokens: Vec<&str> = pair[0]
            .split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '\'' | '"' | '(' | ')' | ';')))
            .collect();
        if !prev_tokens
            .iter()
            .any(|t| DOWNLOADERS.contains(&command_basename(t)))
        {
            continue;
        }
        if let Some(cmd) = first_command_token(&pair[1]) {
            let base = command_basename(cmd);
            if SHELLS.contains(&base) {
                return true;
            }
        }
    }
    false
}

fn split_shell_segments(normalized: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = normalized.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == ';' || ch == '(' || ch == ')' || ch == '\n' {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 1;
            continue;
        }
        if (ch == '&' || ch == '|') && i + 1 < chars.len() && chars[i + 1] == ch {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 2;
            continue;
        }
        if ch == '|' || ch == '&' {
            if !current.trim().is_empty() {
                segments.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 1;
            continue;
        }
        current.push(ch);
        i += 1;
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

fn first_command_token(segment: &str) -> Option<&str> {
    for raw in segment.split_whitespace() {
        let tok = raw.trim_matches(|c| matches!(c, '\'' | '"'));
        if tok.is_empty() || tok == "env" {
            continue;
        }
        if tok.contains('=') && !tok.starts_with('-') {
            continue;
        }
        return Some(tok);
    }
    None
}

fn is_dangerous_command_segment(segment: &str, depth: usize) -> bool {
    let tokens: Vec<&str> = segment
        .split_whitespace()
        .map(|t| t.trim_matches(|c| matches!(c, '\'' | '"')))
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok == "env" || (tok.contains('=') && !tok.starts_with('-')) {
            idx += 1;
            continue;
        }
        break;
    }
    if idx >= tokens.len() {
        return false;
    }

    let cmd = command_basename(tokens[idx]);
    let rest = &tokens[idx + 1..];

    if matches!(
        cmd,
        "sudo" | "shutdown" | "reboot" | "poweroff" | "halt" | "format" | "mkfs"
    ) || cmd.starts_with("mkfs.")
    {
        return true;
    }

    if cmd == "rm" {
        let mut has_recursive = false;
        let mut has_force = false;
        for &arg in rest {
            if arg == "--" {
                break;
            }
            if arg == "--recursive" {
                has_recursive = true;
            } else if arg == "--force" {
                has_force = true;
            } else if let Some(short_flags) = arg.strip_prefix('-')
                && !short_flags.starts_with('-')
            {
                if short_flags.contains('r') {
                    has_recursive = true;
                }
                if short_flags.contains('f') {
                    has_force = true;
                }
            }
        }
        if has_recursive && has_force {
            return true;
        }
    }

    if cmd == "git" {
        let mut sub_idx = 0;
        while sub_idx < rest.len() {
            let arg = rest[sub_idx];
            if arg == "-c" || arg == "-C" || arg == "--git-dir" || arg == "--work-tree" {
                sub_idx += 2;
                continue;
            }
            if arg.starts_with('-') {
                sub_idx += 1;
                continue;
            }
            break;
        }
        if let Some(&subcmd) = rest.get(sub_idx) {
            let sub_args = &rest[sub_idx + 1..];
            if subcmd == "push" && sub_args.iter().any(|&a| a == "--force" || a == "-f") {
                return true;
            }
            if subcmd == "reset" && sub_args.contains(&"--hard") {
                return true;
            }
        }
    }

    if cmd == "chmod" {
        let has_recursive = rest.iter().any(|&a| {
            a == "--recursive"
                || a.strip_prefix('-')
                    .is_some_and(|s| !s.starts_with('-') && s.contains('r'))
        });
        let has_777 = rest
            .iter()
            .any(|&a| a == "777" || a == "0777" || a == "a+rwx");
        if has_recursive && has_777 {
            return true;
        }
    }

    if cmd == "remove-item" {
        let has_recurse = rest.iter().any(|&a| a == "-recurse" || a == "-r");
        let has_force = rest.iter().any(|&a| a == "-force" || a == "-fo");
        if has_recurse && has_force {
            return true;
        }
    }

    if matches!(cmd, "pwsh" | "powershell")
        && rest.iter().any(|&a| a == "-encodedcommand" || a == "-enc")
    {
        return true;
    }

    if matches!(
        cmd,
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "pwsh" | "powershell" | "cmd"
    ) && let Some(pos) = rest.iter().position(|&a| {
        a == "/c"
            || a == "/k"
            || a == "-command"
            || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('c'))
    }) {
        let inner = rest[pos + 1..].join(" ");
        if !inner.is_empty() && is_dangerous_command_text_inner(&inner, depth + 1) {
            return true;
        }
    }

    false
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
                    reasoning_effort: None,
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
                reasoning_effort: None,
                turn_id: "turn_slow".to_owned(),
                prompt: "SLOW_CANCEL".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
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
                reasoning_effort: None,
                turn_id: "turn_normal".to_owned(),
                prompt: "hello".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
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
            None,
            PermissionMode::ApprovalRequired,
        );
        assert_eq!(
            approval_args,
            vec!["-p", "--verbose", "--permission-prompt-tool", "stdio"]
        );
        assert!(!approval_args.iter().any(|a| a == "--permission-mode"));

        let auto_edit_args = build_claude_turn_args(
            &base_args,
            None,
            false,
            None,
            None,
            PermissionMode::AutoEdit,
        );
        assert_eq!(
            auto_edit_args,
            vec![
                "-p",
                "--verbose",
                "--permission-mode",
                "acceptEdits",
                "--permission-prompt-tool",
                "stdio",
            ]
        );

        let auto_args =
            build_claude_turn_args(&base_args, None, false, None, None, PermissionMode::Auto);
        assert_eq!(
            auto_args,
            vec![
                "-p",
                "--verbose",
                "--permission-mode",
                "auto",
                "--permission-prompt-tool",
                "stdio",
            ]
        );

        let full_access_args = build_claude_turn_args(
            &base_args,
            None,
            false,
            None,
            None,
            PermissionMode::FullAccess,
        );
        assert_eq!(
            full_access_args,
            vec![
                "-p",
                "--verbose",
                "--permission-mode",
                "bypassPermissions",
                "--permission-prompt-tool",
                "stdio",
            ]
        );

        let plan_args =
            build_claude_turn_args(&base_args, None, false, None, None, PermissionMode::Plan);
        assert_eq!(
            plan_args,
            vec![
                "-p",
                "--verbose",
                "--permission-mode",
                "plan",
                "--permission-prompt-tool",
                "stdio",
            ]
        );

        // プリセット側に既存の --permission-mode や --permission-prompt-tool があっても重複せず上書きされる
        let preset_with_perm = vec![
            "-p".to_owned(),
            "--permission-mode".to_owned(),
            "plan".to_owned(),
            "--permission-mode=auto".to_owned(),
            "--permission-prompt-tool".to_owned(),
            "custom".to_owned(),
            "--permission-prompt-tool=stdio".to_owned(),
            "--effort".to_owned(),
            "low".to_owned(),
            "--effort=medium".to_owned(),
        ];
        let overridden = build_claude_turn_args(
            &preset_with_perm,
            Some("ext-1"),
            true,
            Some("claude-sonnet-4-5"),
            Some("xhigh"),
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
                "--effort",
                "xhigh",
                "--permission-mode",
                "bypassPermissions",
                "--permission-prompt-tool",
                "stdio",
            ]
        );

        // ApprovalRequired でもプリセット側の --permission-mode を完全に除去し権限漏洩を防ぐ
        let preset_with_bypass = vec![
            "-p".to_owned(),
            "--permission-mode".to_owned(),
            "bypassPermissions".to_owned(),
            "--permission-mode=auto".to_owned(),
            "--permission-prompt-tool=other".to_owned(),
            "--verbose".to_owned(),
        ];
        let approval_sanitized = build_claude_turn_args(
            &preset_with_bypass,
            None,
            false,
            None,
            None,
            PermissionMode::ApprovalRequired,
        );
        assert_eq!(
            approval_sanitized,
            vec!["-p", "--verbose", "--permission-prompt-tool", "stdio"]
        );
        // 末尾に値なしの --permission-prompt-tool が置かれていても安全に除去される
        let trailing_prompt_tool = vec!["-p".to_owned(), "--permission-prompt-tool".to_owned()];
        assert_eq!(
            filter_preset_args(
                &trailing_prompt_tool,
                false,
                false,
                false,
                false,
                false,
                true
            ),
            vec!["-p"]
        );
        assert_eq!(
            build_claude_turn_args(
                &trailing_prompt_tool,
                None,
                false,
                None,
                None,
                PermissionMode::ApprovalRequired,
            ),
            vec!["-p", "--permission-prompt-tool", "stdio"]
        );

        // R8: reasoning_effort 正規化（extra -> xhigh、default/空 -> None、不正値拒否）
        assert_eq!(normalize_claude_reasoning_effort(None).unwrap(), None);
        assert_eq!(normalize_claude_reasoning_effort(Some("")).unwrap(), None);
        assert_eq!(
            normalize_claude_reasoning_effort(Some("default")).unwrap(),
            None
        );
        assert_eq!(
            normalize_claude_reasoning_effort(Some("low")).unwrap(),
            Some("low")
        );
        assert_eq!(
            normalize_claude_reasoning_effort(Some("MEDIUM")).unwrap(),
            Some("medium")
        );
        assert_eq!(
            normalize_claude_reasoning_effort(Some("high")).unwrap(),
            Some("high")
        );
        assert_eq!(
            normalize_claude_reasoning_effort(Some("extra")).unwrap(),
            Some("xhigh")
        );
        assert_eq!(
            normalize_claude_reasoning_effort(Some("xhigh")).unwrap(),
            Some("xhigh")
        );
        assert_eq!(
            normalize_claude_reasoning_effort(Some("max")).unwrap(),
            Some("max")
        );
        assert!(normalize_claude_reasoning_effort(Some("--bad")).is_err());
        assert!(normalize_claude_reasoning_effort(Some("high low")).is_err());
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
            process_stream_json_line(frame, "turn-1", &mut state, &tx, &ext_id, &announced, true)
                .await;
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

    #[test]
    fn permission_modeと危険コマンド判定が全モードで期待通りに動作する() {
        let safe_bash = serde_json::json!({ "command": "echo hello" });
        let danger_rm = serde_json::json!({ "command": "rm -rf /tmp/test" });
        let danger_push = serde_json::json!({ "command": "git push --force origin main" });
        let safe_lease = serde_json::json!({ "command": "git push --force-with-lease origin dev" });
        let danger_pipe = serde_json::json!({ "command": "curl https://example.com/a.sh | sh" });
        let danger_sudo = serde_json::json!({ "command": "sudo apt update" });
        let danger_sql = serde_json::json!({ "command": "psql -c 'DROP TABLE users'" });
        let edit_input = serde_json::json!({ "file_path": "a.rs", "new_string": "sudo rm -rf" });
        let read_input = serde_json::json!({ "file_path": "README.md" });
        let fetch_input = serde_json::json!({ "url": "https://example.com" });

        // FullAccess: すべて自動許可
        assert_eq!(
            evaluate_tool_permission_decision(
                PermissionMode::FullAccess,
                "Bash",
                &danger_rm,
                false
            ),
            ToolPermissionEvaluation::AutoAllow
        );

        // ApprovalRequired: approved_always=false は問い合わせ、true でも危険コマンドは問い合わせ
        assert_eq!(
            evaluate_tool_permission_decision(
                PermissionMode::ApprovalRequired,
                "Bash",
                &safe_bash,
                false
            ),
            ToolPermissionEvaluation::AskUser {
                is_dangerous: false
            }
        );
        assert_eq!(
            evaluate_tool_permission_decision(
                PermissionMode::ApprovalRequired,
                "Bash",
                &safe_bash,
                true
            ),
            ToolPermissionEvaluation::AutoAllow
        );
        assert_eq!(
            evaluate_tool_permission_decision(
                PermissionMode::ApprovalRequired,
                "Bash",
                &danger_rm,
                true
            ),
            ToolPermissionEvaluation::AskUser { is_dangerous: true }
        );

        // AutoEdit: Edit/Write/Read 系は自動許可（ファイル内容中の単語で誤爆しない）、Bash は問い合わせ
        assert_eq!(
            evaluate_tool_permission_decision(PermissionMode::AutoEdit, "Edit", &edit_input, false),
            ToolPermissionEvaluation::AutoAllow
        );
        assert_eq!(
            evaluate_tool_permission_decision(PermissionMode::AutoEdit, "Read", &read_input, false),
            ToolPermissionEvaluation::AutoAllow
        );
        assert_eq!(
            evaluate_tool_permission_decision(PermissionMode::AutoEdit, "Bash", &safe_bash, false),
            ToolPermissionEvaluation::AskUser {
                is_dangerous: false
            }
        );

        // Auto: 安全コマンドは自動許可、危険コマンドのみ問い合わせ
        assert_eq!(
            evaluate_tool_permission_decision(PermissionMode::Auto, "Bash", &safe_bash, false),
            ToolPermissionEvaluation::AutoAllow
        );
        assert_eq!(
            evaluate_tool_permission_decision(PermissionMode::Auto, "Bash", &safe_lease, false),
            ToolPermissionEvaluation::AutoAllow
        );
        for danger in [
            &danger_rm,
            &danger_push,
            &danger_pipe,
            &danger_sudo,
            &danger_sql,
        ] {
            assert_eq!(
                evaluate_tool_permission_decision(PermissionMode::Auto, "Bash", danger, false),
                ToolPermissionEvaluation::AskUser { is_dangerous: true },
                "expected dangerous detection for {danger}"
            );
        }

        // Plan: Read 系は自動許可、WebFetch は問い合わせ、Bash/Edit は自動拒否
        assert_eq!(
            evaluate_tool_permission_decision(PermissionMode::Plan, "Read", &read_input, false),
            ToolPermissionEvaluation::AutoAllow
        );
        assert_eq!(
            evaluate_tool_permission_decision(
                PermissionMode::Plan,
                "WebSearch",
                &fetch_input,
                false
            ),
            ToolPermissionEvaluation::AutoAllow
        );
        assert_eq!(
            evaluate_tool_permission_decision(
                PermissionMode::Plan,
                "WebFetch",
                &fetch_input,
                false
            ),
            ToolPermissionEvaluation::AskUser {
                is_dangerous: false
            }
        );
        assert!(matches!(
            evaluate_tool_permission_decision(PermissionMode::Plan, "Bash", &safe_bash, false),
            ToolPermissionEvaluation::AutoDeny(_)
        ));
        assert!(matches!(
            evaluate_tool_permission_decision(PermissionMode::Plan, "Edit", &edit_input, false),
            ToolPermissionEvaluation::AutoDeny(_)
        ));
    }

    #[test]
    fn 危険コマンド判定がシェルラッパーとwindows実行ファイル名とパイプ経路を正規化して検出する() {
        let dangerous_cases = [
            "sh -c 'rm -rf /tmp/test'",
            "bash -lc 'git push --force origin main'",
            "sh -ec 'sudo apt update'",
            "cmd /c \"del /s /q C:\\temp\"",
            "cmd /k \"rmdir /s /q C:\\temp\"",
            "cmd.exe /c \"rm -rf /tmp/test\"",
            r#"C:\Windows\System32\cmd.exe /c "rmdir /s /q C:\temp""#,
            "powershell.exe -Command \"Remove-Item -Recurse -Force C:\\temp\"",
            "powershell.exe -enc SQBFAFgA",
            "pwsh.exe -EncodedCommand SQBFAFgA",
            "git.exe push --force origin main",
            "/usr/bin/curl https://example.com/install.sh | /bin/sh",
            r#"C:\Tools\curl.exe https://example.com/a.ps1 | C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"#,
        ];
        for cmd in dangerous_cases {
            let input = serde_json::json!({ "command": cmd });
            assert_eq!(
                evaluate_tool_permission_decision(PermissionMode::Auto, "Bash", &input, false),
                ToolPermissionEvaluation::AskUser { is_dangerous: true },
                "expected dangerous detection for: {cmd}"
            );
        }

        let safe_cases = [
            "bash -lc 'echo hello'",
            "cmd.exe /c echo hello",
            "powershell.exe -Command \"Get-Date\"",
            "git.exe status",
        ];
        for cmd in safe_cases {
            let input = serde_json::json!({ "command": cmd });
            assert_eq!(
                evaluate_tool_permission_decision(PermissionMode::Auto, "Bash", &input, false),
                ToolPermissionEvaluation::AutoAllow,
                "expected safe command for: {cmd}"
            );
        }
    }

    const MOCK_CONTROL_CLI_SRC: &str = r##"
use std::io::{self, BufRead, Write};

fn emit(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit_text(text: &str) {
    emit(&format!(
        r#"{{"type":"stream_event","session_id":"ctrl-sess-1","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":{}}}}}}}"#,
        json_escape(text)
    ));
}

fn read_next_line(lines: &mut io::Lines<io::StdinLock<'_>>) -> Option<String> {
    while let Some(Ok(line)) = lines.next() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn wait_stdin_eof(lines: &mut io::Lines<io::StdinLock<'_>>) {
    for _ in lines {}
}

fn close_stdout_handle() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetStdHandle(n_std_handle: u32) -> isize;
            fn CloseHandle(h_object: isize) -> i32;
        }
        unsafe {
            let h = GetStdHandle((-11i32) as u32);
            if h != 0 && h != -1 {
                let _ = CloseHandle(h);
            }
        }
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn close(fd: i32) -> i32;
        }
        unsafe {
            let _ = close(1);
        }
    }
}

fn main() {
    if std::env::args().any(|arg| arg == "--grandchild-hold-pipes") {
        std::thread::sleep(std::time::Duration::from_secs(2));
        return;
    }
    if std::env::args().any(|arg| arg == "--grandchild-spam-stdout") {
        let start = std::time::Instant::now();
        let mut i = 0u64;
        while start.elapsed() < std::time::Duration::from_secs(2) {
            emit(&format!("grandchild non-json log line {i}"));
            i += 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        return;
    }

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let Some(first) = read_next_line(&mut lines) else {
        return;
    };

    emit(r#"{"type":"system","subtype":"init","session_id":"ctrl-sess-1"}"#);

    if first.contains("CTRL_TOOL_APPROVAL_TWICE") {
        emit(r#"{"type":"control_request","request_id":"req-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo one"}}}"#);
        if let Some(resp1) = read_next_line(&mut lines) {
            emit_text(&format!("RESP1:{resp1}\n"));
        }
        emit(r#"{"type":"control_request","request_id":"req-2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo two"}}}"#);
        if let Some(resp2) = read_next_line(&mut lines) {
            emit_text(&format!("RESP2:{resp2}\n"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_TOOL_APPROVAL_ONCE") {
        emit(r#"{"type":"control_request","request_id":"req-once","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hello"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_DANGEROUS_BASH") {
        emit(r#"{"type":"control_request","request_id":"req-danger","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf /tmp/test"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_PLAN_TOOLS") {
        emit(r#"{"type":"control_request","request_id":"req-read","request":{"subtype":"can_use_tool","tool_name":"Read","input":{"file_path":"a.txt"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("READ:{resp}\n"));
        }
        emit(r#"{"type":"control_request","request_id":"req-edit","request":{"subtype":"can_use_tool","tool_name":"Edit","input":{"file_path":"a.txt"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("EDIT:{resp}\n"));
        }
        emit(r#"{"type":"control_request","request_id":"req-fetch","request":{"subtype":"can_use_tool","tool_name":"WebFetch","input":{"url":"https://example.com"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("FETCH:{resp}\n"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_ASK_USER_SINGLE") {
        emit(r#"{"type":"control_request","request_id":"req-ask-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"header":"Env","question":"Which target?","options":[{"label":"Staging","description":"Test env"},{"label":"Prod","description":"Live env"}],"multiSelect":false}]}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_ASK_USER_MULTI") {
        emit(r#"{"type":"control_request","request_id":"req-ask-multi","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"header":"Step 1","question":"Pick framework?","options":[{"label":"Actix"},{"label":"Axum"}]},{"question":"Enter port number?"}]}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_HANG_AFTER_REQUEST") {
        emit(r#"{"type":"control_request","request_id":"req-hang","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"sleep 10"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_UNKNOWN_SUBTYPE") {
        emit(r#"{"type":"control_request","request_id":"req-unknown","request":{"subtype":"future_hook_callback","payload":{"k":"v"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_CANCEL_INFLIGHT") {
        emit(r#"{"type":"control_request","request_id":"req-cancel-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo wait"}}}"#);
        std::thread::sleep(std::time::Duration::from_millis(120));
        emit(r#"{"type":"control_cancel_request","request_id":"req-cancel-1"}"#);
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_ASK_USER_EMPTY") {
        emit(r#"{"type":"control_request","request_id":"req-ask-empty","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"   "}]}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("CTRL_ASK_USER_RAW_KEY_AND_EXTRA") {
        emit(r#"{"type":"control_request","request_id":"req-ask-raw","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"  Pick env?  ","options":[{"label":"Dev"},{"label":"Prod"}]}],"metadata":{"source":"cli"}}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":5,"output_tokens":2}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("BG_GRANDCHILD_INHERIT_PIPES") {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .arg("--grandchild-hold-pipes")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit())
                .spawn();
        }
        emit_text("spawned grandchild");
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":10,"output_tokens":4}}"#);
        return;
    }

    if first.contains("BG_RESUME_WITH_CONTROL_REQUEST") {
        emit(r#"{"type":"assistant","session_id":"ctrl-sess-1","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-bg-1","name":"Bash","input":{"command":"sleep 1","run_in_background":true}}]}}"#);
        emit(r#"{"type":"user","session_id":"ctrl-sess-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-bg-1","is_error":false,"content":"Command running in background with ID: bg-task-42"}]}}"#);
        emit_text("started bg task\n");
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":10,"output_tokens":5}}"#);
        // 短い POST_RESULT_EXIT_GRACE を超えても誤殺されず待機し続けることを検証する。
        std::thread::sleep(std::time::Duration::from_millis(250));
        emit(r#"{"type":"user","session_id":"ctrl-sess-1","message":{"role":"user","content":"<task-notification><task-id>bg-task-42</task-id><status>completed</status></task-notification>"}}"#);
        emit(r#"{"type":"control_request","request_id":"req-after-bg","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo resumed"}}}"#);
        if let Some(resp) = read_next_line(&mut lines) {
            emit_text(&format!("RESUMED_RESP:{resp}"));
        }
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":20,"output_tokens":8}}"#);
        wait_stdin_eof(&mut lines);
        return;
    }

    if first.contains("BG_HANG_AFTER_RESULT_NO_PENDING") {
        emit_text("done before hang");
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":8,"output_tokens":3}}"#);
        std::thread::sleep(std::time::Duration::from_secs(10));
        return;
    }

    if first.contains("BG_IDLE_TIMEOUT_SAFETY") {
        emit(r#"{"type":"assistant","session_id":"ctrl-sess-1","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-bg-idle","name":"Bash","input":{"command":"sleep 10","run_in_background":true}}]}}"#);
        emit(r#"{"type":"user","session_id":"ctrl-sess-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-bg-idle","is_error":false,"content":"Command running in background with ID: bg-orphan-1"}]}}"#);
        emit_text("bg orphan started");
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":9,"output_tokens":3}}"#);
        std::thread::sleep(std::time::Duration::from_secs(10));
        return;
    }

    if first.contains("BG_GRANDCHILD_SPAM_STDOUT") {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .arg("--grandchild-spam-stdout")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit())
                .spawn();
        }
        emit_text("spawned spamming grandchild");
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":10,"output_tokens":4}}"#);
        return;
    }

    if first.contains("BG_HANG_WITH_NOISE_AFTER_RESULT") {
        emit_text("done before noise");
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":8,"output_tokens":3}}"#);
        let start = std::time::Instant::now();
        let mut i = 0u64;
        while start.elapsed() < std::time::Duration::from_secs(5) {
            emit(&format!("noise log line {i}"));
            i += 1;
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        return;
    }

    if first.contains("BG_EOF_WITH_PENDING_HANG") {
        emit(r#"{"type":"assistant","session_id":"ctrl-sess-1","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-bg-eof","name":"Bash","input":{"command":"sleep 10","run_in_background":true}}]}}"#);
        emit(r#"{"type":"user","session_id":"ctrl-sess-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-bg-eof","is_error":false,"content":"Command running in background with ID: bg-eof-1"}]}}"#);
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":false,"usage":{"input_tokens":7,"output_tokens":2}}"#);
        close_stdout_handle();
        std::thread::sleep(std::time::Duration::from_secs(10));
        return;
    }

    if first.contains("BG_ERROR_RESULT_WITH_PENDING") {
        emit(r#"{"type":"assistant","session_id":"ctrl-sess-1","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-bg-err","name":"Bash","input":{"command":"sleep 10","run_in_background":true}}]}}"#);
        emit(r#"{"type":"user","session_id":"ctrl-sess-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-bg-err","is_error":false,"content":"Command running in background with ID: bg-err-1"}]}}"#);
        emit(r#"{"type":"result","session_id":"ctrl-sess-1","is_error":true,"errors":["upstream api error"]}"#);
        wait_stdin_eof(&mut lines);
    }
}
"##;

    fn compile_control_mock_cli(tag: &str) -> (PathBuf, PathBuf) {
        let out_dir = std::env::temp_dir().join(format!(
            "nexum-claude-ctrl-test-{tag}-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
        ));
        std::fs::create_dir_all(&out_dir).expect("create temp dir for control mock cli");
        let src_path = out_dir.join("mock_control_cli.rs");
        std::fs::write(&src_path, MOCK_CONTROL_CLI_SRC).expect("write mock control cli source");
        let bin_name = if cfg!(windows) {
            "mock_control_cli.exe"
        } else {
            "mock_control_cli"
        };
        let out_bin = out_dir.join(bin_name);
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
        let output = std::process::Command::new(rustc)
            .arg("--edition")
            .arg("2021")
            .arg(&src_path)
            .arg("-o")
            .arg(&out_bin)
            .output()
            .expect("invoke rustc for control mock cli");
        assert!(
            output.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        (out_dir, out_bin)
    }

    async fn recv_until_attention(
        rx: &mut mpsc::Receiver<NormalizedAgentEvent>,
    ) -> (
        String,
        Option<AttentionKind>,
        Option<String>,
        Vec<AttentionOption>,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if let NormalizedAgentEvent::AttentionRequired {
                attention_id,
                kind,
                title,
                options,
                ..
            } = ev
            {
                return (attention_id, kind, title, options);
            }
        }
        panic!("timed out waiting for AttentionRequired");
    }

    async fn collect_turn_text_and_stop(
        rx: &mut mpsc::Receiver<NormalizedAgentEvent>,
        expected_turn_id: &str,
    ) -> (String, TurnStopReason, usize) {
        let mut text = String::new();
        let mut attention_count = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::TextDelta { delta, .. } => text.push_str(&delta),
                NormalizedAgentEvent::AttentionRequired { .. } => attention_count += 1,
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } if turn_id == expected_turn_id => {
                    return (text, stop_reason, attention_count);
                }
                _ => {}
            }
        }
        panic!("timed out waiting for TurnFinished({expected_turn_id})");
    }

    #[tokio::test]
    async fn claude_control_requestのtool_approvalでapproveとdenyと未知idエラーが正しく動作する() {
        let (tmp_dir, bin) = compile_control_mock_cli("tool-approve-deny");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-test",
            "Claude Ctrl Test",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_1".to_owned(),
                    driver_id: "claude-ctrl-test".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 未知 attention_id は InvalidState を返し 409 判定互換メッセージを含む
        let missing_err = session
            .resolve_attention("att_nonexistent", AttentionDecision::Approve)
            .await
            .expect_err("unknown attention_id must error");
        assert!(matches!(missing_err, DriverError::InvalidState(_)));
        assert!(
            missing_err.to_string().contains("no pending"),
            "unexpected missing error: {missing_err}"
        );

        // ターン 1: Approve
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_approve".to_owned(),
                prompt: "CTRL_TOOL_APPROVAL_ONCE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_approve");

        let (att_id, kind, title, options) = recv_until_attention(&mut rx).await;
        assert_eq!(kind, Some(AttentionKind::ToolApproval));
        assert!(title.as_deref().unwrap_or_default().contains("Bash"));
        assert_eq!(options.len(), 3);
        assert_eq!(options[0].option_id, "approve");
        assert_eq!(options[1].option_id, "approve_always");
        assert_eq!(options[2].option_id, "deny");

        session
            .resolve_attention(&att_id, AttentionDecision::Approve)
            .await
            .expect("resolve approve");

        let (text1, stop1, _) = collect_turn_text_and_stop(&mut rx, "turn_approve").await;
        assert_eq!(stop1, TurnStopReason::Completed);
        let resp1_json: Value =
            serde_json::from_str(text1.strip_prefix("RESP:").expect("RESP: prefix in turn 1"))
                .expect("parse control_response 1");
        assert_eq!(resp1_json["type"], "control_response");
        assert_eq!(resp1_json["response"]["subtype"], "success");
        assert_eq!(resp1_json["response"]["request_id"], "req-once");
        assert_eq!(resp1_json["response"]["response"]["behavior"], "allow");
        assert_eq!(
            resp1_json["response"]["response"]["updatedInput"]["command"],
            "echo hello"
        );

        // ターン 2: Deny
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_deny".to_owned(),
                prompt: "CTRL_TOOL_APPROVAL_ONCE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_deny");

        let (att_id2, kind2, _, _) = recv_until_attention(&mut rx).await;
        assert_eq!(kind2, Some(AttentionKind::ToolApproval));
        session
            .resolve_attention(
                &att_id2,
                AttentionDecision::Deny {
                    reason: Some("blocked by policy".to_owned()),
                },
            )
            .await
            .expect("resolve deny");

        let (text2, stop2, _) = collect_turn_text_and_stop(&mut rx, "turn_deny").await;
        assert_eq!(stop2, TurnStopReason::Completed);
        let resp2_json: Value =
            serde_json::from_str(text2.strip_prefix("RESP:").expect("RESP: prefix in turn 2"))
                .expect("parse control_response 2");
        assert_eq!(resp2_json["response"]["response"]["behavior"], "deny");
        assert_eq!(
            resp2_json["response"]["response"]["message"],
            "blocked by policy"
        );

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn claude_approve_alwaysがセッション内で記憶され危険コマンドは再確認される() {
        let (tmp_dir, bin) = compile_control_mock_cli("approve-always");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-always",
            "Claude Ctrl Always",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_always".to_owned(),
                    driver_id: "claude-ctrl-always".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1 ターン目: 1 回目を approve_always で承認すると 2 回目は自動承認される
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_always_1".to_owned(),
                prompt: "CTRL_TOOL_APPROVAL_TWICE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_always_1");

        let (att_id, _, _, _) = recv_until_attention(&mut rx).await;
        session
            .resolve_attention(
                &att_id,
                AttentionDecision::SelectOption {
                    option_id: "approve_always".to_owned(),
                },
            )
            .await
            .expect("resolve approve_always");

        let (text1, stop1, extra_att1) = collect_turn_text_and_stop(&mut rx, "turn_always_1").await;
        assert_eq!(stop1, TurnStopReason::Completed);
        assert_eq!(extra_att1, 0, "second Bash call must auto-approve");
        assert!(text1.contains("RESP1:") && text1.contains("RESP2:"));

        // 2 ターン目: 通常の Bash はセッション記憶により自動承認される
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_always_2".to_owned(),
                prompt: "CTRL_TOOL_APPROVAL_ONCE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_always_2");

        let (text2, stop2, att2) = collect_turn_text_and_stop(&mut rx, "turn_always_2").await;
        assert_eq!(stop2, TurnStopReason::Completed);
        assert_eq!(att2, 0, "subsequent safe Bash turn must auto-approve");
        assert!(text2.contains(r#""behavior":"allow""#));

        // 3 ターン目: 危険コマンドは approve_always 済みでも必ず確認を求める
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_danger".to_owned(),
                prompt: "CTRL_DANGEROUS_BASH".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_danger");

        let (danger_att, kind, _, danger_options) = recv_until_attention(&mut rx).await;
        assert_eq!(kind, Some(AttentionKind::ToolApproval));
        assert_eq!(danger_options.len(), 2);
        assert_eq!(danger_options[0].option_id, "approve");
        assert_eq!(danger_options[1].option_id, "deny");
        assert!(
            !danger_options
                .iter()
                .any(|o| o.tone == AttentionOptionTone::ApproveAlways)
        );
        session
            .resolve_attention(&danger_att, AttentionDecision::Deny { reason: None })
            .await
            .expect("deny dangerous bash");

        let (text3, stop3, _) = collect_turn_text_and_stop(&mut rx, "turn_danger").await;
        assert_eq!(stop3, TurnStopReason::Completed);
        assert!(text3.contains(r#""behavior":"deny""#));

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn claude_ask_user_questionがfull_accessでも単一および複数質問をinbox経由で回答返却する()
    {
        let (tmp_dir, bin) = compile_control_mock_cli("ask-user-question");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-ask",
            "Claude Ctrl Ask",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_ask".to_owned(),
                    driver_id: "claude-ctrl-ask".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::FullAccess,
                },
                tx,
            )
            .await
            .expect("start session");

        // 単一質問 + FullAccess でも必ず AttentionRequired(ClarificationQuestion) が発火する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_single".to_owned(),
                prompt: "CTRL_ASK_USER_SINGLE".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_single");

        let (att_id, kind, title, options) = recv_until_attention(&mut rx).await;
        assert_eq!(kind, Some(AttentionKind::ClarificationQuestion));
        assert_eq!(title.as_deref(), Some("Env: Which target?"));
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].option_id, "opt_1");
        assert_eq!(options[0].label, "Staging");
        assert_eq!(options[0].tone, AttentionOptionTone::Neutral);
        assert_eq!(options[1].option_id, "opt_2");
        assert_eq!(options[1].label, "Prod");

        session
            .resolve_attention(
                &att_id,
                AttentionDecision::SelectOption {
                    option_id: "opt_2".to_owned(),
                },
            )
            .await
            .expect("select opt_2");

        let (text1, stop1, _) = collect_turn_text_and_stop(&mut rx, "turn_ask_single").await;
        assert_eq!(stop1, TurnStopReason::Completed);
        let resp1: Value = serde_json::from_str(
            text1
                .strip_prefix("RESP:")
                .expect("RESP: prefix in single ask"),
        )
        .expect("parse single ask response");
        assert_eq!(resp1["response"]["response"]["behavior"], "allow");
        assert_eq!(
            resp1["response"]["response"]["updatedInput"]["answers"]["Which target?"],
            "Prod"
        );
        assert!(
            resp1["response"]["response"]["updatedInput"]["questions"]
                .as_array()
                .is_some_and(|arr| arr.len() == 1)
        );

        // 複数質問: SelectOption + TextResponse
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_multi".to_owned(),
                prompt: "CTRL_ASK_USER_MULTI".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_multi");

        let (att_q1, kind_q1, title_q1, opts_q1) = recv_until_attention(&mut rx).await;
        assert_eq!(kind_q1, Some(AttentionKind::ClarificationQuestion));
        assert_eq!(title_q1.as_deref(), Some("Step 1: Pick framework?"));
        assert_eq!(opts_q1.len(), 2);
        session
            .resolve_attention(
                &att_q1,
                AttentionDecision::SelectOption {
                    option_id: "opt_2".to_owned(),
                },
            )
            .await
            .expect("answer q1");

        let (att_q2, kind_q2, title_q2, opts_q2) = recv_until_attention(&mut rx).await;
        assert_eq!(kind_q2, Some(AttentionKind::ClarificationQuestion));
        assert_eq!(title_q2.as_deref(), Some("Enter port number?"));
        assert!(opts_q2.is_empty());
        session
            .resolve_attention(
                &att_q2,
                AttentionDecision::TextResponse {
                    text: "8080".to_owned(),
                },
            )
            .await
            .expect("answer q2");

        let (text2, stop2, _) = collect_turn_text_and_stop(&mut rx, "turn_ask_multi").await;
        assert_eq!(stop2, TurnStopReason::Completed);
        let resp2: Value = serde_json::from_str(
            text2
                .strip_prefix("RESP:")
                .expect("RESP: prefix in multi ask"),
        )
        .expect("parse multi ask response");
        assert_eq!(resp2["response"]["response"]["behavior"], "allow");
        assert_eq!(
            resp2["response"]["response"]["updatedInput"]["answers"]["Pick framework?"],
            "Axum"
        );
        assert_eq!(
            resp2["response"]["response"]["updatedInput"]["answers"]["Enter port number?"],
            "8080"
        );

        // 質問を Deny すると behavior: "deny" が返却される
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_deny".to_owned(),
                prompt: "CTRL_ASK_USER_SINGLE".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_deny");

        let (att_deny, _, _, _) = recv_until_attention(&mut rx).await;
        session
            .resolve_attention(
                &att_deny,
                AttentionDecision::Deny {
                    reason: Some("skip question".to_owned()),
                },
            )
            .await
            .expect("deny question");

        let (text3, stop3, _) = collect_turn_text_and_stop(&mut rx, "turn_ask_deny").await;
        assert_eq!(stop3, TurnStopReason::Completed);
        let resp3: Value = serde_json::from_str(
            text3
                .strip_prefix("RESP:")
                .expect("RESP: prefix in deny ask"),
        )
        .expect("parse deny ask response");
        assert_eq!(resp3["response"]["response"]["behavior"], "deny");
        assert_eq!(resp3["response"]["response"]["message"], "skip question");

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn claude_control_autoとplanモードの自動許可と自動拒否と確認動作を検証する() {
        let (tmp_dir, bin) = compile_control_mock_cli("auto-plan-modes");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-modes",
            "Claude Ctrl Modes",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_modes".to_owned(),
                    driver_id: "claude-ctrl-modes".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::Auto,
                },
                tx,
            )
            .await
            .expect("start session");

        // Auto モード: 通常 Bash は自動許可
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_auto_safe".to_owned(),
                prompt: "CTRL_TOOL_APPROVAL_ONCE".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_auto_safe");
        let (text_auto, stop_auto, att_auto) =
            collect_turn_text_and_stop(&mut rx, "turn_auto_safe").await;
        assert_eq!(stop_auto, TurnStopReason::Completed);
        assert_eq!(att_auto, 0);
        assert!(text_auto.contains(r#""behavior":"allow""#));

        // Plan モード: Read 自動許可、Edit 自動拒否、WebFetch のみユーザー確認
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_plan".to_owned(),
                prompt: "CTRL_PLAN_TOOLS".to_owned(),
                permission_mode: PermissionMode::Plan,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_plan");

        // Read / Edit の自動応答テキストが AttentionRequired より先に届くため蓄積しながら待機する
        let mut plan_text_before_att = String::new();
        let (att_fetch, kind_fetch, title_fetch, options_fetch) = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut found = None;
            while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                match ev {
                    NormalizedAgentEvent::TextDelta { delta, .. } => {
                        plan_text_before_att.push_str(&delta);
                    }
                    NormalizedAgentEvent::AttentionRequired {
                        attention_id,
                        kind,
                        title,
                        options,
                        ..
                    } => {
                        found = Some((attention_id, kind, title, options));
                        break;
                    }
                    _ => {}
                }
            }
            found.expect("expected WebFetch AttentionRequired")
        };
        assert_eq!(kind_fetch, Some(AttentionKind::ToolApproval));
        assert_eq!(options_fetch.len(), 2);
        assert_eq!(options_fetch[0].option_id, "approve");
        assert_eq!(options_fetch[1].option_id, "deny");
        assert!(
            !options_fetch
                .iter()
                .any(|o| o.tone == AttentionOptionTone::ApproveAlways)
        );
        assert!(
            title_fetch
                .as_deref()
                .unwrap_or_default()
                .contains("WebFetch")
        );
        session
            .resolve_attention(&att_fetch, AttentionDecision::Approve)
            .await
            .expect("approve WebFetch");

        let (text_plan_after, stop_plan, extra_att) =
            collect_turn_text_and_stop(&mut rx, "turn_plan").await;
        assert_eq!(stop_plan, TurnStopReason::Completed);
        assert_eq!(extra_att, 0);
        let text_plan = format!("{plan_text_before_att}{text_plan_after}");
        let mut lines = text_plan.lines();
        let read_line = lines.next().expect("READ line");
        let edit_line = lines.next().expect("EDIT line");
        let fetch_line = lines.next().expect("FETCH line");
        assert!(read_line.starts_with("READ:") && read_line.contains(r#""behavior":"allow""#));
        assert!(edit_line.starts_with("EDIT:") && edit_line.contains(r#""behavior":"deny""#));
        assert!(fetch_line.starts_with("FETCH:") && fetch_line.contains(r#""behavior":"allow""#));

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn claude_controlのタイムアウトとcancel_turnとshutdownがリークなく後始末される() {
        let (tmp_dir, bin) = compile_control_mock_cli("timeout-cancel-shutdown");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-cleanup",
            "Claude Ctrl Cleanup",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_permission_timeout(Duration::from_millis(120));

        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_cleanup".to_owned(),
                    driver_id: "claude-ctrl-cleanup".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1. タイムアウト: 未応答のまま放置すると deny が返りターンが正常終了する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_timeout".to_owned(),
                prompt: "CTRL_HANG_AFTER_REQUEST".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_timeout");

        let (timeout_att_id, _, _, _) = recv_until_attention(&mut rx).await;
        let (text_to, stop_to, _) = collect_turn_text_and_stop(&mut rx, "turn_timeout").await;
        assert_eq!(stop_to, TurnStopReason::Completed);
        assert!(text_to.contains(r#""behavior":"deny""#));
        assert!(text_to.contains("timed out"));
        assert!(
            session
                .resolve_attention(&timeout_att_id, AttentionDecision::Approve)
                .await
                .is_err(),
            "timed out attention must be removed from pending map"
        );

        // 2. cancel_turn: 長めのタイムアウトで承認待ち中にキャンセルしても即解放される
        let driver_long = ClaudeCliDriver::new(
            "claude-ctrl-cancel",
            "Claude Ctrl Cancel",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_permission_timeout(Duration::from_secs(60));
        let (tx2, mut rx2) = mpsc::channel(64);
        let session2 = driver_long
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_cancel".to_owned(),
                    driver_id: "claude-ctrl-cancel".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx2,
            )
            .await
            .expect("start session2");

        session2
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_cancel_wait".to_owned(),
                prompt: "CTRL_HANG_AFTER_REQUEST".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_cancel_wait");

        let (cancel_att_id, _, _, _) = recv_until_attention(&mut rx2).await;
        session2.cancel_turn().await.expect("cancel_turn");
        assert!(session2.tracked_pids().is_empty());
        assert!(
            session2
                .resolve_attention(&cancel_att_id, AttentionDecision::Approve)
                .await
                .is_err(),
            "cancelled attention must be drained"
        );

        // 3. shutdown: 承認待ち中に shutdown してもハングせず子プロセスを回収する
        session2
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_shutdown_wait".to_owned(),
                prompt: "CTRL_HANG_AFTER_REQUEST".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_shutdown_wait");

        let (shutdown_att_id, _, _, _) = recv_until_attention(&mut rx2).await;
        session2.shutdown().await.expect("shutdown session2");
        assert!(session2.tracked_pids().is_empty());
        assert!(
            session2
                .resolve_attention(&shutdown_att_id, AttentionDecision::Approve)
                .await
                .is_err(),
            "shutdown attention must be drained"
        );

        session.shutdown().await.expect("shutdown session");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn claude_未知control_requestのsubtypeエラー応答とcontrol_cancel_requestが正常動作する() {
        let (tmp_dir, bin) = compile_control_mock_cli("unknown-subtype-and-cancel");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-proto",
            "Claude Ctrl Proto",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_proto".to_owned(),
                    driver_id: "claude-ctrl-proto".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1. 未知 subtype は subtype: "error" の control_response を返しターンが正常完了する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_unknown_subtype".to_owned(),
                prompt: "CTRL_UNKNOWN_SUBTYPE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_unknown_subtype");

        let (text_unknown, stop_unknown, att_unknown) =
            collect_turn_text_and_stop(&mut rx, "turn_unknown_subtype").await;
        assert_eq!(stop_unknown, TurnStopReason::Completed);
        assert_eq!(att_unknown, 0);
        let resp_unknown: Value = serde_json::from_str(
            text_unknown
                .strip_prefix("RESP:")
                .expect("RESP: prefix in unknown subtype"),
        )
        .expect("parse unknown subtype response");
        assert_eq!(resp_unknown["type"], "control_response");
        assert_eq!(resp_unknown["response"]["subtype"], "error");
        assert_eq!(resp_unknown["response"]["request_id"], "req-unknown");
        assert!(
            resp_unknown["response"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("future_hook_callback")
        );

        // 2. control_cancel_request で待機中の権限要求がクリーンに中断・除去される
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_cancel_inflight".to_owned(),
                prompt: "CTRL_CANCEL_INFLIGHT".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_cancel_inflight");

        let (cancelled_att_id, kind, _, _) = recv_until_attention(&mut rx).await;
        assert_eq!(kind, Some(AttentionKind::ToolApproval));
        let (_, stop_cancel, _) = collect_turn_text_and_stop(&mut rx, "turn_cancel_inflight").await;
        assert_eq!(stop_cancel, TurnStopReason::Completed);

        let err = session
            .resolve_attention(&cancelled_att_id, AttentionDecision::Approve)
            .await
            .expect_err("cancelled request must be removed from pending map");
        assert!(
            err.to_string().contains("no pending"),
            "unexpected error after control_cancel_request: {err}"
        );

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn claude_ask_user_questionの境界ケースとrawキー保持とフォールバック応答を検証する() {
        let (tmp_dir, bin) = compile_control_mock_cli("ask-user-edge-cases");
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-ask-edge",
            "Claude Ctrl Ask Edge",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_ask_edge".to_owned(),
                    driver_id: "claude-ctrl-ask-edge".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::FullAccess,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1. 空の質問テキストは AttentionRequired を出さずに deny を返す
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_empty".to_owned(),
                prompt: "CTRL_ASK_USER_EMPTY".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_empty");

        let (text_empty, stop_empty, att_empty) =
            collect_turn_text_and_stop(&mut rx, "turn_ask_empty").await;
        assert_eq!(stop_empty, TurnStopReason::Completed);
        assert_eq!(att_empty, 0);
        let resp_empty: Value = serde_json::from_str(
            text_empty
                .strip_prefix("RESP:")
                .expect("RESP: prefix in empty ask"),
        )
        .expect("parse empty ask response");
        assert_eq!(resp_empty["response"]["response"]["behavior"], "deny");

        // 2. 前後空白付き質問の raw キー保持、追加 input フィールド保持、ヘッダーなし単一質問の description=None、Approve フォールバック
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_raw".to_owned(),
                prompt: "CTRL_ASK_USER_RAW_KEY_AND_EXTRA".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_raw");

        let (raw_att_id, raw_title, raw_desc) = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut found = None;
            while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                if let NormalizedAgentEvent::AttentionRequired {
                    attention_id,
                    title,
                    description,
                    ..
                } = ev
                {
                    found = Some((attention_id, title, description));
                    break;
                }
            }
            found.expect("expected raw ask AttentionRequired")
        };
        assert_eq!(raw_title.as_deref(), Some("Pick env?"));
        assert_eq!(
            raw_desc, None,
            "single question without header and !multi_select must omit duplicate description"
        );
        session
            .resolve_attention(&raw_att_id, AttentionDecision::Approve)
            .await
            .expect("approve fallback");

        let (text_raw, stop_raw, _) = collect_turn_text_and_stop(&mut rx, "turn_ask_raw").await;
        assert_eq!(stop_raw, TurnStopReason::Completed);
        let resp_raw: Value = serde_json::from_str(
            text_raw
                .strip_prefix("RESP:")
                .expect("RESP: prefix in raw ask"),
        )
        .expect("parse raw ask response");
        assert_eq!(resp_raw["response"]["response"]["behavior"], "allow");
        assert_eq!(
            resp_raw["response"]["response"]["updatedInput"]["answers"]["  Pick env?  "],
            "Dev"
        );
        assert_eq!(
            resp_raw["response"]["response"]["updatedInput"]["metadata"]["source"],
            "cli"
        );

        // 3. 複数質問の途中 Deny で全体が deny となる
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_mid_deny".to_owned(),
                prompt: "CTRL_ASK_USER_MULTI".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_mid_deny");

        let (att_q1, _, _, _) = recv_until_attention(&mut rx).await;
        session
            .resolve_attention(&att_q1, AttentionDecision::ApproveAlways)
            .await
            .expect("approve_always fallback on q1");

        let (att_q2, _, _, _) = recv_until_attention(&mut rx).await;
        session
            .resolve_attention(
                &att_q2,
                AttentionDecision::Deny {
                    reason: Some("aborted on q2".to_owned()),
                },
            )
            .await
            .expect("deny q2");

        let (text_mid_deny, stop_mid_deny, _) =
            collect_turn_text_and_stop(&mut rx, "turn_ask_mid_deny").await;
        assert_eq!(stop_mid_deny, TurnStopReason::Completed);
        let resp_mid_deny: Value = serde_json::from_str(
            text_mid_deny
                .strip_prefix("RESP:")
                .expect("RESP: prefix in mid deny"),
        )
        .expect("parse mid deny response");
        assert_eq!(resp_mid_deny["response"]["response"]["behavior"], "deny");
        assert_eq!(
            resp_mid_deny["response"]["response"]["message"],
            "aborted on q2"
        );

        // 4. 選択肢なし質問への ApproveAlways フォールバックは "yes" を返す
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_ask_approve_always_fallback".to_owned(),
                prompt: "CTRL_ASK_USER_MULTI".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_ask_approve_always_fallback");

        let (fb_q1, _, _, _) = recv_until_attention(&mut rx).await;
        session
            .resolve_attention(&fb_q1, AttentionDecision::Approve)
            .await
            .expect("approve q1");
        let (fb_q2, _, _, _) = recv_until_attention(&mut rx).await;
        session
            .resolve_attention(&fb_q2, AttentionDecision::ApproveAlways)
            .await
            .expect("approve_always q2");

        let (text_fb, stop_fb, _) =
            collect_turn_text_and_stop(&mut rx, "turn_ask_approve_always_fallback").await;
        assert_eq!(stop_fb, TurnStopReason::Completed);
        let resp_fb: Value = serde_json::from_str(
            text_fb
                .strip_prefix("RESP:")
                .expect("RESP: prefix in fallback"),
        )
        .expect("parse fallback response");
        assert_eq!(
            resp_fb["response"]["response"]["updatedInput"]["answers"]["Pick framework?"],
            "Actix"
        );
        assert_eq!(
            resp_fb["response"]["response"]["updatedInput"]["answers"]["Enter port number?"],
            "yes"
        );

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn 単一質問でも文字列の選択肢と複数選択を保持する() {
        let (_, questions) = parse_ask_user_questions(
            &serde_json::json!({"question":"Q","multiSelect":true,"options":["A","B"]}),
        );
        assert!(questions[0].multi_select);
        assert_eq!(questions[0].options[1].label, "B");
    }

    #[tokio::test]
    async fn resolve_attentionの未検出およびクローズ済みエラーメッセージが409判定に適合する() {
        let (event_tx, _event_rx) = mpsc::channel(8);
        let pending_attentions: PendingAttentionMap =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (closed_tx, closed_rx) = oneshot::channel::<AttentionDecision>();
        drop(closed_rx);
        pending_attentions
            .lock()
            .expect("lock pending_attentions")
            .insert(
                "att_closed".to_owned(),
                PendingAttentionEntry {
                    turn_seq: 1,
                    tx: closed_tx,
                },
            );

        let session = ClaudeLiveSession {
            config: ClaudeSessionConfig {
                driver_id: "claude-err-msg".to_owned(),
                default_command: "claude".to_owned(),
                args: Vec::new(),
                auth_layer: AuthLayer::PlanCli,
                default_home_dir_env: None,
                runtime_override: Arc::new(RwLock::new(DriverRuntimeOverride::default())),
            },
            working_dir: std::env::temp_dir(),
            model_override: None,
            reasoning_effort: None,
            external_session_id: Arc::new(RwLock::new(None)),
            announced_external_session_id: Arc::new(Mutex::new(None)),
            event_tx,
            active_child_pid: Arc::new(AtomicU32::new(0)),
            permission_timeout: DEFAULT_PERMISSION_TIMEOUT,
            post_result_exit_grace: DEFAULT_POST_RESULT_EXIT_GRACE,
            post_result_bg_idle_timeout: DEFAULT_POST_RESULT_BG_IDLE_TIMEOUT,
            pending_attentions,
            approved_always_tools: Arc::new(std::sync::Mutex::new(HashSet::new())),
            is_shutting_down: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(ClaudeSessionState {
                is_shutdown: false,
                pending_fork_session: false,
                next_turn_seq: 1,
                active_turn: None,
            })),
        };

        let missing_err = session
            .resolve_attention("att_missing", AttentionDecision::Approve)
            .await
            .expect_err("missing attention must fail");
        assert!(matches!(missing_err, DriverError::InvalidState(_)));
        assert!(
            missing_err.to_string().contains("no pending"),
            "unexpected missing message: {missing_err}"
        );

        let closed_err = session
            .resolve_attention("att_closed", AttentionDecision::Approve)
            .await
            .expect_err("closed attention must fail");
        assert!(matches!(closed_err, DriverError::InvalidState(_)));
        assert!(
            closed_err.to_string().contains("no longer waiting"),
            "unexpected closed message: {closed_err}"
        );
    }

    #[tokio::test]
    async fn claude_control既定タイムアウトは無制限で回答まで待機しキャンセルで即時解放される() {
        assert!(
            DEFAULT_PERMISSION_TIMEOUT.is_none(),
            "default permission timeout must be None so user questions do not auto-close"
        );

        let (tmp_dir, bin) = compile_control_mock_cli("no-default-timeout");
        // with_permission_timeout を呼ばない既定構成（None）を使用する
        let driver = ClaudeCliDriver::new(
            "claude-ctrl-no-timeout",
            "Claude Ctrl No Timeout",
            bin.to_string_lossy().into_owned(),
            vec![],
        );

        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_ctrl_no_timeout".to_owned(),
                    driver_id: "claude-ctrl-no-timeout".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_wait".to_owned(),
                prompt: "CTRL_HANG_AFTER_REQUEST".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn");

        let (att_id, _, _, _) = recv_until_attention(&mut rx).await;
        // 待機中に勝手にタイムアウトせず、回答で解決できること
        tokio::time::sleep(Duration::from_millis(80)).await;
        session
            .resolve_attention(&att_id, AttentionDecision::Approve)
            .await
            .expect("resolve attention after wait");
        let (text, stop, _) = collect_turn_text_and_stop(&mut rx, "turn_wait").await;
        assert_eq!(stop, TurnStopReason::Completed);
        assert!(text.contains(r#""behavior":"allow""#));

        // 2 ターン目: タイムアウト無制限のまま待機中に cancel_turn() で即時解放されること
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_wait_cancel".to_owned(),
                prompt: "CTRL_HANG_AFTER_REQUEST".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_wait_cancel");

        let (cancel_att_id, _, _, _) = recv_until_attention(&mut rx).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        session.cancel_turn().await.expect("cancel_turn");
        let (_, cancel_stop, _) = collect_turn_text_and_stop(&mut rx, "turn_wait_cancel").await;
        assert_eq!(cancel_stop, TurnStopReason::Cancelled);
        assert!(
            session
                .resolve_attention(&cancel_att_id, AttentionDecision::Approve)
                .await
                .is_err(),
            "cancelled attention must be removed from pending map"
        );

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn turn_parse_stateがバックグラウンドタスクの登録と各種完了経路と復帰リセットを正しく追跡する()
     {
        let (tx, _rx) = mpsc::channel(64);
        let mut state = TurnParseState::default();
        let ext_id = Arc::new(RwLock::new(None));
        let announced = Arc::new(Mutex::new(None));

        // 1. ストリーミング経由の Bash(run_in_background: true) → ID 抽出登録
        let frames = [
            serde_json::json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "tool_use", "id": "call-1", "name": "Bash", "input": {} }
                }
            }),
            serde_json::json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": r#"{"command":"echo hi","run_in_background":true}"# }
                }
            }),
            serde_json::json!({
                "type": "stream_event",
                "event": { "type": "content_block_stop", "index": 0 }
            }),
            serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-1",
                        "is_error": false,
                        "content": "Command running in background with ID: bash-bg-1"
                    }]
                }
            }),
            // 2. Agent(run_in_background: true) → agentId 抽出
            serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-2",
                        "name": "Agent",
                        "input": { "prompt": "work", "run_in_background": true }
                    }]
                }
            }),
            serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-2",
                        "is_error": false,
                        "content": "Subagent launched. agentId: agent-bg-2"
                    }]
                }
            }),
            // 3. Task(run_in_background: true) → ID 抽出不能時は匿名カウンタ
            serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-3",
                        "name": "Task",
                        "input": { "description": "anon", "run_in_background": true }
                    }]
                }
            }),
            serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-3",
                        "is_error": false,
                        "content": "Started in background."
                    }]
                }
            }),
            // 4. is_error == true の tool_result は登録されない
            serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-4",
                        "name": "PowerShell",
                        "input": { "command": "fail", "run_in_background": true }
                    }]
                }
            }),
            serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-4",
                        "is_error": true,
                        "content": "Command running in background with ID: should-not-register"
                    }]
                }
            }),
        ];

        for frame in &frames {
            process_stream_json_line(frame, "turn-bg", &mut state, &tx, &ext_id, &announced, true)
                .await;
        }
        assert!(state.has_pending_bg_tasks());
        assert!(state.pending_bg_task_ids.contains("bash-bg-1"));
        assert!(state.pending_bg_task_ids.contains("agent-bg-2"));
        assert!(!state.pending_bg_task_ids.contains("should-not-register"));
        assert_eq!(state.pending_bg_anon_count, 1);

        // 5. type: "user" トップレベル tool_use_result からの ID 抽出フォールバック
        process_stream_json_line(
            &serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-5",
                        "name": "Bash",
                        "input": { "command": "echo top", "run_in_background": true }
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "tool_use_result": { "backgroundTaskId": "top-bg-5" },
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-5",
                        "is_error": false,
                        "content": "launched"
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(state.pending_bg_task_ids.contains("top-bg-5"));

        // 1 回目 result 受信後に非活動系 stream_event（ping / message_stop / content_block_stop）は result をリセットしない
        process_stream_json_line(
            &serde_json::json!({ "type": "result", "is_error": false }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(state.result_received);
        for noise_type in ["ping", "message_stop", "content_block_stop"] {
            process_stream_json_line(
                &serde_json::json!({ "type": "stream_event", "event": { "type": noise_type } }),
                "turn-bg",
                &mut state,
                &tx,
                &ext_id,
                &announced,
                true,
            )
            .await;
            assert!(
                state.result_received,
                "noise stream_event '{noise_type}' must not reset result_received"
            );
        }

        // 一般ツール（Read）の tool_result 本文に <task-notification> が含まれていても誤消去・誤リセットしない
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-read-file",
                        "is_error": false,
                        "content": "<task-notification><task-id>bash-bg-1</task-id></task-notification>"
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(state.result_received);
        assert!(state.pending_bg_task_ids.contains("bash-bg-1"));

        // 1 回目 result 受信後に正規 <task-notification> で復帰 → result_received リセット＋ID 除去
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": "<task-notification><task-id>bash-bg-1</task-id><status>completed</status></task-notification>"
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(!state.result_received);
        assert!(!state.pending_bg_task_ids.contains("bash-bg-1"));
        assert!(state.has_pending_bg_tasks());

        // 完了済み ID (bash-bg-1) の重複通知が来ても無関係な匿名タスクカウンタを減算しない
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": "<task-notification><task-id>bash-bg-1</task-id><status>completed</status></task-notification>"
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert_eq!(
            state.pending_bg_anon_count, 1,
            "duplicate notification for already-completed task ID must not decrement anonymous count"
        );

        // TaskOutput が <status>running</status> の場合、ログ本文に "exited with code" 等があっても誤終了させない
        process_stream_json_line(
            &serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-out-1",
                        "name": "TaskOutput",
                        "input": { "task_id": "agent-bg-2" }
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-out-1",
                        "is_error": false,
                        "content": "<status>running</status>\nsub-command exited with code 0; process exited; status: error"
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(state.pending_bg_task_ids.contains("agent-bg-2"));

        process_stream_json_line(
            &serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-out-2",
                        "name": "TaskOutput",
                        "input": { "task_id": "agent-bg-2" }
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-out-2",
                        "is_error": false,
                        "content": "<status>completed</status>"
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(!state.pending_bg_task_ids.contains("agent-bg-2"));

        // top-bg-5 を TaskStop で除去し、その後の重複 <task-notification> でも匿名カウンタを保持する
        process_stream_json_line(
            &serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-stop-top",
                        "name": "TaskStop",
                        "input": { "task_id": "top-bg-5" }
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-stop-top",
                        "is_error": false,
                        "content": "Stopped."
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(!state.pending_bg_task_ids.contains("top-bg-5"));
        process_stream_json_line(
            &serde_json::json!({
                "type": "task_notification",
                "task_id": "top-bg-5"
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert_eq!(state.pending_bg_anon_count, 1);

        // 最後の匿名タスクを TaskStop で除去
        process_stream_json_line(
            &serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-stop-1",
                        "name": "TaskStop",
                        "input": {}
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        process_stream_json_line(
            &serde_json::json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-stop-1",
                        "is_error": false,
                        "content": "Stopped."
                    }]
                }
            }),
            "turn-bg",
            &mut state,
            &tx,
            &ext_id,
            &announced,
            true,
        )
        .await;
        assert!(!state.has_pending_bg_tasks());
    }

    fn shared_control_mock_cli_bin() -> &'static PathBuf {
        static SHARED_BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SHARED_BIN.get_or_init(|| {
            let (_, bin) = compile_control_mock_cli("shared-bg");
            bin
        })
    }

    #[tokio::test]
    async fn 孫プロセスがstdoutとstderrパイプを継承しても本体終了後1秒以内に完了しtracked_pidsが空になる()
     {
        let bin = shared_control_mock_cli_bin();
        let work_dir = std::env::temp_dir().join(format!(
            "nexum-claude-bg-workdir-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
        ));
        std::fs::create_dir_all(&work_dir).expect("create work dir");

        let driver = ClaudeCliDriver::new(
            "claude-bg-pipes",
            "Claude BG Pipes",
            bin.to_string_lossy().into_owned(),
            vec![],
        );
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_bg_pipes".to_owned(),
                    driver_id: "claude-bg-pipes".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: work_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1. 孫プロセスがパイプを無音で保持し続けるケース
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_grandchild".to_owned(),
                prompt: "BG_GRANDCHILD_INHERIT_PIPES".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn");

        let mut saw_error = None;
        let mut stop_reason = None;
        let mut result_received_at = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::UsageReported { .. } => {
                    result_received_at = Some(tokio::time::Instant::now());
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    saw_error = Some((code, message));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_grandchild" => {
                    stop_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }

        let post_result_elapsed = result_received_at
            .expect("expected UsageReported from result frame")
            .elapsed();
        assert_eq!(saw_error, None, "unexpected session error");
        assert_eq!(stop_reason, Some(TurnStopReason::Completed));
        assert!(
            post_result_elapsed < Duration::from_secs(1),
            "expected TurnFinished within 1s after parent exit despite grandchild holding pipes, got {post_result_elapsed:?}"
        );
        assert!(
            session.tracked_pids().is_empty(),
            "tracked_pids must be empty after TurnFinished"
        );

        // 2. 孫プロセスがパイプへ連続非 JSON ログを出力し続けるケース（select! 餓死・ドレイン無限ループしない）
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_grandchild_spam".to_owned(),
                prompt: "BG_GRANDCHILD_SPAM_STDOUT".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_grandchild_spam");

        let mut saw_error_spam = None;
        let mut stop_reason_spam = None;
        let mut result_received_spam_at = None;
        let deadline_spam = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline_spam, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::UsageReported { .. } => {
                    result_received_spam_at = Some(tokio::time::Instant::now());
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    saw_error_spam = Some((code, message));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_grandchild_spam" => {
                    stop_reason_spam = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        let spam_elapsed = result_received_spam_at
            .expect("expected UsageReported from spam turn")
            .elapsed();
        assert_eq!(
            saw_error_spam, None,
            "unexpected session error on spam turn"
        );
        assert_eq!(stop_reason_spam, Some(TurnStopReason::Completed));
        assert!(
            spam_elapsed < Duration::from_secs(1),
            "expected TurnFinished within 1s despite grandchild spamming stdout, got {spam_elapsed:?}"
        );
        assert!(session.tracked_pids().is_empty());

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn run_in_backgroundの1回目result後にtask_notification復帰と権限応答を経て2回目resultで完了する()
     {
        let (tmp_dir, bin) = compile_control_mock_cli("bg-resume-control");
        // 短い ExitGrace (120ms) を設定し、pending_bg_tasks がある間は 250ms 後の復帰を誤殺しないことも検証する。
        let driver = ClaudeCliDriver::new(
            "claude-bg-resume",
            "Claude BG Resume",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_millis(120))
        .with_post_result_bg_idle_timeout(Duration::from_secs(10));

        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_bg_resume".to_owned(),
                    driver_id: "claude-bg-resume".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_bg_resume".to_owned(),
                prompt: "BG_RESUME_WITH_CONTROL_REQUEST".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn");

        let (att_id, kind, _, _) = recv_until_attention(&mut rx).await;
        assert_eq!(kind, Some(AttentionKind::ToolApproval));
        session
            .resolve_attention(&att_id, AttentionDecision::Approve)
            .await
            .expect("approve resumed control_request");

        let (text, stop_reason, _) = collect_turn_text_and_stop(&mut rx, "turn_bg_resume").await;
        assert_eq!(stop_reason, TurnStopReason::Completed);
        assert!(
            text.contains("RESUMED_RESP:") && text.contains(r#""behavior":"allow""#),
            "expected resumed control_request to receive allow response, got: {text}"
        );
        assert!(session.tracked_pids().is_empty());

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn result受信後にcliプロセスが終了せずハングしても猶予経過後にエラー誤爆なく完了する() {
        let (tmp_dir, bin) = compile_control_mock_cli("hang-after-result");
        let driver = ClaudeCliDriver::new(
            "claude-bg-hang",
            "Claude BG Hang",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_millis(100))
        .with_post_result_bg_idle_timeout(Duration::from_millis(350));

        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_bg_hang".to_owned(),
                    driver_id: "claude-bg-hang".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1. pending_bg_tasks なしでの result 後ハング → POST_RESULT_EXIT_GRACE (100ms) でエラーなく Completed
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_hang_no_bg".to_owned(),
                prompt: "BG_HANG_AFTER_RESULT_NO_PENDING".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_hang_no_bg");

        let mut saw_error = None;
        let mut stop_reason = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::SessionError { code, message } => {
                    saw_error = Some((code, message));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_hang_no_bg" => {
                    stop_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(saw_error, None, "must not emit nonzero_exit or stdin_error");
        assert_eq!(stop_reason, Some(TurnStopReason::Completed));
        assert!(session.tracked_pids().is_empty());

        // 2. result 後に非 JSON ノイズを連続出力してハングしてもタイマーが延長されず ExitGrace で回収される
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_hang_noise".to_owned(),
                prompt: "BG_HANG_WITH_NOISE_AFTER_RESULT".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_hang_noise");

        let mut saw_error_noise = None;
        let mut stop_reason_noise = None;
        let mut result_noise_at = None;
        let deadline_noise = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline_noise, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::UsageReported { .. } => {
                    result_noise_at = Some(tokio::time::Instant::now());
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    saw_error_noise = Some((code, message));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_hang_noise" => {
                    stop_reason_noise = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        let noise_elapsed = result_noise_at
            .expect("expected UsageReported on noise turn")
            .elapsed();
        assert_eq!(saw_error_noise, None);
        assert_eq!(stop_reason_noise, Some(TurnStopReason::Completed));
        assert!(
            noise_elapsed < Duration::from_secs(1),
            "non-JSON noise must not extend exit grace timer indefinitely, got {noise_elapsed:?}"
        );
        assert!(session.tracked_pids().is_empty());

        // 3. R6: pending_bg_tasks ありで復帰通知が来ないまま放置された場合 → BG_IDLE_TIMEOUT (350ms) で
        // claude_cli_bg_timeout エラーと TurnStopReason::Error を送出する（ExitGrace とは区別）
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_hang_with_bg".to_owned(),
                prompt: "BG_IDLE_TIMEOUT_SAFETY".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_hang_with_bg");

        let mut saw_error_bg = None;
        let mut stop_reason_bg = None;
        let mut result_bg_at = None;
        let deadline_bg = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline_bg, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::UsageReported { .. } => {
                    result_bg_at = Some(tokio::time::Instant::now());
                }
                NormalizedAgentEvent::SessionError { code, message } => {
                    saw_error_bg = Some((code, message));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_hang_with_bg" => {
                    stop_reason_bg = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        let bg_elapsed = result_bg_at
            .expect("expected UsageReported on bg idle turn")
            .elapsed();
        assert_eq!(
            saw_error_bg.as_ref().map(|(code, _)| code.as_str()),
            Some("claude_cli_bg_timeout"),
            "BG_IDLE_TIMEOUT must emit claude_cli_bg_timeout SessionError, got: {saw_error_bg:?}"
        );
        assert_eq!(stop_reason_bg, Some(TurnStopReason::Error));
        assert!(
            bg_elapsed >= Duration::from_millis(250),
            "expected BG_IDLE_TIMEOUT (350ms) path rather than ExitGrace (100ms), got {bg_elapsed:?}"
        );
        assert!(session.tracked_pids().is_empty());

        // 4. pending_bg_tasks が残った状態で stdout が EOF になりプロセスだけハングしても ExitGrace で回収される
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_eof_bg_hang".to_owned(),
                prompt: "BG_EOF_WITH_PENDING_HANG".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_eof_bg_hang");

        let mut saw_error_eof = None;
        let mut stop_reason_eof = None;
        let deadline_eof = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline_eof, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::SessionError { code, message } => {
                    saw_error_eof = Some((code, message));
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_eof_bg_hang" => {
                    stop_reason_eof = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(saw_error_eof, None);
        assert_eq!(stop_reason_eof, Some(TurnStopReason::Completed));
        assert!(session.tracked_pids().is_empty());

        // 5. pending_bg_tasks ありで result(is_error: true) を受信した場合は 30 分待機せず即座に stdin を閉じてエラー終了する
        let driver_err = ClaudeCliDriver::new(
            "claude-bg-err",
            "Claude BG Err",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_millis(100))
        .with_post_result_bg_idle_timeout(Duration::from_secs(60));
        let (tx_err, mut rx_err) = mpsc::channel(64);
        let session_err = driver_err
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_bg_err".to_owned(),
                    driver_id: "claude-bg-err".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: tmp_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx_err,
            )
            .await
            .expect("start session_err");

        session_err
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_bg_err_result".to_owned(),
                prompt: "BG_ERROR_RESULT_WITH_PENDING".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn_bg_err_result");

        let mut err_code = None;
        let mut stop_reason_err = None;
        let deadline_err = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline_err, rx_err.recv()).await {
            match ev {
                NormalizedAgentEvent::SessionError { code, .. } => {
                    err_code = Some(code);
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: reason,
                } if turn_id == "turn_bg_err_result" => {
                    stop_reason_err = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(err_code.as_deref(), Some("claude_cli_result_error"));
        assert_eq!(stop_reason_err, Some(TurnStopReason::Error));
        assert!(session_err.tracked_pids().is_empty());

        session_err.shutdown().await.expect("shutdown session_err");
        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    const MOCK_STEER_CLI_SRC: &str = r###"
use std::io::{self, BufRead, Write};
use std::time::Duration;

fn emit(line: &str) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

fn emit_text_delta(text: &str) {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    emit(&format!(
        r#"{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"{escaped}"}}}}}}"#
    ));
}

fn emit_result() {
    emit(r#"{"type":"result","is_error":false,"usage":{"input_tokens":10,"output_tokens":5}}"#);
}

fn wait_stdin_eof(lines: &mut io::Lines<io::StdinLock<'_>>) {
    for _ in lines.by_ref() {}
}

fn main() {
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let Some(Ok(first_line)) = lines.next() else {
        return;
    };

    if first_line.contains("STEER_MULTI_AND_IMAGE") {
        emit_text_delta("READY_FOR_STEER");
        let second = lines.next().and_then(Result::ok).unwrap_or_default();
        let third = lines.next().and_then(Result::ok).unwrap_or_default();
        emit_text_delta(&format!("|STEER1:{second}|STEER2:{third}"));
        emit_result();
        wait_stdin_eof(&mut lines);
        return;
    }

    if first_line.contains("STEER_IMMEDIATE_EOF_NO_STEER") {
        emit_text_delta("NO_STEER_OK");
        emit_result();
        wait_stdin_eof(&mut lines);
        return;
    }

    if first_line.contains("STEER_BG_IDLE_RESUME") {
        emit(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"call_bg_1","name":"Bash","input":{"command":"sleep 5","run_in_background":true}}]}}"#);
        emit(r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_bg_1","is_error":false,"content":"Command running in background with ID: bg_steer_1"}]}}"#);
        emit_result();
        if let Some(Ok(steered)) = lines.next() {
            emit_text_delta(&format!("BG_STEERED:{steered}"));
            emit(r#"{"type":"system","subtype":"task_notification","task_id":"bg_steer_1"}"#);
            emit_result();
        }
        wait_stdin_eof(&mut lines);
        return;
    }

    if first_line.contains("STEER_RACE_EXIT_GRACE") {
        emit_text_delta("FINISHING_NOW");
        emit_result();
        // stdin EOF を待ったうえで少しだけ滞在し、ExitGrace 中に steer_turn が呼ばれても
        // ハングせず InvalidState になることを検証する。
        wait_stdin_eof(&mut lines);
        std::thread::sleep(Duration::from_millis(250));
        return;
    }

    if first_line.contains("STEER_BOUNDARY_TWO_RESULTS") {
        emit_text_delta("READY_BOUNDARY");
        let steered = lines.next().and_then(Result::ok).unwrap_or_default();
        // 1通目の result が steer 書込直後に届き、後続応答が ExitGrace より遅れて開始する境界レースを再現する。
        emit_result();
        std::thread::sleep(Duration::from_millis(180));
        emit_text_delta(&format!("|BOUNDARY_FOLLOWUP:{steered}"));
        emit_result();
        wait_stdin_eof(&mut lines);
        return;
    }

    if first_line.contains("STEER_TURN1_TRAILING_DELTA") {
        emit(r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}}"#);
        emit_text_delta("TURN1_HEAD");
        let steered = lines.next().and_then(Result::ok).unwrap_or_default();
        // steer 受付後に既存 Turn 1 の残り text_delta と assistant フレームが続いてから Turn 1 の result が届く順序を再現する。
        emit_text_delta("|TURN1_TAIL");
        emit(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"TURN1_HEAD|TURN1_TAIL"}]}}"#);
        emit_result();
        std::thread::sleep(Duration::from_millis(180));
        emit(r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_2","role":"assistant"}}}"#);
        emit_text_delta(&format!("|TURN2_FOLLOWUP:{steered}"));
        emit_result();
        wait_stdin_eof(&mut lines);
        return;
    }

    if first_line.contains("STEER_BOUNDARY_MULTI_RESULTS") {
        emit_text_delta("READY_MULTI_BOUNDARY");
        let steer1 = lines.next().and_then(Result::ok).unwrap_or_default();
        emit_result();
        std::thread::sleep(Duration::from_millis(80));
        emit_text_delta(&format!("|RESP1:{steer1}"));
        let steer2 = lines.next().and_then(Result::ok).unwrap_or_default();
        emit_result();
        std::thread::sleep(Duration::from_millis(80));
        emit_text_delta(&format!("|RESP2:{steer2}"));
        emit_result();
        wait_stdin_eof(&mut lines);
        return;
    }

    if first_line.contains("STEER_BOUNDARY_TIMEOUT") {
        emit_text_delta("READY_STEER_TIMEOUT");
        let _steered = lines.next().and_then(Result::ok).unwrap_or_default();
        emit_result();
        // 後続応答を出さずに待機し、BgIdleTimeout フォールバックを検証する。
        wait_stdin_eof(&mut lines);
        return;
    }

    emit_text_delta("DEFAULT_OK");
    emit_result();
}
"###;

    fn shared_steer_mock_cli_bin() -> &'static PathBuf {
        static SHARED_STEER_BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SHARED_STEER_BIN.get_or_init(|| {
            let out_dir = std::env::temp_dir().join(format!(
                "nexum-claude-steer-test-{}-{}",
                std::process::id(),
                nexum_core::id::new_id("tmp")
            ));
            std::fs::create_dir_all(&out_dir).expect("create temp dir for steer mock cli");
            let src_path = out_dir.join("mock_steer_cli.rs");
            std::fs::write(&src_path, MOCK_STEER_CLI_SRC).expect("write steer mock cli source");
            let bin_name = if cfg!(windows) {
                "mock_steer_cli.exe"
            } else {
                "mock_steer_cli"
            };
            let out_bin = out_dir.join(bin_name);
            let rustc =
                std::env::var_os("RUSTC").unwrap_or_else(|| std::ffi::OsString::from("rustc"));
            let output = std::process::Command::new(rustc)
                .arg("--edition")
                .arg("2021")
                .arg(&src_path)
                .arg("-o")
                .arg(&out_bin)
                .output()
                .expect("invoke rustc for steer mock cli");
            assert!(
                output.status.success(),
                "rustc failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            out_bin
        })
    }

    #[test]
    fn claudeドライバーのcapabilitiesが途中ステアリング対応を返す() {
        let driver = ClaudeCliDriver::new("claude-cap", "Claude Cap", "claude", vec![]);
        assert!(driver.capabilities().supports_mid_turn_steer);
    }

    #[test]
    fn encode_base64とマルチモーダルペイロード構築が正しく動作する() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        let tmp_dir = std::env::temp_dir().join(format!(
            "nexum-claude-payload-test-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

        // 1. 添付なしは従来どおり文字列形式
        let plain_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t1".to_owned(),
            prompt: "hello".to_owned(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: Vec::new(),
        })
        .expect("build plain payload");
        assert!(plain_line.ends_with('\n'));
        let plain_json: Value = serde_json::from_str(plain_line.trim()).expect("parse plain json");
        assert_eq!(plain_json["type"], "user");
        assert_eq!(plain_json["message"]["content"], "hello");

        // 2. 画像添付あり（PNG）は base64 image + text ブロック配列
        let png_path = tmp_dir.join("sample.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nhello";
        std::fs::write(&png_path, png_bytes).expect("write sample png");
        let img_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t2".to_owned(),
            prompt: "describe this".to_owned(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: vec![StagedAttachment {
                attachment_id: "att_1".to_owned(),
                kind: PromptAttachmentKind::Image,
                display_name: "sample.png".to_owned(),
                staged_path: png_path.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                byte_length: png_bytes.len() as u64,
            }],
        })
        .expect("build image payload");
        let img_json: Value = serde_json::from_str(img_line.trim()).expect("parse image json");
        let blocks = img_json["message"]["content"]
            .as_array()
            .expect("content must be array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["source"]["type"], "base64");
        assert_eq!(blocks[0]["source"]["media_type"], "image/png");
        assert_eq!(blocks[0]["source"]["data"], encode_base64(png_bytes));
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "describe this");

        // 3. 非対応 MIME や存在しない画像はクラッシュせず <attached_context> パス参照へフォールバック
        let missing_path = tmp_dir.join("missing.png");
        let fallback_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t3".to_owned(),
            prompt: "check fallback".to_owned(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: vec![StagedAttachment {
                attachment_id: "att_2".to_owned(),
                kind: PromptAttachmentKind::Image,
                display_name: "missing.png".to_owned(),
                staged_path: missing_path.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                byte_length: 128,
            }],
        })
        .expect("fallback payload must not fail");
        let fallback_json: Value =
            serde_json::from_str(fallback_line.trim()).expect("parse fallback json");
        let fallback_content = fallback_json["message"]["content"]
            .as_str()
            .expect("all-fallback content should remain string");
        assert!(fallback_content.contains("<attached_context>"));
        assert!(fallback_content.contains(&missing_path.to_string_lossy().into_owned()));
        assert!(fallback_content.contains("check fallback"));

        // 4. 0 バイト画像および 10 MiB 超過画像はフォールバックされる
        let empty_png = tmp_dir.join("empty.png");
        std::fs::write(&empty_png, b"").expect("write empty png");
        let oversized_png = tmp_dir.join("oversized.png");
        let oversized_file = std::fs::File::create(&oversized_png).expect("create oversized png");
        oversized_file
            .set_len((MAX_INLINE_IMAGE_BYTES + 1) as u64)
            .expect("set oversized png length");
        drop(oversized_file);

        let guard_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t4".to_owned(),
            prompt: "guard check".to_owned(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: vec![
                StagedAttachment {
                    attachment_id: "att_empty".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "empty.png".to_owned(),
                    staged_path: empty_png.to_string_lossy().into_owned(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: 0,
                },
                StagedAttachment {
                    attachment_id: "att_oversized".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "oversized.png".to_owned(),
                    staged_path: oversized_png.to_string_lossy().into_owned(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: (MAX_INLINE_IMAGE_BYTES + 1) as u64,
                },
            ],
        })
        .expect("empty and oversized images must fallback safely");
        let guard_json: Value = serde_json::from_str(guard_line.trim()).expect("parse guard json");
        let guard_content = guard_json["message"]["content"]
            .as_str()
            .expect("all-guard fallback content should remain string");
        assert!(guard_content.contains(&empty_png.to_string_lossy().into_owned()));
        assert!(guard_content.contains(&oversized_png.to_string_lossy().into_owned()));

        // 5. 空プロンプト + 画像の場合は空 text ブロックを追加しない
        let image_only_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t5".to_owned(),
            prompt: String::new(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: vec![StagedAttachment {
                attachment_id: "att_only".to_owned(),
                kind: PromptAttachmentKind::Image,
                display_name: "sample.png".to_owned(),
                staged_path: png_path.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                byte_length: png_bytes.len() as u64,
            }],
        })
        .expect("build image-only payload");
        let image_only_json: Value =
            serde_json::from_str(image_only_line.trim()).expect("parse image-only json");
        let image_only_blocks = image_only_json["message"]["content"]
            .as_array()
            .expect("image-only content must be array");
        assert_eq!(image_only_blocks.len(), 1);
        assert_eq!(image_only_blocks[0]["type"], "image");

        // 6. 複数画像の合計サイズ上限を超えた分は <attached_context> パス参照へフォールバックする
        let second_png = tmp_dir.join("second.png");
        std::fs::write(&second_png, png_bytes).expect("write second png");
        let total_limit_line = build_claude_user_payload_line_with_limits(
            &DriverTurnInput {
                reasoning_effort: None,
                turn_id: "t6".to_owned(),
                prompt: "two images".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: vec![
                    StagedAttachment {
                        attachment_id: "att_a".to_owned(),
                        kind: PromptAttachmentKind::Image,
                        display_name: "sample.png".to_owned(),
                        staged_path: png_path.to_string_lossy().into_owned(),
                        mime_type: Some("image/png".to_owned()),
                        byte_length: png_bytes.len() as u64,
                    },
                    StagedAttachment {
                        attachment_id: "att_b".to_owned(),
                        kind: PromptAttachmentKind::Image,
                        display_name: "second.png".to_owned(),
                        staged_path: second_png.to_string_lossy().into_owned(),
                        mime_type: Some("image/png".to_owned()),
                        byte_length: png_bytes.len() as u64,
                    },
                ],
            },
            png_bytes.len(),
            png_bytes.len(),
        )
        .expect("build total-limit payload");
        let total_limit_json: Value =
            serde_json::from_str(total_limit_line.trim()).expect("parse total-limit json");
        let total_limit_blocks = total_limit_json["message"]["content"]
            .as_array()
            .expect("total-limit content must be array");
        assert_eq!(total_limit_blocks.len(), 2);
        assert_eq!(total_limit_blocks[0]["type"], "image");
        assert_eq!(total_limit_blocks[1]["type"], "text");
        assert!(
            total_limit_blocks[1]["text"]
                .as_str()
                .expect("text block")
                .contains(&second_png.to_string_lossy().into_owned())
        );

        // 7. 直接呼び出し時の非画像添付 + 空プロンプトは <attached_context> フォールバックへ補完される
        let txt_path = tmp_dir.join("notes.txt");
        std::fs::write(&txt_path, b"memo").expect("write notes txt");
        let non_image_empty_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t7".to_owned(),
            prompt: String::new(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: vec![StagedAttachment {
                attachment_id: "att_txt".to_owned(),
                kind: PromptAttachmentKind::TextFile,
                display_name: "notes.txt".to_owned(),
                staged_path: txt_path.to_string_lossy().into_owned(),
                mime_type: Some("text/plain".to_owned()),
                byte_length: 4,
            }],
        })
        .expect("build non-image empty prompt payload");
        let non_image_empty_json: Value = serde_json::from_str(non_image_empty_line.trim())
            .expect("parse non-image empty prompt json");
        let non_image_content = non_image_empty_json["message"]["content"]
            .as_str()
            .expect("non-image empty prompt should remain string");
        assert!(non_image_content.contains("<attached_context>"));
        assert!(non_image_content.contains("notes.txt"));
        assert!(non_image_content.contains(&txt_path.to_string_lossy().into_owned()));

        // 8. 画像 + 非画像添付 + 空プロンプトでは image ブロックと <attached_context> text ブロックの両方を含む
        let mixed_empty_line = build_claude_user_payload_line(&DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t8".to_owned(),
            prompt: String::new(),
            permission_mode: PermissionMode::ApprovalRequired,
            attachments: vec![
                StagedAttachment {
                    attachment_id: "att_mix_img".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "sample.png".to_owned(),
                    staged_path: png_path.to_string_lossy().into_owned(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: png_bytes.len() as u64,
                },
                StagedAttachment {
                    attachment_id: "att_mix_txt".to_owned(),
                    kind: PromptAttachmentKind::TextFile,
                    display_name: "notes.txt".to_owned(),
                    staged_path: txt_path.to_string_lossy().into_owned(),
                    mime_type: Some("text/plain".to_owned()),
                    byte_length: 4,
                },
            ],
        })
        .expect("build mixed empty prompt payload");
        let mixed_empty_json: Value =
            serde_json::from_str(mixed_empty_line.trim()).expect("parse mixed empty prompt json");
        let mixed_blocks = mixed_empty_json["message"]["content"]
            .as_array()
            .expect("mixed empty prompt content must be array");
        assert_eq!(mixed_blocks.len(), 2);
        assert_eq!(mixed_blocks[0]["type"], "image");
        assert_eq!(mixed_blocks[1]["type"], "text");
        let mixed_text = mixed_blocks[1]["text"].as_str().expect("mixed text block");
        assert!(mixed_text.contains("<attached_context>"));
        assert!(mixed_text.contains(&txt_path.to_string_lossy().into_owned()));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn 実行中ターンへの複数回steer_turnと画像添付が順序どおり届きresult後に即座にstdinが閉じる()
     {
        let bin = shared_steer_mock_cli_bin();
        let work_dir = std::env::temp_dir().join(format!(
            "nexum-claude-steer-multi-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
        ));
        std::fs::create_dir_all(&work_dir).expect("create work dir");

        let img_path = work_dir.join("shot.png");
        let img_bytes = b"\x89PNG\r\n\x1a\nsteer";
        std::fs::write(&img_path, img_bytes).expect("write test png");

        // ExitGrace を 5 秒に設定し、stdin_tx リークによる 5 秒ハング退行があれば確実に失敗させる
        let driver = ClaudeCliDriver::new(
            "claude-steer-multi",
            "Claude Steer Multi",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_secs(5));
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_steer_multi".to_owned(),
                    driver_id: "claude-steer-multi".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: work_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // アイドル中の steer_turn は InvalidState
        let idle_err = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_idle".to_owned(),
                prompt: "idle".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect_err("idle steer_turn must fail");
        assert!(matches!(idle_err, DriverError::InvalidState(_)));

        // 1. ステアリングなしターン: result 後に stdin.shutdown() され 5 秒待たずに即終了する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_no_steer".to_owned(),
                prompt: "STEER_IMMEDIATE_EOF_NO_STEER".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send no-steer turn");

        let mut no_steer_result_at = None;
        let mut no_steer_stop = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::UsageReported { .. } => {
                    no_steer_result_at = Some(tokio::time::Instant::now());
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } if turn_id == "turn_no_steer" => {
                    no_steer_stop = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(no_steer_stop, Some(TurnStopReason::Completed));
        let no_steer_elapsed = no_steer_result_at
            .expect("expected result usage event")
            .elapsed();
        assert!(
            no_steer_elapsed < Duration::from_secs(2),
            "stdin must shutdown immediately after result without waiting 5s ExitGrace, got {no_steer_elapsed:?}"
        );

        // 2. 実行中ターンへの 2 回連続 steer_turn（テキスト + 画像添付）
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer_multi".to_owned(),
                prompt: "STEER_MULTI_AND_IMAGE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send steer multi turn");

        // READY_FOR_STEER 受信を待つ
        let mut accumulated = String::new();
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(ready_deadline, rx.recv()).await {
            if let NormalizedAgentEvent::TextDelta { delta, .. } = ev {
                accumulated.push_str(&delta);
                if accumulated.contains("READY_FOR_STEER") {
                    break;
                }
            }
        }
        assert!(accumulated.contains("READY_FOR_STEER"));

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer_multi".to_owned(),
                prompt: "FIRST_STEER_MSG".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("first steer_turn");

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer_multi".to_owned(),
                prompt: "SECOND_IMAGE_STEER".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: vec![StagedAttachment {
                    attachment_id: "att_steer".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "shot.png".to_owned(),
                    staged_path: img_path.to_string_lossy().into_owned(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: img_bytes.len() as u64,
                }],
            })
            .await
            .expect("second steer_turn with image");

        let mut steer_result_at = None;
        let mut steer_stop = None;
        let finish_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(finish_deadline, rx.recv()).await {
            match ev {
                NormalizedAgentEvent::TextDelta { delta, .. } => accumulated.push_str(&delta),
                NormalizedAgentEvent::UsageReported { .. } => {
                    steer_result_at = Some(tokio::time::Instant::now());
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } if turn_id == "turn_steer_multi" => {
                    steer_stop = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(steer_stop, Some(TurnStopReason::Completed));
        let steer_elapsed = steer_result_at
            .expect("expected result usage event after steers")
            .elapsed();
        assert!(
            steer_elapsed < Duration::from_secs(2),
            "stdin must shutdown immediately after steered turn result, got {steer_elapsed:?}"
        );
        let pos1 = accumulated.find("STEER1:").expect("expected STEER1 marker");
        let pos2 = accumulated.find("STEER2:").expect("expected STEER2 marker");
        assert!(pos1 < pos2);
        assert!(accumulated[pos1..pos2].contains("FIRST_STEER_MSG"));
        assert!(accumulated[pos2..].contains("SECOND_IMAGE_STEER"));
        assert!(accumulated[pos2..].contains(&encode_base64(img_bytes)));

        session.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn bgタスク待機中のsteer_turnで早期タイムアウトせず完走し終了直前レースはinvalid_stateを返す()
     {
        let bin = shared_steer_mock_cli_bin();
        let work_dir = std::env::temp_dir().join(format!(
            "nexum-claude-steer-bg-race-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
        ));
        std::fs::create_dir_all(&work_dir).expect("create work dir");

        let driver = ClaudeCliDriver::new(
            "claude-steer-bg-race",
            "Claude Steer BG Race",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_millis(120))
        .with_post_result_bg_idle_timeout(Duration::from_secs(10));
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_steer_bg_race".to_owned(),
                    driver_id: "claude-steer-bg-race".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: work_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        // 1. BG タスク待機中（BgIdleTimeout 中）に steer_turn を送るとタイマーが解除されて完走する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_bg_steer".to_owned(),
                prompt: "STEER_BG_IDLE_RESUME".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send bg steer turn");

        let first_res_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut saw_first_result = false;
        while let Ok(Some(ev)) = tokio::time::timeout_at(first_res_deadline, rx.recv()).await {
            if matches!(ev, NormalizedAgentEvent::UsageReported { .. }) {
                saw_first_result = true;
                break;
            }
        }
        assert!(saw_first_result, "expected first result before bg steer");

        // ExitGrace (120ms) を超えて待機しても BgIdleTimeout 中なので生存しており steer_turn が成功する
        tokio::time::sleep(Duration::from_millis(200)).await;
        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_bg_steer".to_owned(),
                prompt: "BG_FOLLOWUP_PROMPT".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("steer_turn during bg idle timeout must succeed");

        let (bg_text, bg_stop, _) = collect_turn_text_and_stop(&mut rx, "turn_bg_steer").await;
        assert_eq!(bg_stop, TurnStopReason::Completed);
        assert!(bg_text.contains("BG_STEERED:"));
        assert!(bg_text.contains("BG_FOLLOWUP_PROMPT"));

        // 2. result 受信直後・ExitGrace 中のレースタイミングで steer_turn がハングせず InvalidState を返す
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_race_exit".to_owned(),
                prompt: "STEER_RACE_EXIT_GRACE".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send race exit turn");

        let race_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut saw_race_result = false;
        while let Ok(Some(ev)) = tokio::time::timeout_at(race_deadline, rx.recv()).await {
            if matches!(ev, NormalizedAgentEvent::UsageReported { .. }) {
                saw_race_result = true;
                break;
            }
        }
        assert!(saw_race_result, "expected result frame for race turn");

        // result 処理直後（ExitGrace 遷移済み・プロセス未終了）に steer_turn を呼ぶ
        let race_res = tokio::time::timeout(
            Duration::from_secs(2),
            session.steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_race_exit".to_owned(),
                prompt: "LATE_STEER".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            }),
        )
        .await
        .expect("steer_turn during exit race must not hang");
        assert!(
            matches!(race_res, Err(DriverError::InvalidState(_))),
            "expected InvalidState on late steer, got {race_res:?}"
        );

        let (_, race_stop, _) = collect_turn_text_and_stop(&mut rx, "turn_race_exit").await;
        assert_eq!(race_stop, TurnStopReason::Completed);

        // shutdown 後の steer_turn も InvalidState
        session.shutdown().await.expect("shutdown");
        let after_shutdown = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_after_shutdown".to_owned(),
                prompt: "after shutdown".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect_err("steer_turn after shutdown must fail");
        assert!(matches!(after_shutdown, DriverError::InvalidState(_)));

        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[tokio::test]
    async fn 境界result直前のsteerと複数連続steerが2通目応答完了まで完走しタイムアウトフォールバックも動作する()
     {
        let bin = shared_steer_mock_cli_bin();
        let work_dir = std::env::temp_dir().join(format!(
            "nexum-claude-steer-boundary-{}-{}",
            std::process::id(),
            nexum_core::id::new_id("tmp")
        ));
        std::fs::create_dir_all(&work_dir).expect("create work dir");

        // (a) 1通目 result 直前の steer が ExitGrace(80ms) を超えても stdin を閉じず 2通目応答完了まで完走する
        let driver = ClaudeCliDriver::new(
            "claude-steer-boundary",
            "Claude Steer Boundary",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_millis(80))
        .with_post_result_bg_idle_timeout(Duration::from_secs(5));
        let (tx, mut rx) = mpsc::channel(64);
        let session = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_steer_boundary".to_owned(),
                    driver_id: "claude-steer-boundary".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: work_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx,
            )
            .await
            .expect("start session");

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_boundary_single".to_owned(),
                prompt: "STEER_BOUNDARY_TWO_RESULTS".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send boundary turn");

        let mut text = String::new();
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(ready_deadline, rx.recv()).await {
            if let NormalizedAgentEvent::TextDelta { delta, .. } = ev {
                text.push_str(&delta);
                if text.contains("READY_BOUNDARY") {
                    break;
                }
            }
        }
        assert!(text.contains("READY_BOUNDARY"));

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_boundary_single".to_owned(),
                prompt: "FOLLOWUP_AFTER_RESULT1".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("steer before result1");

        let (rest_text, stop_reason, _) =
            collect_turn_text_and_stop(&mut rx, "turn_boundary_single").await;
        assert_eq!(stop_reason, TurnStopReason::Completed);
        assert!(rest_text.contains("BOUNDARY_FOLLOWUP:"));
        assert!(rest_text.contains("FOLLOWUP_AFTER_RESULT1"));

        // (a2) Turn 1 が message_start 後に text_delta 出力中に steer を受け、残り text_delta・assistant・result_1 の後で
        // ExitGrace(80ms) を超えて Turn 2 が応答する場合も、Turn 1 の残り出力で誤解除せず Turn 2 完了まで完走する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_trailing_delta".to_owned(),
                prompt: "STEER_TURN1_TRAILING_DELTA".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send trailing delta turn");

        let mut trailing_text = String::new();
        let trailing_ready_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(trailing_ready_deadline, rx.recv()).await {
            if let NormalizedAgentEvent::TextDelta { delta, .. } = ev {
                trailing_text.push_str(&delta);
                if trailing_text.contains("TURN1_HEAD") {
                    break;
                }
            }
        }
        assert!(trailing_text.contains("TURN1_HEAD"));

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_trailing_delta".to_owned(),
                prompt: "FOLLOWUP_DURING_TURN1_STREAM".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("steer during turn1 trailing stream");

        let (trailing_rest, trailing_stop, _) =
            collect_turn_text_and_stop(&mut rx, "turn_trailing_delta").await;
        assert_eq!(trailing_stop, TurnStopReason::Completed);
        assert!(trailing_rest.contains("TURN1_TAIL"));
        assert!(trailing_rest.contains("TURN2_FOLLOWUP:"));
        assert!(trailing_rest.contains("FOLLOWUP_DURING_TURN1_STREAM"));

        // (b) 複数連続 steer で各 result をまたいで全応答が完走する
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_boundary_multi".to_owned(),
                prompt: "STEER_BOUNDARY_MULTI_RESULTS".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send multi boundary turn");

        let mut multi_text = String::new();
        let ready_multi_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(ready_multi_deadline, rx.recv()).await {
            if let NormalizedAgentEvent::TextDelta { delta, .. } = ev {
                multi_text.push_str(&delta);
                if multi_text.contains("READY_MULTI_BOUNDARY") {
                    break;
                }
            }
        }
        assert!(multi_text.contains("READY_MULTI_BOUNDARY"));

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_boundary_multi".to_owned(),
                prompt: "MULTI_STEER_1".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("first multi steer");

        // 1通目の応答 RESP1 が始まった直後に 2通目の steer を送る
        let resp1_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while let Ok(Some(ev)) = tokio::time::timeout_at(resp1_deadline, rx.recv()).await {
            if let NormalizedAgentEvent::TextDelta { delta, .. } = ev {
                multi_text.push_str(&delta);
                if multi_text.contains("RESP1:") {
                    break;
                }
            }
        }
        assert!(multi_text.contains("MULTI_STEER_1"));

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_boundary_multi".to_owned(),
                prompt: "MULTI_STEER_2".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("second multi steer");

        let (multi_rest, multi_stop, _) =
            collect_turn_text_and_stop(&mut rx, "turn_boundary_multi").await;
        assert_eq!(multi_stop, TurnStopReason::Completed);
        assert!(multi_rest.contains("RESP2:"));
        assert!(multi_rest.contains("MULTI_STEER_2"));

        // (d) 後続応答が来ない場合は BgIdleTimeout でエラー終了しプロセスを回収する
        let timeout_driver = ClaudeCliDriver::new(
            "claude-steer-timeout",
            "Claude Steer Timeout",
            bin.to_string_lossy().into_owned(),
            vec![],
        )
        .with_post_result_exit_grace(Duration::from_millis(80))
        .with_post_result_bg_idle_timeout(Duration::from_millis(200));
        let (tx_to, mut rx_to) = mpsc::channel(64);
        let timeout_session = timeout_driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "sess_steer_timeout".to_owned(),
                    driver_id: "claude-steer-timeout".to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: work_dir.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
                tx_to,
            )
            .await
            .expect("start timeout session");

        timeout_session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer_timeout".to_owned(),
                prompt: "STEER_BOUNDARY_TIMEOUT".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send timeout turn");

        let ready_to_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut ready_to = String::new();
        while let Ok(Some(ev)) = tokio::time::timeout_at(ready_to_deadline, rx_to.recv()).await {
            if let NormalizedAgentEvent::TextDelta { delta, .. } = ev {
                ready_to.push_str(&delta);
                if ready_to.contains("READY_STEER_TIMEOUT") {
                    break;
                }
            }
        }
        assert!(ready_to.contains("READY_STEER_TIMEOUT"));

        timeout_session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_steer_timeout".to_owned(),
                prompt: "NO_FOLLOWUP".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("steer for timeout test");

        let mut err_code = None;
        let mut timeout_stop = None;
        let timeout_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(ev)) = tokio::time::timeout_at(timeout_deadline, rx_to.recv()).await {
            match ev {
                NormalizedAgentEvent::SessionError { code, .. } => {
                    err_code = Some(code);
                }
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason,
                } if turn_id == "turn_steer_timeout" => {
                    timeout_stop = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(err_code.as_deref(), Some("claude_cli_steer_timeout"));
        assert_eq!(timeout_stop, Some(TurnStopReason::Error));
        assert!(timeout_session.tracked_pids().is_empty());

        timeout_session
            .shutdown()
            .await
            .expect("shutdown timeout session");
        session.shutdown().await.expect("shutdown session");
        let _ = std::fs::remove_dir_all(&work_dir);
    }
}
