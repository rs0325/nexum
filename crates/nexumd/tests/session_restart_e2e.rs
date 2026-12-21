//! `session.restart` 個別ランタイム再起動 E2E テスト:
//! 1. Idle セッション再起動（ワーカー置換・`external_session_id` 保全・`TurnFinished` 非発行）
//! 2. 実行中ターン再起動（旧ランタイム終了確認後に新起動・`TurnFinished(Cancelled)` 厳密 1 回かつ `Idle` より先行・
//!    ブロッキング Attention 失効と `reply_as_turn` / 非ブロッキング `AgentTask` 保持・SSH リース解放）
//! 3. `Stopped` / `Error` からの `Idle` 復帰（失敗時の `external_session_id` 保全含む）
//! 4. `import:*` / `system` / アクティブ `workflow_run_id` / 利用不可ドライバー拒否
//! 5. 非ネイティブ再開ドライバーの自己ハンドオーバー予約と次ターン注入
//! 6. Peer Group RPC ルーティング許可（ピアスコープ `session_id` の転送試行）

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use nexum_contracts::{
    AttentionCreateTaskParams, AttentionKind, AttentionListParams, AttentionListResult,
    AttentionStatus, DaemonEvent, DriverAvailability, DriverCapabilities, DriverTurnInput,
    ErrorCode, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, LeaseAcquireResult,
    LeaseListResult, LeaseState, NormalizedAgentEvent, RemoteTargetRecord, SessionCreateParams,
    SessionEventsParams, SessionEventsResult, SessionListParams, SessionListResult,
    SessionRestartParams, SessionRestartResult, SessionSendTurnParams, SessionSendTurnResult,
    SessionStatus, SessionStopParams, SessionStopResult, SessionSummary, TurnStopReason,
    WorkflowRunDetail, WorkflowRunStatus, WorkspaceCreateParams, WorkspaceRecord, WsServerEnvelope,
    rpc_methods,
};
use nexum_core::driver::{
    AgentDriver, AuthLayer, BoxFuture, DriverError, LiveSession, SessionStartSpec,
};
use nexum_core::id::unix_time_ms;
use nexum_storage::SqliteStorage;
use nexumd::{ServerConfig, start_daemon_with_drivers};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexumd-restart-e2e-{}-{}-{seq}",
            std::process::id(),
            label
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn server_config(data_dir: PathBuf) -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    }
}

fn new_session_params(workspace_id: &str, driver_id: &str, title: &str) -> SessionCreateParams {
    SessionCreateParams {
        workspace_id: Some(workspace_id.to_owned()),
        driver_id: driver_id.to_owned(),
        title: Some(title.to_owned()),
        working_dir: None,
        worktree_path: None,
        resume_external_id: None,
        fork_session: None,
        model_override: None,
        reasoning_effort: None,
        project_id: None,
        parent_session_id: None,
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
        permission_mode: None,
    }
}

async fn rpc_raw(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> JsonRpcResponse {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params,
    };
    let payload = serde_json::to_string(&req).expect("serialize rpc request");
    let mut stream = TcpStream::connect(addr).await.expect("connect rpc");
    let http_req = format!(
        "POST /api/rpc HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    stream
        .write_all(http_req.as_bytes())
        .await
        .expect("write rpc");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read rpc");
    let text = String::from_utf8(raw).expect("utf8 rpc response");
    let (head, body) = text.split_once("\r\n\r\n").expect("http separator");
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "expected HTTP 200 for RPC {method}, got: {head}\nbody: {body}"
    );
    serde_json::from_str(body).expect("parse JsonRpcResponse")
}

async fn rpc_ok<P: Serialize, R: DeserializeOwned>(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<P>,
) -> R {
    let params_val = params.map(|p| serde_json::to_value(p).expect("serialize params"));
    let resp = rpc_raw(addr, token, method, params_val).await;
    assert!(
        resp.error.is_none(),
        "expected RPC {method} ok, got error: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("missing rpc result")).expect("parse rpc result")
}

async fn rpc_err<P: Serialize>(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<P>,
) -> ErrorCode {
    let params_val = params.map(|p| serde_json::to_value(p).expect("serialize params"));
    let resp = rpc_raw(addr, token, method, params_val).await;
    resp.error
        .unwrap_or_else(|| panic!("expected RPC {method} error, got ok: {:?}", resp.result))
        .code
}

async fn connect_ws(
    addr: SocketAddr,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = format!("ws://{addr}/ws");
    let mut req = url.into_client_request().expect("build ws request");
    req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).expect("auth header"),
    );
    let (mut ws, _) = connect_async(req).await.expect("connect ws");
    let first = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("connected timeout")
        .expect("ws frame")
        .expect("ws ok");
    assert!(matches!(first, WsMessage::Text(_)));
    ws
}

