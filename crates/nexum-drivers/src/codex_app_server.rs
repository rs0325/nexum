#![forbid(unsafe_code)]
//! 公式 `codex app-server` ネイティブ Rust JSON-RPC 2.0 ドライバー実装。
//!
//! 永続的な `codex app-server` 子プロセスと標準入出力上の NDJSON (JSON-RPC 2.0) で通信し、
//! ストリーミング出力・スレッド再開・双方向承認リクエスト（コマンド実行 / ファイル変更 /
//! 追加権限）・`item/tool/requestUserInput` による Inbox 質問応答を提供する。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, AuthLayer,
    DriverAvailability, DriverCapabilities, DriverTurnInput, ExecutionTarget, NormalizedAgentEvent,
    PermissionMode, PromptAttachmentKind, TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::presets::ExternalAgentPreset;
use nexum_core::security::{sanitize_plan_cli_env, validate_workspace_root};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::runtime_override::{
    DriverRuntimeOverride, apply_home_dir_env, find_executable, resolve_command_availability,
    validate_binary_path_override,
};

const MAX_RESOLVED_SERVER_REQUESTS: usize = 512;

const MAX_STDOUT_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const STDIN_CHANNEL_CAPACITY: usize = 256;
const MAX_CONCURRENT_SERVER_REQUESTS: usize = 64;
const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const INTERRUPT_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_secs(2);
const STEER_TURN_ID_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const ATTENTION_EVENT_SEND_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_TOOL_SUMMARY_CHARS: usize = 240;

/// 双方向承認・ユーザー入力リクエストの既定待機タイムアウト。
///
/// ユーザー回答を待つ途中で自動拒否・クローズされないよう既定は無制限（`None`）とし、
/// ターンキャンセル・セッション停止・サーバー側外部解決時に即時解放する。
pub const DEFAULT_APPROVAL_TIMEOUT: Option<Duration> = None;

const CLIENT_INFO_NAME: &str = "codex-app-server-client";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 公式 `codex app-server` と JSON-RPC 2.0 で通信するドライバー。
#[derive(Debug, Clone)]
pub struct CodexAppServerDriver {
    driver_id: String,
    display_name: String,
    command: String,
    args: Vec<String>,
    auth_layer: AuthLayer,
    supports_native_resume: bool,
    supports_fork_session: bool,
    home_dir_env: Option<String>,
    approval_timeout: Option<Duration>,
    runtime_override: Arc<RwLock<DriverRuntimeOverride>>,
}

impl CodexAppServerDriver {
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
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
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
            supports_fork_session: false,
            home_dir_env: None,
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
            runtime_override: Arc::new(RwLock::new(DriverRuntimeOverride::default())),
        }
    }

    /// 承認・ユーザー入力リクエストの待機タイムアウトを上書きする（主にテスト用）。
    pub fn with_approval_timeout(mut self, timeout: Duration) -> Self {
        self.approval_timeout = Some(timeout);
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

impl AgentDriver for CodexAppServerDriver {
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
        let ov = self.runtime_override();
        let driver_id = self.driver_id.clone();
        let default_command = self.command.clone();
        let args = self.args.clone();
        let auth_layer = self.auth_layer;
        let approval_timeout = self.approval_timeout;
        let home_dir_env = ov
            .home_dir_env
            .clone()
            .or_else(|| self.home_dir_env.clone());

        Box::pin(async move {
            if !ov.enabled {
                return Err(DriverError::Unavailable(format!(
                    "driver '{driver_id}' is disabled by provider connection settings"
                )));
            }
            let command = match ov.binary_path.as_deref() {
                Some(raw) => validate_binary_path_override(raw)?,
                None => default_command,
            };

            let working_dir = validate_local_target(&spec.target)?;
            if let Some(model) = spec.model_override.as_deref() {
                validate_cli_arg_value("model_override", model)?;
            }
            if let Some(resume_id) = spec.resume_external_id.as_deref() {
                validate_cli_arg_value("resume_external_id", resume_id)?;
            }
            let _ = normalize_codex_reasoning_effort(spec.reasoning_effort.as_deref())?;

            let resolved_command =
                find_executable(&command).unwrap_or_else(|| PathBuf::from(&command));
            let mut cmd = Command::new(&resolved_command);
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
            apply_home_dir_env(&mut cmd, home_dir_env.as_deref(), ov.home_dir.as_deref())?;

            let mut child = cmd.spawn().map_err(|err| {
                DriverError::ProcessFailed(format!("failed to spawn command '{command}': {err}"))
            })?;
            let child_pid_val = child.id().unwrap_or(0);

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

            match CodexAppServerLiveSession::start_with_streams(
                stdin,
                stdout,
                working_dir,
                spec,
                event_tx,
                approval_timeout,
                child_pid_val,
                Some(child),
                Some(stderr_handle),
            )
            .await
            {
                Ok(session) => Ok(Arc::new(session) as Arc<dyn LiveSession>),
                Err(err) => Err(err),
            }
        })
    }
}

#[derive(Debug, Clone)]
struct JsonRpcErrorPayload {
    code: i64,
    message: String,
    data: Option<Value>,
}

enum RpcCallError {
    JsonRpc(JsonRpcErrorPayload),
    Transport(DriverError),
}

impl RpcCallError {
    fn into_driver_error(self, method: &str) -> DriverError {
        match self {
            Self::JsonRpc(rpc_err) => DriverError::ProtocolError(format!(
                "codex app-server '{method}' failed (code {}): {}",
                rpc_err.code, rpc_err.message
            )),
            Self::Transport(err) => err,
        }
    }
}

type PendingRpcMap =
    Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, JsonRpcErrorPayload>>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TokenUsageCounters {
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
}

impl TokenUsageCounters {
    fn from_value(obj: &Value) -> Self {
        Self {
            input_tokens: obj.get("inputTokens").and_then(Value::as_u64).unwrap_or(0),
            output_tokens: obj.get("outputTokens").and_then(Value::as_u64).unwrap_or(0),
            cached_input_tokens: obj
                .get("cachedInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_creation_input_tokens: obj
                .get("cacheWriteInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        }
    }

    fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached_input_tokens == 0
            && self.cache_creation_input_tokens == 0
    }

    fn is_monotonic_from(&self, prev: &Self) -> bool {
        self.input_tokens >= prev.input_tokens
            && self.output_tokens >= prev.output_tokens
            && self.cached_input_tokens >= prev.cached_input_tokens
            && self.cache_creation_input_tokens >= prev.cache_creation_input_tokens
    }

    fn delta_from(&self, prev: &Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_sub(prev.input_tokens),
            output_tokens: self.output_tokens.saturating_sub(prev.output_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(prev.cached_input_tokens),
            cache_creation_input_tokens: self
                .cache_creation_input_tokens
                .saturating_sub(prev.cache_creation_input_tokens),
        }
    }
}

#[derive(Debug)]
enum AttentionOutcome {
    Decision(AttentionDecision),
    ResolvedExternally,
    Cancelled,
    TimedOut,
    ChannelUnavailable,
}

#[derive(Debug, Clone)]
enum PendingAttentionKind {
    CommandApproval,
    FileChangeApproval,
    PermissionsApproval,
    UserInputQuestion,
}

struct PendingAttention {
    turn_seq: u64,
    request_id_key: String,
    kind: PendingAttentionKind,
    resolved_externally: Arc<AtomicBool>,
    tx: oneshot::Sender<AttentionDecision>,
}

#[derive(Default)]
struct AttentionRegistry {
    pending: HashMap<String, PendingAttention>,
    resolved_server_requests: HashSet<String>,
    /// リーダー終了またはセッション停止により新規待機登録を受け付けない状態。
    closed: bool,
}

type AttentionRegistryLock = Arc<std::sync::Mutex<AttentionRegistry>>;

struct ActiveTurnSignal {
    turn_seq: u64,
    client_turn_id: String,
    server_turn_id: Option<String>,
    server_turn_id_tx: watch::Sender<Option<String>>,
    streamed_text_item_ids: HashSet<String>,
    done_tx: Option<oneshot::Sender<TurnStopReason>>,
}

struct ActiveTurnTask {
    turn_seq: u64,
    turn_id: String,
    finishing: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
    force_cancel_tx: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

struct SessionRuntimeState {
    is_shutdown: bool,
    next_turn_seq: u64,
    active_turn: Option<ActiveTurnTask>,
    writer_handle: Option<JoinHandle<()>>,
    reader_handle: Option<JoinHandle<()>>,
    child: Option<Child>,
    stderr_handle: Option<JoinHandle<String>>,
}

/// 共有トランスポートおよびセッション状態。
struct SharedTransport {
    stdin_tx: mpsc::Sender<String>,
    next_rpc_id: AtomicU64,
    pending_rpc: PendingRpcMap,
    attention_registry: AttentionRegistryLock,
    active_turn_signal: std::sync::Mutex<Option<ActiveTurnSignal>>,
    last_reported_total: std::sync::Mutex<Option<TokenUsageCounters>>,
    was_resumed: AtomicBool,
    current_permission_mode: RwLock<PermissionMode>,
    session_command_approved: AtomicBool,
    session_file_approved: AtomicBool,
    is_shutting_down: AtomicBool,
    is_cancelling_turn: AtomicBool,
    approval_timeout: Option<Duration>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    server_req_semaphore: Arc<Semaphore>,
}

impl SharedTransport {
    async fn send_raw_json(&self, value: &Value) -> Result<(), DriverError> {
        let line = serde_json::to_string(value).map_err(|err| {
            DriverError::ProtocolError(format!("failed to serialize JSON-RPC: {err}"))
        })?;
        self.stdin_tx
            .send(line)
            .await
            .map_err(|_| DriverError::Io("codex app-server stdin channel closed".to_owned()))
    }

    async fn send_request_detailed(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcCallError> {
        let id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending_rpc
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(id, tx);
        }

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if let Err(err) = self.send_raw_json(&req).await {
            if let Ok(mut guard) = self.pending_rpc.lock() {
                guard.remove(&id);
            }
            return Err(RpcCallError::Transport(err));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(rpc_err))) => Err(RpcCallError::JsonRpc(rpc_err)),
            Ok(Err(_)) => Err(RpcCallError::Transport(DriverError::Io(format!(
                "codex app-server closed before responding to '{method}'"
            )))),
            Err(_) => {
                if let Ok(mut guard) = self.pending_rpc.lock() {
                    guard.remove(&id);
                }
                Err(RpcCallError::Transport(DriverError::ProtocolError(
                    format!("codex app-server '{method}' timed out"),
                )))
            }
        }
    }

    async fn send_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, DriverError> {
        self.send_request_detailed(method, params, timeout)
            .await
            .map_err(|err| err.into_driver_error(method))
    }

    async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), DriverError> {
        let msg = match params {
            Some(p) => json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": p,
            }),
            None => json!({
                "jsonrpc": "2.0",
                "method": method,
            }),
        };
        self.send_raw_json(&msg).await
    }

    async fn send_response(&self, id: Value, result: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        let _ = self.send_raw_json(&msg).await;
    }

    async fn send_error_response(&self, id: Value, code: i64, message: &str) {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        });
        let _ = self.send_raw_json(&msg).await;
    }

    fn try_send_error_response(&self, id: Value, code: i64, message: &str) {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        });
        if let Ok(line) = serde_json::to_string(&msg) {
            let _ = self.stdin_tx.try_send(line);
        }
    }

    fn active_turn_context(&self) -> (u64, String) {
        let guard = self
            .active_turn_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some(sig) => (sig.turn_seq, sig.client_turn_id.clone()),
            None => (0, String::new()),
        }
    }

    fn permission_mode(&self) -> PermissionMode {
        self.current_permission_mode
            .read()
            .map(|guard| *guard)
            .unwrap_or(PermissionMode::ApprovalRequired)
    }

    fn cancel_attentions_for_turn(&self, turn_seq: Option<u64>) {
        let mut reg = self
            .attention_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keys: Vec<String> = reg
            .pending
            .iter()
            .filter(|(_, entry)| turn_seq.is_none_or(|seq| entry.turn_seq == seq))
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(entry) = reg.pending.remove(&key) {
                drop(entry.tx);
            }
        }
        reg.resolved_server_requests.clear();
    }

    /// トランスポート終了・シャットダウン時にレジストリをクローズし、待機中の全項目を解放する。
    fn close_attentions(&self) {
        let drained: Vec<PendingAttention> = {
            let mut reg = self
                .attention_registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reg.closed = true;
            reg.resolved_server_requests.clear();
            reg.pending.drain().map(|(_, entry)| entry).collect()
        };
        drop(drained);
    }

    fn mark_server_request_resolved(&self, request_id: &Value) {
        let target_key = canonical_request_id_key(request_id);
        let mut reg = self
            .attention_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if reg.resolved_server_requests.len() >= MAX_RESOLVED_SERVER_REQUESTS {
            reg.resolved_server_requests.clear();
        }
        reg.resolved_server_requests.insert(target_key.clone());
        let keys: Vec<String> = reg
            .pending
            .iter()
            .filter(|(_, entry)| entry.request_id_key == target_key)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(entry) = reg.pending.remove(&key) {
                entry.resolved_externally.store(true, Ordering::SeqCst);
                drop(entry.tx);
            }
        }
    }

    fn fail_all_pending_rpc(&self) {
        let mut guard = self
            .pending_rpc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear();
    }

    fn finish_active_turn_signal(&self, stop_reason: TurnStopReason) {
        let done_tx = {
            let mut guard = self
                .active_turn_signal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.as_mut().and_then(|sig| sig.done_tx.take())
        };
        if let Some(tx) = done_tx {
            let _ = tx.send(stop_reason);
        }
    }

    fn set_server_turn_id(&self, expected_turn_seq: Option<u64>, server_tid: &str) {
        let mut guard = self
            .active_turn_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sig) = guard.as_mut()
            && expected_turn_seq.is_none_or(|seq| sig.turn_seq == seq)
            && sig.server_turn_id.is_none()
        {
            let owned = server_tid.to_owned();
            sig.server_turn_id = Some(owned.clone());
            sig.server_turn_id_tx.send_replace(Some(owned));
        }
    }

    fn is_turn_active(&self, turn_seq: u64) -> bool {
        let guard = self
            .active_turn_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .is_some_and(|sig| sig.turn_seq == turn_seq && sig.done_tx.is_some())
    }
}

fn build_codex_user_input_items(input: &DriverTurnInput) -> Value {
    let mut items = Vec::with_capacity(1 + input.attachments.len());
    let has_local_image = input
        .attachments
        .iter()
        .any(|att| att.kind == PromptAttachmentKind::Image && !att.staged_path.is_empty());
    if !input.prompt.is_empty() || !has_local_image {
        items.push(json!({ "type": "text", "text": input.prompt }));
    }
    for att in &input.attachments {
        if att.kind == PromptAttachmentKind::Image && !att.staged_path.is_empty() {
            items.push(json!({
                "type": "localImage",
                "path": att.staged_path,
            }));
        }
    }
    Value::Array(items)
}

fn json_value_contains_ascii_case_insensitive(value: &Value, needle_lower: &str) -> bool {
    match value {
        Value::String(s) => s.to_ascii_lowercase().contains(needle_lower),
        Value::Array(arr) => arr
            .iter()
            .any(|v| json_value_contains_ascii_case_insensitive(v, needle_lower)),
        Value::Object(map) => map.iter().any(|(k, v)| {
            k.to_ascii_lowercase().contains(needle_lower)
                || json_value_contains_ascii_case_insensitive(v, needle_lower)
        }),
        _ => false,
    }
}

fn classify_steer_jsonrpc_error(
    rpc_err: &JsonRpcErrorPayload,
    turn_still_active: bool,
) -> DriverError {
    let msg_lower = rpc_err.message.to_ascii_lowercase();
    let is_method_not_found = rpc_err.code == -32601;
    let is_legacy_unknown_variant = (rpc_err.code == -32600 || rpc_err.code == -32602)
        && msg_lower.contains("unknown variant")
        && msg_lower.contains("turn/steer");
    let is_not_steerable = msg_lower.contains("activeturnnotsteerable")
        || rpc_err.data.as_ref().is_some_and(|d| {
            json_value_contains_ascii_case_insensitive(d, "activeturnnotsteerable")
        });

    if is_method_not_found || is_legacy_unknown_variant || is_not_steerable {
        return DriverError::Unsupported(format!(
            "codex app-server 'turn/steer' unsupported (code {}): {}",
            rpc_err.code, rpc_err.message
        ));
    }

    let is_turn_ended_race = !turn_still_active
        || msg_lower.contains("expectedturnid")
        || msg_lower.contains("no active turn")
        || rpc_err.data.as_ref().is_some_and(|d| {
            json_value_contains_ascii_case_insensitive(d, "expectedturnid")
                || json_value_contains_ascii_case_insensitive(d, "no active turn")
        });

    if is_turn_ended_race {
        return DriverError::InvalidState(format!(
            "codex turn ended before steer completed (code {}): {}",
            rpc_err.code, rpc_err.message
        ));
    }

    DriverError::ProtocolError(format!(
        "codex app-server 'turn/steer' failed (code {}): {}",
        rpc_err.code, rpc_err.message
    ))
}

struct CodexAppServerLiveSession {
    external_session_id: String,
    model_override: Option<String>,
    reasoning_effort: Option<String>,
    transport: Arc<SharedTransport>,
    child_pid: Arc<AtomicU32>,
    state: Arc<Mutex<SessionRuntimeState>>,
}

impl CodexAppServerLiveSession {
    #[allow(clippy::too_many_arguments)]
    async fn start_with_streams<W, R>(
        stdin: W,
        stdout: R,
        working_dir: PathBuf,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
        approval_timeout: Option<Duration>,
        child_pid_val: u32,
        mut child: Option<Child>,
        mut stderr_handle: Option<JoinHandle<String>>,
    ) -> Result<Self, DriverError>
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(STDIN_CHANNEL_CAPACITY);

