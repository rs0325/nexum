//! `v1.5 RC4` (Wave 11-A / Issue #196) バックエンド E2E 統合テスト:
//! 1. 5 段階 `PermissionMode` の `session.create` / `session.update` / `session.send_turn` 実伝搬
//! 2. ワークスペースなし（Scratch）ワークスペース自動作成・再利用・再作成冪等性
//! 3. セッション単位 PTY (`session_id`) の検証・保持・一覧取得
//! 4. `usage.summary` からの `context_window` 完全除外

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode, JsonRpcResponse,
    NormalizedAgentEvent, PermissionMode, PtyInfo, PtyListResult, SessionListResult,
    SessionSendTurnResult, SessionStatus, SessionSummary, TurnStopReason, UsageSummaryResult,
    WorkspaceRecord, rpc_methods,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::secrets::InMemorySecretStore;
use nexum_drivers::mock::MockDriver;
use nexumd::{DaemonOptions, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

#[derive(Default)]
struct PermissionRecorder {
    start_modes: Vec<PermissionMode>,
    turn_modes: Vec<(String, PermissionMode)>,
}

struct PermissionRecordingDriver {
    driver_id: String,
    recorder: Arc<Mutex<PermissionRecorder>>,
}

struct PermissionRecordingLiveSession {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    recorder: Arc<Mutex<PermissionRecorder>>,
}

impl LiveSession for PermissionRecordingLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        let tx = self.event_tx.clone();
        let recorder = Arc::clone(&self.recorder);
        Box::pin(async move {
            recorder
                .lock()
                .unwrap()
                .turn_modes
                .push((input.turn_id.clone(), input.permission_mode));
            tokio::spawn(async move {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnStarted {
                        turn_id: input.turn_id.clone(),
                    })
                    .await;
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id.clone(),
                        delta: format!("mode={}", input.permission_mode.as_str()),
                    })
                    .await;
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id: input.turn_id,
                        stop_reason: TurnStopReason::Completed,
                    })
                    .await;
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

impl AgentDriver for PermissionRecordingDriver {
    fn driver_id(&self) -> &str {
        &self.driver_id
    }

    fn display_name(&self) -> &str {
        "Permission Recording Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: AuthLayer::Mock,
            supports_mid_turn_steer: false,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: None,
                reason: None,
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let recorder = Arc::clone(&self.recorder);
        Box::pin(async move {
            recorder
                .lock()
                .unwrap()
                .start_modes
                .push(spec.permission_mode);
            Ok(
                Arc::new(PermissionRecordingLiveSession { event_tx, recorder })
                    as Arc<dyn LiveSession>,
            )
        })
    }
}

