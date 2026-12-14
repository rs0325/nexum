#![forbid(unsafe_code)]
//! `fs.browse_local` RPC の認証保護・一覧・フィルタ・上限・セキュリティ検証テスト。

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use nexum_contracts::{
    ErrorCode, FsBrowseEntryKind, FsBrowseLocalResult, FsQuickRootKind, JSONRPC_VERSION,
    JsonRpcRequest, JsonRpcResponse, WorkspaceRecord,
};
use nexum_core::secrets::{SecretStore, SecretStoreError, SecretString};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;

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

async fn start_test_daemon(data_dir: PathBuf) -> RunningDaemon {
    let options = DaemonOptions {
        secret_store: Some(Arc::new(InMemorySecretStore::new()) as Arc<dyn SecretStore>),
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
        .expect("start test daemon")
}

async fn rpc_raw(
    client: &Client,
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    params: Option<Value>,
) -> (StatusCode, Value) {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params,
    };
    let mut builder = client
        .post(format!("http://{addr}/api/rpc"))
        .header("content-type", "application/json");
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    let resp = builder.json(&req).send().await.expect("send rpc");
    let status = resp.status();
    let body: Value = resp.json().await.expect("parse json");
    (status, body)
}

async fn rpc_ok<T: DeserializeOwned>(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> T {
    let (status, body) = rpc_raw(client, addr, Some(token), method, params).await;
    assert_eq!(status, StatusCode::OK, "rpc {method} HTTP error: {body}");
    let rpc_resp: JsonRpcResponse = serde_json::from_value(body).expect("parse JsonRpcResponse");
    assert!(
        rpc_resp.error.is_none(),
        "rpc {method} returned error: {:?}",
        rpc_resp.error
    );
    serde_json::from_value(rpc_resp.result.expect("missing result")).expect("deserialize result")
}

#[tokio::test]
async fn fs_browse_local_rejects_unauthenticated_requests_with_401() {
    let tmp = TempDir::new().expect("tempdir");
    let daemon = start_test_daemon(tmp.path().join("data")).await;
    let client = Client::new();

    let (status, body) = rpc_raw(&client, daemon.addr, None, "fs.browse_local", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let rpc_resp: JsonRpcResponse = serde_json::from_value(body).expect("parse JsonRpcResponse");
    assert_eq!(
        rpc_resp.error.expect("error expected").code,
        ErrorCode::Unauthorized
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn fs_browse_local_lists_filters_truncates_navigates_and_blocks_unsafe_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let browse_root = tmp.path().join("browse-sample");
    let sub_b = browse_root.join("beta_dir");
    let sub_a = browse_root.join("Alpha_dir");
    let hidden_dir = browse_root.join(".hidden_dir");
    fs::create_dir_all(&sub_b).expect("create beta_dir");
    fs::create_dir_all(&sub_a).expect("create Alpha_dir");
    fs::create_dir_all(&hidden_dir).expect("create .hidden_dir");

    let sqlite_file = browse_root.join("state.sqlite");
    let db_file = browse_root.join("archive.DB");
    let txt_file = browse_root.join("notes.txt");
    let hidden_file = browse_root.join(".env.local");
    fs::write(&sqlite_file, "dummy").expect("write sqlite");
    fs::write(&db_file, "dummy").expect("write db");
    fs::write(&txt_file, "dummy").expect("write txt");
    fs::write(&hidden_file, "dummy").expect("write hidden");

    // 壊れた symlink（Unix および Windows 権限がある環境でのみ作成してスキップ動作を検証）
    let broken_link = browse_root.join("broken_symlink");
    let missing_target = browse_root.join("nonexistent_symlink_target");
    #[cfg(unix)]
    let broken_link_created = std::os::unix::fs::symlink(&missing_target, &broken_link).is_ok();
    #[cfg(windows)]
    let broken_link_created =
        std::os::windows::fs::symlink_file(&missing_target, &broken_link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let broken_link_created = false;

    // 500 件上限超過テスト用ディレクトリ（520 ファイル作成）
    let many_dir = tmp.path().join("many-files");
    fs::create_dir_all(&many_dir).expect("create many_dir");
    for idx in 0..520u32 {
        fs::write(many_dir.join(format!("item_{idx:04}.txt")), "x").expect("write item");
    }

    let daemon = start_test_daemon(tmp.path().join("data")).await;
    let client = Client::new();

    // ワークスペース登録して quick_roots に反映されることも確認
    let ws: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(json!({ "root_path": browse_root.to_string_lossy() })),
    )
    .await;

    // 1. include_files = false, include_hidden = false → ディレクトリのみ・隠し除外・大文字小文字非依存昇順
    let dirs_only: FsBrowseLocalResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "fs.browse_local",
        Some(json!({
            "path": browse_root.to_string_lossy(),
            "include_files": false,
            "include_hidden": false,
        })),
    )
    .await;
    assert!(!dirs_only.truncated);
    assert!(dirs_only.parent_path.is_some());
    let dir_names: Vec<&str> = dirs_only.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(dir_names, vec!["Alpha_dir", "beta_dir"]);
    assert!(
        dirs_only
            .entries
            .iter()
            .all(|e| e.kind == FsBrowseEntryKind::Directory && !e.is_hidden)
    );
    // quick_roots に Home および登録済みワークスペースが含まれること
    assert!(
        dirs_only
            .quick_roots
            .iter()
            .any(|r| r.kind == FsQuickRootKind::Home)
    );
    assert!(dirs_only.quick_roots.iter().any(|r| r.label == ws.name));

    // 2. include_files = true, include_hidden = true → ディレクトリ優先→ファイル順・隠し含む
    let all_entries: FsBrowseLocalResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "fs.browse_local",
        Some(json!({
            "path": browse_root.to_string_lossy(),
            "include_files": true,
            "include_hidden": true,
        })),
    )
    .await;
    let all_names: Vec<&str> = all_entries
        .entries
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(
        all_names,
        vec![
            ".hidden_dir",
            "Alpha_dir",
            "beta_dir",
            ".env.local",
            "archive.DB",
            "notes.txt",
            "state.sqlite",
        ]
    );
    if broken_link_created {
        assert!(
            !all_names.contains(&"broken_symlink"),
            "broken symlink must be safely skipped"
        );
    }

    // 3. extensions フィルタ（先頭 `.` 除去・大文字小文字非依存）
    let filtered: FsBrowseLocalResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "fs.browse_local",
        Some(json!({
            "path": browse_root.to_string_lossy(),
            "include_files": true,
            "include_hidden": false,
            "extensions": [".sqlite", "DB"],
        })),
    )
    .await;
    let filtered_files: Vec<&str> = filtered
        .entries
        .iter()
        .filter(|e| e.kind == FsBrowseEntryKind::File)
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(filtered_files, vec!["archive.DB", "state.sqlite"]);

    // 4. 既存ファイルパス指定時は親ディレクトリを一覧化
    let from_file: FsBrowseLocalResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "fs.browse_local",
        Some(json!({
            "path": sqlite_file.to_string_lossy(),
            "include_files": false,
        })),
    )
    .await;
    assert_eq!(from_file.current_path, dirs_only.current_path);

    // 5. 500 件超過時の truncated = true
    let truncated_res: FsBrowseLocalResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "fs.browse_local",
        Some(json!({
            "path": many_dir.to_string_lossy(),
            "include_files": true,
        })),
    )
    .await;
    assert_eq!(truncated_res.entries.len(), 500);
    assert!(truncated_res.truncated);

    // 6. ルートディレクトリでの parent_path == None 検証
    let root_dir = Path::new(&dirs_only.current_path)
        .ancestors()
        .last()
        .expect("root ancestor");
    let root_res: FsBrowseLocalResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "fs.browse_local",
        Some(json!({
            "path": root_dir.to_string_lossy(),
            "include_files": false,
            "limit": 1,
        })),
    )
    .await;
    assert!(
        root_res.parent_path.is_none(),
        "root directory {} must have parent_path == None, got {:?}",
        root_res.current_path,
        root_res.parent_path
    );

    // 7. セキュリティ拒否テスト: UNC・デバイス名前空間・予約デバイス名・NUL バイト・制御文字
    let denied_paths = [
        (r"\\server\share", ErrorCode::PathDenied),
        ("//server/share", ErrorCode::PathDenied),
        (r"\\.\COM1", ErrorCode::PathDenied),
        (r"\\?\C:\foo", ErrorCode::PathDenied),
        ("CON", ErrorCode::PathDenied),
        ("CON ", ErrorCode::PathDenied),
        ("CON .txt", ErrorCode::PathDenied),
        ("CON:$DATA", ErrorCode::PathDenied),
        ("bad\0path", ErrorCode::InvalidParams),
        ("bad\npath", ErrorCode::InvalidParams),
        ("bad\x07path", ErrorCode::InvalidParams),
    ];
    for (bad_path, expected_code) in denied_paths {
        let (status, body) = rpc_raw(
            &client,
            daemon.addr,
            Some(&daemon.token),
            "fs.browse_local",
            Some(json!({ "path": bad_path })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "expected JSON-RPC error for {bad_path:?}"
        );
        let rpc_resp: JsonRpcResponse =
            serde_json::from_value(body).expect("parse JsonRpcResponse");
        let err = rpc_resp
            .error
            .unwrap_or_else(|| panic!("expected error for {bad_path:?}"));
        assert_eq!(
            err.code, expected_code,
            "unexpected error code for {bad_path:?}: {err:?}"
        );
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}
