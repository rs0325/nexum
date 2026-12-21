//! M1-6 E2E 統合・耐障害性検証テスト。
//!
//! 実外部 LLM・外部ネットワーク・商用 CLI を一切呼ばず、決定論的 `MockDriver` を用いて
//! ワークスペース / Git worktree / パス閉じ込め / 並列セッション / ウィンドウ閉鎖・再接続時の
//! 欠損ゼロ復帰 / FTS5 日英横断検索 / バイナリ PTY WS / 再起動リカバリ / グレースフル終了を検証する。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nexum_contracts::{
    DaemonEvent, DriverListResult, ErrorCode, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse,
    NormalizedAgentEvent, PtyCreateParams, PtyInfo, PtyKillParams, PtyKillResult, PtyListParams,
    PtyListResult, PtyWsClientControl, PtyWsServerControl, SessionCreateParams,
    SessionEventsParams, SessionEventsResult, SessionListParams, SessionListResult,
    SessionSearchParams, SessionSearchResult, SessionSendTurnParams, SessionSendTurnResult,
    SessionStatus, SessionStopParams, SessionStopResult, SessionSummary, SystemShutdownResult,
    TurnStopReason, WorkspaceCreateParams, WorkspaceDeleteParams, WorkspaceDeleteResult,
    WorkspaceListResult, WorkspaceRecord, WorkspaceUpdateLayoutParams, WorkspaceUpdateLayoutResult,
    WorktreeCreateParams, WorktreeInfo, WorktreeListParams, WorktreeListResult,
    WorktreeRemoveParams, WorktreeRemoveResult, WsServerEnvelope,
};
use nexum_core::driver::{
    AgentDriver, AuthLayer, BoxFuture, DriverAvailability, DriverCapabilities, DriverError,
    DriverTurnInput, LiveSession, SessionStartSpec,
};
use nexum_core::id::unix_time_ms;
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use nexum_storage::SqliteStorage;
use nexumd::{ServerConfig, start_daemon_with_drivers};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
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
            "nexumd-m1-e2e-{}-{}-{seq}",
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

fn init_git_repo(dir: &Path) {
    let run_git = |args: &[&str]| {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Nexum Test"]);
    run_git(&["config", "user.email", "test@example.invalid"]);
    fs::write(dir.join("README.md"), "# test repo\n").expect("write README");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);
}

