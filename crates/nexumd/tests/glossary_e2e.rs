#![forbid(unsafe_code)]
//! Issue #93 E2E テスト: 略語・専門用語ハイブリッドアシスト 6 RPC & 専用解説エージェント (`GlossaryExplainer`)。
//!
//! - ① 1 回目 `glossary.explain` 呼出＆`auto_cache` 保存 → 2 回目（`force_refresh = false`）は `cached == true`・ドライバー呼出 0 回
//! - ② `tokio::join!` 同時多重リクエストの Singleflight 合流（ドライバー起動 1 回のみ）
//! - ③ メイン履歴・Canvas・Attention・全文検索・`system.resources.snapshot` 非汚染 & `shutdown()` 回収確認
//! - ④ 抜粋内秘密値の `[REDACTED]` 2 段階マスク & `max_context_chars` クランプ確認
//! - ⑤ `AttentionRequired` 発行ドライバーへの即時 `Deny` 自動応答 & タイムアウト超過時の `shutdown()` 回収確認
//! - ⑥ 二層 HTTP 認証（未認証 401 / Loopback 200 / Remote Passkey Cookie 正当 Origin 200 & 不正 Origin 403）&
//!   `AuthBoundaryViolation` & `PlanCli` 利用不可時の `nexum-harness` 無断フォールバック禁止確認
//! - ⑦ `glossary.list` / `upsert` / `delete` / `settings.get` / `settings.update` 正常系 & バリデーションエラー確認

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionListResult, AuthLayer, CanvasGetGraphResult,
    DriverAvailability, DriverCapabilities, DriverTurnInput, ErrorCode, GlossaryCategoryKind,
    GlossaryDeleteResult, GlossaryEntrySource, GlossaryExplainResult, GlossaryListResult,
    GlossaryScope, GlossarySettings, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse,
    NormalizedAgentEvent, PairingRedeemResponse, RemotePairingStartResult, SessionListResult,
    SessionSearchResult, SystemResourcesSnapshotResult, TurnStopReason,
    WebAuthnRegisterFinishResponse, WebAuthnRegisterStartResponse, WorkspaceRecord, rpc_methods,
};
use nexum_core::driver::{
    AgentDriver, BoxFuture, DriverError, DriverEventSender, LiveSession, SessionStartSpec,
};
use nexum_core::secrets::{InMemorySecretStore, SecretStore};
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::llm::{LlmDeltaStream, LlmTransport};
use nexum_harness::ports::{HarnessError, LlmChatRequest, LlmStreamDelta, LlmTokenUsage};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use p256::SecretKey;
use p256::ecdsa::SigningKey;
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};

// =========================================================================
// 共通テストヘルパー（InMemorySecretStore 注入・RPC・Passkey）
// =========================================================================

async fn start_test_daemon(
    data_dir: PathBuf,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
    mut options: DaemonOptions,
) -> RunningDaemon {
    if options.secret_store.is_none() {
        options.secret_store = Some(Arc::new(InMemorySecretStore::new()) as Arc<dyn SecretStore>);
    }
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

async fn rpc_raw(
    client: &Client,
    addr: SocketAddr,
    bearer_token: Option<&str>,
    extra_headers: &[(&str, &str)],
    method: &str,
    params: Option<Value>,
) -> (StatusCode, JsonRpcResponse) {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params,
    };
    let mut builder = client.post(format!("http://{addr}/api/rpc")).json(&req);
    if let Some(tok) = bearer_token {
        builder = builder.bearer_auth(tok);
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let resp = builder.send().await.expect("send rpc request");
    let status = resp.status();
    let parsed: JsonRpcResponse = resp.json().await.expect("parse rpc response");
    (status, parsed)
}

async fn rpc_ok<T: DeserializeOwned>(
    client: &Client,
    addr: SocketAddr,
    bearer_token: Option<&str>,
    extra_headers: &[(&str, &str)],
    method: &str,
    params: Option<Value>,
) -> T {
    let (status, resp) = rpc_raw(client, addr, bearer_token, extra_headers, method, params).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected HTTP status for {method}"
    );
    assert!(
        resp.error.is_none(),
        "unexpected RPC error for {method}: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("missing rpc result")).expect("decode rpc result")
}

async fn rpc_err_code(
    client: &Client,
    addr: SocketAddr,
    bearer_token: &str,
    method: &str,
    params: Option<Value>,
) -> ErrorCode {
    let (status, resp) = rpc_raw(client, addr, Some(bearer_token), &[], method, params).await;
    assert_eq!(status, StatusCode::OK);
    resp.error.expect("expected RPC error").code
}

async fn create_workspace(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    root: &std::path::Path,
) -> WorkspaceRecord {
    std::fs::create_dir_all(root).expect("create workspace dir");
    rpc_ok(
        client,
        addr,
        Some(token),
        &[],
        "workspace.create",
        Some(json!({
            "name": "glossary-test-ws",
            "root_path": root.to_string_lossy().to_string(),
        })),
    )
    .await
}

fn extract_cookie_pair(resp: &reqwest::Response) -> String {
    for val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        let s = val.to_str().expect("set-cookie utf8");
        if s.starts_with("__Host-nexum_session=") {
            return s.split(';').next().unwrap().to_owned();
        }
    }
    panic!("missing __Host-nexum_session Set-Cookie header");
}

struct TestPasskey {
    signing_key: SigningKey,
    credential_id: Vec<u8>,
}

impl TestPasskey {
    fn generate() -> Self {
        let mut scalar = [0u8; 32];
        getrandom::fill(&mut scalar).expect("csprng scalar");
        let secret = SecretKey::from_slice(&scalar).expect("valid p256 scalar");
        let signing_key = SigningKey::from(&secret);
        let mut cred_id = vec![0u8; 24];
        getrandom::fill(&mut cred_id).expect("csprng cred id");
        Self {
            signing_key,
            credential_id: cred_id,
        }
    }

    fn build_registration_credential(&self, challenge: &str, rp_id: &str, origin: &str) -> Value {
        let client_data = json!({
            "type": "webauthn.create",
            "challenge": challenge,
            "origin": origin,
            "crossOrigin": false,
        });
        let client_data_bytes = serde_json::to_vec(&client_data).expect("serialize clientData");

        let verifying = self.signing_key.verifying_key();
        let point = verifying.to_sec1_point(false);
        let sec1 = point.as_bytes();
        let x = sec1[1..33].to_vec();
        let y = sec1[33..65].to_vec();

        let cose_key = CborValue::Map(vec![
            (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
            (
                CborValue::Integer(3.into()),
                CborValue::Integer((-7).into()),
            ),
            (
                CborValue::Integer((-1).into()),
                CborValue::Integer(1.into()),
            ),
            (CborValue::Integer((-2).into()), CborValue::Bytes(x)),
            (CborValue::Integer((-3).into()), CborValue::Bytes(y)),
        ]);
        let mut cose_bytes = Vec::new();
        ciborium::into_writer(&cose_key, &mut cose_bytes).expect("encode cose");

        let mut auth_data = Vec::new();
        auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
        auth_data.push(0x01 | 0x04 | 0x40);
        auth_data.extend_from_slice(&0u32.to_be_bytes());
        auth_data.extend_from_slice(&[0u8; 16]);
        auth_data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
        auth_data.extend_from_slice(&self.credential_id);
        auth_data.extend_from_slice(&cose_bytes);

        let att_obj = CborValue::Map(vec![
            (
                CborValue::Text("fmt".to_owned()),
                CborValue::Text("none".to_owned()),
            ),
            (
                CborValue::Text("attStmt".to_owned()),
                CborValue::Map(vec![]),
            ),
            (
                CborValue::Text("authData".to_owned()),
                CborValue::Bytes(auth_data),
            ),
        ]);
        let mut att_bytes = Vec::new();
        ciborium::into_writer(&att_obj, &mut att_bytes).expect("encode attObj");

        let id_b64 = URL_SAFE_NO_PAD.encode(&self.credential_id);
        json!({
            "id": id_b64,
            "rawId": id_b64,
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data_bytes),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_bytes),
                "transports": ["internal"],
            }
        })
    }
}

