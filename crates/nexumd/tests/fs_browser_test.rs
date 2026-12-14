#![forbid(unsafe_code)]
//! `fs.browse_local` RPC の認証保護・一覧・フィルタ・上限・セキュリティ検証テスト。

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use base64::Engine as _;
use nexum_contracts::{
    ErrorCode, FsBrowseEntryKind, FsBrowseLocalResult, FsPreviewImageResult, FsQuickRootKind,
    JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, WorkspaceRecord, rpc_methods,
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

async fn rpc_err_code(
    client: &Client,
    addr: SocketAddr,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> ErrorCode {
    let (status, body) = rpc_raw(client, addr, Some(token), method, params).await;
    assert_eq!(status, StatusCode::OK, "expected JSON-RPC error: {body}");
    let rpc_resp: JsonRpcResponse = serde_json::from_value(body).expect("parse JsonRpcResponse");
    rpc_resp.error.expect("expected RPC error").code
}

#[tokio::test]
async fn fs_preview_image_serves_valid_raster_images_and_blocks_all_security_violations() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_root = tmp.path().join("workspace");
    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(ws_root.join("assets")).expect("create ws assets");
    fs::create_dir_all(&outside_dir).expect("create outside dir");

    // 最小有効ラスタ 4 形式バイナリ（PNG / JPEG / GIF / WebP）
    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    let jpeg_bytes: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
    let gif_bytes: Vec<u8> = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();
    let webp_bytes: Vec<u8> =
        b"RIFF\x10\x00\x00\x00WEBPVP8 \x04\x00\x00\x00\x00\x00\x00\x00".to_vec();

    let png_path = ws_root.join("assets").join("sample.png");
    let jpeg_path = ws_root.join("assets").join("photo.JPG");
    let gif_path = ws_root.join("assets").join("anim.gif");
    let webp_path = ws_root.join("assets").join("banner.webp");
    fs::write(&png_path, &png_bytes).expect("write png");
    fs::write(&jpeg_path, &jpeg_bytes).expect("write jpeg");
    fs::write(&gif_path, &gif_bytes).expect("write gif");
    fs::write(&webp_path, &webp_bytes).expect("write webp");

    // 悪性・不正テストファイル群
    let svg_path = ws_root.join("assets").join("vector.svg");
    fs::write(
        &svg_path,
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
    )
    .expect("write svg");

    let spoofed_svg_as_png = ws_root.join("assets").join("spoofed_svg.png");
    fs::write(&spoofed_svg_as_png, b"<svg><script>alert(1)</script></svg>")
        .expect("write spoofed svg");

    let spoofed_html_as_png = ws_root.join("assets").join("spoofed_html.png");
    fs::write(
        &spoofed_html_as_png,
        b"<!DOCTYPE html><html><body>hi</body></html>",
    )
    .expect("write spoofed html");

    let spoofed_png_as_svg = ws_root.join("assets").join("spoofed.svg");
    fs::write(&spoofed_png_as_svg, &png_bytes).expect("write spoofed png as svg");

    let mismatched_ext = ws_root.join("assets").join("wrong_ext.jpg");
    fs::write(&mismatched_ext, &png_bytes).expect("write wrong ext");

    // 8 MiB + 1 byte の超過 PNG
    let oversized_path = ws_root.join("assets").join("oversized.png");
    let mut oversized = vec![0u8; 8 * 1024 * 1024 + 1];
    oversized[..png_bytes.len()].copy_from_slice(&png_bytes);
    fs::write(&oversized_path, &oversized).expect("write oversized png");

    // 境界外ファイル + シンボリックリンク脱出
    let outside_png = outside_dir.join("secret_outside.png");
    fs::write(&outside_png, &png_bytes).expect("write outside png");

    let symlink_escape = ws_root.join("assets").join("escape_link.png");
    #[cfg(unix)]
    let symlink_created = std::os::unix::fs::symlink(&outside_png, &symlink_escape).is_ok();
    #[cfg(windows)]
    let symlink_created = std::os::windows::fs::symlink_file(&outside_png, &symlink_escape).is_ok();
    #[cfg(not(any(unix, windows)))]
    let symlink_created = false;

    let daemon = start_test_daemon(data_dir.clone()).await;
    let client = Client::new();

    let ws: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(json!({ "root_path": ws_root.to_string_lossy() })),
    )
    .await;

    // 管理 Worktree 内画像（許可対象）
    let wt_dir = data_dir
        .join("worktrees")
        .join(&ws.workspace_id)
        .join("wt1");
    fs::create_dir_all(&wt_dir).expect("create managed worktree dir");
    let wt_png = wt_dir.join("diagram.png");
    fs::write(&wt_png, &png_bytes).expect("write wt png");

    // <data_dir> 直下の秘密 PNG（拒否対象）
    let data_dir_secret_png = data_dir.join("secret.png");
    fs::write(&data_dir_secret_png, &png_bytes).expect("write data_dir secret png");

    // 1. 未認証リクエストは 401
    let (status, _) = rpc_raw(
        &client,
        daemon.addr,
        None,
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws.workspace_id,
            "path": "assets/sample.png",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 2. ラスタ 4 形式の正常取得（相対パス & 絶対パス & file:// ローカル URL & 管理 Worktree）
    for (path_arg, expected_mime, expected_bytes) in [
        ("assets/sample.png".to_owned(), "image/png", &png_bytes),
        (
            url::Url::from_file_path(&png_path)
                .expect("file url")
                .to_string(),
            "image/png",
            &png_bytes,
        ),
        (
            jpeg_path.to_string_lossy().into_owned(),
            "image/jpeg",
            &jpeg_bytes,
        ),
        (
            gif_path.to_string_lossy().into_owned(),
            "image/gif",
            &gif_bytes,
        ),
        (
            webp_path.to_string_lossy().into_owned(),
            "image/webp",
            &webp_bytes,
        ),
        (
            wt_png.to_string_lossy().into_owned(),
            "image/png",
            &png_bytes,
        ),
    ] {
        let res: FsPreviewImageResult = rpc_ok(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::FS_PREVIEW_IMAGE,
            Some(json!({
                "workspace_id": ws.workspace_id,
                "path": path_arg,
            })),
        )
        .await;
        assert_eq!(res.mime_type, expected_mime);
        assert_eq!(res.byte_length, expected_bytes.len() as u64);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&res.data_base64)
            .expect("decode base64");
        assert_eq!(&decoded, expected_bytes);
    }

    // 3. SVG・拡張子偽装・8 MiB 超過・ディレクトリは InvalidParams で拒否
    for bad_target in [
        svg_path.to_string_lossy().into_owned(),
        spoofed_svg_as_png.to_string_lossy().into_owned(),
        spoofed_html_as_png.to_string_lossy().into_owned(),
        spoofed_png_as_svg.to_string_lossy().into_owned(),
        mismatched_ext.to_string_lossy().into_owned(),
        oversized_path.to_string_lossy().into_owned(),
        ws_root.join("assets").to_string_lossy().into_owned(),
    ] {
        let code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::FS_PREVIEW_IMAGE,
            Some(json!({
                "workspace_id": ws.workspace_id,
                "path": bad_target,
            })),
        )
        .await;
        assert_eq!(
            code,
            ErrorCode::InvalidParams,
            "expected InvalidParams for {bad_target}"
        );
    }

    // 4. 境界外・.. トラバーサル・UNC・file:// リモートホスト・<data_dir> 秘密ファイルは PermissionDenied で拒否
    let mut denied_targets = vec![
        outside_png.to_string_lossy().into_owned(),
        "../outside/secret_outside.png".to_owned(),
        "file://evil.example/share/pic.png".to_owned(),
        r"\\server\share\pic.png".to_owned(),
        "//server/share/pic.png".to_owned(),
        data_dir.join("daemon.token").to_string_lossy().into_owned(),
        data_dir.join("state.db").to_string_lossy().into_owned(),
        data_dir_secret_png.to_string_lossy().into_owned(),
    ];
    if symlink_created {
        denied_targets.push(symlink_escape.to_string_lossy().into_owned());
    }

    for denied_path in denied_targets {
        let code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::FS_PREVIEW_IMAGE,
            Some(json!({
                "workspace_id": ws.workspace_id,
                "path": denied_path,
            })),
        )
        .await;
        assert_eq!(
            code,
            ErrorCode::PermissionDenied,
            "expected PermissionDenied for {denied_path}"
        );
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