async fn next_ws_envelope(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> WsServerEnvelope {
    let item = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("ws recv timed out")
        .expect("ws stream ended")
        .expect("ws frame error");
    match item {
        WsMessage::Text(text) => serde_json::from_str(&text).expect("parse WsServerEnvelope"),
        other => panic!("expected text WS frame, got: {other:?}"),
    }
}

fn test_pty_shell() -> Option<String> {
    #[cfg(windows)]
    {
        Some("cmd".to_owned())
    }
    #[cfg(not(windows))]
    {
        Some("sh".to_owned())
    }
}

#[tokio::test]
async fn ワークスペースとworktreeとパス境界閉じ込めおよび稼働中削除競合が機能する() {
    let tmp = TempDirGuard::new("ws-wt-confinement");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    let outside_dir = tmp.path.join("outside");
    fs::create_dir_all(&repo_dir).expect("create repo dir");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    init_git_repo(&repo_dir);

    let mock_driver: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        chunks: 10,
        chunk_delay: Duration::from_millis(80),
        ..MockDriverConfig::default()
    }));
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![mock_driver])
        .await
        .expect("start daemon");

    // driver.list に組み込みプリセット + 注入 mock ドライバーが含まれる
    let driver_list: DriverListResult =
        rpc_ok::<Value, _>(daemon.addr, &daemon.token, "driver.list", None).await;
    let driver_ids: Vec<&str> = driver_list
        .drivers
        .iter()
        .map(|d| d.driver_id.as_str())
        .collect();
    assert!(!driver_ids.is_empty());
    if nexum_core::brand::BrandConfig::load().bundle_identifier == "dev.nexum.desktop" {
        assert!(driver_ids.contains(&"acp:codex"));
        assert!(driver_ids.contains(&"claude-cli"));
    }
    assert!(driver_ids.contains(&"mock"));

    // workspace.create / list / update_layout
    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("E2E Repo".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;
    assert!(ws.is_git_repo);
    assert_eq!(ws.name, "E2E Repo");

    // 重複登録は Conflict
    let dup_err = rpc_err(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: None,
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;
    assert_eq!(dup_err, ErrorCode::Conflict);

    let layout_res: WorkspaceUpdateLayoutResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.update_layout",
        Some(WorkspaceUpdateLayoutParams {
            workspace_id: ws.workspace_id.clone(),
            dock_layout_json: r#"{"panels":["chat","terminal"]}"#.to_owned(),
        }),
    )
    .await;
    assert!(layout_res.updated);

    let ws_list: WorkspaceListResult =
        rpc_ok::<Value, _>(daemon.addr, &daemon.token, "workspace.list", None).await;
    assert_eq!(ws_list.workspaces.len(), 1);
    assert_eq!(
        ws_list.workspaces[0].dock_layout_json.as_deref(),
        Some(r#"{"panels":["chat","terminal"]}"#)
    );

    // worktree.create / list
    let wt: WorktreeInfo = rpc_ok(
        daemon.addr,
        &daemon.token,
        "worktree.create",
        Some(WorktreeCreateParams {
            workspace_id: ws.workspace_id.clone(),
            branch: "feature/e2e-wt".to_owned(),
            base_ref: Some("main".to_owned()),
            create_branch: true,
        }),
    )
    .await;
    assert!(!wt.is_main);
    assert_eq!(wt.branch.as_deref(), Some("feature/e2e-wt"));

    let wt_list: WorktreeListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "worktree.list",
        Some(WorktreeListParams {
            workspace_id: ws.workspace_id.clone(),
        }),
    )
    .await;
    assert!(wt_list.worktrees.len() >= 2);

    // 境界外パスでの session.create / pty.create は PathDenied で拒否
    let session_denied = rpc_err(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Denied Session".to_owned()),
            working_dir: Some(outside_dir.to_string_lossy().into_owned()),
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
    assert_eq!(session_denied, ErrorCode::PathDenied);

    let pty_denied = rpc_err(
        daemon.addr,
        &daemon.token,
        "pty.create",
        Some(PtyCreateParams {
            workspace_id: ws.workspace_id.clone(),
            session_id: None,
            cwd: Some(outside_dir.to_string_lossy().into_owned()),
            cols: 80,
            rows: 24,
            shell: test_pty_shell(),
        }),
    )
    .await;
    assert_eq!(pty_denied, ErrorCode::PathDenied);

    // 登録済み worktree 配下での session.create は許可される
    let session: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Worktree Session".to_owned()),
            working_dir: None,
            worktree_path: Some(wt.path.clone()),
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
    assert_eq!(session.worktree_path.as_deref(), Some(wt.path.as_str()));

    // 稼働中セッション存在時の workspace.delete および worktree.remove は Conflict で拒否
    let _turn: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "keep running for conflict test".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let del_during_session = rpc_err(
        daemon.addr,
        &daemon.token,
        "workspace.delete",
        Some(WorkspaceDeleteParams {
            workspace_id: ws.workspace_id.clone(),
        }),
    )
    .await;
    assert_eq!(del_during_session, ErrorCode::Conflict);

    let wt_remove_during_session = rpc_err(
        daemon.addr,
        &daemon.token,
        "worktree.remove",
        Some(WorktreeRemoveParams {
            workspace_id: ws.workspace_id.clone(),
            worktree_path: wt.path.clone(),
            force: false,
        }),
    )
    .await;
    assert_eq!(wt_remove_during_session, ErrorCode::Conflict);

    // セッションを停止した後、稼働中 PTY 存在時も workspace.delete が Conflict で拒否されること
    let stop_res: SessionStopResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.stop",
        Some(SessionStopParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert!(stop_res.stopped);

    let pty: PtyInfo = rpc_ok(
        daemon.addr,
        &daemon.token,
        "pty.create",
        Some(PtyCreateParams {
            workspace_id: ws.workspace_id.clone(),
            session_id: None,
            cwd: Some(wt.path.clone()),
            cols: 80,
            rows: 24,
            shell: test_pty_shell(),
        }),
    )
    .await;

    let del_during_pty = rpc_err(
        daemon.addr,
        &daemon.token,
        "workspace.delete",
        Some(WorkspaceDeleteParams {
            workspace_id: ws.workspace_id.clone(),
        }),
    )
    .await;
    assert_eq!(del_during_pty, ErrorCode::Conflict);

    // PTY を終了させてから worktree.remove と workspace.delete を実行
    let kill_res: PtyKillResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "pty.kill",
        Some(PtyKillParams {
            pty_id: pty.pty_id.clone(),
        }),
    )
    .await;
    assert!(kill_res.killed);

    // PTY プロセス終了反映を待機
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list: PtyListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "pty.list",
            Some(PtyListParams {
                workspace_id: Some(ws.workspace_id.clone()),
            }),
        )
        .await;
        if list.ptys.iter().all(|p| !p.alive) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for PTY exit"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let wt_removed: WorktreeRemoveResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "worktree.remove",
        Some(WorktreeRemoveParams {
            workspace_id: ws.workspace_id.clone(),
            worktree_path: wt.path.clone(),
            force: false,
        }),
    )
    .await;
    assert!(wt_removed.removed);

    let del_ok: WorkspaceDeleteResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.delete",
        Some(WorkspaceDeleteParams {
            workspace_id: ws.workspace_id.clone(),
        }),
    )
    .await;
    assert!(del_ok.deleted);
    // 実ファイルは削除されないこと
    assert!(repo_dir.join("README.md").is_file());

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn 並列2セッションの途中ws切断と再接続で欠損ゼロ重複ゼロ復帰とfts5日英検索が成立する() {
    let tmp = TempDirGuard::new("parallel-replay-fts");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let chunks_per_turn = 8usize;
    let mock_driver: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        chunks: chunks_per_turn,
        chunk_delay: Duration::from_millis(30),
        emit_thought: true,
        emit_tool_call: true,
        ..MockDriverConfig::default()
    }));
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![mock_driver])
        .await
        .expect("start daemon");

    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Parallel Workspace".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let ses_a: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Alpha Session".to_owned()),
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

    let ses_b: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Beta Session".to_owned()),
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

    // WS 接続確立
    let ws_url = format!("ws://{}/ws?token={}", daemon.addr, daemon.token);
    let (mut ws_stream, _) = connect_async(&ws_url).await.expect("connect ws");
    let connected = next_ws_envelope(&mut ws_stream).await;
    assert!(matches!(connected.event, DaemonEvent::Connected { .. }));

    // 2 セッションを並列起動（日本語 3 文字以上・2 文字短語・英語を含むプロンプト）
    let prompt_a = "永続化アーキテクチャと暗号設計について解説してください alpha_token";
    let prompt_b = "並列オーケストレーションの復元検証を実行します beta_signal";

    let (turn_a, turn_b): (SessionSendTurnResult, SessionSendTurnResult) = tokio::join!(
        rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.send_turn",
            Some(SessionSendTurnParams {
                session_id: ses_a.session_id.clone(),
                prompt: prompt_a.to_owned(),
                attachments: None,
                reasoning_effort: None,
            }),
        ),
        rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.send_turn",
            Some(SessionSendTurnParams {
                session_id: ses_b.session_id.clone(),
                prompt: prompt_b.to_owned(),
                attachments: None,
                reasoning_effort: None,
            }),
        )
    );
    assert!(turn_a.accepted_seq_id > 0);
    assert!(turn_b.accepted_seq_id > 0);

    // 最初の数チャンク（TextDelta 3 件）を受信した時点で WS を切断し、ウィンドウ閉鎖（クライアント 0 本）を模擬
    let mut pre_disconnect_envelopes: Vec<WsServerEnvelope> = Vec::new();
    let mut seen_text_deltas = 0usize;
    let mut disconnect_seq_id = 0u64;

    while seen_text_deltas < 3 {
        let env = next_ws_envelope(&mut ws_stream).await;
        if env.seq_id > 0 {
            assert!(
                env.seq_id > disconnect_seq_id,
                "pre-disconnect seq_id must be strictly increasing"
            );
            disconnect_seq_id = env.seq_id;
            if matches!(
                env.event,
                DaemonEvent::AgentEvent {
                    event: NormalizedAgentEvent::TextDelta { .. },
                    ..
                }
            ) {
                seen_text_deltas += 1;
            }
            pre_disconnect_envelopes.push(env);
        }
    }
    assert!(disconnect_seq_id > 0);

    // WS を明示切断してクライアント 0 本状態へ
    let _ = ws_stream.close(None).await;
    drop(ws_stream);

    // クライアント 0 本のままバックグラウンドで両セッションが Idle（完走）になるのを待機
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let list: SessionListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        let both_idle = list.sessions.len() == 2
            && list
                .sessions
                .iter()
                .all(|s| s.status == SessionStatus::Idle);
        if both_idle {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for parallel sessions to finish in background"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // (a) last_seq_id=<切断時seq> で再接続し、ReplayCompleted まで欠損ゼロ・重複ゼロで受信
    let replay_url = format!(
        "ws://{}/ws?token={}&last_seq_id={}",
        daemon.addr, daemon.token, disconnect_seq_id
    );
    let (mut ws_replay, _) = connect_async(&replay_url).await.expect("reconnect ws");
    let reconnected = next_ws_envelope(&mut ws_replay).await;
    let watermark = match reconnected.event {
        DaemonEvent::Connected { current_seq_id, .. } => {
            assert!(current_seq_id > disconnect_seq_id);
            current_seq_id
        }
        other => panic!("expected Connected on reconnect, got: {other:?}"),
    };

    let mut replayed_envelopes: Vec<WsServerEnvelope> = Vec::new();
    let replay_completed_count;
    loop {
        let env = next_ws_envelope(&mut ws_replay).await;
        match env.event {
            DaemonEvent::ReplayCompleted {
                replayed_count,
                up_to_seq_id,
            } => {
                assert_eq!(env.seq_id, 0);
                assert_eq!(up_to_seq_id, watermark);
                replay_completed_count = replayed_count;
                break;
            }
            _ => {
                assert!(env.seq_id > disconnect_seq_id);
                replayed_envelopes.push(env);
            }
        }
    }
    assert_eq!(replay_completed_count, replayed_envelopes.len() as u64);
    assert!(replay_completed_count > 0);
    let _ = ws_replay.close(None).await;

    // 切断前 + 再送分を結合し、seq_id 厳密昇順・重複ゼロ・両セッションの全チャンクと TurnFinished(Completed) を検証
    let mut combined =
        Vec::with_capacity(pre_disconnect_envelopes.len() + replayed_envelopes.len());
    combined.extend(pre_disconnect_envelopes);
    combined.extend(replayed_envelopes);

    let mut seen_seq_ids = HashSet::new();
    let mut prev_seq = 0u64;
    let mut chunks_by_session: HashMap<String, Vec<String>> = HashMap::new();
    let mut finished_by_session: HashMap<String, TurnStopReason> = HashMap::new();

    for env in &combined {
        assert!(
            env.seq_id > prev_seq,
            "seq_id must be strictly increasing: prev={prev_seq}, cur={}",
            env.seq_id
        );
        assert!(
            seen_seq_ids.insert(env.seq_id),
            "duplicate seq_id detected: {}",
            env.seq_id
        );
        prev_seq = env.seq_id;

        if let DaemonEvent::AgentEvent { session_id, event } = &env.event {
            match event {
                NormalizedAgentEvent::TextDelta { delta, .. } => {
                    chunks_by_session
                        .entry(session_id.clone())
                        .or_default()
                        .push(delta.clone());
                }
                NormalizedAgentEvent::TurnFinished { stop_reason, .. } => {
                    finished_by_session.insert(session_id.clone(), *stop_reason);
                }
                _ => {}
            }
        }
    }

    let expected_text_for = |prompt: &str| -> String {
        let mut s = String::new();
        for idx in 0..chunks_per_turn {
            if idx + 1 == chunks_per_turn {
                s.push_str(&format!(
                    "[chunk {}/{}] {}",
                    idx + 1,
                    chunks_per_turn,
                    prompt
                ));
            } else {
                s.push_str(&format!("[chunk {}/{}] ", idx + 1, chunks_per_turn));
            }
        }
        s
    };

    for (ses_id, prompt) in [(&ses_a.session_id, prompt_a), (&ses_b.session_id, prompt_b)] {
        let chunks = chunks_by_session
            .get(ses_id)
            .unwrap_or_else(|| panic!("missing text chunks for session {ses_id}"));
        assert_eq!(chunks.len(), chunks_per_turn);
        assert_eq!(chunks.concat(), expected_text_for(prompt));
        assert_eq!(
            finished_by_session.get(ses_id),
            Some(&TurnStopReason::Completed)
        );
    }

    // (b) Stage 2 WebView 再生成模擬: session.events RPC で両セッションの履歴が欠損ゼロで復元できること
    for (ses_id, prompt) in [(&ses_a.session_id, prompt_a), (&ses_b.session_id, prompt_b)] {
        let history: SessionEventsResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.events",
            Some(SessionEventsParams {
                session_id: ses_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(500),
            }),
        )
        .await;
        assert!(!history.has_more);
        let restored_text: String = history
            .events
            .iter()
            .filter_map(|e| match &e.event {
                NormalizedAgentEvent::TextDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(restored_text, expected_text_for(prompt));
        assert!(history.events.iter().any(|e| matches!(
            e.event,
            NormalizedAgentEvent::TurnFinished {
                stop_reason: TurnStopReason::Completed,
                ..
            }
        )));
    }

    // (c) FTS5 横断全文検索（日本語 3 文字以上・日本語 2 文字短語・英語）
    let jp3_hits: SessionSearchResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.search",
        Some(SessionSearchParams {
            workspace_id: Some(ws.workspace_id.clone()),
            query: "アーキテクチャ".to_owned(),
            limit: Some(20),
        }),
    )
    .await;
    assert!(
        jp3_hits
            .hits
            .iter()
            .any(|h| h.session_id == ses_a.session_id && h.role == "user")
    );
    assert!(
        jp3_hits
            .hits
            .iter()
            .any(|h| h.session_id == ses_a.session_id && h.role == "assistant")
    );

    let jp2_hits: SessionSearchResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.search",
        Some(SessionSearchParams {
            workspace_id: Some(ws.workspace_id.clone()),
            query: "暗号".to_owned(),
            limit: Some(20),
        }),
    )
    .await;
    assert!(
        jp2_hits
            .hits
            .iter()
            .any(|h| h.session_id == ses_a.session_id)
    );

    let en_hits: SessionSearchResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.search",
        Some(SessionSearchParams {
            workspace_id: None,
            query: "beta_signal".to_owned(),
            limit: Some(20),
        }),
    )
    .await;
    assert!(
        en_hits
            .hits
            .iter()
            .any(|h| h.session_id == ses_b.session_id && h.role == "assistant")
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn バイナリpty_wsのセキュリティ検証とスクロールバック復帰およびresizeとexited通知が動作する()
{
    let tmp = TempDirGuard::new("pty-ws");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let daemon = start_daemon_with_drivers(server_config(data_dir), Vec::new())
        .await
        .expect("start daemon");

    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("PTY Workspace".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let pty: PtyInfo = rpc_ok(
        daemon.addr,
        &daemon.token,
        "pty.create",
        Some(PtyCreateParams {
            workspace_id: ws.workspace_id.clone(),
            session_id: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: test_pty_shell(),
        }),
    )
    .await;

    // 1. 未認証 -> 401
    let unauth_url = format!("ws://{}/ws/pty/{}", daemon.addr, pty.pty_id);
    let err_401 = connect_async(&unauth_url)
        .await
        .expect_err("unauth pty ws must fail");
    assert!(format!("{err_401}").contains("401"), "got: {err_401}");

    // 2. 不正 Origin -> 403
    let auth_url = format!(
        "ws://{}/ws/pty/{}?token={}",
        daemon.addr, pty.pty_id, daemon.token
    );
    let mut bad_origin_req = auth_url.clone().into_client_request().expect("req");
    bad_origin_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    let err_403 = connect_async(bad_origin_req)
        .await
        .expect_err("disallowed origin pty ws must fail");
    assert!(format!("{err_403}").contains("403"), "got: {err_403}");

    // 3. 未知 ID -> 404
    let unknown_url = format!(
        "ws://{}/ws/pty/pty_does_not_exist?token={}",
        daemon.addr, daemon.token
    );
    let err_404 = connect_async(&unknown_url)
        .await
        .expect_err("unknown pty id must fail");
    assert!(format!("{err_404}").contains("404"), "got: {err_404}");

    // 4. 正規接続でコマンド入力 -> 評価出力確認 -> WS 切断（Windows ConPTY の DSR 問い合わせにも対応）
    let (mut pty_ws, _) = connect_async(&auth_url).await.expect("connect pty ws");
    let marker = "NEXUM_PTY_SCROLLBACK_MARKER_42";
    let cmd_bytes: Vec<u8> = match pty.shell.as_str() {
        "pwsh" | "powershell" => {
            "Write-Output (\"NEXUM_PTY_SCROLLBACK_\" + \"MARKER_42\")\r\n".into()
        }
        "cmd" => "echo NEXUM_PTY_SCROLLBACK_%COMPUTERNAME:~0,0%MARKER_42\r\n".into(),
        _ => "printf '%s%s\\n' NEXUM_PTY_SCROLLBACK_ MARKER_42\n".into(),
    };

    pty_ws
        .send(WsMessage::Binary(cmd_bytes.clone().into()))
        .await
        .expect("send pty input");

    let mut captured = Vec::new();
    let mut dsr_replied = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), pty_ws.next()).await {
            Ok(Some(Ok(WsMessage::Binary(chunk)))) => {
                captured.extend_from_slice(&chunk);
                if !dsr_replied && captured.windows(4).any(|w| w == b"\x1b[6n") {
                    dsr_replied = true;
                    let _ = pty_ws
                        .send(WsMessage::Binary(b"\x1b[1;1R".to_vec().into()))
                        .await;
                    let _ = pty_ws
                        .send(WsMessage::Binary(cmd_bytes.clone().into()))
                        .await;
                }
                if String::from_utf8_lossy(&captured).contains(marker) {
                    break;
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(None) | Ok(Some(Err(_))) => break,
            Err(_) => {}
        }
    }
    assert!(
        String::from_utf8_lossy(&captured).contains(marker),
        "expected PTY output to contain marker, got ({} bytes): {:?}",
        captured.len(),
        String::from_utf8_lossy(&captured)
    );

    // WS 切断
    let _ = pty_ws.close(None).await;
    drop(pty_ws);

    // 5. 再接続直後の先頭 Binary フレーム（スクロールバック）に前回の出力が含まれること
    let (mut pty_ws2, _) = connect_async(&auth_url).await.expect("reconnect pty ws");
    let first_frame = tokio::time::timeout(Duration::from_secs(5), pty_ws2.next())
        .await
        .expect("scrollback frame timeout")
        .expect("stream item")
        .expect("ws frame");
    let scrollback_bytes = match first_frame {
        WsMessage::Binary(bytes) => bytes,
        other => panic!("expected first frame to be Binary scrollback, got: {other:?}"),
    };
    assert!(
        String::from_utf8_lossy(&scrollback_bytes).contains(marker),
        "scrollback must contain previous output marker"
    );

    // 6. Text resize フレーム送信 -> pty.list に反映されること
    let resize_text = serde_json::to_string(&PtyWsClientControl::Resize {
        cols: 120,
        rows: 40,
    })
    .expect("serialize resize");
    pty_ws2
        .send(WsMessage::Text(resize_text.into()))
        .await
        .expect("send resize frame");

    let resize_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let list: PtyListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "pty.list",
            Some(PtyListParams {
                workspace_id: Some(ws.workspace_id.clone()),
            }),
        )
        .await;
        if let Some(info) = list.ptys.iter().find(|p| p.pty_id == pty.pty_id)
            && info.cols == 120
            && info.rows == 40
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < resize_deadline,
            "timed out waiting for PTY resize reflection"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 7. pty.kill -> Text Exited フレームを受信すること
    let kill_res: PtyKillResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "pty.kill",
        Some(PtyKillParams {
            pty_id: pty.pty_id.clone(),
        }),
    )
    .await;
    assert!(kill_res.killed);

    let mut saw_exited = false;
    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < exit_deadline {
        match tokio::time::timeout(Duration::from_millis(500), pty_ws2.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                let ctrl: PtyWsServerControl =
                    serde_json::from_str(&text).expect("parse PtyWsServerControl");
                if matches!(ctrl, PtyWsServerControl::Exited { .. }) {
                    saw_exited = true;
                    break;
                }
            }
            Ok(Some(Ok(WsMessage::Binary(_)))) => {}
            Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => break,
            Ok(Some(Ok(_))) => {}
            Err(_) => {}
        }
    }
    assert!(
        saw_exited,
        "expected Exited text control frame after pty.kill"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn デーモン再起動時のrunningセッションリカバリとseq_id継続およびグレースフル終了が動作する() {
    let tmp = TempDirGuard::new("restart-recovery-shutdown");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    // 1 回目の起動: ワークスペース・セッション作成＆1 ターン実行して seq_id 水位を進める
    let mock1: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        chunks: 2,
        chunk_delay: Duration::from_millis(10),
        ..MockDriverConfig::default()
    }));
    let daemon1 = start_daemon_with_drivers(server_config(data_dir.clone()), vec![mock1])
        .await
        .expect("start daemon1");

    let ws: WorkspaceRecord = rpc_ok(
        daemon1.addr,
        &daemon1.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Recovery Workspace".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        daemon1.addr,
        &daemon1.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Recovery Session".to_owned()),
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

    let _turn1: SessionSendTurnResult = rpc_ok(
        daemon1.addr,
        &daemon1.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "initial turn before simulated crash".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    // 完了待機
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list: SessionListResult = rpc_ok(
            daemon1.addr,
            &daemon1.token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if list
            .sessions
            .first()
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    daemon1.request_shutdown();
    daemon1.wait().await.expect("daemon1 shutdown");

    // 異常終了を模擬: daemon1 完全終了後の確定 seq_id を取得し、DB 上のセッション状態を強制的に running に書き換える
    let max_seq_before_restart = {
        let storage = SqliteStorage::open(data_dir.join("state.db"))
            .await
            .expect("open state.db");
        let max_seq = storage
            .current_max_seq_id()
            .await
            .expect("current_max_seq_id");
        assert!(max_seq > 0);
        let updated = storage
            .update_session_status(
                &session.session_id,
                SessionStatus::Running,
                None,
                unix_time_ms(),
            )
            .await
            .expect("force running status");
        assert!(updated);
        storage.close().await;
        max_seq
    };

    // 2 回目の起動（同一 data_dir）: 起動時リカバリ & seq_id 単調継続を検証
    let mock2: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        chunks: 20,
        chunk_delay: Duration::from_millis(50),
        ..MockDriverConfig::default()
    }));
    let daemon2 = start_daemon_with_drivers(server_config(data_dir.clone()), vec![mock2])
        .await
        .expect("start daemon2");
    let token_path = daemon2.token_path.clone();
    let runtime_info_path = daemon2.runtime_info_path.clone();

    let list_after_restart: SessionListResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "session.list",
        Some(SessionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            project_id: None,
            include_completed: None,
        }),
    )
    .await;
    assert_eq!(list_after_restart.sessions.len(), 1);
    assert_eq!(list_after_restart.sessions[0].status, SessionStatus::Idle);
    assert!(list_after_restart.sessions[0].last_error.is_some());

    // 再起動直後の最高水位が一致していること
    let ws_url2 = format!("ws://{}/ws?token={}", daemon2.addr, daemon2.token);
    let (mut ws2, _) = connect_async(&ws_url2).await.expect("connect ws2");
    let conn2 = next_ws_envelope(&mut ws2).await;
    let seq_after_restart = match conn2.event {
        DaemonEvent::Connected { current_seq_id, .. } => current_seq_id,
        other => panic!("expected Connected, got: {other:?}"),
    };
    assert_eq!(seq_after_restart, max_seq_before_restart);
    let _ = ws2.close(None).await;

    // 新規ターン送信で seq_id が前回最高水位から単調増加すること
    let turn2: SessionSendTurnResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "turn after restart for graceful shutdown test".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    assert!(turn2.accepted_seq_id > max_seq_before_restart);

    // 稼働中 PTY も起動した状態で system.shutdown を実行し、クリーン終了と稼働ファイル削除を検証
    let _pty: PtyInfo = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "pty.create",
        Some(PtyCreateParams {
            workspace_id: ws.workspace_id.clone(),
            session_id: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: test_pty_shell(),
        }),
    )
    .await;

    let shutdown_res: SystemShutdownResult =
        rpc_ok::<Value, _>(daemon2.addr, &daemon2.token, "system.shutdown", None).await;
    assert!(shutdown_res.shutting_down);

    tokio::time::timeout(Duration::from_secs(10), daemon2.wait())
        .await
        .expect("graceful shutdown timed out")
        .expect("daemon2 exited with error");

    assert!(!runtime_info_path.exists(), "daemon.json must be removed");
    assert!(!token_path.exists(), "daemon.token must be removed");
}