async fn rpc_call(
    client: &Client,
    url: &str,
    token: &str,
    id: u64,
    method: &str,
    params: Value,
) -> JsonRpcResponse {
    client
        .post(format!("{url}/api/rpc"))
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("send rpc")
        .json::<JsonRpcResponse>()
        .await
        .expect("parse rpc response")
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    client: &Client,
    url: &str,
    token: &str,
    id: u64,
    method: &str,
    params: Value,
) -> T {
    let resp = rpc_call(client, url, token, id, method, params).await;
    assert!(
        resp.error.is_none(),
        "RPC {method} failed: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("rpc result")).expect("deserialize rpc result")
}

async fn wait_session_idle(client: &Client, url: &str, token: &str, session_id: &str) {
    for i in 0..80 {
        let sessions: SessionListResult =
            rpc_ok(client, url, token, 10_000 + i, "session.list", json!({})).await;
        if let Some(s) = sessions
            .sessions
            .iter()
            .find(|s| s.session_id == session_id)
            && s.status == SessionStatus::Idle
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("session {session_id} did not return to Idle in time");
}

#[tokio::test]
async fn permission_modeがsession_create_update_send_turnで稼働中セッションへ実伝搬する() {
    let data_dir = TempDir::new().expect("data_dir");
    let ws_dir = TempDir::new().expect("ws_dir");
    let recorder = Arc::new(Mutex::new(PermissionRecorder::default()));

    let cfg = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: data_dir.path().to_path_buf(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let extra_drivers: Vec<Arc<dyn AgentDriver>> = vec![Arc::new(PermissionRecordingDriver {
        driver_id: "perm-rec".to_owned(),
        recorder: Arc::clone(&recorder),
    })];
    let opts = DaemonOptions {
        secret_store: Some(Arc::new(InMemorySecretStore::new())),
        ..DaemonOptions::default()
    };

    let daemon = start_daemon_with_options(cfg, extra_drivers, opts)
        .await
        .expect("start daemon");
    let url = format!("http://{}", daemon.addr);
    let token = daemon.token.clone();
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &url,
        &token,
        1,
        "workspace.create",
        json!({
            "name": "PermWS",
            "root_path": ws_dir.path().to_string_lossy(),
        }),
    )
    .await;

    // 1. session.create で AutoEdit を指定
    let session: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        2,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "perm-rec",
            "permission_mode": "auto_edit",
        }),
    )
    .await;
    assert_eq!(session.permission_mode, Some(PermissionMode::AutoEdit));

    // 2. 初回 send_turn: spec と input 両方が AutoEdit
    let turn1: SessionSendTurnResult = rpc_ok(
        &client,
        &url,
        &token,
        3,
        "session.send_turn",
        json!({
            "session_id": session.session_id,
            "prompt": "first turn",
        }),
    )
    .await;
    wait_session_idle(&client, &url, &token, &session.session_id).await;

    // 3. session.update で Plan へ変更 → 稼働中セッションへの次回 send_turn で Plan が伝わる
    let updated_plan: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        4,
        rpc_methods::SESSION_UPDATE,
        json!({
            "session_id": session.session_id,
            "update_permission_mode": true,
            "permission_mode": "plan",
        }),
    )
    .await;
    assert_eq!(updated_plan.permission_mode, Some(PermissionMode::Plan));

    let turn2: SessionSendTurnResult = rpc_ok(
        &client,
        &url,
        &token,
        5,
        "session.send_turn",
        json!({
            "session_id": session.session_id,
            "prompt": "second turn",
        }),
    )
    .await;
    wait_session_idle(&client, &url, &token, &session.session_id).await;

    // 4. session.update で FullAccess へ変更 → 次回 send_turn で FullAccess が伝わる
    let updated_full: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        6,
        rpc_methods::SESSION_UPDATE,
        json!({
            "session_id": session.session_id,
            "update_permission_mode": true,
            "permission_mode": "full_access",
        }),
    )
    .await;
    assert_eq!(
        updated_full.permission_mode,
        Some(PermissionMode::FullAccess)
    );

    let turn3: SessionSendTurnResult = rpc_ok(
        &client,
        &url,
        &token,
        7,
        "session.send_turn",
        json!({
            "session_id": session.session_id,
            "prompt": "third turn",
        }),
    )
    .await;
    wait_session_idle(&client, &url, &token, &session.session_id).await;

    {
        let guard = recorder.lock().unwrap();
        assert_eq!(guard.start_modes, vec![PermissionMode::AutoEdit]);
        assert_eq!(
            guard.turn_modes,
            vec![
                (turn1.turn_id, PermissionMode::AutoEdit),
                (turn2.turn_id, PermissionMode::Plan),
                (turn3.turn_id, PermissionMode::FullAccess),
            ]
        );
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("shutdown daemon");
}

