#![forbid(unsafe_code)]
//! v1.6 プロバイダー接続設定・ライブ検出・Ollama ライブモデル・利用状況連携の結合テスト。

use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::{Json, Router};
use nexum_contracts::{
    ErrorCode, JsonRpcResponse, ProviderAuthStatus, ProviderConnectionTestResult,
    ProviderConnectionView, ProviderConnectionsListResult, ProviderModelsSource,
    UsageSummaryResult, rpc_methods,
};
use nexum_core::id::unix_time_ms;
use nexum_core::secrets::InMemorySecretStore;
use nexumd::{DaemonOptions, ServerConfig, start_daemon_with_options};
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn rpc_call(
    client: &reqwest::Client,
    http_url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> JsonRpcResponse {
    let resp = client
        .post(format!("{http_url}/api/rpc"))
        .header("authorization", format!("Bearer {token}"))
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
    resp.json::<JsonRpcResponse>().await.expect("parse rpc")
}

#[tokio::test]
async fn provider_connections_rpc_secret_sync_ollama_live_probe_and_session_disable_gate() {
    // 1. Ollama モック HTTP サーバーを起動
    let ollama_router = Router::new().route(
        "/api/tags",
        get(|| async {
            Json(json!({
                "models": [
                    { "name": "qwen2.5-coder:32b" },
                    { "name": "llama3.3:70b" }
                ]
            }))
        }),
    );
    let ollama_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock ollama");
    let ollama_addr = ollama_listener.local_addr().expect("ollama local_addr");
    let ollama_task = tokio::spawn(async move {
        let _ = axum::serve(ollama_listener, ollama_router).await;
    });

    // 2. インメモリシークレットストア付きでデーモン起動
    let tmp = tempfile::tempdir().expect("tempdir");
    let secret_store = Arc::new(InMemorySecretStore::new());
    let mut options = DaemonOptions {
        secret_store: Some(secret_store),
        ..DaemonOptions::default()
    };
    options.provider_endpoint_overrides.insert(
        "ollama".to_owned(),
        format!("http://127.0.0.1:{}/v1", ollama_addr.port()),
    );

    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path().join("daemon-data"),
        heartbeat_interval: Duration::from_secs(30),
    };
    let daemon = start_daemon_with_options(config, Vec::new(), options)
        .await
        .expect("start daemon");
    let http_url = format!("http://{}", daemon.addr);
    let client = reqwest::Client::new();

    // 3. 初期一覧取得: openai は未認証なので usable=false かつ available_models 空、ollama はライブ検出で 2 モデル
    let list_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_LIST,
        Value::Null,
    )
    .await;
    assert!(
        list_resp.error.is_none(),
        "list error: {:?}",
        list_resp.error
    );
    let list: ProviderConnectionsListResult =
        serde_json::from_value(list_resp.result.expect("list result")).expect("decode list");

    let openai_before = list
        .providers
        .iter()
        .find(|p| p.provider_id == "openai")
        .expect("openai present");
    assert!(!openai_before.usable);
    assert!(!openai_before.has_api_key);
    assert!(openai_before.available_models.is_empty());

    let ollama_view = list
        .providers
        .iter()
        .find(|p| p.provider_id == "ollama")
        .expect("ollama present");
    assert!(
        ollama_view.usable,
        "ollama should be usable via mock /api/tags"
    );
    assert_eq!(ollama_view.available_models.len(), 2);
    assert_eq!(
        ollama_view.available_models[0].model_id,
        "qwen2.5-coder:32b"
    );
    assert_eq!(ollama_view.available_models[0].source, "live_probe");
    assert!(ollama_view.available_models[0].is_default);

    // 4. secret.set_provider_key で openai キー登録 → usable=true かつ available_models が非空になる
    let set_key_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::SECRET_SET_PROVIDER_KEY,
        json!({
            "provider_id": "openai",
            "api_key": "sk-test-fixture-not-real-key"
        }),
    )
    .await;
    assert!(set_key_resp.error.is_none());

    let test_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_TEST,
        json!({ "provider_id": "openai" }),
    )
    .await;
    assert!(test_resp.error.is_none());
    let test_res: ProviderConnectionTestResult =
        serde_json::from_value(test_resp.result.expect("test result")).expect("decode test");
    assert!(test_res.ok);
    assert!(test_res.provider.usable);
    assert!(test_res.provider.has_api_key);
    let expected_openai_model_ids: Vec<String> = nexum_core::presets::load_builtin_providers()
        .into_iter()
        .find(|p| p.provider_id == "openai")
        .expect("openai preset must exist")
        .models
        .into_iter()
        .map(|m| m.model_id)
        .collect();
    assert!(!expected_openai_model_ids.is_empty());
    let actual_openai_model_ids: Vec<&str> = test_res
        .provider
        .available_models
        .iter()
        .map(|m| m.model_id.as_str())
        .collect();
    for expected_id in &expected_openai_model_ids {
        assert!(
            actual_openai_model_ids.contains(&expected_id.as_str()),
            "expected preset model {expected_id} in available_models: {actual_openai_model_ids:?}"
        );
    }

    // 5. secret.delete_provider_key で削除 → 再び usable=false かつ available_models 空
    let del_key_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::SECRET_DELETE_PROVIDER_KEY,
        json!({ "provider_id": "openai" }),
    )
    .await;
    assert!(del_key_resp.error.is_none());

    let after_del_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_LIST,
        Value::Null,
    )
    .await;
    let after_del: ProviderConnectionsListResult =
        serde_json::from_value(after_del_resp.result.expect("list result")).expect("decode");
    let openai_after = after_del
        .providers
        .iter()
        .find(|p| p.provider_id == "openai")
        .expect("openai");
    assert!(!openai_after.usable);
    assert!(openai_after.available_models.is_empty());

    // 6. provider.connections.update で acp:codex を無効化 → session.create が InvalidParams で拒否される
    let disable_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "enabled": false,
            "display_name": "Disabled Codex"
        }),
    )
    .await;
    assert!(
        disable_resp.error.is_none(),
        "update error: {:?}",
        disable_resp.error
    );
    let disabled_view: ProviderConnectionView =
        serde_json::from_value(disable_resp.result.expect("update result")).expect("decode view");
    assert!(!disabled_view.enabled);
    assert!(!disabled_view.usable);
    assert_eq!(disabled_view.display_name, "Disabled Codex");
    assert_eq!(disabled_view.auth_status, ProviderAuthStatus::Disabled);
    assert!(disabled_view.available_models.is_empty());

    let create_sess_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        "session.create",
        json!({
            "driver_id": "acp:codex"
        }),
    )
    .await;
    let err = create_sess_resp
        .error
        .expect("disabled driver must be rejected");
    assert_eq!(err.code, ErrorCode::InvalidParams);

    // 7. provider.connections.refresh 単体再検証
    let refresh_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_REFRESH,
        json!({ "provider_id": "ollama" }),
    )
    .await;
    assert!(refresh_resp.error.is_none());

    // 8. usage_access_enabled と home_dir 上書きの連動検証
    let custom_codex_home = tmp.path().join("custom-codex-home");
    let rollout_dir = custom_codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("17");
    std::fs::create_dir_all(&rollout_dir).expect("mkdir rollout");
    let future_reset_sec = (unix_time_ms() / 1_000) + 3_600;
    let rollout_line = json!({
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "primary": {
                    "used_percent": 42.0,
                    "window_minutes": 300,
                    "resets_at": future_reset_sec
                }
            }
        }
    });
    std::fs::write(
        rollout_dir.join("rollout-2026-12-17T00-00-00.jsonl"),
        format!("{rollout_line}\n"),
    )
    .expect("write rollout");

    // まず usage_access_enabled=true + home_dir=custom_codex_home + binary_path 上書きで Codex 5h クォータが取得できる
    let fake_codex_bin = std::env::current_exe().expect("current_exe");
    let enable_usage_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "enabled": true,
            "binary_path": fake_codex_bin.to_string_lossy(),
            "home_dir": custom_codex_home.to_string_lossy(),
            "usage_access_enabled": true
        }),
    )
    .await;
    assert!(enable_usage_resp.error.is_none());

    let usage_on_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::USAGE_SUMMARY,
        json!({}),
    )
    .await;
    assert!(usage_on_resp.error.is_none());
    let usage_on: UsageSummaryResult =
        serde_json::from_value(usage_on_resp.result.expect("usage result")).expect("decode usage");
    let has_official_codex = usage_on.quota_windows.iter().any(|w| {
        w.provider_id == "acp:codex"
            && w.window_id == "5h"
            && w.used_percent.is_some_and(|p| (p - 42.0).abs() < 1e-6)
    });
    assert!(
        has_official_codex,
        "expected custom home_dir codex telemetry to be read when usage_access_enabled=true, got: {:?}",
        usage_on.quota_windows
    );

    // 次に usage_access_enabled=false に切り替えると Codex テレメトリ読込がスキップされる
    let disable_usage_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "usage_access_enabled": false
        }),
    )
    .await;
    assert!(disable_usage_resp.error.is_none());

    let usage_off_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::USAGE_SUMMARY,
        json!({}),
    )
    .await;
    assert!(usage_off_resp.error.is_none());
    let usage_off: UsageSummaryResult =
        serde_json::from_value(usage_off_resp.result.expect("usage result")).expect("decode usage");
    let still_has_official_codex = usage_off.quota_windows.iter().any(|w| {
        w.provider_id == "acp:codex"
            && w.window_id == "5h"
            && w.used_percent.is_some_and(|p| (p - 42.0).abs() < 1e-6)
    });
    assert!(
        !still_has_official_codex,
        "codex telemetry must be skipped when usage_access_enabled=false"
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
    ollama_task.abort();
}

