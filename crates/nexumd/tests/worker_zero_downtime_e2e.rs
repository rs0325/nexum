#![forbid(unsafe_code)]
//! Issue #96: 3OS 決定論的ホットスワップ無停止アップデート 7 ステップ E2E テスト。
//!
//! 外部ネットワーク不要・OS キーリング非使用（`InMemorySecretStore` 注入）・
//! ファイル／チャネルバリア駆動（固定スリープ依存なし）で Linux / macOS / Windows すべてで
//! 決定論的に以下を実証する:
//! 1. Daemon #1 起動 & 3 並行ワークロード開始（ストリーミングセッション・2 ステージ Workflow + 承認待ち・実ローカル PTY）
//! 2. シャドウランタイム存在確認 & `system.resources.snapshot` 重複ゼロ帰属 (`in_process_harness == false`)
//!    & `RemotePasskey` からの `system.shutdown` 拒否 (`PermissionDenied`)
//! 3. `system.shutdown { preserve_workers: true }` による Daemon #1 完全停止・`daemon.json` 消滅・HTTP ポート閉鎖
//! 4. デーモン完全不在中におけるストリーミング出力 (`CHUNK_DURING_DOWNTIME_2`) と PTY 出力 (`PTY_DURING_DOWNTIME`) の進行
//! 5. Daemon #2 起動 & 自動再アタッチ直後の状態維持検証（`running` / `Pending` / `alive: true`）
//! 6. 欠損・重複ゼロのイベント回収 & FTS5 検索、`attention.resolve` → Stage 2 自動完走、
//!    PTY スクロールバック復元＋往復入力＋リサイズ、Daemon #2 上での `ResourceMonitor` 重複ゼロ再帰属
//! 7. `system.shutdown { preserve_workers: false }` 後の全ワーカー PID 消滅 & `<data_dir>/workers/` 空確認

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use futures_util::{SinkExt, StreamExt};
use nexum_contracts::{
    AttentionDecision, AttentionListParams, AttentionListResult, AttentionResolveParams,
    AttentionResolveResult, AttentionStatus, ErrorCode, HarnessSaveParams, HarnessSaveResult,
    HarnessSaveSource, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, NormalizedAgentEvent,
    PairingRedeemResponse, PtyCreateParams, PtyInfo, PtyListParams, PtyListResult, PtyResizeParams,
    PtyResizeResult, RemotePairingStartResult, SessionCreateParams, SessionEventsParams,
    SessionEventsResult, SessionListParams, SessionListResult, SessionSearchParams,
    SessionSearchResult, SessionSendTurnParams, SessionSendTurnResult, SessionStatus,
    SessionSummary, SystemResourcesSnapshotResult, SystemShutdownParams, SystemShutdownResult,
    TurnStopReason, WebAuthnRegisterFinishResponse, WebAuthnRegisterStartResponse,
    WorkflowRunParams, WorkflowRunResult, WorkflowRunStatus, WorkflowStageRunStatus,
    WorkflowStatusParams, WorkflowStatusResult, WorkspaceCreateParams, WorkspaceRecord,
    rpc_methods,
};
use nexum_core::secrets::{InMemorySecretStore, SecretStore, SecretString};
use nexum_worker::{WorkerMode, workers_root_dir};
use nexumd::worker_bridge::is_worker_pid_alive;
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, ShutdownMode, start_daemon_with_options};
use p256::SecretKey;
use p256::ecdsa::SigningKey;
use reqwest::Client;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue as WsHeaderValue;

// =============================================================================
// 決定論的バリア付きローカル OpenAI 互換 SSE サーバー
// =============================================================================

struct BarrierLlmState {
    release_downtime_chunk: Arc<Notify>,
    downtime_chunk_flushed: Arc<Notify>,
    release_final_chunk: Arc<Notify>,
    wf_stage1_calls: AtomicU64,
}

struct BarrierLlmServer {
    addr: SocketAddr,
    state: Arc<BarrierLlmState>,
    handle: JoinHandle<()>,
}

impl BarrierLlmServer {
    async fn start() -> Self {
        let state = Arc::new(BarrierLlmState {
            release_downtime_chunk: Arc::new(Notify::new()),
            downtime_chunk_flushed: Arc::new(Notify::new()),
            release_final_chunk: Arc::new(Notify::new()),
            wf_stage1_calls: AtomicU64::new(0),
        });

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(handle_barrier_chat_completions),
            )
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind barrier llm server");
        let addr = listener.local_addr().expect("barrier llm local_addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            addr,
            state,
            handle,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }
}

impl Drop for BarrierLlmServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn sse_content_frame(model: &str, text: &str) -> String {
    let frame = json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion.chunk",
        "created": 1700000000,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": { "content": text },
            "finish_reason": Value::Null
        }]
    });
    format!("data: {frame}\n\n")
}

fn sse_finish_frame(model: &str, reason: &str) -> String {
    let finish = json!({
        "id": "chatcmpl-e2e",
        "object": "chat.completion.chunk",
        "created": 1700000000,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": reason
        }],
        "usage": {
            "prompt_tokens": 20,
            "completion_tokens": 10,
            "total_tokens": 30
        }
    });
    format!("data: {finish}\n\ndata: [DONE]\n\n")
}

fn sse_tool_call_response(model: &str, call_id: &str, tool_name: &str, args_json: &str) -> String {
    let tc = json!({
        "id": "chatcmpl-e2e-tc",
        "object": "chat.completion.chunk",
        "created": 1700000000,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": args_json
                    }
                }]
            },
            "finish_reason": Value::Null
        }]
    });
    format!("data: {tc}\n\n{}", sse_finish_frame(model, "tool_calls"))
}

async fn handle_barrier_chat_completions(
    State(state): State<Arc<BarrierLlmState>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gpt-4o-mini")
        .to_owned();
    let raw_text = body.to_string();

    // ワークロード (A): バリア駆動 3 チャンクストリーミングセッション
    if raw_text.contains("WORKLOAD_A_STREAM_BARRIER") {
        let (tx, rx) = mpsc::unbounded_channel::<Result<String, std::io::Error>>();
        let state_clone = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = tx.send(Ok(sse_content_frame(&model, "CHUNK_BEFORE_1 ")));
            state_clone.release_downtime_chunk.notified().await;
            let _ = tx.send(Ok(sse_content_frame(&model, "CHUNK_DURING_DOWNTIME_2 ")));
            // チャンクが HTTP ストリームへ押し出されたことをテスト側へ通知する
            tokio::time::sleep(Duration::from_millis(60)).await;
            state_clone.downtime_chunk_flushed.notify_one();
            state_clone.release_final_chunk.notified().await;
            let _ = tx.send(Ok(sse_content_frame(&model, "CHUNK_AFTER_3")));
            let _ = tx.send(Ok(sse_finish_frame(&model, "stop")));
        });

        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        return resp;
    }

    // ワークロード (B) Stage 2: 後続ステージ完了応答
    if raw_text.contains("WORKLOAD_B_STAGE_2") {
        let payload = format!(
            "{}{}",
            sse_content_frame(&model, "STAGE_2_COMPLETE"),
            sse_finish_frame(&model, "stop")
        );
        return build_sse_response(payload);
    }

    // 異常切断後の復旧ターン応答
    if raw_text.contains("WORKLOAD_RECOVERY_AFTER_DISCONNECT") {
        let payload = format!(
            "{}{}",
            sse_content_frame(&model, "RECOVERY_TURN_OK"),
            sse_finish_frame(&model, "stop")
        );
        return build_sse_response(payload);
    }

    // ワークロード (B) Stage 1: 初回は shell_exec (ポリシー ask) を呼び出し、承認後に完了応答
    let call_idx = state.wf_stage1_calls.fetch_add(1, Ordering::AcqRel);
    let payload = if call_idx == 0 {
        let args = json!({ "command": "echo STAGE1_APPROVED_OK" }).to_string();
        sse_tool_call_response(&model, "call_stage1_shell", "shell_exec", &args)
    } else {
        format!(
            "{}{}",
            sse_content_frame(&model, "STAGE_1_DONE_AFTER_APPROVAL"),
            sse_finish_frame(&model, "stop")
        )
    };
    build_sse_response(payload)
}