#[tokio::test]
async fn scratchワークスペースの自動作成と再利用と再作成冪等性が機能する() {
    let data_dir = TempDir::new().expect("data_dir");
    let cfg = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: data_dir.path().to_path_buf(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let opts = DaemonOptions {
        secret_store: Some(Arc::new(InMemorySecretStore::new())),
        ..DaemonOptions::default()
    };

    let daemon = start_daemon_with_options(cfg, vec![Arc::new(MockDriver::new())], opts)
        .await
        .expect("start daemon");
    let url = format!("http://{}", daemon.addr);
    let token = daemon.token.clone();
    let client = Client::new();

    // 1. workspace_id 省略の session.create で ws_scratch が自動作成される
    let s1: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        1,
        "session.create",
        json!({
            "driver_id": "mock",
            "title": "Scratch Session 1",
        }),
    )
    .await;
    assert_eq!(s1.workspace_id, "ws_scratch");

    // 2. "__scratch__" 指定でも同一の ws_scratch を再利用する
    let s2: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        2,
        "session.create",
        json!({
            "workspace_id": "__scratch__",
            "driver_id": "mock",
            "title": "Scratch Session 2",
        }),
    )
    .await;
    assert_eq!(s2.workspace_id, "ws_scratch");

    // 3. workspace.create(is_scratch: true, root_path: "") も冪等に ws_scratch を返す
    let scratch_ws: WorkspaceRecord = rpc_ok(
        &client,
        &url,
        &token,
        3,
        "workspace.create",
        json!({
            "root_path": "",
            "is_scratch": true,
        }),
    )
    .await;
    assert_eq!(scratch_ws.workspace_id, "ws_scratch");
    assert_eq!(scratch_ws.is_scratch, Some(true));
    assert!(!scratch_ws.is_git_repo);
    assert_eq!(scratch_ws.name, "ワークスペースなし");
    let scratch_root = std::path::Path::new(&scratch_ws.root_path);
    assert_eq!(
        scratch_root.file_name().and_then(|n| n.to_str()),
        Some("scratch-workspace")
    );
    assert_ne!(scratch_root, data_dir.path().join("scratch").as_path());

    // 4. 通常の workspace.create で空 root_path は従来通り拒否される
    let invalid_ws = rpc_call(
        &client,
        &url,
        &token,
        4,
        "workspace.create",
        json!({
            "root_path": "",
        }),
    )
    .await;
    assert!(invalid_ws.error.is_some());

    // 5. ws_scratch 削除後も、再度 workspace_id なしで session.create すると冪等に再作成される
    let _: Value = rpc_ok(
        &client,
        &url,
        &token,
        5,
        "workspace.delete",
        json!({ "workspace_id": "ws_scratch" }),
    )
    .await;

    let s3: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        6,
        "session.create",
        json!({
            "workspace_id": "",
            "driver_id": "mock",
            "title": "Recreated Scratch Session",
        }),
    )
    .await;
    assert_eq!(s3.workspace_id, "ws_scratch");

    // 6. usage.summary に context_window が一切含まれないことを確認
    let usage: UsageSummaryResult = rpc_ok(
        &client,
        &url,
        &token,
        7,
        rpc_methods::USAGE_SUMMARY,
        json!({
            "session_id": s3.session_id,
        }),
    )
    .await;
    assert!(
        usage
            .quota_windows
            .iter()
            .all(|w| w.window_id != "context_window"),
        "usage.summary must not emit context_window"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("shutdown daemon");
}

