#![forbid(unsafe_code)]
//! Issue #304: オーケストレータ `session.steer`・Idle 自動昇格・レース防止・
//! デタッチワーカー・Peer Group 透過ルーティング E2E 統合テスト。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nexum_contracts::{
    AttentionDecision, AttentionListParams, AttentionListResult, AttentionResolveParams,
    AttentionStatus, AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode,
    JsonRpcResponse, NormalizedAgentEvent, PeerGroupCreateInviteResult, PeerGroupStatusResult,
    PeerMemberStatus, PromptAttachmentInput, PromptAttachmentKind, SessionEventsParams,
    SessionEventsResult, SessionSearchParams, SessionSearchResult, SessionSendTurnParams,
    SessionSendTurnResult, SessionStatus, SessionSteerDelivery, SessionSteerParams,
    SessionSteerResult, SessionSummary, StagedAttachment, SystemShutdownParams, TurnStopReason,
    WorkspaceRecord, format_peer_scoped_id, rpc_methods,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::secrets::InMemorySecretStore;
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use nexum_worker::WorkerMode;
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

struct TestDaemon {
    _tmp: TempDir,
    daemon: RunningDaemon,
    http: Client,
}

impl TestDaemon {
    async fn start_with_drivers(
        drivers: Vec<Arc<dyn AgentDriver>>,
        options: DaemonOptions,
    ) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let data_dir = tmp.path().join("data");
        let opts = DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            ..options
        };
        let daemon = start_daemon_with_options(
            ServerConfig {
                host: "127.0.0.1".to_owned(),
                port: 0,
                data_dir,
                heartbeat_interval: Duration::from_secs(30),
            },
            drivers,
            opts,
        )
        .await
        .expect("start daemon");

        Self {
            _tmp: tmp,
            daemon,
            http: Client::new(),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.daemon.addr.port())
    }

    async fn rpc_raw(&self, method: &str, params: Value) -> JsonRpcResponse {
        let resp = self
            .http
            .post(format!("{}/api/rpc", self.base_url()))
            .bearer_auth(&self.daemon.token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params
            }))
            .send()
            .await
            .expect("send rpc");
        assert!(resp.status().is_success(), "HTTP status {}", resp.status());
        resp.json::<JsonRpcResponse>().await.expect("parse rpc")
    }

    async fn rpc<T: DeserializeOwned>(&self, method: &str, params: Value) -> T {
        let resp = self.rpc_raw(method, params).await;
        assert!(
            resp.error.is_none(),
            "RPC '{method}' failed: {:?}",
            resp.error
        );
        serde_json::from_value(resp.result.expect("rpc result")).expect("deserialize rpc result")
    }

    async fn create_workspace(&self, name: &str) -> WorkspaceRecord {
        let ws_dir = self._tmp.path().join(name);
        std::fs::create_dir_all(&ws_dir).expect("create workspace dir");
        self.rpc(
            "workspace.create",
            json!({
                "name": name,
                "root_path": ws_dir.to_string_lossy(),
            }),
        )
        .await
    }

    async fn create_session(&self, workspace_id: &str, driver_id: &str) -> SessionSummary {
        self.rpc(
            "session.create",
            json!({
                "workspace_id": workspace_id,
                "driver_id": driver_id,
                "title": "steer-test",
            }),
        )
        .await
    }

    async fn get_session_summary(&self, session_id: &str) -> SessionSummary {
        let list: nexum_contracts::SessionListResult = self
            .rpc("session.list", json!({ "workspace_id": Value::Null }))
            .await;
        list.sessions
            .into_iter()
            .find(|s| s.session_id == session_id)
            .expect("session must exist")
    }

    async fn wait_for_session_status(&self, session_id: &str, expected: SessionStatus) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let list: nexum_contracts::SessionListResult = self
                .rpc("session.list", json!({ "workspace_id": Value::Null }))
                .await;
            if let Some(session) = list.sessions.iter().find(|s| s.session_id == session_id)
                && session.status == expected
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for session {session_id} to reach status {expected:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn shutdown(self) {
        self.daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.daemon.wait()).await;
    }
}