async fn pair_remote_cookie(
    client: &Client,
    addr: SocketAddr,
    loopback_token: &str,
    rp_origin: &str,
    rp_id: &str,
) -> String {
    let pairing: RemotePairingStartResult = rpc_ok(
        client,
        addr,
        Some(loopback_token),
        &[],
        "remote_access.pairing.start",
        Some(json!({
            "rp_origin": rp_origin,
            "device_label_hint": "GlossaryPhone",
        })),
    )
    .await;

    let raw_token = pairing
        .pairing_url
        .split("#pair=")
        .nth(1)
        .expect("pair token in fragment");

    let redeem_resp = client
        .post(format!("http://{addr}/api/auth/pairing/redeem"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .json(&json!({ "token": raw_token }))
        .send()
        .await
        .expect("redeem pairing");
    assert_eq!(redeem_resp.status(), StatusCode::OK);
    let redeemed: PairingRedeemResponse = redeem_resp.json().await.expect("parse redeem");

    let reg_start_resp = client
        .post(format!("http://{addr}/api/auth/webauthn/register/start"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .json(&json!({
            "registration_ticket": redeemed.registration_ticket,
            "device_name": "GlossaryPhone",
        }))
        .send()
        .await
        .expect("register start");
    assert_eq!(reg_start_resp.status(), StatusCode::OK);
    let reg_start: WebAuthnRegisterStartResponse =
        reg_start_resp.json().await.expect("parse reg start");
    let challenge = reg_start.public_key["challenge"]
        .as_str()
        .expect("challenge in public_key");

    let passkey = TestPasskey::generate();
    let credential = passkey.build_registration_credential(challenge, rp_id, rp_origin);

    let reg_finish_resp = client
        .post(format!("http://{addr}/api/auth/webauthn/register/finish"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .json(&json!({
            "challenge_id": reg_start.challenge_id,
            "device_name": "GlossaryPhone",
            "credential": credential,
        }))
        .send()
        .await
        .expect("register finish");
    assert_eq!(reg_finish_resp.status(), StatusCode::OK);
    let cookie = extract_cookie_pair(&reg_finish_resp);
    let finished: WebAuthnRegisterFinishResponse =
        reg_finish_resp.json().await.expect("parse reg finish");
    assert!(finished.authenticated);
    cookie
}

// =========================================================================
// テスト用ドライバー & トランスポート
// =========================================================================

#[derive(Clone)]
enum TestDriverBehavior {
    /// 遅延後に JSON テキストを返して完了する。
    RespondJson { delay: Duration, json_text: String },
    /// `started_notify` で開始を通知し、`release_notify` 解放後に JSON テキストを返して完了する。
    RespondJsonAfterGate {
        started_notify: Arc<Notify>,
        release_notify: Arc<Notify>,
        json_text: String,
    },
    /// `AttentionRequired` を発行し、`resolve_attention` の決定を受け取った後に応答する。
    RequireAttentionThenRespond { json_text: String },
    /// `TurnFinished` を返さずハングする（タイムアウト回収テスト用）。
    HangForever,
}

struct SpyGlossaryDriver {
    id: String,
    available: bool,
    auth_layer: AuthLayer,
    behavior: TestDriverBehavior,
    start_count: Arc<AtomicUsize>,
    shutdown_count: Arc<AtomicUsize>,
    captured_prompts: Arc<StdMutex<Vec<String>>>,
    captured_decisions: Arc<StdMutex<Vec<AttentionDecision>>>,
}

impl SpyGlossaryDriver {
    fn new(id: &str, behavior: TestDriverBehavior) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_owned(),
            available: true,
            auth_layer: AuthLayer::PlanCli,
            behavior,
            start_count: Arc::new(AtomicUsize::new(0)),
            shutdown_count: Arc::new(AtomicUsize::new(0)),
            captured_prompts: Arc::new(StdMutex::new(Vec::new())),
            captured_decisions: Arc::new(StdMutex::new(Vec::new())),
        })
    }

    fn unavailable(id: &str) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_owned(),
            available: false,
            auth_layer: AuthLayer::PlanCli,
            behavior: TestDriverBehavior::RespondJson {
                delay: Duration::ZERO,
                json_text: "{}".to_owned(),
            },
            start_count: Arc::new(AtomicUsize::new(0)),
            shutdown_count: Arc::new(AtomicUsize::new(0)),
            captured_prompts: Arc::new(StdMutex::new(Vec::new())),
            captured_decisions: Arc::new(StdMutex::new(Vec::new())),
        })
    }
}

type PendingAttentionSlot = Arc<AsyncMutex<Option<(String, oneshot::Sender<AttentionDecision>)>>>;

struct SpyLiveSession {
    event_tx: DriverEventSender,
    behavior: TestDriverBehavior,
    shutdown_count: Arc<AtomicUsize>,
    captured_prompts: Arc<StdMutex<Vec<String>>>,
    captured_decisions: Arc<StdMutex<Vec<AttentionDecision>>>,
    pending_attention: PendingAttentionSlot,
}

