//! Cursor `state.vscdb` (稼働中 WAL)・GitHub Copilot Chat (JSON / 増分 JSONL)・
//! `vscode_workspace` RFC 8089 URI 復元の統合テスト。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{DiscoverContext, ImportedRole};
use nexum_importer::ImporterRegistry;
use nexum_importer::cursor::resolve_default_vscdb_roots_with_env as cursor_resolve_roots;
use nexum_importer::github_copilot::resolve_default_roots_with_env as copilot_resolve_roots;
use nexum_importer::vscode_workspace::{
    decode_file_uri, resolve_vscode_workspace_folder, resolve_workspace_folder_hint,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use tempfile::TempDir;

async fn open_live_wal_pool(db_path: &Path) -> SqlitePool {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("open live wal pool");
    sqlx::query("PRAGMA wal_autocheckpoint = 0;")
        .execute(&pool)
        .await
        .expect("disable autocheckpoint");
    pool
}

fn companion(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[test]
fn vscode_workspaceのfile_uriデコードとcode_workspaceフォールバックが3osで正確() {
    assert_eq!(
        decode_file_uri("file:///c%3A/dev/my%20app"),
        Some(PathBuf::from(r"C:\dev\my app"))
    );
    assert_eq!(
        decode_file_uri("file:///d:/repos/nexum"),
        Some(PathBuf::from(r"D:\repos\nexum"))
    );
    assert_eq!(
        decode_file_uri("file:///Users/dev-fixture/work/app"),
        Some(PathBuf::from("/Users/dev-fixture/work/app"))
    );
    assert_eq!(
        decode_file_uri("file://localhost/tmp/demo"),
        Some(PathBuf::from("/tmp/demo"))
    );
    assert_eq!(
        decode_file_uri("vscode-remote://ssh-remote+host/repo"),
        None
    );
    // 非 ASCII ホスト名 URI でも UTF-8 境界スライスパニックしない
    assert_eq!(
        decode_file_uri("file://日本語サーバー/share"),
        Some(PathBuf::from(r"\\日本語サーバー\share"))
    );

    // .code-workspace フォールバック
    let dir = TempDir::new().expect("tempdir");
    let code_ws = dir.path().join("demo.code-workspace");
    fs::write(&code_ws, r#"{"folders":[{"path":"sub-repo"}]}"#).expect("write code-workspace");
    let ws_storage = dir.path().join("ws-hash-1");
    fs::create_dir_all(&ws_storage).expect("mkdir ws_storage");
    let code_ws_uri = format!(
        "file:///{}",
        code_ws
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    fs::write(
        ws_storage.join("workspace.json"),
        serde_json::json!({ "workspace": code_ws_uri }).to_string(),
    )
    .expect("write workspace.json");

    let resolved = resolve_vscode_workspace_folder(&ws_storage).expect("resolve .code-workspace");
    assert!(resolved.ends_with("sub-repo"));
    assert!(resolve_workspace_folder_hint(&ws_storage).is_some());
}

#[tokio::test]
async fn cursor稼働中wal_vscdbからcomposer_bubble_aichatを抽出しworkspace_jsonからcwd復元() {
    let dir = TempDir::new().expect("tempdir");
    let ws_dir = dir.path().join("workspaceStorage").join("hash001");
    fs::create_dir_all(&ws_dir).expect("mkdir ws_dir");
    fs::write(
        ws_dir.join("workspace.json"),
        r#"{"folder":"file:///Users/dev-fixture/projects/cursor-app"}"#,
    )
    .expect("write workspace.json");

    let db_path = ws_dir.join("state.vscdb");
    let live_pool = open_live_wal_pool(&db_path).await;

    sqlx::query(
        r#"
        CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT);
        "#,
    )
    .execute(&live_pool)
    .await
    .expect("create cursor tables");

    // 1. cursorDiskKV: fullConversationHeadersOnly + bubbleId:*
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("composerData:comp-1")
        .bind(r#"{"composerId":"comp-1","name":"Cursor リファクタ","lastUpdatedAt":1710000010000,"fullConversationHeadersOnly":[{"bubbleId":"b1","type":1},{"bubbleId":"b2","type":2}]}"#)
        .execute(&live_pool)
        .await
        .expect("insert composerData:comp-1");
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("bubbleId:comp-1:b1")
        .bind(r#"{"type":1,"text":"エラー処理を改善して"}"#)
        .execute(&live_pool)
        .await
        .expect("insert b1");
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("bubbleId:comp-1:b2")
        .bind(r#"{"type":2,"text":"Result 型へ統一しました","thinking":"影響範囲を確認","toolFormerData":{"name":"edit_file","rawArgs":"{\"path\":\"a.rs\"}","result":"done"}}"#)
        .execute(&live_pool)
        .await
        .expect("insert b2");

    // 2. ItemTable: aichat fallback
    sqlx::query("INSERT INTO ItemTable (key, value) VALUES (?1, ?2)")
        .bind("workbench.panel.aichat.view.aichat.chatdata")
        .bind(r#"{"tabs":[{"tabId":"tab-9","chatTitle":"AIChat 相談","lastSendTime":1710000005000,"bubbles":[{"type":"user","text":"概要を教えて"},{"type":"ai","text":"こちらが概要です"}]}]}"#)
        .execute(&live_pool)
        .await
        .expect("insert aichat");

    let wal_path = companion(&db_path, "-wal");
    let before_db = fs::read(&db_path).expect("read db before");
    let before_wal = fs::read(&wal_path).expect("read wal before");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::Cursor]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2);
    assert!(cands.iter().all(|c| !c.native_resume_available));

    let comp_bundle = registry
        .parse_session(ImportSourceKind::Cursor, &db_path, Some("cursor:comp-1"))
        .expect("parse comp-1");
    assert_eq!(
        comp_bundle.conversation.cwd_hint.as_deref(),
        Some("/Users/dev-fixture/projects/cursor-app")
    );
    assert_eq!(comp_bundle.conversation.title, "Cursor リファクタ");
    assert_eq!(comp_bundle.conversation.turns.len(), 2);
    assert_eq!(comp_bundle.conversation.turns[0].role, ImportedRole::User);
    assert_eq!(
        comp_bundle.conversation.turns[1].reasoning.as_deref(),
        Some("影響範囲を確認")
    );
    assert_eq!(
        comp_bundle.conversation.turns[1].tool_name.as_deref(),
        Some("edit_file")
    );

    let aichat_bundle = registry
        .parse_session(
            ImportSourceKind::Cursor,
            &db_path,
            Some("cursor:aichat-tab-9"),
        )
        .expect("parse aichat-tab-9");
    assert_eq!(aichat_bundle.conversation.title, "AIChat 相談");
    assert_eq!(aichat_bundle.conversation.turns.len(), 2);

    assert_eq!(fs::read(&db_path).expect("read db after"), before_db);
    assert_eq!(fs::read(&wal_path).expect("read wal after"), before_wal);

    live_pool.close().await;
}

#[test]
fn github_copilotの単一jsonと増分jsonlパッチがworkspace_json付きで復元される() {
    let dir = TempDir::new().expect("tempdir");
    let ws_dir = dir.path().join("workspaceStorage").join("ws-cop-1");
    let chat_dir = ws_dir.join("chatSessions");
    fs::create_dir_all(&chat_dir).expect("mkdir chatSessions");
    fs::write(
        ws_dir.join("workspace.json"),
        r#"{"folder":"file:///Users/dev-fixture/projects/copilot-app"}"#,
    )
    .expect("write workspace.json");

    // 1. 単一 JSON
    let json_path = chat_dir.join("cop-json-01.json");
    fs::write(
        &json_path,
        r#"{
            "version": 3,
            "sessionId": "cop-json-01",
            "responderUsername": "GitHub Copilot",
            "customTitle": "Copilot 単一JSONテスト",
            "requests": [
                {
                    "timestamp": 1710000020000,
                    "message": { "text": "ビルドエラーを直して" },
                    "response": [
                        { "kind": "thinking", "value": "エラー箇所を確認" },
                        { "value": "型注釈を修正しました" },
                        { "kind": "toolInvocationSerialized", "toolId": "run_tests", "pastTenseMessage": "tests passed" }
                    ]
                }
            ]
        }"#,
    )
    .expect("write copilot json");

    // 2. 増分 JSONL (kind: 0/1/2)
    let jsonl_path = chat_dir.join("cop-jsonl-02.jsonl");
    fs::write(
        &jsonl_path,
        concat!(
            "{\"kind\":0,\"v\":{\"version\":3,\"sessionId\":\"cop-jsonl-02\",\"responderUsername\":\"GitHub Copilot\",\"requests\":[]}}\n",
            "{\"kind\":1,\"k\":[\"customTitle\"],\"v\":\"Copilot 増分JSONLテスト\"}\n",
            "{\"kind\":2,\"k\":[\"requests\"],\"v\":[{\"timestamp\":1710000021000,\"message\":{\"text\":\"差分パッチから復元して\"},\"response\":[]}]}\n",
            "{\"kind\":2,\"k\":[\"requests\",0,\"response\"],\"v\":[{\"value\":\"増分ストリームを復元しました\"}]}\n",
        ),
    )
    .expect("write copilot jsonl");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::GithubCopilot]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2);

    let c_json = registry
        .parse_file(ImportSourceKind::GithubCopilot, &json_path)
        .expect("parse copilot json");
    assert_eq!(c_json.title, "Copilot 単一JSONテスト");
    assert_eq!(
        c_json.cwd_hint.as_deref(),
        Some("/Users/dev-fixture/projects/copilot-app")
    );
    assert_eq!(c_json.turns.len(), 2);
    assert_eq!(
        c_json.turns[1].reasoning.as_deref(),
        Some("エラー箇所を確認")
    );
    assert_eq!(c_json.turns[1].tool_name.as_deref(), Some("run_tests"));

    let c_jsonl = registry
        .parse_file(ImportSourceKind::GithubCopilot, &jsonl_path)
        .expect("parse copilot jsonl");
    assert_eq!(c_jsonl.title, "Copilot 増分JSONLテスト");
    assert_eq!(c_jsonl.turns.len(), 2);
    assert_eq!(c_jsonl.turns[0].text, "差分パッチから復元して");
    assert_eq!(c_jsonl.turns[1].text, "増分ストリームを復元しました");

    // 3OS パス解決テスト
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("APPDATA", r"C:\Users\dev-fixture\AppData\Roaming"),
        ("HOME", "/Users/dev-fixture"),
        ("XDG_CONFIG_HOME", "/Users/dev-fixture/.xdg-config"),
    ]);
    let get = |k: &str| env_map.get(k).map(|v| (*v).to_owned());
    assert!(!cursor_resolve_roots("windows", get).is_empty());
    assert!(!cursor_resolve_roots("macos", get).is_empty());
    assert!(!cursor_resolve_roots("linux", get).is_empty());
    assert!(copilot_resolve_roots("windows", get).len() >= 4);
}

