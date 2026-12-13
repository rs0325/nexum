#![forbid(unsafe_code)]
//! Issue #83 E2E テスト: エージェント・PTY 子孫プロセス追跡、オンデマンド・リソースモニター、
//! コマンドライン秘密マスク、5 段階安全停止ゲート、二層認証境界（Loopback / Remote Passkey）。

use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use nexum_contracts::{
    ErrorCode, JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, PairingRedeemResponse, PtyInfo,
    RemotePairingStartResult, SessionSummary, SystemProcessTerminateResult,
    SystemResourcesSnapshotResult, WebAuthnRegisterFinishResponse, WebAuthnRegisterStartResponse,
    WorkspaceRecord, rpc_methods,
};
use nexum_core::driver::AgentDriver;
use nexum_core::secrets::{InMemorySecretStore, SecretStore};
use nexum_drivers::mock::{MockDriver, MockDriverConfig};
use nexumd::resources::{ResourceMonitor, sanitize_process_command_line};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use p256::SecretKey;
use p256::ecdsa::SigningKey;
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

// =========================================================================
// 共通テストヘルパー（InMemorySecretStore 注入・RPC 呼び出し・実プロセス管理）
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

/// テスト終了時に確実に子プロセスを回収する RAII ガード。
struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn spawn_two_level_tree() -> Self {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
            c
        } else {
            let mut c = Command::new("sh");
            // バックグラウンド子プロセスを起動して待機することで確実に 2 階層（親シェル -> 子 sleep）を形成し、
            // 終了シグナル受信時にも子プロセスをクリーンに回収する。
            c.args([
                "-c",
                "sleep 30 & child=$!; trap 'kill $child 2>/dev/null; exit 0' TERM INT; wait $child",
            ]);
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().expect("spawn two-level test child tree");
        Self { child }
    }

    fn spawn_single_sleeper() -> Self {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().expect("spawn single sleeper child");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        let pid = self.child.id();
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            for _ in 0..20 {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
            "device_label_hint": "ResourceMonitorPhone",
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
            "device_name": "ResourceMonitorPhone",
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
            "device_name": "ResourceMonitorPhone",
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
// テスト 1: 遅延初期化 & 秘密マスク・256 文字トリミング
// =========================================================================

#[tokio::test]
async fn リソースモニターは起動時未初期化であり秘密マスクと長さ制限が厳格に機能する() {
    let monitor = ResourceMonitor::with_idle_ttl(Duration::from_millis(150));
    assert!(!monitor.is_initialized().await);

    let secret_cmd = format!(
        "cli --api-key \"topsecret\" --secret=sk-test-secret-1234567890 \
         DATABASE_URL=postgres://admin:supersecret@db.local/app \
         Authorization: Bearer secret-jwt {}",
        "x".repeat(400)
    );
    let masked = sanitize_process_command_line(&secret_cmd);
    assert!(!masked.contains("topsecret"));
    assert!(!masked.contains("sk-test-secret-1234567890"));
    assert!(!masked.contains("supersecret"));
    assert!(!masked.contains("secret-jwt"));
    assert!(masked.contains("[REDACTED]"));
    assert!(masked.chars().count() <= 256);
    assert!(masked.ends_with('…'));
}

// =========================================================================
// テスト 2: 親子 2 階層以上の実サブプロセス帰属 & 重複計上ゼロ & ワークスペース絞り込み
// =========================================================================

#[tokio::test]
async fn 親子2階層サブプロセスが正確に帰属し重複計上ゼロとワークスペース絞り込みを満たす() {
    let tmp = TempDir::new().expect("tempdir");
    let ws1_dir = tmp.path().join("ws1");
    let ws2_dir = tmp.path().join("ws2");
    fs::create_dir_all(&ws1_dir).expect("create ws1");
    fs::create_dir_all(&ws2_dir).expect("create ws2");

    // 親シェル -> 子スリープ の 2 階層実プロセスを起動
    let two_level = ChildGuard::spawn_two_level_tree();
    let root_pid = two_level.pid();

    let mock_driver: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        driver_id: "mock-tree".to_owned(),
        display_name: "Mock Tree Driver".to_owned(),
        chunks: 1,
        chunk_delay: Duration::from_millis(5),
        emit_thought: false,
        tracked_pids: vec![root_pid],
        ..MockDriverConfig::default()
    }));

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![mock_driver],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();

    let ws1: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws1_dir.to_string_lossy(), "name": "WS One" })),
    )
    .await;
    let ws2: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws2_dir.to_string_lossy(), "name": "WS Two" })),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "driver_id": "mock-tree",
            "title": "Tree Session"
        })),
    )
    .await;

    // 1 ターン送信してライブセッションをオーケストレータに常駐させる
    let _: Value = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": session.session_id,
            "prompt": "activate live session"
        })),
    )
    .await;

    // 独立 PTY を ws2 に作成
    let pty: PtyInfo = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "pty.create",
        Some(json!({
            "workspace_id": ws2.workspace_id,
            "cols": 80,
            "rows": 24
        })),
    )
    .await;

    // 2 階層目子プロセスが OS プロセステーブルに現れるまでリトライしつつ検証
    let mut snapshot: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;

    for _ in 0..10 {
        let has_two_levels = snapshot
            .sessions
            .iter()
            .find(|g| g.session_id == session.session_id)
            .is_some_and(|g| {
                g.processes
                    .iter()
                    .any(|p| p.pid == root_pid && p.depth == 0)
                    && g.processes.iter().any(|p| p.depth >= 1)
            });
        if has_two_levels {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        snapshot = rpc_ok(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
            None,
        )
        .await;
    }

    assert!(snapshot.system.logical_cpu_count >= 1);
    assert!(snapshot.system.total_memory_bytes > 0);
    assert_eq!(snapshot.daemon.pid, std::process::id());

    let sess_group = snapshot
        .sessions
        .iter()
        .find(|g| g.session_id == session.session_id)
        .expect("session group present in snapshot");
    assert_eq!(sess_group.workspace_name, "WS One");
    assert!(!sess_group.in_process_harness);
    assert_eq!(
        sess_group.process_count as usize,
        sess_group.processes.len()
    );
    assert!(
        sess_group
            .processes
            .iter()
            .any(|p| p.pid == root_pid && p.depth == 0),
        "expected root pid {root_pid} at depth 0: {:?}",
        sess_group.processes
    );
    assert!(
        sess_group.processes.iter().any(|p| p.depth >= 1),
        "expected descendant process at depth >= 1: {:?}",
        sess_group.processes
    );
    let sum_mem: u64 = sess_group.processes.iter().map(|p| p.memory_bytes).sum();
    assert_eq!(sess_group.total_memory_bytes, sum_mem);

    let pty_group = snapshot
        .ptys
        .iter()
        .find(|g| g.pty_id == pty.pty_id)
        .expect("pty group present in snapshot");
    assert_eq!(pty_group.workspace_name, "WS Two");
    assert!(pty_group.alive);
    assert!(!pty_group.processes.is_empty());

    // 全グループおよび daemon の PID が互いに素（重複計上ゼロ）であること
    let mut seen_pids = HashSet::new();
    assert!(seen_pids.insert(snapshot.daemon.pid));
    for g in &snapshot.sessions {
        for p in &g.processes {
            assert!(
                seen_pids.insert(p.pid),
                "duplicate PID {} detected across session groups",
                p.pid
            );
        }
    }
    for g in &snapshot.ptys {
        for p in &g.processes {
            assert!(
                seen_pids.insert(p.pid),
                "duplicate PID {} detected across pty/session groups",
                p.pid
            );
        }
    }

    // workspace_id フィルタが対象ワークスペースのみ返却すること
    let filtered_ws1: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        Some(json!({ "workspace_id": ws1.workspace_id })),
    )
    .await;
    assert!(
        filtered_ws1
            .sessions
            .iter()
            .all(|s| s.workspace_id == ws1.workspace_id)
    );
    assert!(filtered_ws1.ptys.is_empty());

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// テスト 3: 5 段階安全停止ゲート（境界拒否 4 パターン & 管理下実子プロセス安全終了）
// =========================================================================

