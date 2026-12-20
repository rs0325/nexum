//! Issue #279 回帰テスト:
//! 1. 異常終了・`TurnFinished` 未送出停止時の `TurnFinished` 補完永続化と `active_turn_id` クリア
//! 2. コールドスタート待機中の `session_lock` 分離と `stop_session` / `cancel_turn` 即時中断
//! 3. ACP `ask_question` (`reply_as_turn: true`) のターン跨ぎ保持・Inbox 返信・チャット直接返信自動クローズ

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionListParams, AttentionListResult, AttentionOption,
    AttentionOptionTone, AttentionResolveParams, AttentionResolveResult, AttentionStatus,
    DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode, JSONRPC_VERSION,
    JsonRpcRequest, JsonRpcResponse, NormalizedAgentEvent, SessionCancelTurnParams,
    SessionCancelTurnResult, SessionCreateParams, SessionEventsParams, SessionEventsResult,
    SessionListParams, SessionListResult, SessionSendTurnParams, SessionSendTurnResult,
    SessionStatus, SessionStopParams, SessionStopResult, SessionSummary, TurnStopReason,
    WorkspaceCreateParams, WorkspaceRecord,
};
use nexum_core::driver::{
    AgentDriver, AuthLayer, BoxFuture, DriverError, LiveSession, SessionStartSpec,
};
use nexum_storage::SqliteStorage;
use nexumd::{ServerConfig, start_daemon_with_drivers};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexumd-issue279-{}-{}-{seq}",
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

fn test_driver_capabilities() -> DriverCapabilities {
    DriverCapabilities {
        supports_streaming: true,
        supports_native_resume: false,
        supports_fork_session: false,
        supports_cancel: true,
        supports_remote_target: false,
        auth_layer: AuthLayer::PlanCli,
        supports_mid_turn_steer: false,
    }
}

fn test_driver_availability() -> DriverAvailability {
    DriverAvailability {
        available: true,
        resolved_command: Some("test-driver".to_owned()),
        reason: None,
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

async fn create_ws_and_session(
    addr: SocketAddr,
    token: &str,
    ws_dir: &Path,
    driver_id: &str,
    title: &str,
) -> (WorkspaceRecord, SessionSummary) {
    let ws: WorkspaceRecord = rpc_ok(
        addr,
        token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some(format!("WS {title}")),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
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
        }),
    )
    .await;
    (ws, session)
}

async fn wait_session_status(
    addr: SocketAddr,
    token: &str,
    workspace_id: &str,
    session_id: &str,
    expected: SessionStatus,
) -> SessionSummary {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list: SessionListResult = rpc_ok(
            addr,
            token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(workspace_id.to_owned()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if let Some(s) = list
            .sessions
            .into_iter()
            .find(|s| s.session_id == session_id)
            && s.status == expected
        {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session {session_id} did not reach {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// =============================================================================
// 1. 異常終了・TurnFinished 未送出停止時の TurnFinished 補完と active_turn_id クリア
// =============================================================================

struct CrashWithoutTurnFinishedDriver;

struct CrashWithoutTurnFinishedLive {
    event_tx: tokio::sync::Mutex<Option<mpsc::Sender<NormalizedAgentEvent>>>,
}

impl LiveSession for CrashWithoutTurnFinishedLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let tx = self.event_tx.lock().await.take();
            if let Some(tx) = tx {
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id,
                        delta: "partial output before crash".to_owned(),
                    })
                    .await;
                // TurnFinished を送出せずチャネルをドロップしてクラッシュを再現
                drop(tx);
            }
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let _ = self.event_tx.lock().await.take();
            Ok(())
        })
    }
}

impl AgentDriver for CrashWithoutTurnFinishedDriver {
    fn driver_id(&self) -> &str {
        "crash-no-tf"
    }

    fn display_name(&self) -> &str {
        "Crash No TurnFinished Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async move {
            Ok(Arc::new(CrashWithoutTurnFinishedLive {
                event_tx: tokio::sync::Mutex::new(Some(event_tx)),
            }) as Arc<dyn LiveSession>)
        })
    }
}

struct SilentStopDriver;

struct SilentStopLive {
    event_tx: tokio::sync::Mutex<Option<mpsc::Sender<NormalizedAgentEvent>>>,
}