        let writer_handle = tokio::spawn(async move {
            let mut writer = stdin;
            while let Some(mut line) = stdin_rx.recv().await {
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        });

        let model_override = spec
            .model_override
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let reasoning_effort =
            normalize_codex_reasoning_effort(spec.reasoning_effort.as_deref())?.map(str::to_owned);
        let resume_external_id = spec
            .resume_external_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let transport = Arc::new(SharedTransport {
            stdin_tx,
            next_rpc_id: AtomicU64::new(1),
            pending_rpc: Arc::new(std::sync::Mutex::new(HashMap::new())),
            attention_registry: Arc::new(std::sync::Mutex::new(AttentionRegistry::default())),
            active_turn_signal: std::sync::Mutex::new(None),
            last_reported_total: std::sync::Mutex::new(None),
            was_resumed: AtomicBool::new(false),
            current_permission_mode: RwLock::new(spec.permission_mode),
            session_command_approved: AtomicBool::new(false),
            session_file_approved: AtomicBool::new(false),
            is_shutting_down: AtomicBool::new(false),
            is_cancelling_turn: AtomicBool::new(false),
            approval_timeout,
            event_tx: event_tx.clone(),
            server_req_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SERVER_REQUESTS)),
        });

        let reader_transport = Arc::clone(&transport);
        let reader_handle = tokio::spawn(async move {
            run_stdout_reader(stdout, reader_transport).await;
        });

        let init_result = initialize_and_bind_thread(
            &transport,
            &working_dir,
            resume_external_id.as_deref(),
            spec.fork_session,
            model_override.as_deref(),
            spec.permission_mode,
        )
        .await;

        let external_session_id = match init_result {
            Ok(thread_id) => thread_id,
            Err(err) => {
                transport.is_shutting_down.store(true, Ordering::SeqCst);
                transport.close_attentions();
                transport.fail_all_pending_rpc();
                writer_handle.abort();
                reader_handle.abort();
                let _ = writer_handle.await;
                let _ = reader_handle.await;
                if let Some(mut c) = child.take() {
                    reap_child(&mut c).await;
                }
                if let Some(sh) = stderr_handle.take() {
                    let _ = drain_stderr_with_timeout(sh).await;
                }
                return Err(err);
            }
        };

        let _ = event_tx
            .send(NormalizedAgentEvent::ExternalSessionBound {
                external_session_id: external_session_id.clone(),
            })
            .await;

        Ok(Self {
            external_session_id,
            model_override,
            reasoning_effort,
            transport,
            child_pid: Arc::new(AtomicU32::new(child_pid_val)),
            state: Arc::new(Mutex::new(SessionRuntimeState {
                is_shutdown: false,
                next_turn_seq: 0,
                active_turn: None,
                writer_handle: Some(writer_handle),
                reader_handle: Some(reader_handle),
                child,
                stderr_handle,
            })),
        })
    }
}

async fn initialize_and_bind_thread(
    transport: &SharedTransport,
    working_dir: &Path,
    resume_external_id: Option<&str>,
    fork_session: bool,
    model_override: Option<&str>,
    permission_mode: PermissionMode,
) -> Result<String, DriverError> {
    let init_params = json!({
        "clientInfo": {
            "name": CLIENT_INFO_NAME,
            "title": null,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": true,
        }
    });
    transport
        .send_request("initialize", init_params, INIT_TIMEOUT)
        .await?;
    transport.send_notification("initialized", None).await?;

    let (approval_policy, sandbox_mode) = map_thread_policies(permission_mode);
    let cwd_str = working_dir.to_string_lossy().into_owned();

    if let Some(resume_id) = resume_external_id
        && !fork_session
    {
        let mut resume_params = Map::new();
        resume_params.insert("threadId".to_owned(), Value::String(resume_id.to_owned()));
        resume_params.insert("cwd".to_owned(), Value::String(cwd_str.clone()));
        resume_params.insert(
            "approvalPolicy".to_owned(),
            Value::String(approval_policy.to_owned()),
        );
        resume_params.insert("sandbox".to_owned(), Value::String(sandbox_mode.to_owned()));
        if let Some(model) = model_override {
            resume_params.insert("model".to_owned(), Value::String(model.to_owned()));
        }

        match transport
            .send_request_detailed("thread/resume", Value::Object(resume_params), INIT_TIMEOUT)
            .await
        {
            Ok(resp) => {
                transport.was_resumed.store(true, Ordering::Release);
                let thread_id = extract_thread_id(&resp).unwrap_or_else(|| resume_id.to_owned());
                return Ok(thread_id);
            }
            // JSON-RPC プロトコルエラー（対象スレッド未存在等）時のみ thread/start へフォールバックする。
            Err(RpcCallError::JsonRpc(_)) => {}
            // I/O エラーやタイムアウト時はフォールバックせず即時エラー返却する。
            Err(RpcCallError::Transport(err)) => return Err(err),
        }
    }

    let mut start_params = Map::new();
    start_params.insert("cwd".to_owned(), Value::String(cwd_str));
    start_params.insert(
        "approvalPolicy".to_owned(),
        Value::String(approval_policy.to_owned()),
    );
    start_params.insert("sandbox".to_owned(), Value::String(sandbox_mode.to_owned()));
    if let Some(model) = model_override {
        start_params.insert("model".to_owned(), Value::String(model.to_owned()));
    }

    let start_resp = transport
        .send_request("thread/start", Value::Object(start_params), INIT_TIMEOUT)
        .await?;
    extract_thread_id(&start_resp).ok_or_else(|| {
        DriverError::ProtocolError(
            "codex app-server thread/start response missing thread.id".to_owned(),
        )
    })
}

fn extract_thread_id(resp: &Value) -> Option<String> {
    resp.get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn map_thread_policies(mode: PermissionMode) -> (&'static str, &'static str) {
    match mode {
        PermissionMode::ApprovalRequired => ("untrusted", "workspace-write"),
        PermissionMode::AutoEdit => ("untrusted", "workspace-write"),
        PermissionMode::Auto => ("untrusted", "workspace-write"),
        PermissionMode::FullAccess => ("never", "danger-full-access"),
        PermissionMode::Plan => ("untrusted", "read-only"),
    }
}

fn map_turn_policies(mode: PermissionMode) -> (&'static str, Value) {
    match mode {
        PermissionMode::ApprovalRequired => ("untrusted", json!({ "type": "workspaceWrite" })),
        PermissionMode::AutoEdit => ("untrusted", json!({ "type": "workspaceWrite" })),
        PermissionMode::Auto => ("untrusted", json!({ "type": "workspaceWrite" })),
        PermissionMode::FullAccess => ("never", json!({ "type": "dangerFullAccess" })),
        PermissionMode::Plan => ("untrusted", json!({ "type": "readOnly" })),
    }
}

fn permission_mode_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Plan => 0,
        PermissionMode::ApprovalRequired => 1,
        PermissionMode::AutoEdit => 2,
        PermissionMode::Auto => 3,
        PermissionMode::FullAccess => 4,
    }
}

impl LiveSession for CodexAppServerLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some(self.external_session_id.clone())
    }

    fn tracked_pids(&self) -> Vec<u32> {
        if self.transport.is_shutting_down.load(Ordering::Acquire) {
            return Vec::new();
        }
        let pid = self.child_pid.load(Ordering::Acquire);
        if pid != 0 { vec![pid] } else { Vec::new() }
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let turn_reasoning_effort = match input.reasoning_effort.as_deref() {
                Some(raw) => normalize_codex_reasoning_effort(Some(raw))?.map(str::to_owned),
                None => self.reasoning_effort.clone(),
            };

            let mut guard = loop {
                let mut guard = self.state.lock().await;
                if guard.is_shutdown {
                    return Err(DriverError::InvalidState(
                        "codex app-server session is already shut down".to_owned(),
                    ));
                }
                let finished_turn = if let Some(active) = guard.active_turn.as_ref() {
                    if active.finishing.load(Ordering::SeqCst) || active.handle.is_finished() {
                        guard.active_turn.take()
                    } else {
                        return Err(DriverError::InvalidState(
                            "a turn is already running in this codex app-server session".to_owned(),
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

            let user_input_items = build_codex_user_input_items(&input);
            let turn_id = input.turn_id;
            let turn_id_for_active = turn_id.clone();
            self.transport
                .is_cancelling_turn
                .store(false, Ordering::SeqCst);
            if let Ok(mut perm_guard) = self.transport.current_permission_mode.write() {
                let prev_mode = *perm_guard;
                if permission_mode_rank(input.permission_mode) < permission_mode_rank(prev_mode) {
                    self.transport
                        .session_command_approved
                        .store(false, Ordering::Release);
                    self.transport
                        .session_file_approved
                        .store(false, Ordering::Release);
                }
                *perm_guard = input.permission_mode;
            }

            let (turn_done_tx, turn_done_rx) = oneshot::channel::<TurnStopReason>();
            let (server_turn_id_tx, _server_turn_id_rx) = watch::channel(None);
            {
                let mut sig_guard = self
                    .transport
                    .active_turn_signal
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *sig_guard = Some(ActiveTurnSignal {
                    turn_seq,
                    client_turn_id: turn_id.clone(),
                    server_turn_id: None,
                    server_turn_id_tx,
                    streamed_text_item_ids: HashSet::new(),
                    done_tx: Some(turn_done_tx),
                });
            }

            let _ = self
                .transport
                .event_tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .await;

            let cancel_requested = Arc::new(AtomicBool::new(false));
            let cancel_flag = Arc::clone(&cancel_requested);
            let (force_cancel_tx, mut force_cancel_rx) = oneshot::channel::<()>();

            let transport = Arc::clone(&self.transport);
            let thread_id = self.external_session_id.clone();
            let model_override = self.model_override.clone();
            let state = Arc::downgrade(&self.state);
            let permission_mode = input.permission_mode;

            let handle = tokio::spawn(async move {
                let (approval_policy, sandbox_policy) = map_turn_policies(permission_mode);
                let mut params = Map::new();
                params.insert("threadId".to_owned(), Value::String(thread_id.clone()));
                params.insert("input".to_owned(), user_input_items);
                params.insert(
                    "approvalPolicy".to_owned(),
                    Value::String(approval_policy.to_owned()),
                );
                params.insert("sandboxPolicy".to_owned(), sandbox_policy);
                if let Some(model) = model_override {
                    params.insert("model".to_owned(), Value::String(model));
                }
                if let Some(effort) = turn_reasoning_effort {
                    params.insert("effort".to_owned(), Value::String(effort));
                }

                let start_res = tokio::select! {
                    biased;
                    _ = &mut force_cancel_rx => None,
                    res = transport.send_request("turn/start", Value::Object(params), RPC_TIMEOUT) => Some(res),
                };

                let stop_reason = match start_res {
                    None => TurnStopReason::Cancelled,
                    Some(Ok(resp)) => {
                        let server_turn_id = resp
                            .get("turn")
                            .and_then(|t| t.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(ref server_tid) = server_turn_id {
                            transport.set_server_turn_id(Some(turn_seq), server_tid);
                        }

                        if cancel_flag.load(Ordering::SeqCst)
                            && let Some(server_tid) = server_turn_id
                        {
                            let _ = transport
                                .send_request(
                                    "turn/interrupt",
                                    json!({
                                        "threadId": thread_id,
                                        "turnId": server_tid,
                                    }),
                                    INTERRUPT_RPC_TIMEOUT,
                                )
                                .await;
                        }

                        tokio::select! {
                            biased;
                            _ = &mut force_cancel_rx => TurnStopReason::Cancelled,
                            done = turn_done_rx => {
                                match done {
                                    Ok(reason) => reason,
                                    Err(_) => {
                                        if cancel_flag.load(Ordering::SeqCst) {
                                            TurnStopReason::Cancelled
                                        } else {
                                            let _ = transport.event_tx.send(NormalizedAgentEvent::SessionError {
                                                code: "codex_connection_closed".to_owned(),
                                                message: "codex app-server terminated before turn completed".to_owned(),
                                            }).await;
                                            TurnStopReason::Error
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        if cancel_flag.load(Ordering::SeqCst) {
                            TurnStopReason::Cancelled
                        } else {
                            let _ = transport
                                .event_tx
                                .send(NormalizedAgentEvent::SessionError {
                                    code: "codex_turn_start_error".to_owned(),
                                    message: err.to_string(),
                                })
                                .await;
                            TurnStopReason::Error
                        }
                    }
                };

                {
                    let mut sig_guard = transport
                        .active_turn_signal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if sig_guard
                        .as_ref()
                        .is_some_and(|sig| sig.turn_seq == turn_seq)
                    {
                        *sig_guard = None;
                    }
                }
                transport.cancel_attentions_for_turn(Some(turn_seq));
                if !finishing_for_task.swap(true, Ordering::SeqCst) {
                    let _ = transport
                        .event_tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id,
                            stop_reason,
                        })
                        .await;
                }
                transport.is_cancelling_turn.store(false, Ordering::SeqCst);
                clear_active_turn(&state, turn_seq).await;
            });

            guard.active_turn = Some(ActiveTurnTask {
                turn_seq,
                turn_id: turn_id_for_active,
                finishing,
                cancel_requested,
                force_cancel_tx: Some(force_cancel_tx),
                handle,
            });
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if self.transport.is_shutting_down.load(Ordering::SeqCst)
                || self.transport.is_cancelling_turn.load(Ordering::SeqCst)
            {
                return Err(DriverError::InvalidState(
                    "no active codex turn to steer".to_owned(),
                ));
            }

            let active_snapshot = {
                let sig_guard = self
                    .transport
                    .active_turn_signal
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                sig_guard
                    .as_ref()
                    .filter(|sig| sig.done_tx.is_some())
                    .map(|sig| {
                        (
                            sig.turn_seq,
                            sig.server_turn_id.clone(),
                            sig.server_turn_id_tx.subscribe(),
                        )
                    })
            };

            let Some((turn_seq, initial_server_turn_id, mut server_turn_id_rx)) = active_snapshot
            else {
                return Err(DriverError::InvalidState(
                    "no active codex turn to steer".to_owned(),
                ));
            };

            let server_turn_id = match initial_server_turn_id {
                Some(id) => id,
                None => {
                    let wait_fut = async {
                        loop {
                            if self.transport.is_shutting_down.load(Ordering::Acquire)
                                || self.transport.is_cancelling_turn.load(Ordering::Acquire)
                                || !self.transport.is_turn_active(turn_seq)
                            {
                                return Err(DriverError::InvalidState(
                                    "no active codex turn to steer".to_owned(),
                                ));
                            }
                            if let Some(id) = server_turn_id_rx.borrow_and_update().clone() {
                                return Ok(id);
                            }
                            if server_turn_id_rx.changed().await.is_err() {
                                return Err(DriverError::InvalidState(
                                    "no active codex turn to steer".to_owned(),
                                ));
                            }
                        }
                    };
                    match tokio::time::timeout(STEER_TURN_ID_WAIT_TIMEOUT, wait_fut).await {
                        Ok(res) => res?,
                        Err(_) => {
                            return Err(DriverError::InvalidState(
                                "timed out waiting for codex server turn id".to_owned(),
                            ));
                        }
                    }
                }
            };

            if self.transport.is_shutting_down.load(Ordering::Acquire)
                || self.transport.is_cancelling_turn.load(Ordering::Acquire)
                || !self.transport.is_turn_active(turn_seq)
            {
                return Err(DriverError::InvalidState(
                    "no active codex turn to steer".to_owned(),
                ));
            }

            let params = json!({
                "threadId": self.external_session_id,
                "expectedTurnId": server_turn_id,
                "input": build_codex_user_input_items(&input),
            });
            let res = self
                .transport
                .send_request_detailed("turn/steer", params, RPC_TIMEOUT)
                .await;

            let turn_still_active = !self.transport.is_shutting_down.load(Ordering::Acquire)
                && !self.transport.is_cancelling_turn.load(Ordering::Acquire)
                && self.transport.is_turn_active(turn_seq);

            match res {
                Ok(_) => Ok(()),
                Err(RpcCallError::JsonRpc(rpc_err)) => {
                    Err(classify_steer_jsonrpc_error(&rpc_err, turn_still_active))
                }
                Err(RpcCallError::Transport(err)) => {
                    if !turn_still_active {
                        Err(DriverError::InvalidState(
                            "codex turn ended before steer completed".to_owned(),
                        ))
                    } else {
                        Err(err)
                    }
                }
            }
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            self.transport
                .is_cancelling_turn
                .store(true, Ordering::SeqCst);
            self.transport.cancel_attentions_for_turn(None);

            let active = {
                let mut guard = self.state.lock().await;
                guard.active_turn.take()
            };

            if let Some(mut turn) = active {
                turn.cancel_requested.store(true, Ordering::SeqCst);
                let server_turn_id = {
                    let sig_guard = self
                        .transport
                        .active_turn_signal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    sig_guard
                        .as_ref()
                        .and_then(|sig| sig.server_turn_id.clone())
                };

                if let Some(server_tid) = server_turn_id {
                    let _ = self
                        .transport
                        .send_request(
                            "turn/interrupt",
                            json!({
                                "threadId": self.external_session_id,
                                "turnId": server_tid,
                            }),
                            INTERRUPT_RPC_TIMEOUT,
                        )
                        .await;
                }

                let mut handle = turn.handle;
                let forced_timeout =
                    match tokio::time::timeout(CANCEL_WAIT_TIMEOUT, &mut handle).await {
                        Ok(_) => false,
                        Err(_) => {
                            if let Some(tx) = turn.force_cancel_tx.take() {
                                let _ = tx.send(());
                            }
                            if tokio::time::timeout(CANCEL_WAIT_TIMEOUT, &mut handle)
                                .await
                                .is_err()
                            {
                                handle.abort();
                                let _ = handle.await;
                                {
                                    let mut sig_guard = self
                                        .transport
                                        .active_turn_signal
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                    if sig_guard
                                        .as_ref()
                                        .is_some_and(|sig| sig.turn_seq == turn.turn_seq)
                                    {
                                        *sig_guard = None;
                                    }
                                }
                                if !turn.finishing.swap(true, Ordering::SeqCst) {
                                    let _ = self
                                        .transport
                                        .event_tx
                                        .send(NormalizedAgentEvent::TurnFinished {
                                            turn_id: turn.turn_id.clone(),
                                            stop_reason: TurnStopReason::Cancelled,
                                        })
                                        .await;
                                }
                            }
                            true
                        }
                    };

                if forced_timeout {
                    self.transport
                        .is_shutting_down
                        .store(true, Ordering::SeqCst);
                    self.transport.close_attentions();
                    self.transport.fail_all_pending_rpc();
                    let (writer_handle, reader_handle, child, stderr_handle) = {
                        let mut guard = self.state.lock().await;
                        guard.is_shutdown = true;
                        (
                            guard.writer_handle.take(),
                            guard.reader_handle.take(),
                            guard.child.take(),
                            guard.stderr_handle.take(),
                        )
                    };
                    teardown_session_resources(
                        writer_handle,
                        reader_handle,
                        child,
                        stderr_handle,
                        &self.child_pid,
                    )
                    .await;
                    self.transport.close_attentions();
                }
            }

            self.transport.cancel_attentions_for_turn(None);
            self.transport
                .is_cancelling_turn
                .store(false, Ordering::SeqCst);
            Ok(())
        })
    }

    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let pending = {
                let mut reg = self
                    .transport
                    .attention_registry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(entry) = reg.pending.get(attention_id) else {
                    return Err(DriverError::InvalidState(format!(
                        "no pending Codex app-server attention for attention_id '{attention_id}'"
                    )));
                };
                validate_decision_for_kind(&entry.kind, &decision)?;
                reg.pending
                    .remove(attention_id)
                    .expect("entry just verified")
            };

            if pending.tx.send(decision).is_err() {
                return Err(DriverError::InvalidState(format!(
                    "Codex app-server attention '{attention_id}' is no longer waiting"
                )));
            }
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            self.transport
                .is_shutting_down
                .store(true, Ordering::SeqCst);
            self.transport.close_attentions();

            let (active_turn, writer_handle, reader_handle, child, stderr_handle) = {
                let mut guard = self.state.lock().await;
                guard.is_shutdown = true;
                (
                    guard.active_turn.take(),
                    guard.writer_handle.take(),
                    guard.reader_handle.take(),
                    guard.child.take(),
                    guard.stderr_handle.take(),
                )
            };

            self.transport.fail_all_pending_rpc();

            if let Some(mut turn) = active_turn {
                turn.cancel_requested.store(true, Ordering::SeqCst);
                if let Some(tx) = turn.force_cancel_tx.take() {
                    let _ = tx.send(());
                }
                if tokio::time::timeout(SHUTDOWN_GRACE_TIMEOUT, &mut turn.handle)
                    .await
                    .is_err()
                {
                    turn.handle.abort();
                    let _ = turn.handle.await;
                }
            }

            teardown_session_resources(
                writer_handle,
                reader_handle,
                child,
                stderr_handle,
                &self.child_pid,
            )
            .await;
            self.transport.close_attentions();
            Ok(())
        })
    }
}

fn validate_decision_for_kind(
    kind: &PendingAttentionKind,
    decision: &AttentionDecision,
) -> Result<(), DriverError> {
    match kind {
        PendingAttentionKind::CommandApproval
        | PendingAttentionKind::FileChangeApproval
        | PendingAttentionKind::PermissionsApproval => match decision {
            AttentionDecision::Approve
            | AttentionDecision::ApproveAlways
            | AttentionDecision::Deny { .. } => Ok(()),
            AttentionDecision::SelectOption { option_id }
                if matches!(option_id.as_str(), "approve" | "approve_always" | "deny") =>
            {
                Ok(())
            }
            _ => Err(DriverError::InvalidState(
                "unsupported attention decision for approval request".to_owned(),
            )),
        },
        PendingAttentionKind::UserInputQuestion => Ok(()),
    }
}

async fn clear_active_turn(state: &Weak<Mutex<SessionRuntimeState>>, turn_seq: u64) {
    if let Some(state) = state.upgrade() {
        let mut guard = state.lock().await;
        if guard
            .active_turn
            .as_ref()
            .is_some_and(|active| active.turn_seq == turn_seq)
        {
            guard.active_turn = None;
        }
    }
}

async fn teardown_session_resources(
    writer_handle: Option<JoinHandle<()>>,
    reader_handle: Option<JoinHandle<()>>,
    child: Option<Child>,
    stderr_handle: Option<JoinHandle<String>>,
    child_pid: &AtomicU32,
) {
    if let Some(handle) = writer_handle {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(handle) = reader_handle {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(mut c) = child {
        reap_child(&mut c).await;
    }
    child_pid.store(0, Ordering::Release);
    if let Some(handle) = stderr_handle {
        let _ = drain_stderr_with_timeout(handle).await;
    }
}

async fn run_stdout_reader<R>(stdout: R, transport: Arc<SharedTransport>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(stdout);
    loop {
        let line = match read_bounded_line(&mut reader, MAX_STDOUT_LINE_BYTES).await {
            Ok(Some(line)) => line,
            Ok(None) | Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        let id = msg.get("id").filter(|v| !v.is_null()).cloned();

        match (method, id) {
            (Some(method_name), Some(req_id)) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let transport_clone = Arc::clone(&transport);
                match transport.server_req_semaphore.clone().try_acquire_owned() {
                    Ok(permit) => {
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_server_request(transport_clone, req_id, &method_name, params)
                                .await;
                        });
                    }
                    Err(_) => {
                        transport.try_send_error_response(
                            req_id,
                            -32000,
                            "too many concurrent server requests",
                        );
                    }
                }
            }
            (Some(method_name), None) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                handle_server_notification(&transport, &method_name, params).await;
            }
            (None, Some(resp_id)) => {
                handle_rpc_response(&transport, &resp_id, &msg);
            }
            (None, None) => {}
        }
    }

    transport.close_attentions();
    transport.fail_all_pending_rpc();
    if !transport.is_shutting_down.load(Ordering::Acquire) {
        transport.finish_active_turn_signal(TurnStopReason::Error);
    }
}

fn handle_rpc_response(transport: &SharedTransport, resp_id: &Value, msg: &Value) {
    let Some(id) = resp_id.as_u64() else {
        return;
    };
    let sender = {
        let mut guard = transport
            .pending_rpc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&id)
    };
    let Some(tx) = sender else {
        return;
    };

    if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
        let code = err_obj
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(-32000);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error")
            .to_owned();
        let data = err_obj.get("data").cloned();
        let _ = tx.send(Err(JsonRpcErrorPayload {
            code,
            message,
            data,
        }));
    } else {
        let result = msg.get("result").cloned().unwrap_or(Value::Null);
        let _ = tx.send(Ok(result));
    }
}

