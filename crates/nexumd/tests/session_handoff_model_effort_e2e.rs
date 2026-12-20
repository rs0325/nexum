#![forbid(unsafe_code)]
//! Issue #223 E2E テスト:
//! - `import.execute`（NativeResume / 互換 DirectHandover / 非互換クロスドライバー DirectHandover / ReadOnlyArchive）での
//!   前回モデル・推論レベル（Effort）引き継ぎと永続化検証
//! - `session.fork`（同一ドライバー継承 / 明示上書き / 非互換クロスドライバー時のモデル安全省略＋Effort 継承 / 不正 effort 拒否）検証

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode,
    ImportContinuationMode, ImportExecuteResult, ImportSourceKind, JSONRPC_VERSION, JsonRpcRequest,
    JsonRpcResponse, NormalizedAgentEvent, SessionListResult, SessionSummary, TurnStopReason,
    WorkspaceRecord,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::presets::load_builtin_external_agents;
use nexum_core::secrets::{SecretStore, SecretStoreError, SecretString};
use nexum_importer::ImporterRegistry;
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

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
            .expect("lock")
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
            .expect("lock")
            .get(provider_id)
            .cloned()
            .map(SecretString::new))
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        Ok(self.map.lock().expect("lock").remove(provider_id).is_some())
    }
}

struct StubLiveSession {
    tx: mpsc::Sender<NormalizedAgentEvent>,
}

impl LiveSession for StubLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some("stub-ext".to_owned())
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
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

struct StubPlanDriver {
    id: String,
    available: bool,
}

impl StubPlanDriver {
    fn available(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            available: true,
        }
    }

    fn unavailable(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            available: false,
        }
    }
}