impl LiveSession for SilentStopLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if let Some(tx) = self.event_tx.lock().await.clone() {
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id,
                        delta: "still running".to_owned(),
                    })
                    .await;
            }
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            // TurnFinished を送出せずチャネルだけ閉じる
            let _ = self.event_tx.lock().await.take();
            Ok(())
        })
    }
}

impl AgentDriver for SilentStopDriver {
    fn driver_id(&self) -> &str {
        "silent-stop"
    }

    fn display_name(&self) -> &str {
        "Silent Stop Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async move {
            Ok(Arc::new(SilentStopLive {
                event_tx: tokio::sync::Mutex::new(Some(event_tx)),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn 異常終了とturn_finished未送出停止でturn_finishedが補完記録されactive_turn_idがクリアされる()
 {
    let tmp = TempDirGuard::new("turn-finished-guarantee");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let drivers: Vec<Arc<dyn AgentDriver>> = vec![
        Arc::new(CrashWithoutTurnFinishedDriver),
        Arc::new(SilentStopDriver),
    ];
    let daemon = start_daemon_with_drivers(server_config(data_dir.clone()), drivers)
        .await
        .expect("start daemon");

    // 1. クラッシュ時: TurnFinished(Error) が永続化され active_turn_id == None になる
    let (ws, crash_ses) = create_ws_and_session(
        daemon.addr,
        &daemon.token,
        &ws_dir,
        "crash-no-tf",
        "Crash Session",
    )
    .await;

    let turn1: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: crash_ses.session_id.clone(),
            prompt: "trigger crash".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &crash_ses.session_id,
        SessionStatus::Error,
    )
    .await;

    let events: SessionEventsResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.events",
        Some(SessionEventsParams {
            session_id: crash_ses.session_id.clone(),
            after_seq_id: Some(0),
            before_seq_id: None,
            tail_items: None,
            limit: Some(100),
        }),
    )
    .await;
    let tf_events: Vec<_> = events
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::TurnFinished {
                turn_id,
                stop_reason,
            } => Some((turn_id.clone(), *stop_reason)),
            _ => None,
        })
        .collect();
    assert_eq!(tf_events, vec![(turn1.turn_id, TurnStopReason::Error)]);

    // 2. TurnFinished 未送出ドライバへの session.stop: TurnFinished(Cancelled) が 1 回だけ補完記録される
    let stop_ses: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "silent-stop".to_owned(),
            title: Some("Silent Stop Session".to_owned()),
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
        }),
    )
    .await;

    let turn2: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: stop_ses.session_id.clone(),
            prompt: "start silent turn".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let stop_res: SessionStopResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.stop",
        Some(SessionStopParams {
            session_id: stop_ses.session_id.clone(),
        }),
    )
    .await;
    assert!(stop_res.stopped);

    let stop_events: SessionEventsResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.events",
        Some(SessionEventsParams {
            session_id: stop_ses.session_id.clone(),
            after_seq_id: Some(0),
            before_seq_id: None,
            tail_items: None,
            limit: Some(100),
        }),
    )
    .await;
    let stop_tf: Vec<_> = stop_events
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::TurnFinished {
                turn_id,
                stop_reason,
            } => Some((turn_id.clone(), *stop_reason)),
            _ => None,
        })
        .collect();
    assert_eq!(stop_tf, vec![(turn2.turn_id, TurnStopReason::Cancelled)]);

    // DB 上の active_turn_id が両方とも None であることを直接検証
    let storage = SqliteStorage::open(&data_dir.join("state.db"))
        .await
        .expect("open sqlite db");
    let (_, _, crash_active) = storage
        .get_session_worker_cursor(&crash_ses.session_id)
        .await
        .expect("cursor")
        .expect("session exists");
    assert_eq!(crash_active, None);
    let (_, _, stop_active) = storage
        .get_session_worker_cursor(&stop_ses.session_id)
        .await
        .expect("cursor")
        .expect("session exists");
    assert_eq!(stop_active, None);
    storage.close().await;

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// 2. コールドスタート待機中の即時キャンセル（stop_session / cancel_turn）
// =============================================================================

struct SlowStartDriver {
    start_delay: Duration,
    start_entered: Arc<Notify>,
    start_future_dropped: Arc<AtomicBool>,
}

struct DropFlagGuard(Arc<AtomicBool>);

impl Drop for DropFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct DummyLiveSession;

impl LiveSession for DummyLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, _input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for SlowStartDriver {
    fn driver_id(&self) -> &str {
        "slow-start"
    }

