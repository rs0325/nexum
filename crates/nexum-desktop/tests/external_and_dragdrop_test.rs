use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use std::path::Path;

use nexum_desktop::drag_drop::{
    DROPPED_PATH_TTL, DesktopDroppedEntry, DesktopDroppedFileContent, DesktopFileDropPayload,
    DesktopFileDropPhase, MAX_CONCURRENT_DROPPED_FILE_READS, MAX_DROPPED_FILE_BYTES,
    MAX_RECENT_DROPPED_PATHS, RecentDroppedPaths, encode_base64, guess_mime_type,
    inspect_drag_enter_entries, physical_to_logical, read_dropped_file_at,
};
use nexum_desktop::external_open::{
    DetectedEditorInfo, EditorKind, build_editor_args, detect_editors,
    resolve_and_validate_workspace_path, resolve_linux_reveal_dir, validate_external_url,
    validate_local_html_path, validate_raw_path, validate_resolved_path, validate_scope_id,
};
use nexum_desktop::window::{build_file_drop_push_script, build_initialization_script};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("nexum-ext-dnd-test-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn editor_kind_json_matches_env_d_ts_contract() {
    let cases = [
        (EditorKind::VsCode, "\"vscode\""),
        (EditorKind::IntellijIdea, "\"intellij\""),
        (EditorKind::Cursor, "\"cursor\""),
        (EditorKind::Zed, "\"zed\""),
    ];

    for (kind, expected_json) in cases {
        let serialized = serde_json::to_string(&kind).expect("serialize EditorKind");
        assert_eq!(serialized, expected_json);
        let decoded: EditorKind = serde_json::from_str(expected_json).expect("deserialize");
        assert_eq!(decoded, kind);
    }

    // 任意の実行ファイル名や旧命名はデシリアライズ段階で完全拒否される。
    for invalid in [
        "\"vs_code\"",
        "\"intellij_idea\"",
        "\"cmd.exe\"",
        "\"/bin/sh\"",
        "\"powershell\"",
    ] {
        assert!(
            serde_json::from_str::<EditorKind>(invalid).is_err(),
            "must reject invalid editor kind {invalid}"
        );
    }
}

#[test]
fn detected_editor_info_serializes_in_camel_case_and_detect_returns_all_four() {
    let editors = detect_editors();
    assert_eq!(editors.len(), 4);
    assert_eq!(editors[0].kind, EditorKind::VsCode);
    assert_eq!(editors[1].kind, EditorKind::IntellijIdea);
    assert_eq!(editors[2].kind, EditorKind::Cursor);
    assert_eq!(editors[3].kind, EditorKind::Zed);

    let info = DetectedEditorInfo {
        kind: EditorKind::VsCode,
        display_name: "VS Code".to_owned(),
        available: true,
        shortcut_hint: Some("Ctrl+O".to_owned()),
    };
    let json = serde_json::to_value(&info).expect("serialize DetectedEditorInfo");
    assert_eq!(json["kind"], "vscode");
    assert_eq!(json["displayName"], "VS Code");
    assert_eq!(json["available"], true);
    assert_eq!(json["shortcutHint"], "Ctrl+O");

    let info_no_hint = DetectedEditorInfo {
        kind: EditorKind::IntellijIdea,
        display_name: "IntelliJ IDEA".to_owned(),
        available: false,
        shortcut_hint: None,
    };
    let json_no_hint = serde_json::to_value(&info_no_hint).expect("serialize without hint");
    assert!(json_no_hint.get("shortcutHint").is_none());
}

