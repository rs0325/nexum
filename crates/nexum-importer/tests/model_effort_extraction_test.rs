#![forbid(unsafe_code)]
//! Issue #223: 全主要インポーターにおける最新モデル・推論レベル（Effort）抽出の結合テスト。

use std::fs;
use std::path::Path;

use nexum_core::importer::SessionImporter;
use nexum_importer::{
    AntigravityImporter, ClaudeCodeImporter, CodexImporter, GeminiCliImporter, OpenCodeImporter,
    T3CodeImporter,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tempfile::TempDir;

async fn create_sqlite_pool(path: &Path) -> sqlx::SqlitePool {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .expect("open sqlite db")
}

#[test]
fn t3_code_extracts_model_and_effort_from_object_and_array_options() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("statev2.sqlite");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let pool = create_sqlite_pool(&db_path).await;
        sqlx::query(
            "CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_root TEXT,
                default_provider TEXT,
                model_selection_json TEXT,
                payload_json TEXT,
                updated_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .expect("create threads");

        sqlx::query(
            "CREATE TABLE orchestration_v2_projection_messages (
                id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                role TEXT,
                payload_json TEXT,
                seq INTEGER
            )",
        )
        .execute(&pool)
        .await
        .expect("create messages");

        // 1. options がオブジェクト形式（reasoningEffort: "xhigh" -> "extra"）
        sqlx::query(
            "INSERT INTO orchestration_v2_projection_threads
             (thread_id, title, workspace_root, default_provider, model_selection_json, payload_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind("th-obj")
        .bind("T3 Object Options")
        .bind(dir.path().to_string_lossy().as_ref())
        .bind("codex")
        .bind(r#"{"provider":"codex","model":"gpt-5.4","options":{"reasoningEffort":"xhigh"}}"#)
        .bind(r#"{}"#)
        .bind(1_700_000_000_000_i64)
        .execute(&pool)
        .await
        .expect("insert th-obj");

        sqlx::query(
            "INSERT INTO orchestration_v2_projection_messages (id, thread_id, role, payload_json, seq)
             VALUES ('m1', 'th-obj', 'user', '{\"text\":\"hello\"}', 1)",
        )
        .execute(&pool)
        .await
        .expect("insert msg1");

        // 2. options が配列形式（[{id: "thought_level", value: "high"}]）
        sqlx::query(
            "INSERT INTO orchestration_v2_projection_threads
             (thread_id, title, workspace_root, default_provider, model_selection_json, payload_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind("th-arr")
        .bind("T3 Array Options")
        .bind(dir.path().to_string_lossy().as_ref())
        .bind("antigravity")
        .bind(r#"{}"#)
        .bind(r#"{"modelSelection":{"provider":"antigravity","model":"gemini-2.5-pro","options":[{"id":"thought_level","value":"high"}]}}"#)
        .bind(1_700_000_000_100_i64)
        .execute(&pool)
        .await
        .expect("insert th-arr");

        sqlx::query(
            "INSERT INTO orchestration_v2_projection_messages (id, thread_id, role, payload_json, seq)
             VALUES ('m2', 'th-arr', 'user', '{\"text\":\"hi\"}', 1)",
        )
        .execute(&pool)
        .await
        .expect("insert msg2");

        pool.close().await;
    });

    let importer = T3CodeImporter;

    let obj_bundle = importer
        .parse_session(&db_path, Some("t3_code:th-obj"))
        .expect("parse th-obj");
    assert_eq!(obj_bundle.model_hint.as_deref(), Some("gpt-5.4"));
    assert_eq!(obj_bundle.reasoning_effort_hint.as_deref(), Some("extra"));

    let arr_bundle = importer
        .parse_session(&db_path, Some("t3_code:th-arr"))
        .expect("parse th-arr");
    assert_eq!(arr_bundle.model_hint.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(arr_bundle.reasoning_effort_hint.as_deref(), Some("high"));

    // 3. JSON エクスポートの最新ターン補完
    let export_path = dir.path().join("t3_export.json");
    fs::write(
        &export_path,
        r#"{
            "thread": {
                "id": "th-exp",
                "title": "Exported",
                "modelSelection": { "model": "gpt-5.2-codex", "options": { "effort": "low" } }
            },
            "messages": [
                { "role": "user", "text": "first" },
                { "role": "assistant", "text": "second", "model": "gpt-5.4", "effort": "high" }
            ]
        }"#,
    )
    .expect("write export");
    let exp_bundle = importer
        .parse_session(&export_path, None)
        .expect("parse export");
    assert_eq!(exp_bundle.model_hint.as_deref(), Some("gpt-5.4"));
    assert_eq!(exp_bundle.reasoning_effort_hint.as_deref(), Some("high"));
}

#[test]
fn codex_extracts_latest_turn_context_model_and_effort() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("rollout.jsonl");
    let lines = [
        r#"{"type":"session_meta","payload":{"id":"codex-sess-1","cwd":"/repo","model":"gpt-5.2-codex"}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-5.3-codex","effort":"low"}}"#,
        r#"{"type":"response_item","payload":{"type":"user_message","message":"step 1"}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-5.4","collaboration_mode":{"settings":{"reasoning_effort":"xhigh"}}}}"#,
        r#"{"type":"response_item","payload":{"type":"agent_message","message":"done"}}"#,
    ]
    .join("\n");
    fs::write(&path, lines).expect("write codex jsonl");

    let bundle = CodexImporter
        .parse_session(&path, None)
        .expect("parse codex");
    assert_eq!(bundle.model_hint.as_deref(), Some("gpt-5.4"));
    assert_eq!(bundle.reasoning_effort_hint.as_deref(), Some("extra"));
}

#[test]
fn claude_code_extracts_latest_model_and_effort_ignoring_synthetic() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("claude.jsonl");
    let lines = [
        r#"{"type":"user","sessionId":"claude-sess-1","cwd":"/repo","message":{"role":"user","content":"hello"}}"#,
        r#"{"type":"assistant","sessionId":"claude-sess-1","effort":"medium","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"first"}]}}"#,
        r#"{"type":"assistant","sessionId":"claude-sess-1","message":{"role":"assistant","model":"claude-opus-4-6","thinking":{"level":"max"},"content":[{"type":"text","text":"second"}]}}"#,
        r#"{"type":"assistant","sessionId":"claude-sess-1","message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"synthetic"}]}}"#,
    ]
    .join("\n");
    fs::write(&path, lines).expect("write claude jsonl");

    let bundle = ClaudeCodeImporter
        .parse_session(&path, None)
        .expect("parse claude");
    assert_eq!(bundle.model_hint.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(bundle.reasoning_effort_hint.as_deref(), Some("extra"));
}

#[test]
fn gemini_cli_extracts_latest_model_and_effort() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("session-gem.json");
    fs::write(
        &path,
        r#"{
            "sessionId": "gem-sess-1",
            "model": "gemini-2.5-flash",
            "thinkingLevel": "low",
            "messages": [
                { "type": "user", "content": "hi" },
                { "type": "gemini", "modelName": "gemini-2.5-pro", "thinkingLevel": "high", "content": "hello" }
            ]
        }"#,
    )
    .expect("write gemini json");

    let bundle = GeminiCliImporter
        .parse_session(&path, None)
        .expect("parse gemini");
    assert_eq!(bundle.model_hint.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(bundle.reasoning_effort_hint.as_deref(), Some("high"));
}

#[test]
fn opencode_extracts_latest_model_and_effort_from_sqlite_and_json() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("opencode.db");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let pool = create_sqlite_pool(&db_path).await;
        sqlx::query(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                title TEXT,
                directory TEXT,
                data TEXT,
                time_updated INTEGER
            )",
        )
        .execute(&pool)
        .await
        .expect("create session");
        sqlx::query(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT,
                data TEXT,
                content TEXT,
                time_created INTEGER
            )",
        )
        .execute(&pool)
        .await
        .expect("create message");

        sqlx::query(
            "INSERT INTO session (id, title, directory, data, time_updated)
             VALUES ('oc-1', 'OC Test', '/repo', '{\"modelID\":\"openai/gpt-4.1\",\"variant\":\"low\"}', 1000)",
        )
        .execute(&pool)
        .await
        .expect("insert session");
        sqlx::query(
            "INSERT INTO message (id, session_id, role, data, content, time_created)
             VALUES ('m1', 'oc-1', 'user', '{\"role\":\"user\"}', 'question', 1001)",
        )
        .execute(&pool)
        .await
        .expect("insert m1");
        sqlx::query(
            "INSERT INTO message (id, session_id, role, data, content, time_created)
             VALUES ('m2', 'oc-1', 'assistant', '{\"role\":\"assistant\",\"model\":{\"modelID\":\"anthropic/claude-opus-4-6\"},\"variant\":\"high\"}', 'answer', 1002)",
        )
        .execute(&pool)
        .await
        .expect("insert m2");

        pool.close().await;
    });

    let bundle = OpenCodeImporter
        .parse_session(&db_path, Some("opencode:oc-1"))
        .expect("parse opencode sqlite");
    assert_eq!(
        bundle.model_hint.as_deref(),
        Some("anthropic/claude-opus-4-6")
    );
    assert_eq!(bundle.reasoning_effort_hint.as_deref(), Some("high"));
}

