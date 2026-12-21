//! Session ワーカー実行ホスト (`SessionHost`)。
//!
//! 単一セッションの `LiveSession`（ACP / Claude CLI / 内蔵 `NexumHarnessDriver` /
//! `MockDriver` / フォーク拡張ドライバー）をデタッチプロセス内で保持し、
//! `SequencedRingBuffer` による欠損ゼロリプレイ・バックプレッシャ・`LingeringUnacked`・
//! 双方向コールバック再アタッチ待機バリアを提供する。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nexum_contracts::{
    DriverTurnInput, ErrorCode, NormalizedAgentEvent, PermissionMode, SessionCompactionRecord,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::lease::{RemoteExecOutput, RemoteTargetExecPort};
use nexum_core::presets::{DriverProtocol, load_builtin_external_agents, load_builtin_providers};
use nexum_core::secrets::{InMemorySecretStore, SecretStore, SecretString};
use nexum_drivers::acp::AcpDriver;
use nexum_drivers::claude::ClaudeCliDriver;
use nexum_drivers::codex_app_server::CodexAppServerDriver;
use nexum_drivers::mock::MockDriver;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::driver::{CompactionRecorder, NexumHarnessDriver, WorkspaceRootResolver};
use nexum_harness::llm::GenaiTransport;
use nexum_harness::ports::{
    BuiltinMcpToolBridge, HarnessError, SubagentSpawnRequest, SubagentSpawnResult, SubagentSpawner,
    ToolDefinition, ToolExecutionOutput,
};
use serde_json::{Value, json};
use tokio::sync::{RwLock, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::WorkerError;
use crate::metadata::WorkerToken;
use crate::protocol::{
    CommandResponse, FrameCodec, RawControlFrame, SecretSyncEntry, SessionAttachSnapshot,
    WorkerCallbackRequest, WorkerCallbackResponse, WorkerCommand, WorkerSequencedEvent,
    WorkerSessionEvent,
};
use crate::ring_buffer::{MAX_UNACKED_BYTES, MAX_UNACKED_EVENTS, SequencedRingBuffer};
use crate::transport::{
    IpcFrame, IpcListener, IpcReadHalf, IpcWriteHalf, ServerHandshakeOutcome,
    perform_server_handshake,
};

/// デタッチ中にハーネスがデーモン連携コールバックを呼んだ際の最大再アタッチ待機時間（30 秒）。
pub const REATTACH_CALLBACK_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// 不在中完走（`LingeringUnacked`）の既定最大待機時間（30 分）。
pub const DEFAULT_LINGERING_TTL: Duration = Duration::from_secs(30 * 60);

const TRACKED_PIDS_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DRIVER_EVENT_CHANNEL_CAPACITY: usize = 256;
const INBOUND_QUEUE_CAPACITY: usize = 256;
const OUTBOUND_QUEUE_CAPACITY: usize = 512;

/// `SessionHost` の動作設定。
#[derive(Debug, Clone)]
pub struct SessionHostConfig {
    pub worker_id: String,
    pub data_dir: PathBuf,
    pub lingering_ttl: Duration,
    pub callback_wait_timeout: Duration,
    pub max_unacked_events: usize,
    pub max_unacked_bytes: usize,
}

impl SessionHostConfig {
    /// 既定値で `SessionHostConfig` を生成する。
    pub fn new(worker_id: impl Into<String>, data_dir: PathBuf) -> Self {
        Self {
            worker_id: worker_id.into(),
            data_dir,
            lingering_ttl: DEFAULT_LINGERING_TTL,
            callback_wait_timeout: REATTACH_CALLBACK_WAIT_TIMEOUT,
            max_unacked_events: MAX_UNACKED_EVENTS,
            max_unacked_bytes: MAX_UNACKED_BYTES,
        }
    }
}

/// Session ワーカーの既定 capability 集合。
pub fn session_worker_capabilities() -> BTreeSet<String> {
    [
        "session.v1",
        "harness.secrets.v1",
        "harness.callbacks.v1",
        "compact.v1",
        "steer.v1",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

struct AuthenticatedConnection {
    read_half: IpcReadHalf,
    write_half: IpcWriteHalf,
    outcome: ServerHandshakeOutcome,
}

struct ActiveConnection {
    inbound_rx: mpsc::Receiver<Result<IpcFrame, WorkerError>>,
    reader_task: tokio::task::JoinHandle<()>,
    outbound_tx: mpsc::Sender<IpcFrame>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl ActiveConnection {
    fn from_authenticated(conn: AuthenticatedConnection) -> Self {
        let (inbound_tx, inbound_rx) =
            mpsc::channel::<Result<IpcFrame, WorkerError>>(INBOUND_QUEUE_CAPACITY);
        let mut read_half = conn.read_half;
        let reader_task = tokio::spawn(async move {
            loop {
                match read_half.read_frame().await {
                    Ok(Some(frame)) => {
                        if inbound_tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = inbound_tx.send(Err(err)).await;
                        break;
                    }
                }
            }
        });

        let (outbound_tx, mut outbound_rx) = mpsc::channel::<IpcFrame>(OUTBOUND_QUEUE_CAPACITY);
        let mut write_half = conn.write_half;
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = outbound_rx.recv().await {
                if write_half
                    .write_frame(frame.codec, &frame.payload)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            inbound_rx,
            reader_task,
            outbound_tx,
            writer_task,
        }
    }

    async fn send_json<T: serde::Serialize>(&self, value: &T) -> bool {
        let Ok(payload) = serde_json::to_vec(value) else {
            return false;
        };
        self.outbound_tx
            .send(IpcFrame {
                codec: FrameCodec::JsonControl,
                payload,
            })
            .await
            .is_ok()
    }

    fn close(self) {
        self.reader_task.abort();
        drop(self.inbound_rx);
        drop(self.outbound_tx);
        self.writer_task.abort();
    }

    async fn close_gracefully(self) {
        let Self {
            inbound_rx,
            reader_task,
            outbound_tx,
            mut writer_task,
        } = self;
        reader_task.abort();
        drop(inbound_rx);
        drop(outbound_tx);
        if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
    }
}

/// ワーカー → デーモンの双方向コールバックを管理する共有ブリッジ。
///
/// デタッチ中にコールバックが発生した場合は、新 `nexumd` が再アタッチするまで
/// 最大 `wait_timeout`（既定 30 秒）待機する。
#[derive(Clone)]
struct CallbackHub {
    outbound_tx: Arc<watch::Sender<Option<mpsc::Sender<IpcFrame>>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<WorkerCallbackResponse>>>>,
    wait_timeout: Duration,
}

impl CallbackHub {
    fn new(wait_timeout: Duration) -> Self {
        let (outbound_tx, _rx) = watch::channel(None);
        Self {
            outbound_tx: Arc::new(outbound_tx),
            pending: Arc::new(Mutex::new(HashMap::new())),
            wait_timeout,
        }
    }

    fn set_attached(&self, tx: mpsc::Sender<IpcFrame>) {
        let _ = self.outbound_tx.send(Some(tx));
    }

    fn set_detached(&self) {
        let _ = self.outbound_tx.send(None);
    }

    fn remove_pending(&self, callback_id: &str) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(callback_id);
    }

    fn resolve_response(&self, response: WorkerCallbackResponse) {
        let sender = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&response.callback_id)
        };
        if let Some(tx) = sender {
            let _ = tx.send(response);
        }
    }

    async fn invoke(&self, req: WorkerCallbackRequest) -> Result<WorkerCallbackResponse, String> {
        let callback_id = match &req {
            WorkerCallbackRequest::CallBuiltinMcp { callback_id, .. }
            | WorkerCallbackRequest::SpawnSubagent { callback_id, .. }
            | WorkerCallbackRequest::ExecRemoteTarget { callback_id, .. } => callback_id.clone(),
        };
        let frame_payload = serde_json::to_vec(&RawControlFrame {
            req_id: None,
            kind: "callback_request".to_owned(),
            payload: serde_json::to_value(&req).unwrap_or(Value::Null),
        })
        .map_err(|err| format!("failed to serialize callback_request: {err}"))?;

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(callback_id.clone(), resp_tx);
        }

        let mut rx = self.outbound_tx.subscribe();
        let deadline = Instant::now() + self.wait_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.remove_pending(&callback_id);
                return Err(
                    "daemon detached: timed out waiting for reattach to dispatch callback"
                        .to_owned(),
                );
            }

            let tx = match tokio::time::timeout(
                remaining,
                rx.wait_for(|opt| opt.as_ref().is_some_and(|s| !s.is_closed())),
            )
            .await
            {
                Ok(Ok(guard)) => guard.clone(),
                Ok(Err(_)) => {
                    self.remove_pending(&callback_id);
                    return Err("worker callback hub closed".to_owned());
                }
                Err(_) => {
                    self.remove_pending(&callback_id);
                    return Err(
                        "daemon detached: timed out waiting for reattach to dispatch callback"
                            .to_owned(),
                    );
                }
            };

            if let Some(tx) = tx {
                let frame = IpcFrame {
                    codec: FrameCodec::JsonControl,
                    payload: frame_payload.clone(),
                };
                if tx.send(frame).await.is_ok() {
                    break;
                }
            }
        }

        match tokio::time::timeout(self.wait_timeout, resp_rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err("callback response channel closed".to_owned()),
            Err(_) => {
                self.remove_pending(&callback_id);
                Err("timed out waiting for daemon callback response".to_owned())
            }
        }
    }
}