async fn handle_server_notification(transport: &SharedTransport, method: &str, params: Value) {
    let (_, turn_id) = transport.active_turn_context();

    match method {
        "turn/started" => {
            if let Some(server_tid) = params
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
            {
                transport.set_server_turn_id(None, server_tid);
            }
        }
        "item/agentMessage/delta" | "item/plan/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                if let Some(item_id) = params.get("itemId").and_then(Value::as_str)
                    && let Ok(mut guard) = transport.active_turn_signal.lock()
                    && let Some(sig) = guard.as_mut()
                {
                    sig.streamed_text_item_ids.insert(item_id.to_owned());
                }
                let _ = transport
                    .event_tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id,
                        delta: delta.to_owned(),
                    })
                    .await;
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                let _ = transport
                    .event_tx
                    .send(NormalizedAgentEvent::ThoughtDelta {
                        turn_id,
                        delta: delta.to_owned(),
                    })
                    .await;
            }
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
            if let (Some(call_id), Some(delta)) = (
                params.get("itemId").and_then(Value::as_str),
                params.get("delta").and_then(Value::as_str),
            ) && !delta.is_empty()
            {
                let _ = transport
                    .event_tx
                    .send(NormalizedAgentEvent::ToolCallOutputDelta {
                        turn_id,
                        call_id: call_id.to_owned(),
                        delta: delta.to_owned(),
                    })
                    .await;
            }
        }
        "item/started" => {
            if let Some(item) = params.get("item")
                && let Some(ev) = map_item_started_event(&turn_id, item)
            {
                let _ = transport.event_tx.send(ev).await;
            }
        }
        "item/completed" => {
            if let Some(item) = params.get("item") {
                let item_type = item.get("type").and_then(Value::as_str);
                if matches!(item_type, Some("agentMessage" | "plan")) {
                    let item_id = item.get("id").and_then(Value::as_str);
                    let already_streamed = item_id.is_some_and(|id| {
                        transport
                            .active_turn_signal
                            .lock()
                            .ok()
                            .and_then(|guard| {
                                guard
                                    .as_ref()
                                    .map(|sig| sig.streamed_text_item_ids.contains(id))
                            })
                            .unwrap_or(false)
                    });
                    if !already_streamed
                        && let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        if let Some(id) = item_id
                            && let Ok(mut guard) = transport.active_turn_signal.lock()
                            && let Some(sig) = guard.as_mut()
                        {
                            sig.streamed_text_item_ids.insert(id.to_owned());
                        }
                        let _ = transport
                            .event_tx
                            .send(NormalizedAgentEvent::TextDelta {
                                turn_id,
                                delta: text.to_owned(),
                            })
                            .await;
                    }
                } else if item_type == Some("imageGeneration") {
                    if let Some(delta) = item["savedPath"]
                        .as_str()
                        .and_then(crate::media::local)
                        .or_else(|| {
                            item["result"]
                                .as_str()
                                .and_then(|data| crate::media::inline("image/png", data))
                        })
                    {
                        let _ = transport
                            .event_tx
                            .send(NormalizedAgentEvent::TextDelta { turn_id, delta })
                            .await;
                    }
                } else if let Some(ev) = map_item_completed_event(&turn_id, item) {
                    let _ = transport.event_tx.send(ev).await;
                }
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(usage_obj) = params.get("tokenUsage") {
                let total = usage_obj.get("total").map(TokenUsageCounters::from_value);
                let last = usage_obj.get("last").map(TokenUsageCounters::from_value);
                let has_cached_field = usage_obj
                    .get("last")
                    .or_else(|| usage_obj.get("total"))
                    .and_then(|v| v.get("cachedInputTokens"))
                    .is_some();

                let to_emit = match total {
                    Some(total_counters) => {
                        let mut guard = transport
                            .last_reported_total
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        match *guard {
                            Some(prev) => {
                                if total_counters == prev {
                                    None
                                } else if total_counters.is_monotonic_from(&prev) {
                                    *guard = Some(total_counters);
                                    Some(total_counters.delta_from(&prev))
                                } else {
                                    // リセット発生時は last（なければ total）を送出し基準を更新する。
                                    *guard = Some(total_counters);
                                    Some(last.unwrap_or(total_counters))
                                }
                            }
                            None => {
                                *guard = Some(total_counters);
                                if transport.was_resumed.load(Ordering::Acquire) {
                                    if turn_id.is_empty() {
                                        // 再開直後のリプレイ通知はベースライン記録のみ行う。
                                        None
                                    } else {
                                        // 再開スレッドのアクティブターンでは履歴累積 total を送出しない。
                                        last
                                    }
                                } else {
                                    Some(last.unwrap_or(total_counters))
                                }
                            }
                        }
                    }
                    None => last,
                };

                if let Some(delta) = to_emit
                    && !delta.is_zero()
                {
                    let cached_input_tokens = if delta.cached_input_tokens > 0 || has_cached_field {
                        Some(delta.cached_input_tokens)
                    } else {
                        None
                    };
                    let cache_creation_input_tokens = (delta.cache_creation_input_tokens > 0)
                        .then_some(delta.cache_creation_input_tokens);
                    let _ = transport
                        .event_tx
                        .send(NormalizedAgentEvent::UsageReported {
                            turn_id: (!turn_id.is_empty()).then_some(turn_id),
                            input_tokens: delta.input_tokens,
                            output_tokens: delta.output_tokens,
                            cached_input_tokens,
                            cache_creation_input_tokens,
                            cost_microdollars: None,
                        })
                        .await;
                }
            }
        }
        "error" => {
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !will_retry {
                let message = params
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("codex app-server turn error")
                    .to_owned();
                let _ = transport
                    .event_tx
                    .send(NormalizedAgentEvent::SessionError {
                        code: "codex_turn_error".to_owned(),
                        message,
                    })
                    .await;
            }
        }
        "turn/completed" => {
            let status = params
                .get("turn")
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let stop_reason = match status {
                "completed" => TurnStopReason::Completed,
                "interrupted" => TurnStopReason::Cancelled,
                "failed" => {
                    if let Some(msg) = params
                        .get("turn")
                        .and_then(|t| t.get("error"))
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                    {
                        let _ = transport
                            .event_tx
                            .send(NormalizedAgentEvent::SessionError {
                                code: "codex_turn_failed".to_owned(),
                                message: msg.to_owned(),
                            })
                            .await;
                    }
                    TurnStopReason::Error
                }
                _ => TurnStopReason::Completed,
            };
            transport.finish_active_turn_signal(stop_reason);
        }
        "serverRequest/resolved" => {
            if let Some(req_id) = params.get("requestId") {
                transport.mark_server_request_resolved(req_id);
            }
        }
        _ => {}
    }
}

fn map_item_started_event(turn_id: &str, item: &Value) -> Option<NormalizedAgentEvent> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    let call_id = item.get("id").and_then(Value::as_str)?.to_owned();

    let (tool_name, args) = match item_type {
        "commandExecution" => (
            "command_execution".to_owned(),
            json!({
                "command": item.get("command").cloned().unwrap_or(Value::Null),
                "cwd": item.get("cwd").cloned().unwrap_or(Value::Null),
            }),
        ),
        "fileChange" => (
            "file_change".to_owned(),
            json!({
                "changes": item.get("changes").cloned().unwrap_or(Value::Null),
            }),
        ),
        "mcpToolCall" => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("");
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("mcp_tool");
            let name = if server.is_empty() {
                tool.to_owned()
            } else {
                format!("{server}/{tool}")
            };
            (name, item.get("arguments").cloned().unwrap_or(json!({})))
        }
        "dynamicToolCall" => (
            item.get("tool")
                .and_then(Value::as_str)
                .unwrap_or("dynamic_tool")
                .to_owned(),
            item.get("arguments").cloned().unwrap_or(json!({})),
        ),
        "webSearch" => (
            "web_search".to_owned(),
            json!({ "query": item.get("query").cloned().unwrap_or(Value::Null) }),
        ),
        "imageView" => (
            "image_view".to_owned(),
            json!({ "path": item.get("path").cloned().unwrap_or(Value::Null) }),
        ),
        _ => return None,
    };

    Some(NormalizedAgentEvent::ToolCallRequested {
        turn_id: turn_id.to_owned(),
        call_id,
        tool_name,
        arguments_json: args.to_string(),
    })
}

fn map_item_completed_event(turn_id: &str, item: &Value) -> Option<NormalizedAgentEvent> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    if !matches!(
        item_type,
        "commandExecution"
            | "fileChange"
            | "mcpToolCall"
            | "dynamicToolCall"
            | "webSearch"
            | "imageView"
    ) {
        return None;
    }
    let call_id = item.get("id").and_then(Value::as_str)?.to_owned();
    let status = item.get("status").and_then(Value::as_str).unwrap_or("");
    let exit_code = item.get("exitCode").and_then(Value::as_i64);
    let has_error_field = item.get("error").is_some_and(|v| !v.is_null());
    let success_false = item.get("success").and_then(Value::as_bool) == Some(false);

    let is_error = matches!(status, "failed" | "declined" | "error")
        || exit_code.is_some_and(|code| code != 0)
        || has_error_field
        || success_false;

    let error_message = item
        .get("error")
        .and_then(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .or_else(|| e.as_str())
        })
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate_chars(s.trim(), MAX_TOOL_SUMMARY_CHARS));

    let summary = item
        .get("aggregatedOutput")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate_chars(s.trim(), MAX_TOOL_SUMMARY_CHARS))
        .or_else(|| exit_code.map(|code| format!("exit_code={code}")))
        .or(error_message)
        .or_else(|| (!status.is_empty()).then(|| status.to_owned()));

    Some(NormalizedAgentEvent::ToolCallCompleted {
        turn_id: turn_id.to_owned(),
        call_id,
        is_error,
        summary,
    })
}

async fn handle_server_request(
    transport: Arc<SharedTransport>,
    req_id: Value,
    method: &str,
    params: Value,
) {
    match method {
        "item/commandExecution/requestApproval" => {
            handle_command_execution_approval(transport, req_id, params).await;
        }
        "item/fileChange/requestApproval" => {
            handle_file_change_approval(transport, req_id, params).await;
        }
        "item/permissions/requestApproval" => {
            handle_permissions_approval(transport, req_id, params).await;
        }
        "item/tool/requestUserInput" => {
            handle_tool_request_user_input(transport, req_id, params).await;
        }
        _ => {
            transport
                .send_error_response(req_id, -32601, "Method not found")
                .await;
        }
    }
}

fn allows_accept_for_session(params: &Value) -> bool {
    match params.get("availableDecisions").and_then(Value::as_array) {
        Some(decisions) => decisions
            .iter()
            .any(|v| v.as_str() == Some("acceptForSession")),
        None => true,
    }
}

async fn handle_command_execution_approval(
    transport: Arc<SharedTransport>,
    req_id: Value,
    params: Value,
) {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let cwd = params.get("cwd").and_then(Value::as_str).map(str::to_owned);
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let dangerous = is_dangerous_command(&command);
    let command_missing = command.trim().is_empty();
    let has_network_context = params
        .get("networkApprovalContext")
        .is_some_and(|v| !v.is_null());
    let requires_explicit_approval = dangerous || command_missing || has_network_context;
    let can_accept_for_session = allows_accept_for_session(&params);
    let mode = transport.permission_mode();

    if transport.is_shutting_down.load(Ordering::Acquire)
        || transport.is_cancelling_turn.load(Ordering::Acquire)
    {
        transport
            .send_response(req_id, json!({ "decision": "decline" }))
            .await;
        return;
    }

    match mode {
        PermissionMode::Plan => {
            transport
                .send_response(req_id, json!({ "decision": "decline" }))
                .await;
            return;
        }
        PermissionMode::FullAccess => {
            transport
                .send_response(req_id, json!({ "decision": "accept" }))
                .await;
            return;
        }
        PermissionMode::Auto if !requires_explicit_approval => {
            transport
                .send_response(req_id, json!({ "decision": "accept" }))
                .await;
            return;
        }
        _ if !requires_explicit_approval
            && transport.session_command_approved.load(Ordering::Acquire) =>
        {
            transport
                .send_response(req_id, json!({ "decision": "accept" }))
                .await;
            return;
        }
        _ => {}
    }

    let mut options = vec![AttentionOption {
        option_id: "approve".to_owned(),
        label: "承認 (1回のみ)".to_owned(),
        description: None,
        tone: AttentionOptionTone::ApproveOnce,
    }];
    if !requires_explicit_approval && mode != PermissionMode::Plan && can_accept_for_session {
        options.push(AttentionOption {
            option_id: "approve_always".to_owned(),
            label: "セッション中は常に承認".to_owned(),
            description: None,
            tone: AttentionOptionTone::ApproveAlways,
        });
    }
    options.push(AttentionOption {
        option_id: "deny".to_owned(),
        label: "拒否".to_owned(),
        description: None,
        tone: AttentionOptionTone::Deny,
    });

    let title = if command.is_empty() {
        "コマンド実行の承認".to_owned()
    } else {
        format!("コマンド実行: {}", truncate_chars(&command, 120))
    };
    let description = reason.or_else(|| cwd.as_ref().map(|c| format!("cwd: {c}")));
    let payload_json = json!({
        "request_method": "item/commandExecution/requestApproval",
        "command": command,
        "cwd": cwd,
        "dangerous": dangerous,
        "item_id": params.get("itemId").cloned().unwrap_or(Value::Null),
    })
    .to_string();

    let outcome = request_user_attention(
        &transport,
        &req_id,
        AttentionKind::ToolApproval,
        "command_execution_approval",
        Some(title),
        description,
        Some(payload_json),
        options,
        PendingAttentionKind::CommandApproval,
    )
    .await;

    let wire_decision = match outcome {
        AttentionOutcome::ResolvedExternally => return,
        AttentionOutcome::Cancelled
        | AttentionOutcome::TimedOut
        | AttentionOutcome::ChannelUnavailable => "decline",
        AttentionOutcome::Decision(decision) => match decision {
            AttentionDecision::Approve => "accept",
            AttentionDecision::SelectOption { ref option_id } if option_id == "approve" => "accept",
            AttentionDecision::ApproveAlways => {
                if requires_explicit_approval || !can_accept_for_session {
                    "accept"
                } else {
                    transport
                        .session_command_approved
                        .store(true, Ordering::Release);
                    "acceptForSession"
                }
            }
            AttentionDecision::SelectOption { ref option_id } if option_id == "approve_always" => {
                if requires_explicit_approval || !can_accept_for_session {
                    "accept"
                } else {
                    transport
                        .session_command_approved
                        .store(true, Ordering::Release);
                    "acceptForSession"
                }
            }
            _ => "decline",
        },
    };

    transport
        .send_response(req_id, json!({ "decision": wire_decision }))
        .await;
}

