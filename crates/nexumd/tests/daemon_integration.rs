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
        .expect("second bind must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

    let after_token = fs::read_to_string(&daemon1.token_path).expect("token must remain");
    let after_info = fs::read_to_string(&daemon1.runtime_info_path).expect("info must remain");
    assert_eq!(after_token, original_token);
    assert_eq!(after_info, original_info);

    daemon1.request_shutdown();
    daemon1.wait().await.expect("wait daemon1 shutdown");
    let _ = fs::remove_dir_all(data_dir);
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