struct WorkerCompactionRecorder {
    extra_event_tx: mpsc::Sender<WorkerSessionEvent>,
}

#[async_trait]
impl CompactionRecorder for WorkerCompactionRecorder {
    async fn record_compaction(&self, record: SessionCompactionRecord) -> Result<(), HarnessError> {
        let _ = self
            .extra_event_tx
            .send(WorkerSessionEvent::CompactionRecorded { record })
            .await;
        Ok(())
    }
}

struct WorkerWorkspaceRootResolver {
    roots: Arc<RwLock<BTreeMap<String, String>>>,
}

#[async_trait]
impl WorkspaceRootResolver for WorkerWorkspaceRootResolver {
    async fn resolve_workspace_root(&self, session_id: &str) -> Option<PathBuf> {
        let guard = self.roots.read().await;
        guard.get(session_id).map(PathBuf::from)
    }
}

struct WorkerBuiltinMcpBridge {
    hub: CallbackHub,
    tools: Vec<ToolDefinition>,
}

#[async_trait]
impl BuiltinMcpToolBridge for WorkerBuiltinMcpBridge {
    fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.tools.clone()
    }

    fn handles_tool(&self, tool_name: &str) -> bool {
        tool_name.starts_with("nexum_db_") || self.tools.iter().any(|t| t.name == tool_name)
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: Value,
        session_id: Option<&str>,
    ) -> Result<ToolExecutionOutput, HarnessError> {
        let callback_id = new_id("cb");
        let resp = self
            .hub
            .invoke(WorkerCallbackRequest::CallBuiltinMcp {
                callback_id,
                tool_name: tool_name.to_owned(),
                arguments: json!({
                    "call_id": call_id,
                    "session_id": session_id,
                    "arguments": arguments,
                }),
            })
            .await
            .map_err(HarnessError::McpError)?;

        if !resp.ok {
            return Err(HarnessError::McpError(resp.error.unwrap_or_else(|| {
                "daemon builtin MCP callback failed".to_owned()
            })));
        }

        let payload = resp.payload.unwrap_or(Value::Null);
        serde_json::from_value(payload).map_err(|err| {
            HarnessError::McpError(format!("invalid ToolExecutionOutput from daemon: {err}"))
        })
    }
}