impl AgentDriver for SpyGlossaryDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        "Spy Glossary Driver"
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: true,
            supports_remote_target: false,
            auth_layer: self.auth_layer,
            supports_mid_turn_steer: false,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        let available = self.available;
        Box::pin(async move {
            DriverAvailability {
                available,
                resolved_command: available.then(|| "spy-cli".to_owned()),
                reason: (!available).then(|| "spy CLI binary not found".to_owned()),
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: DriverEventSender,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        self.start_count.fetch_add(1, Ordering::SeqCst);
        let live = Arc::new(SpyLiveSession {
            event_tx,
            behavior: self.behavior.clone(),
            shutdown_count: Arc::clone(&self.shutdown_count),
            captured_prompts: Arc::clone(&self.captured_prompts),
            captured_decisions: Arc::clone(&self.captured_decisions),
            pending_attention: Arc::new(AsyncMutex::new(None)),
        });
        Box::pin(async move { Ok(live as Arc<dyn LiveSession>) })
    }
}

impl LiveSession for SpyLiveSession {
    fn external_session_id(&self) -> Option<String> {
        None
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        self.captured_prompts
            .lock()
            .unwrap()
            .push(input.prompt.clone());
        let event_tx = self.event_tx.clone();
        let behavior = self.behavior.clone();
        let pending_attention = Arc::clone(&self.pending_attention);

        Box::pin(async move {
            tokio::spawn(async move {
                match behavior {
                    TestDriverBehavior::RespondJson { delay, json_text } => {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TextDelta {
                                turn_id: input.turn_id.clone(),
                                delta: json_text,
                            })
                            .await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::UsageReported {
                                turn_id: Some(input.turn_id.clone()),
                                input_tokens: 120,
                                output_tokens: 45,
                                cached_input_tokens: None,
                                cache_creation_input_tokens: None,
                                cost_microdollars: None,
                            })
                            .await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id: input.turn_id,
                                stop_reason: TurnStopReason::Completed,
                            })
                            .await;
                    }
                    TestDriverBehavior::RespondJsonAfterGate {
                        started_notify,
                        release_notify,
                        json_text,
                    } => {
                        started_notify.notify_one();
                        release_notify.notified().await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TextDelta {
                                turn_id: input.turn_id.clone(),
                                delta: json_text,
                            })
                            .await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::UsageReported {
                                turn_id: Some(input.turn_id.clone()),
                                input_tokens: 120,
                                output_tokens: 45,
                                cached_input_tokens: None,
                                cache_creation_input_tokens: None,
                                cost_microdollars: None,
                            })
                            .await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id: input.turn_id,
                                stop_reason: TurnStopReason::Completed,
                            })
                            .await;
                    }
                    TestDriverBehavior::RequireAttentionThenRespond { json_text } => {
                        let att_id = "att_glossary_spy_1".to_owned();
                        let (tx, rx) = oneshot::channel();
                        {
                            let mut guard = pending_attention.lock().await;
                            *guard = Some((att_id.clone(), tx));
                        }
                        let _ = event_tx
                            .send(NormalizedAgentEvent::AttentionRequired {
                                turn_id: input.turn_id.clone(),
                                attention_id: att_id,
                                reason: "attempting shell execution".to_owned(),
                                kind: Some(AttentionKind::ToolApproval),
                                title: Some("Tool permission".to_owned()),
                                description: None,
                                payload_json: None,
                                options: Vec::new(),
                            })
                            .await;
                        // resolve_attention で Deny が返ってくるのを待つ
                        let _ = rx.await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TextDelta {
                                turn_id: input.turn_id.clone(),
                                delta: json_text,
                            })
                            .await;
                        let _ = event_tx
                            .send(NormalizedAgentEvent::TurnFinished {
                                turn_id: input.turn_id,
                                stop_reason: TurnStopReason::Completed,
                            })
                            .await;
                    }
                    TestDriverBehavior::HangForever => {
                        // event_tx を保持したまま意図的にハングする
                        let _keep_tx = event_tx;
                        tokio::time::sleep(Duration::from_secs(120)).await;
                    }
                }
            });
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        let id = attention_id.to_owned();
        Box::pin(async move {
            self.captured_decisions
                .lock()
                .unwrap()
                .push(decision.clone());
            let mut guard = self.pending_attention.lock().await;
            if let Some((pending_id, tx)) = guard.take()
                && pending_id == id
            {
                let _ = tx.send(decision);
                return Ok(());
            }
            Err(DriverError::InvalidState(format!(
                "unexpected attention_id: {id}"
            )))
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.shutdown_count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

struct SpyHarnessTransport {
    call_count: Arc<AtomicUsize>,
    response_text: String,
}

#[async_trait]
impl LlmTransport for SpyHarnessTransport {
    async fn stream_chat(&self, request: LlmChatRequest) -> Result<LlmDeltaStream, HarnessError> {
        assert!(
            request.tools.is_empty(),
            "complete_oneshot_minimal must pass tools=[]"
        );
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let deltas = vec![
            LlmStreamDelta::TextDelta {
                delta: self.response_text.clone(),
            },
            LlmStreamDelta::Usage {
                usage: LlmTokenUsage {
                    input_tokens: 88,
                    output_tokens: 34,
                    estimated_cost_usd: 0.0,
                },
            },
            LlmStreamDelta::Done,
        ];
        Ok(Box::pin(futures_util::stream::iter(
            deltas.into_iter().map(Ok),
        )))
    }
}

// =========================================================================
// シナリオ ①・③: キャッシュ先行ヒット（2 回目 0 回呼出）& 非汚染・shutdown 回収 & 内蔵ハーネス経路
// =========================================================================

#[tokio::test]
async fn 初回explainでauto_cache保存され2回目は0回呼出かつメイン履歴とリソースに汚染ゼロ() {
    let tmp = TempDir::new().expect("tempdir");
    let spy = SpyGlossaryDriver::new(
        "spy-glossary-cache",
        TestDriverBehavior::RespondJson {
            delay: Duration::from_millis(10),
            json_text: r#"{"expansion":"Branch Coverage","summary":"すべての分岐を網羅するテスト基準。","context_note":"品質ゲート指標","category":"testing"}"#.to_owned(),
        },
    );

    let harness_calls = Arc::new(AtomicUsize::new(0));
    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("openai", "sk-test-harness-key".into())
        .expect("set openai key");
    let transport = Arc::new(SpyHarnessTransport {
        call_count: Arc::clone(&harness_calls),
        response_text: r#"{"expansion":"Model Context Protocol","summary":"ツール接続の標準プロトコル。","category":"ai_agent"}"#.to_owned(),
    });

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::clone(&spy) as Arc<dyn AgentDriver>],
        DaemonOptions {
            secret_store: Some(secrets as Arc<dyn SecretStore>),
            harness_transport_override: Some(transport),
            ..DaemonOptions::default()
        },
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    // 事前スナップショット（非汚染検証用）
    let before_sessions: SessionListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.list",
        Some(json!({ "workspace_id": ws.workspace_id })),
    )
    .await;
    let before_canvas: CanvasGetGraphResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "canvas.get_graph",
        Some(json!({ "workspace_id": ws.workspace_id })),
    )
    .await;
    let before_attentions: AttentionListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "attention.list",
        Some(json!({ "workspace_id": ws.workspace_id })),
    )
    .await;
    let before_search: SessionSearchResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.search",
        Some(json!({ "workspace_id": ws.workspace_id, "query": "Branch" })),
    )
    .await;
    let before_res: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;

    // 設定を更新して spy ドライバーを有効化
    let _settings: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-cache",
            "auto_cache": true,
            "max_context_chars": 300,
            "timeout_secs": 15,
        })),
    )
    .await;

    // 1 回目: ドライバーが 1 回だけ呼ばれ auto_cache で保存される
    let first: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "C1",
            "context_excerpt": "テストでC1カバレッジを計測します。",
            "language": "ja",
            "force_refresh": false,
        })),
    )
    .await;
    assert!(!first.cached);
    assert_eq!(first.term_key, "C1");
    assert_eq!(first.expansion.as_deref(), Some("Branch Coverage"));
    assert_eq!(first.category, GlossaryCategoryKind::Testing);
    assert_eq!(first.input_tokens, Some(120));
    assert_eq!(first.output_tokens, Some(45));
    let saved = first.saved_entry.expect("auto_cache must save entry");
    assert_eq!(saved.source, GlossaryEntrySource::AgentCache);
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 1);
    assert_eq!(spy.shutdown_count.load(Ordering::SeqCst), 1);

    // 2 回目（force_refresh = false）: cached == true でドライバー呼出は 0 回増分
    let second: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "c1",
            "context_excerpt": "再確認 C1",
            "language": "ja",
            "force_refresh": false,
        })),
    )
    .await;
    assert!(second.cached);
    assert_eq!(second.expansion.as_deref(), Some("Branch Coverage"));
    assert_eq!(second.input_tokens, None);
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 1);

    // 内蔵ハーネス経路（complete_oneshot_minimal）も動作することを確認
    let _harness_settings: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": BUILTIN_HARNESS_DRIVER_ID,
            "model_override": "openai::gpt-4.1-mini",
            "harness_name": "default",
            "auto_cache": true,
            "max_context_chars": 300,
            "timeout_secs": 15,
        })),
    )
    .await;
    let harness_res: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "MCP",
            "context_excerpt": "MCP サーバーでツールを連携します。",
            "language": "ja",
            "force_refresh": false,
        })),
    )
    .await;
    assert!(!harness_res.cached);
    assert_eq!(harness_res.driver_id, BUILTIN_HARNESS_DRIVER_ID);
    assert_eq!(
        harness_res.model_used.as_deref(),
        Some("openai::gpt-4.1-mini")
    );
    assert_eq!(harness_res.input_tokens, Some(88));
    assert_eq!(harness_res.output_tokens, Some(34));
    assert_eq!(harness_calls.load(Ordering::SeqCst), 1);

    // 事後スナップショット: メイン履歴・Canvas・Attention・全文検索・リソースモニターへの汚染 0 件
    let after_sessions: SessionListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.list",
        Some(json!({ "workspace_id": ws.workspace_id })),
    )
    .await;
    let after_canvas: CanvasGetGraphResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "canvas.get_graph",
        Some(json!({ "workspace_id": ws.workspace_id })),
    )
    .await;
    let after_attentions: AttentionListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "attention.list",
        Some(json!({ "workspace_id": ws.workspace_id })),
    )
    .await;
    let after_search: SessionSearchResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.search",
        Some(json!({ "workspace_id": ws.workspace_id, "query": "Branch" })),
    )
    .await;
    let after_res: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;

    assert_eq!(
        after_sessions.sessions.len(),
        before_sessions.sessions.len()
    );
    assert_eq!(after_canvas.nodes.len(), before_canvas.nodes.len());
    assert_eq!(after_attentions.items.len(), before_attentions.items.len());
    assert_eq!(after_search.hits.len(), before_search.hits.len());
    assert_eq!(after_res.sessions.len(), before_res.sessions.len());

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// シナリオ ②: Singleflight 合流（Notify ゲートによる決定論的検証でドライバー起動 1 回のみ）
// =========================================================================

