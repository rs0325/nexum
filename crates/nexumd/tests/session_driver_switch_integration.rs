#![forbid(unsafe_code)]
//! 既存セッションのドライバー・モデル切替（`session.update`）統合テスト:
//! 1. 待機中セッションのドライバー＋モデル切替で外部セッション ID を破棄し、アイドルランタイムを破棄、
//!    次ターンを新ドライバーで Direct Self-Handover 付きで実行する
//! 2. 実行中セッションのドライバー切替は `Conflict`
//! 3. 無効化・未登録・予約ドライバーや制御文字入りモデルの拒否
//! 4. 同一ドライバー内のモデル変更はアイドルランタイムを破棄しつつ外部セッション ID を保持する
//! 5. 初回ターン前のネイティブフォークをドライバー切替すると親会話のハンドオーバーへ切り替わる

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nexum_contracts::{
    AuthLayer, DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode, JsonRpcResponse,
    NormalizedAgentEvent, SessionEventsResult, SessionSendTurnResult, SessionSummary,
    TurnStopReason,
};
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::presets::load_builtin_external_agents;
use nexum_core::secrets::{SecretStore, SecretStoreError, SecretString};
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
            .unwrap()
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
            .unwrap()
            .get(provider_id)
            .cloned()
            .map(SecretString::new))
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        Ok(self.map.lock().unwrap().remove(provider_id).is_some())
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

/// 起動仕様・送信プロンプト・停止回数を記録するモックドライバー。
#[derive(Default)]
struct Recorder {
    starts: Mutex<Vec<SessionStartSpec>>,
    prompts: Mutex<Vec<String>>,
    shutdowns: AtomicUsize,
    hold_turn: AtomicBool,
}

struct RecordingDriver {
    id: &'static str,
    recorder: Arc<Recorder>,
}

struct RecordingLive {
    tx: mpsc::Sender<NormalizedAgentEvent>,
    recorder: Arc<Recorder>,
}

impl AgentDriver for RecordingDriver {
    fn driver_id(&self) -> &str {
        self.id
    }

    fn display_name(&self) -> &str {
        self.id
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
            recorder.starts.lock().unwrap().push(spec);
            Ok(Arc::new(RecordingLive {
                tx: event_tx,
                recorder,
            }) as Arc<dyn LiveSession>)
        })
    }
}

impl LiveSession for RecordingLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            self.recorder.prompts.lock().unwrap().push(input.prompt);
            if self.recorder.hold_turn.load(Ordering::Acquire) {
                return Ok(());
            }
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: input.turn_id.clone(),
                    delta: "ack".to_owned(),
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
        self.recorder.shutdowns.fetch_add(1, Ordering::AcqRel);
        Box::pin(async { Ok(()) })
    }
}

struct Harness {
    _tmp: TempDir,
    daemon: RunningDaemon,
    client: Client,
    claude: Arc<Recorder>,
    agy: Arc<Recorder>,
}

impl Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let data_dir: PathBuf = tmp.path().join("daemon-data");

        let mut ids: BTreeSet<String> = ["acp:codex", "acp:gemini", "acp:opencode"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        for preset in load_builtin_external_agents() {
            ids.insert(preset.id);
        }
        for driver in nexum_extensions::extra_drivers() {
            ids.insert(driver.driver_id().to_owned());
        }
        ids.remove("claude-cli");
        ids.remove("acp:agy");

        let claude = Arc::new(Recorder::default());
        let agy = Arc::new(Recorder::default());
        let mut drivers: Vec<Arc<dyn AgentDriver>> = ids
            .into_iter()
            .map(|id| Arc::new(UnavailableMockDriver { id }) as Arc<dyn AgentDriver>)
            .collect();
        drivers.push(Arc::new(RecordingDriver {
            id: "claude-cli",
            recorder: Arc::clone(&claude),
        }));
        drivers.push(Arc::new(RecordingDriver {
            id: "acp:agy",
            recorder: Arc::clone(&agy),
        }));

        let options = DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::default()) as Arc<dyn SecretStore>),
            ..DaemonOptions::default()
        };
        let config = ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir,
            heartbeat_interval: Duration::from_secs(30),
        };
        let daemon = start_daemon_with_options(config, drivers, options)
            .await
            .expect("start test daemon");
        Self {
            _tmp: tmp,
            daemon,
            client: Client::new(),
            claude,
            agy,
        }
    }

    async fn rpc(&self, method: &str, params: Value) -> JsonRpcResponse {
        let resp = self
            .client
            .post(format!("http://{}/api/rpc", self.daemon.addr))
            .header("authorization", format!("Bearer {}", self.daemon.token))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            }))
            .send()
            .await
            .expect("rpc request");
        assert!(resp.status().is_success());
        resp.json().await.expect("parse rpc")
    }

    async fn rpc_ok<T: DeserializeOwned>(&self, method: &str, params: Value) -> T {
        let resp = self.rpc(method, params).await;
        assert!(
            resp.error.is_none(),
            "rpc {method} returned error: {:?}",
            resp.error
        );
        serde_json::from_value(resp.result.expect("missing result")).expect("deserialize result")
    }

    async fn rpc_err(&self, method: &str, params: Value) -> ErrorCode {
        self.rpc(method, params)
            .await
            .error
            .unwrap_or_else(|| panic!("rpc {method} must fail"))
            .code
    }

    async fn create_claude_session(&self) -> SessionSummary {
        self.rpc_ok(
            "session.create",
            json!({
                "driver_id": "claude-cli",
                "model_override": "claude-opus",
                "resume_external_id": "native-claude-1",
            }),
        )
        .await
    }

    async fn send_and_wait(&self, session_id: &str, prompt: &str) {
        let sent: SessionSendTurnResult = self
            .rpc_ok(
                "session.send_turn",
                json!({ "session_id": session_id, "prompt": prompt }),
            )
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let evs: SessionEventsResult = self
                .rpc_ok("session.events", json!({ "session_id": session_id }))
                .await;
            if evs.events.iter().any(|e| {
                matches!(
                    &e.event,
                    NormalizedAgentEvent::TurnFinished { turn_id, .. } if turn_id == &sent.turn_id
                )
            }) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "turn did not finish in time"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // ターン完了イベントの反映後にランタイムの実行中フラグが下りるのを待つ。
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn shutdown(self) {
        self.daemon.request_shutdown();
        self.daemon.wait().await.expect("daemon shutdown");
    }
}

