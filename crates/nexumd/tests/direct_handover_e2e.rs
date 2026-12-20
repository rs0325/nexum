#![forbid(unsafe_code)]
//! v1.3 Wave 3a E2E テスト:
//! 1. 稼働中 WAL T3 Code V2 SQLite DB → WS 0 件状態から自動 WS 作成（外部リンクド Git worktree 分離・
//!    `WorkspaceUpdated` → `SessionImported` 順序検証・元 SQLite/WAL バイト不変）
//! 2. `DirectHandover` 永続 32 KiB 自己引継ぎ（デーモン再起動跨ぎ・初回失敗リトライ耐性・
//!    `UserMessage` 非汚染・2 ターン目非再注入）
//! 3. 認証二層境界検証（CLI 不在かつ API キー未登録時に `nexum-harness` へ無断フォールバックせず
//!    `ReadOnlyArchive` になること）

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use futures_util::StreamExt;
use nexum_contracts::{
    AuthLayer, DaemonEvent, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode,
    ImportContinuationMode, ImportDiscoverResult, ImportExecuteResult, ImportPreviewResult,
    ImportSourceKind, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, NormalizedAgentEvent,
    SessionEventsResult, SessionSendTurnResult, TurnStopReason, WsServerEnvelope,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::presets::load_builtin_external_agents;
use nexum_core::secrets::{SecretStore, SecretStoreError, SecretString};
use nexum_importer::ImporterRegistry;
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue as TungHeaderValue;

// =========================================================================
// 共通テストヘルパー（InMemorySecretStore 必須注入・RPC/WS・Git・モックドライバー）
// =========================================================================

#[derive(Default)]
struct InMemorySecretStore {
    map: Mutex<HashMap<String, String>>,
}

impl InMemorySecretStore {
    fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for InMemorySecretStore {
    fn is_available(&self) -> Result<(), SecretStoreError> {
        Ok(())
    }

    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: SecretString,
    ) -> Result<(), SecretStoreError> {
        self.map
            .lock()
            .expect("lock secret store")
            .insert(provider_id.to_owned(), secret.expose_secret().to_owned());
        Ok(())
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<SecretString>, SecretStoreError> {
        Ok(self
            .map
            .lock()
            .expect("lock secret store")
            .get(provider_id)
            .cloned()
            .map(SecretString::new))
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        Ok(self
            .map
            .lock()
            .expect("lock secret store")
            .remove(provider_id)
            .is_some())
    }
}

struct UnavailableMockDriver {
    id: String,
}

impl AgentDriver for UnavailableMockDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: true,
            supports_fork_session: false,
            supports_cancel: false,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
            supports_mid_turn_steer: false,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: false,
                resolved_command: None,
                reason: Some("unavailable in deterministic test".to_owned()),
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        _event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async { Err(DriverError::Unavailable("unavailable".to_owned())) })
    }
}

fn unavailable_builtin_plan_cli_drivers() -> Vec<Arc<dyn AgentDriver>> {
    let mut ids: BTreeSet<String> = [
        "claude-cli",
        "acp:codex",
        "acp:gemini",
        "acp:agy",
        "acp:opencode",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    for preset in load_builtin_external_agents() {
        ids.insert(preset.id);
    }
    for driver in nexum_extensions::extra_drivers() {
        ids.insert(driver.driver_id().to_owned());
    }

    ids.into_iter()
        .map(|id| Arc::new(UnavailableMockDriver { id }) as Arc<dyn AgentDriver>)
        .collect()
}

struct CapturePlanCliDriver {
    id: &'static str,
    captured_prompts: Arc<Mutex<Vec<String>>>,
    fail_next: Arc<AtomicBool>,
}

struct CapturePlanCliLive {
    tx: mpsc::Sender<NormalizedAgentEvent>,
    captured_prompts: Arc<Mutex<Vec<String>>>,
    fail_next: Arc<AtomicBool>,
}

impl AgentDriver for CapturePlanCliDriver {
    fn driver_id(&self) -> &str {
        self.id
    }

    fn display_name(&self) -> &str {
        "Mock Capture PlanCli Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: false,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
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
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let captured_prompts = Arc::clone(&self.captured_prompts);
        let fail_next = Arc::clone(&self.fail_next);
        Box::pin(async move {
            Ok(Arc::new(CapturePlanCliLive {
                tx: event_tx,
                captured_prompts,
                fail_next,
            }) as Arc<dyn LiveSession>)
        })
    }
}

impl LiveSession for CapturePlanCliLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(DriverError::ProcessFailed(
                    "simulated transient send_turn failure".to_owned(),
                ));
            }
            self.captured_prompts.lock().unwrap().push(input.prompt);
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: input.turn_id.clone(),
                    delta: "Handover acknowledged.".to_owned(),
                })
                .await;
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TurnFinished {
                    turn_id: input.turn_id,
                    stop_reason: TurnStopReason::Completed,
                })
                .await;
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

async fn start_test_daemon(
    data_dir: PathBuf,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
    secrets: Arc<InMemorySecretStore>,
) -> RunningDaemon {
    let options = DaemonOptions {
        secret_store: Some(secrets as Arc<dyn SecretStore>),
        importer_registry: Some(Arc::new(ImporterRegistry::with_builtin())),
        ..DaemonOptions::default()
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    };
    start_daemon_with_options(config, extra_drivers, options)
        .await
        .expect("start test daemon")
}