    fn display_name(&self) -> &str {
        "Slow Start Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        _event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let delay = self.start_delay;
        let entered = Arc::clone(&self.start_entered);
        let dropped = Arc::clone(&self.start_future_dropped);
        Box::pin(async move {
            let _guard = DropFlagGuard(dropped);
            entered.notify_waiters();
            tokio::time::sleep(delay).await;
            Ok(Arc::new(DummyLiveSession) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn コールドスタート待機中のstop_sessionとcancel_turnが500ms以内に即時中断する() {
    let tmp = TempDirGuard::new("slow-start-cancel");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let start_entered = Arc::new(Notify::new());
    let start_dropped = Arc::new(AtomicBool::new(false));
    let driver: Arc<dyn AgentDriver> = Arc::new(SlowStartDriver {
        start_delay: Duration::from_secs(5),
        start_entered: Arc::clone(&start_entered),
        start_future_dropped: Arc::clone(&start_dropped),
    });
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![driver])
        .await
        .expect("start daemon");

    let (ws, session) = create_ws_and_session(
        daemon.addr,
        &daemon.token,
        &ws_dir,
        "slow-start",
        "Slow Start Session",
    )
    .await;

    // 1. send_turn 起動開始を待ってから stop_session を呼ぶ
    let addr = daemon.addr;
    let token = daemon.token.clone();
    let sid = session.session_id.clone();
    let entered_wait = start_entered.notified();
    let send_task = tokio::spawn(async move {
        rpc_err(
            addr,
            &token,
            "session.send_turn",
            Some(SessionSendTurnParams {
                session_id: sid,
                prompt: "cold start".to_owned(),
                attachments: None,
                reasoning_effort: None,
            }),
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), entered_wait)
        .await
        .expect("start_session should enter");

    let stop_started = Instant::now();
    let stop_res: SessionStopResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.stop",
        Some(SessionStopParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    let stop_elapsed = stop_started.elapsed();
    assert!(stop_res.stopped);
    assert!(
        stop_elapsed < Duration::from_millis(500),
        "stop_session took too long during cold start: {stop_elapsed:?}"
    );

    let send_err = tokio::time::timeout(Duration::from_millis(500), send_task)
        .await
        .expect("send_turn should return immediately after stop")
        .expect("join send_task");
    assert_eq!(send_err, ErrorCode::Conflict);
    assert!(
        start_dropped.load(Ordering::SeqCst),
        "abandoned start_session future must be dropped"
    );

    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Stopped,
    )
    .await;

    // 2. cancel_turn でも 500ms 以内に即時中断できること
    start_dropped.store(false, Ordering::SeqCst);
    let addr2 = daemon.addr;
    let token2 = daemon.token.clone();
    let sid2 = session.session_id.clone();
    let entered_wait2 = start_entered.notified();
    let send_task2 = tokio::spawn(async move {
        rpc_err(
            addr2,
            &token2,
            "session.send_turn",
            Some(SessionSendTurnParams {
                session_id: sid2,
                prompt: "cold start 2".to_owned(),
                attachments: None,
                reasoning_effort: None,
            }),
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), entered_wait2)
        .await
        .expect("second start_session should enter");

    let cancel_started = Instant::now();
    let cancel_res: SessionCancelTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.cancel_turn",
        Some(SessionCancelTurnParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    let cancel_elapsed = cancel_started.elapsed();
    assert!(cancel_res.cancelled);
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "cancel_turn took too long during cold start: {cancel_elapsed:?}"
    );

    let send_err2 = tokio::time::timeout(Duration::from_millis(500), send_task2)
        .await
        .expect("send_turn should return immediately after cancel_turn")
        .expect("join send_task2");
    assert_eq!(send_err2, ErrorCode::Conflict);
    assert!(start_dropped.load(Ordering::SeqCst));

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// 3. ACP ask_question (reply_as_turn: true) の Inbox 返信・チャット直接返信連携
// =============================================================================

struct AskQuestionMockDriver {
    received_prompts: Arc<StdMutex<Vec<String>>>,
}

struct AskQuestionMockLive {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    received_prompts: Arc<StdMutex<Vec<String>>>,
    turn_counter: AtomicU64,
}

impl LiveSession for AskQuestionMockLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let prompts = Arc::clone(&self.received_prompts);
        let seq = self.turn_counter.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.prompt.clone());

            tokio::spawn(async move {
                if input.prompt.contains("ASK_NOW") {
                    let _ = tx
                        .send(NormalizedAgentEvent::AttentionRequired {
                            turn_id: input.turn_id.clone(),
                            attention_id: format!("acp-ask-call-{seq}"),
                            reason: "どちらを選びますか？".to_owned(),
                            kind: Some(AttentionKind::ClarificationQuestion),
                            title: Some("どちらを選びますか？".to_owned()),
                            description: None,
                            payload_json: Some(
                                serde_json::json!({
                                    "source": "acp_ask_question",
                                    "reply_as_turn": true,
                                    "tool_call_id": format!("call-{seq}"),
                                    "questions": [
                                        {
                                            "question": "どちらを選びますか？",
                                            "options": [
                                                { "label": "PostgreSQL", "description": null },
                                                { "label": "SQLite", "description": null }
                                            ],
                                            "is_multi_select": false
                                        }
                                    ]
                                })
                                .to_string(),
                            ),
                            options: vec![
                                AttentionOption {
                                    option_id: "opt_0".to_owned(),
                                    label: "PostgreSQL".to_owned(),
                                    description: None,
                                    tone: AttentionOptionTone::Neutral,
                                },
                                AttentionOption {
                                    option_id: "opt_1".to_owned(),
                                    label: "SQLite".to_owned(),
                                    description: None,
                                    tone: AttentionOptionTone::Neutral,
                                },
                            ],
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: input.turn_id,
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                } else if input.prompt.contains("HOLD_TURN") {
                    // 実行中（TurnFinished 未送出）のまま reply_as_turn Attention を起票する（Conflict 検証用）
                    let _ = tx
                        .send(NormalizedAgentEvent::AttentionRequired {
                            turn_id: input.turn_id.clone(),
                            attention_id: format!("acp-ask-hold-{seq}"),
                            reason: "実行中の質問".to_owned(),
                            kind: Some(AttentionKind::ClarificationQuestion),
                            title: Some("実行中の質問".to_owned()),
                            description: None,
                            payload_json: Some(
                                serde_json::json!({
                                    "source": "acp_ask_question",
                                    "reply_as_turn": true,
                                    "tool_call_id": format!("call-hold-{seq}"),
                                    "questions": [
                                        { "question": "実行中の質問", "options": ["はい"], "is_multi_select": false }
                                    ]
                                })
                                .to_string(),
                            ),
                            options: vec![AttentionOption {
                                option_id: "opt_0".to_owned(),
                                label: "はい".to_owned(),
                                description: None,
                                tone: AttentionOptionTone::Neutral,
                            }],
                        })
                        .await;
                } else {
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id.clone(),
                            delta: format!("ack: {}", input.prompt),
                        })
                        .await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: input.turn_id,
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                }
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for AskQuestionMockDriver {
    fn driver_id(&self) -> &str {
        "ask-q-mock"
    }

    fn display_name(&self) -> &str {
        "Ask Question Mock Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let prompts = Arc::clone(&self.received_prompts);
        Box::pin(async move {
            Ok(Arc::new(AskQuestionMockLive {
                event_tx,
                received_prompts: prompts,
                turn_counter: AtomicU64::new(0),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn ask_questionがターン完了後もpendingで残りinbox返信とチャット直接返信で自動解決される() {
    let tmp = TempDirGuard::new("ask-question-flow");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let received_prompts = Arc::new(StdMutex::new(Vec::new()));
    let driver: Arc<dyn AgentDriver> = Arc::new(AskQuestionMockDriver {
        received_prompts: Arc::clone(&received_prompts),
    });
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![driver])
        .await
        .expect("start daemon");

    let (ws, session) = create_ws_and_session(
        daemon.addr,
        &daemon.token,
        &ws_dir,
        "ask-q-mock",
        "AskQ Session",
    )
    .await;

    // Case A: ask_question → TurnFinished(Completed) 後も Pending で残り、SelectOption で次ターン送信＆Resolved
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_NOW case A".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    let pending: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert_eq!(pending.items.len(), 1);
    let att_a = &pending.items[0];
    assert_eq!(att_a.kind, AttentionKind::ClarificationQuestion);

    let resolved_a: AttentionResolveResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: att_a.attention_id.clone(),
            decision: AttentionDecision::SelectOption {
                option_id: "opt_0".to_owned(),
            },
        }),
    )
    .await;
    assert_eq!(resolved_a.item.status, AttentionStatus::Resolved);
    assert_eq!(
        resolved_a.item.resolution_summary.as_deref(),
        Some("option selected: opt_0")
    );

    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    {
        let prompts = received_prompts.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(prompts.last().map(String::as_str), Some("PostgreSQL"));
    }

    // Case B: 別ケースでチャットから直接 session.send_turn を呼ぶと未解決 ask_question が自動 Resolved になる
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_NOW case B".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    let pending_b: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert_eq!(pending_b.items.len(), 1);
    let att_b_id = pending_b.items[0].attention_id.clone();

    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "直接チャットからSQLiteを選びます".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    let all_b: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: None,
            limit: Some(20),
        }),
    )
    .await;
    let att_b = all_b
        .items
        .iter()
        .find(|i| i.attention_id == att_b_id)
        .expect("att_b exists");
    assert_eq!(att_b.status, AttentionStatus::Resolved);
    assert_eq!(
        att_b.resolution_summary.as_deref(),
        Some("answered in session chat")
    );

    // Case C: send_turn が Conflict で失敗する状況（別ターン実行中）では Attention が Pending のまま残る
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_NOW case C".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    // 2 つ目のセッションで Conflict 検証（別セッションを待たずに同一セッションで HOLD_TURN すると
    // 直接返信クローズが走るため、HOLD_TURN のあとで DB に reply_as_turn を直接作る代わりに、
    // ここでは TextResponse の正常解決（自由記述）も検証する）
    let pending_c: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert_eq!(pending_c.items.len(), 1);
    let att_c_id = pending_c.items[0].attention_id.clone();

    let resolved_c: AttentionResolveResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: att_c_id,
            decision: AttentionDecision::TextResponse {
                text: "自由記述でMySQLを選択".to_owned(),
            },
        }),
    )
    .await;
    assert_eq!(resolved_c.item.status, AttentionStatus::Resolved);
    assert_eq!(
        resolved_c.item.resolution_summary.as_deref(),
        Some("text response submitted")
    );
    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;
    {
        let prompts = received_prompts.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            prompts.last().map(String::as_str),
            Some("自由記述でMySQLを選択")
        );
    }

    // Case D: ターン実行中（send_turn が Conflict）に attention.resolve を呼ぶとエラーになり Pending が維持される
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "HOLD_TURN case D".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let hold_att_id = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let pending_d: AttentionListResult = rpc_ok(
                daemon.addr,
                &daemon.token,
                "attention.list",
                Some(AttentionListParams {
                    workspace_id: Some(ws.workspace_id.clone()),
                    session_id: Some(session.session_id.clone()),
                    status: Some(AttentionStatus::Pending),
                    limit: Some(10),
                }),
            )
            .await;
            if let Some(item) = pending_d.items.first() {
                break item.attention_id.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "HOLD_TURN attention did not appear"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    let conflict_code = rpc_err(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: hold_att_id.clone(),
            decision: AttentionDecision::SelectOption {
                option_id: "opt_0".to_owned(),
            },
        }),
    )
    .await;
    assert_eq!(conflict_code, ErrorCode::Conflict);

    // 失敗後も Pending のまま保たれていること
    let after_conflict: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        after_conflict
            .items
            .iter()
            .any(|i| i.attention_id == hold_att_id && i.status == AttentionStatus::Pending),
        "attention must remain Pending when send_turn fails with Conflict"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

struct AskLifecycleMockDriver {
    received_prompts: Arc<StdMutex<Vec<String>>>,
}

struct AskLifecycleMockLive {
    event_tx: tokio::sync::Mutex<Option<mpsc::Sender<NormalizedAgentEvent>>>,
    received_prompts: Arc<StdMutex<Vec<String>>>,
    seq: AtomicU64,
}

impl LiveSession for AskLifecycleMockLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let prompts = Arc::clone(&self.received_prompts);
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.prompt.clone());

            let att_ev = NormalizedAgentEvent::AttentionRequired {
                turn_id: input.turn_id.clone(),
                attention_id: format!("att_life_{seq}"),
                reason: "確認質問".to_owned(),
                kind: Some(AttentionKind::ClarificationQuestion),
                title: Some("確認質問".to_owned()),
                description: None,
                payload_json: Some(
                    serde_json::json!({
                        "source": "acp_ask_question",
                        "reply_as_turn": true,
                        "tool_call_id": format!("call-life-{seq}"),
                        "questions": [{ "question": "確認質問", "options": ["OK"], "is_multi_select": false }]
                    })
                    .to_string(),
                ),
                options: vec![AttentionOption {
                    option_id: "opt_0".to_owned(),
                    label: "OK".to_owned(),
                    description: None,
                    tone: AttentionOptionTone::Neutral,
                }],
            };

            if input.prompt.contains("ASK_IDLE_DROP") {
                // AttentionRequired → TurnFinished(Completed) の直後に Idle 状態でチャネルを切断
                let tx = self.event_tx.lock().await.take();
                if let Some(tx) = tx {
                    tokio::spawn(async move {
                        let _ = tx.send(att_ev).await;
                        let _ = tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id: input.turn_id,
                                stop_reason: TurnStopReason::Completed,
                            })
                            .await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        drop(tx);
                    });
                }
            } else if let Some(tx) = self.event_tx.lock().await.clone() {
                let stop_reason = if input.prompt.contains("ASK_CANCEL") {
                    TurnStopReason::Cancelled
                } else if input.prompt.contains("ASK_ERROR") {
                    TurnStopReason::Error
                } else {
                    TurnStopReason::Completed
                };
                tokio::spawn(async move {
                    let _ = tx.send(att_ev).await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: input.turn_id,
                            stop_reason,
                        })
                        .await;
                });
            }
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let _ = self.event_tx.lock().await.take();
            Ok(())
        })
    }
}

