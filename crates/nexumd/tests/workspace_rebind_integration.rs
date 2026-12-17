#![forbid(unsafe_code)]
//! v1.6 外部削除ワークスペースの再割り当て（`workspace.rebind`）と
//! 消失ワークツリー解除（`session.update` の `clear_worktree_path`）の結合テスト。

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use nexum_contracts::{
    ErrorCode, ExecutionTarget, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse,
    NormalizedAgentEvent, PairingRedeemResponse, PtyInfo, RemotePairingStartResult,
    SessionEventsResult, SessionListResult, SessionStatus, SessionSummary,
    WebAuthnRegisterFinishResponse, WebAuthnRegisterStartResponse, WorkspaceListResult,
    WorkspaceRecord, WorkspaceReorderResult, rpc_methods,
};
use nexum_core::driver::AgentDriver;
use nexum_core::secrets::{InMemorySecretStore, SecretStore};
use nexum_core::security::validate_workspace_root;
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use p256::SecretKey;
use p256::ecdsa::SigningKey;
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const RP_ID: &str = "nexum-rebind.example.test";

async fn start_test_daemon(data_dir: PathBuf, rp_origin: &str) -> RunningDaemon {
    let drivers: Vec<Arc<dyn AgentDriver>> = vec![
        Arc::new(MockDriver::with_config(MockDriverConfig {
            driver_id: "mock-rebind".to_owned(),
            chunks: 1,
            chunk_delay: Duration::from_millis(5),
            emit_thought: false,
            ..MockDriverConfig::default()
        })),
        Arc::new(MockDriver::with_config(MockDriverConfig {
            driver_id: "mock-hold".to_owned(),
            chunks: 1,
            chunk_delay: Duration::from_millis(5),
            emit_thought: false,
            require_approval: true,
            ..MockDriverConfig::default()
        })),
    ];
    let options = DaemonOptions {
        secret_store: Some(Arc::new(InMemorySecretStore::new()) as Arc<dyn SecretStore>),
        allowed_remote_origins: vec![rp_origin.to_owned()],
        ..DaemonOptions::default()
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    };
    start_daemon_with_options(config, drivers, options)
        .await
        .expect("start test daemon")
}

async fn rpc_raw(
    client: &Client,
    addr: SocketAddr,
    bearer_token: Option<&str>,
    extra_headers: &[(&str, &str)],
    method: &str,
    params: Value,
) -> JsonRpcResponse {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params: Some(params),
    };
    let mut builder = client.post(format!("http://{addr}/api/rpc")).json(&req);
    if let Some(tok) = bearer_token {
        builder = builder.bearer_auth(tok);
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let resp = builder.send().await.expect("send rpc request");
    assert_eq!(resp.status(), StatusCode::OK, "unexpected HTTP status");
    resp.json().await.expect("parse rpc response")
}

