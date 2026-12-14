//! T3 Code V2/V1 SQLite および OpenCode SQLite の稼働中 WAL 統合テスト。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nexum_contracts::{ImportSourceKind, NormalizedAgentEvent};
use nexum_core::importer::{DiscoverContext, ImportedRole};
use nexum_importer::opencode::resolve_default_data_dirs_with_env as opencode_resolve_dirs;
use nexum_importer::t3_code::{
    map_t3_provider_to_driver, resolve_default_db_paths_with_env as t3_resolve_paths,
};
use nexum_importer::{ImporterRegistry, OPENCODE_NATIVE_DRIVER_ID};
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

#[tokio::test]
async fn t3_code_v2稼働中wal_dbから複数スレッドを5プロバイダ自動マップで安全抽出し元ファイル不変() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("statev2.sqlite");
    let live_pool = open_live_wal_pool(&db_path).await;

    sqlx::query(
        r#"
        CREATE TABLE orchestration_v2_projection_projects (
            project_id TEXT PRIMARY KEY,
            workspace_root TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            workspace_root TEXT,
            worktree_path TEXT,
            default_provider TEXT,
            active_provider_thread_id TEXT,
            model_selection_json TEXT,
            updated_at INTEGER,
            deleted_at INTEGER
        );
        CREATE TABLE orchestration_v2_projection_messages (
            id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT,
            reasoning TEXT,
            tool_name TEXT,
            tool_input_json TEXT,
            tool_output_json TEXT,
            created_at INTEGER
        );
        CREATE TABLE orchestration_v2_events (
            id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            event_type TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            created_at INTEGER
        );
        "#,
    )
    .execute(&live_pool)
    .await
    .expect("create v2 tables");

    sqlx::query(
        "INSERT INTO orchestration_v2_projection_projects (project_id, workspace_root) VALUES ('proj-1', '/workspace/demo-app')",
    )
    .execute(&live_pool)
    .await
    .expect("insert project");

    // Thread 1: claudeAgent + worktree + external session id -> claude-cli NativeResume
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, workspace_root, worktree_path, default_provider, active_provider_thread_id, model_selection_json, updated_at, deleted_at)
           VALUES ('thr-claude', 'proj-1', 'Claude 機能実装', NULL, '/workspace/demo-app-wt', 'claudeAgent', 'claude-ext-01', '{"provider":"claudeAgent","model":"sonnet"}', 1710000002000, NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert thread 1");

    // Thread 2: codex via events fallback (messages table empty for this thread)
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, workspace_root, worktree_path, default_provider, active_provider_thread_id, model_selection_json, updated_at, deleted_at)
           VALUES ('thr-codex', 'proj-1', 'Codex イベント復元', '/workspace/codex-repo', NULL, 'codex', NULL, '{"provider":"codex"}', 1710000001000, NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert thread 2");

    // Thread 3: deleted thread (must be excluded)
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, workspace_root, worktree_path, default_provider, active_provider_thread_id, model_selection_json, updated_at, deleted_at)
           VALUES ('thr-deleted', 'proj-1', '削除済み', '/workspace/demo-app', NULL, 'gemini', 'gem-1', NULL, 1710000003000, 1710000004000)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert deleted thread");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_messages
           (id, thread_id, seq, role, content, reasoning, tool_name, tool_input_json, tool_output_json, created_at)
           VALUES
           ('m1', 'thr-claude', 1, 'user', 'テストを追加して', NULL, NULL, NULL, NULL, 1710000002001),
           ('m2', 'thr-claude', 2, 'assistant', '追加しました', '依存を確認', 'edit_file', '{"path":"lib.rs"}', '"ok"', 1710000002002)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert v2 messages");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_events (id, thread_id, seq, event_type, payload_json, created_at)
           VALUES
           ('e1', 'thr-codex', 1, 'user_message', '{"text":"イベントから復元できる？","providerThreadId":"codex-ext-99"}', 1710000001001),
           ('e2', 'thr-codex', 2, 'assistant_response', '{"text":"復元できます"}', 1710000001002)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert v2 events");

    let wal_path = companion(&db_path, "-wal");
    let shm_path = companion(&db_path, "-shm");
    assert!(wal_path.is_file(), "WAL must exist");

    let before_db = fs::read(&db_path).expect("read db before");
    let before_wal = fs::read(&wal_path).expect("read wal before");
    let before_shm = shm_path
        .is_file()
        .then(|| fs::read(&shm_path).expect("read shm before"));

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::T3Code]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2, "deleted thread must be excluded");

    let claude_cand = cands
        .iter()
        .find(|c| c.file.source_session_key == "t3_code:thr-claude")
        .expect("claude thread discovered");
    assert_eq!(
        claude_cand.file.cwd_hint.as_deref(),
        Some("/workspace/demo-app")
    );
    assert_eq!(
        claude_cand.worktree_path_hint.as_deref(),
        Some("/workspace/demo-app-wt")
    );
    assert!(claude_cand.native_resume_available);
    assert_eq!(
        claude_cand.native_resume_driver_id.as_deref(),
        Some("claude-cli")
    );

    // 個別スレッド抽出 (thr-claude)
    let bundle_1 = registry
        .parse_session(
            ImportSourceKind::T3Code,
            &db_path,
            Some("t3_code:thr-claude"),
        )
        .expect("parse thr-claude");
    assert_eq!(
        bundle_1.conversation.source_session_key,
        "t3_code:thr-claude"
    );
    assert_eq!(
        bundle_1.conversation.upstream_session_id.as_deref(),
        Some("claude-ext-01")
    );
    assert!(bundle_1.conversation.native_resume_supported);
    assert_eq!(
        bundle_1.conversation.native_resume_driver_id.as_deref(),
        Some("claude-cli")
    );
    assert_eq!(bundle_1.model_hint.as_deref(), Some("sonnet"));
    assert_eq!(bundle_1.conversation.turns.len(), 2);
    assert_eq!(bundle_1.conversation.turns[0].text, "テストを追加して");
    assert_eq!(
        bundle_1.conversation.turns[1].tool_name.as_deref(),
        Some("edit_file")
    );
    assert!(
        bundle_1
            .conversation
            .normalized_events
            .iter()
            .any(|ev| matches!(
                ev,
                NormalizedAgentEvent::ExternalSessionBound { external_session_id }
                    if external_session_id == "claude-ext-01"
            ))
    );

    // 個別スレッド抽出 (thr-codex: events フォールバック)
    let bundle_2 = registry
        .parse_session(
            ImportSourceKind::T3Code,
            &db_path,
            Some("t3_code:thr-codex"),
        )
        .expect("parse thr-codex");
    assert_eq!(
        bundle_2.conversation.source_session_key,
        "t3_code:thr-codex"
    );
    assert_eq!(
        bundle_2.conversation.upstream_session_id.as_deref(),
        Some("codex-ext-99")
    );
    assert_eq!(
        bundle_2.conversation.native_resume_driver_id.as_deref(),
        Some("acp:codex")
    );
    assert_eq!(bundle_2.conversation.turns.len(), 2);
    assert_eq!(
        bundle_2.conversation.turns[0].text,
        "イベントから復元できる？"
    );

    // 元 DB / WAL / SHM バイト不変検証
    assert_eq!(fs::read(&db_path).expect("read db after"), before_db);
    assert_eq!(fs::read(&wal_path).expect("read wal after"), before_wal);
    if let Some(before) = before_shm {
        assert_eq!(fs::read(&shm_path).expect("read shm after"), before);
    }

    live_pool.close().await;
}