#[tokio::test]
async fn idle_session_switches_driver_and_model_with_self_handover() {
    let h = Harness::start().await;
    let session = h.create_claude_session().await;
    let sid = session.session_id.clone();
    h.send_and_wait(&sid, "first question switch_secret_token_42")
        .await;
    assert_eq!(h.claude.starts.lock().unwrap().len(), 1);

    let updated: SessionSummary = h
        .rpc_ok(
            "session.update",
            json!({
                "session_id": sid,
                "driver_id": "acp:agy",
                "update_model": true,
                "model_override": "claude-sonnet-4-6",
            }),
        )
        .await;
    assert_eq!(updated.driver_id, "acp:agy");
    assert_eq!(updated.model_override.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(updated.external_session_id, None);
    assert_eq!(
        h.claude.shutdowns.load(Ordering::Acquire),
        1,
        "idle claude runtime must be evicted"
    );

    let next_prompt = "continue on the new driver";
    h.send_and_wait(&sid, next_prompt).await;
    {
        let starts = h.agy.starts.lock().unwrap();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].driver_id, "acp:agy");
        assert_eq!(
            starts[0].model_override.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(starts[0].resume_external_id, None);
        let prompts = h.agy.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].starts_with("<prior_conversation_context>\n"));
        assert!(prompts[0].contains("switch_secret_token_42"));
        assert!(prompts[0].ends_with(next_prompt));
    }
    assert_eq!(h.claude.prompts.lock().unwrap().len(), 1);

    // 引き継ぎは初回ターンのみ
    h.send_and_wait(&sid, "second turn").await;
    assert_eq!(h.agy.prompts.lock().unwrap()[1], "second turn");

    h.shutdown().await;
}

#[tokio::test]
async fn running_session_rejects_driver_switch() {
    let h = Harness::start().await;
    let session = h.create_claude_session().await;
    let sid = session.session_id.clone();
    h.claude.hold_turn.store(true, Ordering::Release);
    let _: SessionSendTurnResult = h
        .rpc_ok(
            "session.send_turn",
            json!({ "session_id": sid, "prompt": "long running" }),
        )
        .await;

    for params in [
        json!({ "session_id": sid, "driver_id": "acp:agy" }),
        json!({ "session_id": sid, "update_model": true, "model_override": "claude-sonnet-4-6" }),
    ] {
        assert_eq!(
            h.rpc_err("session.update", params).await,
            ErrorCode::Conflict
        );
    }
    // メタデータのみの更新は実行中でも許可する
    let renamed: SessionSummary = h
        .rpc_ok(
            "session.update",
            json!({ "session_id": sid, "title": "renamed while running" }),
        )
        .await;
    assert_eq!(renamed.title, "renamed while running");
    assert_eq!(renamed.model_override.as_deref(), Some("claude-opus"));
    assert_eq!(h.claude.shutdowns.load(Ordering::Acquire), 0);

    h.shutdown().await;
}