async fn rpc_call_raw(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> (StatusCode, Value) {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params,
    };
    let resp = client
        .post(format!("http://{addr}/api/rpc"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .json(&req)
        .send()
        .await
        .expect("send rpc");
    let status = resp.status();
    let body: Value = resp.json().await.expect("parse rpc json");
    (status, body)
}

async fn rpc_ok<T: DeserializeOwned>(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> T {
    let (status, body) = rpc_call_raw(client, addr, token, method, params).await;
    assert_eq!(status, StatusCode::OK, "rpc {method} HTTP error: {body}");
    let rpc_resp: JsonRpcResponse = serde_json::from_value(body).expect("parse JsonRpcResponse");
    assert!(
        rpc_resp.error.is_none(),
        "rpc {method} returned error: {:?}",
        rpc_resp.error
    );
    serde_json::from_value(rpc_resp.result.expect("missing result")).expect("deserialize result")
}

fn init_git_repo_with_external_worktree(tmp: &Path) -> (PathBuf, PathBuf) {
    let main_repo = tmp.join("main-project");
    fs::create_dir_all(&main_repo).expect("create main_repo");

    let run = |dir: &Path, args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    };

    run(&main_repo, &["init", "-b", "main"]);
    run(
        &main_repo,
        &["config", "user.email", "dev-fixture@example.invalid"],
    );
    run(&main_repo, &["config", "user.name", "Dev Fixture"]);
    fs::write(main_repo.join("README.md"), "nexum handover fixture\n").expect("write readme");
    run(&main_repo, &["add", "README.md"]);
    run(&main_repo, &["commit", "-m", "initial commit"]);

    let external_wt = tmp.join("external-wt").join("wt-task-1");
    fs::create_dir_all(external_wt.parent().unwrap()).expect("create external wt parent");
    let wt_status = std::process::Command::new("git")
        .arg("-C")
        .arg(&main_repo)
        .args(["worktree", "add", "-b", "feature/direct-handover", "--"])
        .arg(&external_wt)
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .expect("git worktree add");
    assert!(wt_status.success(), "git worktree add failed");

    (main_repo, external_wt)
}

async fn create_live_wal_t3_v2_db(
    db_path: &Path,
    thread_id: &str,
    workspace_root: &str,
    worktree_path: Option<&str>,
    provider: &str,
    messages: &[(&str, &str)],
) -> SqlitePool {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("open live wal pool");
    sqlx::query("PRAGMA wal_autocheckpoint = 0;")
        .execute(&pool)
        .await
        .expect("disable wal autocheckpoint");

    sqlx::query(
        r#"
        CREATE TABLE orchestration_v2_projection_projects (
            project_id TEXT PRIMARY KEY,
            workspace_root TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            workspace_root TEXT,
            worktree_path TEXT,
            default_provider TEXT,
            active_provider_thread_id TEXT,
            model_selection_json TEXT,
            updated_at INTEGER,
            deleted_at INTEGER
        );
        CREATE TABLE orchestration_v2_projection_messages (
            id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT,
            reasoning TEXT,
            tool_name TEXT,
            tool_input_json TEXT,
            tool_output_json TEXT,
            created_at INTEGER
        );
        "#,
    )
    .execute(&pool)
    .await
    .expect("create v2 tables");

    sqlx::query(
        "INSERT INTO orchestration_v2_projection_projects (project_id, workspace_root) VALUES ('proj-1', ?1)",
    )
    .bind(workspace_root)
    .execute(&pool)
    .await
    .expect("insert project");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, workspace_root, worktree_path, default_provider, active_provider_thread_id, model_selection_json, updated_at, deleted_at)
           VALUES (?1, 'proj-1', 'T3 Direct Handover Thread', ?2, ?3, ?4, NULL, ?5, 1710000100000, NULL)"#,
    )
    .bind(thread_id)
    .bind(workspace_root)
    .bind(worktree_path)
    .bind(provider)
    .bind(format!(r#"{{"provider":"{provider}"}}"#))
    .execute(&pool)
    .await
    .expect("insert thread");

    for (idx, (role, content)) in messages.iter().enumerate() {
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_messages
               (id, thread_id, seq, role, content, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#,
        )
        .bind(format!("msg-{idx}"))
        .bind(thread_id)
        .bind((idx + 1) as i64)
        .bind(role)
        .bind(content)
        .bind(1710000100000i64 + (idx as i64) * 1000)
        .execute(&pool)
        .await
        .expect("insert message");
    }

    pool
}

fn sha256_file(path: &Path) -> Vec<u8> {
    let bytes = fs::read(path).expect("read file for sha256");
    Sha256::digest(&bytes).to_vec()
}

fn companion_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn normalize_path_for_assert(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let clean = nexum_core::security::strip_windows_verbatim_prefix(canonical);
    #[cfg(windows)]
    {
        clean.to_string_lossy().to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        clean.to_string_lossy().into_owned()
    }
}

// =========================================================================
// E2E 1: 稼働中 WAL T3 Code V2 DB → 0 WS から自動 WS 作成・worktree 保全・
//        WorkspaceUpdated -> SessionImported 順序・元 DB/WAL バイト不変
// =========================================================================

#[tokio::test]
async fn e2e_1_live_wal_t3_v2_auto_workspace_external_worktree_and_event_order() {
    let tmp = TempDir::new().expect("tempdir");
    let (main_repo, external_wt) = init_git_repo_with_external_worktree(tmp.path());
    let t3_dir = tmp.path().join("t3-userdata");
    fs::create_dir_all(&t3_dir).expect("create t3 dir");
    let db_path = t3_dir.join("statev2.sqlite");

    let wt_str = external_wt.to_string_lossy().into_owned();
    let live_pool = create_live_wal_t3_v2_db(
        &db_path,
        "thr-wal-001",
        &wt_str,
        Some(&wt_str),
        "claudeAgent",
        &[
            ("user", "Investigate direct_handover_marker_alpha"),
            ("assistant", "Found alpha in external linked worktree."),
        ],
    )
    .await;

    let wal_path = companion_path(&db_path, "-wal");
    assert!(
        wal_path.exists(),
        "WAL file must exist while writer pool is open"
    );
    let db_hash_before = sha256_file(&db_path);
    let wal_hash_before = sha256_file(&wal_path);

    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let fail_next = Arc::new(AtomicBool::new(false));
    let mut drivers = unavailable_builtin_plan_cli_drivers();
    drivers.push(Arc::new(CapturePlanCliDriver {
        id: "claude-cli",
        captured_prompts: Arc::clone(&captured_prompts),
        fail_next: Arc::clone(&fail_next),
    }));

    let secrets = Arc::new(InMemorySecretStore::new());
    let daemon = start_test_daemon(tmp.path().join("daemon-data"), drivers, secrets).await;
    let client = Client::new();

    // WebSocket を購読して WorkspaceUpdated -> SessionImported の厳密順序を観測する
    let mut ws_req = format!("ws://{}/ws", daemon.addr)
        .into_client_request()
        .expect("ws request");
    ws_req.headers_mut().insert(
        "authorization",
        TungHeaderValue::from_str(&format!("Bearer {}", daemon.token)).unwrap(),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect ws");

    // 1. import.discover（WS 0 件状態）
    let discovered: ImportDiscoverResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.discover",
        Some(json!({
            "source_kinds": ["t3_code"],
            "custom_path": db_path.to_string_lossy(),
        })),
    )
    .await;
    assert_eq!(discovered.candidates.len(), 1);
    let cand = &discovered.candidates[0];
    assert_eq!(cand.source_kind, ImportSourceKind::T3Code);
    assert_eq!(cand.source_session_key, "t3_code:thr-wal-001");
    assert!(!cand.already_imported);
    assert!(cand.matched_workspace_id.is_none());
    assert!(cand.workspace_will_be_created);
    assert_eq!(
        normalize_path_for_assert(Path::new(
            cand.resolved_workspace_root
                .as_deref()
                .expect("resolved root")
        )),
        normalize_path_for_assert(&main_repo)
    );

    // 2. import.preview（source_session_key 伝達 + 自動割当先予測）
    let preview: ImportPreviewResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.preview",
        Some(json!({
            "source_kind": "t3_code",
            "source_path": db_path.to_string_lossy(),
            "source_session_key": "t3_code:thr-wal-001",
        })),
    )
    .await;
    assert_eq!(preview.source_session_key, "t3_code:thr-wal-001");
    assert!(preview.workspace_will_be_created);
    assert_eq!(preview.turn_count, 2);

    // 3. import.execute（workspace_id 省略 → 自動 WS 作成 + 外部リンクド worktree 保全）
    let executed: ImportExecuteResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.execute",
        Some(json!({
            "source_kind": "t3_code",
            "source_path": db_path.to_string_lossy(),
            "source_session_key": "t3_code:thr-wal-001",
        })),
    )
    .await;

    assert!(executed.workspace_created);
    assert!(executed.workspace.is_git_repo);
    assert_eq!(
        normalize_path_for_assert(Path::new(&executed.workspace.root_path)),
        normalize_path_for_assert(&main_repo)
    );
    assert_eq!(
        normalize_path_for_assert(Path::new(
            executed
                .session
                .worktree_path
                .as_deref()
                .expect("worktree_path must be preserved")
        )),
        normalize_path_for_assert(&external_wt)
    );
    assert_eq!(
        executed.continuation_mode,
        ImportContinuationMode::DirectHandover
    );
    assert_eq!(executed.session.driver_id, "claude-cli");

    // 4. WS イベント順序検証: WorkspaceUpdated が SessionImported より先に届くこと
    let mut ws_updated_seq: Option<u64> = None;
    let mut session_imported_seq: Option<u64> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (ws_updated_seq.is_none() || session_imported_seq.is_none())
        && tokio::time::Instant::now() < deadline
    {
        let next_msg = tokio::time::timeout(Duration::from_millis(500), ws_stream.next()).await;
        if let Ok(Some(Ok(WsMessage::Text(text)))) = next_msg
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&text)
        {
            match env.event {
                DaemonEvent::WorkspaceUpdated { ref workspace }
                    if workspace.workspace_id == executed.workspace.workspace_id =>
                {
                    ws_updated_seq = Some(env.seq_id);
                }
                DaemonEvent::SessionImported { ref session, .. }
                    if session.session_id == executed.session.session_id =>
                {
                    session_imported_seq = Some(env.seq_id);
                }
                _ => {}
            }
        }
    }
    let ws_seq = ws_updated_seq.expect("WorkspaceUpdated event must be emitted");
    let imp_seq = session_imported_seq.expect("SessionImported event must be emitted");
    assert!(
        ws_seq < imp_seq,
        "WorkspaceUpdated (seq={ws_seq}) must precede SessionImported (seq={imp_seq})"
    );

    // 5. 元 SQLite / WAL ファイルのバイト列が 1 ビットも変更されていないこと
    assert_eq!(sha256_file(&db_path), db_hash_before);
    assert_eq!(sha256_file(&wal_path), wal_hash_before);

    live_pool.close().await;
    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =========================================================================