#[tokio::test]
async fn t3_code_v1スキーマとstatev2優先重複除外が動作する() {
    let dir = TempDir::new().expect("tempdir");
    let v1_path = dir.path().join("state.sqlite");
    let v2_path = dir.path().join("statev2.sqlite");

    // V1 DB に dup-thread と v1-only を投入
    let v1_pool = open_live_wal_pool(&v1_path).await;
    sqlx::query(
        r#"
        CREATE TABLE projection_projects (id TEXT PRIMARY KEY, workspace_root TEXT);
        CREATE TABLE projection_threads (
            id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            updated_at INTEGER
        );
        CREATE TABLE projection_thread_sessions (
            thread_id TEXT PRIMARY KEY,
            provider_name TEXT,
            provider_session_id TEXT
        );
        CREATE TABLE projection_thread_messages (
            id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            role TEXT NOT NULL,
            text TEXT NOT NULL,
            created_at INTEGER
        );
        INSERT INTO projection_projects VALUES ('p1', '/workspace/v1-repo');
        INSERT INTO projection_threads VALUES ('dup-thread', 'p1', 'Old V1 Title', 1710000000000);
        INSERT INTO projection_threads VALUES ('v1-only', 'p1', 'V1 Only Thread', 1710000000500);
        INSERT INTO projection_thread_sessions VALUES ('v1-only', 'antigravity', 'agy-ext-77');
        INSERT INTO projection_thread_messages VALUES ('m1', 'v1-only', 'user', 'V1 から引継ぎ', 1710000000501);
        INSERT INTO projection_thread_messages VALUES ('m2', 'v1-only', 'assistant', '了解しました', 1710000000502);
        "#,
    )
    .execute(&v1_pool)
    .await
    .expect("init v1 db");

    // V2 DB に同じ dup-thread を新タイトルで投入
    let v2_pool = open_live_wal_pool(&v2_path).await;
    sqlx::query(
        r#"
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            title TEXT,
            workspace_root TEXT,
            updated_at INTEGER
        );
        INSERT INTO orchestration_v2_projection_threads VALUES ('dup-thread', 'New V2 Title', '/workspace/v2-repo', 1710000009000);
        "#,
    )
    .execute(&v2_pool)
    .await
    .expect("init v2 db");

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::T3Code]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2);

    let dup = cands
        .iter()
        .find(|c| c.file.source_session_key == "t3_code:dup-thread")
        .expect("dup-thread present");
    assert_eq!(dup.file.title.as_deref(), Some("New V2 Title"));

    let v1_bundle = registry
        .parse_session(ImportSourceKind::T3Code, &v1_path, Some("t3_code:v1-only"))
        .expect("parse v1-only");
    assert_eq!(
        v1_bundle.conversation.cwd_hint.as_deref(),
        Some("/workspace/v1-repo")
    );
    assert_eq!(
        v1_bundle.conversation.native_resume_driver_id.as_deref(),
        Some("acp:agy")
    );
    assert_eq!(v1_bundle.conversation.turns.len(), 2);

    v1_pool.close().await;
    v2_pool.close().await;
}

