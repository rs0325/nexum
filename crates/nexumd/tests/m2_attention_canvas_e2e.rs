//! M2-5 E2E 統合テスト（AttentionInbox オーケストレーション・Visual Workflow Canvas・
//! Worktree Diff・実サブプロセス ACP 承認ブリッジ・シークレット平文非保存バイナリスキャン）。
//!
//! 実外部 LLM・外部ネットワーク・商用 CLI を一切呼ばず、決定論的 `MockDriver` および
//! `mock_agent_cli.rs`（実サブプロセス `AcpDriver`）のみで全要件を自動検証する。

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use nexum_contracts::{
    AttentionDecision, AttentionDismissParams, AttentionDismissResult, AttentionItem,
    AttentionKind, AttentionListParams, AttentionListResult, AttentionResolveParams,
    AttentionResolveResult, AttentionStatus, CanvasGetGraphParams, CanvasGetGraphResult,
    CanvasPosition, CanvasSaveLayoutParams, CanvasSaveLayoutResult, CanvasViewport, DaemonEvent,
    ErrorCode, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, NormalizedAgentEvent,
    SessionCreateParams, SessionEventsParams, SessionEventsResult, SessionListParams,
    SessionListResult, SessionSendTurnParams, SessionSendTurnResult, SessionStatus,
    SessionStopParams, SessionSummary, SystemShutdownResult, TurnStopReason, WorkflowEdgeKind,
    WorkflowNodeTone, WorkspaceCreateParams, WorkspaceRecord, WorktreeCreateParams,
    WorktreeDiffParams, WorktreeDiffResult, WorktreeInfo, WsServerEnvelope,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_drivers::acp::AcpDriver;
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
static MOCK_CLI_BIN: OnceLock<PathBuf> = OnceLock::new();

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexumd-m2-e2e-{}-{}-{seq}",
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

fn mock_cli_binary() -> &'static Path {
    MOCK_CLI_BIN
        .get_or_init(|| {
            let src = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("nexum-drivers")
                .join("tests")
                .join("fixtures")
                .join("mock_agent_cli.rs");
            let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("nexumd-m2-mock-cli-{}", std::process::id()));
            fs::create_dir_all(&out_dir).expect("create target tmpdir for mock cli");
            let bin_name = if cfg!(windows) {
                "mock_agent_cli.exe"
            } else {
                "mock_agent_cli"
            };
            let out_bin = out_dir.join(bin_name);
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
            let output = Command::new(&rustc)
                .arg("--edition")
                .arg("2021")
                .arg(&src)
                .arg("-o")
                .arg(&out_bin)
                .output()
                .expect("failed to invoke rustc for mock_agent_cli");
            assert!(
                output.status.success(),
                "rustc failed to compile mock_agent_cli.rs:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            out_bin
        })
        .as_path()
}

fn server_config(data_dir: PathBuf) -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    }
}

fn fast_mock_driver() -> Arc<MockDriver> {
    Arc::new(MockDriver::with_config(MockDriverConfig {
        driver_id: "mock".to_owned(),
        display_name: "Mock Agent".to_owned(),
        chunks: 2,
        chunk_delay: Duration::from_millis(5),
        emit_thought: false,
        ..MockDriverConfig::default()
    }))
}