/// 再起動テスト用のプログラマブルドライバー。
#[derive(Clone)]
struct RestartTestDriver {
    driver_id: String,
    supports_native_resume: bool,
    available: Arc<AtomicBool>,
    fail_next_start: Arc<AtomicBool>,
    hold_turn_until_shutdown: Arc<AtomicBool>,
    emit_blocking_attention_on_turn: Arc<AtomicBool>,
    shutdown_delay_ms: Arc<AtomicU64>,
    start_entered_notify: Arc<Notify>,
    start_release_notify: Arc<Notify>,
    hold_start_until_released: Arc<AtomicBool>,
    bind_external_id: Option<String>,
    start_count: Arc<AtomicUsize>,
    shutdown_count: Arc<AtomicUsize>,
    lifecycle_log: Arc<StdMutex<Vec<String>>>,
    received_resume_ids: Arc<StdMutex<Vec<Option<String>>>>,
    received_prompts: Arc<StdMutex<Vec<String>>>,
    turn_started_notify: Arc<Notify>,
}

impl RestartTestDriver {
    fn new(driver_id: &str, supports_native_resume: bool, bind_external_id: Option<&str>) -> Self {
        Self {
            driver_id: driver_id.to_owned(),
            supports_native_resume,
            available: Arc::new(AtomicBool::new(true)),
            fail_next_start: Arc::new(AtomicBool::new(false)),
            hold_turn_until_shutdown: Arc::new(AtomicBool::new(false)),
            emit_blocking_attention_on_turn: Arc::new(AtomicBool::new(false)),
            shutdown_delay_ms: Arc::new(AtomicU64::new(0)),
            start_entered_notify: Arc::new(Notify::new()),
            start_release_notify: Arc::new(Notify::new()),
            hold_start_until_released: Arc::new(AtomicBool::new(false)),
            bind_external_id: bind_external_id.map(str::to_owned),
            start_count: Arc::new(AtomicUsize::new(0)),
            shutdown_count: Arc::new(AtomicUsize::new(0)),
            lifecycle_log: Arc::new(StdMutex::new(Vec::new())),
            received_resume_ids: Arc::new(StdMutex::new(Vec::new())),
            received_prompts: Arc::new(StdMutex::new(Vec::new())),
            turn_started_notify: Arc::new(Notify::new()),
        }
    }
}

struct RestartTestLiveSession {
    instance_id: usize,
    driver: RestartTestDriver,
    external_id: Option<String>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    shutdown_done: Arc<AtomicBool>,
}