#[tokio::test]
async fn opencode稼働中wal_dbからマルチセッション抽出と元ファイル不変が成立する() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("opencode.db");
    let live_pool = open_live_wal_pool(&db_path).await;

    sqlx::query(
        r#"
        CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);
        CREATE TABLE session (
            id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            directory TEXT,
            time_created INTEGER,
            time_updated INTEGER
        );
        CREATE TABLE message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            time_created INTEGER,
            data TEXT NOT NULL
        );
        CREATE TABLE part (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            time_created INTEGER,
            data TEXT NOT NULL
        );
        INSERT INTO project VALUES ('proj-a', '/workspace/oc-proj');
        INSERT INTO session VALUES ('oc-sess-1', 'proj-a', 'SQLite 移行', NULL, 1710000001000, 1710000005000);
        INSERT INTO session VALUES ('oc-sess-2', 'proj-a', '別セッション', '/workspace/oc-other', 1710000002000, 1710000003000);
        INSERT INTO message VALUES ('msg-1', 'oc-sess-1', 1710000001001, '{"role":"user"}');
        INSERT INTO message VALUES ('msg-2', 'oc-sess-1', 1710000001002, '{"role":"assistant"}');
        INSERT INTO part VALUES ('p-1', 'msg-1', 'oc-sess-1', 1710000001001, '{"type":"text","text":"SQLite から読める？"}');
        INSERT INTO part VALUES ('p-2', 'msg-2', 'oc-sess-1', 1710000001002, '{"type":"reasoning","text":"テーブル構成を確認"}');
        INSERT INTO part VALUES ('p-3', 'msg-2', 'oc-sess-1', 1710000001003, '{"type":"text","text":"はい、読み取れます"}');
        INSERT INTO part VALUES ('p-4', 'msg-2', 'oc-sess-1', 1710000001004, '{"type":"tool","tool":"read_file","state":{"input":{"path":"Cargo.toml"},"output":"ok"}}');
        INSERT INTO message VALUES ('msg-3', 'oc-sess-2', 1710000002001, '{"role":"user"}');
        INSERT INTO part VALUES ('p-5', 'msg-3', 'oc-sess-2', 1710000002001, '{"type":"text","text":"別会話の質問"}');
        "#,
    )
    .execute(&live_pool)
    .await
    .expect("init opencode db");

    let wal_path = companion(&db_path, "-wal");
    let before_db = fs::read(&db_path).expect("read db before");
    let before_wal = fs::read(&wal_path).expect("read wal before");

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::Opencode]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2);
    assert!(cands.iter().all(|c| c.native_resume_available));
    assert!(
        cands
            .iter()
            .all(|c| c.native_resume_driver_id.as_deref() == Some(OPENCODE_NATIVE_DRIVER_ID))
    );

    let bundle = registry
        .parse_session(
            ImportSourceKind::Opencode,
            &db_path,
            Some("opencode:oc-sess-1"),
        )
        .expect("parse oc-sess-1");
    assert_eq!(bundle.conversation.source_session_key, "opencode:oc-sess-1");
    assert_eq!(
        bundle.conversation.upstream_session_id.as_deref(),
        Some("oc-sess-1")
    );
    assert_eq!(
        bundle.conversation.cwd_hint.as_deref(),
        Some("/workspace/oc-proj")
    );
    assert_eq!(bundle.conversation.turns.len(), 2);
    assert_eq!(bundle.conversation.turns[0].role, ImportedRole::User);
    assert_eq!(
        bundle.conversation.turns[1].reasoning.as_deref(),
        Some("テーブル構成を確認")
    );
    assert_eq!(
        bundle.conversation.turns[1].tool_name.as_deref(),
        Some("read_file")
    );

    assert_eq!(fs::read(&db_path).expect("read db after"), before_db);
    assert_eq!(fs::read(&wal_path).expect("read wal after"), before_wal);

    live_pool.close().await;
}

