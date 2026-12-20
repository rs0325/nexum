//! M3-6 決定論的 E2E 統合テスト。
//!
//! 外部 LLM 通信ゼロ・実 OS キーリング非使用（`InMemorySecretStore` + インプロセス `axum` モック SSE サーバー +
//! `rustc` コンパイル補助バイナリ）で、Linux / Windows 双方で以下 5 シナリオを完全検証する:
//! 1. スクラッチ退避（`git status --porcelain` 無汚染）& 自動/手動コンパクション & `pinned_files` 保護
//! 2. 承認一時停止 → 再開 & 予算サーキットブレーカー（延長再開 / 拒否停止）
//! 3. 全 6 ライフサイクルフック実行順序 & `on_stop_check` 差し戻しループ
//! 4. 異種ドライバー混在ステージ DAG + 分離 Git Worktree + `human_gate` + Canvas 投影 & `blocked_downstream_count`
//! 5. 秘密情報ゼロ漏洩バイナリスキャン（`state.db` / WAL / SHM / 全 RPC / 全 WS 封筒）& 認証二層境界

#[path = "../../nexum-harness/tests/support/mock_llm_server.rs"]
mod mock_llm_server;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use futures_util::StreamExt;
use mock_llm_server::{MockLlmServer, MockSseTurn, MockToolCall};
use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionListParams, AttentionListResult,
    AttentionResolveParams, AttentionResolveResult, AttentionStatus, CanvasGetGraphParams,
    CanvasGetGraphResult, CompactionStrategy, CompactionTriggerKind, ErrorCode,
    HarnessDeleteParams, HarnessDeleteResult, HarnessGetParams, HarnessGetResult,
    HarnessInspectPromptParams, HarnessInspectPromptResult, HarnessListParams, HarnessListResult,
    HarnessSaveParams, HarnessSaveResult, HarnessSaveSource, JSONRPC_VERSION, JsonRpcRequest,
    JsonRpcResponse, NormalizedAgentEvent, SecretDeleteProviderKeyParams,
    SecretDeleteProviderKeyResult, SecretListProviderKeysParams, SecretListProviderKeysResult,
    SecretSetProviderKeyParams, SecretSetProviderKeyResult, SessionCompactParams,
    SessionCompactResult, SessionCompactionsParams, SessionCompactionsResult, SessionCreateParams,
    SessionEventsParams, SessionEventsResult, SessionListParams, SessionListResult,
    SessionSendTurnParams, SessionSendTurnResult, SessionStatus, SessionSummary,
    SystemShutdownResult, TurnStopReason, WorkflowCancelParams, WorkflowCancelResult,
    WorkflowEdgeKind, WorkflowListParams, WorkflowListResult, WorkflowRunParams, WorkflowRunResult,
    WorkflowRunStatus, WorkflowStageRunStatus, WorkflowStatusParams, WorkflowStatusResult,
    WorkspaceCreateParams, WorkspaceRecord, WsServerEnvelope,
};
use nexum_core::secrets::InMemorySecretStore;
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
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
static MOCK_HOOKS_BIN: OnceLock<PathBuf> = OnceLock::new();

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nexumd-m3-e2e-{}-{}-{seq}",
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

fn mock_hooks_binary() -> &'static Path {
    MOCK_HOOKS_BIN
        .get_or_init(|| {
            let src = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("nexum-harness")
                .join("tests")
                .join("fixtures")
                .join("mock_harness_hooks.rs");
            let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("nexumd-m3-mock-hooks-{}", std::process::id()));
            fs::create_dir_all(&out_dir).expect("create target tmpdir for mock hooks");
            let bin_name = if cfg!(windows) {
                "mock_harness_hooks.exe"
            } else {
                "mock_harness_hooks"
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
                .expect("failed to invoke rustc for mock_harness_hooks");
            assert!(
                output.status.success(),
                "rustc failed to compile mock_harness_hooks.rs:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            out_bin
        })
        .as_path()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create git repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    run(&["config", "core.autocrlf", "false"]);
    run(&["config", "user.email", "ci-test@example.com"]);
    run(&["config", "user.name", "CI Test"]);
    run(&["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("README.md"), "# Test Workspace\n").expect("write README");
    run(&["add", "."]);
    run(&["commit", "-m", "initial commit"]);
}

fn git_status_porcelain(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .expect("git status");
    assert!(out.status.success(), "git status failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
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
        chunks: 1,
        chunk_delay: Duration::from_millis(5),
        emit_thought: false,
        ..MockDriverConfig::default()
    }))
}