fn build_sse_response(payload: String) -> Response {
    let mut resp = Response::new(Body::from(payload));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

// =============================================================================
// ヘルパー関数
// =============================================================================

async fn start_detached_daemon(
    data_dir: PathBuf,
    secret_store: Arc<InMemorySecretStore>,
    llm_base_url: String,
    allowed_remote_origins: Vec<String>,
) -> RunningDaemon {
    let mut overrides = HashMap::new();
    overrides.insert("openai".to_owned(), llm_base_url);
    let options = DaemonOptions {
        secret_store: Some(secret_store as Arc<dyn SecretStore>),
        provider_endpoint_overrides: overrides,
        allowed_remote_origins,
        worker_mode: WorkerMode::Detached {
            source_binary: PathBuf::from(env!("CARGO_BIN_EXE_nexumd")),
        },
        ..DaemonOptions::default()
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    };
    start_daemon_with_options(config, Vec::new(), options)
        .await
        .expect("start detached daemon")
}

async fn rpc_raw(
    client: &Client,
    addr: SocketAddr,
    token: Option<&str>,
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
    if let Some(tok) = token {
        builder = builder.bearer_auth(tok);
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let resp = builder.send().await.expect("send rpc");
    let status = resp.status();
    let parsed: JsonRpcResponse = resp.json().await.expect("parse rpc response");
    (status, parsed)
}

async fn rpc_ok<P: Serialize, R: DeserializeOwned>(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<P>,
) -> R {
    let params_val = params.map(|p| serde_json::to_value(p).expect("serialize params"));
    let (status, resp) = rpc_raw(client, addr, Some(token), &[], method, params_val).await;
    assert_eq!(status, StatusCode::OK, "HTTP error on {method}");
    assert!(
        resp.error.is_none(),
        "RPC {method} failed: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("missing rpc result")).expect("decode rpc result")
}

/// テスト用リモート Passkey セッション Cookie を発行する（`system.shutdown` 認可境界テスト用）。
async fn register_remote_passkey_cookie(
    client: &Client,
    addr: SocketAddr,
    loopback_token: &str,
    rp_origin: &str,
    rp_id: &str,
) -> String {
    let pairing: RemotePairingStartResult = rpc_ok(
        client,
        addr,
        loopback_token,
        "remote_access.pairing.start",
        Some(json!({
            "rp_origin": rp_origin,
            "device_label_hint": "ZeroDowntimeRemote",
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
        .expect("pairing redeem");
    assert_eq!(redeem_resp.status(), StatusCode::OK);
    let redeem: PairingRedeemResponse = redeem_resp.json().await.expect("parse redeem");

    let reg_start_resp = client
        .post(format!("http://{addr}/api/auth/webauthn/register/start"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .json(&json!({
            "registration_ticket": redeem.registration_ticket,
            "device_name": "ZeroDowntimeRemote",
        }))
        .send()
        .await
        .expect("webauthn register start");
    assert_eq!(reg_start_resp.status(), StatusCode::OK);
    let reg_start: WebAuthnRegisterStartResponse =
        reg_start_resp.json().await.expect("parse reg start");
    let challenge = reg_start.public_key["challenge"]
        .as_str()
        .expect("challenge")
        .to_owned();

    let secret_key = SecretKey::from_slice(&[7u8; 32]).expect("test p256 key");
    let signing_key = SigningKey::from(&secret_key);
    let verifying_key = signing_key.verifying_key();
    let encoded_point = verifying_key.to_sec1_point(false);
    let sec1 = encoded_point.as_bytes();
    let x_bytes = sec1[1..33].to_vec();
    let y_bytes = sec1[33..65].to_vec();

    let cose_map = CborValue::Map(vec![
        (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
        (
            CborValue::Integer(3.into()),
            CborValue::Integer((-7).into()),
        ),
        (
            CborValue::Integer((-1).into()),
            CborValue::Integer(1.into()),
        ),
        (CborValue::Integer((-2).into()), CborValue::Bytes(x_bytes)),
        (CborValue::Integer((-3).into()), CborValue::Bytes(y_bytes)),
    ]);
    let mut cose_bytes = Vec::new();
    ciborium::into_writer(&cose_map, &mut cose_bytes).expect("encode cose");

    let cred_id = b"e2e-cred-001".to_vec();
    let rp_id_hash = Sha256::digest(rp_id.as_bytes());
    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&rp_id_hash);
    auth_data.push(0x01 | 0x04 | 0x40);
    auth_data.extend_from_slice(&0u32.to_be_bytes());
    auth_data.extend_from_slice(&[0u8; 16]);
    auth_data.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    auth_data.extend_from_slice(&cred_id);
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
    ciborium::into_writer(&att_obj, &mut att_bytes).expect("encode attestation");

    let client_data = json!({
        "type": "webauthn.create",
        "challenge": challenge,
        "origin": rp_origin,
        "crossOrigin": false
    });
    let client_data_b64 = URL_SAFE_NO_PAD.encode(client_data.to_string().as_bytes());
    let id_b64 = URL_SAFE_NO_PAD.encode(&cred_id);

    let finish_resp = client
        .post(format!("http://{addr}/api/auth/webauthn/register/finish"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .json(&json!({
            "challenge_id": reg_start.challenge_id,
            "device_name": "ZeroDowntimeRemote",
            "credential": {
                "id": id_b64,
                "rawId": id_b64,
                "type": "public-key",
                "response": {
                    "clientDataJSON": client_data_b64,
                    "attestationObject": URL_SAFE_NO_PAD.encode(&att_bytes),
                    "transports": ["internal"],
                }
            }
        }))
        .send()
        .await
        .expect("webauthn register finish");
    assert_eq!(finish_resp.status(), StatusCode::OK);
    let cookie = finish_resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|raw| {
            raw.starts_with("__Host-nexum_session=")
                .then(|| raw.split(';').next().unwrap().to_owned())
        })
        .expect("session cookie");
    let _parsed: WebAuthnRegisterFinishResponse =
        finish_resp.json().await.expect("parse register finish");
    cookie
}

async fn connect_pty_ws(
    addr: SocketAddr,
    token: &str,
    pty_id: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = format!("ws://{addr}/ws/pty/{pty_id}");
    let mut req = url.into_client_request().expect("build pty ws req");
    req.headers_mut().insert(
        "Authorization",
        WsHeaderValue::from_str(&format!("Bearer {token}")).expect("auth header"),
    );
    let (ws, _) = connect_async(req).await.expect("connect pty ws");
    ws
}

async fn wait_for_pty_output(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    buf: &mut String,
    needle: &str,
    retry_cmd: Option<&str>,
    timeout: Duration,
) {
    let mut sent_dsr = false;
    let deadline = tokio::time::Instant::now() + timeout;
    while !buf.contains(needle) {
        if !sent_dsr && buf.contains("\x1b[6n") {
            sent_dsr = true;
            let _ = ws
                .send(WsMessage::Binary(b"\x1b[1;1R".to_vec().into()))
                .await;
            if let Some(cmd) = retry_cmd {
                let _ = ws
                    .send(WsMessage::Binary(cmd.as_bytes().to_vec().into()))
                    .await;
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for PTY output containing '{needle}'; captured: {buf:?}"
        );
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(WsMessage::Binary(bytes)))) => {
                buf.push_str(&String::from_utf8_lossy(&bytes));
            }
            Ok(Some(Ok(_))) => {}
            Ok(other) => {
                panic!(
                    "PTY websocket ended before seeing '{needle}': {other:?}; captured: {buf:?}"
                );
            }
            Err(_) => {
                panic!("timed out waiting for PTY output containing '{needle}'; captured: {buf:?}");
            }
        }
    }
}

fn assert_snapshot_zero_duplicates(snapshot: &SystemResourcesSnapshotResult) -> HashSet<u32> {
    let mut seen = HashSet::new();
    seen.insert(snapshot.daemon.pid);
    for s in &snapshot.sessions {
        for p in &s.processes {
            assert!(
                seen.insert(p.pid),
                "duplicate pid {} detected in session group {}",
                p.pid,
                s.session_id
            );
        }
    }
    for pty in &snapshot.ptys {
        for p in &pty.processes {
            assert!(
                seen.insert(p.pid),
                "duplicate pid {} detected in pty group {}",
                p.pid,
                pty.pty_id
            );
        }
    }
    seen
}

/// 2 コア CI ランナー等でデバッグビルドの大型 `nexumd` バイナリ SHA-256 ステージングが
/// 並列実行により競合するのを防ぐため、マルチデーモン E2E テスト同士を直列化するミューテックス。
static E2E_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// テスト途中でパニックした場合でもデーモンとワーカーの停止要求を漏らさない RAII ガード。
struct DaemonShutdownGuard {
    shutdown_tx: Option<tokio::sync::watch::Sender<Option<ShutdownMode>>>,
}

impl DaemonShutdownGuard {
    fn new(daemon: &RunningDaemon) -> Self {
        Self {
            shutdown_tx: Some(daemon.shutdown_sender()),
        }
    }

    fn disarm(&mut self) {
        self.shutdown_tx = None;
    }
}

impl Drop for DaemonShutdownGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(Some(ShutdownMode::TerminateWorkers));
        }
    }
}

// =============================================================================
// 7 ステップ一気通貫ホットスワップ無停止 E2E シナリオ
// =============================================================================

#[tokio::test]
async fn 決定論的3osホットスワップ無停止アップデート7ステップe2e() {
    let _serial_guard = E2E_SERIAL.lock().await;
    let temp = TempDir::new().expect("create temp dir");
    let data_dir = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace");
    let barriers_dir = temp.path().join("barriers");
    fs::create_dir_all(&data_dir).expect("create data_dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace_dir");
    fs::create_dir_all(&barriers_dir).expect("create barriers_dir");

    let llm_server = BarrierLlmServer::start().await;
    let secret_store = Arc::new(InMemorySecretStore::new());
    secret_store
        .set_provider_key("openai", SecretString::new("sk-test-e2e-zero-downtime"))
        .expect("set dummy openai key");

    let remote_origin = "https://remote-e2e.example.com";
    let client = Client::new();

    // -------------------------------------------------------------------------
    // Step 1: Daemon #1 起動 & 3 並行ワークロード開始
    // -------------------------------------------------------------------------
    let daemon1 = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm_server.base_url(),
        vec![remote_origin.to_owned()],
    )
    .await;
    let mut daemon1_guard = DaemonShutdownGuard::new(&daemon1);
    let addr1 = daemon1.addr;
    let token1 = daemon1.token.clone();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        addr1,
        &token1,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("ZeroDowntimeWS".to_owned()),
            root_path: workspace_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    // ワークロード (A)/(B) 用ハーネス定義を保存（shell_exec = "ask" + 2 ステージ DAG）
    let harness_toml = r#"
name = "zero-downtime-e2e"
display_name = "Zero Downtime E2E Harness"
description = "3OS hot-swap E2E harness"

[prompt]
include_environment_facts = false

[models]
primary = { provider_id = "openai", model_id = "gpt-4o-mini" }

[tools]
builtin = ["shell_exec"]
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "ask"

[workflow]
id = "wf-hot-swap"
display_name = "Hot Swap 2-Stage Workflow"
fail_fast = true

[[workflow.stages]]
id = "stage-1"
display_name = "Stage 1 (Approval)"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "zero-downtime-e2e"
prompt_template = "WORKLOAD_B_STAGE_1 {{workflow_goal}}"

[[workflow.stages]]
id = "stage-2"
display_name = "Stage 2 (Follow-up)"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "zero-downtime-e2e"
depends_on = ["stage-1"]
prompt_template = "WORKLOAD_B_STAGE_2 prev={{stages.stage-1.output}}"
"#;

    let _saved: HarnessSaveResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws_rec.workspace_id.clone(),
            name: "zero-downtime-e2e".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    // (A) ストリーミングセッション作成＆開始
    let session_a: SessionSummary = rpc_ok(
        &client,
        addr1,
        &token1,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("Workload A Stream".to_owned()),
            worktree_path: None,
            working_dir: None,
            resume_external_id: None,
            fork_session: None,
            parent_session_id: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("zero-downtime-e2e".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    let _turn_a: SessionSendTurnResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session_a.session_id.clone(),
            prompt: "WORKLOAD_A_STREAM_BARRIER".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    // CHUNK_BEFORE_1 到達を待機
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            addr1,
            &token1,
            "session.events",
            Some(SessionEventsParams {
                session_id: session_a.session_id.clone(),
                after_seq_id: None,
                before_seq_id: None,
                tail_items: None,
                limit: Some(100),
            }),
        )
        .await;
        let has_chunk1 = evs.events.iter().any(|e| {
            matches!(&e.event, NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("CHUNK_BEFORE_1"))
        });
        if has_chunk1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for CHUNK_BEFORE_1"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // (B) 2 ステージ WorkflowRun 開始 → Stage 1 の Pending AttentionItem 到達を待機
    let wf_start: WorkflowRunResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "workflow.run",
        Some(WorkflowRunParams {
            workspace_id: ws_rec.workspace_id.clone(),
            harness_name: "zero-downtime-e2e".to_owned(),
            goal_prompt: "Execute hot-swap workflow".to_owned(),
        }),
    )
    .await;
    let wf_run_id = wf_start.run.workflow_run_id.clone();
    let stage1_session_id = wf_start
        .run
        .stages
        .iter()
        .find(|s| s.stage_id == "stage-1")
        .and_then(|s| s.session_id.clone())
        .expect("stage-1 session_id");

    let stage1_attention_id = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let att_list: AttentionListResult = rpc_ok(
                &client,
                addr1,
                &token1,
                "attention.list",
                Some(AttentionListParams {
                    workspace_id: Some(ws_rec.workspace_id.clone()),
                    session_id: Some(stage1_session_id.clone()),
                    status: Some(AttentionStatus::Pending),
                    limit: Some(10),
                }),
            )
            .await;
            if let Some(first) = att_list.items.first() {
                break first.attention_id.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for stage-1 Pending AttentionItem"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    // (C) 実ローカル PTY 起動（Unix: sh / Windows: cmd）
    let pty_shell = if cfg!(windows) { "cmd" } else { "sh" };
    let pty_info: PtyInfo = rpc_ok(
        &client,
        addr1,
        &token1,
        "pty.create",
        Some(PtyCreateParams {
            workspace_id: ws_rec.workspace_id.clone(),
            session_id: None,
            cwd: Some(workspace_dir.to_string_lossy().into_owned()),
            cols: 100,
            rows: 30,
            shell: Some(pty_shell.to_owned()),
        }),
    )
    .await;
    let pty_id = pty_info.pty_id.clone();

    let mut pty_ws1 = connect_pty_ws(addr1, &token1, &pty_id).await;
    let mut pty_buf1 = String::new();
    // 入力エコーバックによる誤陽性を排除するため、期待トークンリテラルを含まないコマンドで生成出力させる。
    let before_pty_cmd = if cfg!(windows) {
        "echo PTY_BEFORE_^UPDATE\r".to_owned()
    } else {
        "printf 'PTY_BEFORE_%s\\n' 'UPDATE'\n".to_owned()
    };
    assert!(
        !before_pty_cmd.contains("PTY_BEFORE_UPDATE"),
        "before_pty_cmd must not contain literal token"
    );
    pty_ws1
        .send(WsMessage::Binary(before_pty_cmd.as_bytes().to_vec().into()))
        .await
        .expect("write PTY_BEFORE_UPDATE");
    wait_for_pty_output(
        &mut pty_ws1,
        &mut pty_buf1,
        "PTY_BEFORE_UPDATE",
        Some(&before_pty_cmd),
        Duration::from_secs(10),
    )
    .await;

    // -------------------------------------------------------------------------
    // Step 2: シャドウランタイム存在 & ResourceMonitor 重複ゼロ帰属 & RemotePasskey 認可境界
    // -------------------------------------------------------------------------
    let runtime_dir = data_dir.join("runtime");
    assert!(
        runtime_dir.is_dir(),
        "expected shadow runtime dir at {}",
        runtime_dir.display()
    );
    let runtime_entries: Vec<_> = fs::read_dir(&runtime_dir)
        .expect("read runtime dir")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .collect();
    assert!(
        !runtime_entries.is_empty(),
        "expected at least one staged shadow runtime binary directory"
    );

    let snap1: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        addr1,
        &token1,
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None::<Value>,
    )
    .await;
    let _all_pids1 = assert_snapshot_zero_duplicates(&snap1);

    let group_a1 = snap1
        .sessions
        .iter()
        .find(|s| s.session_id == session_a.session_id)
        .expect("session A in snapshot #1");
    assert!(
        !group_a1.in_process_harness,
        "detached nexum-harness session A must report in_process_harness == false"
    );
    assert!(
        !group_a1.processes.is_empty(),
        "detached session A must attribute its worker PID"
    );

    let group_b1 = snap1
        .sessions
        .iter()
        .find(|s| s.session_id == stage1_session_id)
        .expect("workflow stage-1 session in snapshot #1");
    assert!(
        !group_b1.in_process_harness,
        "detached nexum-harness workflow stage-1 must report in_process_harness == false"
    );
    assert!(
        !group_b1.processes.is_empty(),
        "detached workflow stage-1 must attribute its worker PID"
    );

    let group_pty1 = snap1
        .ptys
        .iter()
        .find(|p| p.pty_id == pty_id)
        .expect("PTY in snapshot #1");
    assert!(
        !group_pty1.processes.is_empty(),
        "detached PTY must attribute its worker/shell PIDs"
    );

    // Step 7 終了検証用に全ワーカー PID を記録する
    let mut recorded_worker_pids: Vec<u32> = Vec::new();
    for entry in nexum_worker::scan_worker_dirs(&data_dir).expect("scan workers #1") {
        if let Some(meta) = entry.metadata {
            recorded_worker_pids.push(meta.pid);
        }
    }
    assert!(
        recorded_worker_pids.len() >= 3,
        "expected >= 3 detached workers (A, B, C), found {:?}",
        recorded_worker_pids
    );

    // セキュリティ境界: RemotePasskey からの system.shutdown は PermissionDenied で拒否されること
    let remote_rp_id = "remote-e2e.example.com";
    let remote_cookie =
        register_remote_passkey_cookie(&client, addr1, &token1, remote_origin, remote_rp_id).await;
    let (remote_status, remote_resp) = rpc_raw(
        &client,
        addr1,
        None,
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", remote_rp_id),
            ("Origin", remote_origin),
            ("Cookie", &remote_cookie),
        ],
        "system.shutdown",
        Some(json!({ "preserve_workers": true })),
    )
    .await;
    assert_eq!(remote_status, StatusCode::OK);
    let remote_err = remote_resp
        .error
        .expect("remote system.shutdown must be rejected");
    assert_eq!(
        remote_err.code,
        ErrorCode::PermissionDenied,
        "expected PermissionDenied for remote system.shutdown, got {remote_err:?}"
    );

    // デーモン不在中に PTY 出力を発生させるためのファイルバリア待機コマンドを PTY へ仕込む
    // （入力エコーバック誤陽性を排除するため、コマンド文字列に期待トークンリテラルを含めない）
    let pty_go_barrier = barriers_dir.join("pty_go.flag");
    let pty_done_marker = barriers_dir.join("pty_done.flag");
    let pty_barrier_cmd = if cfg!(windows) {
        format!(
            "powershell -NoProfile -Command \"while (-not (Test-Path '{}')) {{ Start-Sleep -Milliseconds 30 }}; Write-Output ('PTY_DURING_' + 'DOWNTIME'); Set-Content -Path '{}' -Value 'ok'\"\r\n",
            pty_go_barrier.display(),
            pty_done_marker.display()
        )
    } else {
        format!(
            "while [ ! -f '{}' ]; do sleep 0.05; done; printf 'PTY_DURING_%s\\n' 'DOWNTIME'; touch '{}'\n",
            pty_go_barrier.display(),
            pty_done_marker.display()
        )
    };
    assert!(
        !pty_barrier_cmd.contains("PTY_DURING_DOWNTIME"),
        "pty_barrier_cmd must not contain literal token"
    );
    pty_ws1
        .send(WsMessage::Binary(pty_barrier_cmd.into_bytes().into()))
        .await
        .expect("send pty downtime barrier command");
    // シェルがコマンドを読み取って待機ループに入るまで一瞬だけ譲る
    tokio::time::sleep(Duration::from_millis(150)).await;
    drop(pty_ws1);

    // -------------------------------------------------------------------------
    // Step 3: Daemon #1 へ system.shutdown { preserve_workers: true }
    // -------------------------------------------------------------------------
    let shutdown1: SystemShutdownResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(true),
        }),
    )
    .await;
    assert!(shutdown1.shutting_down);

    tokio::time::timeout(Duration::from_secs(10), daemon1.wait())
        .await
        .expect("daemon1 wait timeout")
        .expect("daemon1 clean exit");
    daemon1_guard.disarm();

    assert!(
        !data_dir.join("daemon.json").exists(),
        "daemon.json must be removed after Daemon #1 shutdown"
    );
    assert!(
        TcpStream::connect(addr1).await.is_err(),
        "Daemon #1 HTTP port must be closed after shutdown"
    );

    // -------------------------------------------------------------------------
    // Step 4: デーモン完全不在中のバックグラウンド進行
    // -------------------------------------------------------------------------
    // (A) 不在中チャンクを解放してワーカーのリングバッファへ蓄積させる
    llm_server.state.release_downtime_chunk.notify_one();
    tokio::time::timeout(
        Duration::from_secs(5),
        llm_server.state.downtime_chunk_flushed.notified(),
    )
    .await
    .expect("downtime chunk flush timeout");

    // (C) PTY バリアを解放してデーモン不在中に PTY_DURING_DOWNTIME を出力させる
    fs::write(&pty_go_barrier, "go").expect("write pty_go_barrier");
    let pty_done_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !pty_done_marker.exists() {
        assert!(
            tokio::time::Instant::now() < pty_done_deadline,
            "timed out waiting for PTY_DURING_DOWNTIME marker while daemon is stopped"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    // PTY リーダーがスクロールバックへ読み込む余白をわずかに確保
    tokio::time::sleep(Duration::from_millis(100)).await;

    // -------------------------------------------------------------------------
    // Step 5: Daemon #2 起動 & 自動再アタッチ直後の状態維持検証
    // -------------------------------------------------------------------------
    let daemon2 = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm_server.base_url(),
        vec![remote_origin.to_owned()],
    )
    .await;
    let mut daemon2_guard = DaemonShutdownGuard::new(&daemon2);
    let addr2 = daemon2.addr;
    let token2 = daemon2.token.clone();

    let sessions2: SessionListResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "session.list",
        Some(SessionListParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            project_id: None,
            include_completed: None,
        }),
    )
    .await;
    let sess_a2 = sessions2
        .sessions
        .iter()
        .find(|s| s.session_id == session_a.session_id)
        .expect("session A after restart");
    assert_eq!(
        sess_a2.status,
        SessionStatus::Running,
        "session A must stay Running after Daemon #2 reattach (last_error={:?})",
        sess_a2.last_error
    );
    let sess_b2 = sessions2
        .sessions
        .iter()
        .find(|s| s.session_id == stage1_session_id)
        .expect("workflow stage-1 session after restart");
    assert_eq!(
        sess_b2.status,
        SessionStatus::Running,
        "workflow stage-1 must stay Running after Daemon #2 reattach"
    );

    let att_list2: AttentionListResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "attention.list",
        Some(AttentionListParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            session_id: Some(stage1_session_id.clone()),
            status: Some(AttentionStatus::Pending),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        att_list2
            .items
            .iter()
            .any(|item| item.attention_id == stage1_attention_id),
        "stage-1 Pending AttentionItem must survive Daemon #2 restart"
    );

    let ptys2: PtyListResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "pty.list",
        Some(PtyListParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
        }),
    )
    .await;
    let pty2 = ptys2
        .ptys
        .iter()
        .find(|p| p.pty_id == pty_id)
        .expect("PTY C after restart");
    assert!(
        pty2.alive,
        "PTY C must remain alive after Daemon #2 restart"
    );

    // -------------------------------------------------------------------------
    // Step 6: 欠損ゼロ回収・FTS5・承認再開＆Stage 2 完走・PTY 継続・ResourceMonitor 再帰属
    // -------------------------------------------------------------------------

    // (D) Daemon #2 上で ResourceMonitor 重複ゼロ再帰属を検証（全ワーカー稼働中に確認）
    let snap2: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        addr2,
        &token2,
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None::<Value>,
    )
    .await;
    let _all_pids2 = assert_snapshot_zero_duplicates(&snap2);
    let group_a2 = snap2
        .sessions
        .iter()
        .find(|s| s.session_id == session_a.session_id)
        .expect("session A in snapshot #2");
    assert!(!group_a2.in_process_harness);
    assert!(!group_a2.processes.is_empty());
    let group_pty2 = snap2
        .ptys
        .iter()
        .find(|p| p.pty_id == pty_id)
        .expect("PTY in snapshot #2");
    assert!(!group_pty2.processes.is_empty());

    // (A) 最終バリア解放 → ターン完走 → 単調 seq_id 全 3 チャンク欠損重複ゼロ & FTS5 ヒット
    llm_server.state.release_final_chunk.notify_one();
    let a_done_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let sl: SessionListResult = rpc_ok(
            &client,
            addr2,
            &token2,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws_rec.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if sl
            .sessions
            .iter()
            .find(|s| s.session_id == session_a.session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < a_done_deadline,
            "timed out waiting for session A to finish turn on Daemon #2"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let evs_a: SessionEventsResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "session.events",
        Some(SessionEventsParams {
            session_id: session_a.session_id.clone(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(500),
        }),
    )
    .await;
    // seq_id の厳密単調増加検証
    for pair in evs_a.events.windows(2) {
        assert!(
            pair[0].seq_id < pair[1].seq_id,
            "seq_id must be strictly increasing: {} >= {}",
            pair[0].seq_id,
            pair[1].seq_id
        );
    }
    let deltas_a: Vec<&str> = evs_a
        .events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedAgentEvent::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    let combined_a = deltas_a.concat();
    assert_eq!(
        combined_a.matches("CHUNK_BEFORE_1").count(),
        1,
        "CHUNK_BEFORE_1 must appear exactly once: {combined_a}"
    );
    assert_eq!(
        combined_a.matches("CHUNK_DURING_DOWNTIME_2").count(),
        1,
        "CHUNK_DURING_DOWNTIME_2 must appear exactly once: {combined_a}"
    );
    assert_eq!(
        combined_a.matches("CHUNK_AFTER_3").count(),
        1,
        "CHUNK_AFTER_3 must appear exactly once: {combined_a}"
    );
    assert!(
        evs_a.events.iter().any(|e| matches!(
            e.event,
            NormalizedAgentEvent::TurnFinished {
                stop_reason: TurnStopReason::Completed,
                ..
            }
        )),
        "session A must have TurnFinished(Completed)"
    );

    // FTS5 検索で再起動前・不在中の両チャンクがヒットすること
    let search_before: SessionSearchResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "session.search",
        Some(SessionSearchParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            query: "CHUNK_BEFORE_1".to_owned(),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        search_before
            .hits
            .iter()
            .any(|h| h.session_id == session_a.session_id),
        "FTS5 search must find CHUNK_BEFORE_1"
    );
    let search_downtime: SessionSearchResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "session.search",
        Some(SessionSearchParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            query: "CHUNK_DURING_DOWNTIME_2".to_owned(),
            limit: Some(10),
        }),
    )
    .await;
    assert!(
        search_downtime
            .hits
            .iter()
            .any(|h| h.session_id == session_a.session_id),
        "FTS5 search must find CHUNK_DURING_DOWNTIME_2"
    );

    // (B) attention.resolve (Approve) → Stage 1 完走 → WorkflowCoordinator が Stage 2 を自動起動して Completed
    let _resolved: AttentionResolveResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "attention.resolve",
        Some(AttentionResolveParams {
            attention_id: stage1_attention_id,
            decision: AttentionDecision::Approve,
        }),
    )
    .await;

    let wf_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let final_wf = loop {
        let st: WorkflowStatusResult = rpc_ok(
            &client,
            addr2,
            &token2,
            "workflow.status",
            Some(WorkflowStatusParams {
                workflow_run_id: wf_run_id.clone(),
            }),
        )
        .await;
        if st.run.status == WorkflowRunStatus::Completed {
            break st.run;
        }
        assert!(
            st.run.status != WorkflowRunStatus::Failed
                && st.run.status != WorkflowRunStatus::Cancelled,
            "workflow unexpectedly failed/cancelled: {:?}",
            st.run
        );
        if tokio::time::Instant::now() >= wf_deadline {
            let stage2_session_id = st
                .run
                .stages
                .iter()
                .find(|s| s.stage_id == "stage-2")
                .and_then(|s| s.session_id.as_deref());
            let sl: SessionListResult = rpc_ok(
                &client,
                addr2,
                &token2,
                "session.list",
                Some(SessionListParams {
                    workspace_id: Some(ws_rec.workspace_id.clone()),
                    project_id: None,
                    include_completed: None,
                }),
            )
            .await;
            let stage2_session_state = stage2_session_id.and_then(|sid| {
                sl.sessions
                    .iter()
                    .find(|s| s.session_id == sid)
                    .map(|s| (&s.status, &s.last_error))
            });
            panic!(
                "timed out waiting for workflow to complete on Daemon #2; last state: {:?}; stage-2 session (status, last_error): {:?}",
                st.run, stage2_session_state
            );
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    };
    assert!(
        final_wf
            .stages
            .iter()
            .all(|s| s.status == WorkflowStageRunStatus::Completed),
        "all workflow stages must be Completed: {:?}",
        final_wf.stages
    );

    // (C) Daemon #2 の /ws/pty/{pty_id} 接続 → 初回スクロールバックに両出力 → 新規入力往復 → resize
    let mut pty_ws2 = connect_pty_ws(addr2, &token2, &pty_id).await;
    let first_frame = tokio::time::timeout(Duration::from_secs(5), pty_ws2.next())
        .await
        .expect("pty initial scrollback timeout")
        .expect("pty ws closed")
        .expect("pty ws frame");
    let scrollback_text = match first_frame {
        WsMessage::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        other => panic!("expected initial binary scrollback frame, got {other:?}"),
    };
    assert!(
        scrollback_text.contains("PTY_BEFORE_UPDATE"),
        "initial scrollback must contain PTY_BEFORE_UPDATE:\n{scrollback_text}"
    );
    assert!(
        scrollback_text.contains("PTY_DURING_DOWNTIME"),
        "initial scrollback must contain PTY_DURING_DOWNTIME:\n{scrollback_text}"
    );

    let mut pty_buf2 = scrollback_text;
    let after_pty_cmd = if cfg!(windows) {
        "echo PTY_AFTER_^REATTACH\r".to_owned()
    } else {
        "printf 'PTY_AFTER_%s\\n' 'REATTACH'\n".to_owned()
    };
    assert!(
        !after_pty_cmd.contains("PTY_AFTER_REATTACH"),
        "after_pty_cmd must not contain literal token"
    );
    pty_ws2
        .send(WsMessage::Binary(after_pty_cmd.as_bytes().to_vec().into()))
        .await
        .expect("write PTY_AFTER_REATTACH");
    wait_for_pty_output(
        &mut pty_ws2,
        &mut pty_buf2,
        "PTY_AFTER_REATTACH",
        Some(&after_pty_cmd),
        Duration::from_secs(10),
    )
    .await;

    let resized: PtyResizeResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "pty.resize",
        Some(PtyResizeParams {
            pty_id: pty_id.clone(),
            cols: 120,
            rows: 40,
        }),
    )
    .await;
    assert!(resized.resized);
    drop(pty_ws2);

    // Stage 2 ワーカーも含めて終了検証用に全ワーカー PID を再収集
    for entry in nexum_worker::scan_worker_dirs(&data_dir).expect("scan workers #2") {
        if let Some(meta) = entry.metadata
            && !recorded_worker_pids.contains(&meta.pid)
        {
            recorded_worker_pids.push(meta.pid);
        }
    }

    // -------------------------------------------------------------------------
    // Step 7: Daemon #2 へ system.shutdown { preserve_workers: false } → 全ワーカー消滅 & workers/ 空検証
    // -------------------------------------------------------------------------
    let shutdown2: SystemShutdownResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(false),
        }),
    )
    .await;
    assert!(shutdown2.shutting_down);

    tokio::time::timeout(Duration::from_secs(10), daemon2.wait())
        .await
        .expect("daemon2 wait timeout")
        .expect("daemon2 clean exit");
    daemon2_guard.disarm();

    // 全ワーカー PID が OS 上から消滅していることを検証（終了直後の OS クリーンアップ猶予付き）
    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let alive_pids: Vec<u32> = recorded_worker_pids
            .iter()
            .copied()
            .filter(|&pid| is_worker_pid_alive(pid))
            .collect();
        if alive_pids.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < exit_deadline,
            "worker PIDs still alive after preserve_workers=false shutdown: {alive_pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let workers_root = workers_root_dir(&data_dir);
    if workers_root.exists() {
        let remaining: Vec<_> = fs::read_dir(&workers_root)
            .expect("read workers root")
            .filter_map(Result::ok)
            .collect();
        assert!(
            remaining.is_empty(),
            "expected <data_dir>/workers/ to be empty, found: {remaining:?}"
        );
    }
}

