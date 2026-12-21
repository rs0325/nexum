//! `nexumd` 側ワーカークライアント (`WorkerClient`)。
//!
//! シャドウランタイム経由のデタッチワーカー起動、既存ワーカーへの再アタッチ、
//! HMAC-SHA256 相互認証、コマンド送受信、PTY バイナリストリーム、および
//! 双方向コールバックディスパッチを提供する。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use nexum_contracts::{
    AttentionDecision, DriverTurnInput, ExecutionTarget, SessionCompactionRecord,
};
use nexum_core::brand::manifest_version;
use nexum_harness::ports::ToolDefinition;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use crate::WorkerError;
use crate::metadata::{
    WorkerToken, ensure_private_dir, read_worker_metadata, read_worker_token,
    remove_worker_dir_safely, workers_root_dir, write_worker_init, write_worker_token,
};
use crate::protocol::{
    CommandResponse, FrameCodec, PtyAttachSnapshot, RawControlFrame, SecretSyncEntry,
    SessionAttachSnapshot, WorkerCallbackRequest, WorkerCallbackResponse, WorkerCommand,
    WorkerInitConfig, WorkerKind, WorkerMetadata, WorkerOwner, WorkerSequencedEvent,
};
use crate::runtime_bin::ShadowRuntimeManager;
use crate::spawner::spawn_detached_worker;
use crate::transport::{IpcFrame, IpcStream, decode_pty_chunk, perform_client_handshake};

const WORKER_READY_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
const MANUAL_COMPACT_TIMEOUT: Duration = Duration::from_secs(60);
const CLIENT_OUTBOUND_CAPACITY: usize = 256;

/// ワーカーからの双方向コールバック（内蔵ハーネスの DB MCP / サブエージェント / リモート実行）を処理するフック。
#[async_trait]
pub trait WorkerCallbackHandler: Send + Sync {
    async fn handle_callback(&self, request: WorkerCallbackRequest) -> WorkerCallbackResponse;
}

/// 既定の無操作コールバックハンドラ（未設定時に明示エラーを返却）。
#[derive(Debug, Default)]
pub struct NoopCallbackHandler;

#[async_trait]
impl WorkerCallbackHandler for NoopCallbackHandler {
    async fn handle_callback(&self, request: WorkerCallbackRequest) -> WorkerCallbackResponse {
        let callback_id = match request {
            WorkerCallbackRequest::CallBuiltinMcp { callback_id, .. }
            | WorkerCallbackRequest::SpawnSubagent { callback_id, .. }
            | WorkerCallbackRequest::ExecRemoteTarget { callback_id, .. } => callback_id,
        };
        WorkerCallbackResponse {
            callback_id,
            ok: false,
            payload: None,
            error: Some("no daemon callback handler registered".to_owned()),
        }
    }
}

/// `WorkerClient` がデーモン側へ配信する受信イベント。
#[derive(Debug, Clone)]
pub enum WorkerClientEvent {
    SessionEvent(WorkerSequencedEvent),
    PtyChunk {
        pty_seq: u64,
        data: Bytes,
    },
    PtyExited {
        worker_seq: u64,
        exit_code: Option<i32>,
    },
    Disconnected,
}

/// 接続・再アタッチ完了時に返却されるメタデータおよびネゴシエーション情報。
#[derive(Debug, Clone)]
pub struct WorkerAttachInfo {
    pub metadata: WorkerMetadata,
    pub selected_version: u32,
    pub capabilities: BTreeSet<String>,
    pub latest_worker_seq: u64,
    pub replay_from_seq: u64,
    pub owner_snapshot: Option<Value>,
}