// E2E 2: DirectHandover 永続 32 KiB 自己引継ぎ（デーモン再起動跨ぎ・
//        初回送信失敗リトライ耐性・UserMessage 非汚染・2 ターン目非再注入）
// =========================================================================

#[tokio::test]
async fn e2e_2_direct_handover_persists_across_restart_retry_and_clears_after_success() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("plain-ws");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");
    let data_dir = tmp.path().join("daemon-data");

    let db_path = tmp.path().join("statev2.sqlite");
    let long_tail = "日本語コンテキスト履歴_".repeat(200);
    let live_pool = create_live_wal_t3_v2_db(
        &db_path,
        "thr-self-handover-001",
        &ws_dir.to_string_lossy(),
        None,
        "claudeAgent",
        &[
            ("user", "Initial question about handover_secret_token_9876"),
            ("assistant", &long_tail),
        ],
    )
    .await;

    let captured_1 = Arc::new(Mutex::new(Vec::new()));
    let fail_1 = Arc::new(AtomicBool::new(false));
    let mut drivers_1 = unavailable_builtin_plan_cli_drivers();
    drivers_1.push(Arc::new(CapturePlanCliDriver {
        id: "claude-cli",
        captured_prompts: Arc::clone(&captured_1),
        fail_next: Arc::clone(&fail_1),
    }));

    let secrets_1 = Arc::new(InMemorySecretStore::new());
    let daemon_1 = start_test_daemon(data_dir.clone(), drivers_1, secrets_1).await;
    let client = Client::new();

    let executed: ImportExecuteResult = rpc_ok(
        &client,
        daemon_1.addr,
        &daemon_1.token,
        "import.execute",
        Some(json!({
            "source_kind": "t3_code",
            "source_path": db_path.to_string_lossy(),
            "source_session_key": "t3_code:thr-self-handover-001",
        })),
    )
    .await;
    assert_eq!(
        executed.continuation_mode,
        ImportContinuationMode::DirectHandover
    );
    let session_id = executed.session.session_id.clone();

    // 初回ターン送信前にデーモンを完全シャットダウン → 同一 DB で再起動
    daemon_1.request_shutdown();
    daemon_1.wait().await.expect("first daemon shutdown");
    live_pool.close().await;

    let captured_2 = Arc::new(Mutex::new(Vec::new()));
    let fail_2 = Arc::new(AtomicBool::new(true));
    let mut drivers_2 = unavailable_builtin_plan_cli_drivers();
    drivers_2.push(Arc::new(CapturePlanCliDriver {
        id: "claude-cli",
        captured_prompts: Arc::clone(&captured_2),
        fail_next: Arc::clone(&fail_2),
    }));
    let secrets_2 = Arc::new(InMemorySecretStore::new());
    let daemon_2 = start_test_daemon(data_dir, drivers_2, secrets_2).await;

    // 1. 再起動後の初回送信を意図的に失敗させる → self_handover_upto_seq_id はクリアされない
    let (_st_fail, body_fail) = rpc_call_raw(
        &client,
        daemon_2.addr,
        &daemon_2.token,
        "session.send_turn",
        Some(json!({
            "session_id": session_id,
            "prompt": "failed_attempt_should_not_enter_handover_block",
        })),
    )
    .await;
    assert!(
        body_fail["error"].is_object(),
        "first simulated failure must return RPC error"
    );

    // 2. リトライ送信 → 成功し、再起動前の取り込み履歴のみが 32 KiB 上限内で注入されること
    let retry_prompt = "Continue from the imported context";
    let retry_turn: SessionSendTurnResult = rpc_ok(
        &client,
        daemon_2.addr,
        &daemon_2.token,
        "session.send_turn",
        Some(json!({
            "session_id": session_id,
            "prompt": retry_prompt,
        })),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_2.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    {
        let prompts = captured_2.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        let p0 = &prompts[0];
        assert!(p0.starts_with("<prior_conversation_context>\n"));
        assert!(p0.contains("handover_secret_token_9876"));
        assert!(p0.contains("日本語コンテキスト履歴_"));
        assert!(
            !p0.contains("failed_attempt_should_not_enter_handover_block"),
            "failed attempt must not leak into handover block"
        );
        assert!(p0.ends_with(retry_prompt));
        let block_len = p0.len() - retry_prompt.len();
        assert!(
            block_len <= 32 * 1024,
            "handover block must be <= 32 KiB, got {block_len}"
        );
    }

    // UI の UserMessage イベントには生プロンプトのみ保存されていること
    let events: SessionEventsResult = rpc_ok(
        &client,
        daemon_2.addr,
        &daemon_2.token,
        "session.events",
        Some(json!({ "session_id": session_id })),
    )
    .await;
    let retry_user_ev = events
        .events
        .iter()
        .find_map(|e| match &e.event {
            NormalizedAgentEvent::UserMessage { content, .. } if content == retry_prompt => {
                Some(content)
            }
            _ => None,
        })
        .expect("raw UserMessage must exist");
    assert!(!retry_user_ev.contains("<prior_conversation_context>"));

    // 3. ターン完了待ち後、2 ターン目を送信 → 自己引継ぎは二度と注入されないこと
    let deadline_turn = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline_turn {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            daemon_2.addr,
            &daemon_2.token,
            "session.events",
            Some(json!({ "session_id": session_id })),
        )
        .await;
        if evs.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TurnFinished { turn_id, .. } if turn_id == &retry_turn.turn_id
            )
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let second_prompt = "Second turn raw prompt only";
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        daemon_2.addr,
        &daemon_2.token,
        "session.send_turn",
        Some(json!({
            "session_id": session_id,
            "prompt": second_prompt,
        })),
    )
    .await;

    let deadline_2 = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_2.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline_2 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    {
        let prompts = captured_2.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[1], second_prompt);
        assert!(!prompts[1].contains("<prior_conversation_context>"));
    }

    daemon_2.request_shutdown();
    daemon_2.wait().await.expect("second daemon shutdown");
}