#[test]
fn build_editor_args_formats_fixed_arrays_and_rejects_leading_dash() {
    assert_eq!(
        build_editor_args(
            EditorKind::VsCode,
            "/repo/src/main.rs",
            false,
            Some(42),
            None
        )
        .expect("vscode line"),
        vec!["--goto", "/repo/src/main.rs:42"]
    );
    assert_eq!(
        build_editor_args(
            EditorKind::Cursor,
            "/repo/src/main.rs",
            false,
            Some(42),
            Some(7)
        )
        .expect("cursor line+col"),
        vec!["--goto", "/repo/src/main.rs:42:7"]
    );
    assert_eq!(
        build_editor_args(EditorKind::VsCode, "/repo", true, Some(10), Some(2))
            .expect("vscode dir ignores line"),
        vec!["/repo"]
    );
    assert_eq!(
        build_editor_args(
            EditorKind::IntellijIdea,
            "/repo/src/main.rs",
            false,
            Some(15),
            None
        )
        .expect("intellij line"),
        vec!["--line", "15", "/repo/src/main.rs"]
    );
    assert_eq!(
        build_editor_args(
            EditorKind::IntellijIdea,
            "/repo/src/main.rs",
            false,
            Some(15),
            Some(4)
        )
        .expect("intellij line+col"),
        vec!["--line", "15", "--column", "4", "/repo/src/main.rs"]
    );
    assert_eq!(
        build_editor_args(EditorKind::IntellijIdea, "/repo", true, None, None)
            .expect("intellij dir"),
        vec!["/repo"]
    );
    assert_eq!(
        build_editor_args(
            EditorKind::Zed,
            "/repo/src/main.rs",
            false,
            Some(9),
            Some(3)
        )
        .expect("zed line+col"),
        vec!["/repo/src/main.rs:9:3"]
    );

    assert!(build_editor_args(EditorKind::VsCode, "-evil", false, None, None).is_err());
    assert!(build_editor_args(EditorKind::IntellijIdea, "", false, None, None).is_err());
}

#[test]
fn validate_external_url_allows_only_safe_http_and_https() {
    let ok_https =
        validate_external_url("https://example.com/docs/guide?tab=1#top").expect("valid https");
    assert_eq!(ok_https, "https://example.com/docs/guide?tab=1#top");

    let ok_http = validate_external_url("http://127.0.0.1:8080/preview").expect("valid http");
    assert_eq!(ok_http, "http://127.0.0.1:8080/preview");

    let denied = [
        "",
        "   ",
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "file:///etc/passwd",
        "file:///C:/Windows/System32/cmd.exe",
        "data:text/html,<script>alert(1)</script>",
        "smb://fileserver/share/payload.exe",
        "ftp://example.com/file.zip",
        "ms-msdt:/id%20PCWDiagnostic",
        "search-ms:query=test",
        "https://user:pass@example.com/secret",
        "https://user@example.com/secret",
        "http://:pass@example.com/secret",
        "https://example.com/path\nnewline",
        "https://example.com/path\r\ncrlf",
        "https://example.com/path\0nul",
        "https://example.com/has space",
        "https:///no-host",
        "http:example.com",
        "https:example.com/path",
        "HTTP:example.com",
    ];

    for raw in denied {
        assert!(
            validate_external_url(raw).is_err(),
            "must reject external URL: {raw:?}"
        );
    }
}

#[test]
fn validate_raw_path_blocks_injection_unc_ads_and_reserved_devices() {
    let denied = [
        "",
        "   ",
        "foo\0bar",
        "foo\nbar",
        "foo\"bar",
        "-flag.txt",
        "  --option",
        "file:///etc/passwd",
        "FILE:///C:/test.txt",
        r"\\server\share\file.txt",
        "//server/share/file.txt",
        r"\\.\PhysicalDrive0",
        r"\\?\C:\Windows\win.ini",
        r"C:\workspace\file.txt:secret",
        "/tmp/file.txt:stream",
        "CON",
        "NUL",
        "AUX.txt",
        "COM1",
        "LPT9",
        r"C:\tmp\con.txt",
        "/tmp/PRN",
    ];

    for raw in denied {
        assert!(
            validate_raw_path(raw).is_err(),
            "must reject dangerous raw path: {raw:?}"
        );
    }

    assert!(validate_scope_id("ws-123", "workspaceId").is_ok());
    assert!(validate_scope_id("", "workspaceId").is_err());
    assert!(validate_scope_id("../evil", "workspaceId").is_err());
    assert!(validate_scope_id("ws/sub", "workspaceId").is_err());
    assert!(validate_scope_id("ws\0id", "workspaceId").is_err());
}