impl AgentDriver for StubPlanDriver {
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
            supports_fork_session: self.id == "claude-cli",
            supports_cancel: false,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
            supports_mid_turn_steer: false,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        let available = self.available;
        Box::pin(async move {
            DriverAvailability {
                available,
                resolved_command: None,
                reason: (!available).then(|| "stub unavailable".to_owned()),
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let available = self.available;
        Box::pin(async move {
            if !available {
                return Err(DriverError::Unavailable("stub unavailable".to_owned()));
            }
            Ok(Arc::new(StubLiveSession { tx: event_tx }) as Arc<dyn LiveSession>)
        })
    }
}

async fn start_test_daemon_with_secrets(
    data_dir: &Path,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
    secret_store: Arc<dyn SecretStore>,
) -> RunningDaemon {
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

    let overridden: BTreeSet<String> = extra_drivers
        .iter()
        .map(|d| d.driver_id().to_owned())
        .collect();
    let mut drivers: Vec<Arc<dyn AgentDriver>> = ids
        .into_iter()
        .filter(|id| !overridden.contains(id))
        .map(|id| Arc::new(StubPlanDriver::unavailable(&id)) as Arc<dyn AgentDriver>)
        .collect();
    drivers.extend(extra_drivers);

    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: data_dir.to_path_buf(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let options = DaemonOptions {
        secret_store: Some(secret_store),
        importer_registry: Some(Arc::new(ImporterRegistry::with_builtin())),
        ..DaemonOptions::default()
    };
    start_daemon_with_options(config, drivers, options)
        .await
        .expect("start test daemon")
}

async fn start_test_daemon(
    data_dir: &Path,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
) -> RunningDaemon {
    start_test_daemon_with_secrets(
        data_dir,
        extra_drivers,
        Arc::new(InMemorySecretStore::new()),
    )
    .await
}

async fn rpc_raw(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Value,
) -> JsonRpcResponse {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params: Some(params),
    };
    let resp = client
        .post(format!("http://{addr}/api/rpc"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .json(&req)
        .send()
        .await
        .expect("send rpc");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json::<JsonRpcResponse>().await.expect("parse rpc")
}

async fn rpc_ok<T: DeserializeOwned>(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Value,
) -> T {
    let resp = rpc_raw(client, addr, token, method, params).await;
    assert!(
        resp.error.is_none(),
        "expected Ok for {method}, got error: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("result")).expect("deserialize result")
}

fn write_codex_fixture(path: &Path, session_id: &str, cwd: &Path, model: &str, effort: &str) {
    let lines = [
        json!({
            "type": "session_meta",
            "payload": { "id": session_id, "cwd": cwd.to_string_lossy() }
        })
        .to_string(),
        json!({
            "type": "turn_context",
            "payload": { "model": model, "effort": effort }
        })
        .to_string(),
        json!({
            "type": "response_item",
            "payload": { "type": "user_message", "message": "Implement feature" }
        })
        .to_string(),
        json!({
            "type": "response_item",
            "payload": { "type": "agent_message", "message": "Done" }
        })
        .to_string(),
    ]
    .join("\n");
    fs::write(path, lines).expect("write codex fixture");
}

#[tokio::test]
async fn import_execute_inherits_model_and_effort_across_all_modes() {
    let ws_dir = TempDir::new().expect("ws_dir");
    let fixture_dir = TempDir::new().expect("fixture_dir");
    let client = Client::new();

    // 1. NativeResume: Codex ログ + acp:codex 利用可能 -> モデル・Effort 両方引き継ぎ
    {
        let data_dir = TempDir::new().expect("data_dir");
        let daemon = start_test_daemon(
            data_dir.path(),
            vec![Arc::new(StubPlanDriver::available("acp:codex"))],
        )
        .await;
        let log_path = fixture_dir.path().join("codex_native.jsonl");
        write_codex_fixture(
            &log_path,
            "codex-native-1",
            ws_dir.path(),
            "gpt-5.4",
            "xhigh",
        );

        let res: ImportExecuteResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "import.execute",
            json!({
                "source_kind": ImportSourceKind::Codex,
                "source_path": log_path.to_string_lossy(),
                "auto_create_workspace": true
            }),
        )
        .await;
        assert_eq!(res.continuation_mode, ImportContinuationMode::NativeResume);
        assert_eq!(res.session.driver_id, "acp:codex");
        assert_eq!(res.session.model_override.as_deref(), Some("gpt-5.4"));
        assert_eq!(res.session.reasoning_effort.as_deref(), Some("extra"));

        // DB 永続化再読込確認
        let list_res: SessionListResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "session.list",
            json!({ "workspace_id": res.workspace.workspace_id }),
        )
        .await;
        let reloaded = list_res
            .sessions
            .iter()
            .find(|s| s.session_id == res.session.session_id)
            .expect("reloaded session");
        assert_eq!(reloaded.model_override.as_deref(), Some("gpt-5.4"));
        assert_eq!(reloaded.reasoning_effort.as_deref(), Some("extra"));

        daemon.request_shutdown();
        daemon.wait().await.expect("daemon shutdown");
    }

    // 2. DirectHandover（同一互換ドライバー: bind_native_resume=false）-> モデル・Effort 両方引き継ぎ
    {
        let data_dir = TempDir::new().expect("data_dir");
        let daemon = start_test_daemon(
            data_dir.path(),
            vec![Arc::new(StubPlanDriver::available("acp:codex"))],
        )
        .await;
        let log_path = fixture_dir.path().join("codex_direct_same.jsonl");
        write_codex_fixture(
            &log_path,
            "codex-direct-same-1",
            ws_dir.path(),
            "gpt-5.3-codex",
            "high",
        );

        let res: ImportExecuteResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "import.execute",
            json!({
                "source_kind": ImportSourceKind::Codex,
                "source_path": log_path.to_string_lossy(),
                "bind_native_resume": false,
                "auto_create_workspace": true
            }),
        )
        .await;
        assert_eq!(
            res.continuation_mode,
            ImportContinuationMode::DirectHandover
        );
        assert_eq!(res.session.driver_id, "acp:codex");
        assert_eq!(res.session.model_override.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(res.session.reasoning_effort.as_deref(), Some("high"));

        daemon.request_shutdown();
        daemon.wait().await.expect("daemon shutdown");
    }

    // 3. DirectHandover（非互換クロスドライバー: Codex gpt-5.4 -> claude-cli）-> モデル安全省略・Effort は継承
    {
        let data_dir = TempDir::new().expect("data_dir");
        let daemon = start_test_daemon(
            data_dir.path(),
            vec![Arc::new(StubPlanDriver::available("claude-cli"))],
        )
        .await;
        let log_path = fixture_dir.path().join("codex_cross.jsonl");
        write_codex_fixture(
            &log_path,
            "codex-cross-1",
            ws_dir.path(),
            "gpt-5.4",
            "medium",
        );

        let res: ImportExecuteResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "import.execute",
            json!({
                "source_kind": ImportSourceKind::Codex,
                "source_path": log_path.to_string_lossy(),
                "auto_create_workspace": true
            }),
        )
        .await;
        assert_eq!(
            res.continuation_mode,
            ImportContinuationMode::DirectHandover
        );
        assert_eq!(res.session.driver_id, "claude-cli");
        assert_eq!(res.session.model_override, None);
        assert_eq!(res.session.reasoning_effort.as_deref(), Some("medium"));

        daemon.request_shutdown();
        daemon.wait().await.expect("daemon shutdown");
    }

    // 4. ReadOnlyArchive（利用可能ドライバー 0 件）-> 履歴再現のためモデル・Effort 両方保持
    {
        let data_dir = TempDir::new().expect("data_dir");
        let daemon = start_test_daemon(data_dir.path(), vec![]).await;
        let log_path = fixture_dir.path().join("codex_readonly.jsonl");
        write_codex_fixture(&log_path, "codex-ro-1", ws_dir.path(), "gpt-5.4", "low");

        let res: ImportExecuteResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "import.execute",
            json!({
                "source_kind": ImportSourceKind::Codex,
                "source_path": log_path.to_string_lossy(),
                "auto_create_workspace": true
            }),
        )
        .await;
        assert_eq!(
            res.continuation_mode,
            ImportContinuationMode::ReadOnlyArchive
        );
        assert_eq!(res.session.model_override.as_deref(), Some("gpt-5.4"));
        assert_eq!(res.session.reasoning_effort.as_deref(), Some("low"));

        daemon.request_shutdown();
        daemon.wait().await.expect("daemon shutdown");
    }
}

#[tokio::test]
async fn session_fork_inherits_overrides_and_validates_model_and_effort() {
    let data_dir = TempDir::new().expect("data_dir");
    let ws_dir = TempDir::new().expect("ws_dir");
    let daemon = start_test_daemon(
        data_dir.path(),
        vec![
            Arc::new(StubPlanDriver::available("acp:codex")),
            Arc::new(StubPlanDriver::available("claude-cli")),
        ],
    )
    .await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({
            "name": "fork-ws",
            "root_path": ws_dir.path().to_string_lossy()
        }),
    )
    .await;