// =============================================================================
// ブロッカー #2 回帰 E2E: TrackedPidsUpdated 発生後の preserve_workers 再起動・再アタッチ
// =============================================================================

struct TrackedPidsLlmState {
    calls: AtomicU64,
    shell_command: String,
}

async fn handle_tracked_pids_chat_completions(
    State(state): State<Arc<TrackedPidsLlmState>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gpt-4o-mini")
        .to_owned();
    let call_idx = state.calls.fetch_add(1, Ordering::AcqRel);
    let payload = if call_idx == 0 {
        let args = json!({
            "command": state.shell_command,
            "timeout_ms": 30_000
        })
        .to_string();
        sse_tool_call_response(&model, "call_tracked_shell", "shell_exec", &args)
    } else {
        format!(
            "{}{}",
            sse_content_frame(&model, "TRACKED_PIDS_TURN_COMPLETED"),
            sse_finish_frame(&model, "stop")
        )
    };
    build_sse_response(payload)
}

#[tokio::test]
async fn tracked_pids_updated発生セッションのpreserve_workers再起動再アタッチ回帰e2e() {
    let _serial_guard = E2E_SERIAL.lock().await;
    let temp = TempDir::new().expect("create temp dir");
    let data_dir = temp.path().join("data");
    let workspace_dir = temp.path().join("workspace");
    let barriers_dir = temp.path().join("barriers");
    fs::create_dir_all(&data_dir).expect("create data_dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace_dir");
    fs::create_dir_all(&barriers_dir).expect("create barriers_dir");

    let shell_go_barrier = barriers_dir.join("shell_go.flag");
    let shell_command = if cfg!(windows) {
        let script = format!(
            "while (-not (Test-Path '{}')) {{ Start-Sleep -Milliseconds 30 }}; Write-Output 'SHELL_CHILD_DONE'",
            shell_go_barrier.display()
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        format!("powershell -NoProfile -EncodedCommand {encoded}")
    } else {
        format!(
            "while [ ! -f '{}' ]; do sleep 0.05; done; echo SHELL_CHILD_DONE",
            shell_go_barrier.display()
        )
    };

    let llm_state = Arc::new(TrackedPidsLlmState {
        calls: AtomicU64::new(0),
        shell_command,
    });
    let llm_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(handle_tracked_pids_chat_completions),
        )
        .with_state(llm_state);
    let llm_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tracked pids llm server");
    let llm_addr = llm_listener.local_addr().expect("llm local_addr");
    let llm_handle = tokio::spawn(async move {
        let _ = axum::serve(llm_listener, llm_app).await;
    });
    let llm_base_url = format!("http://{llm_addr}/v1");

    let secret_store = Arc::new(InMemorySecretStore::new());
    secret_store
        .set_provider_key("openai", SecretString::new("sk-test-e2e-tracked-pids"))
        .expect("set dummy openai key");

    let client = Client::new();

    // Daemon #1 起動
    let daemon1 = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm_base_url.clone(),
        Vec::new(),
    )
    .await;
    let mut daemon1_guard = DaemonShutdownGuard::new(&daemon1);
    let addr1 = daemon1.addr;
    let token1 = daemon1.token.clone();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        addr1,
        &token1,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("TrackedPidsWS".to_owned()),
            root_path: workspace_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let harness_toml = r#"