impl WorkerAttachInfo {
    /// Session ワーカー接続時に `owner_snapshot` から `SessionAttachSnapshot` を復元する。
    pub fn session_snapshot(&self) -> Option<SessionAttachSnapshot> {
        self.owner_snapshot
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// PTY ワーカー接続時に `owner_snapshot` から `PtyAttachSnapshot` を復元する。
    pub fn pty_snapshot(&self) -> Option<PtyAttachSnapshot> {
        self.owner_snapshot
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }
}

/// `WorkerClient::start_session` の入力パラメータ。
#[derive(Debug, Clone)]
pub struct StartSessionParams {
    pub session_id: String,
    pub driver_id: String,
    pub target: ExecutionTarget,
    pub resume_external_id: Option<String>,
    pub fork_session: bool,
    pub model_override: Option<String>,
    pub reasoning_effort: Option<String>,
    pub harness_name: Option<String>,
    pub harness_role: Option<String>,
    pub provider_endpoint_overrides: BTreeMap<String, String>,
    pub workspace_roots: BTreeMap<String, String>,
    pub builtin_mcp_tools: Vec<ToolDefinition>,
}

/// `WorkerClient::start_pty` の入力パラメータ。
#[derive(Debug, Clone)]
pub struct StartPtyParams {
    pub pty_id: String,
    pub workspace_id: String,
    pub shell: Option<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<CommandResponse>>>>;

/// 認証済みワーカー IPC クライアント。
pub struct WorkerClient {
    worker_id: String,
    worker_pid: u32,
    worker_dir: Option<PathBuf>,
    outbound_tx: mpsc::Sender<IpcFrame>,
    next_req_id: AtomicU64,
    pending: PendingMap,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    writer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl WorkerClient {
    /// シャドウランタイム経由で新規 Session ワーカーをデタッチ起動し、認証接続する。
    pub async fn spawn_session_worker(
        data_dir: &Path,
        runtime_manager: &ShadowRuntimeManager,
        session_id: impl Into<String>,
        driver_id: impl Into<String>,
        callback_handler: Option<Arc<dyn WorkerCallbackHandler>>,
    ) -> Result<
        (
            Self,
            WorkerAttachInfo,
            mpsc::UnboundedReceiver<WorkerClientEvent>,
        ),
        WorkerError,
    > {
        Self::spawn_session_worker_cancellable(
            data_dir,
            runtime_manager,
            session_id,
            driver_id,
            callback_handler,
            std::future::pending(),
        )
        .await
    }

    /// キャンセル Future 付きで新規 Session ワーカーをデタッチ起動し、認証接続する。
    ///
    /// キャンセルされた場合は自分が起動した子プロセスと `<worker_dir>` のみを確実に終了・清掃して
    /// エラーを返す（同一セッションの他ワーカーへは干渉しない）。
    pub async fn spawn_session_worker_cancellable<F>(
        data_dir: &Path,
        runtime_manager: &ShadowRuntimeManager,
        session_id: impl Into<String>,
        driver_id: impl Into<String>,
        callback_handler: Option<Arc<dyn WorkerCallbackHandler>>,
        cancel: F,
    ) -> Result<
        (
            Self,
            WorkerAttachInfo,
            mpsc::UnboundedReceiver<WorkerClientEvent>,
        ),
        WorkerError,
    >
    where
        F: std::future::Future<Output = ()>,
    {
        let owner = WorkerOwner {
            kind: WorkerKind::Session,
            id: session_id.into(),
            driver_id: Some(driver_id.into()),
        };
        Self::spawn_worker_internal_cancellable(
            data_dir,
            runtime_manager,
            owner,
            callback_handler,
            cancel,
        )
        .await
    }

    /// シャドウランタイム経由で新規 PTY ワーカーをデタッチ起動し、認証接続する。
    pub async fn spawn_pty_worker(
        data_dir: &Path,
        runtime_manager: &ShadowRuntimeManager,
        pty_id: impl Into<String>,
        callback_handler: Option<Arc<dyn WorkerCallbackHandler>>,
    ) -> Result<
        (
            Self,
            WorkerAttachInfo,
            mpsc::UnboundedReceiver<WorkerClientEvent>,
        ),
        WorkerError,
    > {
        let owner = WorkerOwner {
            kind: WorkerKind::Pty,
            id: pty_id.into(),
            driver_id: None,
        };
        Self::spawn_worker_internal_cancellable(
            data_dir,
            runtime_manager,
            owner,
            callback_handler,
            std::future::pending(),
        )
        .await
    }

    async fn spawn_worker_internal_cancellable<F>(
        data_dir: &Path,
        runtime_manager: &ShadowRuntimeManager,
        owner: WorkerOwner,
        callback_handler: Option<Arc<dyn WorkerCallbackHandler>>,
        cancel: F,
    ) -> Result<
        (
            Self,
            WorkerAttachInfo,
            mpsc::UnboundedReceiver<WorkerClientEvent>,
        ),
        WorkerError,
    >
    where
        F: std::future::Future<Output = ()>,
    {
        tokio::pin!(cancel);

        let staged = tokio::select! {
            biased;
            _ = &mut cancel => {
                return Err(WorkerError::Protocol("worker startup cancelled".to_owned()));
            }
            res = runtime_manager.ensure_staged() => res?,
        };
        let worker_id = format!("wrk_{}", Uuid::new_v4());
        let worker_dir = workers_root_dir(data_dir).join(&worker_id);
        ensure_private_dir(&worker_dir)?;

        let token = WorkerToken::generate()?;
        if let Err(err) = write_worker_token(&worker_dir, &token) {
            remove_worker_dir_safely(&worker_dir);
            return Err(err);
        }

        let init = WorkerInitConfig {
            worker_id: worker_id.clone(),
            owner,
            runtime_key: staged.runtime_key.clone(),
            runtime_binary_path: staged.binary_path.clone(),
            daemon_version: manifest_version(),
        };
        if let Err(err) = write_worker_init(&worker_dir, &init) {
            remove_worker_dir_safely(&worker_dir);
            return Err(err);
        }

        let mut child = match spawn_detached_worker(&staged.binary_path, &worker_dir) {
            Ok(c) => c,
            Err(err) => {
                remove_worker_dir_safely(&worker_dir);
                return Err(err);
            }
        };

        let metadata = tokio::select! {
            biased;
            _ = &mut cancel => {
                child.kill_and_wait();
                remove_worker_dir_safely(&worker_dir);
                return Err(WorkerError::Protocol("worker startup cancelled".to_owned()));
            }
            res = wait_for_worker_metadata(&worker_dir, &mut child) => match res {
                Ok(meta) => meta,
                Err(err) => {
                    child.kill_and_wait();
                    remove_worker_dir_safely(&worker_dir);
                    return Err(err);
                }
            }
        };

        let (mut client, info, events) = tokio::select! {
            biased;
            _ = &mut cancel => {
                child.kill_and_wait();
                remove_worker_dir_safely(&worker_dir);
                return Err(WorkerError::Protocol("worker startup cancelled".to_owned()));
            }
            res = Self::connect_with_metadata(metadata, &token, 0, callback_handler) => match res {
                Ok(connected) => connected,
                Err(err) => {
                    child.kill_and_wait();
                    remove_worker_dir_safely(&worker_dir);
                    return Err(err);
                }
            }
        };

        // 起動および認証接続が完了したら child ハンドルを手放す（Rust Child は Drop 時に終了させない）。
        drop(child);
        client.worker_dir = Some(worker_dir);
        Ok((client, info, events))
    }

    /// 既存の `<worker_dir>` に稼働中のワーカーへ再アタッチする。
    pub async fn attach_existing_worker(
        worker_dir: &Path,
        last_acked_worker_seq: u64,
        callback_handler: Option<Arc<dyn WorkerCallbackHandler>>,
    ) -> Result<
        (
            Self,
            WorkerAttachInfo,
            mpsc::UnboundedReceiver<WorkerClientEvent>,
        ),
        WorkerError,
    > {
        let metadata = read_worker_metadata(worker_dir)?;
        let token = read_worker_token(worker_dir)?;
        let (mut client, info, events) =
            Self::connect_with_metadata(metadata, &token, last_acked_worker_seq, callback_handler)
                .await?;
        client.worker_dir = Some(worker_dir.to_path_buf());
        Ok((client, info, events))
    }

    /// メタデータとトークンを直接指定してワーカーへ認証接続する（統合テスト・直接接続向け）。
    pub async fn connect_with_metadata(
        metadata: WorkerMetadata,
        token: &WorkerToken,
        last_acked_worker_seq: u64,
        callback_handler: Option<Arc<dyn WorkerCallbackHandler>>,
    ) -> Result<
        (
            Self,
            WorkerAttachInfo,
            mpsc::UnboundedReceiver<WorkerClientEvent>,
        ),
        WorkerError,
    > {
        let mut stream = IpcStream::connect(&metadata.transport).await?;
        let hs = perform_client_handshake(
            &mut stream,
            token,
            &metadata.worker_id,
            last_acked_worker_seq,
        )
        .await?;

        let (mut read_half, mut write_half) = stream.into_split();
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<IpcFrame>(CLIENT_OUTBOUND_CAPACITY);
        let (event_tx, event_rx) = mpsc::unbounded_channel::<WorkerClientEvent>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let cb_handler = callback_handler.unwrap_or_else(|| Arc::new(NoopCallbackHandler));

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

        let pending_for_reader = Arc::clone(&pending);
        let outbound_for_reader = outbound_tx.clone();
        let reader_task = tokio::spawn(async move {
            while let Ok(Some(frame)) = read_half.read_frame().await {
                match frame.codec {
                    FrameCodec::BinaryPtyChunk => {
                        if let Ok((pty_seq, data)) = decode_pty_chunk(&frame.payload) {
                            let _ = event_tx.send(WorkerClientEvent::PtyChunk {
                                pty_seq,
                                data: Bytes::copy_from_slice(data),
                            });
                        }
                    }
                    FrameCodec::JsonControl => {
                        let Ok(raw) = serde_json::from_slice::<RawControlFrame>(&frame.payload)
                        else {
                            continue;
                        };
                        match raw.kind.as_str() {
                            "command_response" => {
                                if let Ok(resp) =
                                    serde_json::from_value::<CommandResponse>(raw.payload)
                                    && let Some(req_id) = resp.req_id
                                {
                                    let waiter = {
                                        let mut guard = pending_for_reader
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        guard.remove(&req_id)
                                    };
                                    if let Some(tx) = waiter {
                                        let _ = tx.send(resp);
                                    }
                                }
                            }
                            "session_event" => {
                                let Ok(ev) =
                                    serde_json::from_value::<WorkerSequencedEvent>(raw.payload)
                                else {
                                    // 後続の累積 ACK で未処理イベントを消さない。
                                    tracing::warn!(
                                        "session_event のデコードに失敗したため受信を終了します"
                                    );
                                    break;
                                };
                                let _ = event_tx.send(WorkerClientEvent::SessionEvent(ev));
                            }
                            "pty_exited" => {
                                let worker_seq = raw
                                    .payload
                                    .get("worker_seq")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(1);
                                let exit_code = raw
                                    .payload
                                    .get("exit_code")
                                    .and_then(Value::as_i64)
                                    .and_then(|v| i32::try_from(v).ok());
                                let _ = event_tx.send(WorkerClientEvent::PtyExited {
                                    worker_seq,
                                    exit_code,
                                });
                            }
                            "callback_request" => {
                                if let Ok(req) =
                                    serde_json::from_value::<WorkerCallbackRequest>(raw.payload)
                                {
                                    let handler = Arc::clone(&cb_handler);
                                    let tx = outbound_for_reader.clone();
                                    tokio::spawn(async move {
                                        let resp = handler.handle_callback(req).await;
                                        let reply = RawControlFrame {
                                            req_id: None,
                                            kind: "callback_response".to_owned(),
                                            payload: serde_json::to_value(resp)
                                                .unwrap_or(Value::Null),
                                        };
                                        if let Ok(payload) = serde_json::to_vec(&reply) {
                                            let _ = tx
                                                .send(IpcFrame {
                                                    codec: FrameCodec::JsonControl,
                                                    payload,
                                                })
                                                .await;
                                        }
                                    });
                                }
                            }
                            _ => {
                                // 将来バージョンの未知通知イベントは安全に無視する。
                            }
                        }
                    }
                    FrameCodec::BinaryPtyInput => {}
                }
            }

            // 切断時は待機中の全コマンド要求を解放する。
            {
                let mut guard = pending_for_reader.lock().unwrap_or_else(|e| e.into_inner());
                guard.clear();
            }
            let _ = event_tx.send(WorkerClientEvent::Disconnected);
        });

        let attach_info = WorkerAttachInfo {
            metadata: metadata.clone(),
            selected_version: hs.selected_version,
            capabilities: hs.capabilities,
            latest_worker_seq: hs.welcome.latest_worker_seq,
            replay_from_seq: hs.welcome.replay_from_seq,
            owner_snapshot: hs.welcome.owner_snapshot,
        };

        let client = Self {
            worker_id: metadata.worker_id,
            worker_pid: hs.worker_pid,
            worker_dir: None,
            outbound_tx,
            next_req_id: AtomicU64::new(1),
            pending,
            reader_task: Mutex::new(Some(reader_task)),
            writer_task: Mutex::new(Some(writer_task)),
        };

        Ok((client, attach_info, event_rx))
    }

    /// 接続先ワーカーの `worker_id` を返す。
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// 接続先ワーカープロセスの OS PID を返す。
    pub fn worker_pid(&self) -> u32 {
        self.worker_pid
    }

    /// 接続先ワーカーの `<worker_dir>` パスを返す（ディレクトリ経由接続時）。
    pub fn worker_dir(&self) -> Option<&Path> {
        self.worker_dir.as_deref()
    }

    /// 任意の生制御コマンドを送信して `CommandResponse` を受け取る（互換性・未知コマンドテスト向け）。
    pub async fn send_raw_command(
        &self,
        kind: &str,
        payload: Value,
    ) -> Result<CommandResponse, WorkerError> {
        self.send_raw_command_with_timeout(kind, payload, COMMAND_RESPONSE_TIMEOUT)
            .await
    }

    async fn send_raw_command_with_timeout(
        &self,
        kind: &str,
        payload: Value,
        resp_timeout: Duration,
    ) -> Result<CommandResponse, WorkerError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(req_id, tx);
        }