// =========================================================================
// E2E 3: 認証境界検証（CLI 不在かつ API キー未登録時、nexum-harness へ無断
//        フォールバックせず ReadOnlyArchive (import:*) になること）
// =========================================================================

#[tokio::test]
async fn e2e_3_auth_boundary_no_cli_and_no_api_key_falls_back_to_read_only_archive() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("readonly-ws");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");
    let db_path = tmp.path().join("statev2.sqlite");

    let live_pool = create_live_wal_t3_v2_db(
        &db_path,
        "thr-readonly-001",
        &ws_dir.to_string_lossy(),
        None,
        "claudeAgent",
        &[
            ("user", "Archive only test message"),
            ("assistant", "Stored safely."),
        ],
    )
    .await;

    // すべての PlanCli ドライバーを不在にし、InMemorySecretStore にも API キーを一切登録しない
    let drivers = unavailable_builtin_plan_cli_drivers();
    let empty_secrets = Arc::new(InMemorySecretStore::new());
    let daemon = start_test_daemon(tmp.path().join("daemon-data"), drivers, empty_secrets).await;
    let client = Client::new();

    let executed: ImportExecuteResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.execute",
        Some(json!({
            "source_kind": "t3_code",
            "source_path": db_path.to_string_lossy(),
            "source_session_key": "t3_code:thr-readonly-001",
        })),
    )
    .await;

    assert_eq!(
        executed.continuation_mode,
        ImportContinuationMode::ReadOnlyArchive,
        "must not silently fall back to nexum-harness when no API key is configured"
    );
    assert_eq!(executed.session.driver_id, "import:t3_code");
    assert!(executed.session.external_session_id.is_none());

    // ReadOnlyArchive (import:*) セッションへの送信は DriverUnavailable で安全に拒否されること
    let (send_status, send_body) = rpc_call_raw(
        &client,
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(json!({
            "session_id": executed.session.session_id,
            "prompt": "Attempt to send turn to read-only archive",
        })),
    )
    .await;
    assert_eq!(send_status, StatusCode::OK);
    let send_resp: JsonRpcResponse =
        serde_json::from_value(send_body).expect("parse JsonRpcResponse for send_turn");
    let send_err = send_resp
        .error
        .expect("ReadOnlyArchive session must reject session.send_turn");
    assert_eq!(send_err.code, ErrorCode::DriverUnavailable);

    live_pool.close().await;
    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =========================================================================