async fn start_test_daemon(
    data_dir: PathBuf,
    mock_llm_base_url: String,
    extra_drivers: Vec<Arc<dyn nexum_core::driver::AgentDriver>>,
) -> (RunningDaemon, Arc<InMemorySecretStore>) {
    let secret_store = Arc::new(InMemorySecretStore::new());
    let mut overrides = HashMap::new();
    overrides.insert("openai".to_owned(), mock_llm_base_url);
    let options = DaemonOptions {
        secret_store: Some(Arc::clone(&secret_store) as Arc<dyn nexum_core::secrets::SecretStore>),
        harness_transport_override: None,
        provider_endpoint_overrides: overrides,
        ..DaemonOptions::default()
    };
    let daemon = start_daemon_with_options(server_config(data_dir), extra_drivers, options)
        .await
        .expect("start test daemon");
    (daemon, secret_store)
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

async fn rpc_ok<P: Serialize, R: DeserializeOwned>(
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<P>,
) -> R {
    let params_val = params.map(|p| serde_json::to_value(p).expect("serialize params"));
    let (resp, _) = rpc_raw_with_body(addr, token, method, params_val).await;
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
    let (resp, _) = rpc_raw_with_body(addr, token, method, params_val).await;
    resp.error
        .unwrap_or_else(|| panic!("expected RPC {method} error, got ok: {:?}", resp.result))
        .code
}

async fn wait_for_turn_finished(
    addr: SocketAddr,
    token: &str,
    session_id: &str,
    turn_id: &str,
) -> (TurnStopReason, Vec<NormalizedAgentEvent>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let evs: SessionEventsResult = rpc_ok(
            addr,
            token,
            "session.events",
            Some(SessionEventsParams {
                session_id: session_id.to_owned(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(500),
            }),
        )
        .await;
        let found_stop = evs.events.iter().find_map(|item| match &item.event {
            NormalizedAgentEvent::TurnFinished {
                turn_id: tid,
                stop_reason,
            } if tid == turn_id => Some(*stop_reason),
            _ => None,
        });
        if let Some(stop_reason) = found_stop {
            let all_events = evs.events.into_iter().map(|e| e.event).collect();
            return (stop_reason, all_events);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for TurnFinished on session {session_id} turn {turn_id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_pending_attention(
    addr: SocketAddr,
    token: &str,
    workspace_id: &str,
    kind: AttentionKind,
) -> nexum_contracts::AttentionItem {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let list: AttentionListResult = rpc_ok(
            addr,
            token,
            "attention.list",
            Some(AttentionListParams {
                workspace_id: Some(workspace_id.to_owned()),
                session_id: None,
                status: Some(AttentionStatus::Pending),
                limit: Some(50),
            }),
        )
        .await;
        if let Some(item) = list.items.into_iter().find(|i| i.kind == kind) {
            return item;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pending attention {kind:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_workflow_status(
    addr: SocketAddr,
    token: &str,
    workflow_run_id: &str,
    expected: WorkflowRunStatus,
) -> nexum_contracts::WorkflowRunDetail {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let res: WorkflowStatusResult = rpc_ok(
            addr,
            token,
            "workflow.status",
            Some(WorkflowStatusParams {
                workflow_run_id: workflow_run_id.to_owned(),
            }),
        )
        .await;
        if res.run.status == expected {
            return res.run;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for workflow {workflow_run_id} status {expected:?} (current: {:?}, err: {:?})",
            res.run.status,
            res.run.last_error
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn toml_escaped_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "\\\\")
}

// =============================================================================
// シナリオ 1: スクラッチ退避（git status 無汚染）& 自動/手動コンパクション & pinned_files 保護
// =============================================================================

#[tokio::test]
async fn シナリオ1_スクラッチ退避と自動手動コンパクションとpinned_files保護を実証する() {
    let tmp = TempDirGuard::new("scenario1");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    init_git_repo(&ws_dir);

    // AGENTS.md (pinned_files) と長大ファイル big.txt をコミットし git status をクリーンにする
    fs::write(
        ws_dir.join("AGENTS.md"),
        "# Workspace Rules\nPINNED_RULE_TOKEN_42\n",
    )
    .expect("write AGENTS.md");
    let big_content: String = (1..=80)
        .map(|i| format!("line-{i:03}: payload-data-for-scratch-offload-verification-0123456789"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(ws_dir.join("big.txt"), &big_content).expect("write big.txt");
    let git_add = Command::new("git")
        .args(["add", "."])
        .current_dir(&ws_dir)
        .status()
        .expect("git add");
    assert!(git_add.success());
    let git_commit = Command::new("git")
        .args(["commit", "-m", "add fixtures"])
        .current_dir(&ws_dir)
        .status()
        .expect("git commit");
    assert!(git_commit.success());

    let mock_llm = MockLlmServer::start(vec![]).await;

    let (daemon, _secret_store) =
        start_test_daemon(data_dir.clone(), mock_llm.base_url(), vec![]).await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("scenario1-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let _: SecretSetProviderKeyResult = rpc_ok(
        addr,
        &token,
        "secret.set_provider_key",
        Some(SecretSetProviderKeyParams {
            provider_id: "openai".to_owned(),
            api_key: "sk-test-scenario1".to_owned(),
        }),
    )
    .await;

    let harness_toml = r#"
schema_version = 1
name = "compact_test"
display_name = "Compact & Scratch Test"
description = "Test scratch offload and compaction"

[prompt]
base_prompt = "You are a concise test assistant."
autoload_agents_md = true
include_environment_facts = true

[context]
max_tool_output_bytes = 256
max_tool_output_lines = 10
scratch_offload_enabled = true
auto_compact_threshold_tokens = 320
strategy = "structured_summary"
keep_recent_turns = 1
pinned_files = ["AGENTS.md"]

[tools]
builtin = ["fs_read", "fs_list"]
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"

[policy.budget]
max_turns = 20

[hooks]
max_stop_check_retries = 2

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1" }
compactor = { provider_id = "openai", model_id = "gpt-4.1-mini" }
"#;

    let saved: HarnessSaveResult = rpc_ok(
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws.workspace_id.clone(),
            name: "compact_test".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;
    assert_eq!(saved.summary.name, "compact_test");

    // harness.list / harness.get / harness.inspect_prompt の疎通も合わせて検証
    let list_res: HarnessListResult = rpc_ok(
        addr,
        &token,
        "harness.list",
        Some(HarnessListParams {
            workspace_id: Some(ws.workspace_id.clone()),
        }),
    )
    .await;
    assert!(list_res.harnesses.iter().any(|h| h.name == "compact_test"));
    assert!(!list_res.providers.is_empty());

    let get_res: HarnessGetResult = rpc_ok(
        addr,
        &token,
        "harness.get",
        Some(HarnessGetParams {
            workspace_id: Some(ws.workspace_id.clone()),
            name: "compact_test".to_owned(),
        }),
    )
    .await;
    assert_eq!(
        get_res.config.context.strategy,
        CompactionStrategy::StructuredSummary
    );

    let inspect_res: HarnessInspectPromptResult = rpc_ok(
        addr,
        &token,
        "harness.inspect_prompt",
        Some(HarnessInspectPromptParams {
            workspace_id: ws.workspace_id.clone(),
            harness_name: Some("compact_test".to_owned()),
            config_override: None,
            role: None,
            working_dir: None,
        }),
    )
    .await;
    assert!(inspect_res.combined_prompt.contains("PINNED_RULE_TOKEN_42"));
    assert!(inspect_res.total_estimated_tokens > 0);
    assert_eq!(inspect_res.resolved_model.model_id, "gpt-4.1");

    // ワークスペースにブランド設定ディレクトリ配下の compact_test.toml を保存したため、
    // テスト対象はスクラッチ退避によるワークスペース汚染ゼロであることを検証するため .gitignore に追加してコミット
    let brand_dir_ignore = format!(
        ".{}/\n",
        nexum_core::brand::BrandConfig::load().data_dir_name
    );
    fs::write(ws_dir.join(".gitignore"), brand_dir_ignore).expect("write .gitignore");
    assert!(
        Command::new("git")
            .args(["add", ".gitignore"])
            .current_dir(&ws_dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-m", "ignore brand config dir"])
            .current_dir(&ws_dir)
            .status()
            .expect("git commit")
            .success()
    );
    assert!(
        git_status_porcelain(&ws_dir).trim().is_empty(),
        "workspace must start clean before session run"
    );

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("Compact Session".to_owned()),
            working_dir: None,
            worktree_path: None,
            parent_session_id: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("compact_test".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // Turn 1 のモックシナリオを登録（セッション ID 確定後にスクラッチ相対パス再読取を組み込む）
    let scratch_rel_path = format!("scratch/{}/call_big_read.txt", session.session_id);
    // Turn 1 - call 1: fs_read big.txt を要求（上限超過でスクラッチ退避）
    mock_llm
        .push_turn(MockSseTurn {
            tool_calls: vec![MockToolCall {
                id: "call_big_read".to_owned(),
                name: "fs_read".to_owned(),
                argument_chunks: vec![r#"{"path":"big.txt"}"#.to_owned()],
            }],
            prompt_tokens: 100,
            completion_tokens: 20,
            ..Default::default()
        })
        .await;
    // Turn 1 - call 2: 退避案内どおりの相対パス scratch/<session_id>/call_big_read.txt を fs_read(start_line, end_line) で再読取
    mock_llm
        .push_turn(MockSseTurn {
            tool_calls: vec![MockToolCall {
                id: "call_scratch_reread".to_owned(),
                name: "fs_read".to_owned(),
                argument_chunks: vec![
                    json!({
                        "path": scratch_rel_path,
                        "start_line": 40,
                        "end_line": 42,
                    })
                    .to_string(),
                ],
            }],
            prompt_tokens: 120,
            completion_tokens: 20,
            ..Default::default()
        })
        .await;
    // Turn 1 - call 3: 再読取結果を受けて応答
    mock_llm
        .push_turn(MockSseTurn {
            text_chunks: vec!["Turn 1 read big.txt and inspected scratch lines 40-42.".to_owned()],
            prompt_tokens: 150,
            completion_tokens: 25,
            ..Default::default()
        })
        .await;
    // Turn 2 - 自動コンパクション (compactor ルート: gpt-4.1-mini)
    mock_llm
        .push_turn(MockSseTurn {
            text_chunks: vec!["AUTO_SUMMARY_OF_TURN_1".to_owned()],
            prompt_tokens: 90,
            completion_tokens: 15,
            ..Default::default()
        })
        .await;
    // Turn 2 - primary 応答
    mock_llm
        .push_turn(MockSseTurn {
            text_chunks: vec!["Turn 2 completed after auto compaction.".to_owned()],
            prompt_tokens: 120,
            completion_tokens: 20,
            ..Default::default()
        })
        .await;
    // session.compact 手動コンパクション (compactor ルート)
    mock_llm
        .push_turn(MockSseTurn {
            text_chunks: vec!["MANUAL_SUMMARY_WITH_INVARIANTS".to_owned()],
            prompt_tokens: 80,
            completion_tokens: 15,
            ..Default::default()
        })
        .await;

    // Turn 1: 長大ファイル読取 → スクラッチ退避 → 相対パス再読取
    let t1: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Please read big.txt and summarize.".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let (stop1, evs1) =
        wait_for_turn_finished(addr, &token, &session.session_id, &t1.turn_id).await;
    assert_eq!(stop1, TurnStopReason::Completed);
    assert!(
        evs1.iter().any(|e| matches!(
            e,
            NormalizedAgentEvent::ToolCallCompleted { call_id, is_error: false, .. }
                if call_id == "call_scratch_reread"
        )),
        "expected fs_read on relative scratch path to succeed without error"
    );

    // モデルへ渡されたツール結果に、退避ファイルから再読取した 40〜42 行目が含まれていること
    let reqs_after_t1 = mock_llm.recorded_requests().await;
    let t1_final_req = reqs_after_t1
        .get(2)
        .expect("expected 3rd LLM request after scratch re-read");
    let t1_final_msgs = t1_final_req.messages.to_string();
    assert!(
        t1_final_msgs
            .contains("40: line-040: payload-data-for-scratch-offload-verification-0123456789")
            && t1_final_msgs
                .contains("42: line-042: payload-data-for-scratch-offload-verification-0123456789"),
        "expected relative scratch fs_read(40..=42) content in subsequent LLM request: {t1_final_msgs}"
    );

    // スクラッチファイルが <data_dir>/scratch/<session_id>/ 配下に退避されていること
    let scratch_file = data_dir
        .join("scratch")
        .join(&session.session_id)
        .join("call_big_read.txt");
    assert!(
        scratch_file.is_file(),
        "expected offloaded scratch file at {}",
        scratch_file.display()
    );
    // ワークスペースの git status --porcelain が一切汚れていないこと！
    assert!(
        git_status_porcelain(&ws_dir).trim().is_empty(),
        "scratch offload must not pollute workspace git status"
    );

    // Turn 2: 閾値超過により自動コンパクション (structured_summary + compactor ルート) が発火
    let t2: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Now continue with a second turn to trigger automatic structured_summary compaction over the previous turn.".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let (stop2, evs2) =
        wait_for_turn_finished(addr, &token, &session.session_id, &t2.turn_id).await;
    assert_eq!(stop2, TurnStopReason::Completed);
    assert!(
        evs2.iter()
            .any(|e| matches!(e, NormalizedAgentEvent::ContextCompacted { summary } if summary.contains("AUTO_SUMMARY_OF_TURN_1"))),
        "expected ContextCompacted event from auto compaction"
    );

    // 手動コンパクション (session.compact)
    let compact_res: SessionCompactResult = rpc_ok(
        addr,
        &token,
        "session.compact",
        Some(SessionCompactParams {
            session_id: session.session_id.clone(),
            custom_instructions: Some("Keep PINNED_RULE_TOKEN_42 invariants".to_owned()),
        }),
    )
    .await;
    assert!(compact_res.compacted);
    let manual_rec = compact_res.record.expect("manual compaction record");
    assert_eq!(manual_rec.trigger_kind, CompactionTriggerKind::Manual);
    assert!(manual_rec.pinned_files.iter().any(|p| p == "AGENTS.md"));

    // session.compactions で自動・手動の 2 件が記録されていること
    let compactions: SessionCompactionsResult = rpc_ok(
        addr,
        &token,
        "session.compactions",
        Some(SessionCompactionsParams {
            session_id: session.session_id.clone(),
        }),
    )
    .await;
    assert_eq!(compactions.records.len(), 2);
    assert_eq!(
        compactions.records[0].trigger_kind,
        CompactionTriggerKind::AutoThreshold
    );
    assert_eq!(
        compactions.records[0].compactor_model.as_deref(),
        Some("openai/gpt-4.1-mini")
    );
    assert!(
        compactions.records[0]
            .pinned_files
            .iter()
            .any(|p| p == "AGENTS.md")
    );
    assert_eq!(
        compactions.records[1].trigger_kind,
        CompactionTriggerKind::Manual
    );

    // モックサーバーへのリクエストで compactor モデル (gpt-4.1-mini) が使われたことを実証
    let recorded = mock_llm.recorded_requests().await;
    assert!(
        recorded
            .iter()
            .any(|r| r.model.as_deref() == Some("gpt-4.1-mini")),
        "expected compactor model gpt-4.1-mini to be called"
    );

    // harness.delete 検証
    let del_res: HarnessDeleteResult = rpc_ok(
        addr,
        &token,
        "harness.delete",
        Some(HarnessDeleteParams {
            workspace_id: ws.workspace_id.clone(),
            name: "compact_test".to_owned(),
        }),
    )
    .await;
    assert!(del_res.deleted);

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// シナリオ 2: 承認一時停止 → 再開 & 予算サーキットブレーカー
// =============================================================================

#[tokio::test]
async fn シナリオ2_ツール承認一時停止と再開および予算ゲート延長と拒否停止を実証する() {
    let tmp = TempDirGuard::new("scenario2");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws dir");
    fs::write(ws_dir.join("note.txt"), "approved-note-content").expect("write note.txt");

    let mock_llm = MockLlmServer::start(vec![
        // Turn 1 - call 1: ask ポリシー対象の fs_read を要求
        MockSseTurn {
            tool_calls: vec![MockToolCall {
                id: "call_need_approval".to_owned(),
                name: "fs_read".to_owned(),
                argument_chunks: vec![r#"{"path":"note.txt"}"#.to_owned()],
            }],
            prompt_tokens: 50,
            completion_tokens: 15,
            ..Default::default()
        },
        // Turn 1 - call 2 (予算ゲート延長後に実行)
        MockSseTurn {
            text_chunks: vec!["Tool approved and budget extended!".to_owned()],
            prompt_tokens: 80,
            completion_tokens: 15,
            ..Default::default()
        },
    ])
    .await;

    let (daemon, _) = start_test_daemon(data_dir, mock_llm.base_url(), vec![]).await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("scenario2-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let _: SecretSetProviderKeyResult = rpc_ok(
        addr,
        &token,
        "secret.set_provider_key",
        Some(SecretSetProviderKeyParams {
            provider_id: "openai".to_owned(),
            api_key: "sk-test-scenario2".to_owned(),
        }),
    )
    .await;

    let harness_toml = r#"
schema_version = 1
name = "approval_budget"
display_name = "Approval & Budget Gate"
description = "Test tool approval and budget circuit breaker"

[prompt]
base_prompt = "Test policy and budget."
autoload_agents_md = false
include_environment_facts = false

[context]
auto_compact_threshold_tokens = 100000

[tools]
builtin = ["fs_read"]
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "ask"

[policy.budget]
max_turns = 1

[hooks]
max_stop_check_retries = 1

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1" }
"#;

    let _: HarnessSaveResult = rpc_ok(
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws.workspace_id.clone(),
            name: "approval_budget".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("Policy Session".to_owned()),
            working_dir: None,
            worktree_path: None,
            parent_session_id: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("approval_budget".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // Turn 1 開始
    let t1: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Read note.txt".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    // 1. ToolApproval で一時停止 → Approve で実行再開
    let tool_att =
        wait_for_pending_attention(addr, &token, &ws.workspace_id, AttentionKind::ToolApproval)
            .await;
    let _: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: tool_att.attention_id,
            decision: AttentionDecision::Approve,
        }),
    )
    .await;

    // 2. 1 回目のモデル呼び出し完了により max_turns=1 到達 → StageOrBudgetGate で一時停止 → Approve で延長再開
    let budget_att1 = wait_for_pending_attention(
        addr,
        &token,
        &ws.workspace_id,
        AttentionKind::StageOrBudgetGate,
    )
    .await;
    let _: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: budget_att1.attention_id,
            decision: AttentionDecision::Approve,
        }),
    )
    .await;

    let (stop1, _) = wait_for_turn_finished(addr, &token, &session.session_id, &t1.turn_id).await;
    assert_eq!(stop1, TurnStopReason::Completed);

    // 3. Turn 2 開始: 延長後の max_turns=2 に既に到達 → StageOrBudgetGate で一時停止 → Deny で安全キャンセル
    let t2: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Trigger budget deny".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let budget_att2 = wait_for_pending_attention(
        addr,
        &token,
        &ws.workspace_id,
        AttentionKind::StageOrBudgetGate,
    )
    .await;
    let _: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: budget_att2.attention_id,
            decision: AttentionDecision::Deny {
                reason: Some("budget limit enforced".to_owned()),
            },
        }),
    )
    .await;

    let (stop2, _) = wait_for_turn_finished(addr, &token, &session.session_id, &t2.turn_id).await;
    assert_eq!(stop2, TurnStopReason::Cancelled);

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// シナリオ 3: 全 6 フック実行 & on_stop_check 差し戻しループ
// =============================================================================

#[tokio::test]
async fn シナリオ3_全6フック実行順序とon_stop_check差し戻し再推論を実証する() {
    let tmp = TempDirGuard::new("scenario3");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws dir");
    fs::write(ws_dir.join("hello.txt"), "hello hooks").expect("write hello.txt");

    let hook_bin = mock_hooks_binary();
    let log_file = tmp.path.join("hooks.log");

    let mock_llm = MockLlmServer::start(vec![
        // call 1: fs_read ツール呼び出し
        MockSseTurn {
            tool_calls: vec![MockToolCall {
                id: "call_hook_1".to_owned(),
                name: "fs_read".to_owned(),
                argument_chunks: vec![r#"{"path":"hello.txt"}"#.to_owned()],
            }],
            prompt_tokens: 40,
            completion_tokens: 10,
            ..Default::default()
        },
        // call 2: [VERIFIED] 欠落応答 → on_stop_check が reject 差し戻し
        MockSseTurn {
            text_chunks: vec!["Initial draft without verification marker.".to_owned()],
            prompt_tokens: 60,
            completion_tokens: 12,
            ..Default::default()
        },
        // call 3: 差し戻しフィードバック受領後に [VERIFIED] 付与 → 通過完走
        MockSseTurn {
            text_chunks: vec!["Final answer [VERIFIED]".to_owned()],
            prompt_tokens: 80,
            completion_tokens: 12,
            ..Default::default()
        },
    ])
    .await;

    let (daemon, _) = start_test_daemon(data_dir, mock_llm.base_url(), vec![]).await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("scenario3-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let _: SecretSetProviderKeyResult = rpc_ok(
        addr,
        &token,
        "secret.set_provider_key",
        Some(SecretSetProviderKeyParams {
            provider_id: "openai".to_owned(),
            api_key: "sk-test-scenario3".to_owned(),
        }),
    )
    .await;

    let exec_toml = toml_escaped_path(hook_bin);
    let log_toml = toml_escaped_path(&log_file);
    let harness_toml = format!(
        r#"
schema_version = 1
name = "hooks_test"
display_name = "All 6 Hooks Test"
description = "Test all 6 lifecycle hooks and on_stop_check retry"

[prompt]
base_prompt = "Follow hook checks."
autoload_agents_md = false
include_environment_facts = false

[context]
auto_compact_threshold_tokens = 100000
strategy = "sliding_window"
keep_recent_turns = 1

[tools]
builtin = ["fs_read"]
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"

[policy.budget]
max_turns = 10

[hooks]
max_stop_check_retries = 3
on_session_start = {{ executable = "{exec_toml}", args = ["verify_all", "--log", "{log_toml}"], timeout_ms = 10000, max_output_bytes = 65536, fail_closed = true }}
pre_model_call = {{ executable = "{exec_toml}", args = ["verify_all", "--log", "{log_toml}"], timeout_ms = 10000, max_output_bytes = 65536, fail_closed = true }}
pre_tool_use = {{ executable = "{exec_toml}", args = ["verify_all", "--log", "{log_toml}"], timeout_ms = 10000, max_output_bytes = 65536, fail_closed = true }}
post_tool_use = {{ executable = "{exec_toml}", args = ["verify_all", "--log", "{log_toml}"], timeout_ms = 10000, max_output_bytes = 65536, fail_closed = true }}
pre_compact = {{ executable = "{exec_toml}", args = ["verify_all", "--log", "{log_toml}"], timeout_ms = 10000, max_output_bytes = 65536, fail_closed = true }}
on_stop_check = {{ executable = "{exec_toml}", args = ["stop_check"], timeout_ms = 10000, max_output_bytes = 65536, fail_closed = true }}

[models]
primary = {{ provider_id = "openai", model_id = "gpt-4.1" }}
"#
    );

    let _: HarnessSaveResult = rpc_ok(
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws.workspace_id.clone(),
            name: "hooks_test".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml,
            },
            validate_only: false,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("Hooks Session".to_owned()),
            working_dir: None,
            worktree_path: None,
            parent_session_id: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("hooks_test".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    let t1: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Read hello.txt and produce verified output.".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let (stop1, evs) = wait_for_turn_finished(addr, &token, &session.session_id, &t1.turn_id).await;
    assert_eq!(stop1, TurnStopReason::Completed);

    // 2 回目の推論（[VERIFIED] 付き）まで完走したこと
    let combined_text: String = evs
        .iter()
        .filter_map(|e| match e {
            NormalizedAgentEvent::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(combined_text.contains("[VERIFIED]"));

    // 3 回目の LLM リクエストに on_stop_check 差し戻しフィードバックが含まれていること
    let requests = mock_llm.recorded_requests().await;
    assert_eq!(
        requests.len(),
        3,
        "expected 3 model calls (tool + rejected draft + verified)"
    );
    let third_req_str = serde_json::to_string(&requests[2].messages).expect("serialize messages");
    assert!(
        third_req_str.contains("missing [VERIFIED]"),
        "expected on_stop_check rejection reason in 3rd model call: {third_req_str}"
    );

    // session.compact で pre_compact フックを発火
    let compact_res: SessionCompactResult = rpc_ok(
        addr,
        &token,
        "session.compact",
        Some(SessionCompactParams {
            session_id: session.session_id.clone(),
            custom_instructions: None,
        }),
    )
    .await;
    assert!(compact_res.compacted);

    // 全フック実行トレース順序を検証
    let log_text = fs::read_to_string(&log_file).expect("read hooks log");
    let events: Vec<&str> = log_text.lines().collect();
    assert_eq!(
        events,
        vec![
            "on_session_start",
            "pre_model_call",
            "pre_tool_use",
            "post_tool_use",
            "pre_model_call",
            "pre_model_call",
            "pre_compact",
        ]
    );

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// シナリオ 4: 異種ドライバー混在ステージ DAG + 分離 Git Worktree + human_gate + Canvas 投影
// =============================================================================

#[tokio::test]
async fn シナリオ4_異種ドライバー混在dagと分離worktreeとhuman_gateとcanvas投影を実証する() {
    let tmp = TempDirGuard::new("scenario4");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    init_git_repo(&ws_dir);

    let mock_llm = MockLlmServer::start(vec![
        // Run 1 - design (nexum-harness)
        MockSseTurn {
            text_chunks: vec!["DESIGN_PLAN_V1".to_owned()],
            prompt_tokens: 40,
            completion_tokens: 10,
            ..Default::default()
        },
        // Run 1 - impl_b (nexum-harness, isolated worktree)
        MockSseTurn {
            text_chunks: vec!["IMPL_B_RESULT_OK".to_owned()],
            prompt_tokens: 50,
            completion_tokens: 10,
            ..Default::default()
        },
        // Run 2 (拒否ケース) - design (nexum-harness)
        MockSseTurn {
            text_chunks: vec!["DESIGN_PLAN_V2".to_owned()],
            prompt_tokens: 40,
            completion_tokens: 10,
            ..Default::default()
        },
        // Run 3 (workflow.cancel ケース) - design (nexum-harness)
        MockSseTurn {
            text_chunks: vec!["DESIGN_PLAN_V3".to_owned()],
            prompt_tokens: 40,
            completion_tokens: 10,
            ..Default::default()
        },
    ])
    .await;

    let (daemon, _) =
        start_test_daemon(data_dir, mock_llm.base_url(), vec![fast_mock_driver()]).await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("scenario4-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let _: SecretSetProviderKeyResult = rpc_ok(
        addr,
        &token,
        "secret.set_provider_key",
        Some(SecretSetProviderKeyParams {
            provider_id: "openai".to_owned(),
            api_key: "sk-test-scenario4".to_owned(),
        }),
    )
    .await;

    let harness_toml = r#"
schema_version = 1
name = "mixed_dag"
display_name = "Mixed Driver DAG"
description = "Heterogeneous drivers with isolated worktrees and human gate"

[prompt]
base_prompt = "Execute assigned workflow stage."
autoload_agents_md = false
include_environment_facts = false

[context]
auto_compact_threshold_tokens = 100000

[tools]
builtin = ["fs_read", "fs_list"]
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"

[policy.budget]
max_turns = 10

[hooks]
max_stop_check_retries = 1

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1" }

[workflow]
id = "mixed_pipeline"
display_name = "Design -> Gate -> Parallel Impl -> Review"
fail_fast = true

[[workflow.stages]]
id = "design"
display_name = "Design Stage"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "mixed_dag"
depends_on = []
worktree = { mode = "shared" }
prompt_template = "Design for: {{workflow_goal}}"

[[workflow.stages]]
id = "human_gate"
display_name = "Design Approval Gate"
kind = "human_gate"
depends_on = ["design"]
gate_prompt = "Approve design to launch parallel implementations?"

[[workflow.stages]]
id = "impl_a"
display_name = "Impl A (Mock)"
kind = "agent"
driver_id = "mock"
depends_on = ["human_gate"]
worktree = { mode = "isolated", branch_prefix = "wf-a" }
prompt_template = "Impl A based on: {{stages.design.output}}"

[[workflow.stages]]
id = "impl_b"
display_name = "Impl B (Harness)"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "mixed_dag"
depends_on = ["human_gate"]
worktree = { mode = "isolated", branch_prefix = "wf-b" }
prompt_template = "Impl B based on: {{stages.design.output}}"

[[workflow.stages]]
id = "review"
display_name = "Final Review (Mock)"
kind = "agent"
driver_id = "mock"
depends_on = ["impl_a", "impl_b"]
worktree = { mode = "shared" }
prompt_template = "Review A=[{{stages.impl_a.output}}] B=[{{stages.impl_b.output}}]"
"#;

    let _: HarnessSaveResult = rpc_ok(
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws.workspace_id.clone(),
            name: "mixed_dag".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    // --- Run 1: Approve human_gate → 並列分離 worktree 実行 → Completed ---
    let run1_res: WorkflowRunResult = rpc_ok(
        addr,
        &token,
        "workflow.run",
        Some(WorkflowRunParams {
            workspace_id: ws.workspace_id.clone(),
            harness_name: "mixed_dag".to_owned(),
            goal_prompt: "Build M3 workflow".to_owned(),
        }),
    )
    .await;
    let run1_id = run1_res.run.workflow_run_id.clone();

    // Canvas グラフに全 5 ステージノードと StageDependency エッジが投影されていること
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
        graph.nodes.len(),
        5,
        "expected 5 stage nodes in canvas graph"
    );
    let stage_dep_edges = graph
        .edges
        .iter()
        .filter(|e| e.kind == WorkflowEdgeKind::StageDependency)
        .count();
    assert_eq!(stage_dep_edges, 5, "expected 5 StageDependency edges");

    // human_gate 到達待機
    let waiting =
        wait_for_workflow_status(addr, &token, &run1_id, WorkflowRunStatus::WaitingGate).await;
    let gate_stage = waiting
        .stages
        .iter()
        .find(|s| s.stage_id == "human_gate")
        .expect("human_gate stage");
    assert_eq!(gate_stage.status, WorkflowStageRunStatus::WaitingGate);

    // human_gate の AttentionItem の blocked_downstream_count == 3 (impl_a, impl_b, review)
    let gate_att = wait_for_pending_attention(
        addr,
        &token,
        &ws.workspace_id,
        AttentionKind::StageOrBudgetGate,
    )
    .await;
    assert_eq!(
        gate_att.blocked_downstream_count, 3,
        "human_gate must block 3 downstream stages (impl_a, impl_b, review)"
    );

    // Approve で下流並列ステージを解禁
    let _: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: gate_att.attention_id,
            decision: AttentionDecision::Approve,
        }),
    )
    .await;

    let completed =
        wait_for_workflow_status(addr, &token, &run1_id, WorkflowRunStatus::Completed).await;
    assert!(
        completed
            .stages
            .iter()
            .all(|s| s.status == WorkflowStageRunStatus::Completed)
    );

    // impl_a と impl_b が異なる分離 Git worktree 上で実行されたこと
    let impl_a = completed
        .stages
        .iter()
        .find(|s| s.stage_id == "impl_a")
        .expect("impl_a");
    let impl_b = completed
        .stages
        .iter()
        .find(|s| s.stage_id == "impl_b")
        .expect("impl_b");
    let wt_a = impl_a.worktree_path.as_deref().expect("impl_a worktree");
    let wt_b = impl_b.worktree_path.as_deref().expect("impl_b worktree");
    assert_ne!(
        wt_a, wt_b,
        "parallel stages must use distinct isolated worktrees"
    );
    assert!(Path::new(wt_a).is_dir());
    assert!(Path::new(wt_b).is_dir());

    // review ステージが impl_a と impl_b の両出力テンプレートを受領したこと
    let review_sid = completed
        .stages
        .iter()
        .find(|s| s.stage_id == "review")
        .and_then(|s| s.session_id.as_deref())
        .expect("review session_id");
    let review_evs: SessionEventsResult = rpc_ok(
        addr,
        &token,
        "session.events",
        Some(SessionEventsParams {
            session_id: review_sid.to_owned(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(100),
        }),
    )
    .await;
    let review_prompt = review_evs
        .events
        .iter()
        .find_map(|e| match &e.event {
            NormalizedAgentEvent::UserMessage { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .expect("review user message");
    assert!(review_prompt.contains("IMPL_B_RESULT_OK"));
    assert!(review_prompt.contains("DESIGN_PLAN_V1"));

    // --- Run 2: human_gate 拒否 → 下流ステージが安全キャンセル/スキップ ---
    let run2_res: WorkflowRunResult = rpc_ok(
        addr,
        &token,
        "workflow.run",
        Some(WorkflowRunParams {
            workspace_id: ws.workspace_id.clone(),
            harness_name: "mixed_dag".to_owned(),
            goal_prompt: "Rejected workflow".to_owned(),
        }),
    )
    .await;
    let run2_id = run2_res.run.workflow_run_id.clone();
    let _ = wait_for_workflow_status(addr, &token, &run2_id, WorkflowRunStatus::WaitingGate).await;

    let gate_att2 = wait_for_pending_attention(
        addr,
        &token,
        &ws.workspace_id,
        AttentionKind::StageOrBudgetGate,
    )
    .await;
    let _: AttentionResolveResult = rpc_ok(
        addr,
        &token,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: gate_att2.attention_id,
            decision: AttentionDecision::Deny {
                reason: Some("design rejected".to_owned()),
            },
        }),
    )
    .await;

    let cancelled2 =
        wait_for_workflow_status(addr, &token, &run2_id, WorkflowRunStatus::Cancelled).await;
    for downstream in ["impl_a", "impl_b", "review"] {
        let st = cancelled2
            .stages
            .iter()
            .find(|s| s.stage_id == downstream)
            .expect("downstream stage");
        assert_eq!(st.status, WorkflowStageRunStatus::Skipped);
    }

    // --- Run 3: workflow.cancel RPC 検証 & workflow.list 検証 ---
    let run3_res: WorkflowRunResult = rpc_ok(
        addr,
        &token,
        "workflow.run",
        Some(WorkflowRunParams {
            workspace_id: ws.workspace_id.clone(),
            harness_name: "mixed_dag".to_owned(),
            goal_prompt: "Cancelled via RPC".to_owned(),
        }),
    )
    .await;
    let run3_id = run3_res.run.workflow_run_id.clone();
    let _ = wait_for_workflow_status(addr, &token, &run3_id, WorkflowRunStatus::WaitingGate).await;

    let cancel_res: WorkflowCancelResult = rpc_ok(
        addr,
        &token,
        "workflow.cancel",
        Some(WorkflowCancelParams {
            workflow_run_id: run3_id.clone(),
        }),
    )
    .await;
    assert!(cancel_res.cancelled);
    assert_eq!(cancel_res.run.status, WorkflowRunStatus::Cancelled);

    let list_res: WorkflowListResult = rpc_ok(
        addr,
        &token,
        "workflow.list",
        Some(WorkflowListParams {
            workspace_id: ws.workspace_id.clone(),
            limit: Some(10),
        }),
    )
    .await;
    assert_eq!(list_res.runs.len(), 3);

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// シナリオ 5: 秘密情報ゼロ漏洩バイナリスキャン & 認証境界
// =============================================================================

#[tokio::test]
async fn シナリオ5_秘密情報ゼロ漏洩バイナリスキャンと認証二層境界を実証する() {
    let tmp = TempDirGuard::new("scenario5");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws dir");

    let canary = "sk-nexum-m3-canary-998877";
    let mock_llm = MockLlmServer::start(vec![
        // 2 回目のターンは正常完走
        MockSseTurn {
            text_chunks: vec!["Completed safely without leaking secret.".to_owned()],
            prompt_tokens: 30,
            completion_tokens: 10,
            ..Default::default()
        },
    ])
    .await;
    // 1 回目のリクエストではサーバーが Authorization ヘッダ（カナリアキー）をエラー本文にエコーバックする
    mock_llm
        .push_error_response(
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"invalid auth header: {authorization}"}}"#,
        )
        .await;

    let (daemon, _) = start_test_daemon(
        data_dir.clone(),
        mock_llm.base_url(),
        vec![fast_mock_driver()],
    )
    .await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let mut rpc_bodies: Vec<String> = Vec::new();

    // WS クライアントを接続し、全配信封筒の文字列を収集する
    let ws_url = format!("ws://{addr}/ws");
    let mut ws_req = ws_url.into_client_request().expect("ws request");
    ws_req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).expect("auth header"),
    );
    let (ws_stream, _) = connect_async(ws_req).await.expect("connect ws");
    let (_, mut ws_read) = ws_stream.split();
    let captured_ws = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let captured_ws_bg = Arc::clone(&captured_ws);
    let ws_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_read.next().await {
            if let WsMessage::Text(text) = msg {
                let s = text.to_string();
                let _parsed: Result<WsServerEnvelope, _> = serde_json::from_str(&s);
                captured_ws_bg.lock().await.push(s);
            }
        }
    });

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("scenario5-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    // 1. カナリアキーを secret.set_provider_key で登録
    let (set_resp, set_body) = rpc_raw_with_body(
        addr,
        &token,
        "secret.set_provider_key",
        Some(
            serde_json::to_value(SecretSetProviderKeyParams {
                provider_id: "openai".to_owned(),
                api_key: canary.to_owned(),
            })
            .unwrap(),
        ),
    )
    .await;
    assert!(set_resp.error.is_none());
    rpc_bodies.push(set_body);

    // 2. secret.list_provider_keys に平文・マスク・文字数が一切含まれないこと
    let (list_resp, list_body) = rpc_raw_with_body(
        addr,
        &token,
        "secret.list_provider_keys",
        Some(serde_json::to_value(SecretListProviderKeysParams {}).unwrap()),
    )
    .await;
    assert!(list_resp.error.is_none());
    let list_result: SecretListProviderKeysResult =
        serde_json::from_value(list_resp.result.unwrap()).unwrap();
    assert!(list_result.backend_available);
    let openai_status = list_result
        .providers
        .iter()
        .find(|p| p.provider_id == "openai")
        .expect("openai status");
    assert!(openai_status.configured);
    assert!(openai_status.updated_at_ms.is_some());
    assert!(!list_body.contains(canary));
    assert!(!list_body.contains("998877"));
    rpc_bodies.push(list_body);

    // 3. 認証境界: 外部ドライバーへ harness_name を混在指定すると AuthBoundaryViolation で拒否
    let boundary_err = rpc_err(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "mock".to_owned(),
            title: Some("Boundary Test".to_owned()),
            working_dir: None,
            worktree_path: None,
            parent_session_id: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("default".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;
    assert_eq!(boundary_err, ErrorCode::AuthBoundaryViolation);

    // ワークフロー定義でも外部ドライバー + harness_name 混在が AuthBoundaryViolation で拒否されること
    let bad_wf_toml = r#"
schema_version = 1
name = "bad_boundary"
display_name = "Bad Boundary"
description = "Invalid mixed auth boundary"

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1" }

[workflow]
id = "bad_wf"
display_name = "Bad WF"

[[workflow.stages]]
id = "s1"
display_name = "Bad Stage"
kind = "agent"
driver_id = "mock"
harness_name = "default"
depends_on = []
"#;
    let wf_boundary_err = rpc_err(
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws.workspace_id.clone(),
            name: "bad_boundary".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: bad_wf_toml.to_owned(),
            },
            validate_only: true,
        }),
    )
    .await;
    assert_eq!(wf_boundary_err, ErrorCode::AuthBoundaryViolation);

    // 4. nexum-harness セッションでエラーエコーターンと正常完走ターンの両方を実行
    let session: SessionSummary = rpc_ok(
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("Canary Session".to_owned()),
            working_dir: None,
            worktree_path: None,
            parent_session_id: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("default".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // Turn 1: 401 エラー応答エコー（カナリアキーは [REDACTED] へ置換されること）
    let t1: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Trigger echoed auth error".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let (stop1, _) = wait_for_turn_finished(addr, &token, &session.session_id, &t1.turn_id).await;
    assert_eq!(stop1, TurnStopReason::Error);

    // Turn 2: 正常完走
    let t2: SessionSendTurnResult = rpc_ok(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "Complete normally".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    let (stop2, _) = wait_for_turn_finished(addr, &token, &session.session_id, &t2.turn_id).await;
    assert_eq!(stop2, TurnStopReason::Completed);

    let sessions_after: SessionListResult = rpc_ok(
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
    let current_session = sessions_after
        .sessions
        .iter()
        .find(|s| s.session_id == session.session_id)
        .expect("session must exist in session.list");
    assert_eq!(current_session.status, SessionStatus::Idle);

    // session.events の生レスポンスもスキャン対象に追加
    let (_, events_body) = rpc_raw_with_body(
        addr,
        &token,
        "session.events",
        Some(
            serde_json::to_value(SessionEventsParams {
                session_id: session.session_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(500),
            })
            .unwrap(),
        ),
    )
    .await;
    rpc_bodies.push(events_body);

    // secret.delete_provider_key も検証
    let (del_resp, del_body) = rpc_raw_with_body(
        addr,
        &token,
        "secret.delete_provider_key",
        Some(
            serde_json::to_value(SecretDeleteProviderKeyParams {
                provider_id: "openai".to_owned(),
            })
            .unwrap(),
        ),
    )
    .await;
    assert!(del_resp.error.is_none());
    let del_res: SecretDeleteProviderKeyResult =
        serde_json::from_value(del_resp.result.unwrap()).unwrap();
    assert!(del_res.deleted);
    assert!(!del_res.status.configured);
    rpc_bodies.push(del_body);

    // デーモンを安全停止して DB ファイルをフラッシュし、WS 受信タスクをドレインしてから回収
    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
    let mut ws_task = ws_task;
    if tokio::time::timeout(Duration::from_millis(500), &mut ws_task)
        .await
        .is_err()
    {
        ws_task.abort();
    }

    // 5. 全 RPC 応答・全 WS 封筒・state.db / state.db-wal / state.db-shm の生バイト列を走査しカナリア 0 バイトを厳密実証
    let canary_bytes = canary.as_bytes();
    for (idx, body) in rpc_bodies.iter().enumerate() {
        assert!(
            !contains_subslice(body.as_bytes(), canary_bytes),
            "canary leaked in RPC response #{idx}"
        );
    }

    let ws_messages = captured_ws.lock().await;
    assert!(
        !ws_messages.is_empty(),
        "expected WS envelopes to be captured"
    );
    for (idx, msg) in ws_messages.iter().enumerate() {
        assert!(
            !contains_subslice(msg.as_bytes(), canary_bytes),
            "canary leaked in WS envelope #{idx}"
        );
    }

    for db_name in ["state.db", "state.db-wal", "state.db-shm"] {
        let path = data_dir.join(db_name);
        if path.exists() {
            let raw_bytes = fs::read(&path).expect("read sqlite file bytes");
            assert!(
                !contains_subslice(&raw_bytes, canary_bytes),
                "canary secret leaked into SQLite file: {}",
                path.display()
            );
        }
    }
}

// =============================================================================
// 回帰テスト: キー未登録時の SecretNotConfigured RPC 伝播
// =============================================================================

#[tokio::test]
async fn 回帰_apiキー未登録時のsession_send_turnがsecret_not_configuredをrpc伝播する() {
    let tmp = TempDirGuard::new("reg_secret_not_configured");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws dir");

    let mock_llm = MockLlmServer::start(vec![]).await;
    let (daemon, _) = start_test_daemon(data_dir, mock_llm.base_url(), vec![]).await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("no-key-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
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
            driver_id: "nexum-harness".to_owned(),
            title: Some("No Key Session".to_owned()),
            working_dir: None,
            worktree_path: None,
            parent_session_id: None,
            resume_external_id: None,
            fork_session: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("default".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // API キー未登録のまま send_turn すると、LLM 通信前に SecretNotConfigured で拒否されること
    let err_code = rpc_err(
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id,
            prompt: "This must fail before contacting LLM".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;
    assert_eq!(err_code, ErrorCode::SecretNotConfigured);
    assert!(
        mock_llm.recorded_requests().await.is_empty(),
        "must not send any HTTP request when provider key is missing"
    );

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
}

// =============================================================================
// 回帰テスト: fail_fast=true 並列実行中の片方失敗 + 兄弟 human_gate ハング防止 & Attention 失効
// =============================================================================

#[tokio::test]
async fn 回帰_fail_fast並列実行で片方失敗時に兄弟human_gateがハングせずfailedとattention失効で終了する()
 {
    let tmp = TempDirGuard::new("reg_fail_fast_gate");
    let data_dir = tmp.path.join("data");
    let ws_dir = tmp.path.join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws dir");

    let mock_llm = MockLlmServer::start(vec![]).await;
    // Agent ステージを即座に 500 エラーで失敗させる
    mock_llm
        .push_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"message":"simulated stage failure"}}"#,
        )
        .await;

    let (daemon, _) = start_test_daemon(data_dir, mock_llm.base_url(), vec![]).await;
    let addr = daemon.addr;
    let token = daemon.token.clone();

    let ws: WorkspaceRecord = rpc_ok(
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("fail-fast-ws".to_owned()),
            root_path: ws_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let _: SecretSetProviderKeyResult = rpc_ok(
        addr,
        &token,
        "secret.set_provider_key",
        Some(SecretSetProviderKeyParams {
            provider_id: "openai".to_owned(),
            api_key: "sk-test-failfast".to_owned(),
        }),
    )
    .await;

    // 兄弟として human_gate と失敗する agent ステージを同時並列起動する DAG（fail_fast = true）
    let wf_toml = r#"
schema_version = 1
name = "fail_fast_gate_wf"
display_name = "Fail Fast With Sibling Gate"
description = "Regression test for fail_fast aborting sibling human_gate"

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1" }

[workflow]
id = "ff_gate_dag"
display_name = "FF Gate DAG"
fail_fast = true

[[workflow.stages]]
id = "sibling_gate"
display_name = "Sibling Human Gate"
kind = "human_gate"
depends_on = []
gate_prompt = "This gate should be cancelled when failing_agent fails"

[[workflow.stages]]
id = "failing_agent"
display_name = "Failing Agent"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "fail_fast_gate_wf"
depends_on = []
prompt_template = "Trigger failure for {{workflow_goal}}"

[[workflow.stages]]
id = "final_stage"
display_name = "Final Stage"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "fail_fast_gate_wf"
depends_on = ["sibling_gate", "failing_agent"]
"#;

    let _: HarnessSaveResult = rpc_ok(
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws.workspace_id.clone(),
            name: "fail_fast_gate_wf".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: wf_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    let run_res: WorkflowRunResult = rpc_ok(
        addr,
        &token,
        "workflow.run",
        Some(WorkflowRunParams {
            workspace_id: ws.workspace_id.clone(),
            harness_name: "fail_fast_gate_wf".to_owned(),
            goal_prompt: "Test fail_fast with sibling human_gate".to_owned(),
        }),
    )
    .await;
    let run_id = run_res.run.workflow_run_id;

    // 兄弟 human_gate を解決しなくてもハングせず Failed で確実に終了すること
    let failed = wait_for_workflow_status(addr, &token, &run_id, WorkflowRunStatus::Failed).await;
    let failing_stage = failed
        .stages
        .iter()
        .find(|s| s.stage_id == "failing_agent")
        .expect("failing_agent stage");
    assert_eq!(failing_stage.status, WorkflowStageRunStatus::Failed);

    let sibling_gate = failed
        .stages
        .iter()
        .find(|s| s.stage_id == "sibling_gate")
        .expect("sibling_gate stage");
    assert_eq!(sibling_gate.status, WorkflowStageRunStatus::Cancelled);
    assert!(sibling_gate.active_attention_id.is_none());

    // 未解決のまま残った Pending Attention が 0 件（失効済み）であること
    let pending_after: AttentionListResult = rpc_ok(
        addr,
        &token,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws.workspace_id.clone()),
            session_id: None,
            status: Some(AttentionStatus::Pending),
            limit: Some(50),
        }),
    )
    .await;
    assert!(
        pending_after.items.is_empty(),
        "sibling human_gate attention must be expired on fail_fast, got: {:?}",
        pending_after.items
    );

    let _: SystemShutdownResult = rpc_ok(addr, &token, "system.shutdown", None::<Value>).await;
    daemon.wait().await.expect("daemon shutdown");
}
