//! `nexumd` 最小常駐デーモン統合テスト。

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use nexum_contracts::{
    DaemonEvent, DaemonRuntimeInfo, ErrorCode, HealthResponse, JSONRPC_VERSION, JsonRpcRequest,
    JsonRpcResponse, SystemInfoResult, SystemPingResult, SystemShutdownResult, WsServerEnvelope,
};
use nexum_core::secrets::InMemorySecretStore;
use nexumd::{
    BrandConfig, DaemonOptions, RunningDaemon, ServerConfig, simver, start_daemon_with_options,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_data_dir(label: &str) -> PathBuf {
    let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nexumd-test-{}-{}-{seq}",
        std::process::id(),
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn test_config(label: &str) -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: temp_data_dir(label),
        heartbeat_interval: Duration::from_secs(30),
    }
}

async fn start_test_daemon(config: ServerConfig) -> std::io::Result<RunningDaemon> {
    start_daemon_with_options(
        config,
        Vec::new(),
        DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::new())),
            ..DaemonOptions::default()
        },
    )
    .await
}

struct HttpResponse {
    status: u16,
    headers: String,
    body: String,
}

impl HttpResponse {
    fn header_value(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        for line in self.headers.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().to_ascii_lowercase() == lower
            {
                return Some(v.trim());
            }
        }
        None
    }
}