// -----------------------------------------------------------------------------
// M1-6 重点反証・ブロッカー回帰テスト群
// -----------------------------------------------------------------------------

fn test_driver_capabilities() -> DriverCapabilities {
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

fn test_driver_availability() -> DriverAvailability {
    DriverAvailability {
        available: true,
        resolved_command: Some("builtin:test".to_owned()),
        reason: None,
    }
}

struct CrashOnceDriver {
    start_count: Arc<AtomicUsize>,
}

struct CrashOnceLiveSession {
    crash_without_finish: bool,
    event_tx: tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<NormalizedAgentEvent>>>,
}

impl LiveSession for CrashOnceLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let tx = self.event_tx.lock().await.take().ok_or_else(|| {
                DriverError::InvalidState("event channel already closed".to_owned())
            })?;
            let crash = self.crash_without_finish;
            tokio::spawn(async move {
                if crash {
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id,
                            delta: "partial_crash_marker_9911".to_owned(),
                        })
                        .await;
                    // TurnFinished を送らずに event_tx を drop して異常終了を模擬する
                    drop(tx);
                } else {
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id.clone(),
                            delta: "recovered_turn_ok_7788".to_owned(),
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
        Box::pin(async move {
            let _ = self.event_tx.lock().await.take();
            Ok(())
        })
    }
}