#[test]
fn t3プロバイダ5種マッピングと3os環境変数パス解決が正しい() {
    assert_eq!(map_t3_provider_to_driver("claude"), Some("claude-cli"));
    assert_eq!(map_t3_provider_to_driver("claudeAgent"), Some("claude-cli"));
    assert_eq!(
        map_t3_provider_to_driver("claude-agent"),
        Some("claude-cli")
    );
    assert_eq!(
        map_t3_provider_to_driver("claude:default"),
        Some("claude-cli")
    );
    assert_eq!(map_t3_provider_to_driver("codex"), Some("acp:codex"));
    assert_eq!(map_t3_provider_to_driver("codex-cli"), Some("acp:codex"));
    assert_eq!(map_t3_provider_to_driver("codex:work"), Some("acp:codex"));
    assert_eq!(map_t3_provider_to_driver("gemini"), Some("acp:gemini"));
    assert_eq!(map_t3_provider_to_driver("antigravity"), Some("acp:agy"));
    assert_eq!(
        map_t3_provider_to_driver("google-antigravity"),
        Some("acp:agy")
    );
    assert_eq!(
        map_t3_provider_to_driver("antigravity:local"),
        Some("acp:agy")
    );
    assert_eq!(map_t3_provider_to_driver("opencode"), Some("acp:opencode"));
    assert_eq!(map_t3_provider_to_driver("unknown"), None);
    assert_eq!(map_t3_provider_to_driver("unknown:inst"), None);

    let env_map: HashMap<&str, &str> = HashMap::from([
        ("T3CODE_HOME", "/custom/t3"),
        ("HOME", "/Users/dev-fixture"),
        ("XDG_DATA_HOME", "/Users/dev-fixture/.xdg-data"),
        ("LOCALAPPDATA", r"C:\Users\dev-fixture\AppData\Local"),
        ("APPDATA", r"C:\Users\dev-fixture\AppData\Roaming"),
        ("USERPROFILE", r"C:\Users\dev-fixture"),
    ]);
    let get = |k: &str| env_map.get(k).map(|v| (*v).to_owned());

    let t3_paths = t3_resolve_paths(get);
    assert!(t3_paths[0].ends_with("statev2.sqlite"));
    assert!(
        t3_paths
            .iter()
            .any(|p| p.to_string_lossy().contains("custom"))
    );

    let win_oc = opencode_resolve_dirs("windows", get);
    assert!(
        win_oc
            .iter()
            .any(|p| p.to_string_lossy().contains("AppData"))
    );
    let mac_oc = opencode_resolve_dirs("macos", get);
    assert!(
        mac_oc
            .iter()
            .any(|p| p.to_string_lossy().contains("Application Support"))
    );
    let lin_oc = opencode_resolve_dirs("linux", get);
    assert!(
        lin_oc
            .iter()
            .any(|p| p.to_string_lossy().contains(".xdg-data"))
    );
}