async fn rpc_ok<T: DeserializeOwned>(
    client: &Client,
    daemon: &RunningDaemon,
    method: &str,
    params: Value,
) -> T {
    let resp = rpc_raw(
        client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        method,
        params,
    )
    .await;
    assert!(
        resp.error.is_none(),
        "unexpected RPC error for {method}: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("missing rpc result")).expect("decode rpc result")
}

async fn rpc_err(
    client: &Client,
    daemon: &RunningDaemon,
    method: &str,
    params: Value,
) -> ErrorCode {
    rpc_raw(
        client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        method,
        params,
    )
    .await
    .error
    .unwrap_or_else(|| panic!("expected RPC error for {method}"))
    .code
}

async fn list_workspaces(client: &Client, daemon: &RunningDaemon) -> Vec<WorkspaceRecord> {
    let list: WorkspaceListResult = rpc_ok(client, daemon, "workspace.list", json!({})).await;
    list.workspaces
}

async fn find_session(client: &Client, daemon: &RunningDaemon, session_id: &str) -> SessionSummary {
    let list: SessionListResult = rpc_ok(
        client,
        daemon,
        "session.list",
        json!({ "include_completed": true }),
    )
    .await;
    list.sessions
        .into_iter()
        .find(|s| s.session_id == session_id)
        .expect("session present")
}

async fn wait_session_status(
    client: &Client,
    daemon: &RunningDaemon,
    session_id: &str,
    status: SessionStatus,
) {
    for _ in 0..120 {
        let s = find_session(client, daemon, session_id).await;
        if s.status == status && (status != SessionStatus::Idle || s.last_output_at_ms.is_some()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("session {session_id} did not reach {status:?} in time");
}

async fn session_event_count(client: &Client, daemon: &RunningDaemon, session_id: &str) -> usize {
    let events: SessionEventsResult = rpc_ok(
        client,
        daemon,
        "session.events",
        json!({ "session_id": session_id }),
    )
    .await;
    events.events.len()
}

async fn insert_worktree_session(
    data_dir: &Path,
    session_id: &str,
    workspace_id: &str,
    worktree: &Path,
) {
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
    let worktree_str = worktree.to_string_lossy().into_owned();
    let target_json = serde_json::to_string(&ExecutionTarget::Local {
        working_dir: worktree_str.clone(),
    })
    .expect("serialize target");
    sqlx::query(
        "INSERT INTO sessions \
         (session_id, workspace_id, driver_id, title, status, target_json, worktree_path, \
          created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'mock-rebind', 'Worktree Session', 'idle', ?3, ?4, 1000, 1000)",
    )
    .bind(session_id)
    .bind(workspace_id)
    .bind(target_json)
    .bind(worktree_str)
    .execute(&pool)
    .await
    .expect("insert worktree session");
    pool.close().await;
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

fn build_registration_credential(challenge: &str, rp_origin: &str) -> Value {
    let mut scalar = [0u8; 32];
    getrandom::fill(&mut scalar).expect("csprng scalar");
    let signing_key = SigningKey::from(&SecretKey::from_slice(&scalar).expect("p256 scalar"));
    let mut credential_id = vec![0u8; 24];
    getrandom::fill(&mut credential_id).expect("csprng cred id");

    let client_data = json!({
        "type": "webauthn.create",
        "challenge": challenge,
        "origin": rp_origin,
        "crossOrigin": false,
    });
    let client_data_bytes = serde_json::to_vec(&client_data).expect("serialize clientData");

    let point = signing_key.verifying_key().to_sec1_point(false);
    let sec1 = point.as_bytes();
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
        (
            CborValue::Integer((-2).into()),
            CborValue::Bytes(sec1[1..33].to_vec()),
        ),
        (
            CborValue::Integer((-3).into()),
            CborValue::Bytes(sec1[33..65].to_vec()),
        ),
    ]);
    let mut cose_bytes = Vec::new();
    ciborium::into_writer(&cose_key, &mut cose_bytes).expect("encode cose");

    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&Sha256::digest(RP_ID.as_bytes()));
    auth_data.push(0x01 | 0x04 | 0x40);
    auth_data.extend_from_slice(&0u32.to_be_bytes());
    auth_data.extend_from_slice(&[0u8; 16]);
    auth_data.extend_from_slice(&(credential_id.len() as u16).to_be_bytes());
    auth_data.extend_from_slice(&credential_id);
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

    let id_b64 = URL_SAFE_NO_PAD.encode(&credential_id);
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

async fn pair_remote_cookie(client: &Client, daemon: &RunningDaemon, rp_origin: &str) -> String {
    let addr = daemon.addr;
    let pairing: RemotePairingStartResult = rpc_ok(
        client,
        daemon,
        "remote_access.pairing.start",
        json!({ "rp_origin": rp_origin, "device_label_hint": "RebindPhone" }),
    )
    .await;
    let raw_token = pairing
        .pairing_url
        .split("#pair=")
        .nth(1)
        .expect("pair token in fragment");

    let post = |path: &str, body: Value| {
        client
            .post(format!("http://{addr}{path}"))
            .header("x-forwarded-proto", "https")
            .header("x-forwarded-host", RP_ID)
            .header("origin", rp_origin)
            .json(&body)
            .send()
    };

    let redeem_resp = post("/api/auth/pairing/redeem", json!({ "token": raw_token }))
        .await
        .expect("redeem pairing");
    assert_eq!(redeem_resp.status(), StatusCode::OK);
    let redeemed: PairingRedeemResponse = redeem_resp.json().await.expect("parse redeem");

    let reg_start_resp = post(
        "/api/auth/webauthn/register/start",
        json!({
            "registration_ticket": redeemed.registration_ticket,
            "device_name": "RebindPhone",
        }),
    )
    .await
    .expect("register start");
    assert_eq!(reg_start_resp.status(), StatusCode::OK);
    let reg_start: WebAuthnRegisterStartResponse =
        reg_start_resp.json().await.expect("parse reg start");
    let challenge = reg_start.public_key["challenge"]
        .as_str()
        .expect("challenge in public_key");

    let reg_finish_resp = post(
        "/api/auth/webauthn/register/finish",
        json!({
            "challenge_id": reg_start.challenge_id,
            "device_name": "RebindPhone",
            "credential": build_registration_credential(challenge, rp_origin),
        }),
    )
    .await
    .expect("register finish");
    assert_eq!(reg_finish_resp.status(), StatusCode::OK);
    let cookie = extract_cookie_pair(&reg_finish_resp);
    let finished: WebAuthnRegisterFinishResponse =
        reg_finish_resp.json().await.expect("parse reg finish");
    assert!(finished.authenticated);
    cookie
}

#[tokio::test]
async fn 外部削除されたワークスペースを検出し履歴を保持したまま再割り当てできる() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let old_root = tmp.path().join("old-repo");
    let new_root = tmp.path().join("moved-repo");
    fs::create_dir_all(&old_root).expect("create old root");
    fs::create_dir_all(&new_root).expect("create new root");
    let rp_origin = format!("https://{RP_ID}");
    let daemon = start_test_daemon(data_dir.clone(), &rp_origin).await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": old_root.to_string_lossy() }),
    )
    .await;
    assert_eq!(ws.root_missing, None);

    let session: SessionSummary = rpc_ok(
        &client,
        &daemon,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "mock-rebind",
            "title": "Rebind Session",
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &daemon,
        "session.send_turn",
        json!({ "session_id": session.session_id, "prompt": "hello" }),
    )
    .await;
    wait_session_status(&client, &daemon, &session.session_id, SessionStatus::Idle).await;
    let events_before = session_event_count(&client, &daemon, &session.session_id).await;
    assert!(events_before > 0);

    // 1. 外部でディレクトリを削除すると workspace.list が消失を報告する（Scratch は対象外）
    fs::remove_dir_all(&old_root).expect("remove old root");
    let listed = list_workspaces(&client, &daemon).await;
    let missing = listed
        .iter()
        .find(|w| w.workspace_id == ws.workspace_id)
        .expect("workspace listed");
    assert_eq!(missing.root_missing, Some(true));
    assert!(
        listed
            .iter()
            .filter(|w| w.is_scratch_workspace())
            .all(|w| w.root_missing.is_none())
    );

    // 2. リモート Passkey 呼び出しは PermissionDenied
    let cookie = pair_remote_cookie(&client, &daemon, &rp_origin).await;
    let remote = rpc_raw(
        &client,
        daemon.addr,
        None,
        &[
            ("cookie", cookie.as_str()),
            ("origin", rp_origin.as_str()),
            ("sec-fetch-site", "same-origin"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", RP_ID),
        ],
        rpc_methods::WORKSPACE_REBIND,
        json!({
            "workspace_id": ws.workspace_id,
            "new_root_path": new_root.to_string_lossy(),
        }),
    )
    .await;
    assert_eq!(
        remote.error.expect("remote must be denied").code,
        ErrorCode::PermissionDenied
    );

    // 3. Scratch ワークスペースと存在しないパスは拒否
    let scratch: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": "", "is_scratch": true }),
    )
    .await;
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            rpc_methods::WORKSPACE_REBIND,
            json!({
                "workspace_id": scratch.workspace_id,
                "new_root_path": new_root.to_string_lossy(),
            }),
        )
        .await,
        ErrorCode::InvalidParams
    );
    let bad_path_code = rpc_err(
        &client,
        &daemon,
        rpc_methods::WORKSPACE_REBIND,
        json!({
            "workspace_id": ws.workspace_id,
            "new_root_path": tmp.path().join("no-such-dir").to_string_lossy(),
        }),
    )
    .await;
    assert_eq!(bad_path_code, ErrorCode::NotFound);
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            rpc_methods::WORKSPACE_REBIND,
            json!({ "workspace_id": "ws_unknown", "new_root_path": new_root.to_string_lossy() }),
        )
        .await,
        ErrorCode::NotFound
    );

    // 4. アイドル時は再割り当てに成功し、セッション作業ディレクトリと履歴を保持する
    let rebound: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        rpc_methods::WORKSPACE_REBIND,
        json!({
            "workspace_id": ws.workspace_id,
            "new_root_path": new_root.to_string_lossy(),
            "update_name": true,
        }),
    )
    .await;
    let canonical_new = validate_workspace_root(&new_root)
        .expect("canonical new root")
        .to_string_lossy()
        .into_owned();
    assert_eq!(rebound.root_path, canonical_new);
    assert_eq!(rebound.name, "moved-repo");
    assert!(!rebound.is_git_repo);
    assert_ne!(rebound.root_missing, Some(true));
    let relisted = list_workspaces(&client, &daemon).await;
    let relisted_ws = relisted
        .iter()
        .find(|w| w.workspace_id == ws.workspace_id)
        .expect("workspace listed");
    assert_eq!(relisted_ws.root_missing, None);
    assert_eq!(relisted_ws.root_path, canonical_new);

    let rebased = find_session(&client, &daemon, &session.session_id).await;
    assert_eq!(
        rebased.target,
        ExecutionTarget::Local {
            working_dir: canonical_new.clone(),
        }
    );
    assert_eq!(
        session_event_count(&client, &daemon, &session.session_id).await,
        events_before
    );

    // 再割り当て後も同じセッションでターンを継続できる
    let _: Value = rpc_ok(
        &client,
        &daemon,
        "session.send_turn",
        json!({ "session_id": session.session_id, "prompt": "after rebind" }),
    )
    .await;
    wait_session_status(&client, &daemon, &session.session_id, SessionStatus::Idle).await;
    assert!(session_event_count(&client, &daemon, &session.session_id).await > events_before);

    // 5. 実行中セッションがあると Conflict
    let held: SessionSummary = rpc_ok(
        &client,
        &daemon,
        "session.create",
        json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "mock-hold",
            "title": "Held Session",
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        &daemon,
        "session.send_turn",
        json!({ "session_id": held.session_id, "prompt": "hold" }),
    )
    .await;
    wait_session_status(&client, &daemon, &held.session_id, SessionStatus::Running).await;
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            rpc_methods::WORKSPACE_REBIND,
            json!({
                "workspace_id": ws.workspace_id,
                "new_root_path": new_root.to_string_lossy(),
            }),
        )
        .await,
        ErrorCode::Conflict
    );
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            "session.update",
            json!({
                "session_id": held.session_id,
                "update_project": false,
                "update_model": false,
                "update_reasoning_effort": false,
                "clear_worktree_path": true,
            }),
        )
        .await,
        ErrorCode::Conflict
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn clear_worktree_pathはセッションをワークスペースルートへ戻す() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).expect("create root");
    let daemon = start_test_daemon(data_dir.clone(), &format!("https://{RP_ID}")).await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": root.to_string_lossy() }),
    )
    .await;
    insert_worktree_session(
        &data_dir,
        "ses_wt_gone",
        &ws.workspace_id,
        &tmp.path().join("deleted-worktree"),
    )
    .await;

    let cleared: SessionSummary = rpc_ok(
        &client,
        &daemon,
        "session.update",
        json!({
            "session_id": "ses_wt_gone",
            "update_project": false,
            "update_model": false,
            "update_reasoning_effort": false,
            "clear_worktree_path": true,
        }),
    )
    .await;
    assert_eq!(cleared.worktree_path, None);
    assert_eq!(
        cleared.target,
        ExecutionTarget::Local {
            working_dir: ws.root_path.clone(),
        }
    );
    assert_eq!(cleared.title, "Worktree Session");

    // ワークスペースルート自体が消失している場合は NotFound
    insert_worktree_session(
        &data_dir,
        "ses_wt_gone_2",
        &ws.workspace_id,
        &tmp.path().join("deleted-worktree-2"),
    )
    .await;
    fs::remove_dir_all(&root).expect("remove root");
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            "session.update",
            json!({
                "session_id": "ses_wt_gone_2",
                "update_project": false,
                "update_model": false,
                "update_reasoning_effort": false,
                "clear_worktree_path": true,
            }),
        )
        .await,
        ErrorCode::NotFound
    );
    assert!(
        find_session(&client, &daemon, "ses_wt_gone_2")
            .await
            .worktree_path
            .is_some()
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

async fn external_bound_count(client: &Client, daemon: &RunningDaemon, session_id: &str) -> usize {
    let events: SessionEventsResult = rpc_ok(
        client,
        daemon,
        "session.events",
        json!({ "session_id": session_id }),
    )
    .await;
    events
        .events
        .iter()
        .filter(|e| matches!(e.event, NormalizedAgentEvent::ExternalSessionBound { .. }))
        .count()
}

fn clear_worktree_params(session_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "update_project": false,
        "update_model": false,
        "update_reasoning_effort": false,
        "clear_worktree_path": true,
    })
}