#[test]
fn github_copilot増分jsonlの巨大添字やu64_maxや深層パスでパニックもoomも起きない() {
    let dir = TempDir::new().expect("tempdir");
    let jsonl_path = dir.path().join("cop-malicious.jsonl");
    let deep_key = (0..40)
        .map(|i| format!("\"k{i}\""))
        .collect::<Vec<_>>()
        .join(",");
    let content = format!(
        concat!(
            "{{\"kind\":0,\"v\":{{\"version\":3,\"sessionId\":\"cop-safe-01\",\"responderUsername\":\"GitHub Copilot\",\"requests\":[]}}}}\n",
            "{{\"kind\":1,\"k\":[\"requests\",1000000000],\"v\":{{}}}}\n",
            "{{\"kind\":1,\"k\":[\"requests\",18446744073709551615],\"v\":{{}}}}\n",
            "{{\"kind\":1,\"k\":[\"requests\",-1],\"v\":{{}}}}\n",
            "{{\"kind\":1,\"k\":[{deep}],\"v\":\"ignored\"}}\n",
            "{{\"kind\":2,\"k\":[\"requests\"],\"v\":[{{\"message\":{{\"text\":\"安全な質問\"}},\"response\":[{{\"value\":\"安全な回答\"}}]}}]}}\n",
        ),
        deep = deep_key
    );
    fs::write(&jsonl_path, content).expect("write malicious copilot jsonl");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse_file(ImportSourceKind::GithubCopilot, &jsonl_path)
        .expect("safe patches should still parse");
    assert_eq!(conv.turns.len(), 2);
    assert_eq!(conv.turns[0].text, "安全な質問");
    assert_eq!(conv.turns[1].text, "安全な回答");
}

