//! Cline・Roo Code・Continue・Aider インポーターと 12 ツール横断誤認ゼロ検証テスト。

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{DiscoverContext, ImportedRole};
use nexum_importer::ImporterRegistry;
use nexum_importer::cline_family::resolve_default_task_roots_with_env as cline_resolve_roots;
use nexum_importer::continue_dev::resolve_default_roots_with_env as continue_resolve_roots;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use tempfile::TempDir;

#[test]
fn clineとroo_codeが1タスク1候補かつ相互誤認ゼロでcwd復元できる() {
    let dir = TempDir::new().expect("tempdir");

    // Cline タスクフォルダ（api_conversation_history.json + ui_messages.json 両方あり）
    let cline_task = dir
        .path()
        .join("globalStorage")
        .join("saoudrizwan.claude-dev")
        .join("tasks")
        .join("cline-task-100");
    fs::create_dir_all(&cline_task).expect("mkdir cline task");
    fs::write(
        cline_task.join("api_conversation_history.json"),
        r#"[
            {"role":"user","content":[{"type":"text","text":"<task>Cline でテスト修正</task><environment_details>\n# Current Working Directory (/workspace/cline-repo)\n</environment_details>"}]},
            {"role":"assistant","content":[{"type":"thinking","thinking":"差分確認"},{"type":"text","text":"修正完了しました"}]}
        ]"#,
    )
    .expect("write cline api history");
    fs::write(
        cline_task.join("ui_messages.json"),
        r#"[{"type":"say","say":"task","text":"Cline でテスト修正"}]"#,
    )
    .expect("write cline ui messages");

    // Roo Code タスクフォルダ（rooveterinaryinc.roo-cline + history_item.json）
    let roo_task = dir
        .path()
        .join("globalStorage")
        .join("rooveterinaryinc.roo-cline")
        .join("tasks")
        .join("roo-task-200");
    fs::create_dir_all(&roo_task).expect("mkdir roo task");
    fs::write(
        roo_task.join("history_item.json"),
        r#"{"id":"roo-task-200","mode":"code","task":"Roo リファクタリング","workspace":"/workspace/roo-repo"}"#,
    )
    .expect("write roo history_item");
    fs::write(
        roo_task.join("api_conversation_history.json"),
        r#"[
            {"role":"user","content":"関数を分割して"},
            {"role":"assistant","content":"分割しました"}
        ]"#,
    )
    .expect("write roo api history");

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };

    let cline_cands =
        registry.discover_candidates_with_context(Some(&[ImportSourceKind::Cline]), &ctx, Some(50));
    assert_eq!(
        cline_cands.len(),
        1,
        "api + ui が 1 タスクに統合され Roo を誤認しない"
    );
    assert_eq!(
        cline_cands[0].file.source_session_key,
        "cline:cline-task-100"
    );
    assert_eq!(
        cline_cands[0].file.cwd_hint.as_deref(),
        Some("/workspace/cline-repo")
    );

    let roo_cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::RooCode]),
        &ctx,
        Some(50),
    );
    assert_eq!(roo_cands.len(), 1, "Roo は Cline を誤認しない");
    assert_eq!(
        roo_cands[0].file.source_session_key,
        "roo_code:roo-task-200"
    );
    assert_eq!(
        roo_cands[0].file.cwd_hint.as_deref(),
        Some("/workspace/roo-repo")
    );

    let parsed_cline = registry
        .parse_file(
            ImportSourceKind::Cline,
            &cline_task.join("api_conversation_history.json"),
        )
        .expect("parse cline");
    assert_eq!(parsed_cline.turns[0].text, "Cline でテスト修正");
    assert_eq!(parsed_cline.turns[1].reasoning.as_deref(), Some("差分確認"));

    // 3OS パス解決検証
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("APPDATA", r"C:\Users\dev-fixture\AppData\Roaming"),
        ("USERPROFILE", r"C:\Users\dev-fixture"),
        ("HOME", "/Users/dev-fixture"),
    ]);
    let get = |k: &str| env_map.get(k).map(|v| (*v).to_owned());
    assert!(cline_resolve_roots("windows", ImportSourceKind::Cline, get).len() >= 4);
    assert!(cline_resolve_roots("macos", ImportSourceKind::RooCode, get).len() >= 3);
}