struct WorkerSubagentSpawner {
    parent_session_id: String,
    hub: CallbackHub,
}

#[async_trait]
impl SubagentSpawner for WorkerSubagentSpawner {
    async fn spawn_subagent(
        &self,
        request: SubagentSpawnRequest,
    ) -> Result<SubagentSpawnResult, HarnessError> {
        let callback_id = new_id("cb");
        let resp = self
            .hub
            .invoke(WorkerCallbackRequest::SpawnSubagent {
                callback_id,
                params: json!({
                    "parent_session_id": self.parent_session_id,
                    "request": request,
                }),
            })
            .await
            .map_err(HarnessError::Internal)?;

        if !resp.ok {
            return Err(HarnessError::Internal(
                resp.error
                    .unwrap_or_else(|| "daemon subagent callback failed".to_owned()),
            ));
        }

        let payload = resp.payload.unwrap_or(Value::Null);
        serde_json::from_value(payload).map_err(|err| {
            HarnessError::Internal(format!("invalid SubagentSpawnResult from daemon: {err}"))
        })
    }
}

struct WorkerRemoteExecPort {
    hub: CallbackHub,
}

impl RemoteTargetExecPort for WorkerRemoteExecPort {
    fn exec_fenced<'a>(
        &'a self,
        target_id: &'a str,
        os_user: &'a str,
        scope: &'a str,
        token: &'a nexum_contracts::LeaseToken,
        command: &'a str,
        working_dir: Option<&'a str>,
        timeout_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, DriverError>> {
        let hub = self.hub.clone();
        let params = json!({
            "target_id": target_id,
            "os_user": os_user,
            "scope": scope,
            "token": token,
            "command": command,
            "working_dir": working_dir,
            "timeout_ms": timeout_ms,
        });
        Box::pin(async move {
            let callback_id = new_id("cb");
            let resp = hub
                .invoke(WorkerCallbackRequest::ExecRemoteTarget {
                    callback_id,
                    params,
                })
                .await
                .map_err(DriverError::Internal)?;

            if !resp.ok {
                return Err(DriverError::Internal(resp.error.unwrap_or_else(|| {
                    "daemon remote exec callback failed".to_owned()
                })));
            }
            let payload = resp.payload.unwrap_or(Value::Null);
            let exit_code = payload
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(-1);
            let stdout = payload
                .get("stdout")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let stderr = payload
                .get("stderr")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let duration_ms = payload
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let truncated = payload
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(RemoteExecOutput {
                exit_code,
                stdout,
                stderr,
                duration_ms,
                truncated,
            })
        })
    }
}