// E2E 4: workspace_root_override の厳格検証（UNC・デバイス・予約名・NUL・
//        未存在・通常ファイル指定を拒否し、cwd_hint へ無断フォールバックしない）
// =========================================================================

#[tokio::test]
async fn e2e_4_import_execute_rejects_invalid_workspace_root_override() {
    let tmp = TempDir::new().expect("tempdir");
    let valid_ws_dir = tmp.path().join("valid-cwd-ws");
    fs::create_dir_all(&valid_ws_dir).expect("create valid_ws_dir");
    let regular_file = tmp.path().join("not-a-directory.txt");
    fs::write(&regular_file, "hello").expect("write regular file");
    let missing_dir = tmp.path().join("does-not-exist-ws");

    let db_path = tmp.path().join("statev2.sqlite");
    let live_pool = create_live_wal_t3_v2_db(
        &db_path,
        "thr-override-guard-001",
        &valid_ws_dir.to_string_lossy(),
        None,
        "claudeAgent",
        &[("user", "Override security test"), ("assistant", "Ack")],
    )
    .await;

    let drivers = unavailable_builtin_plan_cli_drivers();
    let secrets = Arc::new(InMemorySecretStore::new());
    let daemon = start_test_daemon(tmp.path().join("daemon-data"), drivers, secrets).await;
    let client = Client::new();

    let invalid_cases = [
        (r"\\server\share".to_owned(), ErrorCode::PathDenied),
        ("//server/share".to_owned(), ErrorCode::PathDenied),
        (r"\\.\COM1".to_owned(), ErrorCode::PathDenied),
        ("CON .txt".to_owned(), ErrorCode::PathDenied),
        ("bad\0path".to_owned(), ErrorCode::PathDenied),
        (
            missing_dir.to_string_lossy().into_owned(),
            ErrorCode::InvalidParams,
        ),
        (
            regular_file.to_string_lossy().into_owned(),
            ErrorCode::InvalidParams,
        ),
    ];

    for (bad_override, expected_code) in invalid_cases {
        let (status, body) = rpc_call_raw(
            &client,
            daemon.addr,
            &daemon.token,
            "import.execute",
            Some(json!({
                "source_kind": "t3_code",
                "source_path": db_path.to_string_lossy(),
                "source_session_key": "t3_code:thr-override-guard-001",
                "workspace_root_override": bad_override,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "expected JSON-RPC error response");
        let resp: JsonRpcResponse = serde_json::from_value(body).expect("parse JsonRpcResponse");
        let err = resp
            .error
            .unwrap_or_else(|| panic!("expected rejection for override {bad_override:?}"));
        assert_eq!(
            err.code, expected_code,
            "unexpected error code for override {bad_override:?}: {err:?}"
        );
    }

    // いずれの拒否ケースでも cwd_hint へのフォールバックによる WS 自動作成が起きていないこと
    let ws_list: Value = rpc_ok(&client, daemon.addr, &daemon.token, "workspace.list", None).await;
    assert_eq!(
        ws_list["workspaces"].as_array().map(Vec::len),
        Some(0),
        "rejected overrides must not silently fall back to cwd_hint and create a workspace"
    );

    live_pool.close().await;
    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =========================================================================
// E2E 5: 実 T3 Code V2 スキーマ（payload_json メッセージ・nativeThreadRef.nativeId・
//        サブエージェント子スレッド除外）で discover -> preview -> execute が成功する
// =========================================================================

#[tokio::test]
async fn e2e_5_real_t3_v2_schema_payload_json_native_id_and_subagent_exclusion() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("real-v2-ws");
    fs::create_dir_all(&ws_dir).expect("create ws_dir");
    let ws_str = ws_dir.to_string_lossy().into_owned();

    let t3_dir = tmp.path().join("t3-v2-real");
    fs::create_dir_all(&t3_dir).expect("create t3 dir");
    let db_path = t3_dir.join("statev2.sqlite");

    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let live_pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("open live wal pool");
    sqlx::query("PRAGMA wal_autocheckpoint = 0;")
        .execute(&live_pool)
        .await
        .expect("disable autocheckpoint");

    sqlx::query(
        r#"
        CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY,
            workspace_root TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            active_provider_thread_id TEXT,
            payload_json TEXT,
            created_at TEXT,
            updated_at TEXT,
            deleted_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            role TEXT NOT NULL,
            created_at TEXT,
            payload_json TEXT,
            search_text TEXT
        );
        CREATE TABLE orchestration_v2_projection_subagents (
            subagent_id TEXT PRIMARY KEY,
            parent_thread_id TEXT,
            child_thread_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            driver TEXT,
            provider_instance_id TEXT,
            payload_json TEXT,
            updated_at TEXT
        );
        "#,
    )
    .execute(&live_pool)
    .await
    .expect("create real v2 tables");

    sqlx::query("INSERT INTO projection_projects (project_id, workspace_root) VALUES ('p-1', ?1)")
        .bind(&ws_str)
        .execute(&live_pool)
        .await
        .expect("insert project");

    // 本命のユーザー会話
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
           VALUES ('thr-real-v2-e2e', 'p-1', '実 V2 E2E 会話', 'pt-int-1', '{"modelSelection":{"model":"claude-sonnet-4"}}', '2026-04-01T10:00:00Z', '2026-04-01T10:05:00Z', NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert main thread");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_provider_threads
           (provider_thread_id, thread_id, driver, provider_instance_id, payload_json, updated_at)
           VALUES ('pt-int-1', 'thr-real-v2-e2e', 'claude-agent', 'claude:default', '{"nativeThreadRef":{"nativeId":"99999999-8888-7777-6666-555555555555","strength":"strong"}}', '2026-04-01T10:05:00Z')"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert provider thread");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, created_at, payload_json, search_text)
           VALUES
           ('m1', 'thr-real-v2-e2e', 'user', '2026-04-01T10:00:01Z', '{"text":"実 V2 スキーマから引き継いで"}', NULL),
           ('m2', 'thr-real-v2-e2e', 'assistant', '2026-04-01T10:00:02Z', '{"text":"payload_json から正常に引き継ぎます"}', NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert main messages");

    // 除外されるべき子スレッド 2 種 + 空ドラフト
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, payload_json, created_at, updated_at)
           VALUES
           ('thread:delegated-task:e2e-child', 'p-1', 'Delegated', '{}', '2026-04-02T10:00:00Z', '2026-04-02T10:00:00Z'),
           ('thr-lineage-e2e-child', 'p-1', 'Lineage', '{"lineage":{"parentThreadId":"thr-real-v2-e2e"}}', '2026-04-02T10:01:00Z', '2026-04-02T10:01:00Z'),
           ('thr-empty-e2e-draft', 'p-1', 'Empty', '{}', '2026-04-02T10:02:00Z', '2026-04-02T10:02:00Z')"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert noise threads");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, created_at, payload_json)
           VALUES
           ('m-n1', 'thread:delegated-task:e2e-child', 'user', '2026-04-02T10:00:01Z', '{"text":"child"}'),
           ('m-n2', 'thr-lineage-e2e-child', 'user', '2026-04-02T10:01:01Z', '{"text":"child"}')"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert noise messages");

    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let fail_next = Arc::new(AtomicBool::new(false));
    let mut drivers = unavailable_builtin_plan_cli_drivers();
    drivers.push(Arc::new(CapturePlanCliDriver {
        id: "claude-cli",
        captured_prompts,
        fail_next,
    }));

    let secrets = Arc::new(InMemorySecretStore::new());
    let daemon = start_test_daemon(tmp.path().join("daemon-data"), drivers, secrets).await;
    let client = Client::new();

    // 1. discover: 子スレッド・空ドラフト除外で 1 件のみ検出
    let discovered: ImportDiscoverResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.discover",
        Some(json!({
            "source_kinds": ["t3_code"],
            "custom_path": db_path.to_string_lossy(),
        })),
    )
    .await;
    assert_eq!(discovered.candidates.len(), 1);
    let cand = &discovered.candidates[0];
    assert_eq!(cand.source_session_key, "t3_code:thr-real-v2-e2e");
    assert!(cand.native_resume_available);
    assert_eq!(cand.native_resume_driver_id.as_deref(), Some("claude-cli"));

    // 2. preview: payload_json 本文と真の nativeThreadRef.nativeId が抽出されること
    let preview: ImportPreviewResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.preview",
        Some(json!({
            "source_kind": "t3_code",
            "source_path": db_path.to_string_lossy(),
            "source_session_key": "t3_code:thr-real-v2-e2e",
        })),
    )
    .await;
    assert_eq!(preview.turn_count, 2);
    assert_eq!(preview.message_count, 2);
    assert_eq!(
        preview.upstream_session_id.as_deref(),
        Some("99999999-8888-7777-6666-555555555555")
    );
    assert_eq!(preview.first_messages.len(), 2);

    // 3. execute: 自動 WS 作成 + 2 ターン取り込み成功
    let executed: ImportExecuteResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.execute",
        Some(json!({
            "source_kind": "t3_code",
            "source_path": db_path.to_string_lossy(),
            "source_session_key": "t3_code:thr-real-v2-e2e",
        })),
    )
    .await;
    assert!(executed.workspace_created);
    assert_eq!(executed.import_record.imported_turn_count, 2);
    assert_eq!(executed.import_record.imported_message_count, 2);
    assert_eq!(executed.session.driver_id, "claude-cli");
    assert_eq!(
        executed.continuation_mode,
        ImportContinuationMode::NativeResume
    );
    assert_eq!(
        executed.session.external_session_id.as_deref(),
        Some("99999999-8888-7777-6666-555555555555")
    );

    live_pool.close().await;
    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