async fn handle_file_change_approval(
    transport: Arc<SharedTransport>,
    req_id: Value,
    params: Value,
) {
    let mode = transport.permission_mode();
    let can_accept_for_session = allows_accept_for_session(&params);

    if transport.is_shutting_down.load(Ordering::Acquire)
        || transport.is_cancelling_turn.load(Ordering::Acquire)
    {
        transport
            .send_response(req_id, json!({ "decision": "decline" }))
            .await;
        return;
    }

    match mode {
        PermissionMode::Plan => {
            transport
                .send_response(req_id, json!({ "decision": "decline" }))
                .await;
            return;
        }
        PermissionMode::FullAccess | PermissionMode::Auto | PermissionMode::AutoEdit => {
            transport
                .send_response(req_id, json!({ "decision": "accept" }))
                .await;
            return;
        }
        PermissionMode::ApprovalRequired
            if transport.session_file_approved.load(Ordering::Acquire) =>
        {
            transport
                .send_response(req_id, json!({ "decision": "accept" }))
                .await;
            return;
        }
        PermissionMode::ApprovalRequired => {}
    }

    let grant_root = params
        .get("grantRoot")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut options = vec![AttentionOption {
        option_id: "approve".to_owned(),
        label: "承認 (1回のみ)".to_owned(),
        description: None,
        tone: AttentionOptionTone::ApproveOnce,
    }];
    if can_accept_for_session {
        options.push(AttentionOption {
            option_id: "approve_always".to_owned(),
            label: "セッション中は常に承認".to_owned(),
            description: None,
            tone: AttentionOptionTone::ApproveAlways,
        });
    }
    options.push(AttentionOption {
        option_id: "deny".to_owned(),
        label: "拒否".to_owned(),
        description: None,
        tone: AttentionOptionTone::Deny,
    });

    let title = match grant_root.as_deref() {
        Some(root) => format!("ファイル変更の承認 ({root})"),
        None => "ファイル変更の承認".to_owned(),
    };
    let payload_json = json!({
        "request_method": "item/fileChange/requestApproval",
        "grant_root": grant_root,
        "item_id": params.get("itemId").cloned().unwrap_or(Value::Null),
    })
    .to_string();

    let outcome = request_user_attention(
        &transport,
        &req_id,
        AttentionKind::ToolApproval,
        "file_change_approval",
        Some(title),
        reason,
        Some(payload_json),
        options,
        PendingAttentionKind::FileChangeApproval,
    )
    .await;

    let wire_decision = match outcome {
        AttentionOutcome::ResolvedExternally => return,
        AttentionOutcome::Cancelled
        | AttentionOutcome::TimedOut
        | AttentionOutcome::ChannelUnavailable => "decline",
        AttentionOutcome::Decision(decision) => match decision {
            AttentionDecision::Approve => "accept",
            AttentionDecision::SelectOption { ref option_id } if option_id == "approve" => "accept",
            AttentionDecision::ApproveAlways => {
                if can_accept_for_session {
                    transport
                        .session_file_approved
                        .store(true, Ordering::Release);
                    "acceptForSession"
                } else {
                    "accept"
                }
            }
            AttentionDecision::SelectOption { ref option_id } if option_id == "approve_always" => {
                if can_accept_for_session {
                    transport
                        .session_file_approved
                        .store(true, Ordering::Release);
                    "acceptForSession"
                } else {
                    "accept"
                }
            }
            _ => "decline",
        },
    };

    transport
        .send_response(req_id, json!({ "decision": wire_decision }))
        .await;
}

async fn handle_permissions_approval(
    transport: Arc<SharedTransport>,
    req_id: Value,
    params: Value,
) {
    let mode = transport.permission_mode();
    let requested_permissions = params
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| json!({}));

    if transport.is_shutting_down.load(Ordering::Acquire)
        || transport.is_cancelling_turn.load(Ordering::Acquire)
        || mode == PermissionMode::Plan
    {
        transport
            .send_response(req_id, json!({ "permissions": {}, "scope": "turn" }))
            .await;
        return;
    }

    if mode == PermissionMode::FullAccess {
        transport
            .send_response(
                req_id,
                json!({ "permissions": requested_permissions, "scope": "session" }),
            )
            .await;
        return;
    }

    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let options = vec![
        AttentionOption {
            option_id: "approve".to_owned(),
            label: "このターンで許可".to_owned(),
            description: None,
            tone: AttentionOptionTone::ApproveOnce,
        },
        AttentionOption {
            option_id: "approve_always".to_owned(),
            label: "セッション中は許可".to_owned(),
            description: None,
            tone: AttentionOptionTone::ApproveAlways,
        },
        AttentionOption {
            option_id: "deny".to_owned(),
            label: "拒否".to_owned(),
            description: None,
            tone: AttentionOptionTone::Deny,
        },
    ];

    let outcome = request_user_attention(
        &transport,
        &req_id,
        AttentionKind::ToolApproval,
        "permissions_approval",
        Some("追加権限の承認".to_owned()),
        reason,
        Some(
            json!({
                "request_method": "item/permissions/requestApproval",
                "permissions": requested_permissions,
            })
            .to_string(),
        ),
        options,
        PendingAttentionKind::PermissionsApproval,
    )
    .await;

    let response = match outcome {
        AttentionOutcome::ResolvedExternally => return,
        AttentionOutcome::Cancelled
        | AttentionOutcome::TimedOut
        | AttentionOutcome::ChannelUnavailable => {
            json!({ "permissions": {}, "scope": "turn" })
        }
        AttentionOutcome::Decision(decision) => match decision {
            AttentionDecision::Approve => {
                json!({ "permissions": requested_permissions, "scope": "turn" })
            }
            AttentionDecision::SelectOption { ref option_id } if option_id == "approve" => {
                json!({ "permissions": requested_permissions, "scope": "turn" })
            }
            AttentionDecision::ApproveAlways => {
                json!({ "permissions": requested_permissions, "scope": "session" })
            }
            AttentionDecision::SelectOption { ref option_id } if option_id == "approve_always" => {
                json!({ "permissions": requested_permissions, "scope": "session" })
            }
            _ => json!({ "permissions": {}, "scope": "turn" }),
        },
    };

    transport.send_response(req_id, response).await;
}

async fn handle_tool_request_user_input(
    transport: Arc<SharedTransport>,
    req_id: Value,
    params: Value,
) {
    // ユーザー質問は FullAccess / Auto でも必ずユーザーへ提示する。
    let questions = params
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut answers_map = Map::new();
    for q in questions {
        if transport.is_shutting_down.load(Ordering::Acquire)
            || transport.is_cancelling_turn.load(Ordering::Acquire)
        {
            break;
        }
        let Some(q_id) = q.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let header = q
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("ユーザーへの確認")
            .to_owned();
        let question_text = q
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let is_other = q.get("isOther").and_then(Value::as_bool).unwrap_or(false);
        let is_secret = q.get("isSecret").and_then(Value::as_bool).unwrap_or(false);
        let multi = q
            .get("multiSelect")
            .or_else(|| q.get("isMultiSelect"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut options = Vec::new();
        if let Some(raw_opts) = q.get("options").and_then(Value::as_array) {
            for opt in raw_opts {
                let Some(label) = opt
                    .as_str()
                    .or_else(|| opt.get("label")?.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let description = opt
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|d| !d.is_empty())
                    .map(str::to_owned);
                options.push(AttentionOption {
                    option_id: label.to_owned(),
                    label: label.to_owned(),
                    description,
                    tone: AttentionOptionTone::Neutral,
                });
            }
        }
        // ラベルで回答するクライアントのため、生成 ID は全ラベルと衝突させない。
        let mut reserved: std::collections::HashSet<_> =
            options.iter().map(|opt| opt.label.clone()).collect();
        if reserved.len() != options.len() {
            let mut seen = std::collections::HashSet::new();
            let mut suffix = 0;
            for opt in &mut options {
                if seen.insert(&opt.label) {
                    continue;
                }
                loop {
                    opt.option_id = format!("opt_{suffix}");
                    suffix += 1;
                    if reserved.insert(opt.option_id.clone()) {
                        break;
                    }
                }
            }
        }

        let payload_json = json!({
            "request_method": "item/tool/requestUserInput",
            "raw_id": q_id,
            "header": header,
            "question": question_text,
            "is_other": is_other,
            "is_secret": is_secret,
            "is_multi_select": multi,
        })
        .to_string();

        let outcome = request_user_attention(
            &transport,
            &req_id,
            AttentionKind::ClarificationQuestion,
            "user_input_required",
            Some(header),
            Some(question_text),
            Some(payload_json),
            options.clone(),
            PendingAttentionKind::UserInputQuestion,
        )
        .await;

        let answer_values: Vec<String> = match outcome {
            AttentionOutcome::ResolvedExternally => {
                // 外部解決済みの場合は応答を送らず終了する。
                return;
            }
            AttentionOutcome::Cancelled
            | AttentionOutcome::TimedOut
            | AttentionOutcome::ChannelUnavailable => {
                // タイムアウト・キャンセル時は内部エラー文字列を回答に含めず即座にループを中断する。
                break;
            }
            AttentionOutcome::Decision(AttentionDecision::Deny { .. }) => {
                // ユーザーが拒否した場合は以降の質問を提示せず中断する。
                break;
            }
            AttentionOutcome::Decision(AttentionDecision::SelectOption { option_id }) => {
                vec![
                    options
                        .iter()
                        .find(|o| o.option_id == option_id)
                        .or_else(|| options.iter().find(|o| o.label == option_id))
                        .map(|o| o.label.clone())
                        .unwrap_or(option_id),
                ]
            }
            AttentionOutcome::Decision(AttentionDecision::TextResponse { text }) if multi => text
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            AttentionOutcome::Decision(AttentionDecision::TextResponse { text }) => vec![text],
            AttentionOutcome::Decision(AttentionDecision::SecretResponse { value }) => vec![value],
            AttentionOutcome::Decision(
                AttentionDecision::Approve | AttentionDecision::ApproveAlways,
            ) => {
                vec![
                    options
                        .first()
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| "yes".to_owned()),
                ]
            }
        };

        answers_map.insert(q_id, json!({ "answers": answer_values }));
    }

    transport
        .send_response(req_id, json!({ "answers": Value::Object(answers_map) }))
        .await;
}

struct PendingCodexAttentionGuard {
    registry: AttentionRegistryLock,
    attention_id: String,
}

impl Drop for PendingCodexAttentionGuard {
    fn drop(&mut self) {
        if let Ok(mut reg) = self.registry.lock() {
            reg.pending.remove(&self.attention_id);
        }
    }
}

/// Inbox へ `AttentionRequired` を送出してユーザー応答を待機する。
///
/// サーバー側の `serverRequest/resolved` で外部解決された場合は `AttentionOutcome::ResolvedExternally`、
/// タイムアウト・キャンセル・チャネル障害は対応する型付きバリアントを返す。
#[allow(clippy::too_many_arguments)]
async fn request_user_attention(
    transport: &SharedTransport,
    req_id: &Value,
    kind: AttentionKind,
    reason: &str,
    title: Option<String>,
    description: Option<String>,
    payload_json: Option<String>,
    options: Vec<AttentionOption>,
    pending_kind: PendingAttentionKind,
) -> AttentionOutcome {
    let (turn_seq, turn_id) = transport.active_turn_context();
    let attention_id = new_id("attn");
    let (tx, rx) = oneshot::channel();
    let resolved_externally = Arc::new(AtomicBool::new(false));
    let request_id_key = canonical_request_id_key(req_id);

    {
        let mut reg = transport
            .attention_registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if reg.closed
            || transport.is_shutting_down.load(Ordering::Acquire)
            || transport.is_cancelling_turn.load(Ordering::Acquire)
        {
            return AttentionOutcome::Cancelled;
        }
        if reg.resolved_server_requests.contains(&request_id_key) {
            return AttentionOutcome::ResolvedExternally;
        }
        reg.pending.insert(
            attention_id.clone(),
            PendingAttention {
                turn_seq,
                request_id_key,
                kind: pending_kind,
                resolved_externally: Arc::clone(&resolved_externally),
                tx,
            },
        );
    }
    let _guard = PendingCodexAttentionGuard {
        registry: Arc::clone(&transport.attention_registry),
        attention_id: attention_id.clone(),
    };

    let send_res = tokio::time::timeout(
        ATTENTION_EVENT_SEND_TIMEOUT,
        transport
            .event_tx
            .send(NormalizedAgentEvent::AttentionRequired {
                turn_id,
                attention_id: attention_id.clone(),
                reason: reason.to_owned(),
                kind: Some(kind),
                title,
                description,
                payload_json,
                options,
            }),
    )
    .await;

    if send_res.is_err() || matches!(send_res, Ok(Err(_))) {
        return AttentionOutcome::ChannelUnavailable;
    }

    match transport.approval_timeout {
        Some(timeout) => match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(decision)) => AttentionOutcome::Decision(decision),
            Ok(Err(_)) => {
                if resolved_externally.load(Ordering::Acquire) {
                    AttentionOutcome::ResolvedExternally
                } else {
                    AttentionOutcome::Cancelled
                }
            }
            Err(_) => AttentionOutcome::TimedOut,
        },
        None => match rx.await {
            Ok(decision) => AttentionOutcome::Decision(decision),
            Err(_) => {
                if resolved_externally.load(Ordering::Acquire) {
                    AttentionOutcome::ResolvedExternally
                } else {
                    AttentionOutcome::Cancelled
                }
            }
        },
    }
}

fn canonical_request_id_key(req_id: &Value) -> String {
    serde_json::to_string(req_id).unwrap_or_default()
}

const MAX_SHELL_UNWRAP_DEPTH: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentOp {
    Start,
    Pipe,
    Chain,
}

#[derive(Debug)]
struct CommandSegment {
    op: SegmentOp,
    tokens: Vec<String>,
}

/// 危険なシェルコマンドかどうかをトークン・セグメント単位で判定する。
///
/// パイプ・チェイン（`|`, `&&`, `||`, `;`）を空白の有無にかかわらず分割し、
/// パスプレフィックス・Windows 拡張子（`.exe`/`.cmd`/`.bat`）・POSIX/Windows シェルラッパー
/// （`sh -c`/`bash -ec`/`cmd /c`/`powershell -NoProfile -Command` 等）を正規化した上で検査する。
pub(crate) fn is_dangerous_command(command: &str) -> bool {
    is_dangerous_command_inner(command, 0)
}

fn is_dangerous_command_inner(command: &str, depth: usize) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || depth > MAX_SHELL_UNWRAP_DEPTH {
        return false;
    }

    let segments = split_command_segments(trimmed);
    for seg in segments {
        if is_dangerous_segment(&seg, depth) {
            return true;
        }
    }
    false
}

fn split_command_segments(input: &str) -> Vec<CommandSegment> {
    let mut segments = Vec::new();
    let mut current_op = SegmentOp::Start;
    let mut current_tokens: Vec<String> = Vec::new();
    let mut current_token = String::new();
    let mut in_single = false;
    let mut in_double = false;

    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current_token.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' && chars.peek() == Some(&'"') {
                current_token.push('"');
                let _ = chars.next();
            } else if ch == '"' {
                in_double = false;
            } else {
                current_token.push(ch);
            }
            continue;
        }

        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            c if c.is_whitespace() && c != '\n' => {
                if !current_token.is_empty() {
                    current_tokens.push(std::mem::take(&mut current_token));
                }
            }
            '|' => {
                if !current_token.is_empty() {
                    current_tokens.push(std::mem::take(&mut current_token));
                }
                let next_op = if chars.peek() == Some(&'|') {
                    let _ = chars.next();
                    SegmentOp::Chain
                } else {
                    SegmentOp::Pipe
                };
                if !current_tokens.is_empty() {
                    segments.push(CommandSegment {
                        op: current_op,
                        tokens: std::mem::take(&mut current_tokens),
                    });
                }
                current_op = next_op;
            }
            '&' if chars.peek() == Some(&'&') => {
                let _ = chars.next();
                if !current_token.is_empty() {
                    current_tokens.push(std::mem::take(&mut current_token));
                }
                if !current_tokens.is_empty() {
                    segments.push(CommandSegment {
                        op: current_op,
                        tokens: std::mem::take(&mut current_tokens),
                    });
                }
                current_op = SegmentOp::Chain;
            }
            ';' | '\n' => {
                if !current_token.is_empty() {
                    current_tokens.push(std::mem::take(&mut current_token));
                }
                if !current_tokens.is_empty() {
                    segments.push(CommandSegment {
                        op: current_op,
                        tokens: std::mem::take(&mut current_tokens),
                    });
                }
                current_op = SegmentOp::Chain;
            }
            _ => current_token.push(ch),
        }
    }

    if !current_token.is_empty() {
        current_tokens.push(current_token);
    }
    if !current_tokens.is_empty() {
        segments.push(CommandSegment {
            op: current_op,
            tokens: current_tokens,
        });
    }

    segments
}

fn normalize_command_basename(token: &str) -> String {
    let trimmed = token.trim_matches(|c| c == '"' || c == '\'');
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .unwrap_or(&base)
        .to_owned()
}

fn is_env_assignment_token(token: &str) -> bool {
    if token.starts_with('-') {
        return false;
    }
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_shell_or_eval_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "sh" | "bash"
            | "zsh"
            | "dash"
            | "fish"
            | "pwsh"
            | "powershell"
            | "cmd"
            | "iex"
            | "invoke-expression"
    )
}