#[test]
fn antigravity_extracts_latest_model_and_effort() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("transcript.jsonl");
    let lines = [
        r#"{"step_index":0,"conversation_id":"agy-conv-1","author":"user","text":"hello","model":"gemini-2.5-flash","thought_level":"low"}"#,
        r#"{"step_index":1,"conversation_id":"agy-conv-1","author":"model","text":"world","metadata":{"modelName":"claude-sonnet-4-6","thoughtLevel":"xhigh"}}"#,
    ]
    .join("\n");
    fs::write(&path, lines).expect("write agy jsonl");

    let bundle = AntigravityImporter
        .parse_session(&path, None)
        .expect("parse agy");
    assert_eq!(bundle.model_hint.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(bundle.reasoning_effort_hint.as_deref(), Some("extra"));
}

#[test]
fn partial_updates_preserve_previous_model_or_effort_across_turns() {
    let dir = TempDir::new().expect("tempdir");

    // ターン 1 で model のみ、ターン 2 で effort のみ -> 両方保持
    let path_a = dir.path().join("codex_partial_a.jsonl");
    let lines_a = [
        r#"{"type":"session_meta","payload":{"id":"codex-partial-a","cwd":"/repo"}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
        r#"{"type":"response_item","payload":{"type":"user_message","message":"turn 1"}}"#,
        r#"{"type":"turn_context","payload":{"effort":"high"}}"#,
        r#"{"type":"response_item","payload":{"type":"agent_message","message":"turn 2"}}"#,
    ]
    .join("\n");
    fs::write(&path_a, lines_a).expect("write partial a");
    let bundle_a = CodexImporter
        .parse_session(&path_a, None)
        .expect("parse partial a");
    assert_eq!(bundle_a.model_hint.as_deref(), Some("gpt-5.4"));
    assert_eq!(bundle_a.reasoning_effort_hint.as_deref(), Some("high"));

    // 逆順: ターン 1 で effort のみ、ターン 2 で model のみ -> 両方保持
    let path_b = dir.path().join("codex_partial_b.jsonl");
    let lines_b = [
        r#"{"type":"session_meta","payload":{"id":"codex-partial-b","cwd":"/repo"}}"#,
        r#"{"type":"turn_context","payload":{"effort":"low"}}"#,
        r#"{"type":"response_item","payload":{"type":"user_message","message":"turn 1"}}"#,
        r#"{"type":"turn_context","payload":{"model":"o3"}}"#,
        r#"{"type":"response_item","payload":{"type":"agent_message","message":"turn 2"}}"#,
    ]
    .join("\n");
    fs::write(&path_b, lines_b).expect("write partial b");
    let bundle_b = CodexImporter
        .parse_session(&path_b, None)
        .expect("parse partial b");
    assert_eq!(bundle_b.model_hint.as_deref(), Some("o3"));
    assert_eq!(bundle_b.reasoning_effort_hint.as_deref(), Some("low"));
}