name = "tracked-pids-e2e"
display_name = "Tracked PIDs Regression Harness"
description = "shell_exec auto-allow harness for TrackedPidsUpdated reattach test"

[prompt]
include_environment_facts = false

[models]
primary = { provider_id = "openai", model_id = "gpt-4o-mini" }

[tools]
builtin = ["shell_exec"]
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"
"#;

    let _saved: HarnessSaveResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws_rec.workspace_id.clone(),
            name: "tracked-pids-e2e".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        addr1,
        &token1,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("TrackedPids Session".to_owned()),
            worktree_path: None,
            working_dir: None,
            resume_external_id: None,
            fork_session: None,
            parent_session_id: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("tracked-pids-e2e".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    let _turn: SessionSendTurnResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "RUN_TRACKED_SHELL_SUBPROCESS".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    // shell_exec の実子プロセス PID が TrackedPidsUpdated で報告され ResourceMonitor へ帰属されるまで待機
    let pid_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let snap: SystemResourcesSnapshotResult = rpc_ok(
            &client,
            addr1,
            &token1,
            rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
            None::<Value>,
        )
        .await;
        let has_child = snap
            .sessions
            .iter()
            .find(|s| s.session_id == session.session_id)
            .is_some_and(|g| g.processes.len() >= 2);
        if has_child {
            break;
        }
        assert!(
            tokio::time::Instant::now() < pid_deadline,
            "timed out waiting for shell_exec child PID (TrackedPidsUpdated) in resource snapshot"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    let mut recorded_worker_pids: Vec<u32> = Vec::new();
    for entry in nexum_worker::scan_worker_dirs(&data_dir).expect("scan workers") {
        if let Some(meta) = entry.metadata {
            recorded_worker_pids.push(meta.pid);
        }
    }
    assert!(!recorded_worker_pids.is_empty());

    // preserve_workers: true で Daemon #1 を停止
    let shutdown1: SystemShutdownResult = rpc_ok(
        &client,
        addr1,
        &token1,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(true),
        }),
    )
    .await;
    assert!(shutdown1.shutting_down);

    tokio::time::timeout(Duration::from_secs(10), daemon1.wait())
        .await
        .expect("daemon1 wait timeout")
        .expect("daemon1 clean exit");
    daemon1_guard.disarm();

    // Daemon #2 起動: TrackedPidsUpdated 発生済みセッションがタイムアウトせず正常再アタッチすること
    let daemon2 = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm_base_url,
        Vec::new(),
    )
    .await;
    let mut daemon2_guard = DaemonShutdownGuard::new(&daemon2);
    let addr2 = daemon2.addr;
    let token2 = daemon2.token.clone();

    let sessions2: SessionListResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "session.list",
        Some(SessionListParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            project_id: None,
            include_completed: None,
        }),
    )
    .await;
    let sess2 = sessions2
        .sessions
        .iter()
        .find(|s| s.session_id == session.session_id)
        .expect("session after Daemon #2 reattach");
    assert_eq!(
        sess2.status,
        SessionStatus::Running,
        "session with TrackedPidsUpdated must stay Running after Daemon #2 reattach (last_error={:?})",
        sess2.last_error
    );

    // バリアを解放して shell_exec 完了 → ターン正常完走を検証
    fs::write(&shell_go_barrier, "go").expect("write shell_go_barrier");
    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let sl: SessionListResult = rpc_ok(
            &client,
            addr2,
            &token2,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws_rec.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if sl
            .sessions
            .iter()
            .find(|s| s.session_id == session.session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < done_deadline,
            "timed out waiting for TrackedPidsUpdated session to finish turn on Daemon #2"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    let evs: SessionEventsResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "session.events",
        Some(SessionEventsParams {
            session_id: session.session_id.clone(),
            after_seq_id: None,
            before_seq_id: None,
            tail_items: None,
            limit: Some(200),
        }),
    )
    .await;
    let has_final_text = evs.events.iter().any(|e| {
        matches!(
            &e.event,
            NormalizedAgentEvent::TextDelta { delta, .. }
                if delta.contains("TRACKED_PIDS_TURN_COMPLETED")
        )
    });
    assert!(
        has_final_text,
        "expected TRACKED_PIDS_TURN_COMPLETED in session events"
    );
    assert!(
        evs.events.iter().any(|e| matches!(
            e.event,
            NormalizedAgentEvent::TurnFinished {
                stop_reason: TurnStopReason::Completed,
                ..
            }
        )),
        "expected TurnFinished(Completed)"
    );

    // preserve_workers: false で完全停止・PID 消滅検証
    let shutdown2: SystemShutdownResult = rpc_ok(
        &client,
        addr2,
        &token2,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(false),
        }),
    )
    .await;
    assert!(shutdown2.shutting_down);

    tokio::time::timeout(Duration::from_secs(10), daemon2.wait())
        .await
        .expect("daemon2 wait timeout")
        .expect("daemon2 clean exit");
    daemon2_guard.disarm();

    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let alive_pids: Vec<u32> = recorded_worker_pids
            .iter()
            .copied()
            .filter(|&pid| is_worker_pid_alive(pid))
            .collect();
        if alive_pids.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < exit_deadline,
            "worker PIDs still alive after shutdown: {alive_pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let workers_root = workers_root_dir(&data_dir);
    if workers_root.exists() {
        let remaining: Vec<_> = fs::read_dir(&workers_root)
            .expect("read workers root")
            .filter_map(Result::ok)
            .collect();
        assert!(
            remaining.is_empty(),
            "expected <data_dir>/workers/ to be empty, found: {remaining:?}"
        );
    }

    llm_handle.abort();
}