fn is_dangerous_segment(seg: &CommandSegment, depth: usize) -> bool {
    // 先頭の環境変数代入（FOO=bar ...）および env ラッパーを読み飛ばす。
    let mut idx = 0usize;
    while idx < seg.tokens.len() && is_env_assignment_token(&seg.tokens[idx]) {
        idx += 1;
    }
    if idx < seg.tokens.len() && normalize_command_basename(&seg.tokens[idx]) == "env" {
        idx += 1;
        while idx < seg.tokens.len()
            && (seg.tokens[idx].starts_with('-') || is_env_assignment_token(&seg.tokens[idx]))
        {
            idx += 1;
        }
    }
    if idx >= seg.tokens.len() {
        return false;
    }

    let cmd = normalize_command_basename(&seg.tokens[idx]);
    let args = &seg.tokens[idx + 1..];

    // パイプ先がシェル・動的評価コマンドなら無条件で危険とみなす。
    if seg.op == SegmentOp::Pipe && is_shell_or_eval_command(&cmd) {
        return true;
    }

    // コマンドトークン自体が危険な操作（引数部分文字列には反応させない）。
    if matches!(
        cmd.as_str(),
        "sudo"
            | "su"
            | "shutdown"
            | "reboot"
            | "poweroff"
            | "halt"
            | "dd"
            | "iex"
            | "invoke-expression"
    ) || cmd == "mkfs"
        || cmd.starts_with("mkfs.")
    {
        return true;
    }

    match cmd.as_str() {
        "rm" => {
            if is_dangerous_rm(args) {
                return true;
            }
        }
        "git" => {
            if is_dangerous_git(args) {
                return true;
            }
        }
        "rmdir" => {
            if args.iter().any(|a| a.eq_ignore_ascii_case("/s")) {
                return true;
            }
        }
        "del" | "erase" => {
            if args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("/f") || a.eq_ignore_ascii_case("/s"))
            {
                return true;
            }
        }
        "remove-item" | "ri" => {
            let mut has_recurse = false;
            let mut has_force = false;
            for arg in args {
                let lower = arg.to_ascii_lowercase();
                if matches!(lower.as_str(), "-recurse" | "-r") {
                    has_recurse = true;
                } else if matches!(lower.as_str(), "-force" | "-fo") {
                    has_force = true;
                }
            }
            if has_recurse && has_force {
                return true;
            }
        }
        "chmod" => {
            if args
                .iter()
                .any(|a| matches!(a.as_str(), "777" | "+777" | "a+rwx"))
            {
                return true;
            }
        }
        "chown" => {
            for arg in args {
                if arg == "--" {
                    break;
                }
                if arg == "--recursive"
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('R'))
                {
                    return true;
                }
            }
        }
        "npm" | "cargo" => {
            if let Some(sub) = args.iter().find(|a| !a.starts_with('-'))
                && sub.eq_ignore_ascii_case("publish")
            {
                return true;
            }
        }
        "sh" | "bash" | "zsh" | "dash" | "fish" => {
            if let Some(inner) = unwrap_posix_shell(args)
                && is_dangerous_command_inner(inner, depth + 1)
            {
                return true;
            }
        }
        "cmd" => {
            if let Some(inner) = unwrap_cmd_shell(args)
                && is_dangerous_command_inner(&inner, depth + 1)
            {
                return true;
            }
        }
        "powershell" | "pwsh" => match inspect_powershell_args(args) {
            PowerShellInspection::Dangerous => return true,
            PowerShellInspection::InnerCommand(inner) => {
                if is_dangerous_command_inner(&inner, depth + 1) {
                    return true;
                }
            }
            PowerShellInspection::Safe => {}
        },
        _ => {}
    }

    // SQL 破壊操作（隣接トークン検査）
    for pair in seg.tokens.windows(2) {
        if pair[0].eq_ignore_ascii_case("drop")
            && (pair[1].eq_ignore_ascii_case("table") || pair[1].eq_ignore_ascii_case("database"))
        {
            return true;
        }
    }

    false
}

fn is_dangerous_rm(args: &[String]) -> bool {
    let mut has_recursive = false;
    let mut has_force = false;
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--recursive" {
            has_recursive = true;
        } else if arg == "--force" {
            has_force = true;
        } else if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            for ch in arg[1..].chars() {
                if ch == 'r' || ch == 'R' {
                    has_recursive = true;
                } else if ch == 'f' {
                    has_force = true;
                }
            }
        }
    }
    has_recursive && has_force
}

fn is_dangerous_git(args: &[String]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if !arg.starts_with('-') {
            break;
        }
        if matches!(
            arg,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
        ) {
            i += 2;
        } else {
            i += 1;
        }
    }
    if i >= args.len() {
        return false;
    }

    let subcmd = args[i].to_ascii_lowercase();
    let sub_args = &args[i + 1..];

    match subcmd.as_str() {
        "push" => sub_args.iter().take_while(|a| a.as_str() != "--").any(|a| {
            a == "-f"
                || a == "--force"
                || a == "--force-with-lease"
                || a.starts_with("--force-with-lease=")
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('f'))
        }),
        "reset" => sub_args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--hard"),
        "clean" => {
            let mut has_f = false;
            let mut has_d = false;
            for arg in sub_args.iter().take_while(|a| a.as_str() != "--") {
                if arg == "--force" {
                    has_f = true;
                } else if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
                    if arg[1..].contains('f') {
                        has_f = true;
                    }
                    if arg[1..].contains('d') {
                        has_d = true;
                    }
                }
            }
            has_f && has_d
        }
        _ => false,
    }
}

fn unwrap_posix_shell(args: &[String]) -> Option<&str> {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 && arg[1..].contains('c')
        {
            return args.get(i + 1).map(String::as_str);
        }
        i += 1;
    }
    None
}

fn unwrap_cmd_shell(args: &[String]) -> Option<String> {
    let mut i = 0usize;
    while i < args.len() {
        if args[i].eq_ignore_ascii_case("/c") || args[i].eq_ignore_ascii_case("/k") {
            let rest = &args[i + 1..];
            if rest.is_empty() {
                return None;
            }
            return Some(if rest.len() == 1 {
                rest[0].clone()
            } else {
                rest.join(" ")
            });
        }
        i += 1;
    }
    None
}

enum PowerShellInspection {
    Dangerous,
    InnerCommand(String),
    Safe,
}

fn inspect_powershell_args(args: &[String]) -> PowerShellInspection {
    let mut i = 0usize;
    while i < args.len() {
        let lower = args[i].to_ascii_lowercase();
        let flag_name = lower
            .split_once([':', '='])
            .map(|(head, _)| head)
            .unwrap_or(lower.as_str());

        // PowerShell の -e / -ec / -en / -enc* / -encodedcommand（:value / =value 含む）は常に危険。
        if flag_name == "-ec"
            || (flag_name.starts_with("-e")
                && flag_name.len() >= 2
                && "-encodedcommand".starts_with(flag_name))
        {
            return PowerShellInspection::Dangerous;
        }

        // -Command / -c の展開
        if flag_name.starts_with("-c") && "-command".starts_with(flag_name) {
            if let Some((_, inline)) = args[i].split_once([':', '='])
                && !inline.is_empty()
            {
                return PowerShellInspection::InnerCommand(inline.to_owned());
            }
            let rest = &args[i + 1..];
            if rest.is_empty() {
                return PowerShellInspection::Safe;
            }
            let inner = if rest.len() == 1 {
                rest[0].clone()
            } else {
                rest.join(" ")
            };
            return PowerShellInspection::InnerCommand(inner);
        }

        // 値を取る既知の事前フラグは値ごと読み飛ばす
        if matches!(
            flag_name,
            "-executionpolicy"
                | "-ep"
                | "-ex"
                | "-inputformat"
                | "-outputformat"
                | "-windowstyle"
                | "-workingdirectory"
                | "-configurationname"
                | "-settingsfile"
        ) {
            if lower.contains([':', '=']) {
                i += 1;
            } else {
                i += 2;
            }
            continue;
        }

        // 値なしの事前フラグ（-NoProfile, -NonInteractive, -NoLogo 等）
        if flag_name.starts_with('-') {
            i += 1;
            continue;
        }

        break;
    }

    PowerShellInspection::Safe
}

/// 1 行あたりの最大バイト数を制限して安全に NDJSON 行を読み取る。
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() && !exceeded {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !exceeded {
                let remaining = max_bytes.saturating_sub(buf.len());
                let take = pos.min(remaining);
                buf.extend_from_slice(&available[..take]);
                if pos > remaining {
                    exceeded = true;
                }
            }
            reader.consume(pos + 1);
            break;
        } else {
            if !exceeded {
                let remaining = max_bytes.saturating_sub(buf.len());
                let take = available.len().min(remaining);
                buf.extend_from_slice(&available[..take]);
                if available.len() > remaining {
                    exceeded = true;
                }
            }
            let len = available.len();
            reader.consume(len);
        }
    }

    if exceeded {
        return Ok(Some(String::new()));
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

async fn drain_bounded<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> String {
    let mut collected = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if collected.len() < cap {
                    let take = (cap - collected.len()).min(n);
                    collected.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&collected).into_owned()
}

async fn drain_stderr_with_timeout(mut handle: JoinHandle<String>) -> String {
    match tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut handle).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => String::new(),
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            String::new()
        }
    }
}

async fn reap_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(SHUTDOWN_GRACE_TIMEOUT, child.wait()).await;
}

fn validate_local_target(target: &ExecutionTarget) -> Result<PathBuf, DriverError> {
    match target {
        ExecutionTarget::Local { working_dir } => validate_workspace_root(Path::new(working_dir))
            .map_err(|err| DriverError::InvalidState(format!("invalid working_dir: {err}"))),
        ExecutionTarget::SshLease { target_id, .. } => Err(DriverError::UnsupportedTarget(
            format!("ssh_lease target '{target_id}' is not supported by codex app-server driver"),
        )),
    }
}

fn normalize_codex_reasoning_effort(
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
    if trimmed.chars().any(char::is_whitespace) {
        return Err(DriverError::InvalidState(
            "reasoning_effort must not contain whitespace characters".to_owned(),
        ));
    }
    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extra" | "max" => Some("xhigh"),
        _ => None,
    };
    Ok(mapped)
}