impl AgentDriver for RestartTestDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        &self.driver_id
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: self.supports_native_resume,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            supports_mid_turn_steer: false,
            auth_layer: AuthLayer::Mock,
        }
    }

    fn check_availability<'a>(&'a self) -> BoxFuture<'a, DriverAvailability> {
        let available = self.available.load(Ordering::Acquire);
        Box::pin(async move {
            DriverAvailability {
                available,
                resolved_command: available.then(|| "test-runtime".to_owned()),
                reason: (!available).then(|| "driver disabled for test".to_owned()),
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let driver = self.clone();
        Box::pin(async move {
            if driver.hold_start_until_released.load(Ordering::Acquire) {
                let release = driver.start_release_notify.notified();
                driver.start_entered_notify.notify_waiters();
                release.await;
            }
            if driver.fail_next_start.swap(false, Ordering::AcqRel) {
                return Err(DriverError::ProcessFailed(
                    "simulated MCP startup failure".to_owned(),
                ));
            }
            let instance_id = driver.start_count.fetch_add(1, Ordering::AcqRel) + 1;
            driver
                .received_resume_ids
                .lock()
                .unwrap()
                .push(spec.resume_external_id.clone());
            driver
                .lifecycle_log
                .lock()
                .unwrap()
                .push(format!("start:{instance_id}"));

            let effective_external_id = spec
                .resume_external_id
                .clone()
                .or_else(|| driver.bind_external_id.clone());

            if spec.resume_external_id.is_none()
                && let Some(ext_id) = driver.bind_external_id.clone()
            {
                let _ = event_tx
                    .send(NormalizedAgentEvent::ExternalSessionBound {
                        external_session_id: ext_id,
                    })
                    .await;
            }

            Ok(Arc::new(RestartTestLiveSession {
                instance_id,
                driver,
                external_id: effective_external_id,
                event_tx,
                shutdown_done: Arc::new(AtomicBool::new(false)),
            }) as Arc<dyn LiveSession>)
        })
    }
}

impl LiveSession for RestartTestLiveSession {
    fn external_session_id(&self) -> Option<String> {
        self.external_id.clone()
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let driver = self.driver.clone();
        let tx = self.event_tx.clone();
        Box::pin(async move {
            driver
                .received_prompts
                .lock()
                .unwrap()
                .push(input.prompt.clone());
            let _ = tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: input.turn_id.clone(),
                })
                .await;

            if driver
                .emit_blocking_attention_on_turn
                .load(Ordering::Acquire)
            {
                let _ = tx
                    .send(NormalizedAgentEvent::AttentionRequired {
                        turn_id: input.turn_id.clone(),
                        attention_id: format!("att-tool-{}", input.turn_id),
                        reason: "Approve shell command".to_owned(),
                        kind: Some(AttentionKind::ToolApproval),
                        title: Some("Approve shell command".to_owned()),
                        description: Some("need approval".to_owned()),
                        payload_json: Some(json!({"tool": "shell"}).to_string()),
                        options: Vec::new(),
                    })
                    .await;
            }

            driver.turn_started_notify.notify_waiters();

            if driver.hold_turn_until_shutdown.load(Ordering::Acquire) {
                return Ok(());
            }

            let _ = tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: input.turn_id.clone(),
                    delta: "ok".to_owned(),
                })
                .await;
            let _ = tx
                .send(NormalizedAgentEvent::TurnFinished {
                    turn_id: input.turn_id,
                    stop_reason: TurnStopReason::Completed,
                })
                .await;
            Ok(())
        })
    }

    fn cancel_turn<'a>(&'a self) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, Result<(), DriverError>> {
        let driver = self.driver.clone();
        let instance_id = self.instance_id;
        let done = Arc::clone(&self.shutdown_done);
        Box::pin(async move {
            if !done.swap(true, Ordering::AcqRel) {
                let delay = driver.shutdown_delay_ms.load(Ordering::Acquire);
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                driver.shutdown_count.fetch_add(1, Ordering::AcqRel);
                driver
                    .lifecycle_log
                    .lock()
                    .unwrap()
                    .push(format!("shutdown:{instance_id}"));
            }
            Ok(())
        })
    }
}