#[tokio::test]
async fn 同時多重explainリクエストがsingleflightで合流しドライバー起動が1回のみになる() {
    let tmp = TempDir::new().expect("tempdir");
    let started_notify = Arc::new(Notify::new());
    let release_notify = Arc::new(Notify::new());
    let spy = SpyGlossaryDriver::new(
        "spy-glossary-sf",
        TestDriverBehavior::RespondJsonAfterGate {
            started_notify: Arc::clone(&started_notify),
            release_notify: Arc::clone(&release_notify),
            json_text: r#"{"expansion":"Disaster Recovery Plan","summary":"災害復旧計画。","category":"architecture"}"#.to_owned(),
        },
    );

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::clone(&spy) as Arc<dyn AgentDriver>],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-sf",
            "auto_cache": false,
            "max_context_chars": 200,
            "timeout_secs": 15,
        })),
    )
    .await;

    let req_params = json!({
        "workspace_id": ws.workspace_id,
        "term": "DRP",
        "context_excerpt": "DRP の定期訓練を実施する。",
        "language": "ja",
        "force_refresh": false,
    });

    // 1. リーダー要求を起動し、ドライバー内でゲート待機に入ったことを決定論的に確認
    let h1 = {
        let client = client.clone();
        let addr = daemon.addr;
        let token = daemon.token.clone();
        let params = req_params.clone();
        tokio::spawn(async move {
            rpc_ok::<GlossaryExplainResult>(
                &client,
                addr,
                Some(&token),
                &[],
                rpc_methods::GLOSSARY_EXPLAIN,
                Some(params),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), started_notify.notified())
        .await
        .expect("leader must reach driver gate");

    // 2. リーダーがゲートで確実にブロックされている間にフォロワー 2 件を同時送信
    let h2 = {
        let client = client.clone();
        let addr = daemon.addr;
        let token = daemon.token.clone();
        let params = req_params.clone();
        tokio::spawn(async move {
            rpc_ok::<GlossaryExplainResult>(
                &client,
                addr,
                Some(&token),
                &[],
                rpc_methods::GLOSSARY_EXPLAIN,
                Some(params),
            )
            .await
        })
    };
    let h3 = {
        let client = client.clone();
        let addr = daemon.addr;
        let token = daemon.token.clone();
        let params = req_params;
        tokio::spawn(async move {
            rpc_ok::<GlossaryExplainResult>(
                &client,
                addr,
                Some(&token),
                &[],
                rpc_methods::GLOSSARY_EXPLAIN,
                Some(params),
            )
            .await
        })
    };

    // フォロワーが in_flight へ到達して watch 待機に入る猶予を与えてからゲート解放
    tokio::time::sleep(Duration::from_millis(120)).await;
    release_notify.notify_one();

    let (r1, r2, r3) = tokio::join!(h1, h2, h3);
    let r1 = r1.expect("h1 join");
    let r2 = r2.expect("h2 join");
    let r3 = r3.expect("h3 join");

    assert_eq!(r1.expansion.as_deref(), Some("Disaster Recovery Plan"));
    assert_eq!(r2.expansion.as_deref(), Some("Disaster Recovery Plan"));
    assert_eq!(r3.expansion.as_deref(), Some("Disaster Recovery Plan"));
    assert_eq!(
        spy.start_count.load(Ordering::SeqCst),
        1,
        "Singleflight must coalesce concurrent explain requests into a single driver invocation"
    );
    assert_eq!(spy.shutdown_count.load(Ordering::SeqCst), 1);

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn 呼び出しfuture途中drop後もin_flight非汚染で同一キー再実行が成功しshutdownが1回回収される()
{
    let tmp = TempDir::new().expect("tempdir");
    let started_notify = Arc::new(Notify::new());
    let release_notify = Arc::new(Notify::new());
    let spy = SpyGlossaryDriver::new(
        "spy-glossary-drop",
        TestDriverBehavior::RespondJsonAfterGate {
            started_notify: Arc::clone(&started_notify),
            release_notify: Arc::clone(&release_notify),
            json_text: r#"{"expansion":"Zero Trust Architecture","summary":"暗黙の信頼を排する設計。","category":"security"}"#.to_owned(),
        },
    );

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::clone(&spy) as Arc<dyn AgentDriver>],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-drop",
            "auto_cache": false,
            "max_context_chars": 200,
            "timeout_secs": 15,
        })),
    )
    .await;

    let req_params = json!({
        "workspace_id": ws.workspace_id,
        "term": "ZTA",
        "context_excerpt": "ZTA ベースでアクセス制御する。",
        "language": "ja",
        "force_refresh": false,
    });

    // 1. 最初の呼び出しを開始し、ドライバーが起動した直後にクライアント側 Future を drop（切断）
    let aborted_handle = {
        let client = client.clone();
        let addr = daemon.addr;
        let token = daemon.token.clone();
        let params = req_params.clone();
        tokio::spawn(async move {
            let _ = rpc_raw(
                &client,
                addr,
                Some(&token),
                &[],
                rpc_methods::GLOSSARY_EXPLAIN,
                Some(params),
            )
            .await;
        })
    };

    tokio::time::timeout(Duration::from_secs(5), started_notify.notified())
        .await
        .expect("first explain must reach driver gate");

    aborted_handle.abort();
    let _ = aborted_handle.await;

    // 2. ゲートを解放し、独立タスク上のリーダーが完走して shutdown_count == 1 で回収されることを確認
    release_notify.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while spy.shutdown_count.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "leader must clean up and call shutdown() even after client disconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 1);
    assert_eq!(spy.shutdown_count.load(Ordering::SeqCst), 1);

    // 3. 同一キーで再実行しても in_flight が汚染されておらず正常成功することを確認
    let second_handle = {
        let client = client.clone();
        let addr = daemon.addr;
        let token = daemon.token.clone();
        tokio::spawn(async move {
            rpc_ok::<GlossaryExplainResult>(
                &client,
                addr,
                Some(&token),
                &[],
                rpc_methods::GLOSSARY_EXPLAIN,
                Some(req_params),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), started_notify.notified())
        .await
        .expect("second explain must start cleanly without stale in_flight entry");
    release_notify.notify_one();

    let second = second_handle.await.expect("second explain join");
    assert_eq!(second.expansion.as_deref(), Some("Zero Trust Architecture"));
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 2);
    assert_eq!(spy.shutdown_count.load(Ordering::SeqCst), 2);

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn force_refresh時でもmanualおよびimported辞書エントリをagent_cacheで無断上書きしない() {
    let tmp = TempDir::new().expect("tempdir");
    let spy = SpyGlossaryDriver::new(
        "spy-glossary-protect",
        TestDriverBehavior::RespondJson {
            delay: Duration::ZERO,
            json_text: r#"{"expansion":"AI Generated Expansion","summary":"AI が生成した新しい解説。","category":"architecture"}"#.to_owned(),
        },
    );

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::clone(&spy) as Arc<dyn AgentDriver>],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-protect",
            "auto_cache": true,
            "max_context_chars": 300,
            "timeout_secs": 15,
        })),
    )
    .await;

    // 1. Manual / Imported / AgentCache の 3 エントリを事前登録
    let _: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": GlossaryScope::Workspace,
            "workspace_id": ws.workspace_id,
            "term": "API",
            "summary": "ユーザー手書きの API 解説。",
            "category": "web_network",
            "source": GlossaryEntrySource::Manual,
        })),
    )
    .await;

    let _: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": GlossaryScope::Workspace,
            "workspace_id": ws.workspace_id,
            "term": "SDK",
            "summary": "インポート済みの SDK 解説。",
            "category": "architecture",
            "source": GlossaryEntrySource::Imported,
        })),
    )
    .await;

    let _: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": GlossaryScope::Workspace,
            "workspace_id": ws.workspace_id,
            "term": "CDN",
            "summary": "旧 AgentCache 解説。",
            "category": "web_network",
            "source": GlossaryEntrySource::AgentCache,
        })),
    )
    .await;

    // 2. Manual に対し force_refresh=true -> Fresh 応答を返すが saved_entry=None かつ DB 非破壊
    let api_res: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "API",
            "context_excerpt": "API を呼び出す。",
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;
    assert!(!api_res.cached);
    assert_eq!(api_res.summary, "AI が生成した新しい解説。");
    assert!(
        api_res.saved_entry.is_none(),
        "Manual entry must not be overwritten by AgentCache"
    );

    // 3. Imported に対し force_refresh=true -> saved_entry=None かつ DB 非破壊
    let sdk_res: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "SDK",
            "context_excerpt": "SDK を導入する。",
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;
    assert!(!sdk_res.cached);
    assert!(
        sdk_res.saved_entry.is_none(),
        "Imported entry must not be overwritten by AgentCache"
    );

    // 4. AgentCache に対し force_refresh=true -> 正常に更新される
    let cdn_res: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "CDN",
            "context_excerpt": "CDN で配信する。",
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;
    assert!(!cdn_res.cached);
    let saved_cdn = cdn_res
        .saved_entry
        .expect("AgentCache entry must be updated on force_refresh");
    assert_eq!(saved_cdn.source, GlossaryEntrySource::AgentCache);
    assert_eq!(saved_cdn.summary, "AI が生成した新しい解説。");

    // 5. DB 上の最終状態を確認
    let listed: GlossaryListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_LIST,
        Some(json!({ "workspace_id": ws.workspace_id, "include_global": false })),
    )
    .await;
    let api_entry = listed
        .entries
        .iter()
        .find(|e| e.term_key == "API")
        .expect("API entry");
    assert_eq!(api_entry.source, GlossaryEntrySource::Manual);
    assert_eq!(api_entry.summary, "ユーザー手書きの API 解説。");

    let sdk_entry = listed
        .entries
        .iter()
        .find(|e| e.term_key == "SDK")
        .expect("SDK entry");
    assert_eq!(sdk_entry.source, GlossaryEntrySource::Imported);
    assert_eq!(sdk_entry.summary, "インポート済みの SDK 解説。");

    let cdn_entry = listed
        .entries
        .iter()
        .find(|e| e.term_key == "CDN")
        .expect("CDN entry");
    assert_eq!(cdn_entry.source, GlossaryEntrySource::AgentCache);
    assert_eq!(cdn_entry.summary, "AI が生成した新しい解説。");

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// シナリオ ④: 秘密情報 2 段階マスク & max_context_chars クランプ
// =========================================================================