fn validate_cli_arg_value(field: &str, value: &str) -> Result<(), DriverError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(DriverError::InvalidState(format!(
            "{field} must not be empty"
        )));
    }
    if trimmed.starts_with('-') {
        return Err(DriverError::InvalidState(format!(
            "{field} must not start with '-'"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(DriverError::InvalidState(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

    struct MockServerIo {
        reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
        writer: tokio::io::WriteHalf<DuplexStream>,
    }

    impl MockServerIo {
        async fn read_msg(&mut self) -> Value {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).await.expect("read line");
            assert!(n > 0, "unexpected EOF from client");
            serde_json::from_str(line.trim()).expect("valid json from client")
        }

        async fn send_msg(&mut self, msg: &Value) {
            let mut line = serde_json::to_string(msg).expect("serialize msg");
            line.push('\n');
            self.writer
                .write_all(line.as_bytes())
                .await
                .expect("write msg");
            self.writer.flush().await.expect("flush msg");
        }
    }

    fn make_spec(
        permission_mode: PermissionMode,
        resume_external_id: Option<String>,
        model_override: Option<String>,
    ) -> SessionStartSpec {
        let dir = std::env::temp_dir();
        SessionStartSpec {
            reasoning_effort: None,
            session_id: "sess-test".to_owned(),
            driver_id: "acp:codex".to_owned(),
            target: ExecutionTarget::Local {
                working_dir: dir.to_string_lossy().into_owned(),
            },
            resume_external_id,
            fork_session: false,
            model_override,
            harness_name: None,
            harness_role: None,
            permission_mode,
        }
    }

    async fn spawn_mock_session(
        spec: SessionStartSpec,
        approval_timeout: impl Into<Option<Duration>>,
        server_fn: impl FnOnce(MockServerIo) -> BoxFuture<'static, ()> + Send + 'static,
    ) -> (
        CodexAppServerLiveSession,
        mpsc::Receiver<NormalizedAgentEvent>,
        JoinHandle<()>,
    ) {
        let approval_timeout = approval_timeout.into();
        let (client_to_server_w, server_from_client_r) = tokio::io::duplex(64 * 1024);
        let (server_to_client_w, client_from_server_r) = tokio::io::duplex(64 * 1024);
        let (_, server_w) = tokio::io::split(server_to_client_w);
        let (server_r, _) = tokio::io::split(server_from_client_r);

        let server_io = MockServerIo {
            reader: BufReader::new(server_r),
            writer: server_w,
        };
        let server_handle = tokio::spawn(async move {
            server_fn(server_io).await;
        });

        let (event_tx, event_rx) = mpsc::channel(64);
        let working_dir = std::env::temp_dir();
        let session = CodexAppServerLiveSession::start_with_streams(
            client_to_server_w,
            client_from_server_r,
            working_dir,
            spec,
            event_tx,
            approval_timeout,
            0,
            None,
            None,
        )
        .await
        .expect("start_with_streams");

        (session, event_rx, server_handle)
    }

    async fn perform_mock_handshake(
        server: &mut MockServerIo,
        thread_id: &str,
        expect_resume: bool,
    ) {
        let init_req = server.read_msg().await;
        assert_eq!(init_req["method"], "initialize");
        assert_eq!(init_req["params"]["clientInfo"]["name"], CLIENT_INFO_NAME);
        assert_eq!(init_req["params"]["capabilities"]["experimentalApi"], true);
        server
            .send_msg(&json!({
                "jsonrpc": "2.0",
                "id": init_req["id"],
                "result": {
                    "codexHome": "/tmp/codex",
                    "platformFamily": "unix",
                    "platformOs": "linux",
                    "userAgent": "codex-test/1.0"
                }
            }))
            .await;

        let initialized = server.read_msg().await;
        assert_eq!(initialized["method"], "initialized");
        assert!(initialized.get("id").is_none());

        let thread_req = server.read_msg().await;
        if expect_resume {
            assert_eq!(thread_req["method"], "thread/resume");
            assert_eq!(thread_req["params"]["threadId"], thread_id);
        } else {
            assert_eq!(thread_req["method"], "thread/start");
        }
        server
            .send_msg(&json!({
                "jsonrpc": "2.0",
                "id": thread_req["id"],
                "result": {
                    "thread": { "id": thread_id }
                }
            }))
            .await;
    }

    async fn recv_until_turn_finished(
        rx: &mut mpsc::Receiver<NormalizedAgentEvent>,
    ) -> Vec<NormalizedAgentEvent> {
        let mut events = Vec::new();
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            let done = matches!(ev, NormalizedAgentEvent::TurnFinished { .. });
            events.push(ev);
            if done {
                break;
            }
        }
        events
    }

    #[tokio::test]
    async fn initialize_thread_start_turn_streaming_and_usage() {
        let spec = make_spec(PermissionMode::Auto, None, Some("gpt-5.4".to_owned()));
        let (session, mut rx, server_handle) = spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
            Box::pin(async move {
                perform_mock_handshake(&mut srv, "thr-001", false).await;

                let turn_req = srv.read_msg().await;
                assert_eq!(turn_req["method"], "turn/start");
                assert_eq!(turn_req["params"]["threadId"], "thr-001");
                assert_eq!(turn_req["params"]["model"], "gpt-5.4");
                assert_eq!(turn_req["params"]["approvalPolicy"], "untrusted");
                assert_eq!(turn_req["params"]["sandboxPolicy"]["type"], "workspaceWrite");
                assert_eq!(turn_req["params"]["input"][0]["type"], "text");
                assert_eq!(turn_req["params"]["input"][0]["text"], "hello codex");

                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "id": turn_req["id"],
                    "result": { "turn": { "id": "srv-turn-1", "status": "inProgress", "items": [] } }
                }))
                .await;

                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "method": "item/reasoning/summaryTextDelta",
                    "params": { "threadId": "thr-001", "turnId": "srv-turn-1", "itemId": "r1", "summaryIndex": 0, "delta": "thinking..." }
                }))
                .await;
                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "method": "item/started",
                    "params": {
                        "threadId": "thr-001",
                        "turnId": "srv-turn-1",
                        "startedAtMs": 1000,
                        "item": { "type": "commandExecution", "id": "cmd-1", "command": "cargo test", "cwd": "/repo" }
                    }
                }))
                .await;
                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "method": "item/completed",
                    "params": {
                        "threadId": "thr-001",
                        "turnId": "srv-turn-1",
                        "completedAtMs": 1100,
                        "item": { "type": "commandExecution", "id": "cmd-1", "status": "completed", "exitCode": 0, "aggregatedOutput": "ok" }
                    }
                }))
                .await;
                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "method": "item/agentMessage/delta",
                    "params": { "threadId": "thr-001", "turnId": "srv-turn-1", "itemId": "m1", "delta": "Hello world!" }
                }))
                .await;
                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "method": "thread/tokenUsage/updated",
                    "params": {
                        "threadId": "thr-001",
                        "turnId": "srv-turn-1",
                        "tokenUsage": {
                            "last": { "inputTokens": 120, "outputTokens": 45, "cachedInputTokens": 30, "reasoningOutputTokens": 10, "totalTokens": 165 },
                            "total": { "inputTokens": 120, "outputTokens": 45, "cachedInputTokens": 30, "reasoningOutputTokens": 10, "totalTokens": 165 }
                        }
                    }
                }))
                .await;
                srv.send_msg(&json!({
                    "jsonrpc": "2.0",
                    "method": "turn/completed",
                    "params": { "threadId": "thr-001", "turn": { "id": "srv-turn-1", "status": "completed", "items": [] } }
                }))
                .await;
            })
        })
        .await;

        assert_eq!(session.external_session_id().as_deref(), Some("thr-001"));
        let bound = rx.recv().await.expect("ExternalSessionBound");
        assert_eq!(
            bound,
            NormalizedAgentEvent::ExternalSessionBound {
                external_session_id: "thr-001".to_owned()
            }
        );

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-1".to_owned(),
                prompt: "hello codex".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");

        let events = recv_until_turn_finished(&mut rx).await;
        assert!(events.contains(&NormalizedAgentEvent::TurnStarted {
            turn_id: "turn-1".to_owned()
        }));
        assert!(events.contains(&NormalizedAgentEvent::ThoughtDelta {
            turn_id: "turn-1".to_owned(),
            delta: "thinking...".to_owned()
        }));
        assert!(events.iter().any(|e| matches!(
            e,
            NormalizedAgentEvent::ToolCallRequested { call_id, tool_name, .. }
                if call_id == "cmd-1" && tool_name == "command_execution"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            NormalizedAgentEvent::ToolCallCompleted { call_id, is_error: false, .. }
                if call_id == "cmd-1"
        )));
        assert!(events.contains(&NormalizedAgentEvent::TextDelta {
            turn_id: "turn-1".to_owned(),
            delta: "Hello world!".to_owned()
        }));
        assert!(events.iter().any(|e| matches!(
            e,
            NormalizedAgentEvent::UsageReported {
                input_tokens: 120,
                output_tokens: 45,
                cached_input_tokens: Some(30),
                ..
            }
        )));
        assert!(events.contains(&NormalizedAgentEvent::TurnFinished {
            turn_id: "turn-1".to_owned(),
            stop_reason: TurnStopReason::Completed
        }));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn native_thread_resume_reuses_external_session_id() {
        let spec = make_spec(
            PermissionMode::ApprovalRequired,
            Some("thr-existing-42".to_owned()),
            None,
        );
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-existing-42", true).await;
                })
            })
            .await;

        assert_eq!(
            session.external_session_id().as_deref(),
            Some("thr-existing-42")
        );
        let bound = rx.recv().await.expect("bound event");
        assert_eq!(
            bound,
            NormalizedAgentEvent::ExternalSessionBound {
                external_session_id: "thr-existing-42".to_owned()
            }
        );

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn command_execution_approval_approve_approve_always_deny_and_dangerous_omits_always() {
        let spec = make_spec(PermissionMode::ApprovalRequired, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-cmd", false).await;
                    let turn_req = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": turn_req["id"],
                        "result": { "turn": { "id": "t-cmd", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    // 1. 通常のコマンド -> Approve
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "srv-req-1",
                        "method": "item/commandExecution/requestApproval",
                        "params": { "threadId": "thr-cmd", "turnId": "t-cmd", "itemId": "i1", "startedAtMs": 1, "command": "cargo check" }
                    }))
                    .await;
                    let resp1 = srv.read_msg().await;
                    assert_eq!(resp1["id"], "srv-req-1");
                    assert_eq!(resp1["result"]["decision"], "accept");

                    // 2. 危険なコマンド -> approve_always が除外され、Deny を返す
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "srv-req-2",
                        "method": "item/commandExecution/requestApproval",
                        "params": { "threadId": "thr-cmd", "turnId": "t-cmd", "itemId": "i2", "startedAtMs": 2, "command": "git push --force origin main" }
                    }))
                    .await;
                    let resp2 = srv.read_msg().await;
                    assert_eq!(resp2["id"], "srv-req-2");
                    assert_eq!(resp2["result"]["decision"], "decline");

                    // 3. 通常コマンド -> ApproveAlways で acceptForSession を返し、以降自動許可
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "srv-req-3",
                        "method": "item/commandExecution/requestApproval",
                        "params": { "threadId": "thr-cmd", "turnId": "t-cmd", "itemId": "i3", "startedAtMs": 3, "command": "cargo test" }
                    }))
                    .await;
                    let resp3 = srv.read_msg().await;
                    assert_eq!(resp3["id"], "srv-req-3");
                    assert_eq!(resp3["result"]["decision"], "acceptForSession");

                    // 4. セッション承認済みなので非危険コマンドは自動 accept
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "srv-req-4",
                        "method": "item/commandExecution/requestApproval",
                        "params": { "threadId": "thr-cmd", "turnId": "t-cmd", "itemId": "i4", "startedAtMs": 4, "command": "cargo fmt --check" }
                    }))
                    .await;
                    let resp4 = srv.read_msg().await;
                    assert_eq!(resp4["id"], "srv-req-4");
                    assert_eq!(resp4["result"]["decision"], "accept");

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-cmd", "turn": { "id": "t-cmd", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-cmd".to_owned(),
                prompt: "run commands".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted

        // 1. 通常コマンド承認
        let ev1 = rx.recv().await.expect("attn1");
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id1,
            kind: Some(AttentionKind::ToolApproval),
            options: opts1,
            ..
        } = ev1
        else {
            panic!("expected ToolApproval, got {ev1:?}");
        };
        assert!(opts1.iter().any(|o| o.option_id == "approve_always"));
        session
            .resolve_attention(&id1, AttentionDecision::Approve)
            .await
            .expect("approve 1");

        // 2. 危険コマンド（approve_always が含まれないことを検証）
        let ev2 = rx.recv().await.expect("attn2");
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id2,
            options: opts2,
            ..
        } = ev2
        else {
            panic!("expected ToolApproval for dangerous command");
        };
        assert!(
            !opts2.iter().any(|o| o.option_id == "approve_always"),
            "dangerous command must omit approve_always"
        );
        session
            .resolve_attention(&id2, AttentionDecision::Deny { reason: None })
            .await
            .expect("deny 2");

        // 3. ApproveAlways
        let ev3 = rx.recv().await.expect("attn3");
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id3, ..
        } = ev3
        else {
            panic!("expected ToolApproval 3");
        };
        session
            .resolve_attention(&id3, AttentionDecision::ApproveAlways)
            .await
            .expect("approve_always 3");

        // 4 は自動承認されて TurnFinished が届く
        let rest = recv_until_turn_finished(&mut rx).await;
        assert!(rest.contains(&NormalizedAgentEvent::TurnFinished {
            turn_id: "turn-cmd".to_owned(),
            stop_reason: TurnStopReason::Completed
        }));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn file_change_approval_respects_permission_modes() {
        let spec = make_spec(PermissionMode::AutoEdit, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-fc", false).await;

                    // Turn 1: AutoEdit -> 自動 accept
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t1", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 101,
                        "method": "item/fileChange/requestApproval",
                        "params": { "threadId": "thr-fc", "turnId": "t1", "itemId": "fc1", "startedAtMs": 1 }
                    }))
                    .await;
                    let r1 = srv.read_msg().await;
                    assert_eq!(r1["result"]["decision"], "accept");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-fc", "turn": { "id": "t1", "status": "completed", "items": [] } }
                    }))
                    .await;

                    // Turn 2: Plan -> 自動 decline
                    let t2 = srv.read_msg().await;
                    assert_eq!(t2["params"]["sandboxPolicy"]["type"], "readOnly");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t2["id"],
                        "result": { "turn": { "id": "t2", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 102,
                        "method": "item/fileChange/requestApproval",
                        "params": { "threadId": "thr-fc", "turnId": "t2", "itemId": "fc2", "startedAtMs": 2 }
                    }))
                    .await;
                    let r2 = srv.read_msg().await;
                    assert_eq!(r2["result"]["decision"], "decline");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-fc", "turn": { "id": "t2", "status": "completed", "items": [] } }
                    }))
                    .await;

                    // Turn 3: ApprovalRequired -> ユーザー確認
                    let t3 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t3["id"],
                        "result": { "turn": { "id": "t3", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 103,
                        "method": "item/fileChange/requestApproval",
                        "params": { "threadId": "thr-fc", "turnId": "t3", "itemId": "fc3", "startedAtMs": 3, "grantRoot": "/repo" }
                    }))
                    .await;
                    let r3 = srv.read_msg().await;
                    assert_eq!(r3["result"]["decision"], "accept");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-fc", "turn": { "id": "t3", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound

        // Turn 1: AutoEdit
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "t1".to_owned(),
                prompt: "edit".to_owned(),
                permission_mode: PermissionMode::AutoEdit,
                attachments: Vec::new(),
            })
            .await
            .expect("turn 1");
        let e1 = recv_until_turn_finished(&mut rx).await;
        assert!(
            !e1.iter()
                .any(|e| matches!(e, NormalizedAgentEvent::AttentionRequired { .. }))
        );

        // Turn 2: Plan
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "t2".to_owned(),
                prompt: "plan".to_owned(),
                permission_mode: PermissionMode::Plan,
                attachments: Vec::new(),
            })
            .await
            .expect("turn 2");
        let e2 = recv_until_turn_finished(&mut rx).await;
        assert!(
            !e2.iter()
                .any(|e| matches!(e, NormalizedAgentEvent::AttentionRequired { .. }))
        );

        // Turn 3: ApprovalRequired
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "t3".to_owned(),
                prompt: "ask".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("turn 3");
        let _ = rx.recv().await; // TurnStarted
        let attn = rx.recv().await.expect("file approval attention");
        let NormalizedAgentEvent::AttentionRequired { attention_id, .. } = attn else {
            panic!("expected AttentionRequired, got {attn:?}");
        };
        session
            .resolve_attention(&attention_id, AttentionDecision::Approve)
            .await
            .expect("approve file");
        let _ = recv_until_turn_finished(&mut rx).await;

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn tool_request_user_input_prompts_even_in_full_access_for_multi_questions() {
        let spec = make_spec(PermissionMode::FullAccess, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-ui", false).await;
                    let t1 = srv.read_msg().await;
                    assert_eq!(t1["params"]["approvalPolicy"], "never");
                    assert_eq!(t1["params"]["sandboxPolicy"]["type"], "dangerFullAccess");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-ui", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "ui-req-1",
                        "method": "item/tool/requestUserInput",
                        "params": {
                            "threadId": "thr-ui",
                            "turnId": "t-ui",
                            "itemId": "ui-1",
                            "isBlocking": true,
                            "questions": [
                                {
                                    "id": "q_target",
                                    "header": "Target Env",
                                    "question": "Which environment?",
                                    "options": [
                                        { "label": "staging", "description": "Staging cluster" },
                                        "staging", "opt_0"
                                    ]
                                },
                                {
                                    "id": "q_note",
                                    "header": " ", "isMultiSelect": true,
                                    "question": "Enter release note",
                                    "options": null
                                }
                            ]
                        }
                    }))
                    .await;

                    let resp = srv.read_msg().await;
                    assert_eq!(resp["id"], "ui-req-1");
                    assert_eq!(resp["result"]["answers"]["q_target"]["answers"], json!(["staging"]));
                    assert_eq!(resp["result"]["answers"]["q_note"]["answers"], json!(["M14", "release"]));

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-ui", "turn": { "id": "t-ui", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-ui".to_owned(),
                prompt: "deploy".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted

        // 質問 1: SelectOption
        let q1 = rx.recv().await.expect("q1");
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id1,
            kind: Some(AttentionKind::ClarificationQuestion),
            options: opts1,
            ..
        } = q1
        else {
            panic!("expected ClarificationQuestion 1, got {q1:?}");
        };
        assert_eq!(opts1.len(), 3);
        assert_eq!(opts1[2].option_id, "opt_0");
        assert_ne!(opts1[1].option_id, opts1[2].option_id);
        assert_ne!(opts1[0].option_id, opts1[1].option_id);
        session
            .resolve_attention(
                &id1,
                AttentionDecision::SelectOption {
                    option_id: opts1[1].option_id.clone(),
                },
            )
            .await
            .expect("answer q1");

        // 質問 2: TextResponse
        let q2 = rx.recv().await.expect("q2");
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id2,
            kind: Some(AttentionKind::ClarificationQuestion),
            ..
        } = q2
        else {
            panic!("expected ClarificationQuestion 2, got {q2:?}");
        };
        session
            .resolve_attention(
                &id2,
                AttentionDecision::TextResponse {
                    text: " M14 \n\n release ".to_owned(),
                },
            )
            .await
            .expect("answer q2");

        let rest = recv_until_turn_finished(&mut rx).await;
        assert!(rest.contains(&NormalizedAgentEvent::TurnFinished {
            turn_id: "turn-ui".to_owned(),
            stop_reason: TurnStopReason::Completed
        }));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn unknown_server_request_returns_method_not_found_without_hanging() {
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-unk", false).await;
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-unk", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "unknown-99",
                        "method": "experimental/unsupportedMethod",
                        "params": {}
                    }))
                    .await;
                    let err_resp = srv.read_msg().await;
                    assert_eq!(err_resp["id"], "unknown-99");
                    assert_eq!(err_resp["error"]["code"], -32601);

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-unk", "turn": { "id": "t-unk", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await;
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-unk".to_owned(),
                prompt: "test unknown".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let events = recv_until_turn_finished(&mut rx).await;
        assert!(events.contains(&NormalizedAgentEvent::TurnFinished {
            turn_id: "turn-unk".to_owned(),
            stop_reason: TurnStopReason::Completed
        }));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn cancel_turn_sends_turn_interrupt_and_finishes_cancelled() {
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-cancel", false).await;
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "srv-t-cancel", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    let interrupt_req = srv.read_msg().await;
                    assert_eq!(interrupt_req["method"], "turn/interrupt");
                    assert_eq!(interrupt_req["params"]["threadId"], "thr-cancel");
                    assert_eq!(interrupt_req["params"]["turnId"], "srv-t-cancel");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": interrupt_req["id"],
                        "result": {}
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-cancel", "turn": { "id": "srv-t-cancel", "status": "interrupted", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await;
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-c".to_owned(),
                prompt: "long work".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted
        // turn/start 応答処理の猶予
        tokio::time::sleep(Duration::from_millis(50)).await;

        session.cancel_turn().await.expect("cancel_turn");
        let events = recv_until_turn_finished(&mut rx).await;
        assert!(events.contains(&NormalizedAgentEvent::TurnFinished {
            turn_id: "turn-c".to_owned(),
            stop_reason: TurnStopReason::Cancelled
        }));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn approval_timeout_and_resolve_attention_error_messages() {
        let spec = make_spec(PermissionMode::ApprovalRequired, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_millis(80), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-to", false).await;
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-to", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "to-1",
                        "method": "item/commandExecution/requestApproval",
                        "params": { "threadId": "thr-to", "turnId": "t-to", "itemId": "i-to", "startedAtMs": 1, "command": "echo hi" }
                    }))
                    .await;
                    let resp = srv.read_msg().await;
                    assert_eq!(resp["id"], "to-1");
                    assert_eq!(resp["result"]["decision"], "decline");

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-to", "turn": { "id": "t-to", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await;
        // 未登録 ID に対する resolve_attention は "no pending" を含むエラーを返す
        let missing_err = session
            .resolve_attention("nonexistent-id", AttentionDecision::Approve)
            .await
            .expect_err("must fail for unknown id");
        assert!(
            missing_err
                .to_string()
                .to_lowercase()
                .contains("no pending"),
            "unexpected error: {missing_err}"
        );

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-to".to_owned(),
                prompt: "timeout".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted
        let attn = rx.recv().await.expect("attn");
        let NormalizedAgentEvent::AttentionRequired { attention_id, .. } = attn else {
            panic!("expected AttentionRequired");
        };

        // タイムアウト経過後に resolve_attention を呼ぶと "no pending" / "no longer waiting" で失敗する
        let events = recv_until_turn_finished(&mut rx).await;
        assert!(events.contains(&NormalizedAgentEvent::TurnFinished {
            turn_id: "turn-to".to_owned(),
            stop_reason: TurnStopReason::Completed
        }));
        let late_err = session
            .resolve_attention(&attention_id, AttentionDecision::Approve)
            .await
            .expect_err("must fail after timeout");
        let lower = late_err.to_string().to_lowercase();
        assert!(
            lower.contains("no pending") || lower.contains("no longer waiting"),
            "unexpected late error: {late_err}"
        );

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[test]
    fn dangerous_command_detection_covers_windows_posix_and_wrappers() {
        // 危険コマンド（トークン・パイプ・フラグ順序非依存・ラッパー展開）
        assert!(is_dangerous_command("rm -rf /tmp/foo"));
        assert!(is_dangerous_command("rm -vrf /tmp"));
        assert!(is_dangerous_command("rm /tmp/foo --recursive --force"));
        assert!(is_dangerous_command("git push --force origin main"));
        assert!(is_dangerous_command("git -C /repo push origin main -f"));
        assert!(is_dangerous_command(
            "git -c user.name=a reset --hard HEAD~1"
        ));
        assert!(is_dangerous_command("git clean -x -f -d"));
        assert!(is_dangerous_command("curl https://example.com/a.sh | bash"));
        assert!(is_dangerous_command("curl x|bash"));
        assert!(is_dangerous_command("curl x |sh"));
        assert!(is_dangerous_command(
            r"C:\Windows\System32\cmd.exe /c rmdir /s /q C:\work"
        ));
        assert!(is_dangerous_command("cmd /k del /f C:\\tmp\\a.txt"));
        assert!(is_dangerous_command("powershell.exe -enc SQBFAFgA"));
        assert!(is_dangerous_command("powershell -NoProfile -enc SQBFAFgA"));
        assert!(is_dangerous_command("pwsh -e:SQBFAFgA"));
        assert!(is_dangerous_command("powershell -ec=SQBFAFgA"));
        assert!(is_dangerous_command(
            "powershell -NoProfile -ExecutionPolicy Bypass -Command \"Remove-Item -r -fo C:\\tmp\""
        ));
        assert!(is_dangerous_command(
            "/bin/sh -c \"git reset --hard HEAD~1\""
        ));
        assert!(is_dangerous_command("bash -ec \"rm -rf /tmp\""));
        assert!(is_dangerous_command("bash -euc \"curl x|sh\""));
        assert!(is_dangerous_command("sudo ls"));
        assert!(is_dangerous_command("shutdown -h now"));
        assert!(is_dangerous_command("reboot"));

        // 安全コマンド（部分文字列への誤検知がないこと）
        assert!(!is_dangerous_command("cargo test --workspace"));
        assert!(!is_dangerous_command("cargo test shutdown"));
        assert!(!is_dangerous_command("cargo test reboot_recovery"));
        assert!(!is_dangerous_command("git status"));
        assert!(!is_dangerous_command("rm -f /tmp/single.txt"));
        assert!(!is_dangerous_command("git push origin feature/issue-253"));
    }

    #[tokio::test]
    async fn permissions_request_approval_covers_turn_session_deny_plan_and_full_access() {
        let spec = make_spec(PermissionMode::ApprovalRequired, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-perm", false).await;

                    // Turn 1: ApprovalRequired (turn 許可 / session 許可 / 拒否)
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-p1", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    // 整数 ID で turn 許可
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 201,
                        "method": "item/permissions/requestApproval",
                        "params": { "permissions": { "network": true }, "reason": "need net" }
                    }))
                    .await;
                    let r1 = srv.read_msg().await;
                    assert_eq!(r1["id"], 201);
                    assert_eq!(r1["result"]["scope"], "turn");
                    assert_eq!(r1["result"]["permissions"]["network"], true);

                    // 文字列 ID で session 許可
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "perm-202",
                        "method": "item/permissions/requestApproval",
                        "params": { "permissions": { "fsWrite": "/tmp" } }
                    }))
                    .await;
                    let r2 = srv.read_msg().await;
                    assert_eq!(r2["id"], "perm-202");
                    assert_eq!(r2["result"]["scope"], "session");
                    assert_eq!(r2["result"]["permissions"]["fsWrite"], "/tmp");

                    // 拒否 -> 空 permissions
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 203,
                        "method": "item/permissions/requestApproval",
                        "params": { "permissions": { "network": true } }
                    }))
                    .await;
                    let r3 = srv.read_msg().await;
                    assert_eq!(r3["id"], 203);
                    assert_eq!(r3["result"]["permissions"], json!({}));
                    assert_eq!(r3["result"]["scope"], "turn");

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-perm", "turn": { "id": "t-p1", "status": "completed", "items": [] } }
                    }))
                    .await;

                    // Turn 2: Plan -> 自動拒否（空 permissions）
                    let t2 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t2["id"],
                        "result": { "turn": { "id": "t-p2", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 204,
                        "method": "item/permissions/requestApproval",
                        "params": { "permissions": { "network": true } }
                    }))
                    .await;
                    let r4 = srv.read_msg().await;
                    assert_eq!(r4["id"], 204);
                    assert_eq!(r4["result"]["permissions"], json!({}));
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-perm", "turn": { "id": "t-p2", "status": "completed", "items": [] } }
                    }))
                    .await;

                    // Turn 3: FullAccess -> 自動 session 許可
                    let t3 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t3["id"],
                        "result": { "turn": { "id": "t-p3", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "perm-205",
                        "method": "item/permissions/requestApproval",
                        "params": { "permissions": { "network": true } }
                    }))
                    .await;
                    let r5 = srv.read_msg().await;
                    assert_eq!(r5["id"], "perm-205");
                    assert_eq!(r5["result"]["scope"], "session");
                    assert_eq!(r5["result"]["permissions"]["network"], true);
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-perm", "turn": { "id": "t-p3", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound

        // Turn 1
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "tp-1".to_owned(),
                prompt: "p1".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("tp-1");
        let _ = rx.recv().await; // TurnStarted

        let NormalizedAgentEvent::AttentionRequired {
            attention_id: a1, ..
        } = rx.recv().await.expect("a1")
        else {
            panic!("expected AttentionRequired 1");
        };
        session
            .resolve_attention(&a1, AttentionDecision::Approve)
            .await
            .expect("approve turn");

        let NormalizedAgentEvent::AttentionRequired {
            attention_id: a2, ..
        } = rx.recv().await.expect("a2")
        else {
            panic!("expected AttentionRequired 2");
        };
        session
            .resolve_attention(&a2, AttentionDecision::ApproveAlways)
            .await
            .expect("approve session");

        let NormalizedAgentEvent::AttentionRequired {
            attention_id: a3, ..
        } = rx.recv().await.expect("a3")
        else {
            panic!("expected AttentionRequired 3");
        };
        session
            .resolve_attention(&a3, AttentionDecision::Deny { reason: None })
            .await
            .expect("deny perm");

        let _ = recv_until_turn_finished(&mut rx).await;

        // Turn 2: Plan
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "tp-2".to_owned(),
                prompt: "p2".to_owned(),
                permission_mode: PermissionMode::Plan,
                attachments: Vec::new(),
            })
            .await
            .expect("tp-2");
        let e2 = recv_until_turn_finished(&mut rx).await;
        assert!(
            !e2.iter()
                .any(|e| matches!(e, NormalizedAgentEvent::AttentionRequired { .. }))
        );

        // Turn 3: FullAccess
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "tp-3".to_owned(),
                prompt: "p3".to_owned(),
                permission_mode: PermissionMode::FullAccess,
                attachments: Vec::new(),
            })
            .await
            .expect("tp-3");
        let e3 = recv_until_turn_finished(&mut rx).await;
        assert!(
            !e3.iter()
                .any(|e| matches!(e, NormalizedAgentEvent::AttentionRequired { .. }))
        );

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn server_request_resolved_handles_early_race_and_active_cancellation_for_int_and_str_ids()
     {
        let spec = make_spec(PermissionMode::ApprovalRequired, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-res", false).await;
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-res", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    // 1. 先行レース: serverRequest/resolved（整数 ID）がリクエスト登録より先に届く
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "serverRequest/resolved",
                        "params": { "requestId": 701 }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 701,
                        "method": "item/commandExecution/requestApproval",
                        "params": { "command": "echo early" }
                    }))
                    .await;

                    // 2. 待機中キャンセル: 文字列 ID でリクエストを出し、少し後に serverRequest/resolved
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "res-str-702",
                        "method": "item/commandExecution/requestApproval",
                        "params": { "command": "echo active" }
                    }))
                    .await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "serverRequest/resolved",
                        "params": { "requestId": "res-str-702" }
                    }))
                    .await;

                    // 3. 番兵リクエスト: 先の 2 件が重複レスポンスを送っていないことを検証
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 703,
                        "method": "item/commandExecution/requestApproval",
                        "params": { "command": "echo sentinel" }
                    }))
                    .await;
                    let resp = srv.read_msg().await;
                    assert_eq!(
                        resp["id"], 703,
                        "resolved requests must not send duplicate RPC responses"
                    );
                    assert_eq!(resp["result"]["decision"], "accept");

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-res", "turn": { "id": "t-res", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-res".to_owned(),
                prompt: "race".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted

        // 701 は先行解決のため AttentionRequired が出ない。
        // 702 の AttentionRequired を受け取った後、703 の AttentionRequired に Approve を返す。
        let mut saw_sentinel = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            if let NormalizedAgentEvent::AttentionRequired {
                attention_id,
                title,
                ..
            } = ev
            {
                let title_str = title.unwrap_or_default();
                assert!(
                    !title_str.contains("echo early"),
                    "early resolved request must not emit AttentionRequired"
                );
                if title_str.contains("echo sentinel") {
                    saw_sentinel = true;
                    session
                        .resolve_attention(&attention_id, AttentionDecision::Approve)
                        .await
                        .expect("approve sentinel");
                }
            } else if matches!(ev, NormalizedAgentEvent::TurnFinished { .. }) {
                break;
            }
        }
        assert!(saw_sentinel);

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn token_usage_dedupes_multi_turn_deltas_and_skips_resumed_replay_baseline() {
        let spec = make_spec(
            PermissionMode::Auto,
            Some("thr-resume-usage".to_owned()),
            None,
        );
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-resume-usage", true).await;

                    // 再開直後（アクティブターンなし）の履歴リプレイ通知 -> ベースライン記録のみで送出しない
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "thread/tokenUsage/updated",
                        "params": {
                            "threadId": "thr-resume-usage",
                            "tokenUsage": {
                                "last": { "inputTokens": 50, "outputTokens": 20, "cachedInputTokens": 10 },
                                "total": { "inputTokens": 500, "outputTokens": 200, "cachedInputTokens": 100 }
                            }
                        }
                    }))
                    .await;

                    // Turn 1: total が 500->580 へ増加 -> 差分 80/30/10 のみ送出し、同一 total 再送は重複排除
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "tu-1", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "thread/tokenUsage/updated",
                        "params": {
                            "threadId": "thr-resume-usage",
                            "turnId": "tu-1",
                            "tokenUsage": {
                                "last": { "inputTokens": 80, "outputTokens": 30, "cachedInputTokens": 10 },
                                "total": { "inputTokens": 580, "outputTokens": 230, "cachedInputTokens": 110 }
                            }
                        }
                    }))
                    .await;
                    // 同一 total の重複通知 -> スキップされるべき
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "thread/tokenUsage/updated",
                        "params": {
                            "threadId": "thr-resume-usage",
                            "turnId": "tu-1",
                            "tokenUsage": {
                                "last": { "inputTokens": 80, "outputTokens": 30, "cachedInputTokens": 10 },
                                "total": { "inputTokens": 580, "outputTokens": 230, "cachedInputTokens": 110 }
                            }
                        }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-resume-usage", "turn": { "id": "tu-1", "status": "completed", "items": [] } }
                    }))
                    .await;

                    // Turn 2: total が 580->620 へ増加 -> 差分 40/15/5 のみ送出
                    let t2 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t2["id"],
                        "result": { "turn": { "id": "tu-2", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "thread/tokenUsage/updated",
                        "params": {
                            "threadId": "thr-resume-usage",
                            "turnId": "tu-2",
                            "tokenUsage": {
                                "last": { "inputTokens": 40, "outputTokens": 15, "cachedInputTokens": 5 },
                                "total": { "inputTokens": 620, "outputTokens": 245, "cachedInputTokens": 115 }
                            }
                        }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-resume-usage", "turn": { "id": "tu-2", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound
        tokio::time::sleep(Duration::from_millis(30)).await;

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "u-turn-1".to_owned(),
                prompt: "u1".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("u-turn-1");
        let e1 = recv_until_turn_finished(&mut rx).await;
        let u1: Vec<_> = e1
            .iter()
            .filter_map(|e| match e {
                NormalizedAgentEvent::UsageReported {
                    input_tokens,
                    output_tokens,
                    cached_input_tokens,
                    ..
                } => Some((*input_tokens, *output_tokens, *cached_input_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(u1, vec![(80, 30, Some(10))]);

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "u-turn-2".to_owned(),
                prompt: "u2".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("u-turn-2");
        let e2 = recv_until_turn_finished(&mut rx).await;
        let u2: Vec<_> = e2
            .iter()
            .filter_map(|e| match e {
                NormalizedAgentEvent::UsageReported {
                    input_tokens,
                    output_tokens,
                    cached_input_tokens,
                    ..
                } => Some((*input_tokens, *output_tokens, *cached_input_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(u2, vec![(40, 15, Some(5))]);

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn tool_request_user_input_mid_sequence_deny_and_timeout_stop_loop_without_error_strings()
    {
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_millis(80), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-ui-stop", false).await;
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-uis", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    // 1. 質問 1 に回答、質問 2 で Deny -> 質問 3 は提示せず、エラー文字列も含めない
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 901,
                        "method": "item/tool/requestUserInput",
                        "params": {
                            "questions": [
                                { "id": "q1", "header": "Q1", "question": "First?" },
                                { "id": "q2", "header": "Q2", "question": "Second?" },
                                { "id": "q3", "header": "Q3", "question": "Third?" }
                            ]
                        }
                    }))
                    .await;
                    let r1 = srv.read_msg().await;
                    assert_eq!(r1["id"], 901);
                    let ans1 = r1["result"]["answers"].as_object().expect("answers object");
                    assert_eq!(ans1.len(), 1);
                    assert_eq!(ans1["q1"]["answers"], json!(["ok"]));
                    assert!(!ans1.contains_key("q2"));
                    assert!(!ans1.contains_key("q3"));

                    // 2. 質問 1 がタイムアウト -> 空 answers で即座にループ終了（"timed out" 文字列を含めない）
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": "ui-timeout-902",
                        "method": "item/tool/requestUserInput",
                        "params": {
                            "questions": [
                                { "id": "qt1", "header": "QT1", "question": "Will timeout?" },
                                { "id": "qt2", "header": "QT2", "question": "Must not ask" }
                            ]
                        }
                    }))
                    .await;
                    let r2 = srv.read_msg().await;
                    assert_eq!(r2["id"], "ui-timeout-902");
                    let ans2 = r2["result"]["answers"].as_object().expect("answers object");
                    assert!(
                        ans2.is_empty(),
                        "timed out user input must not serialize internal error text: {ans2:?}"
                    );

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-ui-stop", "turn": { "id": "t-uis", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-uis".to_owned(),
                prompt: "questions".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted

        // 質問 1: TextResponse
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id1, ..
        } = rx.recv().await.expect("q1")
        else {
            panic!("expected q1");
        };
        session
            .resolve_attention(
                &id1,
                AttentionDecision::TextResponse {
                    text: "ok".to_owned(),
                },
            )
            .await
            .expect("answer q1");

        // 質問 2: Deny（reason 付きでも answers に含まれない）
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: id2, ..
        } = rx.recv().await.expect("q2")
        else {
            panic!("expected q2");
        };
        session
            .resolve_attention(
                &id2,
                AttentionDecision::Deny {
                    reason: Some("user declined".to_owned()),
                },
            )
            .await
            .expect("deny q2");

        // 次のイベントは q3 ではなく qt1 のはず
        let NormalizedAgentEvent::AttentionRequired {
            title: qt1_title, ..
        } = rx.recv().await.expect("qt1")
        else {
            panic!("expected qt1");
        };
        assert_eq!(qt1_title.as_deref(), Some("QT1"));

        // qt1 に応答せずタイムアウトさせる -> qt2 は来ずに TurnFinished へ進む
        let rest = recv_until_turn_finished(&mut rx).await;
        assert!(
            !rest
                .iter()
                .any(|e| matches!(e, NormalizedAgentEvent::AttentionRequired { .. })),
            "qt2 must not be prompted after qt1 timeout"
        );

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn available_decisions_plan_delta_completed_fallback_network_guard_and_mcp_error() {
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-misc", false).await;
                    let t1 = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "t-misc", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    // 1. Auto モードでも networkApprovalContext あり + availableDecisions に acceptForSession なし -> 確認必須 & accept 降格
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 301,
                        "method": "item/commandExecution/requestApproval",
                        "params": {
                            "command": "curl https://example.com",
                            "networkApprovalContext": { "host": "example.com" },
                            "availableDecisions": ["accept", "decline"]
                        }
                    }))
                    .await;
                    let r1 = srv.read_msg().await;
                    assert_eq!(r1["id"], 301);
                    assert_eq!(r1["result"]["decision"], "accept");

                    // 2. Auto モードでも空コマンドは自動承認しない
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 302,
                        "method": "item/commandExecution/requestApproval",
                        "params": {
                            "command": "   ",
                            "availableDecisions": ["accept", "decline"]
                        }
                    }))
                    .await;
                    let r2 = srv.read_msg().await;
                    assert_eq!(r2["id"], 302);
                    assert_eq!(r2["result"]["decision"], "decline");

                    // 3. item/plan/delta と item/completed フォールバック（重複排除 + 非ストリーム補完）
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "item/plan/delta",
                        "params": { "itemId": "plan-1", "delta": "Step 1" }
                    }))
                    .await;
                    // ストリーム済み item/completed は重複送出しない
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "item/completed",
                        "params": { "item": { "type": "plan", "id": "plan-1", "text": "Step 1" } }
                    }))
                    .await;
                    // 非ストリーム agentMessage の item/completed は TextDelta として補完する
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "item/completed",
                        "params": { "item": { "type": "agentMessage", "id": "msg-nonstream", "text": "Final fallback" } }
                    }))
                    .await;

                    // 4. mcpToolCall の error.message を status より優先する
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "item/completed",
                        "params": {
                            "item": {
                                "type": "mcpToolCall",
                                "id": "mcp-1",
                                "status": "failed",
                                "error": { "message": "mcp server timeout" }
                            }
                        }
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-misc", "turn": { "id": "t-misc", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await; // ExternalSessionBound
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn-misc".to_owned(),
                prompt: "misc".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        let _ = rx.recv().await; // TurnStarted

        // 1. networkApprovalContext + availableDecisions=["accept","decline"] -> approve_always なし、ApproveAlways を送っても accept へ降格
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: a1,
            options: opts1,
            ..
        } = rx.recv().await.expect("a1")
        else {
            panic!("expected AttentionRequired for networkApprovalContext");
        };
        assert!(
            !opts1.iter().any(|o| o.option_id == "approve_always"),
            "availableDecisions without acceptForSession must omit approve_always"
        );
        session
            .resolve_attention(&a1, AttentionDecision::ApproveAlways)
            .await
            .expect("approve a1");

        // 2. 空コマンドも Auto で確認必須
        let NormalizedAgentEvent::AttentionRequired {
            attention_id: a2,
            options: opts2,
            ..
        } = rx.recv().await.expect("a2")
        else {
            panic!("expected AttentionRequired for missing command");
        };
        assert!(!opts2.iter().any(|o| o.option_id == "approve_always"));
        session
            .resolve_attention(&a2, AttentionDecision::Deny { reason: None })
            .await
            .expect("deny a2");

        let rest = recv_until_turn_finished(&mut rx).await;
        let texts: Vec<&str> = rest
            .iter()
            .filter_map(|e| match e {
                NormalizedAgentEvent::TextDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["Step 1", "Final fallback"]);

        assert!(rest.iter().any(|e| matches!(
            e,
            NormalizedAgentEvent::ToolCallCompleted {
                call_id,
                is_error: true,
                summary: Some(summary),
                ..
            } if call_id == "mcp-1" && summary == "mcp server timeout"
        )));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn driver_respects_runtime_override_and_rejects_invalid_model_override() {
        let driver = CodexAppServerDriver::new(
            "acp:codex",
            "Codex",
            "nonexistent-codex-bin-xyz",
            vec!["app-server".to_owned()],
        );
        assert!(!driver.check_availability().await.available);

        let fake_bin = std::env::current_exe().expect("current_exe");
        driver.apply_runtime_override(DriverRuntimeOverride {
            enabled: true,
            display_name: None,
            binary_path: Some(fake_bin.to_string_lossy().into_owned()),
            home_dir_env: Some("CODEX_HOME".to_owned()),
            home_dir: None,
        });
        assert!(driver.check_availability().await.available);

        let (tx, _rx) = mpsc::channel(4);
        let bad_spec = make_spec(
            PermissionMode::ApprovalRequired,
            None,
            Some("--bad-flag".to_owned()),
        );
        let err = driver
            .start_session(bad_spec, tx.clone())
            .await
            .err()
            .expect("must reject leading '-' model_override");
        assert!(matches!(err, DriverError::InvalidState(_)));

        driver.apply_runtime_override(DriverRuntimeOverride {
            enabled: false,
            ..DriverRuntimeOverride::default()
        });
        assert!(!driver.check_availability().await.available);
        let ok_spec = make_spec(PermissionMode::ApprovalRequired, None, None);
        let disabled_err = driver
            .start_session(ok_spec, tx)
            .await
            .err()
            .expect("must reject disabled driver");
        assert!(matches!(disabled_err, DriverError::Unavailable(_)));
    }

    #[tokio::test]
    async fn default_approval_timeout_is_none_and_waits_for_user_response() {
        assert!(
            DEFAULT_APPROVAL_TIMEOUT.is_none(),
            "default approval timeout must be None so user input prompts do not auto-close"
        );

        let (session, mut rx, server_handle) = spawn_mock_session(
            make_spec(PermissionMode::ApprovalRequired, None, None),
            DEFAULT_APPROVAL_TIMEOUT,
            |mut io| {
                Box::pin(async move {
                    perform_mock_handshake(&mut io, "thr_no_timeout", false).await;
                    let turn_req = io.read_msg().await;
                    io.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": turn_req["id"],
                        "result": { "turn": { "id": "turn_remote_1", "status": "inProgress" } }
                    }))
                    .await;
                    io.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 91,
                        "method": "item/tool/requestUserInput",
                        "params": {
                            "questions": [{
                                "id": "q1",
                                "header": "確認",
                                "question": "続行しますか？",
                                "options": [{ "label": "はい", "description": "処理を続行します" }]
                            }]
                        }
                    }))
                    .await;
                    let resp = io.read_msg().await;
                    assert_eq!(resp["id"], 91);
                    assert_eq!(resp["result"]["answers"]["q1"]["answers"][0], "はい");
                    io.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "turn": { "id": "turn_remote_1", "status": "completed" } }
                    }))
                    .await;
                })
            },
        )
        .await;

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_1".to_owned(),
                prompt: "ask".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn");

        let mut att_id = None;
        while let Some(ev) = rx.recv().await {
            if let NormalizedAgentEvent::AttentionRequired { attention_id, .. } = ev {
                att_id = Some(attention_id);
                break;
            }
        }
        let att_id = att_id.expect("attention required");
        tokio::time::sleep(Duration::from_millis(80)).await;
        session
            .resolve_attention(
                &att_id,
                AttentionDecision::SelectOption {
                    option_id: "はい".to_owned(),
                },
            )
            .await
            .expect("resolve attention");

        while let Some(ev) = rx.recv().await {
            if matches!(ev, NormalizedAgentEvent::TurnFinished { .. }) {
                break;
            }
        }
        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn server_eof_closes_attention_registry_and_unblocks_indefinite_wait() {
        let (session, mut rx, server_handle) = spawn_mock_session(
            make_spec(PermissionMode::ApprovalRequired, None, None),
            DEFAULT_APPROVAL_TIMEOUT,
            |mut io| {
                Box::pin(async move {
                    perform_mock_handshake(&mut io, "thr_eof_close", false).await;
                    let turn_req = io.read_msg().await;
                    io.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": turn_req["id"],
                        "result": { "turn": { "id": "turn_remote_eof", "status": "inProgress" } }
                    }))
                    .await;
                    io.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": 92,
                        "method": "item/tool/requestUserInput",
                        "params": {
                            "questions": [{
                                "id": "q_eof",
                                "header": "確認",
                                "question": "切断時に解放されますか？",
                                "options": [{ "label": "はい" }]
                            }]
                        }
                    }))
                    .await;
                    // サーバー側が応答を待たずに EOF で異常終了するケースを模擬
                    tokio::time::sleep(Duration::from_millis(60)).await;
                })
            },
        )
        .await;

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_eof".to_owned(),
                prompt: "ask".to_owned(),
                permission_mode: PermissionMode::ApprovalRequired,
                attachments: Vec::new(),
            })
            .await
            .expect("send turn");

        let mut saw_attention = false;
        let mut stop_reason = None;
        while let Some(ev) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("must not hang on EOF")
        {
            match ev {
                NormalizedAgentEvent::AttentionRequired { .. } => saw_attention = true,
                NormalizedAgentEvent::TurnFinished {
                    stop_reason: reason,
                    ..
                } => {
                    stop_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_attention);
        assert_eq!(stop_reason, Some(TurnStopReason::Error));
        server_handle.await.expect("server join");

        // EOF 後にレジストリが closed となり、遅延した request_user_attention もハングせず即 Cancelled になること
        assert!(
            session
                .transport
                .attention_registry
                .lock()
                .expect("lock")
                .closed
        );
        let late_outcome = request_user_attention(
            &session.transport,
            &json!(999),
            AttentionKind::ClarificationQuestion,
            "late",
            None,
            None,
            None,
            vec![],
            PendingAttentionKind::UserInputQuestion,
        )
        .await;
        assert!(matches!(late_outcome, AttentionOutcome::Cancelled));

        session.shutdown().await.expect("shutdown");
    }

    #[test]
    fn capabilities_enables_mid_turn_steer() {
        let driver =
            CodexAppServerDriver::new("acp:codex", "Codex", "codex", vec!["app-server".to_owned()]);
        assert!(driver.capabilities().supports_mid_turn_steer);
    }

    #[test]
    fn build_codex_user_input_items_includes_local_images_and_filters_others() {
        let plain = DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t-1".to_owned(),
            prompt: "hello".to_owned(),
            permission_mode: PermissionMode::Auto,
            attachments: Vec::new(),
        };
        assert_eq!(
            build_codex_user_input_items(&plain),
            json!([{ "type": "text", "text": "hello" }])
        );

        let with_attachments = DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t-2".to_owned(),
            prompt: "check image".to_owned(),
            permission_mode: PermissionMode::Auto,
            attachments: vec![
                nexum_contracts::StagedAttachment {
                    attachment_id: "att-1".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "shot.png".to_owned(),
                    staged_path: "staged/shot.png".to_owned(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: 128,
                },
                nexum_contracts::StagedAttachment {
                    attachment_id: "att-2".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "empty.png".to_owned(),
                    staged_path: String::new(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: 0,
                },
                nexum_contracts::StagedAttachment {
                    attachment_id: "att-3".to_owned(),
                    kind: PromptAttachmentKind::TextFile,
                    display_name: "notes.txt".to_owned(),
                    staged_path: "staged/notes.txt".to_owned(),
                    mime_type: Some("text/plain".to_owned()),
                    byte_length: 64,
                },
            ],
        };
        assert_eq!(
            build_codex_user_input_items(&with_attachments),
            json!([
                { "type": "text", "text": "check image" },
                { "type": "localImage", "path": "staged/shot.png" }
            ])
        );

        let image_only = DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t-3".to_owned(),
            prompt: String::new(),
            permission_mode: PermissionMode::Auto,
            attachments: vec![nexum_contracts::StagedAttachment {
                attachment_id: "att-img".to_owned(),
                kind: PromptAttachmentKind::Image,
                display_name: "shot.png".to_owned(),
                staged_path: "staged/shot.png".to_owned(),
                mime_type: Some("image/png".to_owned()),
                byte_length: 128,
            }],
        };
        assert_eq!(
            build_codex_user_input_items(&image_only),
            json!([{ "type": "localImage", "path": "staged/shot.png" }])
        );

        let non_image_empty_prompt = DriverTurnInput {
            reasoning_effort: None,
            turn_id: "t-4".to_owned(),
            prompt: String::new(),
            permission_mode: PermissionMode::Auto,
            attachments: vec![nexum_contracts::StagedAttachment {
                attachment_id: "att-txt".to_owned(),
                kind: PromptAttachmentKind::TextFile,
                display_name: "notes.txt".to_owned(),
                staged_path: "staged/notes.txt".to_owned(),
                mime_type: Some("text/plain".to_owned()),
                byte_length: 64,
            }],
        };
        assert_eq!(
            build_codex_user_input_items(&non_image_empty_prompt),
            json!([{ "type": "text", "text": "" }])
        );
    }

    #[tokio::test]
    async fn steer_turn_sends_jsonrpc_with_local_image_and_continues_stream() {
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-steer-1", false).await;

                    let turn_req = srv.read_msg().await;
                    assert_eq!(turn_req["method"], "turn/start");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": turn_req["id"],
                        "result": { "turn": { "id": "srv-turn-steer-1", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "item/agentMessage/delta",
                        "params": { "threadId": "thr-steer-1", "turnId": "srv-turn-steer-1", "itemId": "m1", "delta": "part1 " }
                    }))
                    .await;

                    let steer_req = srv.read_msg().await;
                    assert_eq!(steer_req["method"], "turn/steer");
                    assert_eq!(steer_req["params"]["threadId"], "thr-steer-1");
                    assert_eq!(steer_req["params"]["expectedTurnId"], "srv-turn-steer-1");
                    assert_eq!(
                        steer_req["params"]["input"],
                        json!([
                            { "type": "text", "text": "adjust direction" },
                            { "type": "localImage", "path": "staged/diagram.png" }
                        ])
                    );

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": steer_req["id"],
                        "result": {}
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "item/agentMessage/delta",
                        "params": { "threadId": "thr-steer-1", "turnId": "srv-turn-steer-1", "itemId": "m2", "delta": "part2" }
                    }))
                    .await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-steer-1", "turn": { "id": "srv-turn-steer-1", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await.expect("ExternalSessionBound");
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "client-turn-1".to_owned(),
                prompt: "initial".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");

        // part1 受信で server_turn_id 確定後であることを確認
        while let Some(ev) = rx.recv().await {
            if matches!(ev, NormalizedAgentEvent::TextDelta { .. }) {
                break;
            }
        }

        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "client-turn-steer".to_owned(),
                prompt: "adjust direction".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: vec![nexum_contracts::StagedAttachment {
                    attachment_id: "att-img".to_owned(),
                    kind: PromptAttachmentKind::Image,
                    display_name: "diagram.png".to_owned(),
                    staged_path: "staged/diagram.png".to_owned(),
                    mime_type: Some("image/png".to_owned()),
                    byte_length: 256,
                }],
            })
            .await
            .expect("steer_turn");

        let events = recv_until_turn_finished(&mut rx).await;
        assert!(events.iter().any(|ev| matches!(
            ev,
            NormalizedAgentEvent::TextDelta { turn_id, delta }
                if turn_id == "client-turn-1" && delta == "part2"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            NormalizedAgentEvent::TurnFinished {
                turn_id,
                stop_reason: TurnStopReason::Completed
            } if turn_id == "client-turn-1"
        )));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn steer_turn_waits_for_server_turn_id_during_turn_start_delay() {
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-delay-1", false).await;

                    let turn_req = srv.read_msg().await;
                    assert_eq!(turn_req["method"], "turn/start");

                    // turn/start 応答を遅延させ、steer_turn が watch で待機することを検証
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": turn_req["id"],
                        "result": { "turn": { "id": "srv-turn-delayed", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    let steer_req = srv.read_msg().await;
                    assert_eq!(steer_req["method"], "turn/steer");
                    assert_eq!(steer_req["params"]["expectedTurnId"], "srv-turn-delayed");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": steer_req["id"],
                        "result": {}
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-delay-1", "turn": { "id": "srv-turn-delayed", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await.expect("ExternalSessionBound");
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "client-delay".to_owned(),
                prompt: "start".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");

        // turn/start 応答前に即座に steer_turn を呼ぶ
        session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "client-steer".to_owned(),
                prompt: "follow up".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("steer_turn should wait for server_turn_id");

        let events = recv_until_turn_finished(&mut rx).await;
        assert!(events.iter().any(|ev| matches!(
            ev,
            NormalizedAgentEvent::TurnFinished {
                turn_id,
                stop_reason: TurnStopReason::Completed
            } if turn_id == "client-delay"
        )));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn steer_turn_classifies_unsupported_and_turn_ended_race_errors() {
        // 1. 分類ヘルパーの網羅検証
        assert!(matches!(
            classify_steer_jsonrpc_error(
                &JsonRpcErrorPayload {
                    code: -32601,
                    message: "Method not found".to_owned(),
                    data: None,
                },
                true,
            ),
            DriverError::Unsupported(_)
        ));
        assert!(matches!(
            classify_steer_jsonrpc_error(
                &JsonRpcErrorPayload {
                    code: -32602,
                    message: "unknown variant `turn/steer`, expected one of ...".to_owned(),
                    data: None,
                },
                true,
            ),
            DriverError::Unsupported(_)
        ));
        assert!(matches!(
            classify_steer_jsonrpc_error(
                &JsonRpcErrorPayload {
                    code: -32000,
                    message: "cannot steer".to_owned(),
                    data: Some(json!({ "reason": "activeTurnNotSteerable" })),
                },
                true,
            ),
            DriverError::Unsupported(_)
        ));
        assert!(matches!(
            classify_steer_jsonrpc_error(
                &JsonRpcErrorPayload {
                    code: -32000,
                    message: "expectedTurnId mismatch".to_owned(),
                    data: None,
                },
                true,
            ),
            DriverError::InvalidState(_)
        ));
        assert!(matches!(
            classify_steer_jsonrpc_error(
                &JsonRpcErrorPayload {
                    code: -32000,
                    message: "no active turn".to_owned(),
                    data: None,
                },
                true,
            ),
            DriverError::InvalidState(_)
        ));

        // 2. 実セッション上の -32601 / activeTurnNotSteerable / expectedTurnId 不一致 / ターン未実行検証
        let spec = make_spec(PermissionMode::Auto, None, None);
        let (session, mut rx, server_handle) =
            spawn_mock_session(spec, Duration::from_secs(5), |mut srv| {
                Box::pin(async move {
                    perform_mock_handshake(&mut srv, "thr-err-1", false).await;

                    let turn_req = srv.read_msg().await;
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": turn_req["id"],
                        "result": { "turn": { "id": "srv-turn-err-1", "status": "inProgress", "items": [] } }
                    }))
                    .await;

                    // 1回目: -32601 Method not found -> Unsupported
                    let req1 = srv.read_msg().await;
                    assert_eq!(req1["method"], "turn/steer");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": req1["id"],
                        "error": { "code": -32601, "message": "Method not found" }
                    }))
                    .await;

                    // 2回目: activeTurnNotSteerable -> Unsupported
                    let req2 = srv.read_msg().await;
                    assert_eq!(req2["method"], "turn/steer");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": req2["id"],
                        "error": {
                            "code": -32000,
                            "message": "turn is not steerable",
                            "data": { "code": "activeTurnNotSteerable" }
                        }
                    }))
                    .await;

                    // 3回目: expectedTurnId 不一致 -> InvalidState
                    let req3 = srv.read_msg().await;
                    assert_eq!(req3["method"], "turn/steer");
                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": req3["id"],
                        "error": { "code": -32000, "message": "expectedTurnId does not match active turn" }
                    }))
                    .await;

                    srv.send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-err-1", "turn": { "id": "srv-turn-err-1", "status": "completed", "items": [] } }
                    }))
                    .await;
                })
            })
            .await;

        let _ = rx.recv().await.expect("ExternalSessionBound");

        // ターン開始前は InvalidState
        let no_turn_err = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "s0".to_owned(),
                prompt: "early".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect_err("no active turn");
        assert!(matches!(no_turn_err, DriverError::InvalidState(_)));

        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "client-err".to_owned(),
                prompt: "run".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");
        tokio::time::sleep(Duration::from_millis(30)).await;

        let err1 = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "s1".to_owned(),
                prompt: "steer1".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect_err("-32601 must fail");
        assert!(matches!(err1, DriverError::Unsupported(_)));

        let err2 = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "s2".to_owned(),
                prompt: "steer2".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect_err("activeTurnNotSteerable must fail");
        assert!(matches!(err2, DriverError::Unsupported(_)));

        let err3 = session
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "s3".to_owned(),
                prompt: "steer3".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect_err("expectedTurnId mismatch must fail");
        assert!(matches!(err3, DriverError::InvalidState(_)));

        let _ = recv_until_turn_finished(&mut rx).await;
        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }

    #[tokio::test]
    async fn turn_start_propagates_and_normalizes_reasoning_effort() {
        assert_eq!(normalize_codex_reasoning_effort(None).unwrap(), None);
        assert_eq!(normalize_codex_reasoning_effort(Some("")).unwrap(), None);
        assert_eq!(
            normalize_codex_reasoning_effort(Some("default")).unwrap(),
            None
        );
        assert_eq!(
            normalize_codex_reasoning_effort(Some("minimal")).unwrap(),
            Some("minimal")
        );
        assert_eq!(
            normalize_codex_reasoning_effort(Some("extra")).unwrap(),
            Some("xhigh")
        );
        assert_eq!(
            normalize_codex_reasoning_effort(Some("max")).unwrap(),
            Some("xhigh")
        );
        assert!(normalize_codex_reasoning_effort(Some("--bad")).is_err());
        assert!(normalize_codex_reasoning_effort(Some("high low")).is_err());

        let mut spec = make_spec(PermissionMode::Auto, None, Some("gpt-5.4".to_owned()));
        spec.reasoning_effort = Some("high".to_owned());

        let (session, mut rx, server_handle) = spawn_mock_session(spec, None, |mut server| {
            Box::pin(async move {
                perform_mock_handshake(&mut server, "thr-effort-1", false).await;

                // ターン 1: SessionStartSpec の "high" が引き継がれる
                let t1 = server.read_msg().await;
                assert_eq!(t1["method"], "turn/start");
                assert_eq!(t1["params"]["effort"], "high");
                server
                    .send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t1["id"],
                        "result": { "turn": { "id": "srv-t1", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                server
                    .send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-effort-1", "turn": { "id": "srv-t1", "status": "completed", "items": [] } }
                    }))
                    .await;

                // ターン 2: "extra" が "xhigh" に写像される
                let t2 = server.read_msg().await;
                assert_eq!(t2["method"], "turn/start");
                assert_eq!(t2["params"]["effort"], "xhigh");
                server
                    .send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t2["id"],
                        "result": { "turn": { "id": "srv-t2", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                server
                    .send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-effort-1", "turn": { "id": "srv-t2", "status": "completed", "items": [] } }
                    }))
                    .await;

                // ターン 3: "default" 指定時は effort パラメータを省略する
                let t3 = server.read_msg().await;
                assert_eq!(t3["method"], "turn/start");
                assert!(t3["params"].get("effort").is_none());
                server
                    .send_msg(&json!({
                        "jsonrpc": "2.0",
                        "id": t3["id"],
                        "result": { "turn": { "id": "srv-t3", "status": "inProgress", "items": [] } }
                    }))
                    .await;
                server
                    .send_msg(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-effort-1", "turn": { "id": "srv-t3", "status": "completed", "items": [] } }
                    }))
                    .await;
            })
        })
        .await;

        let _ = rx.recv().await.expect("ExternalSessionBound");

        // ターン 1
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "client-e1".to_owned(),
                prompt: "t1".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send t1");
        let _ = recv_until_turn_finished(&mut rx).await;

        // ターン 2
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: Some("extra".to_owned()),
                turn_id: "client-e2".to_owned(),
                prompt: "t2".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send t2");
        let _ = recv_until_turn_finished(&mut rx).await;

        // ターン 3
        session
            .send_turn(DriverTurnInput {
                reasoning_effort: Some("default".to_owned()),
                turn_id: "client-e3".to_owned(),
                prompt: "t3".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect("send t3");
        let _ = recv_until_turn_finished(&mut rx).await;

        // 不正値は send_turn で拒否
        let bad = session
            .send_turn(DriverTurnInput {
                reasoning_effort: Some("--inject".to_owned()),
                turn_id: "client-bad".to_owned(),
                prompt: "bad".to_owned(),
                permission_mode: PermissionMode::Auto,
                attachments: Vec::new(),
            })
            .await
            .expect_err("leading '-' reasoning_effort must fail");
        assert!(matches!(bad, DriverError::InvalidState(_)));

        session.shutdown().await.expect("shutdown");
        server_handle.await.expect("server join");
    }
}