#[tokio::test]
async fn t3_code_v2実スキーマ完全再現_子スレッド450件除外とpayload_json本文とnative_id抽出() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("statev2.sqlite");
    let live_pool = open_live_wal_pool(&db_path).await;

    // 実 T3 Code V2 と同一カラム構成（threads に worktree_path / model_selection_json 無し、
    // messages に text / content カラム無し、events は 0 行）
    sqlx::query(
        r#"
        CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY,
            workspace_root TEXT NOT NULL
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            active_provider_thread_id TEXT,
            payload_json TEXT,
            created_at TEXT,
            updated_at TEXT,
            deleted_at TEXT
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            role TEXT NOT NULL,
            streaming INTEGER,
            created_at TEXT,
            updated_at TEXT,
            payload_json TEXT,
            search_text TEXT
        );
        CREATE TABLE orchestration_v2_projection_subagents (
            subagent_id TEXT PRIMARY KEY,
            parent_thread_id TEXT,
            child_thread_id TEXT
        );
        CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            driver TEXT,
            provider_instance_id TEXT,
            provider_session_id TEXT,
            payload_json TEXT,
            created_at TEXT,
            updated_at TEXT
        );
        CREATE TABLE orchestration_v2_events (
            id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            seq INTEGER,
            event_type TEXT,
            payload_json TEXT,
            created_at TEXT
        );
        "#,
    )
    .execute(&live_pool)
    .await
    .expect("create real v2 schema");

    sqlx::query(
        "INSERT INTO projection_projects (project_id, workspace_root) VALUES ('proj-real', '/workspace/real-app')",
    )
    .execute(&live_pool)
    .await
    .expect("insert project");

    // 1. ユーザー会話 #1: Claude (strong nativeThreadRef.nativeId + worktreePath + modelSelection + attachments)
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
           VALUES (
               'thr-user-claude',
               'proj-real',
               '実 V2 Claude 会話',
               'pt-internal-claude-001',
               '{"worktreePath":"/workspace/real-app-wt","modelSelection":{"model":"claude-sonnet-4"},"providerInstanceId":"claude:default","lineage":{"parentThreadId":null}}',
               '2026-04-01T10:00:00Z',
               '2026-04-01T10:05:00Z',
               NULL
           )"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert thr-user-claude");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_provider_threads
           (provider_thread_id, thread_id, driver, provider_instance_id, provider_session_id, payload_json, created_at, updated_at)
           VALUES (
               'pt-internal-claude-001',
               'thr-user-claude',
               'claude-agent',
               'claude:default',
               NULL,
               '{"nativeThreadRef":{"nativeId":"11111111-2222-3333-4444-555555555555","strength":"strong"}}',
               '2026-04-01T10:00:00Z',
               '2026-04-01T10:05:00Z'
           )"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert pt claude");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json, search_text)
           VALUES
           ('m-c1', 'thr-user-claude', 'r1', 'n1', 'user', 0, '2026-04-01T10:00:01Z', '2026-04-01T10:00:01Z', '{"text":"V2 payload_json 本文を抽出して"}', 'fallback search'),
           ('m-c2', 'thr-user-claude', 'r1', 'n2', 'assistant', 0, '2026-04-01T10:00:02Z', '2026-04-01T10:00:02Z', '{"text":"payload_json から応答を復元しました","reasoning":"スキーマを確認","toolName":"read_file","toolInput":{"path":"lib.rs"},"toolOutput":"ok"}', NULL),
           ('m-c3', 'thr-user-claude', 'r1', 'n3', 'user', 0, '2026-04-01T10:00:03Z', '2026-04-01T10:00:03Z', '{"text":"","attachments":[{"path":"/fixture/dir/screenshot.png","mimeType":"image/png"}]}', NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert claude messages");

    // 2. ユーザー会話 #2: Codex (strong nativeId + parts / search_text フォールバック)
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
           VALUES (
               'thr-user-codex',
               'proj-real',
               '実 V2 Codex 会話',
               'pt-internal-codex-001',
               '{"modelSelection":{"model":"gpt-5-codex"}}',
               '2026-04-01T09:00:00Z',
               '2026-04-01T09:05:00Z',
               NULL
           )"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert thr-user-codex");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_provider_threads
           (provider_thread_id, thread_id, driver, provider_instance_id, provider_session_id, payload_json, created_at, updated_at)
           VALUES (
               'pt-internal-codex-001',
               'thr-user-codex',
               'codex-cli',
               'codex:default',
               NULL,
               '{"nativeThreadRef":{"nativeId":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","strength":"strong"}}',
               '2026-04-01T09:00:00Z',
               '2026-04-01T09:05:00Z'
           )"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert pt codex");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json, search_text)
           VALUES
           ('m-x1', 'thr-user-codex', 'r2', 'n1', 'user', 0, '2026-04-01T09:00:01Z', '2026-04-01T09:00:01Z', '{"parts":[{"type":"text","text":"パーツ配列の質問"}]}', NULL),
           ('m-x2', 'thr-user-codex', 'r2', 'n2', 'assistant', 0, '2026-04-01T09:00:02Z', '2026-04-01T09:00:02Z', '{}', 'search_text フォールバック本文')"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert codex messages");

    // 3. ユーザー会話 #3: Antigravity (weak nativeThreadRef -> DirectHandover へ安全誘導)
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
           VALUES (
               'thr-user-weak-agy',
               'proj-real',
               '実 V2 Weak Ref 会話',
               'pt-internal-agy-001',
               '{"providerInstanceId":"antigravity:local"}',
               '2026-04-01T08:00:00Z',
               '2026-04-01T08:05:00Z',
               NULL
           )"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert thr-user-weak-agy");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_provider_threads
           (provider_thread_id, thread_id, driver, provider_instance_id, provider_session_id, payload_json, created_at, updated_at)
           VALUES (
               'pt-internal-agy-001',
               'thr-user-weak-agy',
               'google-antigravity',
               'antigravity:local',
               'pt-internal-agy-001',
               '{"nativeThreadRef":{"nativeId":"weak-should-not-resume","strength":"weak"}}',
               '2026-04-01T08:00:00Z',
               '2026-04-01T08:05:00Z'
           )"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert pt agy");

    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, run_id, node_id, role, streaming, created_at, updated_at, payload_json, search_text)
           VALUES ('m-a1', 'thr-user-weak-agy', 'r3', 'n1', 'user', 0, '2026-04-01T08:00:01Z', '2026-04-01T08:00:01Z', '{"text":"弱参照の会話"}', NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert agy messages");

    // 4. 空ドラフトスレッド（最新タイムスタンプだがメッセージ 0 件 -> discover から除外）
    sqlx::query(
        r#"INSERT INTO orchestration_v2_projection_threads
           (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
           VALUES ('thr-empty-draft', 'proj-real', '空ドラフト', NULL, '{}', '2026-04-02T12:00:00Z', '2026-04-02T12:00:00Z', NULL)"#,
    )
    .execute(&live_pool)
    .await
    .expect("insert empty draft");

    // 5. 450 件の内部サブエージェント子スレッド（すべてユーザー会話より新しい updated_at）
    let mut tx = live_pool.begin().await.expect("begin tx");
    for i in 0..150 {
        let tid = format!("thread:delegated-task:sub-{i:03}");
        let mid = format!("m-del-{i:03}");
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_threads
               (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
               VALUES (?1, 'proj-real', 'Delegated Child', NULL, '{}', '2026-04-02T10:00:00Z', '2026-04-02T10:00:00Z', NULL)"#,
        )
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert delegated child");
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_messages
               (message_id, thread_id, role, created_at, payload_json)
               VALUES (?1, ?2, 'user', '2026-04-02T10:00:01Z', '{"text":"delegated child prompt"}')"#,
        )
        .bind(&mid)
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert delegated child msg");
    }
    for i in 0..150 {
        let tid = format!("thr-subagent-table-{i:03}");
        let sid = format!("sub-{i:03}");
        let mid = format!("m-sub-{i:03}");
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_threads
               (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
               VALUES (?1, 'proj-real', 'Subagent Table Child', NULL, '{}', '2026-04-02T10:01:00Z', '2026-04-02T10:01:00Z', NULL)"#,
        )
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert subagent table child");
        sqlx::query(
            "INSERT INTO orchestration_v2_projection_subagents (subagent_id, parent_thread_id, child_thread_id) VALUES (?1, 'thr-user-claude', ?2)",
        )
        .bind(&sid)
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert subagents row");
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_messages
               (message_id, thread_id, role, created_at, payload_json)
               VALUES (?1, ?2, 'user', '2026-04-02T10:01:01Z', '{"text":"subagent table prompt"}')"#,
        )
        .bind(&mid)
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert subagent table msg");
    }
    for i in 0..150 {
        let tid = format!("thr-lineage-child-{i:03}");
        let mid = format!("m-lin-{i:03}");
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_threads
               (thread_id, project_id, title, active_provider_thread_id, payload_json, created_at, updated_at, deleted_at)
               VALUES (?1, 'proj-real', 'Lineage Child', NULL, '{"lineage":{"parentThreadId":"thr-user-claude"}}', '2026-04-02T10:02:00Z', '2026-04-02T10:02:00Z', NULL)"#,
        )
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert lineage child");
        sqlx::query(
            r#"INSERT INTO orchestration_v2_projection_messages
               (message_id, thread_id, role, created_at, payload_json)
               VALUES (?1, ?2, 'user', '2026-04-02T10:02:01Z', '{"text":"lineage child prompt"}')"#,
        )
        .bind(&mid)
        .bind(&tid)
        .execute(&mut *tx)
        .await
        .expect("insert lineage child msg");
    }
    tx.commit().await.expect("commit 450 children");

    let wal_path = companion(&db_path, "-wal");
    let before_db = fs::read(&db_path).expect("read db before");
    let before_wal = fs::read(&wal_path).expect("read wal before");

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::T3Code]),
        &ctx,
        Some(50),
    );

    // 450 件の子スレッドおよび空ドラフトが完全に除外され、ユーザー会話 3 件のみ返ること
    assert_eq!(cands.len(), 3, "only 3 top-level user threads must remain");
    assert!(
        cands
            .iter()
            .all(|c| !c.file.source_session_key.contains("delegated-task")
                && !c.file.source_session_key.contains("subagent-table")
                && !c.file.source_session_key.contains("lineage-child")
                && !c.file.source_session_key.contains("empty-draft"))
    );

    let claude_cand = cands
        .iter()
        .find(|c| c.file.source_session_key == "t3_code:thr-user-claude")
        .expect("thr-user-claude discovered");
    assert_eq!(
        claude_cand.file.cwd_hint.as_deref(),
        Some("/workspace/real-app")
    );
    assert_eq!(
        claude_cand.worktree_path_hint.as_deref(),
        Some("/workspace/real-app-wt")
    );
    assert!(claude_cand.native_resume_available);
    assert_eq!(
        claude_cand.native_resume_driver_id.as_deref(),
        Some("claude-cli")
    );

    let weak_cand = cands
        .iter()
        .find(|c| c.file.source_session_key == "t3_code:thr-user-weak-agy")
        .expect("thr-user-weak-agy discovered");
    assert!(!weak_cand.native_resume_available);
    assert!(weak_cand.native_resume_driver_id.is_none());
    assert_eq!(weak_cand.source_provider_hint.as_deref(), Some("acp:agy"));

    // parse_session: Claude 会話の本文・添付ベース名・真の nativeId・modelSelection 検証
    let claude_bundle = registry
        .parse_session(
            ImportSourceKind::T3Code,
            &db_path,
            Some("t3_code:thr-user-claude"),
        )
        .expect("parse thr-user-claude");
    assert_eq!(
        claude_bundle.conversation.upstream_session_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert!(claude_bundle.conversation.native_resume_supported);
    assert_eq!(
        claude_bundle
            .conversation
            .native_resume_driver_id
            .as_deref(),
        Some("claude-cli")
    );
    assert_eq!(claude_bundle.model_hint.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(
        claude_bundle.worktree_path_hint.as_deref(),
        Some("/workspace/real-app-wt")
    );
    assert_eq!(claude_bundle.conversation.turns.len(), 3);
    assert_eq!(
        claude_bundle.conversation.turns[0].text,
        "V2 payload_json 本文を抽出して"
    );
    assert_eq!(
        claude_bundle.conversation.turns[1].reasoning.as_deref(),
        Some("スキーマを確認")
    );
    assert_eq!(
        claude_bundle.conversation.turns[1].tool_name.as_deref(),
        Some("read_file")
    );
    assert_eq!(
        claude_bundle.conversation.turns[2].text,
        "[attachment: screenshot.png]"
    );

    // parse_session: Codex 会話の parts + search_text フォールバック・真の nativeId 検証
    let codex_bundle = registry
        .parse_session(
            ImportSourceKind::T3Code,
            &db_path,
            Some("t3_code:thr-user-codex"),
        )
        .expect("parse thr-user-codex");
    assert_eq!(
        codex_bundle.conversation.upstream_session_id.as_deref(),
        Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
    );
    assert_eq!(
        codex_bundle.conversation.native_resume_driver_id.as_deref(),
        Some("acp:codex")
    );
    assert_eq!(codex_bundle.conversation.turns.len(), 2);
    assert_eq!(codex_bundle.conversation.turns[0].text, "パーツ配列の質問");
    assert_eq!(
        codex_bundle.conversation.turns[1].text,
        "search_text フォールバック本文"
    );

    // parse_session: weak nativeThreadRef は内部 ID を誤用せず upstream_session_id = None
    let weak_bundle = registry
        .parse_session(
            ImportSourceKind::T3Code,
            &db_path,
            Some("t3_code:thr-user-weak-agy"),
        )
        .expect("parse thr-user-weak-agy");
    assert!(weak_bundle.conversation.upstream_session_id.is_none());
    assert!(!weak_bundle.conversation.native_resume_supported);

    // 明示指定時は子スレッド ID でも parse_session できること
    let explicit_child = registry
        .parse_session(
            ImportSourceKind::T3Code,
            &db_path,
            Some("t3_code:thread:delegated-task:sub-000"),
        )
        .expect("explicit child parse_session must still be allowed");
    assert_eq!(explicit_child.conversation.turns.len(), 1);

    // 元 DB / WAL バイト不変検証
    assert_eq!(fs::read(&db_path).expect("read db after"), before_db);
    assert_eq!(fs::read(&wal_path).expect("read wal after"), before_wal);

    live_pool.close().await;
}