#[test]
fn resolve_and_validate_workspace_path_enforces_workspace_session_worktree_and_data_dir_boundaries()
{
    let parent = TempDirGuard::new("ws-parent");
    let workspace = parent.path.join("workspace");
    let sibling_secret = parent.path.join("workspace-secret");
    let outside = TempDirGuard::new("outside-ws");
    let data_dir = TempDirGuard::new("data");

    let session_sub = workspace.join("packages").join("app");
    let own_wt = data_dir.path.join("worktrees").join("ws-alpha");
    let own_wt_branch = own_wt.join("feat-1");
    let other_wt = data_dir.path.join("worktrees").join("ws-beta");
    let attachments_dir = data_dir.path.join("attachments");

    fs::create_dir_all(&session_sub).expect("create session subdir");
    fs::create_dir_all(&sibling_secret).expect("create sibling secret dir");
    fs::create_dir_all(&own_wt_branch).expect("create own worktree");
    fs::create_dir_all(&other_wt).expect("create other worktree");
    fs::create_dir_all(&attachments_dir).expect("create attachments dir");

    let text_file = workspace.join("notes.txt");
    let session_file = session_sub.join("index.ts");
    let html_file = workspace.join("report.html");
    let htm_file = workspace.join("SUMMARY.HTM");
    let html_dir = workspace.join("dir.html");
    let exe_file = workspace.join("tool.exe");
    let sibling_file = sibling_secret.join("leak.txt");
    let outside_file = outside.path.join("evil.html");
    let own_wt_file = own_wt_branch.join("patch.rs");
    let own_wt_html = own_wt_branch.join("preview.html");
    let other_wt_file = other_wt.join("other.rs");
    let secret_token = data_dir.path.join("daemon.token");
    let secret_html = data_dir.path.join("secret.html");
    let attachment_file = attachments_dir.join("upload.png");

    fs::write(&text_file, "hello").expect("write notes.txt");
    fs::write(&session_file, "export {}").expect("write index.ts");
    fs::write(&html_file, "<h1>ok</h1>").expect("write report.html");
    fs::write(&htm_file, "<h1>ok</h1>").expect("write SUMMARY.HTM");
    fs::create_dir_all(&html_dir).expect("create dir.html");
    fs::write(&exe_file, "MZ").expect("write tool.exe");
    fs::write(&sibling_file, "secret").expect("write sibling leak.txt");
    fs::write(&outside_file, "<h1>evil</h1>").expect("write outside evil.html");
    fs::write(&own_wt_file, "fn main() {}").expect("write own wt file");
    fs::write(&own_wt_html, "<p>wt</p>").expect("write own wt html");
    fs::write(&other_wt_file, "fn other() {}").expect("write other wt file");
    fs::write(&secret_token, "super-secret-token").expect("write daemon.token");
    fs::write(&secret_html, "<p>secret</p>").expect("write secret.html");
    fs::write(&attachment_file, b"PNG").expect("write attachment");

    // 1. 登録済み WS 配下の絶対パス・相対パス・session_working_dir 配下・自 WS 管理 Worktree は許可。
    assert!(
        resolve_and_validate_workspace_path(
            text_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        resolve_and_validate_workspace_path(
            "notes.txt",
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        resolve_and_validate_workspace_path(
            "index.ts",
            "ws-alpha",
            &workspace,
            Some(&session_sub),
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        resolve_and_validate_workspace_path(
            own_wt_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        resolve_and_validate_workspace_path(
            "patch.rs",
            "ws-alpha",
            &workspace,
            Some(&own_wt_branch),
            &data_dir.path,
        )
        .is_ok()
    );

    // 2. 未登録パス（WS 外）・兄弟プレフィックス衝突・他 WS Worktree・<data_dir> 秘密はすべて拒否。
    assert!(
        resolve_and_validate_workspace_path(
            outside_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "outside workspace path must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            sibling_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "sibling prefix workspace-secret must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            "../workspace-secret/leak.txt",
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "relative traversal to sibling prefix must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            other_wt_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "other workspace worktree must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            secret_token.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "data_dir/daemon.token must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            attachment_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "data_dir/attachments/* must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            data_dir.path.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err(),
        "data_dir root must be rejected"
    );

    // 3. 境界外 session_working_dir は拒否。
    assert!(
        resolve_and_validate_workspace_path(
            "evil.html",
            "ws-alpha",
            &workspace,
            Some(&outside.path),
            &data_dir.path,
        )
        .is_err(),
        "out-of-boundary session_working_dir must be rejected"
    );
    assert!(
        resolve_and_validate_workspace_path(
            "other.rs",
            "ws-alpha",
            &workspace,
            Some(&other_wt),
            &data_dir.path,
        )
        .is_err(),
        "other workspace worktree as session_working_dir must be rejected"
    );

    // 4. data_dir の canonicalize 失敗時はフェイルクローズで拒否。
    let missing_data_dir = data_dir.path.join("does-not-exist-dir");
    assert!(
        resolve_and_validate_workspace_path(
            "notes.txt",
            "ws-alpha",
            &workspace,
            None,
            &missing_data_dir,
        )
        .is_err(),
        "missing data_dir must fail closed"
    );

    // 5. ローカル HTML 起動は境界内の .html / .htm 通常ファイルのみ許可。
    assert!(
        validate_local_html_path(
            html_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        validate_local_html_path(
            htm_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        validate_local_html_path(
            own_wt_html.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_ok()
    );
    assert!(
        validate_local_html_path(
            text_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err()
    );
    assert!(
        validate_local_html_path(
            exe_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err()
    );
    assert!(
        validate_local_html_path(
            html_dir.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err()
    );
    assert!(
        validate_local_html_path(
            secret_html.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err()
    );
    assert!(
        validate_local_html_path(
            outside_file.to_str().unwrap(),
            "ws-alpha",
            &workspace,
            None,
            &data_dir.path,
        )
        .is_err()
    );

    // 6. Linux 向け reveal ディレクトリ解決はファイルを必ず親ディレクトリへ変換し、非ディレクトリ直渡しを防ぐ。
    let resolved_for_file = resolve_linux_reveal_dir(&text_file).expect("resolve file parent");
    assert_eq!(resolved_for_file, workspace);
    let resolved_for_dir = resolve_linux_reveal_dir(&workspace).expect("resolve dir");
    assert_eq!(resolved_for_dir, workspace);

    // 7. シンボリックリンクで <data_dir> 内秘密ファイルや非 HTML ファイルを指す場合は解決後検証で拒否。
    let link_to_secret = workspace.join("escape.html");
    #[cfg(unix)]
    let symlink_created = std::os::unix::fs::symlink(&secret_token, &link_to_secret).is_ok();
    #[cfg(windows)]
    let symlink_created =
        std::os::windows::fs::symlink_file(&secret_token, &link_to_secret).is_ok();

    if symlink_created {
        assert!(
            resolve_and_validate_workspace_path(
                link_to_secret.to_str().unwrap(),
                "ws-alpha",
                &workspace,
                None,
                &data_dir.path,
            )
            .is_err(),
            "symlink escaping into data_dir must be rejected"
        );
        assert!(
            validate_local_html_path(
                link_to_secret.to_str().unwrap(),
                "ws-alpha",
                &workspace,
                None,
                &data_dir.path,
            )
            .is_err(),
            "HTML symlink pointing to non-HTML / data_dir must be rejected"
        );
    }
}

#[test]
fn validate_resolved_path_rejects_post_canonicalize_unc_device_ads_and_reserved_names() {
    let denied = [
        r"\\server\share\file.txt",
        r"\\?\UNC\server\share\file.txt",
        "//server/share/file.txt",
        r"\\.\PhysicalDrive0",
        r"C:\workspace\file.txt:secret",
        "/tmp/file.txt:stream",
        r"C:\workspace\CON.txt",
        "/tmp/NUL",
        "-leading-dash.txt",
    ];

    for p in denied {
        assert!(
            validate_resolved_path(Path::new(p)).is_err(),
            "must reject resolved dangerous path: {p:?}"
        );
    }
}

#[test]
fn recent_dropped_paths_enforces_drop_permission_ttl_capacity_data_dir_and_size_limit() {
    let outside = TempDirGuard::new("outside");
    let data_dir = TempDirGuard::new("data");

    let file_a = outside.path.join("screenshot.png");
    let file_b = outside.path.join("note.txt");
    let file_c = outside.path.join("extra.json");
    let sub_dir = outside.path.join("folder");
    let secret = data_dir.path.join("daemon.token");

    fs::write(&file_a, b"PNGDATA").expect("write screenshot.png");
    fs::write(&file_b, b"hello world").expect("write note.txt");
    fs::write(&file_c, b"{}").expect("write extra.json");
    fs::create_dir_all(&sub_dir).expect("create folder");
    fs::write(&secret, b"secret-token").expect("write secret");

    let registry = RecentDroppedPaths::with_ttl_and_capacity(DROPPED_PATH_TTL, 2);
    let t0 = Instant::now();

    // 1. 未ドロップのファイルは読み取り拒否。
    assert!(
        read_dropped_file_at(file_a.to_str().unwrap(), &data_dir.path, &registry, t0).is_err(),
        "undropped file must be rejected"
    );

    // 2. DragEnter のプレビューだけでは許可証を付与しない（かつ data_dir 内ファイルは除外）。
    let enter_entries = inspect_drag_enter_entries(
        &[file_a.clone(), sub_dir.clone(), secret.clone()],
        &data_dir.path,
    );
    assert_eq!(enter_entries.len(), 2);
    assert_eq!(enter_entries[0].name, "screenshot.png");
    assert!(!enter_entries[0].is_directory);
    assert_eq!(enter_entries[0].byte_length, Some(7));
    assert_eq!(enter_entries[1].name, "folder");
    assert!(enter_entries[1].is_directory);
    assert_eq!(enter_entries[1].byte_length, None);
    assert!(
        read_dropped_file_at(file_a.to_str().unwrap(), &data_dir.path, &registry, t0).is_err(),
        "DragEnter must not grant read permission"
    );

    // 3. Drop 後に許可証が発行され読み取り成功する（data_dir はドロップされても完全除外）。
    let dropped = registry.record_dropped_paths_at(
        &[file_a.clone(), sub_dir.clone(), secret.clone()],
        &data_dir.path,
        t0,
    );
    assert_eq!(dropped.len(), 2);
    assert!(
        read_dropped_file_at(secret.to_str().unwrap(), &data_dir.path, &registry, t0).is_err(),
        "data_dir file must never be readable even if dropped"
    );
    assert!(
        read_dropped_file_at(sub_dir.to_str().unwrap(), &data_dir.path, &registry, t0).is_err(),
        "directory must not be readable as file"
    );

    let content = read_dropped_file_at(file_a.to_str().unwrap(), &data_dir.path, &registry, t0)
        .expect("dropped file readable within TTL");
    assert_eq!(content.file_name, "screenshot.png");
    assert_eq!(content.mime_type, "image/png");
    assert_eq!(content.byte_length, 7);
    assert_eq!(content.data_base64, encode_base64(b"PNGDATA"));

    // 4. 上限件数（2 件）を超えると最古エントリが追い出される。
    let t1 = t0 + Duration::from_secs(1);
    let t2 = t0 + Duration::from_secs(2);
    registry.record_dropped_paths_at(std::slice::from_ref(&file_b), &data_dir.path, t1);
    assert_eq!(registry.len_at(t1), 2);
    registry.record_dropped_paths_at(std::slice::from_ref(&file_c), &data_dir.path, t2);
    assert_eq!(registry.len_at(t2), 2);
    assert!(
        read_dropped_file_at(file_a.to_str().unwrap(), &data_dir.path, &registry, t2).is_err(),
        "oldest entry must be evicted at capacity"
    );
    assert!(read_dropped_file_at(file_c.to_str().unwrap(), &data_dir.path, &registry, t2).is_ok());

    // 5. TTL（60 秒）経過後は期限切れとして拒否される。
    let expired_time = t2 + DROPPED_PATH_TTL + Duration::from_millis(1);
    assert!(
        read_dropped_file_at(
            file_c.to_str().unwrap(),
            &data_dir.path,
            &registry,
            expired_time
        )
        .is_err(),
        "expired drop permission must be rejected"
    );
    assert_eq!(registry.len_at(expired_time), 0);

    // 6. 10 MiB 超のファイルはドロップ済みでも拒否される。
    let oversized = outside.path.join("huge.bin");
    let oversized_len = (MAX_DROPPED_FILE_BYTES + 1) as usize;
    fs::write(&oversized, vec![0u8; oversized_len]).expect("write huge.bin");
    let t3 = expired_time + Duration::from_secs(1);
    registry.record_dropped_paths_at(std::slice::from_ref(&oversized), &data_dir.path, t3);
    assert!(
        read_dropped_file_at(oversized.to_str().unwrap(), &data_dir.path, &registry, t3).is_err(),
        "file exceeding 10 MiB must be rejected"
    );
}

#[test]
fn base64_coordinate_scaling_and_payload_serialization_match_contract() {
    // RFC 4648 テストベクタ
    assert_eq!(encode_base64(b""), "");
    assert_eq!(encode_base64(b"f"), "Zg==");
    assert_eq!(encode_base64(b"fo"), "Zm8=");
    assert_eq!(encode_base64(b"foo"), "Zm9v");
    assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
    assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
    assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

    assert_eq!(guess_mime_type(std::path::Path::new("a.png")), "image/png");
    assert_eq!(
        guess_mime_type(std::path::Path::new("a.unknownext")),
        "application/octet-stream"
    );

    assert_eq!(physical_to_logical(250.0, 500.0, 2.0), (125.0, 250.0));
    assert_eq!(physical_to_logical(100.0, 200.0, 0.0), (100.0, 200.0));
    assert_eq!(physical_to_logical(100.0, 200.0, f64::NAN), (100.0, 200.0));
    assert_eq!(
        physical_to_logical(f64::NAN, f64::INFINITY, 2.0),
        (0.0, 0.0)
    );
    assert_eq!(
        physical_to_logical(f64::NEG_INFINITY, 40.0, 2.0),
        (0.0, 20.0)
    );

    let payload = DesktopFileDropPayload {
        phase: DesktopFileDropPhase::Drop,
        x: Some(320.5),
        y: Some(180.0),
        items: Some(vec![DesktopDroppedEntry {
            path: "/tmp/</script>a.png".to_owned(),
            name: "</script>a.png".to_owned(),
            is_directory: false,
            byte_length: Some(128),
        }]),
    };

    let json = serde_json::to_value(&payload).expect("serialize DesktopFileDropPayload");
    assert_eq!(json["phase"], "drop");
    assert_eq!(json["x"], 320.5);
    assert_eq!(json["y"], 180.0);
    assert_eq!(json["items"][0]["isDirectory"], false);
    assert_eq!(json["items"][0]["byteLength"], 128);

    let push_script = build_file_drop_push_script(&payload).expect("build file drop push script");
    assert!(push_script.contains("window.__NEXUM_TRIGGER_FILE_DROP__"));
    assert!(!push_script.contains("</script>"));
    assert!(push_script.contains("\\u003c/script\\u003e"));

    let content = DesktopDroppedFileContent {
        file_name: "a.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        byte_length: 3,
        data_base64: "Zm9v".to_owned(),
    };
    let content_json = serde_json::to_value(&content).expect("serialize content");
    assert_eq!(content_json["fileName"], "a.txt");
    assert_eq!(content_json["mimeType"], "text/plain");
    assert_eq!(content_json["byteLength"], 3);
    assert_eq!(content_json["dataBase64"], "Zm9v");
}

#[test]
fn initialization_script_injects_desktop_shell_and_file_drop_bridges() {
    let script = build_initialization_script(None);

    // 許可オリジンガード内に注入されていること
    assert!(script.contains("\"tauri://localhost\""));
    assert!(script.contains("\"http://tauri.localhost\""));
    assert!(script.contains("\"https://tauri.localhost\""));

    // __NEXUM_DESKTOP_SHELL__ 全メソッド & Tauri コマンド名
    assert!(script.contains("window.__NEXUM_DESKTOP_SHELL__ = {"));
    assert!(script.contains("detectEditors: function()"));
    assert!(script.contains("desktop_detect_editors"));
    assert!(script.contains("openFileWith: function(opts)"));
    assert!(script.contains("desktop_open_file_with"));
    assert!(script.contains("revealInExplorer: function(opts)"));
    assert!(script.contains("desktop_reveal_in_explorer"));
    assert!(script.contains("openExternalUrl: function(url)"));
    assert!(script.contains("desktop_open_external_url"));
    assert!(script.contains("openLocalHtmlInBrowser: function(opts)"));
    assert!(script.contains("desktop_open_local_html_in_browser"));
    assert!(script.contains("readDroppedFile: function(path)"));
    assert!(script.contains("desktop_read_dropped_file"));

    // __NEXUM_FILE_DROP__ & __NEXUM_TRIGGER_FILE_DROP__
    assert!(script.contains("window.__NEXUM_TRIGGER_FILE_DROP__ = function(payload)"));
    assert!(script.contains("window.__NEXUM_FILE_DROP__ = {"));
    assert!(script.contains("onDropEvent: function(cb)"));
}

#[test]
fn bulk_drop_caps_at_32_entries_and_preserves_permit_consistency() {
    let dir = TempDirGuard::new("bulk-drop");
    let data_dir = TempDirGuard::new("bulk-data");

    let mut files = Vec::new();
    for i in 0..40 {
        let p = dir.path.join(format!("file-{i:02}.txt"));
        fs::write(&p, format!("content-{i}")).expect("write bulk file");
        files.push(p);
    }

    // Enter も 32 件で打ち切られること
    let enter_entries = inspect_drag_enter_entries(&files, &data_dir.path);
    assert_eq!(enter_entries.len(), MAX_RECENT_DROPPED_PATHS);

    // Drop も 32 件で打ち切られ、返却された全 32 件の許可証が追い出されず読み取り可能であること
    let registry = RecentDroppedPaths::new();
    let t0 = Instant::now();
    let dropped = registry.record_dropped_paths_at(&files, &data_dir.path, t0);
    assert_eq!(dropped.len(), MAX_RECENT_DROPPED_PATHS);
    assert_eq!(registry.len_at(t0), MAX_RECENT_DROPPED_PATHS);

    for entry in &dropped {
        assert!(
            read_dropped_file_at(&entry.path, &data_dir.path, &registry, t0).is_ok(),
            "every returned entry within the 32-item cap must have a valid permit: {}",
            entry.path
        );
    }

    // 33 件目以降は登録も通知も行われない
    assert!(
        read_dropped_file_at(files[32].to_str().unwrap(), &data_dir.path, &registry, t0).is_err(),
        "33rd dropped file must not receive a permit"
    );

    // UNC や制御文字パスは Enter / Drop のいずれでも canonicalize 前に除外される
    let dangerous = vec![
        PathBuf::from(r"\\server\share\evil.txt"),
        PathBuf::from("//server/share/evil.txt"),
        PathBuf::from("bad\0path.txt"),
    ];
    assert!(inspect_drag_enter_entries(&dangerous, &data_dir.path).is_empty());
    assert!(
        registry
            .record_dropped_paths_at(&dangerous, &data_dir.path, t0)
            .is_empty()
    );
}

#[tokio::test]
async fn dropped_file_read_semaphore_caps_concurrency_at_four() {
    let registry = RecentDroppedPaths::new();
    let mut permits = Vec::new();
    for _ in 0..MAX_CONCURRENT_DROPPED_FILE_READS {
        permits.push(
            registry
                .acquire_read_permit()
                .await
                .expect("acquire permit within cap"),
        );
    }

    // 5 件目の同時取得は即座には完了しない（タイムアウトする）
    let fifth =
        tokio::time::timeout(Duration::from_millis(50), registry.acquire_read_permit()).await;
    assert!(
        fifth.is_err(),
        "5th concurrent read permit must block while 4 permits are held"
    );

    // 1 件解放すれば再取得できる
    permits.pop();
    let reacquired =
        tokio::time::timeout(Duration::from_millis(200), registry.acquire_read_permit())
            .await
            .expect("must not time out after releasing a permit")
            .expect("reacquire permit");
    drop(reacquired);
    drop(permits);
}