#[test]
fn crafted_model_hints_are_sanitized_to_none() {
    let dir = TempDir::new().expect("tempdir");
    let huge = "m".repeat(129);
    let crafted_cases = [
        "--evil-flag",
        "%OPENAI_API_KEY%&calc",
        "gpt-5.4|whoami",
        "gpt-5.4\n--inject",
        huge.as_str(),
    ];

    for (idx, crafted) in crafted_cases.iter().enumerate() {
        let path = dir.path().join(format!("crafted_{idx}.jsonl"));
        let lines = [
            serde_json::json!({
                "type": "session_meta",
                "payload": { "id": format!("codex-crafted-{idx}"), "cwd": "/repo" }
            })
            .to_string(),
            serde_json::json!({
                "type": "turn_context",
                "payload": { "model": crafted, "effort": "medium" }
            })
            .to_string(),
            serde_json::json!({
                "type": "response_item",
                "payload": { "type": "user_message", "message": "hello" }
            })
            .to_string(),
        ]
        .join("\n");
        fs::write(&path, lines).expect("write crafted jsonl");
        let bundle = CodexImporter
            .parse_session(&path, None)
            .expect("parse crafted");
        assert_eq!(
            bundle.model_hint, None,
            "crafted model_hint must be rejected: {crafted:?}"
        );
        assert_eq!(bundle.reasoning_effort_hint.as_deref(), Some("medium"));
    }
}