impl AgentDriver for CrashOnceDriver {
    fn driver_id(&self) -> &str {
        "crash-once"
    }

    fn display_name(&self) -> &str {
        "Crash Once Test Driver"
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
        event_tx: tokio::sync::mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async move {
            let attempt = self.start_count.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(CrashOnceLiveSession {
                crash_without_finish: attempt == 0,
                event_tx: tokio::sync::Mutex::new(Some(event_tx)),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn live_session異常終了時にrunning永久スタックせずerror遷移とfts5保存および再起動が成立する()
{
    let tmp = TempDirGuard::new("abnormal-exit-recovery");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let start_count = Arc::new(AtomicUsize::new(0));
    let driver: Arc<dyn AgentDriver> = Arc::new(CrashOnceDriver {
        start_count: Arc::clone(&start_count),
    });
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![driver])
        .await
        .expect("start daemon");

    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Crash Recovery WS".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "crash-once".to_owned(),
            title: Some("Crash Session".to_owned()),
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

    // 1 回目のターン: TextDelta 後に TurnFinished なしでチャネルクローズされる
    let _turn1: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "trigger abnormal exit".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    // Running 永久スタックせず Error へ遷移すること
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list: SessionListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if let Some(s) = list.sessions.first()
            && s.status == SessionStatus::Error
        {
            assert!(
                s.last_error.is_some(),
                "last_error must be populated on abnormal exit"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session remained stuck instead of transitioning to Error"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 異常終了前の部分応答が FTS5 検索可能であること
    let hits: SessionSearchResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.search",
        Some(SessionSearchParams {
            workspace_id: Some(ws.workspace_id.clone()),
            query: "partial_crash_marker_9911".to_owned(),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        hits.hits
            .iter()
            .any(|h| h.session_id == session.session_id && h.role == "assistant"),
        "partial assistant response must be indexed in FTS5 on abnormal exit"
    );

    // 死骸エントリが除去されており、次回 send_turn で新しい LiveSession が再起動して完走できること
    let _turn2: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "recover on second turn".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    assert_eq!(start_count.load(Ordering::SeqCst), 2);

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list: SessionListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if list
            .sessions
            .first()
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "restarted session did not reach Idle"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

struct StopRaceDriver;

struct StopRaceLiveSession {
    event_tx: tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<NormalizedAgentEvent>>>,
    active_turn_id: tokio::sync::Mutex<Option<String>>,
}

impl LiveSession for StopRaceLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            *self.active_turn_id.lock().await = Some(input.turn_id.clone());
            if let Some(tx) = self.event_tx.lock().await.clone() {
                let _ = tx
                    .send(NormalizedAgentEvent::TextDelta {
                        turn_id: input.turn_id,
                        delta: "running_before_stop".to_owned(),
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
            // shutdown 直前に TurnFinished(Cancelled) を送出してコンシューマとの競合を再現する
            let turn_id = self.active_turn_id.lock().await.take();
            let tx = self.event_tx.lock().await.take();
            if let (Some(turn_id), Some(tx)) = (turn_id, tx) {
                let _ = tx
                    .send(NormalizedAgentEvent::TurnFinished {
                        turn_id,
                        stop_reason: TurnStopReason::Cancelled,
                    })
                    .await;
                drop(tx);
            }
            Ok(())
        })
    }
}

impl AgentDriver for StopRaceDriver {
    fn driver_id(&self) -> &str {
        "stop-race"
    }

    fn display_name(&self) -> &str {
        "Stop Race Test Driver"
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
        event_tx: tokio::sync::mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async move {
            Ok(Arc::new(StopRaceLiveSession {
                event_tx: tokio::sync::Mutex::new(Some(event_tx)),
                active_turn_id: tokio::sync::Mutex::new(None),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn session_stop実行時にコンシューマ競合でidle上書きされずstoppedに収束する() {
    let tmp = TempDirGuard::new("stop-race");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let driver: Arc<dyn AgentDriver> = Arc::new(StopRaceDriver);
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![driver])
        .await
        .expect("start daemon");

    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Stop Race WS".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "stop-race".to_owned(),
            title: Some("Stop Race Session".to_owned()),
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

    let _turn: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "start long running turn".to_owned(),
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
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert!(stop_res.stopped);

    // コンシューマ遅延による後追い Idle 上書きが発生しないことを時間経過後も確認
    tokio::time::sleep(Duration::from_millis(120)).await;
    let list: SessionListResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.list",
        Some(SessionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            project_id: None,
            include_completed: None,
        }),
    )
    .await;
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(
        list.sessions[0].status,
        SessionStatus::Stopped,
        "session status must remain Stopped after session.stop"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

struct SlowStartCountingDriver {
    start_count: Arc<AtomicUsize>,
}

struct SlowTurnLiveSession {
    event_tx: tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<NormalizedAgentEvent>>>,
}

impl LiveSession for SlowTurnLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let tx = self.event_tx.lock().await.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if let Some(tx) = tx {
                    let _ = tx
                        .send(NormalizedAgentEvent::TextDelta {
                            turn_id: input.turn_id.clone(),
                            delta: "serialized_ok".to_owned(),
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
        Box::pin(async move {
            let _ = self.event_tx.lock().await.take();
            Ok(())
        })
    }
}

impl AgentDriver for SlowStartCountingDriver {
    fn driver_id(&self) -> &str {
        "slow-start"
    }

    fn display_name(&self) -> &str {
        "Slow Start Counting Driver"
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
        event_tx: tokio::sync::mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async move {
            self.start_count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(Arc::new(SlowTurnLiveSession {
                event_tx: tokio::sync::Mutex::new(Some(event_tx)),
            }) as Arc<dyn LiveSession>)
        })
    }
}

#[tokio::test]
async fn 同一セッションへの同時send_turnが直列化され二重起動せず片方成功もう片方conflictになる() {
    let tmp = TempDirGuard::new("concurrent-send-turn");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    let start_count = Arc::new(AtomicUsize::new(0));
    let driver: Arc<dyn AgentDriver> = Arc::new(SlowStartCountingDriver {
        start_count: Arc::clone(&start_count),
    });
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![driver])
        .await
        .expect("start daemon");

    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Concurrent Turn WS".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "slow-start".to_owned(),
            title: Some("Serialized Session".to_owned()),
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

    let params1 = serde_json::to_value(SessionSendTurnParams {
        session_id: session.session_id.clone(),
        prompt: "concurrent prompt 1".to_owned(),
        attachments: None,
        reasoning_effort: None,
    })
    .expect("serialize params1");
    let params2 = serde_json::to_value(SessionSendTurnParams {
        session_id: session.session_id.clone(),
        prompt: "concurrent prompt 2".to_owned(),
        attachments: None,
        reasoning_effort: None,
    })
    .expect("serialize params2");

    let (resp1, resp2) = tokio::join!(
        rpc_raw(
            daemon.addr,
            &daemon.token,
            "session.send_turn",
            Some(params1)
        ),
        rpc_raw(
            daemon.addr,
            &daemon.token,
            "session.send_turn",
            Some(params2)
        ),
    );

    assert_eq!(
        start_count.load(Ordering::SeqCst),
        1,
        "start_session must be called exactly once for concurrent send_turn on the same session"
    );

    let ok_count = [&resp1, &resp2]
        .iter()
        .filter(|r| r.error.is_none() && r.result.is_some())
        .count();
    let err_codes: Vec<ErrorCode> = [&resp1, &resp2]
        .iter()
        .filter_map(|r| r.error.as_ref().map(|e| e.code))
        .collect();

    assert_eq!(ok_count, 1, "exactly one concurrent send_turn must succeed");
    assert_eq!(
        err_codes,
        vec![ErrorCode::Conflict],
        "the second concurrent send_turn must fail with Conflict"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn session_createのworktree_pathとworking_dir不整合がpath_deniedで拒否される() {
    let tmp = TempDirGuard::new("worktree-workdir-consistency");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    let non_wt_subdir = repo_dir.join("regular-subdir");
    fs::create_dir_all(&non_wt_subdir).expect("create repo and subdir");
    init_git_repo(&repo_dir);

    let mock_driver: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        chunks: 2,
        chunk_delay: Duration::from_millis(10),
        ..MockDriverConfig::default()
    }));
    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![mock_driver])
        .await
        .expect("start daemon");

    let ws: WorkspaceRecord = rpc_ok(
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("WT Validation WS".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let wt: WorktreeInfo = rpc_ok(
        daemon.addr,
        &daemon.token,
        "worktree.create",
        Some(WorktreeCreateParams {
            workspace_id: ws.workspace_id.clone(),
            branch: "feature/wt-check".to_owned(),
            base_ref: Some("main".to_owned()),
            create_branch: true,
        }),
    )
    .await;

    // 1. ワークスペース配下の非 worktree サブディレクトリを worktree_path に偽装 -> PathDenied
    let fake_wt_err = rpc_err(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Fake WT".to_owned()),
            working_dir: None,
            worktree_path: Some(non_wt_subdir.to_string_lossy().into_owned()),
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
    assert_eq!(fake_wt_err, ErrorCode::PathDenied);

    // 2. worktree_path = A に対し working_dir = main root (worktree A 外) -> PathDenied
    let mismatched_wd_err = rpc_err(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Mismatched WD".to_owned()),
            working_dir: Some(repo_dir.to_string_lossy().into_owned()),
            worktree_path: Some(wt.path.clone()),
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
    assert_eq!(mismatched_wd_err, ErrorCode::PathDenied);

    // 3. worktree_path = A 配下のサブディレクトリを working_dir に指定 -> 許可される
    let wt_subdir = PathBuf::from(&wt.path).join("nested");
    fs::create_dir_all(&wt_subdir).expect("create nested dir in worktree");
    let valid_session: SessionSummary = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Valid WT Subdir".to_owned()),
            working_dir: Some(wt_subdir.to_string_lossy().into_owned()),
            worktree_path: Some(wt.path.clone()),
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
    assert_eq!(
        valid_session.worktree_path.as_deref(),
        Some(wt.path.as_str())
    );

    // アイドル LiveSession が常駐していても worktree.remove 前に自動回収され削除成功すること
    let _turn: SessionSendTurnResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: valid_session.session_id.clone(),
            prompt: "quick idle turn in worktree".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let list: SessionListResult = rpc_ok(
            daemon.addr,
            &daemon.token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if list
            .sessions
            .first()
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let removed: WorktreeRemoveResult = rpc_ok(
        daemon.addr,
        &daemon.token,
        "worktree.remove",
        Some(WorktreeRemoveParams {
            workspace_id: ws.workspace_id.clone(),
            worktree_path: wt.path.clone(),
            force: true,
        }),
    )
    .await;
    assert!(removed.removed);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn r3_再起動時に未終了ターンがfts補完と連続seq_idのturn_finished_errorで復旧する() {
    let tmp = TempDirGuard::new("restart-unfinished-turn-recovery");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");

    // 1. 1 回目の起動でワークスペースとセッションを作成して終了
    let mock1: Arc<dyn AgentDriver> = Arc::new(MockDriver::default());
    let daemon1 = start_daemon_with_drivers(server_config(data_dir.clone()), vec![mock1])
        .await
        .expect("start daemon1");
    let ws: WorkspaceRecord = rpc_ok(
        daemon1.addr,
        &daemon1.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Unfinished Recovery WS".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;
    let session: SessionSummary = rpc_ok(
        daemon1.addr,
        &daemon1.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Unfinished Turn Session".to_owned()),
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
    daemon1.request_shutdown();
    daemon1.wait().await.expect("daemon1 shutdown");

    // 2. クラッシュ直前の未終了ターン状態（running + active_turn_id + text_delta 蓄積済み）を DB へ模擬
    let prev_max_seq = {
        let storage = SqliteStorage::open(data_dir.join("state.db"))
            .await
            .expect("open state.db");
        let base_seq = storage.current_max_seq_id().await.expect("max seq") + 1;
        let delta_ev = nexum_contracts::PersistedSessionEvent {
            seq_id: base_seq,
            session_id: session.session_id.clone(),
            turn_id: Some("turn_crashed_r3".to_owned()),
            event: NormalizedAgentEvent::TextDelta {
                turn_id: "turn_crashed_r3".to_owned(),
                delta: "CRASH_PARTIAL_FTS_TOKEN_R3".to_owned(),
            },
            created_at_ms: unix_time_ms(),
        };
        let delta_env = WsServerEnvelope {
            seq_id: base_seq,
            timestamp_ms: delta_ev.created_at_ms,
            event: DaemonEvent::AgentEvent {
                session_id: session.session_id.clone(),
                event: delta_ev.event.clone(),
            },
        };
        storage
            .append_session_event_with_replay(&delta_ev, &delta_env)
            .await
            .expect("append text delta");
        storage
            .update_session_status(
                &session.session_id,
                SessionStatus::Running,
                None,
                unix_time_ms(),
            )
            .await
            .expect("set running");
        storage
            .set_session_active_turn(&session.session_id, Some("turn_crashed_r3"), unix_time_ms())
            .await
            .expect("set active_turn_id");
        storage.close().await;
        base_seq
    };

    // 3. 2 回目の起動: 未終了ターンが FTS 補完 + 連続 seq_id の TurnFinished(Error) + SessionStatus::Error へ復旧
    let mock2: Arc<dyn AgentDriver> = Arc::new(MockDriver::default());
    let daemon2 = start_daemon_with_drivers(server_config(data_dir.clone()), vec![mock2])
        .await
        .expect("start daemon2");

    let list_after: SessionListResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "session.list",
        Some(SessionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            project_id: None,
            include_completed: None,
        }),
    )
    .await;
    assert_eq!(list_after.sessions.len(), 1);
    assert_eq!(list_after.sessions[0].status, SessionStatus::Error);

    let events_res: SessionEventsResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "session.events",
        Some(SessionEventsParams {
            session_id: session.session_id.clone(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(50),
        }),
    )
    .await;
    let tf = events_res
        .events
        .iter()
        .find(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: TurnStopReason::Error,
                } if turn_id == "turn_crashed_r3"
            )
        })
        .expect("TurnFinished(Error) must be synthesized");
    assert_eq!(tf.seq_id, prev_max_seq + 1);

    // FTS 検索でクラッシュ前の蓄積済み text_delta がヒットすること
    let search_res: SessionSearchResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "session.search",
        Some(SessionSearchParams {
            query: "CRASH_PARTIAL_FTS_TOKEN_R3".to_owned(),
            workspace_id: Some(ws.workspace_id.clone()),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        search_res
            .hits
            .iter()
            .any(|h| h.session_id == session.session_id),
        "accumulated text_delta must be flushed to FTS on startup recovery"
    );

    daemon2.request_shutdown();
    daemon2.wait().await.expect("daemon2 shutdown");
}