async fn http_request_with_origin(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    origin: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect server");
    let body_str = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body_str.len()
    );
    if let Some(token) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(origin_val) = origin {
        req.push_str(&format!("Origin: {origin_val}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body_str);

    stream.write_all(req.as_bytes()).await.expect("write req");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read resp");
    let text = String::from_utf8(raw).expect("utf8 resp");

    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .expect("http response separator");
    let status_line = head.lines().next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");

    HttpResponse {
        status,
        headers: head.to_owned(),
        body: resp_body.to_owned(),
    }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    http_request_with_origin(addr, method, path, bearer_token, None, body).await
}

async fn post_rpc(addr: SocketAddr, token: Option<&str>, req: &JsonRpcRequest) -> HttpResponse {
    let payload = serde_json::to_string(req).expect("serialize rpc");
    http_request(addr, "POST", "/api/rpc", token, Some(&payload)).await
}

#[tokio::test]
async fn healthが正常応答しversionが一致する() {
    let cfg = test_config("health");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    let resp = http_request(daemon.addr, "GET", "/health", None, None).await;
    assert_eq!(resp.status, 200);

    let health: HealthResponse = serde_json::from_str(&resp.body).expect("parse health");
    assert_eq!(health.status, "ok");
    assert_eq!(health.version, simver());
    assert_eq!(health.pid, std::process::id());

    let runtime_text = fs::read_to_string(&daemon.runtime_info_path).expect("read daemon.json");
    let runtime_info: DaemonRuntimeInfo =
        serde_json::from_str(&runtime_text).expect("parse daemon.json");
    assert_eq!(runtime_info.port, daemon.addr.port());
    assert_eq!(runtime_info.version, simver());
    assert_eq!(runtime_info.pid, std::process::id());

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn rpc未認証リクエストは401で拒否される() {
    let cfg = test_config("rpc-unauth");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: "system.ping".to_owned(),
        params: None,
    };

    // ヘッダ無し
    let no_header = post_rpc(daemon.addr, None, &req).await;
    assert_eq!(no_header.status, 401);
    let parsed: JsonRpcResponse = serde_json::from_str(&no_header.body).expect("parse err");
    assert_eq!(parsed.error.expect("error").code, ErrorCode::Unauthorized);

    // 誤トークン
    let wrong_token = post_rpc(daemon.addr, Some("invalid-token"), &req).await;
    assert_eq!(wrong_token.status, 401);
    let parsed: JsonRpcResponse = serde_json::from_str(&wrong_token.body).expect("parse err");
    assert_eq!(parsed.error.expect("error").code, ErrorCode::Unauthorized);

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn rpc各メソッドとshutdown後の稼働ファイル削除が動作する() {
    let cfg = test_config("rpc-methods");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");
    let addr = daemon.addr;
    let token = daemon.token.clone();
    let token_path = daemon.token_path.clone();
    let runtime_info_path = daemon.runtime_info_path.clone();
    let brand = BrandConfig::load();

    // system.ping
    let ping_req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(10),
        method: "system.ping".to_owned(),
        params: None,
    };
    let ping_resp = post_rpc(addr, Some(&token), &ping_req).await;
    assert_eq!(ping_resp.status, 200);
    let ping_rpc: JsonRpcResponse = serde_json::from_str(&ping_resp.body).expect("parse ping");
    let ping_result: SystemPingResult =
        serde_json::from_value(ping_rpc.result.expect("result")).expect("parse ping result");
    assert!(ping_result.pong);
    assert!(ping_result.server_time_ms > 0);

    // system.info
    let info_req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(11),
        method: "system.info".to_owned(),
        params: None,
    };
    let info_resp = post_rpc(addr, Some(&token), &info_req).await;
    assert_eq!(info_resp.status, 200);
    let info_rpc: JsonRpcResponse = serde_json::from_str(&info_resp.body).expect("parse info");
    let info_result: SystemInfoResult =
        serde_json::from_value(info_rpc.result.expect("result")).expect("parse info result");
    assert_eq!(info_result.app_name, brand.app_name);
    assert_eq!(info_result.daemon_name, brand.daemon_name);
    assert_eq!(info_result.version, simver());
    assert_eq!(info_result.pid, std::process::id());

    // 未知メソッド
    let unknown_req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(12),
        method: "unknown.method".to_owned(),
        params: None,
    };
    let unknown_resp = post_rpc(addr, Some(&token), &unknown_req).await;
    assert_eq!(unknown_resp.status, 200);
    let unknown_rpc: JsonRpcResponse =
        serde_json::from_str(&unknown_resp.body).expect("parse unknown");
    assert_eq!(
        unknown_rpc.error.expect("error").code,
        ErrorCode::MethodNotFound
    );

    // system.shutdown
    let shutdown_req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(13),
        method: "system.shutdown".to_owned(),
        params: None,
    };
    let shutdown_resp = post_rpc(addr, Some(&token), &shutdown_req).await;
    assert_eq!(shutdown_resp.status, 200);
    let shutdown_rpc: JsonRpcResponse =
        serde_json::from_str(&shutdown_resp.body).expect("parse shutdown");
    let shutdown_result: SystemShutdownResult =
        serde_json::from_value(shutdown_rpc.result.expect("result")).expect("parse result");
    assert!(shutdown_result.shutting_down);

    tokio::time::timeout(Duration::from_secs(5), daemon.wait())
        .await
        .expect("shutdown timed out")
        .expect("daemon exited with error");

    assert!(!runtime_info_path.exists(), "daemon.json must be removed");
    assert!(!token_path.exists(), "daemon.token must be removed");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn ws未認証は401で拒否され認証付き接続でconnectedイベントを受信する() {
    let cfg = test_config("ws");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    // 未認証
    let unauth_url = format!("ws://{}/ws", daemon.addr);
    let err = connect_async(&unauth_url)
        .await
        .expect_err("unauth ws must fail");
    let err_str = format!("{err}");
    assert!(
        err_str.contains("401"),
        "expected 401 error, got: {err_str}"
    );

    // クエリトークン認証 + last_seq_id パラメータ
    let query_url = format!(
        "ws://{}/ws?token={}&last_seq_id=0",
        daemon.addr, daemon.token
    );
    let (mut ws_stream, _) = connect_async(&query_url).await.expect("query auth ws");
    let msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .expect("connected event timeout")
        .expect("stream item")
        .expect("ws message");
    let text = match msg {
        WsMessage::Text(t) => t,
        other => panic!("expected text frame, got: {other:?}"),
    };
    let env: WsServerEnvelope = serde_json::from_str(&text).expect("parse envelope");
    assert_eq!(env.seq_id, 0);
    match env.event {
        DaemonEvent::Connected {
            server_version,
            current_seq_id,
        } => {
            assert_eq!(server_version, simver());
            assert_eq!(current_seq_id, 0);
        }
        other => panic!("expected Connected event, got: {other:?}"),
    }
    let _ = ws_stream.close(None).await;

    // Authorization Bearer ヘッダ認証
    let mut request = unauth_url.into_client_request().expect("ws request");
    let header_val =
        HeaderValue::from_str(&format!("Bearer {}", daemon.token)).expect("bearer header");
    request.headers_mut().insert("Authorization", header_val);
    let (mut ws_header, _) = connect_async(request).await.expect("header auth ws");
    let msg2 = tokio::time::timeout(Duration::from_secs(5), ws_header.next())
        .await
        .expect("connected event timeout")
        .expect("stream item")
        .expect("ws message");
    let text2 = match msg2 {
        WsMessage::Text(t) => t,
        other => panic!("expected text frame, got: {other:?}"),
    };
    let env2: WsServerEnvelope = serde_json::from_str(&text2).expect("parse envelope");
    assert_eq!(env2.seq_id, 0);
    assert!(matches!(
        env2.event,
        DaemonEvent::Connected {
            current_seq_id: 0,
            ..
        }
    ));
    let _ = ws_header.close(None).await;

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn 二重起動失敗時は稼働中インスタンスの認証ファイルを破壊しない() {
    let cfg1 = test_config("duplicate-bind");
    let data_dir = cfg1.data_dir.clone();
    let daemon1 = start_test_daemon(cfg1).await.expect("start daemon1");

    let original_token = fs::read_to_string(&daemon1.token_path).expect("read original token");
    let original_info = fs::read_to_string(&daemon1.runtime_info_path).expect("read original info");

    let cfg2 = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: daemon1.addr.port(),
        data_dir: data_dir.clone(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let err = start_test_daemon(cfg2)
        .await
        .err()
        .expect("second bind on same data_dir must fail with AlreadyExists");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

    // 別 data_dir ＋ 同一ポートの場合は従来どおり AddrInUse になることも確認する。
    let other_data_dir = temp_data_dir("duplicate-bind-other-dir");
    let cfg_other_dir = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: daemon1.addr.port(),
        data_dir: other_data_dir.clone(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let port_err = start_test_daemon(cfg_other_dir)
        .await
        .err()
        .expect("bind on occupied port with distinct data_dir must fail with AddrInUse");
    assert_eq!(port_err.kind(), std::io::ErrorKind::AddrInUse);

    let after_token = fs::read_to_string(&daemon1.token_path).expect("token must remain");
    let after_info = fs::read_to_string(&daemon1.runtime_info_path).expect("info must remain");
    assert_eq!(after_token, original_token);
    assert_eq!(after_info, original_info);

    daemon1.request_shutdown();
    daemon1.wait().await.expect("wait daemon1 shutdown");
    let _ = fs::remove_dir_all(data_dir);
    let _ = fs::remove_dir_all(other_data_dir);
}

#[tokio::test]
async fn 別インスタンスの稼働ファイルに書き換わった後は旧インスタンス終了時に誤削除しない() {
    let cfg = test_config("ownership-guard");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    let other_token = "other-instance-token-value";
    let other_info = DaemonRuntimeInfo {
        pid: std::process::id().wrapping_add(10_000),
        port: daemon.addr.port().wrapping_add(1),
        http_url: "http://127.0.0.1:1".to_owned(),
        ws_url: "ws://127.0.0.1:1/ws".to_owned(),
        token_path: daemon.token_path.to_string_lossy().into_owned(),
        version: simver().to_owned(),
    };
    fs::write(&daemon.token_path, other_token).expect("overwrite token");
    nexumd::write_runtime_info_atomic(&daemon.runtime_info_path, &other_info)
        .expect("overwrite runtime info");

    let token_path = daemon.token_path.clone();
    let runtime_info_path = daemon.runtime_info_path.clone();
    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");

    assert_eq!(
        fs::read_to_string(&token_path).expect("other token must survive"),
        other_token
    );
    let surviving_info: DaemonRuntimeInfo = serde_json::from_str(
        &fs::read_to_string(&runtime_info_path).expect("other info must survive"),
    )
    .expect("parse surviving info");
    assert_eq!(surviving_info.pid, other_info.pid);
    assert_eq!(surviving_info.port, other_info.port);

    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn corsとwsのオリジン制限が機能する() {
    let cfg = test_config("cors-origin");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    // 許可オリジン: localhost + port
    let resp_localhost = http_request_with_origin(
        daemon.addr,
        "GET",
        "/health",
        None,
        Some("http://localhost:5173"),
        None,
    )
    .await;
    assert_eq!(resp_localhost.status, 200);
    assert_eq!(
        resp_localhost.header_value("access-control-allow-origin"),
        Some("http://localhost:5173")
    );

    // 許可オリジン: tauri://localhost
    let resp_tauri = http_request_with_origin(
        daemon.addr,
        "GET",
        "/health",
        None,
        Some("tauri://localhost"),
        None,
    )
    .await;
    assert_eq!(resp_tauri.status, 200);
    assert_eq!(
        resp_tauri.header_value("access-control-allow-origin"),
        Some("tauri://localhost")
    );

    // 不許可オリジン: 外部ドメイン
    let resp_evil = http_request_with_origin(
        daemon.addr,
        "GET",
        "/health",
        None,
        Some("https://evil.example"),
        None,
    )
    .await;
    assert_eq!(resp_evil.status, 200);
    assert_eq!(resp_evil.header_value("access-control-allow-origin"), None);

    // WS 外部 Origin 拒否（403）
    let ws_url = format!("ws://{}/ws?token={}", daemon.addr, daemon.token);
    let mut ws_req = ws_url.into_client_request().expect("ws request");
    ws_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    let err = connect_async(ws_req)
        .await
        .expect_err("disallowed origin ws must fail");
    let err_str = format!("{err}");
    assert!(
        err_str.contains("403"),
        "expected 403 error, got: {err_str}"
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn rpc不正jsonと不正jsonrpcバージョンおよび未認証優先が機能する() {
    let cfg = test_config("rpc-validation");
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    // 未認証 + 不正 JSON -> 401 優先
    let unauth_bad_json =
        http_request(daemon.addr, "POST", "/api/rpc", None, Some("{invalid")).await;
    assert_eq!(unauth_bad_json.status, 401);
    let parsed: JsonRpcResponse =
        serde_json::from_str(&unauth_bad_json.body).expect("parse unauth err");
    assert_eq!(parsed.error.expect("error").code, ErrorCode::Unauthorized);

    // 認証済み + 不正 JSON -> 400 invalid_request
    let bad_json = http_request(
        daemon.addr,
        "POST",
        "/api/rpc",
        Some(&daemon.token),
        Some("{invalid"),
    )
    .await;
    assert_eq!(bad_json.status, 400);
    let parsed: JsonRpcResponse = serde_json::from_str(&bad_json.body).expect("parse bad json");
    assert_eq!(parsed.error.expect("error").code, ErrorCode::InvalidRequest);

    // 認証済み + 不正 jsonrpc バージョン -> 400 invalid_request
    let bad_version_req = JsonRpcRequest {
        jsonrpc: "1.0".to_owned(),
        id: json!(99),
        method: "system.ping".to_owned(),
        params: None,
    };
    let bad_version = post_rpc(daemon.addr, Some(&daemon.token), &bad_version_req).await;
    assert_eq!(bad_version.status, 400);
    let parsed: JsonRpcResponse =
        serde_json::from_str(&bad_version.body).expect("parse bad version");
    assert_eq!(parsed.id, json!(99));
    assert_eq!(parsed.error.expect("error").code, ErrorCode::InvalidRequest);

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn ws認証優先とheartbeat単調増加およびアクティブ接続中shutdownが機能する() {
    let mut cfg = test_config("ws-heartbeat");
    cfg.heartbeat_interval = Duration::ZERO;
    let data_dir = cfg.data_dir.clone();
    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    // 誤トークン -> 401
    let wrong_url = format!("ws://{}/ws?token=wrong-token", daemon.addr);
    let err = connect_async(&wrong_url)
        .await
        .expect_err("wrong token ws must fail");
    assert!(format!("{err}").contains("401"), "got: {err}");

    // 未認証 + 不正 last_seq_id -> 401 優先
    let bad_query_url = format!("ws://{}/ws?last_seq_id=not-a-number", daemon.addr);
    let err = connect_async(&bad_query_url)
        .await
        .expect_err("unauth bad query ws must fail");
    assert!(format!("{err}").contains("401"), "got: {err}");

    // 正常接続 -> Connected -> Heartbeat 実受信と seq_id 単調増加
    let ok_url = format!("ws://{}/ws?token={}", daemon.addr, daemon.token);
    let (mut ws_stream, _) = connect_async(&ok_url).await.expect("connect ok ws");

    let first_msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .expect("connected timeout")
        .expect("stream item")
        .expect("ws msg");
    let first_env: WsServerEnvelope = match first_msg {
        WsMessage::Text(t) => serde_json::from_str(&t).expect("parse connected"),
        other => panic!("expected text frame, got: {other:?}"),
    };
    assert!(matches!(first_env.event, DaemonEvent::Connected { .. }));

    let hb_msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .expect("heartbeat timeout")
        .expect("stream item")
        .expect("ws msg");
    let hb_env: WsServerEnvelope = match hb_msg {
        WsMessage::Text(t) => serde_json::from_str(&t).expect("parse heartbeat"),
        other => panic!("expected text frame, got: {other:?}"),
    };
    assert!(matches!(hb_env.event, DaemonEvent::Heartbeat { .. }));
    assert_eq!(hb_env.seq_id, 0);
    assert!(hb_env.timestamp_ms >= first_env.timestamp_ms);

    // アクティブ WS 接続中に system.shutdown -> 正常終了
    let shutdown_req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(200),
        method: "system.shutdown".to_owned(),
        params: None,
    };
    let shutdown_resp = post_rpc(daemon.addr, Some(&daemon.token), &shutdown_req).await;
    assert_eq!(shutdown_resp.status, 200);

    tokio::time::timeout(Duration::from_secs(5), daemon.wait())
        .await
        .expect("shutdown with active ws timed out")
        .expect("daemon exited with error");

    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn session_events_http_raw_valueと末尾ページングおよび2mib上限が機能する() {
    let cfg = test_config("session-events-raw");
    let data_dir = cfg.data_dir.clone();
    let db_path = data_dir.join("state.db");

    // デーモン起動前に SQLite へ複数ターン + 大容量イベントを投入する
    let storage = nexum_storage::SqliteStorage::open(&db_path)
        .await
        .expect("open state.db");
    let ws = nexum_contracts::WorkspaceRecord {
        workspace_id: "ws_ev_raw".to_owned(),
        name: "WS Raw".to_owned(),
        root_path: data_dir.to_string_lossy().into_owned(),
        is_git_repo: false,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        is_scratch: Some(false),
        root_missing: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };
    storage.create_workspace(&ws).await.expect("create ws");
    let target = nexum_contracts::ExecutionTarget::Local {
        working_dir: ws.root_path.clone(),
    };
    let ses = nexum_contracts::SessionSummary {
        session_id: "ses_ev_raw".to_owned(),
        workspace_id: ws.workspace_id.clone(),
        driver_id: "mock".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: "Raw Events Session".to_owned(),
        status: nexum_contracts::SessionStatus::Idle,
        target: target.clone(),
        worktree_path: None,
        model_override: None,
        reasoning_effort: None,
        permission_mode: Some(nexum_contracts::PermissionMode::ApprovalRequired),
        project_id: None,
        sort_order: 0,
        project_sort_order: 0,
        completed_at_ms: None,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
        last_error: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    let large_chunk = "x".repeat(1_200_000);
    let seed_events = vec![
        (
            1u64,
            Some("t1"),
            nexum_contracts::NormalizedAgentEvent::UserMessage {
                turn_id: "t1".to_owned(),
                content: "turn 1".to_owned(),
                attachments: None,
            },
        ),
        (
            2u64,
            Some("t1"),
            nexum_contracts::NormalizedAgentEvent::TurnFinished {
                turn_id: "t1".to_owned(),
                stop_reason: nexum_contracts::TurnStopReason::Completed,
            },
        ),
        (
            3u64,
            Some("t2"),
            nexum_contracts::NormalizedAgentEvent::TextDelta {
                turn_id: "t2".to_owned(),
                delta: large_chunk.clone(),
            },
        ),
        (
            4u64,
            Some("t2"),
            nexum_contracts::NormalizedAgentEvent::TextDelta {
                turn_id: "t2".to_owned(),
                delta: large_chunk,
            },
        ),
    ];
    for (seq_id, turn_id, ev) in seed_events {
        let persisted = nexum_contracts::PersistedSessionEvent {
            seq_id,
            session_id: ses.session_id.clone(),
            turn_id: turn_id.map(str::to_owned),
            event: ev.clone(),
            created_at_ms: 1_000 + seq_id,
        };
        let env = WsServerEnvelope {
            seq_id,
            timestamp_ms: 1_000 + seq_id,
            event: DaemonEvent::AgentEvent {
                session_id: ses.session_id.clone(),
                event: ev,
            },
        };
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append seed event");
    }
    storage.close().await;

    let daemon = start_test_daemon(cfg).await.expect("start daemon");

    // 1. tail_items = 1 -> t2 (seq 3, 4) が対象だが 2 MiB 上限により seq 3 のみ返却 + has_more = true
    let req1 = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: "session.events".to_owned(),
        params: Some(json!({
            "session_id": "ses_ev_raw",
            "tail_items": 1,
            "limit": 100
        })),
    };
    let resp1 = post_rpc(daemon.addr, Some(&daemon.token), &req1).await;
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.header_value("content-type"), Some("application/json"));
    let parsed1: JsonRpcResponse = serde_json::from_str(&resp1.body).expect("parse resp1");
    assert!(parsed1.error.is_none());
    let res1: nexum_contracts::SessionEventsResult =
        serde_json::from_value(parsed1.result.expect("result1")).expect("decode result1");
    assert_eq!(
        res1.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![3]
    );
    assert!(res1.has_more);
    assert_eq!(res1.older_item_count, Some(1));
    assert_eq!(res1.oldest_seq_id, Some(3));

    // 2. after_seq_id = 3 で残りの seq 4 を順方向継続取得（旧形式互換で older_item_count / oldest_seq_id は省略）
    let req2 = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(2),
        method: "session.events".to_owned(),
        params: Some(json!({
            "session_id": "ses_ev_raw",
            "after_seq_id": 3,
            "limit": 100
        })),
    };
    let resp2 = post_rpc(daemon.addr, Some(&daemon.token), &req2).await;
    assert_eq!(resp2.status, 200);
    let parsed2: JsonRpcResponse = serde_json::from_str(&resp2.body).expect("parse resp2");
    let raw_result2 = parsed2.result.expect("result2");
    assert!(raw_result2.get("older_item_count").is_none());
    assert!(raw_result2.get("oldest_seq_id").is_none());
    let res2: nexum_contracts::SessionEventsResult =
        serde_json::from_value(raw_result2).expect("decode result2");
    assert_eq!(
        res2.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![4]
    );
    assert!(!res2.has_more);

    // 3. before_seq_id = 3, tail_items = 1 で過去ターン t1 (seq 1, 2) を取得
    let req3 = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(3),
        method: "session.events".to_owned(),
        params: Some(json!({
            "session_id": "ses_ev_raw",
            "before_seq_id": 3,
            "tail_items": 1,
            "limit": 100
        })),
    };
    let resp3 = post_rpc(daemon.addr, Some(&daemon.token), &req3).await;
    assert_eq!(resp3.status, 200);
    let parsed3: JsonRpcResponse = serde_json::from_str(&resp3.body).expect("parse resp3");
    let res3: nexum_contracts::SessionEventsResult =
        serde_json::from_value(parsed3.result.expect("result3")).expect("decode result3");
    assert_eq!(
        res3.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(!res3.has_more);
    assert_eq!(res3.older_item_count, Some(0));
    assert_eq!(res3.oldest_seq_id, Some(1));

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn 同一data_dirへのport_0二重起動もalready_existsで拒否し稼働ファイルを破壊しない() {
    let cfg1 = test_config("duplicate-ephemeral-port");
    let data_dir = cfg1.data_dir.clone();
    let daemon1 = start_test_daemon(cfg1).await.expect("start daemon1");

    let original_token = fs::read_to_string(&daemon1.token_path).expect("read original token");
    let original_info = fs::read_to_string(&daemon1.runtime_info_path).expect("read original info");

    let cfg2 = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: data_dir.clone(),
        heartbeat_interval: Duration::from_secs(30),
    };
    let err = start_test_daemon(cfg2)
        .await
        .err()
        .expect("second daemon on same data_dir with port 0 must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

    assert_eq!(
        fs::read_to_string(&daemon1.token_path).expect("token must remain"),
        original_token
    );
    assert_eq!(
        fs::read_to_string(&daemon1.runtime_info_path).expect("info must remain"),
        original_info
    );
    let health_resp = http_request(daemon1.addr, "GET", "/health", None, None).await;
    assert_eq!(health_resp.status, 200);

    daemon1.request_shutdown();
    daemon1.wait().await.expect("wait daemon1 shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn 実バイナリ二重起動時はexit_code_lock_conflict_73で即終了する() {
    let cfg1 = test_config("binary-lock-conflict");
    let data_dir = cfg1.data_dir.clone();
    let daemon1 = start_test_daemon(cfg1).await.expect("start daemon1");

    let data_dir_for_bin = data_dir.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_nexumd"))
            .arg("--data-dir")
            .arg(&data_dir_for_bin)
            .arg("--port")
            .arg("0")
            .output()
            .expect("spawn nexumd binary")
    })
    .await
    .expect("join binary wait");

    assert_eq!(
        output.status.code(),
        Some(i32::from(nexum_core::daemon_lock::EXIT_CODE_LOCK_CONFLICT)),
        "second nexumd binary must exit with EXIT_CODE_LOCK_CONFLICT (73); stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    daemon1.request_shutdown();
    daemon1.wait().await.expect("wait daemon1 shutdown");
    let _ = fs::remove_dir_all(data_dir);
}

struct GatedSecretStore {
    inner: InMemorySecretStore,
    gate: std::sync::Mutex<bool>,
    cvar: std::sync::Condvar,
    access_count: std::sync::atomic::AtomicUsize,
}

impl GatedSecretStore {
    fn new_blocked() -> Self {
        Self {
            inner: InMemorySecretStore::new(),
            gate: std::sync::Mutex::new(false),
            cvar: std::sync::Condvar::new(),
            access_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn release(&self) {
        let mut open = self.gate.lock().expect("lock gate");
        *open = true;
        self.cvar.notify_all();
    }

    fn wait_until_released(&self) {
        self.access_count.fetch_add(1, Ordering::SeqCst);
        let mut open = self.gate.lock().expect("lock gate");
        while !*open {
            open = self.cvar.wait(open).expect("wait gate");
        }
    }
}

impl nexum_core::secrets::SecretStore for GatedSecretStore {
    fn is_available(&self) -> Result<(), nexum_core::secrets::SecretStoreError> {
        self.inner.is_available()
    }

    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: nexum_core::secrets::SecretString,
    ) -> Result<(), nexum_core::secrets::SecretStoreError> {
        self.wait_until_released();
        self.inner.set_provider_key(provider_id, secret)
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<nexum_core::secrets::SecretString>, nexum_core::secrets::SecretStoreError>
    {
        self.wait_until_released();
        self.inner.get_provider_key(provider_id)
    }

    fn delete_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<bool, nexum_core::secrets::SecretStoreError> {
        self.wait_until_released();
        self.inner.delete_provider_key(provider_id)
    }
}

#[tokio::test]
async fn 遅延モックsecret_storeでもデーモン起動とhealthがブロックされない() {
    let cfg = test_config("lazy-secret-store");
    let data_dir = cfg.data_dir.clone();
    let gated_store = Arc::new(GatedSecretStore::new_blocked());

    // Keychain 応答がブロック中でも start_daemon_with_options は即完了し /health と daemon.json が利用可能になる。
    let daemon = tokio::time::timeout(
        Duration::from_secs(3),
        start_daemon_with_options(
            cfg,
            Vec::new(),
            DaemonOptions {
                secret_store: Some(
                    Arc::clone(&gated_store) as Arc<dyn nexum_core::secrets::SecretStore>
                ),
                ..DaemonOptions::default()
            },
        ),
    )
    .await
    .expect("daemon startup must not block on SecretStore")
    .expect("start daemon");

    assert!(daemon.runtime_info_path.is_file());
    assert_eq!(
        gated_store.access_count.load(Ordering::SeqCst),
        0,
        "startup without Web Push or Member peer group must not touch SecretStore"
    );

    let health_resp = http_request(daemon.addr, "GET", "/health", None, None).await;
    assert_eq!(health_resp.status, 200);

    // ゲート解放後に push.vapid.public_key を呼ぶとオンデマンド初期化が完了して公開鍵が返る。
    gated_store.release();
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: "push.vapid.public_key".to_owned(),
        params: None,
    };
    let resp = post_rpc(daemon.addr, Some(&daemon.token), &req).await;
    assert_eq!(resp.status, 200);
    let parsed: JsonRpcResponse = serde_json::from_str(&resp.body).expect("parse push vapid resp");
    assert!(parsed.error.is_none());
    let pubkey = parsed
        .result
        .expect("result")
        .get("public_key_b64url")
        .and_then(|v| v.as_str())
        .expect("public_key_b64url")
        .to_owned();
    assert_eq!(pubkey.len(), 87);
    assert!(gated_store.access_count.load(Ordering::SeqCst) > 0);

    daemon.request_shutdown();
    daemon.wait().await.expect("wait shutdown");
    let _ = fs::remove_dir_all(data_dir);
}