async fn rpc_raw_with_body(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> (JsonRpcResponse, String) {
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
    let parsed: JsonRpcResponse = serde_json::from_str(body).expect("parse JsonRpcResponse");
    (parsed, body.to_owned())
}

async fn rpc_raw(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> JsonRpcResponse {
    rpc_raw_with_body(addr, token, method, params).await.0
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
    last_seq_id: Option<u64>,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = match last_seq_id {
        Some(seq) => format!("ws://{addr}/ws?token={token}&last_seq_id={seq}"),
        None => format!("ws://{addr}/ws?token={token}"),
    };
    let mut req = url.into_client_request().expect("build ws request");
    req.headers_mut()
        .insert("Origin", HeaderValue::from_static("http://127.0.0.1:5173"));
    let (ws, _resp) = connect_async(req).await.expect("connect ws");
    ws
}

async fn next_ws_envelope_with_raw(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> (WsServerEnvelope, String) {
    let item = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("ws recv timed out")
        .expect("ws stream ended")
        .expect("ws frame error");
    match item {
        WsMessage::Text(text) => {
            let raw = text.to_string();
            let env = serde_json::from_str(&raw).expect("parse WsServerEnvelope");
            (env, raw)
        }
        other => panic!("expected text WS frame, got: {other:?}"),
    }
}

async fn next_ws_envelope(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> WsServerEnvelope {
    next_ws_envelope_with_raw(ws).await.0
}

async fn wait_for_pending_attentions(
    addr: SocketAddr,
    token: &str,
    workspace_id: &str,
    expected_count: usize,
) -> Vec<AttentionItem> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let list: AttentionListResult = rpc_ok(
            addr,
            token,
            "attention.list",
            Some(AttentionListParams {
                workspace_id: Some(workspace_id.to_owned()),
                session_id: None,
                status: Some(AttentionStatus::Pending),
                limit: None,
            }),
        )
        .await;
        if list.items.len() >= expected_count {
            return list.items;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected_count} pending attentions, got {}",
            list.items.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_sessions_status(
    addr: SocketAddr,
    token: &str,
    workspace_id: &str,
    session_ids: &[&str],
    expected_status: SessionStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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
        let all_match = session_ids.iter().all(|sid| {
            list.sessions
                .iter()
                .find(|s| s.session_id == *sid)
                .is_some_and(|s| s.status == expected_status)
        });
        if all_match {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for sessions {session_ids:?} to reach {expected_status:?}; current: {:?}",
            list.sessions
                .iter()
                .map(|s| (&s.session_id, s.status))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
    fs::write(dir.join("README.md"), "# test repo\nline 1\n").expect("write README");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_files_recursive(&path, out);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
}

#[tokio::test]
async fn 並列待機と優先度ソートと回答再開と二重解決競合およびws欠損ゼロ復帰が機能する() {
    let tmp = TempDirGuard::new("parallel-attention-ws");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    let other_dir = tmp.path.join("other");
    fs::create_dir_all(&repo_dir).expect("create repo dir");
    fs::create_dir_all(&other_dir).expect("create other dir");

    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![fast_mock_driver()])
        .await
        .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws1: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-main".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;
    let ws2: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ws-other".to_owned()),
            root_path: other_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let make_session =
        |workspace_id: &str, title: &str, parent_session_id: Option<String>| SessionCreateParams {
            workspace_id: Some(workspace_id.to_owned()),
            driver_id: "mock".to_owned(),
            title: Some(title.to_owned()),
            working_dir: None,
            worktree_path: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            parent_session_id,
            harness_name: None,
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        };

    let sess_a: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(make_session(&ws1.workspace_id, "Parent A", None)),
    )
    .await;
    let sess_a1: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(make_session(
            &ws1.workspace_id,
            "Child A1",
            Some(sess_a.session_id.clone()),
        )),
    )
    .await;
    let sess_a2: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(make_session(
            &ws1.workspace_id,
            "Child A2",
            Some(sess_a.session_id.clone()),
        )),
    )
    .await;
    let sess_b: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(make_session(&ws1.workspace_id, "Independent B", None)),
    )
    .await;
    let sess_c: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(make_session(&ws1.workspace_id, "Independent C", None)),
    )
    .await;

    // 不正な parent_session_id の検証（不在: NotFound、別ワークスペース: InvalidParams）
    assert_eq!(
        rpc_err(
            addr,
            &token,
            "session.create",
            Some(make_session(
                &ws1.workspace_id,
                "Bad Parent",
                Some("ses_nonexistent".to_owned()),
            )),
        )
        .await,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            addr,
            &token,
            "session.create",
            Some(make_session(
                &ws2.workspace_id,
                "Cross WS Child",
                Some(sess_a.session_id.clone()),
            )),
        )
        .await,
        ErrorCode::InvalidParams
    );

    // WS クライアント #1 を接続してイベント監視を開始
    let mut ws_client = connect_ws(addr, &token, None).await;
    let connected_env = next_ws_envelope(&mut ws_client).await;
    assert!(matches!(connected_env.event, DaemonEvent::Connected { .. }));

    // A / B / C を並列待機させる（順序依存を防ぐため B, C を先に送り A を最後に送っても A が先頭に並ぶことを検証）
    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: sess_b.session_id.clone(),
            prompt: "[QUESTION] clarify B".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: sess_c.session_id.clone(),
            prompt: "[SECRET] credential C".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: sess_a.session_id.clone(),
            prompt: "[APPROVAL] sensitive op A".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let pending = wait_for_pending_attentions(addr, &token, &ws1.workspace_id, 3).await;
    assert_eq!(pending.len(), 3);

    // params 省略の attention.list も受理されること
    let omitted_resp = rpc_raw(addr, &token, "attention.list", None).await;
    assert!(omitted_resp.error.is_none());
    let omitted_list: AttentionListResult =
        serde_json::from_value(omitted_resp.result.expect("result")).expect("parse list");
    assert_eq!(omitted_list.items.len(), 3);

    // 最優先（先頭）は下流ブロック数 = 2 のセッション A
    assert_eq!(pending[0].session_id, sess_a.session_id);
    assert_eq!(pending[0].blocked_downstream_count, 2);
    assert_eq!(pending[0].kind, AttentionKind::ToolApproval);

    let att_a = pending[0].clone();
    let att_b = pending
        .iter()
        .find(|i| i.session_id == sess_b.session_id)
        .expect("att B")
        .clone();
    let att_c = pending
        .iter()
        .find(|i| i.session_id == sess_c.session_id)
        .expect("att C")
        .clone();
    assert_eq!(att_b.kind, AttentionKind::ClarificationQuestion);
    assert_eq!(att_c.kind, AttentionKind::SecretInput);

    // canvas.get_graph で Attention トーンと親子エッジ 2 本を検証
    let graph: CanvasGetGraphResult = rpc_ok(
        addr,
        &token,
        "canvas.get_graph",
        Some(CanvasGetGraphParams {
            workspace_id: ws1.workspace_id.clone(),
        }),
    )
    .await;
    assert_eq!(graph.nodes.len(), 5);
    for (sid, expected_att_id) in [
        (&sess_a.session_id, &att_a.attention_id),
        (&sess_b.session_id, &att_b.attention_id),
        (&sess_c.session_id, &att_c.attention_id),
    ] {
        let node = graph
            .nodes
            .iter()
            .find(|n| n.node_id == *sid)
            .expect("session node");
        assert_eq!(node.tone, WorkflowNodeTone::Attention);
        assert_eq!(node.pending_attention_count, 1);
        assert_eq!(
            node.active_attention_id.as_deref(),
            Some(expected_att_id.as_str())
        );
    }
    let parent_edges: Vec<_> = graph
        .edges
        .iter()
        .filter(|e| {
            e.kind == WorkflowEdgeKind::ParentChild && e.source_node_id == sess_a.session_id
        })
        .collect();
    assert_eq!(parent_edges.len(), 2);
    assert!(
        parent_edges
            .iter()
            .any(|e| e.target_node_id == sess_a1.session_id)
    );
    assert!(
        parent_edges
            .iter()
            .any(|e| e.target_node_id == sess_a2.session_id)
    );

    // 不適合決定種別（ToolApproval に TextResponse）は InvalidParams で拒否され、DB は Pending のまま
    assert_eq!(
        rpc_err(
            addr,
            &token,
            "attention.resolve",
            Some(AttentionResolveParams {
                attention_id: att_a.attention_id.clone(),
                decision: AttentionDecision::TextResponse {
                    text: "invalid".to_owned(),
                },
            }),
        )
        .await,
        ErrorCode::InvalidParams
    );

    // WS クライアント #1 で 3 件の AttentionCreated を受信して最新 seq_id を記録し切断する
    let mut created_ids = HashSet::new();
    let mut last_seq_id = 0u64;
    while created_ids.len() < 3 {
        let env = next_ws_envelope(&mut ws_client).await;
        if env.seq_id > 0 {
            assert!(env.seq_id > last_seq_id);
            last_seq_id = env.seq_id;
        }
        if let DaemonEvent::AttentionCreated { item } = env.event {
            created_ids.insert(item.attention_id);
        }
    }
    assert!(created_ids.contains(&att_a.attention_id));
    assert!(created_ids.contains(&att_b.attention_id));
    assert!(created_ids.contains(&att_c.attention_id));
    drop(ws_client);

    // WS 切断中に 3 件を解決し、二重解決が Conflict で拒否されることを検証
    let resolved_a: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: att_a.attention_id.clone(),
            decision: AttentionDecision::Approve,
        }),
    )
    .await;
    assert_eq!(resolved_a.item.status, AttentionStatus::Resolved);
    assert_eq!(
        resolved_a.item.resolution_summary.as_deref(),
        Some("approved")
    );

    assert_eq!(
        rpc_err(
            addr,
            &token,
            "attention.resolve",
            Some(AttentionResolveParams {
                attention_id: att_a.attention_id.clone(),
                decision: AttentionDecision::Approve,
            }),
        )
        .await,
        ErrorCode::Conflict
    );

    let resolved_b: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: att_b.attention_id.clone(),
            decision: AttentionDecision::SelectOption {
                option_id: "opt_1".to_owned(),
            },
        }),
    )
    .await;
    assert_eq!(resolved_b.item.status, AttentionStatus::Resolved);
    assert_eq!(
        resolved_b.item.resolution_summary.as_deref(),
        Some("selected:opt_1")
    );

    let resolved_c: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: att_c.attention_id.clone(),
            decision: AttentionDecision::SecretResponse {
                value: "EPHEMERAL_TEST_SECRET_VALUE".to_owned(),
            },
        }),
    )
    .await;
    assert_eq!(resolved_c.item.status, AttentionStatus::Resolved);
    assert_eq!(
        resolved_c.item.resolution_summary.as_deref(),
        Some("[redacted]")
    );

    wait_for_sessions_status(
        addr,
        &token,
        &ws1.workspace_id,
        &[&sess_a.session_id, &sess_b.session_id, &sess_c.session_id],
        SessionStatus::Idle,
    )
    .await;

    // 完走後の canvas.get_graph で全ノードが Done へ遷移していること
    let graph_after: CanvasGetGraphResult = rpc_ok(
        addr,
        &token,
        "canvas.get_graph",
        Some(CanvasGetGraphParams {
            workspace_id: ws1.workspace_id.clone(),
        }),
    )
    .await;
    for sid in [&sess_a.session_id, &sess_b.session_id, &sess_c.session_id] {
        let node = graph_after
            .nodes
            .iter()
            .find(|n| n.node_id == *sid)
            .expect("node");
        assert_eq!(node.tone, WorkflowNodeTone::Done);
        assert_eq!(node.pending_attention_count, 0);
        assert_eq!(node.active_attention_id, None);
    }

    // WS クライアント #2 を ?last_seq_id=<last_seq_id> で再接続し、欠損ゼロ・重複ゼロで AttentionUpdated を同期
    let mut ws_reconnected = connect_ws(addr, &token, Some(last_seq_id)).await;
    let first = next_ws_envelope(&mut ws_reconnected).await;
    assert!(matches!(first.event, DaemonEvent::Connected { .. }));

    let mut seen_seqs = HashSet::new();
    let mut prev_seq = last_seq_id;
    let mut updated_ids = HashSet::new();
    loop {
        let env = next_ws_envelope(&mut ws_reconnected).await;
        match env.event {
            DaemonEvent::ReplayCompleted { .. } => break,
            other => {
                assert_eq!(env.seq_id, prev_seq + 1, "seq_id must be contiguous");
                assert!(seen_seqs.insert(env.seq_id), "duplicate seq_id replayed");
                prev_seq = env.seq_id;
                if let DaemonEvent::AttentionUpdated { item } = other
                    && item.status == AttentionStatus::Resolved
                {
                    updated_ids.insert(item.attention_id);
                }
            }
        }
    }
    assert!(updated_ids.contains(&att_a.attention_id));
    assert!(updated_ids.contains(&att_b.attention_id));
    assert!(updated_ids.contains(&att_c.attention_id));

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon clean shutdown");
}