#[ignore = "実環境 T3 Code statev2.sqlite 読み取り専用 E2E 実証（NEXUM_VERIFY_REAL_T3=1 指定時のみ実行）"]
async fn verify_real_local_t3_code_handover_readonly() {
    use std::ffi::OsString;
    use std::io::Read;
    use std::time::Instant;

    if std::env::var("NEXUM_VERIFY_REAL_T3").ok().as_deref() != Some("1") {
        return;
    }

    let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) else {
        return;
    };
    let db_path = PathBuf::from(home)
        .join(".t3")
        .join("userdata")
        .join("statev2.sqlite");
    if !db_path.is_file() {
        return;
    }

    let read_header_sha256 = |path: &Path| -> String {
        let mut f = fs::File::open(path).expect("open sqlite readonly for header hash");
        let mut buf = [0u8; 100];
        let n = f.read(&mut buf).expect("read sqlite header");
        let mut hasher = Sha256::new();
        hasher.update(&buf[..n]);
        hex::encode(hasher.finalize())
    };

    let wal_path = companion_path(&db_path, "-wal");
    let shm_path = companion_path(&db_path, "-shm");
    let parent_dir = db_path.parent().expect("db parent dir");

    let before_db_size = fs::symlink_metadata(&db_path)
        .expect("before db metadata")
        .len();
    let before_wal_size = fs::symlink_metadata(&wal_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let before_shm_exists = fs::symlink_metadata(&shm_path).is_ok();
    let before_header_sha256 = read_header_sha256(&db_path);
    let before_dir_entries: BTreeSet<OsString> = fs::read_dir(parent_dir)
        .expect("read parent dir before")
        .filter_map(|e| e.ok().map(|entry| entry.file_name()))
        .collect();

    // 隔離 TempDir 内に初期ワークスペース 0 件の Nexum デーモンを起動
    let tmp = TempDir::new().expect("create isolated tempdir");
    let secrets = Arc::new(InMemorySecretStore::new());
    let daemon = start_test_daemon(tmp.path().join("daemon-data"), Vec::new(), secrets).await;
    let client = Client::new();

    // Step 1a: 12 ツール横断探索 (source_kinds: None)
    let t_all = Instant::now();
    let discovered_all: ImportDiscoverResult =
        rpc_ok(&client, daemon.addr, &daemon.token, "import.discover", None).await;
    let discover_all_ms = t_all.elapsed().as_millis() as u64;
    let all_tools_t3_candidates = discovered_all
        .candidates
        .iter()
        .filter(|c| c.source_kind == ImportSourceKind::T3Code)
        .count();

    // Step 1b: T3 Code 単独探索 (source_kinds: ["t3_code"])
    let t_t3 = Instant::now();
    let discovered_t3: ImportDiscoverResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.discover",
        Some(json!({ "source_kinds": ["t3_code"] })),
    )
    .await;
    let discover_t3_ms = t_t3.elapsed().as_millis() as u64;
    let t3_focused_candidates = discovered_t3.candidates.len();
    let child_leaks = discovered_t3
        .candidates
        .iter()
        .filter(|c| c.source_session_key.contains("thread:delegated-task:"))
        .count();
    let native_id_resolved_count = discovered_t3
        .candidates
        .iter()
        .filter(|c| c.native_resume_available)
        .count();

    assert!(
        all_tools_t3_candidates > 0,
        "12-tool discover returned 0 T3 Code candidates"
    );
    assert!(
        t3_focused_candidates > 0,
        "focused T3 Code discover returned 0 candidates"
    );
    assert_eq!(
        child_leaks, 0,
        "delegated child threads leaked into T3 Code discovery"
    );
    // opt-in 実環境実証における性能目標（T3 Code 単独探索 < 2000ms）
    assert!(
        discover_t3_ms < 2000,
        "focused T3 Code discover exceeded 2000ms: {discover_t3_ms}ms"
    );

    // Step 2: 先頭最大 5 件に対して import.preview を実行
    let sample_limit = t3_focused_candidates.min(5);
    let t_preview = Instant::now();
    let mut preview_tested = 0usize;
    let mut preview_with_turns = 0usize;
    let mut chosen_with_real_ws: Option<usize> = None;
    let mut chosen_first_with_turns: Option<usize> = None;

    for (idx, cand) in discovered_t3
        .candidates
        .iter()
        .take(sample_limit)
        .enumerate()
    {
        preview_tested += 1;
        let preview: ImportPreviewResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "import.preview",
            Some(json!({
                "source_kind": "t3_code",
                "source_path": cand.source_path,
                "source_session_key": cand.source_session_key,
            })),
        )
        .await;
        if preview.turn_count > 0 && preview.message_count > 0 && !preview.first_messages.is_empty()
        {
            preview_with_turns += 1;
            if chosen_first_with_turns.is_none() {
                chosen_first_with_turns = Some(idx);
            }
            let has_real_ws = cand
                .resolved_workspace_root
                .as_deref()
                .or(cand.cwd_hint.as_deref())
                .map(|p| Path::new(p).is_dir())
                .unwrap_or(false);
            if has_real_ws && chosen_with_real_ws.is_none() {
                chosen_with_real_ws = Some(idx);
            }
        }
    }
    let preview_ms = t_preview.elapsed().as_millis() as u64;

    assert!(
        preview_with_turns > 0,
        "none of the {preview_tested} previewed T3 Code candidates had turns"
    );

    // Step 3: 0 ワークスペース状態から import.execute を実行
    let chosen_idx = chosen_with_real_ws
        .or(chosen_first_with_turns)
        .expect("chosen candidate index");
    let chosen = &discovered_t3.candidates[chosen_idx];
    let used_fallback_ws = chosen_with_real_ws.is_none();

    let execute_params = if used_fallback_ws {
        let fallback_dir = tmp.path().join("fallback-ws");
        fs::create_dir_all(&fallback_dir).expect("create fallback ws dir");
        json!({
            "source_kind": "t3_code",
            "source_path": chosen.source_path,
            "source_session_key": chosen.source_session_key,
            "workspace_root_override": fallback_dir.to_string_lossy(),
        })
    } else {
        json!({
            "source_kind": "t3_code",
            "source_path": chosen.source_path,
            "source_session_key": chosen.source_session_key,
        })
    };

    let t_exec = Instant::now();
    let executed: ImportExecuteResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.execute",
        Some(execute_params),
    )
    .await;
    let execute_ms = t_exec.elapsed().as_millis() as u64;

    assert!(executed.import_record.imported_turn_count > 0);
    assert!(executed.import_record.imported_message_count > 0);
    assert!(executed.import_record.imported_event_count > 0);
    assert!(!executed.workspace.workspace_id.is_empty());
    assert!(!executed.session.session_id.is_empty());
    assert!(!executed.session.driver_id.is_empty());

    let events: SessionEventsResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.events",
        Some(json!({ "session_id": executed.session.session_id })),
    )
    .await;
    let persisted_events = events.events.len();
    assert!(persisted_events > 0, "persisted session events must be > 0");

    // Step 4: 隔離環境を閉じて元 DB 無改変と未知ファイル未生成を確認
    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
    drop(tmp);

    let after_db_size = fs::symlink_metadata(&db_path)
        .expect("after db metadata")
        .len();
    let after_header_sha256 = read_header_sha256(&db_path);
    let after_dir_entries: BTreeSet<OsString> = fs::read_dir(parent_dir)
        .expect("read parent dir after")
        .filter_map(|e| e.ok().map(|entry| entry.file_name()))
        .collect();
    let unexpected_new_files = after_dir_entries.difference(&before_dir_entries).count();
    assert_eq!(
        unexpected_new_files, 0,
        "unexpected files created in T3 userdata directory: {unexpected_new_files}"
    );

    // 稼働中 T3 Code 側の並行チェックポイント書き込みを考慮し、header_unchanged / db_size_unchanged は
    // 診断メトリクスとして記録する（未知ファイルの未生成は上の assert_eq! で厳密検証する）
    let db_size_mib = before_db_size / (1024 * 1024);
    let header_unchanged = before_header_sha256 == after_header_sha256;
    let db_size_unchanged = before_db_size == after_db_size;

    println!(
        "[REAL-T3-E2E] db_size_mib={db_size_mib} discover_all_ms={discover_all_ms} discover_t3_ms={discover_t3_ms} all_tools_t3_candidates={all_tools_t3_candidates} t3_focused_candidates={t3_focused_candidates} child_leaks={child_leaks} native_id_resolved_count={native_id_resolved_count} preview_tested={preview_tested} preview_with_turns={preview_with_turns} preview_ms={preview_ms} execute_ms={execute_ms} imported_turns={} imported_messages={} imported_events={} persisted_events={persisted_events} ws_auto_created={} used_fallback_ws={used_fallback_ws} continuation_mode={:?} header_unchanged={header_unchanged} db_size_unchanged={db_size_unchanged} wal_size_before_kib={} shm_exists_before={before_shm_exists}",
        executed.import_record.imported_turn_count,
        executed.import_record.imported_message_count,
        executed.import_record.imported_event_count,
        executed.workspace_created,
        executed.continuation_mode,
        before_wal_size / 1024,
    );
}