#[tokio::test]
async fn pty_createでsession_id検証と保持と一覧取得が正しく機能する() {
    let data_dir = TempDir::new().expect("data_dir");
    let ws_a_dir = TempDir::new().expect("ws_a_dir");
    let ws_b_dir = TempDir::new().expect("ws_b_dir");

    let cfg = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: data_dir.path().to_path_buf(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let opts = DaemonOptions {
        secret_store: Some(Arc::new(InMemorySecretStore::new())),
        ..DaemonOptions::default()
    };

    let daemon = start_daemon_with_options(cfg, vec![Arc::new(MockDriver::new())], opts)
        .await
        .expect("start daemon");
    let url = format!("http://{}", daemon.addr);
    let token = daemon.token.clone();
    let client = Client::new();

    let ws_a: WorkspaceRecord = rpc_ok(
        &client,
        &url,
        &token,
        1,
        "workspace.create",
        json!({ "name": "WS-A", "root_path": ws_a_dir.path().to_string_lossy() }),
    )
    .await;
    let ws_b: WorkspaceRecord = rpc_ok(
        &client,
        &url,
        &token,
        2,
        "workspace.create",
        json!({ "name": "WS-B", "root_path": ws_b_dir.path().to_string_lossy() }),
    )
    .await;

    let ses_a: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        3,
        "session.create",
        json!({ "workspace_id": ws_a.workspace_id, "driver_id": "mock" }),
    )
    .await;
    let ses_b: SessionSummary = rpc_ok(
        &client,
        &url,
        &token,
        4,
        "session.create",
        json!({ "workspace_id": ws_b.workspace_id, "driver_id": "mock" }),
    )
    .await;

    // 1. 同一ワークスペースの session_id 指定で作成・保持される
    let pty_with_ses: PtyInfo = rpc_ok(
        &client,
        &url,
        &token,
        5,
        "pty.create",
        json!({
            "workspace_id": ws_a.workspace_id,
            "session_id": ses_a.session_id,
            "cols": 80,
            "rows": 24,
        }),
    )
    .await;
    assert_eq!(
        pty_with_ses.session_id.as_deref(),
        Some(ses_a.session_id.as_str())
    );

    // 2. session_id 省略時も後方互換で None として作成される
    let pty_without_ses: PtyInfo = rpc_ok(
        &client,
        &url,
        &token,
        6,
        "pty.create",
        json!({
            "workspace_id": ws_a.workspace_id,
            "cols": 80,
            "rows": 24,
        }),
    )
    .await;
    assert_eq!(pty_without_ses.session_id, None);

    // 3. pty.list で両方の session_id が維持されている
    let listed: PtyListResult = rpc_ok(
        &client,
        &url,
        &token,
        7,
        "pty.list",
        json!({ "workspace_id": ws_a.workspace_id }),
    )
    .await;
    let found_with = listed
        .ptys
        .iter()
        .find(|p| p.pty_id == pty_with_ses.pty_id)
        .expect("pty with session_id in list");
    assert_eq!(
        found_with.session_id.as_deref(),
        Some(ses_a.session_id.as_str())
    );
    let found_without = listed
        .ptys
        .iter()
        .find(|p| p.pty_id == pty_without_ses.pty_id)
        .expect("pty without session_id in list");
    assert_eq!(found_without.session_id, None);

    // 4. 他ワークスペースの session_id は InvalidParams で拒否される
    let cross_ws_err = rpc_call(
        &client,
        &url,
        &token,
        8,
        "pty.create",
        json!({
            "workspace_id": ws_a.workspace_id,
            "session_id": ses_b.session_id,
            "cols": 80,
            "rows": 24,
        }),
    )
    .await;
    let err = cross_ws_err
        .error
        .expect("cross-workspace session_id must fail");
    assert_eq!(err.code, ErrorCode::InvalidParams);

    // 5. 存在しない session_id も InvalidParams で拒否される
    let missing_ses_err = rpc_call(
        &client,
        &url,
        &token,
        9,
        "pty.create",
        json!({
            "workspace_id": ws_a.workspace_id,
            "session_id": "ses_does_not_exist",
            "cols": 80,
            "rows": 24,
        }),
    )
    .await;
    let err2 = missing_ses_err
        .error
        .expect("nonexistent session_id must fail");
    assert_eq!(err2.code, ErrorCode::InvalidParams);

    let _: Value = rpc_ok(
        &client,
        &url,
        &token,
        10,
        "pty.kill",
        json!({ "pty_id": pty_with_ses.pty_id }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &url,
        &token,
        11,
        "pty.kill",
        json!({ "pty_id": pty_without_ses.pty_id }),
    )
    .await;

    daemon.request_shutdown();
    daemon.wait().await.expect("shutdown daemon");
}