#[tokio::test]
async fn 実サブプロセスacpドライバーの承認ブリッジがe2eで完走する() {
    let tmp = TempDirGuard::new("acp-approval-e2e");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(&repo_dir).expect("create repo dir");

    let bin = mock_cli_binary();
    let acp_driver = Arc::new(AcpDriver::new(
        "mock-acp",
        "Mock ACP Agent",
        bin.to_string_lossy().into_owned(),
        vec!["--mode".to_owned(), "acp".to_owned()],
    ));

    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![acp_driver])
        .await
        .expect("start daemon with AcpDriver");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("acp-ws".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock-acp".to_owned(),
            title: Some("ACP Approval Session".to_owned()),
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

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "[PERMISSION] run_shell_command".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let pending = wait_for_pending_attentions(addr, &token, &ws.workspace_id, 1).await;
    assert_eq!(pending.len(), 1);
    let att = &pending[0];
    assert_eq!(att.session_id, session.session_id);
    assert_eq!(att.kind, AttentionKind::ToolApproval);
    assert!(att.options.iter().any(|o| o.option_id == "allow_once"));

    let resolved: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: att.attention_id.clone(),
            decision: AttentionDecision::Approve,
        }),
    )
    .await;
    assert_eq!(resolved.item.status, AttentionStatus::Resolved);
    assert_eq!(
        resolved.item.resolution_summary.as_deref(),
        Some("approved")
    );

    wait_for_sessions_status(
        addr,
        &token,
        &ws.workspace_id,
        &[&session.session_id],
        SessionStatus::Idle,
    )
    .await;

    let events: SessionEventsResult = rpc_ok(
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

    let has_perm_selected = events.events.iter().any(|ev| {
        matches!(
            &ev.event,
            NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("perm:selected:allow_once")
        )
    });
    assert!(
        has_perm_selected,
        "expected ACP child process to emit perm:selected:allow_once, events: {:?}",
        events.events
    );
    assert!(events.events.iter().any(|ev| {
        matches!(
            &ev.event,
            NormalizedAgentEvent::TurnFinished {
                stop_reason: TurnStopReason::Completed,
                ..
            }
        )
    }));

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon clean shutdown");
}