#[tokio::test]
async fn cursorは最新順ソート後にlimit適用しlikeワイルドカード付きcomposer_idを誤混入しない() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("state.vscdb");
    let live_pool = open_live_wal_pool(&db_path).await;

    sqlx::query("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT);")
        .execute(&live_pool)
        .await
        .expect("create table");

    // 古いセッションを先に、最新セッションを後に挿入
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("composerData:comp_old")
        .bind(r#"{"composerId":"comp_old","name":"古いセッション","lastUpdatedAt":1710000001000,"fullConversationHeadersOnly":[{"bubbleId":"b1","type":1}]}"#)
        .execute(&live_pool)
        .await
        .expect("insert old");
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("composerData:comp%new")
        .bind(r#"{"composerId":"comp%new","name":"最新セッション","lastUpdatedAt":1710000099000,"fullConversationHeadersOnly":[{"bubbleId":"b1","type":1}]}"#)
        .execute(&live_pool)
        .await
        .expect("insert new");
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("bubbleId:comp%new:b1")
        .bind(r#"{"type":1,"text":"正しいバブル"}"#)
        .execute(&live_pool)
        .await
        .expect("insert exact bubble");
    sqlx::query("INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)")
        .bind("bubbleId:compXXXnew:b1")
        .bind(r#"{"type":1,"text":"別セッションのバブル"}"#)
        .execute(&live_pool)
        .await
        .expect("insert decoy bubble");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 1,
    };
    let cands =
        registry.discover_candidates_with_context(Some(&[ImportSourceKind::Cursor]), &ctx, Some(1));
    assert_eq!(cands.len(), 1);
    assert_eq!(
        cands[0].file.source_session_key, "cursor:comp%new",
        "limit=1 で最新セッションが選ばれる"
    );

    let bundle = registry
        .parse_session(ImportSourceKind::Cursor, &db_path, Some("cursor:comp%new"))
        .expect("parse comp%new");
    assert_eq!(bundle.conversation.turns.len(), 1);
    assert_eq!(bundle.conversation.turns[0].text, "正しいバブル");

    live_pool.close().await;
}