#[tokio::test]
async fn 抜粋内の秘密値がredactedにマスクされmax_context_chars以内にクランプされる() {
    let tmp = TempDir::new().expect("tempdir");
    let spy = SpyGlossaryDriver::new(
        "spy-glossary-redact",
        TestDriverBehavior::RespondJson {
            delay: Duration::ZERO,
            json_text: r#"{"expansion":"JSON Web Token","summary":"署名付きトークン形式。","category":"security"}"#.to_owned(),
        },
    );

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::clone(&spy) as Arc<dyn AgentDriver>],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-redact",
            "auto_cache": false,
            "max_context_chars": 200,
            "timeout_secs": 15,
        })),
    )
    .await;

    let long_excerpt = format!(
        "JWT auth uses sk-live-secret999 and ghp_abcdef123456 and Bearer tok_secret_val {}",
        "文脈パディング文字列".repeat(120)
    );
    assert!(long_excerpt.chars().count() > 1000);

    let _res: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "JWT",
            "context_excerpt": long_excerpt,
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;

    {
        let prompts = spy.captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        let sent = &prompts[0];
        assert!(!sent.contains("sk-live-secret999"));
        assert!(!sent.contains("ghp_abcdef123456"));
        assert!(!sent.contains("tok_secret_val"));
        assert!(sent.contains("[REDACTED]"));

        let excerpt_start = sent.find("<excerpt>").expect("<excerpt> open") + "<excerpt>".len();
        let excerpt_end = sent[excerpt_start..]
            .find("</excerpt>")
            .expect("</excerpt> close")
            + excerpt_start;
        let excerpt_body = &sent[excerpt_start..excerpt_end];
        assert!(
            excerpt_body.chars().count() <= 200,
            "excerpt length {} exceeded max_context_chars=200",
            excerpt_body.chars().count()
        );
    }

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// シナリオ ⑤: AttentionRequired 即時 Deny 自動応答 & タイムアウト超過時の shutdown() 回収
// =========================================================================