#[tokio::test]
async fn clear_worktree_pathはアイドルなライブワーカーを破棄し次ターンをルートで再起動する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let root = tmp.path().join("repo");
    let worktree = root.join("wt-live");
    fs::create_dir_all(&worktree).expect("create worktree");
    let daemon = start_test_daemon(data_dir.clone(), &format!("https://{RP_ID}")).await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": root.to_string_lossy() }),
    )
    .await;
    insert_worktree_session(&data_dir, "ses_live", &ws.workspace_id, &worktree).await;

    let _: Value = rpc_ok(
        &client,
        &daemon,
        "session.send_turn",
        json!({ "session_id": "ses_live", "prompt": "first" }),
    )
    .await;
    wait_session_status(&client, &daemon, "ses_live", SessionStatus::Idle).await;
    assert_eq!(external_bound_count(&client, &daemon, "ses_live").await, 1);

    fs::remove_dir_all(&worktree).expect("remove worktree");
    let cleared: SessionSummary = rpc_ok(
        &client,
        &daemon,
        "session.update",
        clear_worktree_params("ses_live"),
    )
    .await;
    assert_eq!(cleared.worktree_path, None);
    assert_eq!(
        cleared.target,
        ExecutionTarget::Local {
            working_dir: ws.root_path.clone(),
        }
    );

    // 旧ワーカーを再利用せず、新しい実行先でドライバーセッションを起動し直す
    let _: Value = rpc_ok(
        &client,
        &daemon,
        "session.send_turn",
        json!({ "session_id": "ses_live", "prompt": "second" }),
    )
    .await;
    let mut restarted = false;
    for _ in 0..120 {
        if external_bound_count(&client, &daemon, "ses_live").await == 2
            && find_session(&client, &daemon, "ses_live").await.status == SessionStatus::Idle
        {
            restarted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        restarted,
        "live worker was not respawned after clearing worktree"
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn clear_worktree_pathは他項目の検証失敗時に何も変更せずscratchを拒否する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).expect("create root");
    let daemon = start_test_daemon(data_dir.clone(), &format!("https://{RP_ID}")).await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": root.to_string_lossy() }),
    )
    .await;
    let gone = tmp.path().join("gone-worktree");
    insert_worktree_session(&data_dir, "ses_atomic", &ws.workspace_id, &gone).await;
    let before = find_session(&client, &daemon, "ses_atomic").await;

    let mut bad_title = clear_worktree_params("ses_atomic");
    bad_title["title"] = json!("   ");
    assert_eq!(
        rpc_err(&client, &daemon, "session.update", bad_title).await,
        ErrorCode::InvalidParams
    );
    let mut bad_project = clear_worktree_params("ses_atomic");
    bad_project["update_project"] = json!(true);
    bad_project["project_id"] = json!("prj_unknown");
    assert_eq!(
        rpc_err(&client, &daemon, "session.update", bad_project).await,
        ErrorCode::NotFound
    );
    let after = find_session(&client, &daemon, "ses_atomic").await;
    assert_eq!(after.worktree_path, before.worktree_path);
    assert_eq!(after.target, before.target);
    assert_eq!(after.updated_at_ms, before.updated_at_ms);

    let scratch: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": "", "is_scratch": true }),
    )
    .await;
    insert_worktree_session(&data_dir, "ses_scratch", &scratch.workspace_id, &gone).await;
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            "session.update",
            clear_worktree_params("ses_scratch"),
        )
        .await,
        ErrorCode::InvalidParams
    );
    assert!(
        find_session(&client, &daemon, "ses_scratch")
            .await
            .worktree_path
            .is_some()
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn 稼働中ptyがあるとworkspace_rebindはconflictになる() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let root = tmp.path().join("repo");
    let new_root = tmp.path().join("moved");
    fs::create_dir_all(&root).expect("create root");
    fs::create_dir_all(&new_root).expect("create new root");
    let daemon = start_test_daemon(data_dir, &format!("https://{RP_ID}")).await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": root.to_string_lossy() }),
    )
    .await;
    let shell = if cfg!(windows) { "cmd" } else { "sh" };
    let pty: PtyInfo = rpc_ok(
        &client,
        &daemon,
        "pty.create",
        json!({ "workspace_id": ws.workspace_id, "cols": 80, "rows": 24, "shell": shell }),
    )
    .await;

    let rebind = json!({
        "workspace_id": ws.workspace_id,
        "new_root_path": new_root.to_string_lossy(),
    });
    assert_eq!(
        rpc_err(
            &client,
            &daemon,
            rpc_methods::WORKSPACE_REBIND,
            rebind.clone()
        )
        .await,
        ErrorCode::Conflict
    );
    let unchanged = list_workspaces(&client, &daemon)
        .await
        .into_iter()
        .find(|w| w.workspace_id == ws.workspace_id)
        .expect("workspace listed");
    assert_eq!(unchanged.root_path, ws.root_path);

    let _: Value = rpc_ok(
        &client,
        &daemon,
        "pty.kill",
        json!({ "pty_id": pty.pty_id }),
    )
    .await;

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn 消失ワークスペースの更新と並べ替えはroot_missingを保持する() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let gone_root = tmp.path().join("gone");
    let live_root = tmp.path().join("live");
    fs::create_dir_all(&gone_root).expect("create gone root");
    fs::create_dir_all(&live_root).expect("create live root");
    let daemon = start_test_daemon(data_dir, &format!("https://{RP_ID}")).await;
    let client = Client::new();

    let gone: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": gone_root.to_string_lossy() }),
    )
    .await;
    let live: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        "workspace.create",
        json!({ "root_path": live_root.to_string_lossy() }),
    )
    .await;
    fs::remove_dir_all(&gone_root).expect("remove gone root");

    let collapsed: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        rpc_methods::WORKSPACE_UPDATE,
        json!({ "workspace_id": gone.workspace_id, "is_collapsed": true }),
    )
    .await;
    assert!(collapsed.is_collapsed);
    assert_eq!(collapsed.root_missing, Some(true));

    let renamed: WorkspaceRecord = rpc_ok(
        &client,
        &daemon,
        rpc_methods::WORKSPACE_UPDATE,
        json!({ "workspace_id": live.workspace_id, "name": "renamed" }),
    )
    .await;
    assert_eq!(renamed.root_missing, None);

    let reordered: WorkspaceReorderResult = rpc_ok(
        &client,
        &daemon,
        rpc_methods::WORKSPACE_REORDER,
        json!({ "workspace_ids": [live.workspace_id, gone.workspace_id] }),
    )
    .await;
    let root_missing_of = |id: &str| {
        reordered
            .workspaces
            .iter()
            .find(|w| w.workspace_id == id)
            .expect("workspace reordered")
            .root_missing
    };
    assert_eq!(root_missing_of(&gone.workspace_id), Some(true));
    assert_eq!(root_missing_of(&live.workspace_id), None);

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}