/// Issue #276 回帰テスト:
/// デーモン稼働中に IPC クライアント接続のみ強制切断（異常切断模擬）された際、
/// (1) セッションが `Error` に遷移し、
/// (2) 旧 `worker_pid` が `LingeringUnacked` で残留せず終了して `worker_dir` が削除され、
/// (3) 続く `session.send_turn` で新ワーカーが競合なく応答を返すことを実証する。
#[tokio::test]
async fn 異常切断されたワーカーが残留せず回収され次ターンで競合なく復旧する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let workspace_dir = tmp.path().join("workspace");
    fs::create_dir_all(&data_dir).expect("create data_dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace_dir");

    let llm = BarrierLlmServer::start().await;
    let secret_store = Arc::new(InMemorySecretStore::new());
    secret_store
        .set_provider_key("openai", SecretString::new("sk-test-disconnect"))
        .expect("set mock openai api key");

    let daemon = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm.base_url(),
        Vec::new(),
    )
    .await;
    let mut daemon_guard = DaemonShutdownGuard::new(&daemon);
    let addr = daemon.addr;
    let token = daemon.token.clone();
    let client = Client::new();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        addr,
        &token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("Disconnect Recovery WS".to_owned()),
            root_path: workspace_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let harness_toml = r#"
name = "disconnect-e2e"
display_name = "Disconnect Recovery Harness"
description = "E2E disconnect recovery agent"