/// ターン終了直後レースを 100% 決定論的に再現するテスト専用ドライバー。
///
/// 1 回目の `send_turn` は `TurnStarted` 送出後に `steer_turn` 呼び出しを待機し、
/// `steer_turn` が呼ばれた瞬間に `TurnFinished(Completed)` を送出して `DriverError::InvalidState` を返す。
/// 2 回目の `send_turn`（自動昇格）は即座に完了する。
struct RaceSteerDriver {
    driver_id: String,
    turn1_started: Arc<Notify>,
}

struct RaceSteerLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    turn1_started: Arc<Notify>,
    turn_count: AtomicUsize,
    active_turn_id: std::sync::Mutex<Option<String>>,
}

impl LiveSession for RaceSteerLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some("race-ext".to_owned())
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let turn1_started = Arc::clone(&self.turn1_started);
        let seq = self.turn_count.fetch_add(1, Ordering::SeqCst) + 1;
        if seq == 1 {
            *self.active_turn_id.lock().unwrap() = Some(input.turn_id.clone());
        }
        Box::pin(async move {
            let _ = tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: input.turn_id.clone(),
                })
                .await;
            if seq == 1 {
                turn1_started.notify_one();
            } else {
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id.clone(),
                        delta: format!("promoted:{}", input.prompt),
                    })
                    .await;
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id: input.turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
            }
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, _input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let finishing_turn = self.active_turn_id.lock().unwrap().take();
        Box::pin(async move {
            if let Some(turn_id) = finishing_turn {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
            }
            Err(DriverError::InvalidState(
                "turn finished just before steer arrived".to_owned(),
            ))
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for RaceSteerDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        "Race Steer Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::Mock,
            supports_mid_turn_steer: true,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: Some("builtin:race-steer".to_owned()),
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let turn1_started = Arc::clone(&self.turn1_started);
        Box::pin(async move {
            Ok(Arc::new(RaceSteerLiveSession {
                event_tx,
                turn1_started,
                turn_count: AtomicUsize::new(0),
                active_turn_id: std::sync::Mutex::new(None),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn 実行中セッションへのsteerで同一turn_idに複数user_messageが永続化されリロード再現する() {
    let mock = MockDriver::with_config(MockDriverConfig {
        driver_id: "steer-mock".to_owned(),
        chunks: 12,
        chunk_delay: Duration::from_millis(100),
        supports_mid_turn_steer: true,
        ..MockDriverConfig::default()
    });
    let daemon =
        TestDaemon::start_with_drivers(vec![Arc::new(mock)], DaemonOptions::default()).await;
    let ws = daemon.create_workspace("ws_steer_live").await;
    let session = daemon.create_session(&ws.workspace_id, "steer-mock").await;

    let first: SessionSendTurnResult = daemon
        .rpc(
            "session.send_turn",
            serde_json::to_value(SessionSendTurnParams {
                session_id: session.session_id.clone(),
                prompt: "initial request".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn"),
        )
        .await;

    let steered: SessionSteerResult = daemon
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "mid-turn clarification alpha".to_owned(),
                attachments: None,
                reasoning_effort: Some("high".to_owned()),
            })
            .expect("serialize steer"),
        )
        .await;

    assert_eq!(steered.delivery, SessionSteerDelivery::Steered);
    assert_eq!(steered.turn_id, first.turn_id);
    assert!(steered.accepted_seq_id > first.accepted_seq_id);

    daemon
        .wait_for_session_status(&session.session_id, SessionStatus::Idle)
        .await;

    let events: SessionEventsResult = daemon
        .rpc(
            "session.events",
            serde_json::to_value(SessionEventsParams {
                session_id: session.session_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(500),
            })
            .expect("serialize events"),
        )
        .await;

    let user_messages: Vec<(String, String)> = events
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::UserMessage {
                turn_id, content, ..
            } => Some((turn_id.clone(), content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_messages,
        vec![
            (first.turn_id.clone(), "initial request".to_owned()),
            (
                first.turn_id.clone(),
                "mid-turn clarification alpha".to_owned()
            ),
        ]
    );

    let combined_text: String = events
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        combined_text.contains("[steered] mid-turn clarification alpha"),
        "steered text delta missing: {combined_text}"
    );

    // session_messages (FTS5) に途中発話が永続化されていることを検証（リロード・検索・引き継ぎ基盤）。
    let search: SessionSearchResult = daemon
        .rpc(
            "session.search",
            serde_json::to_value(SessionSearchParams {
                workspace_id: Some(ws.workspace_id.clone()),
                query: "clarification".to_owned(),
                limit: Some(20),
            })
            .expect("serialize search"),
        )
        .await;
    assert!(
        search
            .hits
            .iter()
            .any(|hit| hit.session_id == session.session_id
                && hit.turn_id == first.turn_id
                && hit.role == "user"),
        "steered prompt must be indexed in session_messages: {:?}",
        search.hits
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn idleおよびターン終了レース時のsteerが孤児や二重記録なしで新規ターンへ自動昇格する() {
    let turn1_started = Arc::new(Notify::new());
    let race_driver = RaceSteerDriver {
        driver_id: "race-steer".to_owned(),
        turn1_started: Arc::clone(&turn1_started),
    };
    let fast_mock = MockDriver::with_config(MockDriverConfig {
        driver_id: "idle-steer".to_owned(),
        chunks: 1,
        chunk_delay: Duration::from_millis(0),
        supports_mid_turn_steer: true,
        ..MockDriverConfig::default()
    });
    let daemon = TestDaemon::start_with_drivers(
        vec![Arc::new(race_driver), Arc::new(fast_mock)],
        DaemonOptions::default(),
    )
    .await;
    let ws = daemon.create_workspace("ws_steer_promote").await;

    // 1. 未起動 (Idle) セッションへの session.steer -> StartedNewTurn
    let idle_session = daemon.create_session(&ws.workspace_id, "idle-steer").await;
    let idle_res: SessionSteerResult = daemon
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: idle_session.session_id.clone(),
                prompt: "from idle".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(idle_res.delivery, SessionSteerDelivery::StartedNewTurn);
    daemon
        .wait_for_session_status(&idle_session.session_id, SessionStatus::Idle)
        .await;

    // 2. ターン終了直後レース (InvalidState -> 収束待機 -> StartedNewTurn)
    let race_session = daemon.create_session(&ws.workspace_id, "race-steer").await;
    let first: SessionSendTurnResult = daemon
        .rpc(
            "session.send_turn",
            serde_json::to_value(SessionSendTurnParams {
                session_id: race_session.session_id.clone(),
                prompt: "turn one".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), turn1_started.notified())
        .await
        .expect("turn1 started");

    let promoted: SessionSteerResult = daemon
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: race_session.session_id.clone(),
                prompt: "arrived at turn boundary".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(promoted.delivery, SessionSteerDelivery::StartedNewTurn);
    assert_ne!(promoted.turn_id, first.turn_id);

    daemon
        .wait_for_session_status(&race_session.session_id, SessionStatus::Idle)
        .await;

    let events: SessionEventsResult = daemon
        .rpc(
            "session.events",
            serde_json::to_value(SessionEventsParams {
                session_id: race_session.session_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(500),
            })
            .expect("serialize events"),
        )
        .await;

    let user_messages: Vec<(String, String)> = events
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::UserMessage {
                turn_id, content, ..
            } => Some((turn_id.clone(), content.clone())),
            _ => None,
        })
        .collect();
    // 孤児 UserMessage および二重永続化がゼロであることを厳密検証する。
    assert_eq!(
        user_messages,
        vec![
            (first.turn_id.clone(), "turn one".to_owned()),
            (
                promoted.turn_id.clone(),
                "arrived at turn boundary".to_owned()
            ),
        ]
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn 非対応ドライバーへのsteerはセッションを破壊せずconflictを返し元ターンが完走する() {
    let unsupported = MockDriver::with_config(MockDriverConfig {
        driver_id: "no-steer-mock".to_owned(),
        require_approval: true,
        supports_mid_turn_steer: false,
        ..MockDriverConfig::default()
    });
    let daemon =
        TestDaemon::start_with_drivers(vec![Arc::new(unsupported)], DaemonOptions::default()).await;
    let ws = daemon.create_workspace("ws_steer_unsupported").await;
    let session = daemon
        .create_session(&ws.workspace_id, "no-steer-mock")
        .await;

    let _first: SessionSendTurnResult = daemon
        .rpc(
            "session.send_turn",
            serde_json::to_value(SessionSendTurnParams {
                session_id: session.session_id.clone(),
                prompt: "wait for approval".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn"),
        )
        .await;

    // 承認待機（ターン確実に実行中）になるまで待機する。
    let attention_id = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let att_list: AttentionListResult = daemon
                .rpc(
                    "attention.list",
                    serde_json::to_value(AttentionListParams {
                        workspace_id: Some(ws.workspace_id.clone()),
                        session_id: Some(session.session_id.clone()),
                        status: Some(AttentionStatus::Pending),
                        limit: Some(20),
                    })
                    .expect("serialize attention.list"),
                )
                .await;
            if let Some(item) = att_list.items.first() {
                break item.attention_id.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for pending attention"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    // 空入力 + reasoning_effort 指定の steer は InvalidParams で拒否され reasoning_effort が変わらないこと。
    let empty_err_resp = daemon
        .rpc_raw(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "   ".to_owned(),
                attachments: None,
                reasoning_effort: Some("high".to_owned()),
            })
            .expect("serialize empty steer"),
        )
        .await;
    assert_eq!(
        empty_err_resp
            .error
            .expect("empty steer must return error")
            .code,
        ErrorCode::InvalidParams
    );
    assert_eq!(
        daemon
            .get_session_summary(&session.session_id)
            .await
            .reasoning_effort,
        None
    );

    let err_resp = daemon
        .rpc_raw(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "should be rejected".to_owned(),
                attachments: None,
                reasoning_effort: Some("high".to_owned()),
            })
            .expect("serialize steer"),
        )
        .await;
    let rpc_err = err_resp.error.expect("unsupported steer must return error");
    assert_eq!(rpc_err.code, ErrorCode::Conflict);
    // 非対応ドライバー拒否時に reasoning_effort が副作用で永続化されていないこと。
    assert_eq!(
        daemon
            .get_session_summary(&session.session_id)
            .await
            .reasoning_effort,
        None
    );

    // セッションは shutdown_entry / Error へ落ちず Running 維持で、承認解決後に正常完走する。
    let _: Value = daemon
        .rpc(
            "attention.resolve",
            serde_json::to_value(AttentionResolveParams {
                attention_id,
                decision: AttentionDecision::Approve,
            })
            .expect("serialize attention.resolve"),
        )
        .await;

    daemon
        .wait_for_session_status(&session.session_id, SessionStatus::Idle)
        .await;

    let events: SessionEventsResult = daemon
        .rpc(
            "session.events",
            serde_json::to_value(SessionEventsParams {
                session_id: session.session_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(200),
            })
            .expect("serialize events"),
        )
        .await;
    assert!(events.events.iter().any(|e| matches!(
        e.event,
        NormalizedAgentEvent::TurnFinished {
            stop_reason: TurnStopReason::Completed,
            ..
        }
    )));
    // 拒否された steer プロンプトが UserMessage に混入していないこと。
    assert!(!events.events.iter().any(|e| matches!(
        &e.event,
        NormalizedAgentEvent::UserMessage { content, .. } if content == "should be rejected"
    )));

    daemon.shutdown().await;
}

#[tokio::test]
async fn デタッチワーカーモード経由のsession_steerが透過動作し非対応時はセッション非破壊である() {
    let options = DaemonOptions {
        worker_mode: WorkerMode::Detached {
            source_binary: PathBuf::from(env!("CARGO_BIN_EXE_nexumd")),
        },
        ..DaemonOptions::default()
    };
    let daemon = TestDaemon::start_with_drivers(vec![Arc::new(MockDriver::new())], options).await;
    let ws = daemon.create_workspace("ws_steer_worker").await;
    let session = daemon.create_session(&ws.workspace_id, "mock").await;

    // 1. Idle 状態から session.steer -> StartedNewTurn でデタッチワーカーが起動・完走する。
    let idle_steer: SessionSteerResult = daemon
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "detached idle steer".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(idle_steer.delivery, SessionSteerDelivery::StartedNewTurn);
    daemon
        .wait_for_session_status(&session.session_id, SessionStatus::Idle)
        .await;

    // 2. デタッチワーカー実行中（承認待機）への session.steer -> IPC 経由で Unsupported -> Conflict（非破壊）。
    let _turn2: SessionSendTurnResult = daemon
        .rpc(
            "session.send_turn",
            serde_json::to_value(SessionSendTurnParams {
                session_id: session.session_id.clone(),
                prompt: "[APPROVAL] detached running turn".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn"),
        )
        .await;

    let attention_id = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let att_list: AttentionListResult = daemon
                .rpc(
                    "attention.list",
                    serde_json::to_value(AttentionListParams {
                        workspace_id: Some(ws.workspace_id.clone()),
                        session_id: Some(session.session_id.clone()),
                        status: Some(AttentionStatus::Pending),
                        limit: Some(20),
                    })
                    .expect("serialize attention.list"),
                )
                .await;
            if let Some(item) = att_list.items.first() {
                break item.attention_id.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for detached worker pending attention"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    };

    let steer_err = daemon
        .rpc_raw(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "detached mid-turn unsupported".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(
        steer_err.error.expect("expected conflict error").code,
        ErrorCode::Conflict
    );

    let _: Value = daemon
        .rpc(
            "attention.resolve",
            serde_json::to_value(AttentionResolveParams {
                attention_id,
                decision: AttentionDecision::Approve,
            })
            .expect("serialize attention.resolve"),
        )
        .await;
    daemon
        .wait_for_session_status(&session.session_id, SessionStatus::Idle)
        .await;

    let _: Value = daemon
        .rpc(
            "system.shutdown",
            serde_json::to_value(SystemShutdownParams {
                preserve_workers: Some(false),
            })
            .expect("serialize shutdown"),
        )
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(10), daemon.daemon.wait()).await;
}

#[tokio::test]
async fn peer_groupリモートセッション経由のsession_steerが透過ルーティングされる() {
    let owner =
        TestDaemon::start_with_drivers(vec![Arc::new(MockDriver::new())], DaemonOptions::default())
            .await;
    let member_mock = MockDriver::with_config(MockDriverConfig {
        driver_id: "peer-steer-mock".to_owned(),
        chunks: 12,
        chunk_delay: Duration::from_millis(100),
        supports_mid_turn_steer: true,
        ..MockDriverConfig::default()
    });
    let member =
        TestDaemon::start_with_drivers(vec![Arc::new(member_mock)], DaemonOptions::default()).await;

    // Owner グループ作成・招待発行 -> Member 参加。
    let _: PeerGroupStatusResult = owner
        .rpc(
            "peer_group.create",
            json!({
                "name": "Steer Group",
                "display_name": "Owner-PC",
                "public_url": owner.base_url(),
                "enable_lan_listener": false
            }),
        )
        .await;
    let invite: PeerGroupCreateInviteResult = owner
        .rpc("peer_group.create_invite", json!({ "ttl_secs": 60 }))
        .await;

    let member_status: PeerGroupStatusResult = member
        .rpc(
            "peer_group.join",
            json!({
                "invite_uri": invite.invite_uri,
                "display_name": "Member-PC"
            }),
        )
        .await;
    let member_peer_id = member_status.local_peer.peer_id.clone();

    // Owner 側で Member が Online になるまで待機。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let status: PeerGroupStatusResult = owner.rpc("peer_group.status", json!({})).await;
        if status
            .members
            .iter()
            .any(|m| m.peer_id == member_peer_id && m.status == PeerMemberStatus::Online)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for member peer online"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Member 側にワークスペースとセッションを作成し、Owner からは peer-scoped ID で操作する。
    let member_ws = member.create_workspace("ws_member_steer").await;
    let member_session = member
        .create_session(&member_ws.workspace_id, "peer-steer-mock")
        .await;
    let scoped_session_id = format_peer_scoped_id(&member_peer_id, &member_session.session_id);

    let first: SessionSendTurnResult = owner
        .rpc(
            "session.send_turn",
            serde_json::to_value(SessionSendTurnParams {
                session_id: scoped_session_id.clone(),
                prompt: "peer turn start".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn"),
        )
        .await;

    let steered: SessionSteerResult = owner
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: scoped_session_id.clone(),
                prompt: "peer mid-turn steer".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(steered.delivery, SessionSteerDelivery::Steered);
    assert_eq!(steered.turn_id, first.turn_id);

    member
        .wait_for_session_status(&member_session.session_id, SessionStatus::Idle)
        .await;

    // 完了後に Owner から再度 session.steer -> StartedNewTurn で自動昇格する。
    let promoted: SessionSteerResult = owner
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: scoped_session_id.clone(),
                prompt: "peer idle steer".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(promoted.delivery, SessionSteerDelivery::StartedNewTurn);
    assert_ne!(promoted.turn_id, first.turn_id);

    member
        .wait_for_session_status(&member_session.session_id, SessionStatus::Idle)
        .await;

    let events: SessionEventsResult = owner
        .rpc(
            "session.events",
            serde_json::to_value(SessionEventsParams {
                session_id: scoped_session_id,
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(500),
            })
            .expect("serialize events"),
        )
        .await;
    let user_contents: Vec<String> = events
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::UserMessage { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_contents,
        vec![
            "peer turn start".to_owned(),
            "peer mid-turn steer".to_owned(),
            "peer idle steer".to_owned(),
        ]
    );

    member.shutdown().await;
    owner.shutdown().await;
}

/// `send_turn` と `steer_turn` へ渡された `DriverTurnInput.attachments` を記録するテスト専用ドライバー。
struct AttachmentCaptureDriver {
    driver_id: String,
    turn1_started: Arc<Notify>,
    release_turn1: Arc<Notify>,
    send_attachments: Arc<std::sync::Mutex<Vec<Vec<StagedAttachment>>>>,
    steer_attachments: Arc<std::sync::Mutex<Vec<Vec<StagedAttachment>>>>,
}

struct AttachmentCaptureSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    turn1_started: Arc<Notify>,
    release_turn1: Arc<Notify>,
    send_attachments: Arc<std::sync::Mutex<Vec<Vec<StagedAttachment>>>>,
    steer_attachments: Arc<std::sync::Mutex<Vec<Vec<StagedAttachment>>>>,
    turn_count: AtomicUsize,
}

impl LiveSession for AttachmentCaptureSession {
    fn external_session_id(&self) -> Option<String> {
        Some("attach-ext".to_owned())
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let turn1_started = Arc::clone(&self.turn1_started);
        let release_turn1 = Arc::clone(&self.release_turn1);
        let seq = self.turn_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.send_attachments
            .lock()
            .unwrap()
            .push(input.attachments);
        Box::pin(async move {
            let _ = tx
                .send(NormalizedAgentEvent::TurnStarted {
                    turn_id: input.turn_id.clone(),
                })
                .await;
            if seq == 1 {
                turn1_started.notify_one();
                tokio::spawn(async move {
                    release_turn1.notified().await;
                    let _ = tx
                        .send(NormalizedAgentEvent::TurnFinished {
                            turn_id: input.turn_id,
                            stop_reason: TurnStopReason::Completed,
                        })
                        .await;
                });
            } else {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id: input.turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
            }
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        self.steer_attachments
            .lock()
            .unwrap()
            .push(input.attachments);
        self.release_turn1.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_turn1.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_turn1.notify_one();
        Box::pin(async { Ok(()) })
    }
}

impl AgentDriver for AttachmentCaptureDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        "Attachment Capture Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::Mock,
            supports_mid_turn_steer: true,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: Some("builtin:attach-capture".to_owned()),
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let turn1_started = Arc::clone(&self.turn1_started);
        let release_turn1 = Arc::clone(&self.release_turn1);
        let send_attachments = Arc::clone(&self.send_attachments);
        let steer_attachments = Arc::clone(&self.steer_attachments);
        Box::pin(async move {
            Ok(Arc::new(AttachmentCaptureSession {
                event_tx,
                turn1_started,
                release_turn1,
                send_attachments,
                steer_attachments,
                turn_count: AtomicUsize::new(0),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn steeredとstarted_new_turnの両経路でdriver_turn_inputのattachmentsが一致して渡される() {
    let turn1_started = Arc::new(Notify::new());
    let release_turn1 = Arc::new(Notify::new());
    let send_attachments = Arc::new(std::sync::Mutex::new(Vec::new()));
    let steer_attachments = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver = AttachmentCaptureDriver {
        driver_id: "attach-steer".to_owned(),
        turn1_started: Arc::clone(&turn1_started),
        release_turn1: Arc::clone(&release_turn1),
        send_attachments: Arc::clone(&send_attachments),
        steer_attachments: Arc::clone(&steer_attachments),
    };
    let daemon =
        TestDaemon::start_with_drivers(vec![Arc::new(driver)], DaemonOptions::default()).await;
    let ws = daemon.create_workspace("ws_steer_attach").await;
    let attach_file = PathBuf::from(&ws.root_path).join("context.txt");
    std::fs::write(&attach_file, "attachment payload").expect("write attachment file");
    let session = daemon
        .create_session(&ws.workspace_id, "attach-steer")
        .await;

    // 1. 通常 send_turn を開始して実行中状態を維持する。
    let _first: SessionSendTurnResult = daemon
        .rpc(
            "session.send_turn",
            serde_json::to_value(SessionSendTurnParams {
                session_id: session.session_id.clone(),
                prompt: "initial turn".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), turn1_started.notified())
        .await
        .expect("turn1 started");

    let host_attachment = vec![PromptAttachmentInput::HostPath {
        path: attach_file.to_string_lossy().into_owned(),
        kind: PromptAttachmentKind::TextFile,
    }];

    // 2. 実行中に添付付き session.steer -> Steered 経路で attachments が渡される。
    let steered: SessionSteerResult = daemon
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "steer with attachment".to_owned(),
                attachments: Some(host_attachment.clone()),
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(steered.delivery, SessionSteerDelivery::Steered);
    daemon
        .wait_for_session_status(&session.session_id, SessionStatus::Idle)
        .await;

    // 3. Idle 後に同じ添付付き session.steer -> StartedNewTurn 昇格経路でも同一 attachments が渡される。
    let promoted: SessionSteerResult = daemon
        .rpc(
            rpc_methods::SESSION_STEER,
            serde_json::to_value(SessionSteerParams {
                session_id: session.session_id.clone(),
                prompt: "promoted with attachment".to_owned(),
                attachments: Some(host_attachment),
                reasoning_effort: None,
            })
            .expect("serialize steer"),
        )
        .await;
    assert_eq!(promoted.delivery, SessionSteerDelivery::StartedNewTurn);
    daemon
        .wait_for_session_status(&session.session_id, SessionStatus::Idle)
        .await;

    let captured_steer = steer_attachments.lock().unwrap().clone();
    let captured_send = send_attachments.lock().unwrap().clone();
    assert_eq!(captured_steer.len(), 1);
    assert_eq!(captured_send.len(), 2);
    assert_eq!(captured_steer[0].len(), 1);
    assert_eq!(captured_send[1].len(), 1);
    assert_eq!(
        captured_steer[0][0].display_name,
        captured_send[1][0].display_name
    );
    assert_eq!(
        captured_steer[0][0].byte_length,
        captured_send[1][0].byte_length
    );
    assert_eq!(captured_steer[0][0].kind, captured_send[1][0].kind);
    assert_eq!(
        captured_steer[0][0].staged_path,
        captured_send[1][0].staged_path
    );
    assert_eq!(
        captured_steer[0][0].mime_type,
        captured_send[1][0].mime_type
    );

    daemon.shutdown().await;
}