    let source: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "acp:codex",
            "title": "Source Codex",
            "model_override": "gpt-5.4",
            "reasoning_effort": "high"
        }),
    )
    .await;
    assert_eq!(source.model_override.as_deref(), Some("gpt-5.4"));
    assert_eq!(source.reasoning_effort.as_deref(), Some("high"));

    // 1. 未指定時の同一ドライバー継承（モデル＋Effort 両方継承）
    let same_fork: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": source.session_id,
            "target_driver_id": "acp:codex"
        }),
    )
    .await;
    assert_eq!(same_fork.model_override.as_deref(), Some("gpt-5.4"));
    assert_eq!(same_fork.reasoning_effort.as_deref(), Some("high"));

    // 2. 明示上書き（モデル＋Effort の双方を上書き、xhigh -> extra 正規化）
    let override_fork: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": source.session_id,
            "target_driver_id": "acp:codex",
            "model_override": "o3",
            "reasoning_effort": "xhigh"
        }),
    )
    .await;
    assert_eq!(override_fork.model_override.as_deref(), Some("o3"));
    assert_eq!(override_fork.reasoning_effort.as_deref(), Some("extra"));

    // 3. 非互換クロスドライバー（acp:codex gpt-5.4 -> claude-cli）: モデル安全省略・Effort 継承
    let cross_fork: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": source.session_id,
            "target_driver_id": "claude-cli"
        }),
    )
    .await;
    assert_eq!(cross_fork.model_override, None);
    assert_eq!(cross_fork.reasoning_effort.as_deref(), Some("high"));

    // 4. 不正 reasoning_effort（制御文字）は InvalidParams で拒否
    let bad_effort = rpc_raw(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": source.session_id,
            "target_driver_id": "acp:codex",
            "reasoning_effort": "high\n"
        }),
    )
    .await;
    assert_eq!(
        bad_effort.error.expect("error").code,
        ErrorCode::InvalidParams
    );

    // 5. 先頭 `-` の model_override は CLI オプション注入防止で InvalidParams 拒否
    let bad_model = rpc_raw(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": source.session_id,
            "target_driver_id": "acp:codex",
            "model_override": "--evil-flag"
        }),
    )
    .await;
    assert_eq!(
        bad_model.error.expect("error").code,
        ErrorCode::InvalidParams
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn disabled_driver_and_disabled_provider_are_blocked_in_import_and_fork() {
    let ws_dir = TempDir::new().expect("ws_dir");
    let fixture_dir = TempDir::new().expect("fixture_dir");
    let data_dir = TempDir::new().expect("data_dir");
    let client = Client::new();

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("openai", SecretString::new("sk-test-openai".to_owned()))
        .expect("set openai key");

    let daemon = start_test_daemon_with_secrets(
        data_dir.path(),
        vec![Arc::new(StubPlanDriver::available("acp:codex"))],
        secrets,
    )
    .await;

    // 1. acp:codex ドライバーを無効化 -> NativeResume / DirectHandover の PlanCli を遮断し、
    //    OpenAI キー設定済みの nexum-harness へフォールバック（gpt-4.1 -> openai::gpt-4.1）
    let _: Value = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "provider.connections.update",
        json!({ "provider_id": "acp:codex", "enabled": false }),
    )
    .await;

    let log_a = fixture_dir.path().join("codex_disabled_drv.jsonl");
    write_codex_fixture(&log_a, "codex-dis-drv-1", ws_dir.path(), "gpt-4.1", "high");
    let res_a: ImportExecuteResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.execute",
        json!({
            "source_kind": ImportSourceKind::Codex,
            "source_path": log_a.to_string_lossy(),
            "auto_create_workspace": true
        }),
    )
    .await;
    assert_eq!(
        res_a.continuation_mode,
        ImportContinuationMode::DirectHandover
    );
    assert_eq!(res_a.session.driver_id, "nexum-harness");
    assert_eq!(
        res_a.session.model_override.as_deref(),
        Some("openai::gpt-4.1")
    );

    // 2. openai プロバイダーも無効化 -> nexum-harness へのモデル解決・フォールバックも遮断され ReadOnlyArchive へ
    let _: Value = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "provider.connections.update",
        json!({ "provider_id": "openai", "enabled": false }),
    )
    .await;

    let log_b = fixture_dir.path().join("codex_disabled_prov.jsonl");
    write_codex_fixture(&log_b, "codex-dis-prov-1", ws_dir.path(), "gpt-4.1", "low");
    let res_b: ImportExecuteResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "import.execute",
        json!({
            "source_kind": ImportSourceKind::Codex,
            "source_path": log_b.to_string_lossy(),
            "workspace_id": res_a.workspace.workspace_id
        }),
    )
    .await;
    assert_eq!(
        res_b.continuation_mode,
        ImportContinuationMode::ReadOnlyArchive
    );
    assert_eq!(res_b.session.driver_id, "import:codex");

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn session_fork_adapts_cross_driver_models_and_strictly_validates_inputs() {
    let ws_dir = TempDir::new().expect("ws_dir");
    let data_dir = TempDir::new().expect("data_dir");
    let client = Client::new();

    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("openai", SecretString::new("sk-test-openai".to_owned()))
        .expect("set openai key");

    let daemon = start_test_daemon_with_secrets(
        data_dir.path(),
        vec![
            Arc::new(StubPlanDriver::available("acp:codex")),
            Arc::new(StubPlanDriver::available("claude-cli")),
            Arc::new(StubPlanDriver::available("acp:gemini")),
        ],
        secrets,
    )
    .await;

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        json!({
            "name": "cross-fork-ws",
            "root_path": ws_dir.path().to_string_lossy()
        }),
    )
    .await;

    // 1. nexum-harness (anthropic::claude-sonnet-4-6) -> claude-cli: プレフィックス除去で claude-sonnet-4-6
    let harness_claude: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "nexum-harness",
            "title": "Harness Claude",
            "model_override": "anthropic::claude-sonnet-4-6",
            "reasoning_effort": "xhigh"
        }),
    )
    .await;
    let forked_claude: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": harness_claude.session_id,
            "target_driver_id": "claude-cli"
        }),
    )
    .await;
    assert_eq!(
        forked_claude.model_override.as_deref(),
        Some("claude-sonnet-4-6")
    );
    // 親の旧形式 "xhigh" が省略継承時に "extra" へ正規化されること
    assert_eq!(forked_claude.reasoning_effort.as_deref(), Some("extra"));

    // 2. 偽プレフィックス openai::claude-opus-4-6 -> acp:codex / claude-cli 双方でモデル拒否（None）
    let spoofed: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "nexum-harness",
            "title": "Spoofed Prefix",
            "model_override": "openai::claude-opus-4-6"
        }),
    )
    .await;
    let spoofed_to_codex: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": spoofed.session_id,
            "target_driver_id": "acp:codex"
        }),
    )
    .await;
    assert_eq!(spoofed_to_codex.model_override, None);
    let spoofed_to_claude: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": spoofed.session_id,
            "target_driver_id": "claude-cli"
        }),
    )
    .await;
    assert_eq!(spoofed_to_claude.model_override, None);

    // 3. gemini::gemini-2.5-pro -> acp:gemini で gemini-2.5-pro になること
    let harness_gemini: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "nexum-harness",
            "title": "Harness Gemini",
            "model_override": "gemini::gemini-2.5-pro"
        }),
    )
    .await;
    let forked_gemini: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": harness_gemini.session_id,
            "target_driver_id": "acp:gemini"
        }),
    )
    .await;
    assert_eq!(
        forked_gemini.model_override.as_deref(),
        Some("gemini-2.5-pro")
    );

    // 4. acp:codex (gpt-4.1) -> nexum-harness (OpenAI キー設定済み) で openai::gpt-4.1 へ解決
    let codex_src: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "acp:codex",
            "title": "Codex Source",
            "model_override": "gpt-4.1",
            "reasoning_effort": "high"
        }),
    )
    .await;
    let forked_harness: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": codex_src.session_id,
            "target_driver_id": "nexum-harness"
        }),
    )
    .await;
    assert_eq!(
        forked_harness.model_override.as_deref(),
        Some("openai::gpt-4.1")
    );
    assert_eq!(forked_harness.reasoning_effort.as_deref(), Some("high"));

    // 5. o100 は acp:codex の o1/o3/o4 境界外として拒否（None）
    let o100_src: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "claude-cli",
            "title": "O100 Source",
            "model_override": "o100"
        }),
    )
    .await;
    let o100_to_codex: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": o100_src.session_id,
            "target_driver_id": "acp:codex"
        }),
    )
    .await;
    assert_eq!(o100_to_codex.model_override, None);

    // 6. 制御文字を含む model_override ("gpt-4.1\n") は trim 前検査で InvalidParams 拒否
    let ctrl_model = rpc_raw(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": codex_src.session_id,
            "target_driver_id": "acp:codex",
            "model_override": "gpt-4.1\n"
        }),
    )
    .await;
    assert_eq!(
        ctrl_model.error.expect("error").code,
        ErrorCode::InvalidParams
    );

    // 7. 未知 reasoning_effort ("bogus") は InvalidParams 拒否
    let bogus_effort = rpc_raw(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": codex_src.session_id,
            "target_driver_id": "acp:codex",
            "reasoning_effort": "bogus"
        }),
    )
    .await;
    assert_eq!(
        bogus_effort.error.expect("error").code,
        ErrorCode::InvalidParams
    );

    // 8. reasoning_effort: "default" で親の effort を明示クリア（None）
    let cleared_effort: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.fork",
        json!({
            "source_session_id": codex_src.session_id,
            "target_driver_id": "acp:codex",
            "reasoning_effort": "default"
        }),
    )
    .await;
    assert_eq!(cleared_effort.reasoning_effort, None);

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}