async fn wait_for_session_status(
    addr: SocketAddr,
    token: &str,
    workspace_id: &str,
    session_id: &str,
    expected: SessionStatus,
) -> SessionSummary {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let listed: SessionListResult = rpc_ok(
            addr,
            token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(workspace_id.to_owned()),
                project_id: None,
                include_completed: Some(true),
            }),
        )
        .await;
        if let Some(found) = listed
            .sessions
            .into_iter()
            .find(|s| s.session_id == session_id)
            && found.status == expected
        {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for session {session_id} status {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn idle再起動はワーカー置換とexternal_session_id保全を行いturn_finishedを発行しない() {
    let temp = TempDirGuard::new("idle");
    let data_dir = temp.path.join("data");
    let ws_dir = temp.path.join("repo");
    fs::create_dir_all(&ws_dir).unwrap();

    let driver = RestartTestDriver::new("native-mock", true, Some("ext-thread-42"));
    let daemon = start_daemon_with_drivers(
        server_config(data_dir),
        vec![Arc::new(driver.clone()) as Arc<dyn AgentDriver>],
    )
    .await
    .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(new_session_params(
            &ws.workspace_id,
            "native-mock",
            "Idle Restart",
        )),
    )
    .await;

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "hello".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let idle_before = wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;
    assert_eq!(
        idle_before.external_session_id.as_deref(),
        Some("ext-thread-42")
    );

    let events_before: SessionEventsResult = rpc_ok(
        addr,
        &token,
        "session.events",
        Some(SessionEventsParams {
            session_id: session.session_id.clone(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(100),
        }),
    )
    .await;
    let finished_before = events_before
        .events
        .iter()
        .filter(|e| matches!(e.event, NormalizedAgentEvent::TurnFinished { .. }))
        .count();
    assert_eq!(finished_before, 1);

    let restarted: SessionRestartResult = rpc_ok(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert!(restarted.restarted_runtime);
    assert_eq!(restarted.session.status, SessionStatus::Idle);
    assert_eq!(
        restarted.session.external_session_id.as_deref(),
        Some("ext-thread-42")
    );
    assert_eq!(driver.start_count.load(Ordering::Acquire), 2);
    assert_eq!(driver.shutdown_count.load(Ordering::Acquire), 1);

    assert_eq!(
        *driver.lifecycle_log.lock().unwrap(),
        vec!["start:1", "shutdown:1", "start:2"]
    );
    assert_eq!(
        *driver.received_resume_ids.lock().unwrap(),
        vec![None, Some("ext-thread-42".to_owned())]
    );

    let events_after: SessionEventsResult = rpc_ok(
        addr,
        &token,
        "session.events",
        Some(SessionEventsParams {
            session_id: session.session_id.clone(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(100),
        }),
    )
    .await;
    let finished_after = events_after
        .events
        .iter()
        .filter(|e| matches!(e.event, NormalizedAgentEvent::TurnFinished { .. }))
        .count();
    assert_eq!(finished_after, 1);

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "second turn".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;
    let prompts = driver.received_prompts.lock().unwrap().clone();
    assert_eq!(prompts.last().map(String::as_str), Some("second turn"));

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn 実行中ターン再起動は停止順序とcancelled先行とattention保持とリース解放を守る() {
    let temp = TempDirGuard::new("running");
    let data_dir = temp.path.join("data");
    let ws_dir = temp.path.join("repo");
    fs::create_dir_all(&ws_dir).unwrap();

    let driver = RestartTestDriver::new("running-mock", true, Some("ext-running-1"));
    driver
        .hold_turn_until_shutdown
        .store(true, Ordering::Release);
    driver
        .emit_blocking_attention_on_turn
        .store(true, Ordering::Release);
    driver.shutdown_delay_ms.store(80, Ordering::Release);

    let daemon = start_daemon_with_drivers(
        server_config(data_dir.clone()),
        vec![Arc::new(driver.clone()) as Arc<dyn AgentDriver>],
    )
    .await
    .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-run".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(new_session_params(
            &ws.workspace_id,
            "running-mock",
            "Running Restart",
        )),
    )
    .await;

    // 1. 非ブロッキング AgentTask を事前登録（保持対象）
    let _: Value = rpc_ok(
        addr,
        &token,
        "attention.create_task",
        Some(AttentionCreateTaskParams {
            session_id: session.session_id.clone(),
            turn_id: None,
            title: "non-blocking task".to_owned(),
            description: Some("must stay pending".to_owned()),
            options: None,
        }),
    )
    .await;

    // 2. SSH リモートターゲット作成 & リース取得（再起動時の自動解放対象）
    let target: RemoteTargetRecord = rpc_ok(
        addr,
        &token,
        rpc_methods::REMOTE_TARGET_CREATE,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "name": "test-ssh",
            "transport": "direct_ssh",
            "host": "127.0.0.1",
            "port": 2222,
            "default_os_user": "deploy",
            "auth": { "kind": "ssh_agent" },
            "host_key_policy": {
                "kind": "pinned_sha256",
                "fingerprint": "SHA256:testfingerprint0000000000000000000000000000000"
            }
        })),
    )
    .await;
    let lease_res: LeaseAcquireResult = rpc_ok(
        addr,
        &token,
        rpc_methods::LEASE_ACQUIRE,
        Some(json!({
            "target_id": target.target_id,
            "workspace_id": ws.workspace_id,
            "session_id": session.session_id,
            "holder_label": "Running Restart",
            "conflict_policy": "auto_queue"
        })),
    )
    .await;
    assert_eq!(lease_res.lease.state, LeaseState::Active);

    // 3. 実行中ターンを開始し、ブロッキング Attention 起票を待つ
    let notified = driver.turn_started_notify.notified();
    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "long running".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), notified)
        .await
        .expect("turn started");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let list: AttentionListResult = rpc_ok(
            addr,
            &token,
            "attention.list",
            Some(AttentionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                session_id: Some(session.session_id.clone()),
                status: Some(AttentionStatus::Pending),
                limit: Some(20),
            }),
        )
        .await;
        if list
            .items
            .iter()
            .any(|i| i.kind == AttentionKind::ToolApproval)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "blocking attention did not appear"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // ターン開始後の未回答 reply_as_turn 質問を登録（restart でも保持されるべき対象）
    let storage = SqliteStorage::open(&data_dir.join("state.db"))
        .await
        .expect("open storage");
    let reply_as_turn_item = nexum_contracts::AttentionItem {
        attention_id: "att_reply_as_turn_keep".to_owned(),
        workspace_id: ws.workspace_id.clone(),
        session_id: session.session_id.clone(),
        turn_id: None,
        kind: AttentionKind::ClarificationQuestion,
        status: AttentionStatus::Pending,
        title: "reply as turn question".to_owned(),
        description: None,
        payload_json: Some(json!({"reply_as_turn": true}).to_string()),
        options: Vec::new(),
        blocked_downstream_count: 0,
        resolution_summary: None,
        created_at_ms: unix_time_ms(),
        resolved_at_ms: None,
    };
    storage
        .create_attention_item(&reply_as_turn_item)
        .await
        .expect("insert reply_as_turn attention");

    // WS 購読開始（TurnFinished(Cancelled) → SessionUpdated(Idle) の発行順を観測）
    let mut ws_stream = connect_ws(addr, &token).await;

    let restarted: SessionRestartResult = rpc_ok(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert!(restarted.restarted_runtime);
    assert_eq!(restarted.session.status, SessionStatus::Idle);

    assert_eq!(
        *driver.lifecycle_log.lock().unwrap(),
        vec!["start:1", "shutdown:1", "start:2"]
    );

    let mut saw_cancelled_at: Option<usize> = None;
    let mut saw_idle_at: Option<usize> = None;
    let mut idx = 0usize;
    let collect_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < collect_deadline && (saw_cancelled_at.is_none() || saw_idle_at.is_none())
    {
        if let Ok(Some(Ok(WsMessage::Text(txt)))) =
            tokio::time::timeout(Duration::from_millis(500), ws_stream.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&txt)
        {
            match env.event {
                DaemonEvent::AgentEvent {
                    session_id: sid,
                    event:
                        NormalizedAgentEvent::TurnFinished {
                            stop_reason: TurnStopReason::Cancelled,
                            ..
                        },
                } if sid == session.session_id => {
                    saw_cancelled_at.get_or_insert(idx);
                }
                DaemonEvent::SessionUpdated { session: s }
                    if s.session_id == session.session_id && s.status == SessionStatus::Idle =>
                {
                    saw_idle_at.get_or_insert(idx);
                }
                _ => {}
            }
            idx += 1;
        }
    }
    let cancelled_pos = saw_cancelled_at.expect("must observe TurnFinished(Cancelled) on WS");
    let idle_pos = saw_idle_at.expect("must observe SessionUpdated(Idle) on WS");
    assert!(
        cancelled_pos < idle_pos,
        "TurnFinished(Cancelled) ({cancelled_pos}) must precede SessionUpdated(Idle) ({idle_pos})"
    );

    let events_res: SessionEventsResult = rpc_ok(
        addr,
        &token,
        "session.events",
        Some(SessionEventsParams {
            session_id: session.session_id.clone(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(100),
        }),
    )
    .await;
    let cancelled_count = events_res
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                NormalizedAgentEvent::TurnFinished {
                    stop_reason: TurnStopReason::Cancelled,
                    ..
                }
            )
        })
        .count();
    assert_eq!(cancelled_count, 1);

    let all_attentions: AttentionListResult = rpc_ok(
        addr,
        &token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: None,
            limit: Some(50),
        }),
    )
    .await;
    let tool_approval = all_attentions
        .items
        .iter()
        .find(|i| i.kind == AttentionKind::ToolApproval)
        .expect("tool approval attention");
    assert_eq!(tool_approval.status, AttentionStatus::Expired);

    let kept_reply = all_attentions
        .items
        .iter()
        .find(|i| i.attention_id == "att_reply_as_turn_keep")
        .expect("reply_as_turn attention");
    assert_eq!(kept_reply.status, AttentionStatus::Pending);

    let kept_task = all_attentions
        .items
        .iter()
        .find(|i| i.kind == AttentionKind::AgentTask)
        .expect("non-blocking agent_task");
    assert_eq!(kept_task.status, AttentionStatus::Pending);

    let leases: LeaseListResult = rpc_ok(
        addr,
        &token,
        rpc_methods::LEASE_LIST,
        Some(json!({
            "target_id": target.target_id,
            "session_id": session.session_id,
            "include_ended": false
        })),
    )
    .await;
    assert!(
        leases.leases.is_empty(),
        "SSH lease must be released on restart"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn stoppedとerror状態からのidle復帰および起動失敗時のexternal_session_id保全() {
    let temp = TempDirGuard::new("stopped-error");
    let data_dir = temp.path.join("data");
    let ws_dir = temp.path.join("repo");
    fs::create_dir_all(&ws_dir).unwrap();

    let driver = RestartTestDriver::new("recover-mock", true, Some("ext-keep-99"));
    let daemon = start_daemon_with_drivers(
        server_config(data_dir),
        vec![Arc::new(driver.clone()) as Arc<dyn AgentDriver>],
    )
    .await
    .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-rec".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(new_session_params(
            &ws.workspace_id,
            "recover-mock",
            "Recover",
        )),
    )
    .await;

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "init".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    // 1. Stopped 状態から restart で Idle 復帰
    let stopped: SessionStopResult = rpc_ok(
        addr,
        &token,
        "session.stop",
        Some(SessionStopParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert!(stopped.stopped);
    wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Stopped,
    )
    .await;

    let from_stopped: SessionRestartResult = rpc_ok(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(from_stopped.session.status, SessionStatus::Idle);
    assert_eq!(
        from_stopped.session.external_session_id.as_deref(),
        Some("ext-keep-99")
    );

    // 2. 再起動時の start_session 失敗で Error になり、external_session_id は壊れない
    driver.fail_next_start.store(true, Ordering::Release);
    let err_code = rpc_err(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(err_code, ErrorCode::InternalError);

    let errored = wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Error,
    )
    .await;
    assert_eq!(errored.external_session_id.as_deref(), Some("ext-keep-99"));
    assert!(errored.last_error.is_some());

    // 3. Error 状態から再起動すると Idle に復帰し last_error がクリアされる
    let from_error: SessionRestartResult = rpc_ok(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(from_error.session.status, SessionStatus::Idle);
    assert!(from_error.session.last_error.is_none());
    assert_eq!(
        from_error.session.external_session_id.as_deref(),
        Some("ext-keep-99")
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn 非ネイティブ再開ドライバーの再起動は次ターンへ自己ハンドオーバーを注入する() {
    let temp = TempDirGuard::new("handover");
    let data_dir = temp.path.join("data");
    let ws_dir = temp.path.join("repo");
    fs::create_dir_all(&ws_dir).unwrap();

    let driver = RestartTestDriver::new("non-native-mock", false, None);
    let daemon = start_daemon_with_drivers(
        server_config(data_dir),
        vec![Arc::new(driver.clone()) as Arc<dyn AgentDriver>],
    )
    .await
    .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-ho".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(new_session_params(
            &ws.workspace_id,
            "non-native-mock",
            "Handover",
        )),
    )
    .await;

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "remember secret phrase alpha-77".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    let _: SessionRestartResult = rpc_ok(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "continue task".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    let prompts = driver.received_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].contains("remember secret phrase alpha-77")
            && prompts[1].ends_with("continue task"),
        "expected self-handover context prepended, got: {}",
        prompts[1]
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn importとworkflow_runと利用不可ドライバーの拒否およびpeer_rpc転送許可() {
    let temp = TempDirGuard::new("rejections");
    let data_dir = temp.path.join("data");
    let ws_dir = temp.path.join("repo");
    fs::create_dir_all(&ws_dir).unwrap();

    let driver = RestartTestDriver::new("check-mock", true, None);
    let daemon = start_daemon_with_drivers(
        server_config(data_dir.clone()),
        vec![Arc::new(driver.clone()) as Arc<dyn AgentDriver>],
    )
    .await
    .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-rej".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let storage = SqliteStorage::open(&data_dir.join("state.db"))
        .await
        .expect("open storage");
    let now = unix_time_ms();

    // 1. import:* セッションは InvalidParams
    let import_session = SessionSummary {
        session_id: "ses_import_readonly".to_owned(),
        workspace_id: ws.workspace_id.clone(),
        project_id: None,
        driver_id: "import:claude".to_owned(),
        title: "Imported".to_owned(),
        status: SessionStatus::Idle,
        target: nexum_contracts::ExecutionTarget::Local {
            working_dir: ws_dir.to_string_lossy().into_owned(),
        },
        worktree_path: None,
        external_session_id: None,
        model_override: None,
        reasoning_effort: None,
        harness_name: None,
        harness_role: None,
        parent_session_id: None,
        workflow_run_id: None,
        workflow_stage_id: None,
        permission_mode: None,
        last_error: None,
        completed_at_ms: None,
        sort_order: 0,
        project_sort_order: 0,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
        created_at_ms: now,
        updated_at_ms: now,
    };
    storage
        .create_session(&import_session, &import_session.target, None, None)
        .await
        .expect("create import session");
    let err = rpc_err(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: import_session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(err, ErrorCode::InvalidParams);

    // 2. アクティブな workflow_run_id 所属セッションは Conflict
    storage
        .create_workflow_run_with_stages(
            &WorkflowRunDetail {
                workflow_run_id: "wfr_active_1".to_owned(),
                workspace_id: ws.workspace_id.clone(),
                harness_name: "default".to_owned(),
                workflow_id: "wf_1".to_owned(),
                display_name: "Active WF".to_owned(),
                goal_prompt: "goal".to_owned(),
                status: WorkflowRunStatus::Running,
                last_error: None,
                created_at_ms: now,
                updated_at_ms: now,
                finished_at_ms: None,
                stages: Vec::new(),
            },
            "{}",
        )
        .await
        .expect("create active workflow run");
    let wf_session = SessionSummary {
        session_id: "ses_wf_active".to_owned(),
        workspace_id: ws.workspace_id.clone(),
        project_id: None,
        driver_id: "check-mock".to_owned(),
        title: "WF Stage".to_owned(),
        status: SessionStatus::Idle,
        target: nexum_contracts::ExecutionTarget::Local {
            working_dir: ws_dir.to_string_lossy().into_owned(),
        },
        worktree_path: None,
        external_session_id: None,
        model_override: None,
        reasoning_effort: None,
        harness_name: None,
        harness_role: None,
        parent_session_id: None,
        workflow_run_id: Some("wfr_active_1".to_owned()),
        workflow_stage_id: None,
        permission_mode: None,
        last_error: None,
        completed_at_ms: None,
        sort_order: 1,
        project_sort_order: 0,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
        created_at_ms: now,
        updated_at_ms: now,
    };
    storage
        .create_session(&wf_session, &wf_session.target, None, None)
        .await
        .expect("create wf session");
    let err = rpc_err(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: wf_session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(err, ErrorCode::Conflict);

    // 3. 利用不可ドライバーは DriverUnavailable
    driver.available.store(false, Ordering::Release);
    let normal_session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(new_session_params(
            &ws.workspace_id,
            "check-mock",
            "Unavailable",
        )),
    )
    .await;
    let err = rpc_err(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: normal_session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(err, ErrorCode::DriverUnavailable);

    // 4. Peer Group RPC ルーティング許可: peer::pc2::sess-1 は NotFound ではなく PeerUnavailable で転送経路に乗る
    let err = rpc_err(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: "peer::pc2::sess-1".to_owned(),
        }),
    )
    .await;
    assert_eq!(err, ErrorCode::PeerUnavailable);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn コールドスタート待機中の拒否対象セッションへのrestartは起動を中断しない() {
    let temp = TempDirGuard::new("coldstart-reject");
    let data_dir = temp.path.join("data");
    let ws_dir = temp.path.join("repo");
    fs::create_dir_all(&ws_dir).unwrap();

    let driver = RestartTestDriver::new("coldstart-mock", true, None);
    driver
        .hold_start_until_released
        .store(true, Ordering::Release);
    let daemon = start_daemon_with_drivers(
        server_config(data_dir.clone()),
        vec![Arc::new(driver.clone()) as Arc<dyn AgentDriver>],
    )
    .await
    .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-cs".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let storage = SqliteStorage::open(&data_dir.join("state.db"))
        .await
        .expect("open storage");
    let now = unix_time_ms();
    storage
        .create_workflow_run_with_stages(
            &WorkflowRunDetail {
                workflow_run_id: "wfr_coldstart_1".to_owned(),
                workspace_id: ws.workspace_id.clone(),
                harness_name: "default".to_owned(),
                workflow_id: "wf_cs".to_owned(),
                display_name: "Coldstart WF".to_owned(),
                goal_prompt: "goal".to_owned(),
                status: WorkflowRunStatus::Running,
                last_error: None,
                created_at_ms: now,
                updated_at_ms: now,
                finished_at_ms: None,
                stages: Vec::new(),
            },
            "{}",
        )
        .await
        .expect("create workflow run");

    let wf_session = SessionSummary {
        session_id: "ses_wf_coldstart".to_owned(),
        workspace_id: ws.workspace_id.clone(),
        project_id: None,
        driver_id: "coldstart-mock".to_owned(),
        title: "WF Coldstart".to_owned(),
        status: SessionStatus::Idle,
        target: nexum_contracts::ExecutionTarget::Local {
            working_dir: ws_dir.to_string_lossy().into_owned(),
        },
        worktree_path: None,
        external_session_id: None,
        model_override: None,
        reasoning_effort: None,
        harness_name: None,
        harness_role: None,
        parent_session_id: None,
        workflow_run_id: Some("wfr_coldstart_1".to_owned()),
        workflow_stage_id: None,
        permission_mode: None,
        last_error: None,
        completed_at_ms: None,
        sort_order: 0,
        project_sort_order: 0,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
        created_at_ms: now,
        updated_at_ms: now,
    };
    storage
        .create_session(&wf_session, &wf_session.target, None, None)
        .await
        .expect("create wf session");

    // バックグラウンドで send_turn を開始し、start_session 待機状態に入るのを待つ
    let entered = driver.start_entered_notify.notified();
    let send_token = token.clone();
    let send_session_id = wf_session.session_id.clone();
    let send_task = tokio::spawn(async move {
        rpc_ok::<SessionSendTurnParams, SessionSendTurnResult>(
            addr,
            &send_token,
            "session.send_turn",
            Some(SessionSendTurnParams {
                session_id: send_session_id,
                prompt: "workflow turn".to_owned(),
                attachments: None,
                reasoning_effort: None,
            }),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("driver start_session entered");

    // コールドスタート待機中にアクティブ workflow_run 所属セッションへ restart を送ると Conflict で拒否される
    let err = rpc_err(
        addr,
        &token,
        rpc_methods::SESSION_RESTART,
        Some(SessionRestartParams {
            session_id: wf_session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(err, ErrorCode::Conflict);

    // 進行中だったコールドスタートを解放すると、キャンセルされず正常にターンが完了する
    driver
        .hold_start_until_released
        .store(false, Ordering::Release);
    driver.start_release_notify.notify_waiters();
    let send_res = tokio::time::timeout(Duration::from_secs(5), send_task)
        .await
        .expect("send_turn finished")
        .expect("send_task join");
    assert!(!send_res.turn_id.is_empty());

    wait_for_session_status(
        addr,
        &token,
        &ws.workspace_id,
        &wf_session.session_id,
        SessionStatus::Idle,
    )
    .await;
    assert_eq!(driver.start_count.load(Ordering::Acquire), 1);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}