#[test]
fn continue_devがsessions_jsonインデックスを除外しつつセッションjsonを復元する() {
    let dir = TempDir::new().expect("tempdir");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    fs::write(
        sessions_dir.join("sessions.json"),
        r#"[{"sessionId":"cont-001","title":"Continue 相談","workspaceDirectory":"file:///Users/dev-fixture/projects/cont-app","dateCreated":"1710000030000"}]"#,
    )
    .expect("write sessions.json");
    fs::write(
        sessions_dir.join("cont-001.json"),
        r#"{
            "sessionId": "cont-001",
            "title": "Continue 相談",
            "workspaceDirectory": "file:///Users/dev-fixture/projects/cont-app",
            "history": [
                {"message": {"role": "user", "content": "このモジュールの責務は？"}},
                {"message": {"role": "assistant", "content": "ルーティングと検証を担当します", "thinking": "構造を確認"}}
            ]
        }"#,
    )
    .expect("write cont-001.json");

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::ContinueDev]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 1, "sessions.json は候補から除外される");
    assert_eq!(cands[0].file.source_session_key, "continue_dev:cont-001");
    assert_eq!(
        cands[0].file.cwd_hint.as_deref(),
        Some("/Users/dev-fixture/projects/cont-app")
    );

    let conv = registry
        .parse_file(
            ImportSourceKind::ContinueDev,
            &sessions_dir.join("cont-001.json"),
        )
        .expect("parse continue session");
    assert_eq!(conv.turns.len(), 2);
    assert_eq!(conv.turns[1].reasoning.as_deref(), Some("構造を確認"));

    let env_map: HashMap<&str, &str> = HashMap::from([
        ("CONTINUE_GLOBAL_DIR", "/custom/continue"),
        ("HOME", "/Users/dev-fixture"),
    ]);
    let roots = continue_resolve_roots(|k| env_map.get(k).map(|v| (*v).to_owned()));
    assert_eq!(roots.len(), 2);
}

#[test]
fn aiderマルチセッションmarkdownが個別キー抽出とノイズ除去と登録ws探索に対応する() {
    let dir = TempDir::new().expect("tempdir");
    let proj_dir = dir.path().join("aider-project");
    fs::create_dir_all(&proj_dir).expect("mkdir proj");
    let hist_path = proj_dir.join(".aider.chat.history.md");
    fs::write(
        &hist_path,
        concat!(
            "# aider chat started at 2026-04-10 09:00:00\n",
            "> Aider v0.80.0\n",
            "> Model: sonnet\n",
            "#### 最初のセッションの質問\n",
            "#### 2行目の補足\n",
            "最初の回答です。\n",
            "> Tokens: 1.2k sent, 300 received.\n",
            "\n",
            "# aider chat started at 2026-04-11 10:30:00\n",
            "#### 2番目のセッション\n",
            "2番目の回答です。\n",
        ),
    )
    .expect("write aider history");

    let registry = ImporterRegistry::with_builtin();
    let canonical_proj_dir = fs::canonicalize(&proj_dir).unwrap_or_else(|_| proj_dir.clone());
    let ctx = DiscoverContext {
        explicit_roots: Vec::new(),
        registered_workspace_roots: vec![proj_dir.clone()],
        per_source_limit: 50,
    };
    let cands: Vec<_> = registry
        .discover_candidates_with_context(Some(&[ImportSourceKind::Aider]), &ctx, Some(50))
        .into_iter()
        .filter(|c| {
            let cand_canonical =
                fs::canonicalize(&c.file.path).unwrap_or_else(|_| c.file.path.clone());
            cand_canonical.starts_with(&canonical_proj_dir)
        })
        .collect();
    assert_eq!(cands.len(), 2, "見出しごとに 2 セッション候補へ分割");

    // explicit_roots + per_source_limit=1 では最新（2 番目）セッションが優先返却される
    let latest_ctx = DiscoverContext {
        explicit_roots: vec![proj_dir.clone()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 1,
    };
    let latest_cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::Aider]),
        &latest_ctx,
        Some(1),
    );
    assert_eq!(latest_cands.len(), 1);
    assert!(
        latest_cands[0]
            .file
            .source_session_key
            .contains("2026-04-11-103000"),
        "limit=1 で最新セッションが返ること"
    );

    let first_cand = cands
        .iter()
        .find(|c| c.file.source_session_key.contains("2026-04-10-090000"))
        .expect("first aider session");
    let b1 = registry
        .parse_session(
            ImportSourceKind::Aider,
            &hist_path,
            Some(&first_cand.file.source_session_key),
        )
        .expect("parse first aider session");
    assert_eq!(b1.conversation.turns.len(), 2);
    assert_eq!(b1.conversation.turns[0].role, ImportedRole::User);
    assert_eq!(
        b1.conversation.turns[0].text,
        "最初のセッションの質問\n2行目の補足"
    );
    assert_eq!(b1.conversation.turns[1].text, "最初の回答です。");
    assert!(!b1.conversation.turns[1].text.contains("Tokens:"));
    assert!(b1.conversation.cwd_hint.as_deref().is_some());

    // parse_file (キー未指定) は最新（2 番目）ブロックを返す
    let latest = registry
        .parse_file(ImportSourceKind::Aider, &hist_path)
        .expect("parse latest aider");
    assert_eq!(latest.turns[0].text, "2番目のセッション");
}