#[tokio::test]
async fn secret_input解決後のsqlite全ファイルおよびrpcとwsに平文が1バイトも残らない() {
    const SECRET_SENTINEL: &str = "NEXUM_M2_SECRET_SENTINEL_8b4e2a1f9c";

    let tmp = TempDirGuard::new("secret-zero-persistence");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(&repo_dir).expect("create repo dir");

    let daemon =
        start_daemon_with_drivers(server_config(data_dir.clone()), vec![fast_mock_driver()])
            .await
            .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let mut ws_client = connect_ws(addr, &token, None).await;
    let mut captured_ws_frames: Vec<String> = Vec::new();
    let mut captured_rpc_bodies: Vec<String> = Vec::new();

    let (_, raw_connected) = next_ws_envelope_with_raw(&mut ws_client).await;
    captured_ws_frames.push(raw_connected);

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("secret-ws".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Secret Session".to_owned()),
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

    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "[SECRET] provide deploy token".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let pending = wait_for_pending_attentions(addr, &token, &ws.workspace_id, 1).await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, AttentionKind::SecretInput);

    let (resolve_resp, resolve_raw) = rpc_raw_with_body(
        addr,
        &token,
        "attention.resolve",
        Some(
            serde_json::to_value(AttentionResolveParams {
                attention_id: pending[0].attention_id.clone(),
                decision: AttentionDecision::SecretResponse {
                    value: SECRET_SENTINEL.to_owned(),
                },
            })
            .expect("serialize resolve params"),
        ),
    )
    .await;
    assert!(resolve_resp.error.is_none());
    captured_rpc_bodies.push(resolve_raw);

    wait_for_sessions_status(
        addr,
        &token,
        &ws.workspace_id,
        &[&session.session_id],
        SessionStatus::Idle,
    )
    .await;

    // すべての WS 受信フレームをドレインして記録
    while let Ok(Some(Ok(WsMessage::Text(text)))) =
        tokio::time::timeout(Duration::from_millis(150), ws_client.next()).await
    {
        captured_ws_frames.push(text.to_string());
    }
    drop(ws_client);

    // list / events の RPC レスポンスもすべて収集
    let (_, list_raw) = rpc_raw_with_body(
        addr,
        &token,
        "attention.list",
        Some(
            serde_json::to_value(AttentionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                session_id: None,
                status: None,
                limit: None,
            })
            .expect("serialize list params"),
        ),
    )
    .await;
    captured_rpc_bodies.push(list_raw);

    let (_, events_raw) = rpc_raw_with_body(
        addr,
        &token,
        "session.events",
        Some(
            serde_json::to_value(SessionEventsParams {
                session_id: session.session_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(100),
            })
            .expect("serialize events params"),
        ),
    )
    .await;
    captured_rpc_bodies.push(events_raw);

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon clean shutdown");

    // 1. 全 WS フレーム JSON に平文ゼロ
    assert!(
        !captured_ws_frames.is_empty(),
        "expected captured WS frames"
    );
    for (idx, frame) in captured_ws_frames.iter().enumerate() {
        assert!(
            !frame.contains(SECRET_SENTINEL),
            "WS frame #{idx} leaked secret sentinel!"
        );
    }

    // 2. 全 RPC レスポンス JSON に平文ゼロ
    for (idx, body) in captured_rpc_bodies.iter().enumerate() {
        assert!(
            !body.contains(SECRET_SENTINEL),
            "RPC response #{idx} leaked secret sentinel!"
        );
    }

    // 3. data_dir 配下の全ファイル（state.db, state.db-wal, state.db-shm 等）の生バイト列に平文ゼロ
    let mut files = Vec::new();
    collect_files_recursive(&data_dir, &mut files);
    assert!(
        files
            .iter()
            .any(|p| p.file_name().is_some_and(|n| n == "state.db")),
        "expected state.db under data_dir: {files:?}"
    );
    let needle = SECRET_SENTINEL.as_bytes();
    for file_path in files {
        let bytes = fs::read(&file_path).expect("read data_dir file");
        let found = bytes.windows(needle.len()).any(|w| w == needle);
        assert!(
            !found,
            "file {} contained plaintext secret sentinel!",
            file_path.display()
        );
    }
}