        let frame = RawControlFrame {
            req_id: Some(req_id),
            kind: kind.to_owned(),
            payload,
        };
        let bytes = serde_json::to_vec(&frame)
            .map_err(|err| WorkerError::Protocol(format!("failed to encode command: {err}")))?;
        if self
            .outbound_tx
            .send(IpcFrame {
                codec: FrameCodec::JsonControl,
                payload: bytes,
            })
            .await
            .is_err()
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&req_id);
            return Err(WorkerError::Protocol(
                "worker IPC channel closed".to_owned(),
            ));
        }

        match timeout(resp_timeout, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err(WorkerError::Protocol(
                "worker disconnected while awaiting command response".to_owned(),
            )),
            Err(_) => {
                let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&req_id);
                Err(WorkerError::Protocol(format!(
                    "worker command '{kind}' timed out"
                )))
            }
        }
    }

    async fn send_command(&self, cmd: WorkerCommand) -> Result<CommandResponse, WorkerError> {
        self.send_command_with_timeout(cmd, COMMAND_RESPONSE_TIMEOUT)
            .await
    }

    async fn send_command_with_timeout(
        &self,
        cmd: WorkerCommand,
        resp_timeout: Duration,
    ) -> Result<CommandResponse, WorkerError> {
        let mut obj = serde_json::to_value(cmd)
            .map_err(|err| WorkerError::Protocol(format!("failed to serialize command: {err}")))?;
        let Some(map) = obj.as_object_mut() else {
            return Err(WorkerError::Protocol(
                "WorkerCommand must serialize to JSON object".to_owned(),
            ));
        };
        let Some(kind) = map
            .remove("command")
            .and_then(|v| v.as_str().map(str::to_owned))
        else {
            return Err(WorkerError::Protocol(
                "WorkerCommand missing command tag".to_owned(),
            ));
        };
        self.send_raw_command_with_timeout(&kind, Value::Object(map.clone()), resp_timeout)
            .await
    }

    /// 内蔵ハーネス用プロバイダ API キーをワーカー内 `InMemorySecretStore` へインメモリ同期する。
    pub async fn sync_secrets(&self, entries: Vec<SecretSyncEntry>) -> Result<(), WorkerError> {
        let resp = self
            .send_command(WorkerCommand::SyncSecrets { entries })
            .await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// セッション ID → ワークスペースルート対応表を同期する。
    pub async fn sync_workspace_roots(
        &self,
        workspace_roots: BTreeMap<String, String>,
    ) -> Result<(), WorkerError> {
        let resp = self
            .send_command(WorkerCommand::SyncWorkspaceRoots { workspace_roots })
            .await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// Session ワーカー内でライブセッションを開始し、外部セッション ID（あれば）を返す。
    pub async fn start_session(
        &self,
        params: StartSessionParams,
    ) -> Result<Option<String>, WorkerError> {
        let resp = self
            .send_command(WorkerCommand::StartSession {
                session_id: params.session_id,
                driver_id: params.driver_id,
                target: params.target,
                resume_external_id: params.resume_external_id,
                fork_session: params.fork_session,
                model_override: params.model_override,
                reasoning_effort: params.reasoning_effort,
                harness_name: params.harness_name,
                harness_role: params.harness_role,
                provider_endpoint_overrides: params.provider_endpoint_overrides,
                disabled_providers: std::collections::BTreeSet::new(),
                driver_override: None,
                workspace_roots: params.workspace_roots,
                builtin_mcp_tools: params.builtin_mcp_tools,
            })
            .await?;
        let payload = ensure_ok_response(resp)?;
        let external_id = payload
            .as_ref()
            .and_then(|v| v.get("external_session_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(external_id)
    }

    /// 新規ターン入力を送信する。
    pub async fn send_turn(&self, input: DriverTurnInput) -> Result<(), WorkerError> {
        let resp = self.send_command(WorkerCommand::SendTurn { input }).await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// 実行中のターンへ途中入力を注入する。
    pub async fn steer_turn(&self, input: DriverTurnInput) -> Result<(), WorkerError> {
        let resp = self
            .send_command(WorkerCommand::SteerTurn { input })
            .await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// 現在実行中のターンを中断する。
    pub async fn cancel_turn(&self) -> Result<(), WorkerError> {
        let resp = self.send_command(WorkerCommand::CancelTurn).await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// 待機中の注意項目（`AttentionItem`）を解決する。
    pub async fn resolve_attention(
        &self,
        attention_id: impl Into<String>,
        decision: AttentionDecision,
    ) -> Result<(), WorkerError> {
        let resp = self
            .send_command(WorkerCommand::ResolveAttention {
                attention_id: attention_id.into(),
                decision,
            })
            .await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// 内蔵ハーネスセッションに対して手動コンテキスト圧縮を実行する。
    pub async fn manual_compact(
        &self,
        custom_instructions: Option<String>,
    ) -> Result<Option<SessionCompactionRecord>, WorkerError> {
        let resp = self
            .send_command_with_timeout(
                WorkerCommand::ManualCompact {
                    custom_instructions,
                },
                MANUAL_COMPACT_TIMEOUT,
            )
            .await?;
        let payload = ensure_ok_response(resp)?;
        let record = payload
            .as_ref()
            .and_then(|v| v.get("record"))
            .filter(|v| !v.is_null())
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|err| {
                WorkerError::Protocol(format!("invalid SessionCompactionRecord: {err}"))
            })?;
        Ok(record)
    }

    /// PTY ワーカー内でローカルシェルを起動する。
    pub async fn start_pty(
        &self,
        params: StartPtyParams,
    ) -> Result<PtyAttachSnapshot, WorkerError> {
        let resp = self
            .send_command(WorkerCommand::StartPty {
                pty_id: params.pty_id,
                workspace_id: params.workspace_id,
                shell: params.shell,
                cwd: params.cwd,
                cols: params.cols,
                rows: params.rows,
            })
            .await?;
        let payload = ensure_ok_response(resp)?.ok_or_else(|| {
            WorkerError::Protocol("start_pty response missing PtyAttachSnapshot".to_owned())
        })?;
        serde_json::from_value(payload)
            .map_err(|err| WorkerError::Protocol(format!("invalid PtyAttachSnapshot: {err}")))
    }

    /// PTY サイズを変更する。
    pub async fn resize_pty(&self, cols: u16, rows: u16) -> Result<(), WorkerError> {
        let resp = self
            .send_command(WorkerCommand::ResizePty { cols, rows })
            .await?;
        ensure_ok_response(resp)?;
        Ok(())
    }

    /// PTY へ生入力バイト列を送信する（`FrameCodec::BinaryPtyInput`）。
    pub async fn write_pty_input(&self, data: &[u8]) -> Result<(), WorkerError> {
        self.outbound_tx
            .send(IpcFrame {
                codec: FrameCodec::BinaryPtyInput,
                payload: data.to_vec(),
            })
            .await
            .map_err(|_| WorkerError::Protocol("worker IPC channel closed".to_owned()))
    }

    /// 永続化済み `worker_seq` をワーカーへ非同期 Ack 通知する。
    pub async fn ack(&self, up_to_worker_seq: u64) -> Result<(), WorkerError> {
        let frame = RawControlFrame {
            req_id: None,
            kind: "ack".to_owned(),
            payload: json!({ "up_to_worker_seq": up_to_worker_seq }),
        };
        let payload = serde_json::to_vec(&frame)
            .map_err(|err| WorkerError::Protocol(format!("failed to encode ack: {err}")))?;
        self.outbound_tx
            .send(IpcFrame {
                codec: FrameCodec::JsonControl,
                payload,
            })
            .await
            .map_err(|_| WorkerError::Protocol("worker IPC channel closed".to_owned()))
    }

    /// ワーカープロセスを生かしたまま IPC ソケットのみを安全切断する（`preserve_workers: true` 用）。
    pub async fn prepare_detach(&self) -> Result<(), WorkerError> {
        let resp = self.send_command(WorkerCommand::PrepareDetach).await?;
        ensure_ok_response(resp)?;
        self.close();
        Ok(())
    }

    /// アイドル中のワーカーをグレースフル回収する。
    pub async fn retire_idle(&self) -> Result<(), WorkerError> {
        let resp = self.send_command(WorkerCommand::RetireIdle).await?;
        ensure_ok_response(resp)?;
        self.close();
        Ok(())
    }

    /// ワーカーと内部セッション／PTY をクリーン終了する。
    pub async fn shutdown(&self) -> Result<(), WorkerError> {
        let resp = self.send_command(WorkerCommand::Shutdown).await?;
        ensure_ok_response(resp)?;
        self.close();
        Ok(())
    }

    /// クライアント側の送受信タスクのみを閉じる（ワーカー本体は終了させない）。
    pub fn close(&self) {
        if let Some(handle) = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        if let Some(handle) = self
            .writer_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for WorkerClient {
    fn drop(&mut self) {
        self.close();
    }
}

fn ensure_ok_response(resp: CommandResponse) -> Result<Option<Value>, WorkerError> {
    if resp.ok {
        Ok(resp.payload)
    } else {
        let code = resp.error_code.unwrap_or_else(|| "worker_error".to_owned());
        let message = resp.message.unwrap_or_else(|| "command failed".to_owned());
        Err(WorkerError::CommandFailed { code, message })
    }
}

async fn wait_for_worker_metadata(
    worker_dir: &Path,
    child: &mut crate::spawner::DetachedWorkerChild,
) -> Result<WorkerMetadata, WorkerError> {
    let deadline = Instant::now() + WORKER_READY_TIMEOUT;
    let mut poll_ms = 5u64;

    loop {
        if let Ok(meta) = read_worker_metadata(worker_dir) {
            return Ok(meta);
        }

        if let Some(status) = child.try_wait()? {
            return Err(WorkerError::Protocol(format!(
                "worker process exited before writing worker.json (status: {status})"
            )));
        }

        if Instant::now() >= deadline {
            return Err(WorkerError::Protocol(format!(
                "timed out waiting for worker.json in {}",
                worker_dir.display()
            )));
        }

        sleep(Duration::from_millis(poll_ms)).await;
        poll_ms = (poll_ms * 2).min(50);
    }
}