#[tokio::test]
async fn provider_connection_update_validation_and_disabled_driver_gates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let workspace_dir = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace_dir).expect("mkdir ws");

    let secret_store = Arc::new(InMemorySecretStore::new());
    let options = DaemonOptions {
        secret_store: Some(secret_store),
        ..DaemonOptions::default()
    };
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path().join("daemon-data"),
        heartbeat_interval: Duration::from_secs(30),
    };
    let daemon = start_daemon_with_options(config, Vec::new(), options)
        .await
        .expect("start daemon");
    let http_url = format!("http://{}", daemon.addr);
    let client = reqwest::Client::new();

    // 1. clear_* + 通常値の同時指定は InvalidParams で拒否されること
    for invalid_params in [
        json!({
            "provider_id": "acp:codex",
            "display_name": "My Codex",
            "clear_display_name": true
        }),
        json!({
            "provider_id": "acp:codex",
            "binary_path": "codex-acp",
            "clear_binary_path": true
        }),
        json!({
            "provider_id": "acp:codex",
            "home_dir": workspace_dir.to_string_lossy(),
            "clear_home_dir": true
        }),
        json!({
            "provider_id": "ollama",
            "endpoint_override": "http://127.0.0.1:11434/v1",
            "clear_endpoint_override": true
        }),
        // 種別不適合: PlanCli に endpoint_override、内蔵プロバイダーに binary_path / home_dir
        json!({
            "provider_id": "acp:codex",
            "endpoint_override": "http://127.0.0.1:11434/v1"
        }),
        json!({
            "provider_id": "acp:codex",
            "clear_endpoint_override": true
        }),
        json!({
            "provider_id": "openai",
            "binary_path": "openai-cli"
        }),
        json!({
            "provider_id": "ollama",
            "home_dir": workspace_dir.to_string_lossy()
        }),
        // 相対パス拒否
        json!({
            "provider_id": "acp:codex",
            "home_dir": "relative/codex-home"
        }),
        json!({
            "provider_id": "acp:codex",
            "binary_path": "./codex"
        }),
        // NoneLocalOnly への非ループバック IP 拒否
        json!({
            "provider_id": "ollama",
            "endpoint_override": "http://192.168.1.10:11434/v1"
        }),
    ] {
        let resp = rpc_call(
            &client,
            &http_url,
            &daemon.token,
            rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
            invalid_params.clone(),
        )
        .await;
        let err = resp
            .error
            .unwrap_or_else(|| panic!("expected InvalidParams for {invalid_params}"));
        assert_eq!(
            err.code,
            ErrorCode::InvalidParams,
            "unexpected error for {invalid_params}: {err:?}"
        );
    }

    // 2. カスタム display_name が session.create の既定タイトルへ反映されること
    let ws_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        "workspace.create",
        json!({
            "name": "test-ws",
            "root_path": workspace_dir.to_string_lossy()
        }),
    )
    .await;
    assert!(ws_resp.error.is_none(), "ws create: {:?}", ws_resp.error);
    let workspace_id = ws_resp.result.expect("ws result")["workspace_id"]
        .as_str()
        .expect("workspace_id")
        .to_owned();

    let rename_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "enabled": true,
            "display_name": "Work Codex"
        }),
    )
    .await;
    assert!(rename_resp.error.is_none());

    let create_sess_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        "session.create",
        json!({
            "workspace_id": workspace_id,
            "driver_id": "acp:codex"
        }),
    )
    .await;
    assert!(
        create_sess_resp.error.is_none(),
        "session.create: {:?}",
        create_sess_resp.error
    );
    let created_sess = create_sess_resp.result.expect("session result");
    assert_eq!(
        created_sess["title"].as_str(),
        Some("Work Codex Session"),
        "default session title must reflect custom display_name"
    );
    let session_id = created_sess["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    // 3. 既存セッション作成後にドライバーを無効化 → session.send_turn と session.fork が拒否されること
    let disable_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({
            "provider_id": "acp:codex",
            "enabled": false
        }),
    )
    .await;
    assert!(disable_resp.error.is_none());

    let turn_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        "session.send_turn",
        json!({
            "session_id": session_id,
            "prompt": "hello"
        }),
    )
    .await;
    let turn_err = turn_resp
        .error
        .expect("send_turn must fail when driver is disabled");
    assert_eq!(turn_err.code, ErrorCode::DriverUnavailable);

    let fork_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::SESSION_FORK,
        json!({
            "source_session_id": session_id,
            "target_driver_id": "acp:codex"
        }),
    )
    .await;
    let fork_err = fork_resp
        .error
        .expect("session.fork must fail when target driver is disabled");
    assert_eq!(fork_err.code, ErrorCode::DriverUnavailable);

    daemon.request_shutdown();
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn live_openai_compatible_models_and_update_cli_guards() {
    // 1. ローカル OpenAI-Compatible モックサーバー（/v1/models）を起動
    let compat_router = Router::new().route(
        "/v1/models",
        get(|| async {
            Json(json!({
                "data": [
                    { "id": "local-deepseek-r1" },
                    { "id": "local-qwen3-coder" }
                ]
            }))
        }),
    );
    let compat_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock compat");
    let compat_addr = compat_listener.local_addr().expect("compat local_addr");
    let compat_task = tokio::spawn(async move {
        let _ = axum::serve(compat_listener, compat_router).await;
    });

    let tmp = tempfile::tempdir().expect("tempdir");
    let secret_store = Arc::new(InMemorySecretStore::new());
    let mut options = DaemonOptions {
        secret_store: Some(secret_store),
        ..DaemonOptions::default()
    };
    options.provider_endpoint_overrides.insert(
        "openai-compatible".to_owned(),
        format!("http://127.0.0.1:{}/v1", compat_addr.port()),
    );

    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: tmp.path().join("daemon-data"),
        heartbeat_interval: Duration::from_secs(30),
    };
    let daemon = start_daemon_with_options(config, Vec::new(), options)
        .await
        .expect("start daemon");
    let http_url = format!("http://{}", daemon.addr);
    let client = reqwest::Client::new();

    // 2. API キー設定後に openai-compatible をテストするとライブモデル一覧 + models_source = Live を返す
    let set_key = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::SECRET_SET_PROVIDER_KEY,
        json!({
            "provider_id": "openai-compatible",
            "api_key": "local-test-token"
        }),
    )
    .await;
    assert!(set_key.error.is_none());

    let test_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_TEST,
        json!({ "provider_id": "openai-compatible" }),
    )
    .await;
    assert!(test_resp.error.is_none());
    let test_res: ProviderConnectionTestResult =
        serde_json::from_value(test_resp.result.expect("test result")).expect("decode");
    assert!(test_res.ok);
    assert_eq!(
        test_res.provider.models_source,
        Some(ProviderModelsSource::Live)
    );
    let ids: Vec<&str> = test_res
        .provider
        .available_models
        .iter()
        .map(|m| m.model_id.as_str())
        .collect();
    assert_eq!(ids, vec!["local-deepseek-r1", "local-qwen3-coder"]);

    // 3. provider.connections.update_cli の不正対象拒否（未知 ID / 内蔵 API プロバイダー / 無効化済み CLI）
    let unknown_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE_CLI,
        json!({ "provider_id": "nonexistent-provider" }),
    )
    .await;
    assert_eq!(
        unknown_resp.error.expect("unknown err").code,
        ErrorCode::NotFound
    );

    let builtin_resp = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE_CLI,
        json!({ "provider_id": "openai" }),
    )
    .await;
    assert_eq!(
        builtin_resp.error.expect("builtin err").code,
        ErrorCode::InvalidParams
    );

    let disable_cli = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE,
        json!({ "provider_id": "claude-cli", "enabled": false }),
    )
    .await;
    assert!(disable_cli.error.is_none());

    let disabled_update = rpc_call(
        &client,
        &http_url,
        &daemon.token,
        rpc_methods::PROVIDER_CONNECTIONS_UPDATE_CLI,
        json!({ "provider_id": "claude-cli" }),
    )
    .await;
    assert_eq!(
        disabled_update.error.expect("disabled err").code,
        ErrorCode::InvalidParams
    );

    daemon.request_shutdown();
    let _ = daemon.wait().await;
    compat_task.abort();
}