#[tokio::test]
async fn canvas_save_layoutとworktree_diffとattention_dismissおよび起動時リカバリが機能する() {
    let tmp = TempDirGuard::new("layout-diff-dismiss-recovery");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    let outside_dir = tmp.path.join("outside");
    fs::create_dir_all(&repo_dir).expect("create repo dir");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    init_git_repo(&repo_dir);

    let daemon =
        start_daemon_with_drivers(server_config(data_dir.clone()), vec![fast_mock_driver()])
            .await
            .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let mut ws_client = connect_ws(addr, &token, None).await;
    let _ = next_ws_envelope(&mut ws_client).await;

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("git-ws".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Layout & Dismiss Session".to_owned()),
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

    // 1. canvas.save_layout 保存 + CanvasLayoutUpdated 配信 + 不正値（zoom <= 0 / NaN）拒否
    let mut positions = BTreeMap::new();
    positions.insert(
        session.session_id.clone(),
        CanvasPosition { x: 120.5, y: 240.0 },
    );
    let saved: CanvasSaveLayoutResult = rpc_ok(
        addr,
        &token,
        "canvas.save_layout",
        Some(CanvasSaveLayoutParams {
            workspace_id: ws.workspace_id.clone(),
            positions: positions.clone(),
            viewport: Some(CanvasViewport {
                x: 10.0,
                y: 20.0,
                zoom: 1.25,
            }),
        }),
    )
    .await;
    assert_eq!(saved.layout.workspace_id, ws.workspace_id);
    assert_eq!(
        saved.layout.positions.get(&session.session_id),
        Some(&CanvasPosition { x: 120.5, y: 240.0 })
    );

    // WS に CanvasLayoutUpdated が届くこと
    let mut saw_layout_updated = false;
    for _ in 0..10 {
        let env = next_ws_envelope(&mut ws_client).await;
        if let DaemonEvent::CanvasLayoutUpdated { layout } = env.event {
            assert_eq!(layout.workspace_id, ws.workspace_id);
            saw_layout_updated = true;
            break;
        }
    }
    assert!(saw_layout_updated, "expected CanvasLayoutUpdated WS event");

    let graph: CanvasGetGraphResult = rpc_ok(
        addr,
        &token,
        "canvas.get_graph",
        Some(CanvasGetGraphParams {
            workspace_id: ws.workspace_id.clone(),
        }),
    )
    .await;
    assert_eq!(
        graph.nodes[0].position,
        Some(CanvasPosition { x: 120.5, y: 240.0 })
    );

    // zoom <= 0 拒否
    assert_eq!(
        rpc_err(
            addr,
            &token,
            "canvas.save_layout",
            Some(CanvasSaveLayoutParams {
                workspace_id: ws.workspace_id.clone(),
                positions: BTreeMap::new(),
                viewport: Some(CanvasViewport {
                    x: 0.0,
                    y: 0.0,
                    zoom: 0.0,
                }),
            }),
        )
        .await,
        ErrorCode::InvalidParams
    );
    // NaN / 数値外 JSON 拒否
    let nan_resp = rpc_raw(
        addr,
        &token,
        "canvas.save_layout",
        Some(json!({
            "workspace_id": ws.workspace_id,
            "positions": { "n1": { "x": "NaN", "y": 1.0 } }
        })),
    )
    .await;
    assert_eq!(
        nan_resp.error.expect("expected error").code,
        ErrorCode::InvalidParams
    );

    // 2. worktree.diff（unstaged / staged / secondary worktree / 管理外 PathDenied）
    fs::write(
        repo_dir.join("README.md"),
        "# test repo\nline 1\nunstaged line\n",
    )
    .expect("modify README");
    let unstaged_diff: WorktreeDiffResult = rpc_ok(
        addr,
        &token,
        "worktree.diff",
        Some(WorktreeDiffParams {
            workspace_id: ws.workspace_id.clone(),
            worktree_path: None,
            staged: false,
        }),
    )
    .await;
    assert!(!unstaged_diff.staged);
    assert!(unstaged_diff.diff_text.contains("+unstaged line"));
    assert!(unstaged_diff.files.iter().any(|f| f.path == "README.md"));

    let stage_out = Command::new("git")
        .arg("-C")
        .arg(&repo_dir)
        .args(["add", "README.md"])
        .output()
        .expect("git add");
    assert!(stage_out.status.success());

    let staged_diff: WorktreeDiffResult = rpc_ok(
        addr,
        &token,
        "worktree.diff",
        Some(WorktreeDiffParams {
            workspace_id: ws.workspace_id.clone(),
            worktree_path: None,
            staged: true,
        }),
    )
    .await;
    assert!(staged_diff.staged);
    assert!(staged_diff.diff_text.contains("+unstaged line"));

    let wt: WorktreeInfo = rpc_ok(
        addr,
        &token,
        "worktree.create",
        Some(WorktreeCreateParams {
            workspace_id: ws.workspace_id.clone(),
            branch: "feature/diff-check".to_owned(),
            base_ref: None,
            create_branch: true,
        }),
    )
    .await;
    fs::write(
        Path::new(&wt.path).join("README.md"),
        "# test repo\nline 1\nwt change\n",
    )
    .expect("modify worktree README");
    let wt_diff: WorktreeDiffResult = rpc_ok(
        addr,
        &token,
        "worktree.diff",
        Some(WorktreeDiffParams {
            workspace_id: ws.workspace_id.clone(),
            worktree_path: Some(wt.path.clone()),
            staged: false,
        }),
    )
    .await;
    assert!(wt_diff.diff_text.contains("+wt change"));

    assert_eq!(
        rpc_err(
            addr,
            &token,
            "worktree.diff",
            Some(WorktreeDiffParams {
                workspace_id: ws.workspace_id.clone(),
                worktree_path: Some(outside_dir.to_string_lossy().into_owned()),
                staged: false,
            }),
        )
        .await,
        ErrorCode::PathDenied
    );

    // 3. attention.dismiss で待機中ターンが解除され Dismissed になること
    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "[APPROVAL] dismiss target".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let pending = wait_for_pending_attentions(addr, &token, &ws.workspace_id, 1).await;
    let dismissed: AttentionDismissResult = rpc_ok(
        addr,
        &token,
        "attention.dismiss",
        Some(AttentionDismissParams {
            attention_id: pending[0].attention_id.clone(),
            reason: Some("no longer needed".to_owned()),
        }),
    )
    .await;
    assert_eq!(dismissed.item.status, AttentionStatus::Dismissed);
    assert_eq!(
        dismissed.item.resolution_summary.as_deref(),
        Some("denied: no longer needed")
    );

    wait_for_sessions_status(
        addr,
        &token,
        &ws.workspace_id,
        &[&session.session_id],
        SessionStatus::Idle,
    )
    .await;

    drop(ws_client);
    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon 1 shutdown");

    // 4. 起動時リカバリ（残存 Pending が Expired になること）
    let stale_att_id = new_id("att");
    {
        let storage = SqliteStorage::open(data_dir.join("state.db"))
            .await
            .expect("open state.db directly");
        storage
            .create_attention_item(&AttentionItem {
                attention_id: stale_att_id.clone(),
                workspace_id: ws.workspace_id.clone(),
                session_id: session.session_id.clone(),
                turn_id: Some("turn_stale".to_owned()),
                kind: AttentionKind::ToolApproval,
                status: AttentionStatus::Pending,
                title: "Stale pending item".to_owned(),
                description: None,
                payload_json: None,
                options: Vec::new(),
                blocked_downstream_count: 0,
                resolution_summary: None,
                created_at_ms: unix_time_ms(),
                resolved_at_ms: None,
            })
            .await
            .expect("insert stale pending attention");
        storage.close().await;
    }

    let daemon2 = start_daemon_with_drivers(server_config(data_dir), vec![fast_mock_driver()])
        .await
        .expect("restart daemon");
    let list_after_recovery: AttentionListResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: None,
            limit: None,
        }),
    )
    .await;
    let recovered = list_after_recovery
        .items
        .iter()
        .find(|i| i.attention_id == stale_att_id)
        .expect("recovered attention item");
    assert_eq!(recovered.status, AttentionStatus::Expired);
    assert!(recovered.resolved_at_ms.is_some());

    let _: SystemShutdownResult = rpc_ok(
        daemon2.addr,
        &daemon2.token,
        "system.shutdown",
        None::<Value>,
    )
    .await;
    daemon2.wait().await.expect("daemon 2 shutdown");
}