#[tokio::test]
async fn invalid_driver_or_model_values_are_rejected() {
    let h = Harness::start().await;
    let session = h.create_claude_session().await;
    let sid = session.session_id.clone();

    let disable = h
        .rpc(
            "provider.connections.update",
            json!({ "provider_id": "acp:codex", "enabled": false }),
        )
        .await;
    assert!(disable.error.is_none(), "disable: {:?}", disable.error);

    let cases = [
        (
            json!({ "driver_id": "acp:codex" }),
            ErrorCode::InvalidParams,
        ),
        (
            json!({ "driver_id": "acp:not-registered" }),
            ErrorCode::DriverUnavailable,
        ),
        (json!({ "driver_id": "system" }), ErrorCode::InvalidParams),
        (
            json!({ "driver_id": "import:codex" }),
            ErrorCode::InvalidParams,
        ),
        (json!({ "driver_id": "" }), ErrorCode::InvalidParams),
        (json!({ "driver_id": "  " }), ErrorCode::InvalidParams),
        (
            json!({ "driver_id": "acp:\u{7}" }),
            ErrorCode::InvalidParams,
        ),
        (
            json!({ "driver_id": "x".repeat(129) }),
            ErrorCode::InvalidParams,
        ),
        (
            json!({ "update_model": true, "model_override": "bad\nmodel" }),
            ErrorCode::InvalidParams,
        ),
    ];
    for (mut params, expected) in cases {
        params["session_id"] = json!(sid);
        assert_eq!(h.rpc_err("session.update", params).await, expected);
    }

    let summaries: Value = h.rpc_ok("session.list", json!({})).await;
    let current = summaries
        .as_array()
        .or_else(|| summaries["sessions"].as_array())
        .expect("session list")
        .iter()
        .find(|s| s["session_id"] == json!(sid))
        .cloned()
        .expect("session listed");
    assert_eq!(current["driver_id"], json!("claude-cli"));
    assert_eq!(current["external_session_id"], json!("native-claude-1"));
    assert_eq!(current["model_override"], json!("claude-opus"));

    // 現在と同じドライバーの指定は、そのドライバーが無効化済みでも何もしない更新として許可する
    let disable_claude = h
        .rpc(
            "provider.connections.update",
            json!({ "provider_id": "claude-cli", "enabled": false }),
        )
        .await;
    assert!(
        disable_claude.error.is_none(),
        "disable: {:?}",
        disable_claude.error
    );
    let unchanged: SessionSummary = h
        .rpc_ok(
            "session.update",
            json!({ "session_id": sid, "driver_id": " claude-cli " }),
        )
        .await;
    assert_eq!(unchanged.driver_id, "claude-cli");
    assert_eq!(
        unchanged.external_session_id.as_deref(),
        Some("native-claude-1")
    );

    h.shutdown().await;
}

#[tokio::test]
async fn same_driver_model_change_evicts_idle_runtime_and_keeps_native_resume() {
    let h = Harness::start().await;
    let session = h.create_claude_session().await;
    let sid = session.session_id.clone();
    h.send_and_wait(&sid, "hello").await;

    let updated: SessionSummary = h
        .rpc_ok(
            "session.update",
            json!({
                "session_id": sid,
                "update_model": true,
                "model_override": "claude-sonnet-4-6",
            }),
        )
        .await;
    assert_eq!(updated.driver_id, "claude-cli");
    assert_eq!(
        updated.external_session_id.as_deref(),
        Some("native-claude-1")
    );
    assert_eq!(h.claude.shutdowns.load(Ordering::Acquire), 1);

    h.send_and_wait(&sid, "after model change").await;
    {
        let starts = h.claude.starts.lock().unwrap();
        assert_eq!(starts.len(), 2);
        assert_eq!(
            starts[1].resume_external_id.as_deref(),
            Some("native-claude-1")
        );
        assert_eq!(
            starts[1].model_override.as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(
            h.claude.prompts.lock().unwrap()[1],
            "after model change",
            "same-driver model change must not inject handover context"
        );
    }

    // 同じモデルの再指定ではランタイムを破棄しない
    let _: SessionSummary = h
        .rpc_ok(
            "session.update",
            json!({
                "session_id": sid,
                "update_model": true,
                "model_override": "claude-sonnet-4-6",
            }),
        )
        .await;
    assert_eq!(h.claude.shutdowns.load(Ordering::Acquire), 1);

    h.shutdown().await;
}

#[tokio::test]
async fn driver_switch_on_fresh_native_fork_hands_over_parent_conversation() {
    let h = Harness::start().await;
    let parent = h.create_claude_session().await;
    h.send_and_wait(&parent.session_id, "parent question fork_secret_token_77")
        .await;

    let fork: SessionSummary = h
        .rpc_ok(
            "session.fork",
            json!({
                "source_session_id": parent.session_id,
                "target_driver_id": "claude-cli",
                "use_native_fork_if_supported": true,
            }),
        )
        .await;
    assert_eq!(
        fork.external_session_id.as_deref(),
        Some("native-claude-1"),
        "fork must start as a pending native fork"
    );

    let switched: SessionSummary = h
        .rpc_ok(
            "session.update",
            json!({ "session_id": fork.session_id, "driver_id": "acp:agy" }),
        )
        .await;
    assert_eq!(switched.driver_id, "acp:agy");
    assert_eq!(switched.external_session_id, None);

    let next_prompt = "first turn on the forked session";
    h.send_and_wait(&fork.session_id, next_prompt).await;
    let prompts = h.agy.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].starts_with(
        "<prior_conversation_context>
"
    ));
    assert!(
        prompts[0].contains("fork_secret_token_77"),
        "parent conversation must be handed over"
    );
    assert!(prompts[0].ends_with(next_prompt));

    h.shutdown().await;
}