#[test]
fn gemini_thinking_config_level_and_codex_session_meta_payload_precedence_and_t3_v2_events_message()
{
    let dir = TempDir::new().expect("tempdir");

    // 1. Gemini CLI: thinkingConfig.level 抽出
    let gem_path = dir.path().join("session-level.json");
    fs::write(
        &gem_path,
        r#"{
            "sessionId": "gem-level-1",
            "messages": [
                { "type": "user", "content": "hi" },
                { "type": "gemini", "model": "gemini-2.5-pro", "thinkingConfig": { "level": "high" }, "content": "ok" }
            ]
        }"#,
    )
    .expect("write gemini level json");
    let gem_bundle = GeminiCliImporter
        .parse_session(&gem_path, None)
        .expect("parse gemini level");
    assert_eq!(gem_bundle.model_hint.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(gem_bundle.reasoning_effort_hint.as_deref(), Some("high"));

    // 2. Codex: session_meta で外側 obj より内側 payload が優先されること
    let codex_path = dir.path().join("codex_meta_prec.jsonl");
    let codex_lines = [
        r#"{"type":"session_meta","model":"gpt-4.1","effort":"low","payload":{"id":"codex-prec","cwd":"/repo","model":"gpt-5.4","effort":"high"}}"#,
        r#"{"type":"response_item","payload":{"type":"user_message","message":"hello"}}"#,
    ]
    .join("\n");
    fs::write(&codex_path, codex_lines).expect("write codex prec");
    let codex_bundle = CodexImporter
        .parse_session(&codex_path, None)
        .expect("parse codex prec");
    assert_eq!(codex_bundle.model_hint.as_deref(), Some("gpt-5.4"));
    assert_eq!(codex_bundle.reasoning_effort_hint.as_deref(), Some("high"));

    // 3. T3 Code: V2 イベントフォールバック内の message オブジェクトからモデル・Effort 抽出
    let db_path = dir.path().join("t3_v2_events.sqlite");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let pool = create_sqlite_pool(&db_path).await;
        sqlx::query(
            "CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_root TEXT,
                default_provider TEXT,
                updated_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .expect("create threads");
        sqlx::query(
            "CREATE TABLE orchestration_v2_events (
                seq INTEGER PRIMARY KEY,
                thread_id TEXT NOT NULL,
                event_type TEXT,
                payload_json TEXT,
                created_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .expect("create events");
        sqlx::query(
            "INSERT INTO orchestration_v2_projection_threads (thread_id, title, workspace_root, default_provider, updated_at)
             VALUES ('th-ev', 'V2 Events', '/repo', 'codex', 1000)",
        )
        .execute(&pool)
        .await
        .expect("insert thread");
        sqlx::query(
            "INSERT INTO orchestration_v2_events (seq, thread_id, event_type, payload_json, created_at)
             VALUES (1, 'th-ev', 'message_appended', '{\"message\":{\"role\":\"assistant\",\"text\":\"hello\",\"model\":\"gpt-5.4\",\"options\":{\"reasoningEffort\":\"xhigh\"}}}', 1001)",
        )
        .execute(&pool)
        .await
        .expect("insert event");
        pool.close().await;
    });
    let ev_bundle = T3CodeImporter
        .parse_session(&db_path, Some("t3_code:th-ev"))
        .expect("parse t3 v2 events");
    assert_eq!(ev_bundle.model_hint.as_deref(), Some("gpt-5.4"));
    assert_eq!(ev_bundle.reasoning_effort_hint.as_deref(), Some("extra"));
}