/// Session ワーカーホスト本体を実行する。
pub async fn run_session_host(
    listener: IpcListener,
    token: WorkerToken,
    config: SessionHostConfig,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
) -> Result<(), WorkerError> {
    let mut drivers: HashMap<String, Arc<dyn AgentDriver>> = HashMap::new();
    let mut acp_drivers: HashMap<String, Arc<AcpDriver>> = HashMap::new();
    let mut claude_drivers: HashMap<String, Arc<ClaudeCliDriver>> = HashMap::new();
    let mut codex_drivers: HashMap<String, Arc<CodexAppServerDriver>> = HashMap::new();
    for preset in load_builtin_external_agents() {
        let driver: Arc<dyn AgentDriver> = match preset.protocol {
            DriverProtocol::Acp => {
                let d = Arc::new(AcpDriver::from_preset(preset));
                acp_drivers.insert(d.driver_id().to_owned(), Arc::clone(&d));
                d
            }
            DriverProtocol::ClaudeCli => {
                let d = Arc::new(ClaudeCliDriver::from_preset(preset));
                claude_drivers.insert(d.driver_id().to_owned(), Arc::clone(&d));
                d
            }
            DriverProtocol::CodexAppServer => {
                let d = Arc::new(CodexAppServerDriver::from_preset(preset));
                codex_drivers.insert(d.driver_id().to_owned(), Arc::clone(&d));
                d
            }
        };
        drivers.insert(driver.driver_id().to_owned(), driver);
    }
    let mock_driver: Arc<dyn AgentDriver> = Arc::new(MockDriver::new());
    drivers.insert(mock_driver.driver_id().to_owned(), mock_driver);
    for driver in extra_drivers {
        drivers.insert(driver.driver_id().to_owned(), driver);
    }

    let secret_store = Arc::new(InMemorySecretStore::new());
    let workspace_roots = Arc::new(RwLock::new(BTreeMap::<String, String>::new()));
    let callback_hub = CallbackHub::new(config.callback_wait_timeout);

    let mut ring_buffer =
        SequencedRingBuffer::with_limits(config.max_unacked_events, config.max_unacked_bytes);
    let latest_seq_shared = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let session_snapshot_shared = Arc::new(Mutex::new(SessionAttachSnapshot {
        worker_pid: std::process::id(),
        ..SessionAttachSnapshot::default()
    }));

    let (auth_tx, mut auth_rx) = mpsc::channel::<AuthenticatedConnection>(16);
    let accept_task = {
        let token = token.clone();
        let worker_id = config.worker_id.clone();
        let latest_seq_shared = Arc::clone(&latest_seq_shared);
        let session_snapshot_shared = Arc::clone(&session_snapshot_shared);
        tokio::spawn(async move {
            let pid = std::process::id();
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    break;
                };
                let token = token.clone();
                let worker_id = worker_id.clone();
                let auth_tx = auth_tx.clone();
                let latest_seq_shared = Arc::clone(&latest_seq_shared);
                let session_snapshot_shared = Arc::clone(&session_snapshot_shared);
                tokio::spawn(async move {
                    let outcome = perform_server_handshake(
                        &mut stream,
                        &token,
                        &worker_id,
                        pid,
                        session_worker_capabilities(),
                        |_selected_ver, last_acked| {
                            let latest =
                                latest_seq_shared.load(std::sync::atomic::Ordering::Acquire);
                            let snapshot = {
                                let guard = session_snapshot_shared
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                serde_json::to_value(&*guard).ok()
                            };
                            let replay_from = last_acked.saturating_add(1);
                            (snapshot, latest, replay_from)
                        },
                    )
                    .await;
                    if let Ok(outcome) = outcome {
                        let (read_half, write_half) = stream.into_split();
                        let _ = auth_tx
                            .send(AuthenticatedConnection {
                                read_half,
                                write_half,
                                outcome,
                            })
                            .await;
                    }
                });
            }
        })
    };

    let (extra_event_tx, mut extra_event_rx) = mpsc::channel::<WorkerSessionEvent>(128);
    let (compact_resp_tx, mut compact_resp_rx) = mpsc::channel::<(
        Option<u64>,
        Result<Option<SessionCompactionRecord>, DriverError>,
    )>(16);
    let mut driver_event_rx: Option<mpsc::Receiver<NormalizedAgentEvent>> = None;
    let mut live_session: Option<Arc<dyn LiveSession>> = None;
    let mut active_harness: Option<Arc<NexumHarnessDriver>> = None;
    let mut active_session_id: Option<String> = None;
    let mut last_tracked_pids: Vec<u32> = Vec::new();

    let mut active_conn: Option<ActiveConnection> = None;
    let mut pending_replay: VecDeque<WorkerSequencedEvent> = VecDeque::new();
    let mut lingering_deadline: Option<Instant> = None;
    let mut session_terminated = false;
    let mut pid_poll = tokio::time::interval(TRACKED_PIDS_POLL_INTERVAL);
    pid_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let can_receive_events = !ring_buffer.is_full();
        let replay_tx = if !pending_replay.is_empty() {
            active_conn.as_ref().map(|conn| conn.outbound_tx.clone())
        } else {
            None
        };

        tokio::select! {
            Some(new_conn) = auth_rx.recv() => {
                pending_replay.clear();
                if let Some(old) = active_conn.take() {
                    callback_hub.set_detached();
                    old.close();
                }
                let last_acked = new_conn.outcome.last_acked_worker_seq;
                ring_buffer.ack(last_acked);
                lingering_deadline = None;

                let conn = ActiveConnection::from_authenticated(new_conn);
                if session_terminated && !ring_buffer.has_unacked() {
                    conn.close_gracefully().await;
                    break;
                }

                // 未 Ack イベントを非ブロッキング送出キューへ積み、select! 内で段階的にリプレイする。
                pending_replay.extend(ring_buffer.replay_after(last_acked).cloned());
                callback_hub.set_attached(conn.outbound_tx.clone());
                active_conn = Some(conn);
            }

            permit_res = async {
                match replay_tx {
                    Some(tx) => Some(tx.reserve_owned().await),
                    None => std::future::pending().await,
                }
            } => {
                if let Some(res) = permit_res {
                    match res {
                        Ok(permit) => {
                            if let Some(seq_ev) = pending_replay.pop_front() {
                                let frame = RawControlFrame {
                                    req_id: None,
                                    kind: "session_event".to_owned(),
                                    payload: serde_json::to_value(&seq_ev).unwrap_or(Value::Null),
                                };
                                if let Ok(payload) = serde_json::to_vec(&frame) {
                                    permit.send(IpcFrame {
                                        codec: FrameCodec::JsonControl,
                                        payload,
                                    });
                                }
                            }
                        }
                        Err(_) => {
                            pending_replay.clear();
                            if let Some(old) = active_conn.take() {
                                callback_hub.set_detached();
                                old.close();
                            }
                            if session_terminated
                                && ring_buffer.has_unacked()
                                && lingering_deadline.is_none()
                            {
                                lingering_deadline = Some(Instant::now() + config.lingering_ttl);
                            }
                        }
                    }
                }
            }

            maybe_frame = async {
                match active_conn.as_mut() {
                    Some(conn) => conn.inbound_rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_frame {
                    Some(Ok(frame)) => {
                        if frame.codec != FrameCodec::JsonControl {
                            continue;
                        }
                        let raw: RawControlFrame = match serde_json::from_slice(&frame.payload) {
                            Ok(parsed) => parsed,
                            Err(err) => {
                                if let Some(conn) = active_conn.as_ref() {
                                    send_command_response(
                                        conn,
                                        None,
                                        false,
                                        Some("invalid_frame"),
                                        Some(format!("failed to decode control frame: {err}")),
                                        None,
                                    ).await;
                                }
                                continue;
                            }
                        };

                        if raw.kind == "callback_response" {
                            if let Ok(resp) = serde_json::from_value::<WorkerCallbackResponse>(raw.payload) {
                                callback_hub.resolve_response(resp);
                            }
                            continue;
                        }

                        match parse_worker_command(&raw) {
                            CommandParseResult::Unknown(unknown_kind) => {
                                // 未知コマンドは接続を切断せず `unsupported_capability` を応答する。
                                if let Some(conn) = active_conn.as_ref() {
                                    send_command_response(
                                        conn,
                                        raw.req_id,
                                        false,
                                        Some("unsupported_capability"),
                                        Some(format!("unsupported command: {unknown_kind}")),
                                        None,
                                    ).await;
                                }
                            }
                            CommandParseResult::InvalidPayload(err_msg) => {
                                if let Some(conn) = active_conn.as_ref() {
                                    send_command_response(
                                        conn,
                                        raw.req_id,
                                        false,
                                        Some("invalid_params"),
                                        Some(err_msg),
                                        None,
                                    ).await;
                                }
                            }
                            CommandParseResult::Command(cmd) => {
                                match *cmd {
                                    WorkerCommand::SyncSecrets { entries } => {
                                        let res = apply_secret_sync(&secret_store, entries);
                                        if let Some(conn) = active_conn.as_ref() {
                                            match res {
                                                Ok(()) => {
                                                    send_command_response(conn, raw.req_id, true, None, None, None).await;
                                                }
                                                Err(msg) => {
                                                    send_command_response(conn, raw.req_id, false, Some("secret_sync_failed"), Some(msg), None).await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::SyncWorkspaceRoots { workspace_roots: roots } => {
                                        {
                                            let mut guard = workspace_roots.write().await;
                                            *guard = roots;
                                        }
                                        if let Some(conn) = active_conn.as_ref() {
                                            send_command_response(conn, raw.req_id, true, None, None, None).await;
                                        }
                                    }
                                    WorkerCommand::StartSession {
                                        session_id,
                                        driver_id,
                                        target,
                                        resume_external_id,
                                        fork_session,
                                        model_override,
                                        reasoning_effort,
                                        harness_name,
                                        harness_role,
                                        provider_endpoint_overrides,
                                        disabled_providers,
                                        driver_override,
                                        workspace_roots: roots,
                                        builtin_mcp_tools,
                                    } => {
                                        {
                                            let mut guard = workspace_roots.write().await;
                                            for (k, v) in roots {
                                                guard.insert(k, v);
                                            }
                                        }

                                        let permission_mode = raw
                                            .payload
                                            .get("permission_mode")
                                            .cloned()
                                            .and_then(|v| serde_json::from_value::<PermissionMode>(v).ok())
                                            .unwrap_or_default();

                                        let spec = SessionStartSpec {
                                            session_id: session_id.clone(),
                                            driver_id: driver_id.clone(),
                                            target,
                                            resume_external_id,
                                            fork_session,
                                            model_override,
                                            reasoning_effort,
                                            harness_name,
                                            harness_role,
                                            permission_mode,
                                        };
                                        let (tx, rx) = mpsc::channel(DRIVER_EVENT_CHANNEL_CAPACITY);

                                        let start_res: Result<Arc<dyn LiveSession>, DriverError> =
                                            if driver_id == BUILTIN_HARNESS_DRIVER_ID
                                                && !drivers.contains_key(BUILTIN_HARNESS_DRIVER_ID)
                                            {
                                                let providers = load_builtin_providers();
                                                let mut transport = GenaiTransport::new(
                                                    providers.clone(),
                                                    Arc::clone(&secret_store) as Arc<dyn SecretStore>,
                                                );
                                                for (pid, ep) in provider_endpoint_overrides {
                                                    transport = transport.with_endpoint_override(pid, ep);
                                                }
                                                for pid in disabled_providers {
                                                    transport.set_provider_disabled(&pid, true);
                                                }
                                                let hub_for_factory = callback_hub.clone();
                                                let harness = Arc::new(
                                                    NexumHarnessDriver::new(
                                                        config.data_dir.clone(),
                                                        Arc::clone(&secret_store) as Arc<dyn SecretStore>,
                                                        providers,
                                                        Arc::new(transport),
                                                    )
                                                    .with_compaction_recorder(Arc::new(WorkerCompactionRecorder {
                                                        extra_event_tx: extra_event_tx.clone(),
                                                    }))
                                                    .with_workspace_root_resolver(Arc::new(WorkerWorkspaceRootResolver {
                                                        roots: Arc::clone(&workspace_roots),
                                                    }))
                                                    .with_builtin_mcp_bridge(Arc::new(WorkerBuiltinMcpBridge {
                                                        hub: callback_hub.clone(),
                                                        tools: builtin_mcp_tools,
                                                    }))
                                                    .with_remote_exec_port(Arc::new(WorkerRemoteExecPort {
                                                        hub: callback_hub.clone(),
                                                    }))
                                                    .with_subagent_spawner_factory(Arc::new(move |parent_id| {
                                                        Arc::new(WorkerSubagentSpawner {
                                                            parent_session_id: parent_id,
                                                            hub: hub_for_factory.clone(),
                                                        })
                                                    })),
                                                );
                                                let started = harness.start_session(spec, tx).await;
                                                if started.is_ok() {
                                                    active_harness = Some(harness);
                                                }
                                                started
                                            } else if let Some(driver) = drivers.get(&driver_id) {
                                                if let Some(ov) = driver_override {
                                                    if let Some(acp) = acp_drivers.get(&driver_id) {
                                                        acp.apply_runtime_override(ov);
                                                    } else if let Some(claude) =
                                                        claude_drivers.get(&driver_id)
                                                    {
                                                        claude.apply_runtime_override(ov);
                                                    } else if let Some(codex) =
                                                        codex_drivers.get(&driver_id)
                                                    {
                                                        codex.apply_runtime_override(ov);
                                                    }
                                                }
                                                driver.start_session(spec, tx).await
                                            } else {
                                                Err(DriverError::Unavailable(format!(
                                                    "unknown driver_id: {driver_id}"
                                                )))
                                            };

                                        match start_res {
                                            Ok(live) => {
                                                let external_id = live.external_session_id();
                                                let tracked = live.tracked_pids();
                                                live_session = Some(live);
                                                driver_event_rx = Some(rx);
                                                active_session_id = Some(session_id.clone());
                                                session_terminated = false;
                                                lingering_deadline = None;
                                                {
                                                    let mut snap = session_snapshot_shared
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    snap.session_id = Some(session_id);
                                                    snap.external_session_id = external_id.clone();
                                                    snap.tracked_pids = tracked.clone();
                                                    snap.session_terminated = false;
                                                }
                                                if !tracked.is_empty() {
                                                    last_tracked_pids = tracked.clone();
                                                    let _ = extra_event_tx
                                                        .try_send(WorkerSessionEvent::TrackedPidsUpdated { pids: tracked });
                                                }
                                                if let Some(conn) = active_conn.as_ref() {
                                                    send_command_response(
                                                        conn,
                                                        raw.req_id,
                                                        true,
                                                        None,
                                                        None,
                                                        Some(json!({ "external_session_id": external_id })),
                                                    ).await;
                                                }
                                            }
                                            Err(err) => {
                                                if let Some(conn) = active_conn.as_ref() {
                                                    let code = error_code_str(err.error_code());
                                                    send_command_response(
                                                        conn,
                                                        raw.req_id,
                                                        false,
                                                        Some(&code),
                                                        Some(err.to_string()),
                                                        None,
                                                    ).await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::SendTurn { input } => {
                                        let res = match live_session.as_ref() {
                                            Some(live) => send_turn_to_session(live, input).await,
                                            None => Err(DriverError::InvalidState(
                                                "session not started".to_owned(),
                                            )),
                                        };
                                        if let Some(conn) = active_conn.as_ref() {
                                            match res {
                                                Ok(()) => {
                                                    send_command_response(conn, raw.req_id, true, None, None, None).await;
                                                }
                                                Err(err) => {
                                                    let code = error_code_str(err.error_code());
                                                    send_command_response(conn, raw.req_id, false, Some(&code), Some(err.to_string()), None).await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::SteerTurn { input } => {
                                        let res = match live_session.as_ref() {
                                            Some(live) => live.steer_turn(input).await,
                                            None => Err(DriverError::InvalidState(
                                                "session not started".to_owned(),
                                            )),
                                        };
                                        if let Some(conn) = active_conn.as_ref() {
                                            match res {
                                                Ok(()) => {
                                                    send_command_response(conn, raw.req_id, true, None, None, None).await;
                                                }
                                                Err(err) => {
                                                    let code = match &err {
                                                        DriverError::Unsupported(_) => {
                                                            "unsupported_capability".to_owned()
                                                        }
                                                        _ => error_code_str(err.error_code()),
                                                    };
                                                    send_command_response(conn, raw.req_id, false, Some(&code), Some(err.to_string()), None).await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::CancelTurn => {
                                        let res = match live_session.as_ref() {
                                            Some(live) => live.cancel_turn().await,
                                            None => Err(DriverError::InvalidState("session not started".to_owned())),
                                        };
                                        if let Some(conn) = active_conn.as_ref() {
                                            match res {
                                                Ok(()) => {
                                                    send_command_response(conn, raw.req_id, true, None, None, None).await;
                                                }
                                                Err(err) => {
                                                    let code = error_code_str(err.error_code());
                                                    send_command_response(conn, raw.req_id, false, Some(&code), Some(err.to_string()), None).await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::ResolveAttention { attention_id, decision } => {
                                        let res = match live_session.as_ref() {
                                            Some(live) => live.resolve_attention(&attention_id, decision).await,
                                            None => Err(DriverError::InvalidState("session not started".to_owned())),
                                        };
                                        if let Some(conn) = active_conn.as_ref() {
                                            match res {
                                                Ok(()) => {
                                                    send_command_response(conn, raw.req_id, true, None, None, None).await;
                                                }
                                                Err(err) => {
                                                    let code = error_code_str(err.error_code());
                                                    send_command_response(conn, raw.req_id, false, Some(&code), Some(err.to_string()), None).await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::ManualCompact { custom_instructions } => {
                                        match (active_harness.as_ref(), active_session_id.as_deref()) {
                                            (Some(harness), Some(sid)) => {
                                                let harness = Arc::clone(harness);
                                                let sid = sid.to_owned();
                                                let seq = ring_buffer.latest_seq();
                                                let req_id = raw.req_id;
                                                let resp_tx = compact_resp_tx.clone();
                                                tokio::spawn(async move {
                                                    let res = harness
                                                        .manual_compact(
                                                            &sid,
                                                            custom_instructions.as_deref(),
                                                            seq,
                                                        )
                                                        .await;
                                                    let _ = resp_tx.send((req_id, res)).await;
                                                });
                                            }
                                            _ => {
                                                if let Some(conn) = active_conn.as_ref() {
                                                    let code = error_code_str(ErrorCode::Conflict);
                                                    send_command_response(
                                                        conn,
                                                        raw.req_id,
                                                        false,
                                                        Some(&code),
                                                        Some(
                                                            "manual_compact is only available for active built-in harness sessions"
                                                                .to_owned(),
                                                        ),
                                                        None,
                                                    )
                                                    .await;
                                                }
                                            }
                                        }
                                    }
                                    WorkerCommand::Ack { up_to_worker_seq } => {
                                        ring_buffer.ack(up_to_worker_seq);
                                        if session_terminated && !ring_buffer.has_unacked() {
                                            break;
                                        }
                                    }
                                    WorkerCommand::PrepareDetach => {
                                        pending_replay.clear();
                                        if let Some(conn) = active_conn.take() {
                                            send_command_response(&conn, raw.req_id, true, None, None, None).await;
                                            callback_hub.set_detached();
                                            conn.close_gracefully().await;
                                        }
                                        if session_terminated
                                            && ring_buffer.has_unacked()
                                            && lingering_deadline.is_none()
                                        {
                                            lingering_deadline =
                                                Some(Instant::now() + config.lingering_ttl);
                                        }
                                    }
                                    WorkerCommand::RetireIdle | WorkerCommand::Shutdown => {
                                        pending_replay.clear();
                                        if let Some(live) = live_session.take() {
                                            let _ = live.shutdown().await;
                                        }
                                        if let Some(conn) = active_conn.take() {
                                            send_command_response(&conn, raw.req_id, true, None, None, None).await;
                                            callback_hub.set_detached();
                                            conn.close_gracefully().await;
                                        }
                                        break;
                                    }
                                    WorkerCommand::StartPty { .. } | WorkerCommand::ResizePty { .. } => {
                                        if let Some(conn) = active_conn.as_ref() {
                                            send_command_response(
                                                conn,
                                                raw.req_id,
                                                false,
                                                Some("unsupported_capability"),
                                                Some("PTY commands are not supported by SessionHost".to_owned()),
                                                None,
                                            ).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    other => {
                        if let Some(Err(err)) = other {
                            tracing::warn!(
                                worker_id = %config.worker_id,
                                error = %err,
                                "session worker IPC reader error; closing active connection"
                            );
                        }
                        // デーモン切断: 内部ドライバー・実行中ターン・承認待ちは一切停止しない。
                        pending_replay.clear();
                        if let Some(conn) = active_conn.take() {
                            callback_hub.set_detached();
                            conn.close();
                        }
                        if session_terminated
                            && ring_buffer.has_unacked()
                            && lingering_deadline.is_none()
                        {
                            lingering_deadline = Some(Instant::now() + config.lingering_ttl);
                        }
                    }
                }
            }

            Some((req_id, compact_res)) = compact_resp_rx.recv() => {
                match compact_res {
                    Ok(record) => {
                        if let Some(ref rec) = record {
                            let _ = extra_event_tx.try_send(
                                WorkerSessionEvent::CompactionRecorded {
                                    record: rec.clone(),
                                },
                            );
                        }
                        if let Some(conn) = active_conn.as_ref() {
                            send_command_response(
                                conn,
                                req_id,
                                true,
                                None,
                                None,
                                Some(json!({ "record": record })),
                            )
                            .await;
                        }
                    }
                    Err(err) => {
                        if let Some(conn) = active_conn.as_ref() {
                            let code = error_code_str(err.error_code());
                            send_command_response(
                                conn,
                                req_id,
                                false,
                                Some(&code),
                                Some(err.to_string()),
                                None,
                            )
                            .await;
                        }
                    }
                }
            }

            maybe_ev = async {
                match driver_event_rx.as_mut() {
                    Some(rx) if can_receive_events => rx.recv().await,
                    _ => std::future::pending().await,
                }
            } => {
                match maybe_ev {
                    Some(norm_ev) => {
                        let is_turn_finished = matches!(norm_ev, NormalizedAgentEvent::TurnFinished { .. });
                        let seq_ev = ring_buffer.push(WorkerSessionEvent::Normalized { event: norm_ev });
                        latest_seq_shared.store(seq_ev.worker_seq, std::sync::atomic::Ordering::Release);
                        if active_conn.is_some() {
                            pending_replay.push_back(seq_ev);
                        }
                        if is_turn_finished && active_conn.is_none() && ring_buffer.has_unacked() && lingering_deadline.is_none() {
                            lingering_deadline = Some(Instant::now() + config.lingering_ttl);
                        }
                    }
                    None => {
                        driver_event_rx = None;
                        session_terminated = true;
                        {
                            let mut snap = session_snapshot_shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            snap.session_terminated = true;
                            snap.tracked_pids.clear();
                        }
                        let seq_ev = ring_buffer.push(WorkerSessionEvent::SessionTerminated {
                            reason: "driver event stream closed".to_owned(),
                        });
                        latest_seq_shared.store(seq_ev.worker_seq, std::sync::atomic::Ordering::Release);
                        if active_conn.is_some() {
                            pending_replay.push_back(seq_ev);
                        }
                        if ring_buffer.has_unacked() {
                            lingering_deadline = Some(Instant::now() + config.lingering_ttl);
                        } else {
                            break;
                        }
                    }
                }
            }

            Some(extra_ev) = extra_event_rx.recv(), if can_receive_events => {
                let seq_ev = ring_buffer.push(extra_ev);
                latest_seq_shared.store(seq_ev.worker_seq, std::sync::atomic::Ordering::Release);
                if active_conn.is_some() {
                    pending_replay.push_back(seq_ev);
                }
            }

            _ = pid_poll.tick() => {
                if let Some(live) = live_session.as_ref() {
                    let current = live.tracked_pids();
                    if current != last_tracked_pids {
                        last_tracked_pids = current.clone();
                        {
                            let mut snap = session_snapshot_shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            snap.tracked_pids = current.clone();
                        }
                        let _ = extra_event_tx.try_send(WorkerSessionEvent::TrackedPidsUpdated {
                            pids: current,
                        });
                    }
                }
            }

            _ = async {
                match lingering_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                // 孤児保護 TTL 超過: クリーン終了する。
                if session_terminated || (active_conn.is_none() && ring_buffer.has_unacked()) {
                    if let Some(live) = live_session.take() {
                        let _ = live.shutdown().await;
                    }
                    break;
                }
                lingering_deadline = None;
            }
        }
    }

    accept_task.abort();
    if let Some(conn) = active_conn.take() {
        callback_hub.set_detached();
        conn.close();
    }
    Ok(())
}

async fn send_turn_to_session(
    live: &Arc<dyn LiveSession>,
    input: DriverTurnInput,
) -> Result<(), DriverError> {
    live.send_turn(input).await
}

fn error_code_str(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "internal_error".to_owned())
}

async fn send_command_response(
    conn: &ActiveConnection,
    req_id: Option<u64>,
    ok: bool,
    error_code: Option<&str>,
    message: Option<String>,
    payload: Option<Value>,
) {
    let resp = CommandResponse {
        req_id,
        ok,
        error_code: error_code.map(str::to_owned),
        message,
        payload,
    };
    let frame = RawControlFrame {
        req_id,
        kind: "command_response".to_owned(),
        payload: serde_json::to_value(resp).unwrap_or(Value::Null),
    };
    let _ = conn.send_json(&frame).await;
}

fn apply_secret_sync(
    store: &InMemorySecretStore,
    entries: Vec<SecretSyncEntry>,
) -> Result<(), String> {
    for entry in entries {
        if entry.secret_value.is_empty() {
            let _ = store
                .delete_provider_key(&entry.provider_id)
                .map_err(|err| err.to_string())?;
        } else {
            store
                .set_provider_key(&entry.provider_id, SecretString::new(entry.secret_value))
                .map_err(|err| err.to_string())?;
        }
    }
    Ok(())
}

pub(crate) enum CommandParseResult {
    Command(Box<WorkerCommand>),
    Unknown(String),
    InvalidPayload(String),
}

pub(crate) fn parse_worker_command(frame: &RawControlFrame) -> CommandParseResult {
    const KNOWN_COMMANDS: &[&str] = &[
        "sync_secrets",
        "start_session",
        "send_turn",
        "steer_turn",
        "cancel_turn",
        "resolve_attention",
        "manual_compact",
        "sync_workspace_roots",
        "start_pty",
        "resize_pty",
        "ack",
        "prepare_detach",
        "retire_idle",
        "shutdown",
    ];

    if !KNOWN_COMMANDS.contains(&frame.kind.as_str()) {
        return CommandParseResult::Unknown(frame.kind.clone());
    }

    let mut obj = match &frame.payload {
        Value::Object(map) => map.clone(),
        Value::Null => serde_json::Map::new(),
        other => {
            let value_type = match other {
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Null => "null",
                Value::Object(_) => "object",
            };
            return CommandParseResult::InvalidPayload(format!(
                "command payload must be JSON object or null, got {value_type}"
            ));
        }
    };
    obj.insert("command".to_owned(), Value::String(frame.kind.clone()));
    match serde_json::from_value::<WorkerCommand>(Value::Object(obj)) {
        Ok(cmd) => CommandParseResult::Command(Box::new(cmd)),
        Err(err) => CommandParseResult::InvalidPayload(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn callback_hubはデタッチ中に待機し再アタッチ後の応答で復帰する() {
        let hub = CallbackHub::new(Duration::from_secs(3));

        // 閉じた古い送信チャネルが残っていてもビジーループせず再アタッチを待機できることを確認する。
        let (stale_tx, stale_rx) = mpsc::channel::<IpcFrame>(4);
        drop(stale_rx);
        hub.set_attached(stale_tx);

        let hub_for_invoke = hub.clone();
        let invoke_task = tokio::spawn(async move {
            hub_for_invoke
                .invoke(WorkerCallbackRequest::CallBuiltinMcp {
                    callback_id: "cb_reattach_1".to_owned(),
                    tool_name: "nexum_db_query".to_owned(),
                    arguments: json!({ "sql": "SELECT 1" }),
                })
                .await
        });

        // デタッチ中はまだ完了しないことを確認してから新チャネルで再アタッチする。
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!invoke_task.is_finished());

        let (live_tx, mut live_rx) = mpsc::channel::<IpcFrame>(8);
        hub.set_attached(live_tx);

        let frame = tokio::time::timeout(Duration::from_secs(2), live_rx.recv())
            .await
            .expect("callback frame timeout")
            .expect("callback frame");
        assert_eq!(frame.codec, FrameCodec::JsonControl);
        let raw: RawControlFrame =
            serde_json::from_slice(&frame.payload).expect("decode raw frame");
        assert_eq!(raw.kind, "callback_request");
        let req: WorkerCallbackRequest =
            serde_json::from_value(raw.payload).expect("decode callback_request");
        match req {
            WorkerCallbackRequest::CallBuiltinMcp {
                callback_id,
                tool_name,
                ..
            } => {
                assert_eq!(callback_id, "cb_reattach_1");
                assert_eq!(tool_name, "nexum_db_query");
            }
            other => panic!("unexpected callback request: {other:?}"),
        }

        hub.resolve_response(WorkerCallbackResponse {
            callback_id: "cb_reattach_1".to_owned(),
            ok: true,
            payload: Some(json!({ "rows": 1 })),
            error: None,
        });

        let resp = tokio::time::timeout(Duration::from_secs(2), invoke_task)
            .await
            .expect("invoke join timeout")
            .expect("invoke join")
            .expect("callback ok");
        assert!(resp.ok);
        assert_eq!(resp.payload, Some(json!({ "rows": 1 })));
    }

    #[test]
    fn parse_worker_commandは不正ペイロードエラーに生json値を露出しない() {
        let frame = RawControlFrame {
            req_id: Some(9),
            kind: "sync_secrets".to_owned(),
            payload: Value::String("sk-live-canary-do-not-leak".to_owned()),
        };
        match parse_worker_command(&frame) {
            CommandParseResult::InvalidPayload(msg) => {
                assert!(msg.contains("string"));
                assert!(!msg.contains("sk-live-canary-do-not-leak"));
            }
            _ => panic!("expected InvalidPayload"),
        }
    }
}