#[tokio::test]
async fn session_stopとattention_resolveの並行実行で虚偽resolvedが起きず整合状態を保つ() {
    let tmp = TempDirGuard::new("stop-resolve-race");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(&repo_dir).expect("create repo dir");

    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![fast_mock_driver()])
        .await
        .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("race-ws".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    for idx in 0..5 {
        let session: SessionSummary = rpc_ok(
            addr,
            &token,
            "session.create",
            Some(SessionCreateParams {
                workspace_id: Some(ws.workspace_id.clone()),
                driver_id: "mock".to_owned(),
                title: Some(format!("Race Session {idx}")),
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

        let _: SessionSendTurnResult = rpc_ok(
            addr,
            &token,
            "session.send_turn",
            Some(SessionSendTurnParams {
                session_id: session.session_id.clone(),
                prompt: "[APPROVAL] concurrent stop vs resolve".to_owned(),
                attachments: None,
                reasoning_effort: None,
            }),
        )
        .await;

        let pending = wait_for_pending_attentions(addr, &token, &ws.workspace_id, 1).await;
        let att = pending
            .into_iter()
            .find(|i| i.session_id == session.session_id)
            .expect("pending attention for race session");

        let stop_params = serde_json::to_value(SessionStopParams {
            session_id: session.session_id.clone(),
        })
        .expect("serialize stop params");
        let resolve_params = serde_json::to_value(AttentionResolveParams {
            attention_id: att.attention_id.clone(),
            decision: AttentionDecision::Approve,
        })
        .expect("serialize resolve params");

        let (stop_resp, resolve_resp) = tokio::join!(
            rpc_raw(addr, &token, "session.stop", Some(stop_params)),
            rpc_raw(addr, &token, "attention.resolve", Some(resolve_params)),
        );
        assert!(
            stop_resp.error.is_none(),
            "session.stop must succeed, got: {:?}",
            stop_resp.error
        );

        let sessions: SessionListResult = rpc_ok(
            addr,
            &token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        let current_session = sessions
            .sessions
            .iter()
            .find(|s| s.session_id == session.session_id)
            .expect("session exists");
        assert_eq!(current_session.status, SessionStatus::Stopped);

        let list: AttentionListResult = rpc_ok(
            addr,
            &token,
            "attention.list",
            Some(AttentionListParams {
                workspace_id: Some(ws.workspace_id.clone()),
                session_id: Some(session.session_id.clone()),
                status: None,
                limit: None,
            }),
        )
        .await;
        let stored = list
            .items
            .iter()
            .find(|i| i.attention_id == att.attention_id)
            .expect("attention exists");
        assert_ne!(
            stored.status,
            AttentionStatus::Pending,
            "stopped session must not leave Pending attention"
        );

        if let Some(err) = resolve_resp.error {
            assert_eq!(err.code, ErrorCode::Conflict);
            assert_eq!(stored.status, AttentionStatus::Expired);
        } else {
            assert_eq!(stored.status, AttentionStatus::Resolved);
        }
    }

    // 停止完了後の resolve は確実に Conflict 拒否され、Expired のまま維持されること
    let seq_session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Stopped Then Resolve".to_owned()),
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
    let _: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: seq_session.session_id.clone(),
            prompt: "[APPROVAL] stop before resolve".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let pending = wait_for_pending_attentions(addr, &token, &ws.workspace_id, 1).await;
    let att = pending
        .into_iter()
        .find(|i| i.session_id == seq_session.session_id)
        .expect("pending attention");

    let stop_resp = rpc_raw(
        addr,
        &token,
        "session.stop",
        Some(
            serde_json::to_value(SessionStopParams {
                session_id: seq_session.session_id.clone(),
            })
            .expect("serialize stop params"),
        ),
    )
    .await;
    assert!(stop_resp.error.is_none());

    assert_eq!(
        rpc_err(
            addr,
            &token,
            "attention.resolve",
            Some(AttentionResolveParams {
                attention_id: att.attention_id.clone(),
                decision: AttentionDecision::Approve,
            }),
        )
        .await,
        ErrorCode::Conflict
    );

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon clean shutdown");
}

#[tokio::test]
async fn canvas_save_layoutの4096件超および1mib超がrpc経由でinvalid_params拒否される() {
    let tmp = TempDirGuard::new("canvas-layout-limits");
    let data_dir = tmp.path.join("data");
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(&repo_dir).expect("create repo dir");

    let daemon = start_daemon_with_drivers(server_config(data_dir), vec![fast_mock_driver()])
        .await
        .expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("limit-ws".to_owned()),
            root_path: repo_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    // 1. 4096 件超（4097 エントリ）は InvalidParams で拒否されること
    let mut too_many = BTreeMap::new();
    for i in 0..4097 {
        too_many.insert(format!("n{i}"), CanvasPosition { x: 1.0, y: 2.0 });
    }
    assert_eq!(
        rpc_err(
            addr,
            &token,
            "canvas.save_layout",
            Some(CanvasSaveLayoutParams {
                workspace_id: ws.workspace_id.clone(),
                positions: too_many,
                viewport: None,
            }),
        )
        .await,
        ErrorCode::InvalidParams
    );

    // 2. 件数は上限内でも 1 MiB 超のレイアウトは InvalidParams で拒否されること
    let mut oversized = BTreeMap::new();
    let long_suffix = "a".repeat(5600);
    for i in 0..200 {
        oversized.insert(
            format!("node_{i:04}_{long_suffix}"),
            CanvasPosition { x: 10.0, y: 20.0 },
        );
    }
    assert_eq!(
        rpc_err(
            addr,
            &token,
            "canvas.save_layout",
            Some(CanvasSaveLayoutParams {
                workspace_id: ws.workspace_id.clone(),
                positions: oversized,
                viewport: None,
            }),
        )
        .await,
        ErrorCode::InvalidParams
    );

    let graph: CanvasGetGraphResult = rpc_ok(
        addr,
        &token,
        "canvas.get_graph",
        Some(CanvasGetGraphParams {
            workspace_id: ws.workspace_id.clone(),
        }),
    )
    .await;
    assert!(graph.layout.is_none());

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon clean shutdown");
}