async fn insert_test_session(
    data_dir: &Path,
    session_id: &str,
    workspace_id: &str,
    working_dir: &Path,
) {
    let db_path = data_dir.join("state.db");
    let db_url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
    let pool = sqlx::SqlitePool::connect(&db_url)
        .await
        .expect("connect state.db");
    let target_json = serde_json::to_string(&nexum_contracts::ExecutionTarget::Local {
        working_dir: working_dir.to_string_lossy().into_owned(),
    })
    .expect("serialize target");
    sqlx::query(
        "INSERT INTO sessions \
         (session_id, workspace_id, driver_id, title, status, target_json, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 'test-driver', ?3, 'idle', ?4, 1000, 1000)",
    )
    .bind(session_id)
    .bind(workspace_id)
    .bind(format!("Session {session_id}"))
    .bind(target_json)
    .execute(&pool)
    .await
    .expect("insert test session");
    pool.close().await;
}

#[tokio::test]
async fn fs_preview_image_enforces_session_attachment_sibling_worktree_url_riff_and_dir_symlink_boundaries()
 {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_root = tmp.path().join("workspace");
    let ws_sibling = tmp.path().join("workspace-secret");
    let ws2_root = tmp.path().join("workspace_two");
    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(ws_root.join("assets")).expect("create ws assets");
    fs::create_dir_all(&ws_sibling).expect("create sibling dir");
    fs::create_dir_all(&ws2_root).expect("create ws2 root");
    fs::create_dir_all(&outside_dir).expect("create outside dir");

    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    let ws_png = ws_root.join("assets").join("sample.png");
    let sibling_png = ws_sibling.join("secret.png");
    let outside_png = outside_dir.join("secret_outside.png");
    let fake_riff_webp = ws_root.join("assets").join("fake_wav.webp");
    fs::write(&ws_png, &png_bytes).expect("write ws png");
    fs::write(&sibling_png, &png_bytes).expect("write sibling png");
    fs::write(&outside_png, &png_bytes).expect("write outside png");
    fs::write(
        &fake_riff_webp,
        b"RIFF\x10\x00\x00\x00WAVEfmt \x10\x00\x00\x00",
    )
    .expect("write fake wav webp");

    // 途中ディレクトリ symlink 脱出（Unix は必須成功、Windows は権限有無で安全分岐）
    let dir_link = ws_root.join("assets").join("dir_link");
    #[cfg(unix)]
    let dir_symlink_created = {
        std::os::unix::fs::symlink(&outside_dir, &dir_link).expect("create unix dir symlink");
        true
    };
    #[cfg(windows)]
    let dir_symlink_created = std::os::windows::fs::symlink_dir(&outside_dir, &dir_link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let dir_symlink_created = false;

    let daemon = start_test_daemon(data_dir.clone()).await;
    let client = Client::new();

    let ws1: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(json!({ "root_path": ws_root.to_string_lossy() })),
    )
    .await;
    let ws2: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        "workspace.create",
        Some(json!({ "root_path": ws2_root.to_string_lossy() })),
    )
    .await;

    // 同一 WS のプレフィックス衝突セッション（sid_a vs sid_a_2）と別 WS のセッションを作成
    insert_test_session(&data_dir, "sid_a", &ws1.workspace_id, &ws_root).await;
    insert_test_session(&data_dir, "sid_a_2", &ws1.workspace_id, &ws_root).await;
    insert_test_session(&data_dir, "sid_other_ws", &ws2.workspace_id, &ws2_root).await;

    // 1. セッション添付領域の境界検証
    let att_a_dir = data_dir.join("attachments").join("sid_a");
    let att_a2_dir = data_dir.join("attachments").join("sid_a_2");
    fs::create_dir_all(&att_a_dir).expect("create att sid_a");
    fs::create_dir_all(&att_a2_dir).expect("create att sid_a_2");
    let att_a_png = att_a_dir.join("a.png");
    let att_a2_png = att_a2_dir.join("b.png");
    fs::write(&att_a_png, &png_bytes).expect("write att a.png");
    fs::write(&att_a2_png, &png_bytes).expect("write att b.png");

    // 自セッション添付画像は成功
    let att_ok: FsPreviewImageResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "session_id": "sid_a",
            "path": att_a_png.to_string_lossy(),
        })),
    )
    .await;
    assert_eq!(att_ok.mime_type, "image/png");
    assert_eq!(att_ok.byte_length, png_bytes.len() as u64);

    // session_id 未指定・別 session_id（プレフィックス一致 sid_a vs sid_a_2 含む）・別 WS の session_id はすべて PermissionDenied
    for (sid_opt, target_path, label) in [
        (None, &att_a_png, "omitted session_id"),
        (
            Some("sid_a_2"),
            &att_a_png,
            "different session_id accessing sid_a",
        ),
        (
            Some("sid_a"),
            &att_a2_png,
            "prefix-matching sid_a accessing sid_a_2",
        ),
        (
            Some("sid_other_ws"),
            &att_a_png,
            "other workspace session_id",
        ),
    ] {
        let mut payload = json!({
            "workspace_id": ws1.workspace_id,
            "path": target_path.to_string_lossy(),
        });
        if let Some(sid) = sid_opt {
            payload["session_id"] = json!(sid);
        }
        let code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::FS_PREVIEW_IMAGE,
            Some(payload),
        )
        .await;
        assert_eq!(
            code,
            ErrorCode::PermissionDenied,
            "expected PermissionDenied for {label}"
        );
    }

    // 2. 兄弟プレフィックス衝突（<tmp>/workspace 許可に対し <tmp>/workspace-secret/secret.png は PermissionDenied）
    let sibling_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "path": sibling_png.to_string_lossy(),
        })),
    )
    .await;
    assert_eq!(sibling_code, ErrorCode::PermissionDenied);

    // 3. 別ワークスペースの管理 Worktree（<data_dir>/worktrees/<ws2>/wt1/a.png は ws1 から PermissionDenied）
    let other_wt_dir = data_dir
        .join("worktrees")
        .join(&ws2.workspace_id)
        .join("wt1");
    fs::create_dir_all(&other_wt_dir).expect("create other ws worktree");
    let other_wt_png = other_wt_dir.join("a.png");
    fs::write(&other_wt_png, &png_bytes).expect("write other ws wt png");
    let other_wt_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "path": other_wt_png.to_string_lossy(),
        })),
    )
    .await;
    assert_eq!(other_wt_code, ErrorCode::PermissionDenied);

    // 4. file://localhost/... 正常系、file://127.0.0.1/c$/... 拒否、パーセントエンコード拒否、NTFS ADS 拒否
    let mut localhost_url = url::Url::from_file_path(&ws_png).expect("file url");
    localhost_url
        .set_host(Some("localhost"))
        .expect("set localhost host");
    let localhost_res: FsPreviewImageResult = rpc_ok(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "path": localhost_url.to_string(),
        })),
    )
    .await;
    assert_eq!(localhost_res.mime_type, "image/png");

    let base_assets_url = url::Url::from_file_path(ws_root.join("assets"))
        .expect("assets file url")
        .to_string();
    for (bad_url, expected_code) in [
        (
            "file://127.0.0.1/c$/secret.png".to_owned(),
            ErrorCode::PermissionDenied,
        ),
        (
            format!("{base_assets_url}/%2e%2e/assets/sample.png"),
            ErrorCode::PermissionDenied,
        ),
        (
            format!("{base_assets_url}%2fsample.png"),
            ErrorCode::PermissionDenied,
        ),
        (
            format!("{base_assets_url}%5csample.png"),
            ErrorCode::PermissionDenied,
        ),
        (
            format!("{base_assets_url}/sample%00.png"),
            ErrorCode::InvalidParams,
        ),
        (
            "assets/a.txt:stream.png".to_owned(),
            ErrorCode::PermissionDenied,
        ),
    ] {
        let code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::FS_PREVIEW_IMAGE,
            Some(json!({
                "workspace_id": ws1.workspace_id,
                "path": bad_url,
            })),
        )
        .await;
        assert_eq!(code, expected_code, "unexpected error code for {bad_url}");
    }

    // 5. RIFF...WAVEfmt （非 WebP RIFF の .webp 偽装）拒否
    let riff_code = rpc_err_code(
        &client,
        daemon.addr,
        &daemon.token,
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "path": fake_riff_webp.to_string_lossy(),
        })),
    )
    .await;
    assert_eq!(riff_code, ErrorCode::InvalidParams);

    // 6. 途中ディレクトリ symlink 脱出（ws_root/assets/dir_link -> outside_dir）拒否
    if dir_symlink_created {
        let symlink_dir_code = rpc_err_code(
            &client,
            daemon.addr,
            &daemon.token,
            rpc_methods::FS_PREVIEW_IMAGE,
            Some(json!({
                "workspace_id": ws1.workspace_id,
                "path": "assets/dir_link/secret_outside.png",
            })),
        )
        .await;
        assert_eq!(symlink_dir_code, ErrorCode::PermissionDenied);
    }

    // 存在しないファイルの NotFound エラー文言に "file not found" が含まれ \\?\ が混入しないこと
    let (nf_status, nf_body) = rpc_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        rpc_methods::FS_PREVIEW_IMAGE,
        Some(json!({
            "workspace_id": ws1.workspace_id,
            "path": "assets/does_not_exist.png",
        })),
    )
    .await;
    assert_eq!(nf_status, StatusCode::OK);
    let nf_resp: JsonRpcResponse = serde_json::from_value(nf_body).expect("parse JsonRpcResponse");
    let nf_err = nf_resp.error.expect("expected NotFound error");
    assert_eq!(nf_err.code, ErrorCode::NotFound);
    assert!(
        nf_err.message.contains("file not found"),
        "expected 'file not found' in message, got: {}",
        nf_err.message
    );
    assert!(
        !nf_err.message.contains(r"\\?\"),
        "windows verbatim prefix must not leak in message: {}",
        nf_err.message
    );

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}