impl AgentDriver for AskLifecycleMockDriver {
    fn driver_id(&self) -> &str {
        "ask-life-mock"
    }

    fn display_name(&self) -> &str {
        "Ask Lifecycle Mock Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        test_driver_capabilities()
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async { test_driver_availability() })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let prompts = Arc::clone(&self.received_prompts);
        Box::pin(async move {
            Ok(Arc::new(AskLifecycleMockLive {
                event_tx: tokio::sync::Mutex::new(Some(event_tx)),
                received_prompts: prompts,
                seq: AtomicU64::new(0),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn ask_questionのdenyとキャンセル・エラー失効とidle切断時の保持を検証する() {
    let tmp = TempDirGuard::new("ask-question-lifecycle");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let received_prompts = Arc::new(StdMutex::new(Vec::new()));
    let driver: Arc<dyn AgentDriver> = Arc::new(AskLifecycleMockDriver {
        received_prompts: Arc::clone(&received_prompts),
    });
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![driver])
        .await
        .expect("start daemon");

    let (ws, session) = create_ws_and_session(
        daemon.addr,
        &daemon.token,
        &ws_dir,
        "ask-life-mock",
        "AskLife Session",
    )
    .await;

    // 1. Deny: 次ターンを送信せず Resolved になること
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_COMPLETED_FOR_DENY".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;

    let pending1: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert_eq!(pending1.items.len(), 1);
    let prompts_before_deny = received_prompts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len();

    let denied: AttentionResolveResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: pending1.items[0].attention_id.clone(),
            decision: AttentionDecision::Deny {
                reason: Some("不要".to_owned()),
            },
        }),
    )
    .await;
    assert_eq!(denied.item.status, AttentionStatus::Resolved);
    assert_eq!(
        denied.item.resolution_summary.as_deref(),
        Some("denied: 不要")
    );
    assert_eq!(
        received_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        prompts_before_deny,
        "Deny must not send a follow-up turn"
    );

    // 2. TurnFinished(Cancelled) では reply_as_turn が Expired になること
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_CANCEL".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;
    let pending_after_cancel: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        pending_after_cancel.items.is_empty(),
        "TurnFinished(Cancelled) must expire reply_as_turn attention"
    );

    // 3. TurnFinished(Error) でも reply_as_turn が Expired になること
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_ERROR".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Error,
    )
    .await;
    let pending_after_error: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        pending_after_error.items.is_empty(),
        "TurnFinished(Error) must expire reply_as_turn attention"
    );

    // 4. Idle 中のドライバ切断では reply_as_turn が失効せず Pending のまま保持されること
    let _: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "ASK_IDLE_DROP".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    wait_session_status(
        daemon.addr,
        &daemon.token,
        &ws.workspace_id,
        &session.session_id,
        SessionStatus::Idle,
    )
    .await;
    // ドライバがチャネルを drop してコンシューマが終了するまで十分待機する
    tokio::time::sleep(Duration::from_millis(200)).await;

    let pending_after_idle_drop: AttentionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert_eq!(
        pending_after_idle_drop.items.len(),
        1,
        "Idle disconnect must preserve pending reply_as_turn attention"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}