[prompt]
include_environment_facts = false

[models]
primary = { provider_id = "openai", model_id = "gpt-4o-mini" }

[tools]
builtin = []
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"
"#;
    let _saved: HarnessSaveResult = rpc_ok(
        &client,
        addr,
        &token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws_rec.workspace_id.clone(),
            name: "disconnect-e2e".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        addr,
        &token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("Disconnect Recovery Session".to_owned()),
            worktree_path: None,
            working_dir: None,
            resume_external_id: None,
            fork_session: None,
            parent_session_id: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("disconnect-e2e".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // 1. バリア付きストリーミングターンを開始し、CHUNK_BEFORE_1 受信まで待機
    let _turn1: SessionSendTurnResult = rpc_ok(
        &client,
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "WORKLOAD_A_STREAM_BARRIER".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let chunk1_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            addr,
            &token,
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
        if evs.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("CHUNK_BEFORE_1")
            )
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < chunk1_deadline,
            "timed out waiting for CHUNK_BEFORE_1"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. 現在のセッションワーカーディレクトリと PID を記録し、別クライアント接続→即 close で
    //    デーモン側 IPC 接続のみを強制切断（異常切断模擬）する。
    let discovered = nexum_worker::scan_worker_dirs(&data_dir)
        .expect("scan workers")
        .into_iter()
        .find(|d| {
            d.metadata
                .as_ref()
                .is_some_and(|m| m.owner.id == session.session_id)
        })
        .expect("session worker dir must exist");
    let old_worker_dir = discovered.worker_dir.clone();
    let old_worker_pid = discovered.metadata.expect("worker metadata").pid;
    assert!(
        is_worker_pid_alive(old_worker_pid),
        "old worker must be alive before forced disconnect"
    );

    let (hijack_client, _, _hijack_events) =
        nexum_worker::WorkerClient::attach_existing_worker(&old_worker_dir, 0, None)
            .await
            .expect("attach to force-disconnect daemon IPC");
    hijack_client.close();

    // 3. (1) セッションが Error へ遷移することを検証
    let error_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let sl: SessionListResult = rpc_ok(
            &client,
            addr,
            &token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws_rec.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if sl
            .sessions
            .iter()
            .find(|s| s.session_id == session.session_id)
            .is_some_and(|s| s.status == SessionStatus::Error)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < error_deadline,
            "timed out waiting for session to transition to Error after abnormal disconnect"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 4. (2) 旧 worker_pid が LingeringUnacked で残留せず終了し、worker_dir も削除されていることを検証
    let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if !is_worker_pid_alive(old_worker_pid) && !old_worker_dir.exists() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < reap_deadline,
            "old worker was not reaped after abnormal disconnect: alive={}, dir_exists={}",
            is_worker_pid_alive(old_worker_pid),
            old_worker_dir.exists()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 5. (3) 続く session.send_turn で新ワーカーが競合なく応答を返すことを検証
    let _turn2: SessionSendTurnResult = rpc_ok(
        &client,
        addr,
        &token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "WORKLOAD_RECOVERY_AFTER_DISCONNECT".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let recovery_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let sl: SessionListResult = rpc_ok(
            &client,
            addr,
            &token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws_rec.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if sl
            .sessions
            .iter()
            .find(|s| s.session_id == session.session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < recovery_deadline,
            "timed out waiting for recovery turn to complete"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let evs2: SessionEventsResult = rpc_ok(
        &client,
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
    assert!(
        evs2.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("RECOVERY_TURN_OK")
            )
        }),
        "expected RECOVERY_TURN_OK from newly spawned worker"
    );

    // クリーンシャットダウン
    let shutdown: SystemShutdownResult = rpc_ok(
        &client,
        addr,
        &token,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(false),
        }),
    )
    .await;
    assert!(shutdown.shutting_down);

    tokio::time::timeout(Duration::from_secs(10), daemon.wait())
        .await
        .expect("daemon wait timeout")
        .expect("daemon clean exit");
    daemon_guard.disarm();
}

#[tokio::test]
async fn r3_再アタッチ失敗の孤児ワーカーが起動フェーズ1で回収され未終了ターンがerror補完される() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let workspace_dir = tmp.path().join("workspace");
    fs::create_dir_all(&data_dir).expect("create data_dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace_dir");

    let llm = BarrierLlmServer::start().await;
    let secret_store = Arc::new(InMemorySecretStore::new());
    secret_store
        .set_provider_key("openai", SecretString::new("sk-test-r3-orphan"))
        .expect("set mock openai api key");

    let daemon1 = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm.base_url(),
        Vec::new(),
    )
    .await;
    let mut daemon1_guard = DaemonShutdownGuard::new(&daemon1);
    let client = Client::new();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        daemon1.addr,
        &daemon1.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("R3 Orphan WS".to_owned()),
            root_path: workspace_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let harness_toml = r#"