#[tokio::test]
async fn attention要求に即時denyを返しタイムアウト超過ドライバーを確実にshutdown回収する() {
    let tmp = TempDir::new().expect("tempdir");
    let att_spy = SpyGlossaryDriver::new(
        "spy-glossary-attention",
        TestDriverBehavior::RequireAttentionThenRespond {
            json_text: r#"{"expansion":"Remote Procedure Call","summary":"遠隔手続き呼び出し。","category":"web_network"}"#.to_owned(),
        },
    );
    let hang_spy = SpyGlossaryDriver::new("spy-glossary-hang", TestDriverBehavior::HangForever);

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![
            Arc::clone(&att_spy) as Arc<dyn AgentDriver>,
            Arc::clone(&hang_spy) as Arc<dyn AgentDriver>,
        ],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    // 1. AttentionRequired 発行ドライバーへ即時 Deny でハングせず完了
    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-attention",
            "auto_cache": false,
            "max_context_chars": 200,
            "timeout_secs": 10,
        })),
    )
    .await;

    let res: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "RPC",
            "context_excerpt": "RPC 経由で呼び出します。",
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;
    assert_eq!(res.expansion.as_deref(), Some("Remote Procedure Call"));
    assert_eq!(att_spy.shutdown_count.load(Ordering::SeqCst), 1);
    {
        let decisions = att_spy.captured_decisions.lock().unwrap();
        assert_eq!(decisions.len(), 1);
        assert!(
            matches!(decisions[0], AttentionDecision::Deny { .. }),
            "expected AttentionDecision::Deny, got {:?}",
            decisions[0]
        );
    }

    // 2. timeout_secs=5 超過ドライバーがエラー終了し shutdown() が確実に 1 回呼ばれる
    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-glossary-hang",
            "auto_cache": false,
            "max_context_chars": 200,
            "timeout_secs": 5,
        })),
    )
    .await;

    let timeout_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "HANG",
            "context_excerpt": "HANG test",
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;
    assert_eq!(timeout_code, ErrorCode::InternalError);
    assert_eq!(
        hang_spy.shutdown_count.load(Ordering::SeqCst),
        1,
        "timed out driver must be shut down cleanly"
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// シナリオ ⑥: 二層 HTTP 認証 & AuthBoundaryViolation & PlanCli 不可時の無断フォールバック禁止
// =========================================================================

#[tokio::test]
async fn 二層http認証とauth_boundary_violationとplan_cli不可時の無断フォールバック禁止を検証する() {
    let tmp = TempDir::new().expect("tempdir");
    let rp_id = "nexum-glossary.example.test";
    let rp_origin = format!("https://{rp_id}");

    let unavailable_cli = SpyGlossaryDriver::unavailable("spy-unavailable-cli");
    let harness_calls = Arc::new(AtomicUsize::new(0));
    let secrets = Arc::new(InMemorySecretStore::new());
    secrets
        .set_provider_key("openai", "sk-test-must-not-fallback".into())
        .expect("set openai key");
    let transport = Arc::new(SpyHarnessTransport {
        call_count: Arc::clone(&harness_calls),
        response_text: r#"{"summary":"should never be called"}"#.to_owned(),
    });

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::clone(&unavailable_cli) as Arc<dyn AgentDriver>],
        DaemonOptions {
            secret_store: Some(secrets as Arc<dyn SecretStore>),
            harness_transport_override: Some(transport),
            allowed_remote_origins: vec![rp_origin.clone()],
            ..DaemonOptions::default()
        },
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    // 1. 未認証 HTTP 要求 -> 401 Unauthorized
    let (unauth_status, _) = rpc_raw(
        &client,
        daemon.addr,
        None,
        &[],
        rpc_methods::GLOSSARY_SETTINGS_GET,
        None,
    )
    .await;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

    // 2. Loopback Bearer トークン -> 200 OK
    let loopback_settings: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_GET,
        None,
    )
    .await;
    assert!(!loopback_settings.agent_enabled);

    // 3. Remote Passkey Cookie + 正当 Origin -> 200 OK
    let cookie = pair_remote_cookie(&client, daemon.addr, &daemon.token, &rp_origin, rp_id).await;
    let remote_settings: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        None,
        &[
            ("cookie", cookie.as_str()),
            ("origin", rp_origin.as_str()),
            ("sec-fetch-site", "same-origin"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", rp_id),
        ],
        rpc_methods::GLOSSARY_SETTINGS_GET,
        None,
    )
    .await;
    assert_eq!(remote_settings.max_context_chars, 300);

    // 4. Remote Passkey Cookie + 不正 Origin -> 403 Forbidden
    let (bad_origin_status, _) = rpc_raw(
        &client,
        daemon.addr,
        None,
        &[
            ("cookie", cookie.as_str()),
            ("origin", "https://evil.example.test"),
            ("sec-fetch-site", "cross-site"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", rp_id),
        ],
        rpc_methods::GLOSSARY_SETTINGS_GET,
        None,
    )
    .await;
    assert_eq!(bad_origin_status, StatusCode::FORBIDDEN);

    // 5. PlanCli ドライバーに harness_name を混在指定 -> AuthBoundaryViolation
    let boundary_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-unavailable-cli",
            "harness_name": "default",
            "auto_cache": true,
            "max_context_chars": 300,
            "timeout_secs": 25,
        })),
    )
    .await;
    assert_eq!(boundary_code, ErrorCode::AuthBoundaryViolation);

    // 6. PlanCli ドライバーが available == false のとき DriverUnavailable で即失敗し
    //    同居する nexum-harness（従量 API キー側）へ一切フォールバックしない
    let _: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-unavailable-cli",
            "auto_cache": true,
            "max_context_chars": 300,
            "timeout_secs": 25,
        })),
    )
    .await;

    let unavail_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "ACP",
            "context_excerpt": "ACP プロトコル",
            "language": "ja",
            "force_refresh": true,
        })),
    )
    .await;
    assert_eq!(unavail_code, ErrorCode::DriverUnavailable);
    assert_eq!(
        harness_calls.load(Ordering::SeqCst),
        0,
        "must never silently fall back to nexum-harness when PlanCli driver is unavailable"
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// シナリオ ⑦: list / upsert / delete / settings.get / settings.update 正常系 & バリデーション
// =========================================================================

#[tokio::test]
async fn glossary_crudとsettingsの全正常系および厳格バリデーションを検証する() {
    let tmp = TempDir::new().expect("tempdir");
    let daemon = start_test_daemon(
        tmp.path().join("data"),
        Vec::new(),
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    // 1. settings.get 既定値 & agent_enabled=false 時の explain 拒否
    let initial_settings: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_GET,
        None,
    )
    .await;
    assert!(initial_settings.annotations_enabled);
    assert!(!initial_settings.agent_enabled);
    assert!(initial_settings.auto_cache);
    assert_eq!(initial_settings.max_context_chars, 300);
    assert_eq!(initial_settings.timeout_secs, 25);

    let disabled_err = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "term": "C1",
            "context_excerpt": "C1 カバレッジ",
        })),
    )
    .await;
    assert_eq!(disabled_err, ErrorCode::InvalidParams);

    // 2. settings.update 範囲外エラー
    for (max_ctx, timeout) in [(79, 25), (401, 25), (300, 4), (300, 61)] {
        let code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::GLOSSARY_SETTINGS_UPDATE,
            Some(json!({
                "annotations_enabled": true,
                "highlight_unknown_acronyms": true,
                "auto_extract_conversation": true,
                "agent_enabled": false,
                "auto_cache": true,
                "max_context_chars": max_ctx,
                "timeout_secs": timeout,
            })),
        )
        .await;
        assert_eq!(code, ErrorCode::InvalidParams);
    }

    // 3. Global & Workspace upsert -> list -> delete 正常系
    let global_upserted: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": GlossaryScope::Global,
            "term": "E2E",
            "aliases": ["end-to-end"],
            "expansion": "End-to-End Testing",
            "summary": "システム全体を通した結合テスト。",
            "category": "testing",
        })),
    )
    .await;
    assert_eq!(global_upserted.entry.term_key, "E2E");

    let ws_upserted: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": GlossaryScope::Workspace,
            "workspace_id": ws.workspace_id,
            "term": "F4",
            "expansion": "Fork Boundary Layer 4",
            "summary": "Nexum 固有のフォーク境界第 4 層。",
            "context_note": "apps/web/src/extensions",
            "category": "architecture",
        })),
    )
    .await;
    assert_eq!(ws_upserted.entry.term_key, "F4");

    let list_both: GlossaryListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_LIST,
        Some(json!({ "workspace_id": ws.workspace_id, "include_global": true })),
    )
    .await;
    assert_eq!(list_both.entries.len(), 2);

    let list_ws_only: GlossaryListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_LIST,
        Some(json!({ "workspace_id": ws.workspace_id, "include_global": false })),
    )
    .await;
    assert_eq!(list_ws_only.entries.len(), 1);
    assert_eq!(list_ws_only.entries[0].term_key, "F4");

    let deleted: GlossaryDeleteResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_DELETE,
        Some(json!({ "entry_id": ws_upserted.entry.entry_id })),
    )
    .await;
    assert!(deleted.deleted);

    // 4. upsert 厳格バリデーションエラー群
    let too_long_term = "A".repeat(33);
    let too_many_aliases: Vec<String> = (0..13).map(|i| format!("A{i}")).collect();
    let too_long_summary = "あ".repeat(601);

    for invalid_payload in [
        // term 33 文字
        json!({ "scope": "global", "term": too_long_term, "summary": "ok" }),
        // term に制御文字
        json!({ "scope": "global", "term": "C1\u{0007}", "summary": "ok" }),
        // aliases 13 件
        json!({ "scope": "global", "term": "C1", "aliases": too_many_aliases, "summary": "ok" }),
        // summary 601 文字
        json!({ "scope": "global", "term": "C1", "summary": too_long_summary }),
        // summary に単独 CR
        json!({ "scope": "global", "term": "C1", "summary": "line1\rline2" }),
        // Global なのに workspace_id 指定
        json!({ "scope": "global", "workspace_id": ws.workspace_id, "term": "C1", "summary": "ok" }),
        // Workspace なのに workspace_id 未指定
        json!({ "scope": "workspace", "term": "C1", "summary": "ok" }),
        // workspace_id に制御文字
        json!({ "scope": "workspace", "workspace_id": "ws\u{0007}bad", "term": "C1", "summary": "ok" }),
    ] {
        let code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::GLOSSARY_UPSERT,
            Some(invalid_payload),
        )
        .await;
        assert_eq!(code, ErrorCode::InvalidParams);
    }

    // 5. 存在しない workspace_id への upsert は NotFound を返す（InternalError 化け防止）
    let not_found_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "workspace",
            "workspace_id": "ws_nonexistent_for_glossary",
            "term": "NF",
            "summary": "not found test",
        })),
    )
    .await;
    assert_eq!(not_found_code, ErrorCode::NotFound);

    // 6. CRLF 複数行入力の LF 正規化受理
    let crlf_upserted: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": GlossaryScope::Workspace,
            "workspace_id": ws.workspace_id,
            "term": "CRLF",
            "summary": "1行目\r\n2行目",
            "context_note": "補足A\r\n補足B",
        })),
    )
    .await;
    assert_eq!(crlf_upserted.entry.summary, "1行目\n2行目");
    assert_eq!(
        crlf_upserted.entry.context_note.as_deref(),
        Some("補足A\n補足B")
    );

    // 7. list / explain の workspace_id 制御文字拒否
    let list_ctrl_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_LIST,
        Some(json!({ "workspace_id": "ws\u{0007}bad" })),
    )
    .await;
    assert_eq!(list_ctrl_code, ErrorCode::InvalidParams);

    let explain_ctrl_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": "ws\u{0007}bad",
            "term": "C1",
            "context_excerpt": "C1",
        })),
    )
    .await;
    assert_eq!(explain_ctrl_code, ErrorCode::InvalidParams);

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// シナリオ ⑧: v1.5 4 スコープ RPC + glossary.import_scope + 0 トークン優先解決 E2E
// =========================================================================