#[tokio::test]
async fn 全12ツール混在ディレクトリでクロスソース誤判定が0件である() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    // 1. T3 Code (statev2.sqlite)
    {
        let p = root.join("t3").join("statev2.sqlite");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&p)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT); INSERT INTO orchestration_v2_projection_threads VALUES ('t3-x', 'T3 Cross', '/ws/t3');")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    // 2. OpenCode (opencode.db)
    {
        let p = root.join("oc").join("opencode.db");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&p)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE session (id TEXT PRIMARY KEY, title TEXT, directory TEXT); INSERT INTO session VALUES ('oc-x', 'OC Cross', '/ws/oc');")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    // 3. Cursor (state.vscdb)
    {
        let p = root.join("cur").join("state.vscdb");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&p)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT); INSERT INTO cursorDiskKV VALUES ('composerData:cur-x', '{\"composerId\":\"cur-x\",\"name\":\"Cursor Cross\",\"conversation\":[{\"type\":1,\"text\":\"hi\"}]}');")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    // 4. Antigravity
    let agy_dir = root
        .join("agy")
        .join("brain")
        .join("agy-x")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_dir).unwrap();
    fs::write(
        agy_dir.join("transcript.jsonl"),
        "{\"step_index\":0,\"author\":\"user\",\"text\":\"AGY Cross\"}\n",
    )
    .unwrap();

    // 5. Claude Code
    fs::write(
        root.join("claude_x.jsonl"),
        "{\"type\":\"user\",\"sessionId\":\"cl-x\",\"message\":{\"role\":\"user\",\"content\":\"Claude Cross\"}}\n",
    )
    .unwrap();

    // 6. Codex
    fs::write(
        root.join("codex_x.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-x\"}}\n{\"type\":\"response_item\",\"payload\":{\"type\":\"user_message\",\"message\":\"Codex Cross\"}}\n",
    )
    .unwrap();

    // 7. Gemini CLI
    fs::write(
        root.join("gemini_x.json"),
        "{\"sessionId\":\"gm-x\",\"messages\":[{\"type\":\"user\",\"content\":\"Gemini Cross\"},{\"type\":\"gemini\",\"content\":\"ok\"}]}",
    )
    .unwrap();

    // 8. GitHub Copilot Chat
    fs::write(
        root.join("copilot_x.json"),
        "{\"version\":3,\"sessionId\":\"cp-x\",\"responderUsername\":\"GitHub Copilot\",\"requests\":[{\"message\":{\"text\":\"Copilot Cross\"},\"response\":[{\"value\":\"ok\"}]}]}",
    )
    .unwrap();

    // 9. Cline
    let cline_dir = root
        .join("saoudrizwan.claude-dev")
        .join("tasks")
        .join("cln-x");
    fs::create_dir_all(&cline_dir).unwrap();
    fs::write(
        cline_dir.join("api_conversation_history.json"),
        "[{\"role\":\"user\",\"content\":\"Cline Cross\"}]",
    )
    .unwrap();

    // 10. Roo Code
    let roo_dir = root
        .join("rooveterinaryinc.roo-cline")
        .join("tasks")
        .join("roo-x");
    fs::create_dir_all(&roo_dir).unwrap();
    fs::write(
        roo_dir.join("api_conversation_history.json"),
        "[{\"role\":\"user\",\"content\":\"Roo Cross\"}]",
    )
    .unwrap();

    // 11. Continue
    fs::write(
        root.join("continue_x.json"),
        "{\"sessionId\":\"cnt-x\",\"workspaceDirectory\":\"/ws/cnt\",\"history\":[{\"message\":{\"role\":\"user\",\"content\":\"Continue Cross\"}}]}",
    )
    .unwrap();

    // 12. Aider
    let aider_dir = root.join("aider_ws");
    fs::create_dir_all(&aider_dir).unwrap();
    fs::write(
        aider_dir.join(".aider.chat.history.md"),
        "# aider chat started at 2026-04-12 12:00:00\n#### Aider Cross\nAnswer\n",
    )
    .unwrap();

    let registry = ImporterRegistry::with_builtin();
    let ctx = DiscoverContext {
        explicit_roots: vec![PathBuf::from(root)],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(None, &ctx, Some(100));

    let mut counts: HashMap<ImportSourceKind, usize> = HashMap::new();
    for c in &cands {
        *counts.entry(c.file.source_kind).or_insert(0) += 1;
    }

    let all_12 = [
        ImportSourceKind::T3Code,
        ImportSourceKind::Antigravity,
        ImportSourceKind::ClaudeCode,
        ImportSourceKind::Codex,
        ImportSourceKind::GeminiCli,
        ImportSourceKind::Opencode,
        ImportSourceKind::Cursor,
        ImportSourceKind::GithubCopilot,
        ImportSourceKind::Cline,
        ImportSourceKind::RooCode,
        ImportSourceKind::ContinueDev,
        ImportSourceKind::Aider,
    ];
    for kind in all_12 {
        assert_eq!(
            counts.get(&kind).copied().unwrap_or(0),
            1,
            "expected exactly 1 candidate for {} (got {:?})",
            kind.as_str(),
            counts
        );
    }
    assert_eq!(
        cands.len(),
        12,
        "全 12 ツールが 1 件ずつ、誤判定・重複ゼロで検出"
    );
}