name = "r3-orphan-e2e"
display_name = "R3 Orphan Harness"
description = "E2E R3 orphan worker recovery"

[prompt]
include_environment_facts = false

[models]
primary = { provider_id = "openai", model_id = "gpt-4o-mini" }

[tools]
builtin = []
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"
"#;
    let _saved: HarnessSaveResult = rpc_ok(
        &client,
        daemon1.addr,
        &daemon1.token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws_rec.workspace_id.clone(),
            name: "r3-orphan-e2e".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        daemon1.addr,
        &daemon1.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("R3 Orphan Session".to_owned()),
            worktree_path: None,
            working_dir: None,
            resume_external_id: None,
            fork_session: None,
            parent_session_id: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("r3-orphan-e2e".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // 1. ストリーミングターンを開始し CHUNK_BEFORE_1 を受信
    let turn1: SessionSendTurnResult = rpc_ok(
        &client,
        daemon1.addr,
        &daemon1.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "WORKLOAD_A_STREAM_BARRIER".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let chunk_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            daemon1.addr,
            &daemon1.token,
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
        if evs.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("CHUNK_BEFORE_1")
            )
        }) {
            break;
        }
        assert!(tokio::time::Instant::now() < chunk_deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let discovered = nexum_worker::scan_worker_dirs(&data_dir)
        .expect("scan workers")
        .into_iter()
        .find(|d| {
            d.metadata
                .as_ref()
                .is_some_and(|m| m.owner.id == session.session_id)
        })
        .expect("worker dir exists");
    let orphan_dir = discovered.worker_dir.clone();
    let orphan_pid = discovered.metadata.expect("worker meta").pid;

    // 2. PreserveWorkers でデーモン 1 を停止（ワーカーは生存したまま）
    let shutdown: SystemShutdownResult = rpc_ok(
        &client,
        daemon1.addr,
        &daemon1.token,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(true),
        }),
    )
    .await;
    assert!(shutdown.shutting_down);
    tokio::time::timeout(Duration::from_secs(10), daemon1.wait())
        .await
        .expect("daemon1 wait")
        .expect("daemon1 exit");
    daemon1_guard.disarm();
    assert!(is_worker_pid_alive(orphan_pid));

    // 3. DB の active_worker_id を別 ID に書き換えて孤児ワーカー不整合を模擬
    {
        let storage = nexum_storage::SqliteStorage::open(&data_dir.join("state.db"))
            .await
            .expect("open state.db");
        storage
            .bind_session_worker(&session.session_id, Some("wrk_mismatch_owner"), 1_000)
            .await
            .expect("bind mismatch");
        storage.close().await;
    }

    // 4. デーモン 2 を起動: フェーズ①で孤児ワーカーを回収し、フェーズ②で未終了ターンを Error 補完する
    let daemon2 = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm.base_url(),
        Vec::new(),
    )
    .await;
    let mut daemon2_guard = DaemonShutdownGuard::new(&daemon2);

    assert!(
        !is_worker_pid_alive(orphan_pid) && !orphan_dir.exists(),
        "orphan worker must be reaped during startup phase 1"
    );

    let list_after: SessionListResult = rpc_ok(
        &client,
        daemon2.addr,
        &daemon2.token,
        "session.list",
        Some(SessionListParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            project_id: None,
            include_completed: None,
        }),
    )
    .await;
    let recovered = list_after
        .sessions
        .iter()
        .find(|s| s.session_id == session.session_id)
        .expect("session exists");
    assert_eq!(recovered.status, SessionStatus::Error);

    let evs_after: SessionEventsResult = rpc_ok(
        &client,
        daemon2.addr,
        &daemon2.token,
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
    assert!(
        evs_after.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: nexum_contracts::TurnStopReason::Error,
                } if *turn_id == turn1.turn_id
            )
        }),
        "unfinished turn must have synthesized TurnFinished(Error)"
    );

    let shutdown2: SystemShutdownResult = rpc_ok(
        &client,
        daemon2.addr,
        &daemon2.token,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(false),
        }),
    )
    .await;
    assert!(shutdown2.shutting_down);
    tokio::time::timeout(Duration::from_secs(10), daemon2.wait())
        .await
        .expect("daemon2 wait")
        .expect("daemon2 exit");
    daemon2_guard.disarm();
}