#[tokio::test]
async fn 四スコープrpc_import_scope_0トークン優先解決がe2eで機能する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let spy = SpyGlossaryDriver::new(
        "spy-4scope",
        TestDriverBehavior::RespondJson {
            delay: Duration::ZERO,
            json_text:
                r#"{"expansion":"Fallback","summary":"LLM fallback","category":"cloud_infra"}"#
                    .to_owned(),
        },
    );
    let daemon = start_test_daemon(
        data_dir.clone(),
        vec![Arc::clone(&spy) as Arc<dyn AgentDriver>],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();
    let ws = create_workspace(&client, daemon.addr, &daemon.token, &tmp.path().join("ws")).await;

    // プロジェクト行を state.db へ直接作成（M11-2 並列実装と独立）
    let db_url = format!(
        "sqlite://{}",
        data_dir
            .join("state.db")
            .to_string_lossy()
            .replace('\\', "/")
    );
    let pool = sqlx::SqlitePool::connect(&db_url)
        .await
        .expect("connect state.db");
    sqlx::query(
        "INSERT INTO projects (project_id, name, sort_order, is_collapsed, created_at_ms, updated_at_ms) \
         VALUES ('proj_e2e', 'E2E Project', 0, 0, 1000, 1000)",
    )
    .execute(&pool)
    .await
    .expect("insert proj_e2e");
    pool.close().await;

    // セッション作成
    let session: nexum_contracts::SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "spy-4scope",
            "title": "4-scope glossary session",
        })),
    )
    .await;

    // 解説エージェント設定を有効化（0 トークンキャッシュ時は 0 回呼出になることを検証）
    let _settings: GlossarySettings = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_SETTINGS_UPDATE,
        Some(json!({
            "annotations_enabled": true,
            "highlight_unknown_acronyms": true,
            "auto_extract_conversation": true,
            "agent_enabled": true,
            "driver_id": "spy-4scope",
            "auto_cache": true,
            "max_context_chars": 300,
            "timeout_secs": 15,
        })),
    )
    .await;

    // 全 4 スコープへ同一用語 "K8S" を登録（CloudInfra カテゴリ）
    let g_entry: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "global",
            "term": "K8S",
            "summary": "Global K8S",
            "category": "cloud_infra",
        })),
    )
    .await;
    let p_entry: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "project",
            "project_id": "proj_e2e",
            "term": "K8S",
            "summary": "Project K8S",
            "category": "cloud_infra",
        })),
    )
    .await;
    let w_entry: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "workspace",
            "workspace_id": ws.workspace_id,
            "term": "K8S",
            "summary": "Workspace K8S",
            "category": "cloud_infra",
        })),
    )
    .await;
    let s_entry: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "session",
            "session_id": session.session_id,
            "term": "K8S",
            "summary": "Session K8S",
            "category": "cloud_infra",
        })),
    )
    .await;

    assert_eq!(g_entry.entry.category, GlossaryCategoryKind::CloudInfra);
    assert_eq!(p_entry.entry.scope, GlossaryScope::Project);
    assert_eq!(s_entry.entry.scope, GlossaryScope::Session);

    // 4 スコープ統合 list & 単一スコープ list
    let all_4: GlossaryListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_LIST,
        Some(json!({
            "project_id": "proj_e2e",
            "workspace_id": ws.workspace_id,
            "session_id": session.session_id,
            "include_global": true,
        })),
    )
    .await;
    assert_eq!(all_4.entries.len(), 4);

    let proj_only: GlossaryListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_LIST,
        Some(json!({
            "scope": "project",
            "project_id": "proj_e2e",
        })),
    )
    .await;
    assert_eq!(proj_only.entries.len(), 1);
    assert_eq!(proj_only.entries[0].entry_id, p_entry.entry.entry_id);

    // 0 トークン優先解決: session > workspace > project > global
    let explain_params = || {
        json!({
            "workspace_id": ws.workspace_id,
            "project_id": "proj_e2e",
            "session_id": session.session_id,
            "term": "k8s",
            "context_excerpt": "K8S クラスタ構成",
            "language": "ja",
            "force_refresh": false,
        })
    };

    let hit_sess: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(explain_params()),
    )
    .await;
    assert!(hit_sess.cached);
    assert_eq!(hit_sess.summary, "Session K8S");
    assert_eq!(
        hit_sess.saved_entry.as_ref().map(|e| e.scope),
        Some(GlossaryScope::Session)
    );

    let _: GlossaryDeleteResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_DELETE,
        Some(json!({ "entry_id": s_entry.entry.entry_id })),
    )
    .await;
    let hit_ws: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(explain_params()),
    )
    .await;
    assert!(hit_ws.cached);
    assert_eq!(hit_ws.summary, "Workspace K8S");
    assert_eq!(
        hit_ws.saved_entry.as_ref().map(|e| e.scope),
        Some(GlossaryScope::Workspace)
    );

    let _: GlossaryDeleteResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_DELETE,
        Some(json!({ "entry_id": w_entry.entry.entry_id })),
    )
    .await;
    let hit_proj: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(explain_params()),
    )
    .await;
    assert!(hit_proj.cached);
    assert_eq!(hit_proj.summary, "Project K8S");
    assert_eq!(
        hit_proj.saved_entry.as_ref().map(|e| e.scope),
        Some(GlossaryScope::Project)
    );

    let _: GlossaryDeleteResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_DELETE,
        Some(json!({ "entry_id": p_entry.entry.entry_id })),
    )
    .await;
    let hit_global: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(explain_params()),
    )
    .await;
    assert!(hit_global.cached);
    assert_eq!(hit_global.summary, "Global K8S");
    assert_eq!(
        hit_global.saved_entry.as_ref().map(|e| e.scope),
        Some(GlossaryScope::Global)
    );
    // 4 回すべて 0 トークン（ドライバー起動 0 回）
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 0);

    // 追加検証 A: 別ワークスペースに属する session_id の指定は即拒否されドライバーも起動されない
    let ws_other = create_workspace(
        &client,
        daemon.addr,
        &daemon.token,
        &tmp.path().join("ws_other"),
    )
    .await;
    let other_session: nexum_contracts::SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws_other.workspace_id,
            "driver_id": "spy-4scope",
            "title": "other workspace session",
        })),
    )
    .await;
    let cross_ws_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "session_id": other_session.session_id,
            "term": "K8S",
            "context_excerpt": "クロスワークスペース混在テスト",
            "language": "ja",
            "force_refresh": false,
        })),
    )
    .await;
    assert_eq!(cross_ws_code, ErrorCode::InvalidParams);
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 0);

    // 追加検証 B: project_id 未指定でも session.project_id から自動補完され Project スコープを 0 トークン解決する
    let pool = sqlx::SqlitePool::connect(&db_url)
        .await
        .expect("reconnect state.db");
    sqlx::query("UPDATE sessions SET project_id = 'proj_e2e' WHERE session_id = ?1")
        .bind(&session.session_id)
        .execute(&pool)
        .await
        .expect("assign project_id to session");
    pool.close().await;

    let _p_inferred: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "project",
            "project_id": "proj_e2e",
            "term": "CNI",
            "summary": "Container Network Interface（Project 自動補完解決）",
            "category": "cloud_infra",
        })),
    )
    .await;
    let inferred_hit: GlossaryExplainResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_EXPLAIN,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "session_id": session.session_id,
            "term": "cni",
            "context_excerpt": "CNI プラグイン設定",
            "language": "ja",
            "force_refresh": false,
        })),
    )
    .await;
    assert!(inferred_hit.cached);
    assert_eq!(
        inferred_hit.summary,
        "Container Network Interface（Project 自動補完解決）"
    );
    assert_eq!(
        inferred_hit.saved_entry.as_ref().map(|e| e.scope),
        Some(GlossaryScope::Project)
    );
    assert_eq!(spy.start_count.load(Ordering::SeqCst), 0);

    // glossary.import_scope: Global -> Session (Skip & Overwrite)
    let _g_vpc: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "global",
            "term": "VPC",
            "summary": "Virtual Private Cloud",
            "category": "cloud_infra",
        })),
    )
    .await;
    let _s_k8s_local: nexum_contracts::GlossaryUpsertResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_UPSERT,
        Some(json!({
            "scope": "session",
            "session_id": session.session_id,
            "term": "K8S",
            "summary": "Session local K8S",
            "category": "custom",
        })),
    )
    .await;

    let import_skip: nexum_contracts::GlossaryImportScopeResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_IMPORT_SCOPE,
        Some(json!({
            "source": { "scope": "global" },
            "target": { "scope": "session", "session_id": session.session_id },
            "conflict_policy": "skip",
        })),
    )
    .await;
    assert_eq!(import_skip.imported_count, 1);
    assert_eq!(import_skip.overwritten_count, 0);
    assert_eq!(import_skip.skipped_count, 1);

    let import_ow: nexum_contracts::GlossaryImportScopeResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::GLOSSARY_IMPORT_SCOPE,
        Some(json!({
            "source": { "scope": "global" },
            "target": { "scope": "session", "session_id": session.session_id },
            "entry_ids": [g_entry.entry.entry_id],
            "conflict_policy": "overwrite",
        })),
    )
    .await;
    assert_eq!(import_ow.imported_count, 0);
    assert_eq!(import_ow.overwritten_count, 1);
    assert_eq!(import_ow.skipped_count, 0);

    // 同一スコープ拒否 & 不在宛先拒否
    let same_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_IMPORT_SCOPE,
        Some(json!({
            "source": { "scope": "global" },
            "target": { "scope": "global" },
        })),
    )
    .await;
    assert_eq!(same_code, ErrorCode::InvalidParams);

    let missing_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::GLOSSARY_IMPORT_SCOPE,
        Some(json!({
            "source": { "scope": "global" },
            "target": { "scope": "project", "project_id": "proj_nonexistent" },
        })),
    )
    .await;
    assert_eq!(missing_code, ErrorCode::NotFound);

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}