#[tokio::test]
async fn 安全停止ゲートが範囲外pidを拒否し管理下実プロセスのみを安全終了する() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).expect("create ws");

    // 管理外の実プロセス（どのセッション・PTY にも登録しない）
    let unmanaged = ChildGuard::spawn_single_sleeper();
    // 管理下の実プロセス（MockDriver へ登録）
    let mut managed = ChildGuard::spawn_single_sleeper();
    let managed_pid = managed.pid();

    let mock_driver: Arc<dyn AgentDriver> = Arc::new(MockDriver::with_config(MockDriverConfig {
        driver_id: "mock-kill".to_owned(),
        display_name: "Mock Kill Driver".to_owned(),
        chunks: 1,
        chunk_delay: Duration::from_millis(5),
        emit_thought: false,
        tracked_pids: vec![managed_pid],
        ..MockDriverConfig::default()
    }));

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        vec![mock_driver],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws_dir.to_string_lossy(), "name": "Kill WS" })),
    )
    .await;

    let session: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws.workspace_id,
            "driver_id": "mock-kill",
            "title": "Kill Session"
        })),
    )
    .await;
    let _: Value = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": session.session_id,
            "prompt": "activate"
        })),
    )
    .await;

    // ゲート 1: pid == 0, pid == 1 -> InvalidParams
    for reserved_pid in [0u32, 1u32] {
        let (status, resp) = rpc_raw(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            rpc_methods::SYSTEM_PROCESS_TERMINATE,
            Some(json!({ "pid": reserved_pid })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resp.error.expect("expected error").code,
            ErrorCode::InvalidParams
        );
    }

    // ゲート 2: pid == daemon_pid -> PermissionDenied
    let (_, resp_self) = rpc_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_PROCESS_TERMINATE,
        Some(json!({ "pid": std::process::id() })),
    )
    .await;
    assert_eq!(
        resp_self.error.expect("expected error").code,
        ErrorCode::PermissionDenied
    );

    // ゲート 4a: 管理外の無関係実プロセス PID -> PermissionDenied
    let (_, resp_unmanaged) = rpc_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_PROCESS_TERMINATE,
        Some(json!({ "pid": unmanaged.pid() })),
    )
    .await;
    assert_eq!(
        resp_unmanaged.error.expect("expected error").code,
        ErrorCode::PermissionDenied
    );

    // ゲート 4b: 存在しない未知 PID -> PermissionDenied（存在オラクル防止）
    let (_, resp_unknown) = rpc_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_PROCESS_TERMINATE,
        Some(json!({ "pid": u32::MAX - 7 })),
    )
    .await;
    assert_eq!(
        resp_unknown.error.expect("expected error").code,
        ErrorCode::PermissionDenied
    );

    // 終了前にスナップショットを取得して管理下 PID の存在とキャッシュ生成を確認
    let before: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;
    assert!(
        before
            .sessions
            .iter()
            .flat_map(|g| g.processes.iter())
            .any(|p| p.pid == managed_pid),
        "managed PID {managed_pid} must be present in snapshot before termination"
    );

    // ゲート 5: 管理下実子プロセス -> 安全終了成功
    let term_res: SystemProcessTerminateResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_PROCESS_TERMINATE,
        Some(json!({ "pid": managed_pid })),
    )
    .await;
    assert_eq!(term_res.pid, managed_pid);
    assert!(term_res.terminated);
    assert!(!term_res.already_exited);
    assert_ne!(term_res.signal_sent, "none");

    // 実際に終了した子プロセスを wait で回収
    let _ = managed.child.wait();

    // 固定スリープなしで直後にスナップショットを取得し、キャッシュ即時反映で消滅していることを確認
    let after: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;
    let still_present = after
        .sessions
        .iter()
        .flat_map(|g| g.processes.iter())
        .any(|p| p.pid == managed_pid);
    assert!(
        !still_present,
        "terminated managed PID {managed_pid} must not remain in immediate snapshot"
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

// =========================================================================
// テスト 4: 認証境界（未認証 401 / Loopback 成功 / Remote Passkey Cookie 成功）
// =========================================================================

#[tokio::test]
async fn 認証境界が未認証を401で拒否しloopbackとremote_passkey双方からsnapshotを許可する() {
    let tmp = TempDir::new().expect("tempdir");
    let rp_id = "nexum-rm.example.test";
    let rp_origin = format!("https://{rp_id}");

    let daemon = start_test_daemon(
        tmp.path().join("data"),
        Vec::new(),
        DaemonOptions {
            allowed_remote_origins: vec![rp_origin.clone()],
            ..DaemonOptions::default()
        },
    )
    .await;
    let client = Client::new();

    // 1. 未認証 -> 401 Unauthorized
    let (unauth_status, _) = rpc_raw(
        &client,
        daemon.addr,
        None,
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

    // 2. Loopback Bearer トークン認証 -> 成功
    let loopback_snap: SystemResourcesSnapshotResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;
    assert_eq!(loopback_snap.daemon.pid, std::process::id());

    // 3. Remote Passkey Cookie 認証 -> 成功
    let cookie = pair_remote_cookie(&client, daemon.addr, &daemon.token, &rp_origin, rp_id).await;
    let remote_snap: SystemResourcesSnapshotResult = rpc_ok(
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
        rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
        None,
    )
    .await;
    assert_eq!(remote_snap.daemon.pid, std::process::id());

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}