#[tokio::test]
async fn r1_persist_failed切断後もデーモン再起動なしで自動再接続リプレイ復旧し復旧前はconflictを維持する()
 {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let workspace_dir = tmp.path().join("workspace");
    fs::create_dir_all(&data_dir).expect("create data_dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace_dir");

    let llm = BarrierLlmServer::start().await;
    let secret_store = Arc::new(InMemorySecretStore::new());
    secret_store
        .set_provider_key("openai", SecretString::new("sk-test-r1-persist-recovery"))
        .expect("set mock openai api key");

    let daemon = start_detached_daemon(
        data_dir.clone(),
        Arc::clone(&secret_store),
        llm.base_url(),
        Vec::new(),
    )
    .await;
    let mut daemon_guard = DaemonShutdownGuard::new(&daemon);
    let client = Client::new();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(WorkspaceCreateParams {
            name: Some("R1 Persist Recovery WS".to_owned()),
            root_path: workspace_dir.to_string_lossy().into_owned(),
            is_scratch: None,
        }),
    )
    .await;

    let harness_toml = r#"
name = "r1-persist-e2e"
display_name = "R1 Persist Recovery Harness"
description = "E2E R1 persist_failed automatic reconnect recovery"

[prompt]
include_environment_facts = false

[models]
primary = { provider_id = "openai", model_id = "gpt-4o-mini" }

[tools]
builtin = []
mcp_allow = []
mcp_deny = []

[policy]
default_decision = "allow"
"#;
    let _saved: HarnessSaveResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "harness.save",
        Some(HarnessSaveParams {
            workspace_id: ws_rec.workspace_id.clone(),
            name: "r1-persist-e2e".to_owned(),
            source: HarnessSaveSource::RawToml {
                raw_toml: harness_toml.to_owned(),
            },
            validate_only: false,
        }),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.create",
        Some(SessionCreateParams {
            workspace_id: Some(ws_rec.workspace_id.clone()),
            driver_id: "nexum-harness".to_owned(),
            title: Some("R1 Persist Recovery Session".to_owned()),
            worktree_path: None,
            working_dir: None,
            resume_external_id: None,
            fork_session: None,
            parent_session_id: None,
            model_override: None,
            reasoning_effort: None,
            project_id: None,
            harness_name: Some("r1-persist-e2e".to_owned()),
            harness_role: None,
            workflow_run_id: None,
            workflow_stage_id: None,
            permission_mode: None,
        }),
    )
    .await;

    // 1. ストリーミングターンを開始し CHUNK_BEFORE_1 受信まで待機
    let turn1: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "session.send_turn",
        Some(SessionSendTurnParams {
            session_id: session.session_id.clone(),
            prompt: "WORKLOAD_A_STREAM_BARRIER".to_owned(),
            attachments: None,
            reasoning_effort: None,
        }),
    )
    .await;

    let chunk_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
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
        if evs.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TextDelta { delta, .. } if delta.contains("CHUNK_BEFORE_1")
            )
        }) {
            break;
        }
        assert!(tokio::time::Instant::now() < chunk_deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. DB の active_worker_id を一時的に別 ID に書き換えて永続化失敗（persist_failed）を誘発する
    let original_worker_id = {
        let storage = nexum_storage::SqliteStorage::open(&data_dir.join("state.db"))
            .await
            .expect("open state.db");
        let (wid, _, _) = storage
            .get_session_worker_cursor(&session.session_id)
            .await
            .expect("get cursor")
            .expect("session cursor exists");
        let wid = wid.expect("worker_id must be bound");
        storage
            .bind_session_worker(&session.session_id, Some("wrk_temp_fault"), 1_000)
            .await
            .expect("inject persist fault");
        storage.close().await;
        wid
    };

    // バリアを解放して残りのチャンクと TurnFinished をワーカーから送出させる
    let flushed = llm.state.downtime_chunk_flushed.notified();
    llm.state.release_downtime_chunk.notify_one();
    flushed.await;
    llm.state.release_final_chunk.notify_one();
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 3. DB 障害継続中は新規 send_turn が Conflict で拒否され続けること
    let (_status, conflict_resp) = rpc_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(
            serde_json::to_value(SessionSendTurnParams {
                session_id: session.session_id.clone(),
                prompt: "must conflict while persist recovery pending".to_owned(),
                attachments: None,
                reasoning_effort: None,
            })
            .expect("serialize send_turn params"),
        ),
    )
    .await;
    assert_eq!(
        conflict_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::Conflict),
        "send_turn must be rejected with Conflict until persist_failed recovery succeeds"
    );

    // 4. DB の active_worker_id を元のワーカー ID へ戻す -> デーモン再起動なしで自動再接続＋未 ACK リプレイ復旧
    {
        let storage = nexum_storage::SqliteStorage::open(&data_dir.join("state.db"))
            .await
            .expect("open state.db");
        storage
            .bind_session_worker(&session.session_id, Some(&original_worker_id), 2_000)
            .await
            .expect("restore worker_id");
        storage.close().await;
    }

    let recover_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let sl: SessionListResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            "session.list",
            Some(SessionListParams {
                workspace_id: Some(ws_rec.workspace_id.clone()),
                project_id: None,
                include_completed: None,
            }),
        )
        .await;
        if sl
            .sessions
            .iter()
            .find(|s| s.session_id == session.session_id)
            .is_some_and(|s| s.status == SessionStatus::Idle)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < recover_deadline,
            "session did not auto-recover to Idle after persist_failed reconnect"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let evs_after: SessionEventsResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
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
    assert!(
        evs_after.events.iter().any(|e| {
            matches!(
                &e.event,
                NormalizedAgentEvent::TurnFinished {
                    turn_id,
                    stop_reason: nexum_contracts::TurnStopReason::Completed,
                } if *turn_id == turn1.turn_id
            )
        }),
        "replayed TurnFinished(Completed) must be persisted after auto-reconnect"
    );

    let shutdown: SystemShutdownResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "system.shutdown",
        Some(SystemShutdownParams {
            preserve_workers: Some(false),
        }),
    )
    .await;
    assert!(shutdown.shutting_down);
    tokio::time::timeout(Duration::from_secs(10), daemon.wait())
        .await
        .expect("daemon wait")
        .expect("daemon exit");
    daemon_guard.disarm();
}
