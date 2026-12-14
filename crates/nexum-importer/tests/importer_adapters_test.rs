//! 5 ソース読み取り専用インポーター・レジストリ・安全性境界の統合テスト。

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexum_contracts::{ImportSourceKind, NormalizedAgentEvent, TurnStopReason};
use nexum_core::importer::{
    DiscoveredSourceFile, ImportError, ImportedConversation, ImportedRole, ImportedTurn,
    SessionImporter,
};
use nexum_core::security::{MAX_IMPORT_FILE_BYTES, SecurityError};
use nexum_importer::common::{
    MAX_TOOL_PREVIEW_CHARS, map_security_error, parse_timestamp_ms, turns_to_normalized_events,
    walk_regular_files,
};
use nexum_importer::{
    CLAUDE_CODE_NATIVE_DRIVER_ID, CODEX_NATIVE_DRIVER_ID, DEFAULT_MAX_DISCOVER_DEPTH,
    GEMINI_CLI_NATIVE_DRIVER_ID, ImporterRegistry, OPENCODE_NATIVE_DRIVER_ID,
    conversation_to_fts_entries, conversation_to_fts_messages, normalize_display_hint,
    sanitize_upstream_session_id,
};
use serde_json::json;
use tempfile::TempDir;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[test]
fn codexフィクスチャが正規化されlayer2ネイティブ再開が有効になる() {
    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse(
            ImportSourceKind::Codex,
            &fixture_path("codex_rollout.jsonl"),
        )
        .expect("codex fixture should parse");

    assert_eq!(conv.source_kind, ImportSourceKind::Codex);
    assert_eq!(conv.upstream_session_id.as_deref(), Some("codex-sess-001"));
    assert_eq!(conv.source_session_key, "codex:codex-sess-001");
    assert_eq!(conv.cwd_hint.as_deref(), Some("workspace/demo-repo"));
    assert_eq!(conv.source_file_sha256.len(), 64);
    assert!(conv.native_resume_supported);
    assert_eq!(
        conv.native_resume_driver_id.as_deref(),
        Some(CODEX_NATIVE_DRIVER_ID)
    );
    assert_eq!(conv.skipped_lines, 0);
    assert_eq!(conv.turns.len(), 5);
    assert_eq!(conv.turns[0].role, ImportedRole::User);
    assert_eq!(conv.turns[1].reasoning.as_deref(), Some("構成を確認する"));
    assert_eq!(conv.turns[2].tool_name.as_deref(), Some("read_file"));
    assert!(conv.normalized_events.iter().any(|ev| matches!(
        ev,
        NormalizedAgentEvent::ExternalSessionBound { external_session_id }
            if external_session_id == "codex-sess-001"
    )));

    let fts = conversation_to_fts_messages(&conv);
    assert!(fts.len() >= 4);
}

#[test]
fn gemini_cliのjsonとjsonl両形式が正規化されlayer2が有効になる() {
    let registry = ImporterRegistry::with_builtin_and_extensions();

    let json_conv = registry
        .parse(
            ImportSourceKind::GeminiCli,
            &fixture_path("gemini_legacy.json"),
        )
        .expect("gemini json fixture should parse");
    assert_eq!(
        json_conv.upstream_session_id.as_deref(),
        Some("gemini-sess-json-001")
    );
    assert_eq!(
        json_conv.source_session_key,
        "gemini_cli:gemini-sess-json-001"
    );
    assert!(json_conv.native_resume_supported);
    assert_eq!(
        json_conv.native_resume_driver_id.as_deref(),
        Some(GEMINI_CLI_NATIVE_DRIVER_ID)
    );
    assert_eq!(json_conv.turns.len(), 2);
    assert_eq!(json_conv.turns[1].tool_name.as_deref(), Some("list_dir"));
    assert_eq!(
        json_conv.turns[1].reasoning.as_deref(),
        Some("既存テストを確認する")
    );

    let jsonl_conv = registry
        .parse(
            ImportSourceKind::GeminiCli,
            &fixture_path("gemini_session.jsonl"),
        )
        .expect("gemini jsonl fixture should parse");
    assert_eq!(
        jsonl_conv.upstream_session_id.as_deref(),
        Some("gemini-sess-jsonl-002")
    );
    assert_eq!(jsonl_conv.title, "Gemini JSONL テスト");
    assert!(jsonl_conv.native_resume_supported);
    assert_eq!(
        jsonl_conv.native_resume_driver_id.as_deref(),
        Some(GEMINI_CLI_NATIVE_DRIVER_ID)
    );
    assert_eq!(jsonl_conv.turns.len(), 2);
}

#[test]
fn opencodeフィクスチャが正規化されlayer2が有効になる() {
    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse(
            ImportSourceKind::Opencode,
            &fixture_path("opencode_export.json"),
        )
        .expect("opencode fixture should parse");

    assert_eq!(
        conv.upstream_session_id.as_deref(),
        Some("opencode-sess-001")
    );
    assert_eq!(conv.source_session_key, "opencode:opencode-sess-001");
    assert_eq!(conv.title, "OpenCode リファクタ相談");
    assert_eq!(conv.cwd_hint.as_deref(), Some("workspace/demo-repo"));
    assert!(conv.native_resume_supported);
    assert_eq!(
        conv.native_resume_driver_id.as_deref(),
        Some(OPENCODE_NATIVE_DRIVER_ID)
    );
    assert_eq!(conv.turns.len(), 2);
    assert_eq!(conv.turns[1].tool_name.as_deref(), Some("grep"));
    assert_eq!(
        conv.turns[1].reasoning.as_deref(),
        Some("既存エラー列挙型を確認")
    );
}

#[test]
fn claude_codeフィクスチャが正規化されlayer2が有効になる() {
    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse(
            ImportSourceKind::ClaudeCode,
            &fixture_path("claude_session.jsonl"),
        )
        .expect("claude fixture should parse");

    assert_eq!(conv.upstream_session_id.as_deref(), Some("claude-sess-001"));
    assert_eq!(conv.source_session_key, "claude_code:claude-sess-001");
    assert!(conv.native_resume_supported);
    assert_eq!(
        conv.native_resume_driver_id.as_deref(),
        Some(CLAUDE_CODE_NATIVE_DRIVER_ID)
    );
    assert_eq!(conv.turns.len(), 2);
    assert_eq!(conv.turns[1].reasoning.as_deref(), Some("境界値を確認"));
    assert_eq!(conv.turns[1].tool_name.as_deref(), Some("edit_file"));
    assert_eq!(
        conv.turns[1].tool_output_preview.as_deref(),
        Some("updated")
    );
}

#[test]
fn t3_codeのjsonとjsonl両形式が常にlayer2非対応になる() {
    let registry = ImporterRegistry::with_builtin_and_extensions();

    for file in ["t3_export.json", "t3_export.jsonl"] {
        let conv = registry
            .parse(ImportSourceKind::T3Code, &fixture_path(file))
            .expect("t3 fixture should parse");
        assert_eq!(conv.source_kind, ImportSourceKind::T3Code);
        assert!(!conv.native_resume_supported);
        assert_eq!(conv.native_resume_driver_id, None);
        assert_eq!(conv.turns.len(), 2);
        assert_eq!(conv.cwd_hint.as_deref(), Some("workspace/demo-repo"));
    }
}

#[test]
fn discoverとpreviewがsqliteをスキップし上限とプレビュー要約を返す() {
    let dir = TempDir::new().expect("create temp dir");
    fs::copy(
        fixture_path("t3_export.json"),
        dir.path().join("export.json"),
    )
    .expect("copy json");
    fs::copy(
        fixture_path("t3_export.jsonl"),
        dir.path().join("export.jsonl"),
    )
    .expect("copy jsonl");
    fs::write(dir.path().join("statev2.sqlite"), b"fake sqlite").expect("write fake sqlite");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let discovered = registry.discover_with_limit(
        Some(&[ImportSourceKind::T3Code]),
        Some(dir.path()),
        Some(10),
    );
    assert_eq!(discovered.len(), 2);
    assert!(
        discovered
            .iter()
            .all(|d| !d.source_display_hint.ends_with(".sqlite"))
    );

    let limited =
        registry.discover_with_limit(Some(&[ImportSourceKind::T3Code]), Some(dir.path()), Some(1));
    assert_eq!(limited.len(), 1);

    let preview = registry
        .preview(ImportSourceKind::T3Code, &dir.path().join("export.json"))
        .expect("preview should succeed");
    assert_eq!(preview.source_kind, ImportSourceKind::T3Code);
    assert_eq!(preview.title, "T3 Code 引き継ぎテスト");
    assert_eq!(preview.turn_count, 2);
    assert_eq!(preview.message_count, 2);
    assert!(!preview.native_resume_available);
    assert_eq!(preview.native_resume_driver_id, None);
    assert_eq!(preview.first_messages.len(), 2);
    assert!(preview.last_messages.is_empty());

    // 4 件以上（プレビュー対象 4 メッセージ）では first_messages (3件) と重複しない末尾 1 件のみ last_messages に入る
    let codex_preview = registry
        .preview(
            ImportSourceKind::Codex,
            &fixture_path("codex_rollout.jsonl"),
        )
        .expect("codex preview should succeed");
    assert_eq!(codex_preview.first_messages.len(), 3);
    assert_eq!(codex_preview.last_messages.len(), 1);
    for tail in &codex_preview.last_messages {
        assert!(
            !codex_preview
                .first_messages
                .iter()
                .any(|head| head.excerpt == tail.excerpt && head.role == tail.role),
            "last_messages must not duplicate first_messages"
        );
    }
}

#[test]
fn 壊れたjsonl行は耐障害スキップされ完全破損や空ファイルは拒否される() {
    let dir = TempDir::new().expect("create temp dir");
    let partial = dir.path().join("partial.jsonl");
    fs::write(
        &partial,
        concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-tol-001\",\"cwd\":\"workspace/demo-repo\"}}\n",
            "{broken-json-line\n",
            "\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\",\"content\":\"残る行\"}}\n",
        ),
    )
    .expect("write partial jsonl");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse(ImportSourceKind::Codex, &partial)
        .expect("partial jsonl should succeed");
    assert_eq!(conv.skipped_lines, 1);
    assert_eq!(conv.turns.len(), 1);
    assert_eq!(conv.turns[0].text, "残る行");

    let broken_json = dir.path().join("broken.json");
    fs::write(&broken_json, "{not valid json").expect("write broken json");
    let err = registry
        .parse(ImportSourceKind::Opencode, &broken_json)
        .expect_err("broken json must fail");
    assert!(matches!(err, ImportError::ParseFailed(_)));

    let empty_jsonl = dir.path().join("empty.jsonl");
    fs::write(&empty_jsonl, "\n{bad\n").expect("write empty jsonl");
    let err = registry
        .parse(ImportSourceKind::ClaudeCode, &empty_jsonl)
        .expect_err("jsonl with zero valid turns must fail");
    assert!(matches!(err, ImportError::ParseFailed(_)));
}

#[test]
fn sqliteファイルと64mib超ファイルは確実に拒否される() {
    let dir = TempDir::new().expect("create temp dir");
    let sqlite_path = dir.path().join("internal.sqlite");
    fs::write(&sqlite_path, b"SQLite format 3\0").expect("write sqlite");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let err = registry
        .parse(ImportSourceKind::ClaudeCode, &sqlite_path)
        .expect_err("text-only importer must reject sqlite with InvalidSourcePath");
    assert!(matches!(err, ImportError::InvalidSourcePath(_)));

    let t3_err = registry
        .parse(ImportSourceKind::T3Code, &sqlite_path)
        .expect_err("truncated sqlite must fail safely");
    assert!(matches!(
        t3_err,
        ImportError::ParseFailed(_) | ImportError::UnsupportedFormat(_)
    ));

    let huge_path = dir.path().join("huge.jsonl");
    let huge_file = File::create(&huge_path).expect("create huge file");
    huge_file
        .set_len(MAX_IMPORT_FILE_BYTES + 1)
        .expect("set sparse length");
    drop(huge_file);

    let err = registry
        .parse(ImportSourceKind::Codex, &huge_path)
        .expect_err("file > 64 MiB must be rejected");
    assert!(matches!(err, ImportError::FileTooLarge { .. }));
}

struct DummyCustomImporter;

impl SessionImporter for DummyCustomImporter {
    fn source_kind(&self) -> ImportSourceKind {
        ImportSourceKind::T3Code
    }

    fn display_name(&self) -> &'static str {
        "Custom Importer"
    }

    fn default_native_driver_id(&self) -> Option<&'static str> {
        None
    }

    fn discover(&self, _search_roots: &[PathBuf]) -> Vec<DiscoveredSourceFile> {
        Vec::new()
    }

    fn parse_file(&self, _path: &Path) -> Result<ImportedConversation, ImportError> {
        Err(ImportError::UnsupportedFormat("custom override".to_owned()))
    }
}

#[test]
fn カスタムインポーター登録と表示ヒント正規化が動作する() {
    let mut registry = ImporterRegistry::with_builtin_and_extensions();
    registry.register(Arc::new(DummyCustomImporter));
    let err = registry
        .parse(ImportSourceKind::T3Code, &fixture_path("t3_export.json"))
        .expect_err("custom importer should override");
    assert!(matches!(err, ImportError::UnsupportedFormat(msg) if msg == "custom override"));

    let hint = normalize_display_hint(Path::new("/home/sample/.codex/sessions/rollout-1.jsonl"));
    assert_eq!(hint, "~/.codex/sessions/rollout-1.jsonl");
    assert!(!hint.contains("sample"));
}

#[test]
fn 不正なupstream_session_idが拒否されt3_codeはexternal_session_boundを出さない() {
    for bad in [
        "--dangerously-skip-permissions",
        "bad id with space",
        "bad\nid",
        "bad/slash",
        "bad\\backslash",
        "",
    ] {
        assert_eq!(
            sanitize_upstream_session_id(Some(bad.to_owned())),
            None,
            "expected rejection for {bad:?}"
        );
    }
    let too_long = "a".repeat(257);
    assert_eq!(sanitize_upstream_session_id(Some(too_long)), None);
    assert_eq!(
        sanitize_upstream_session_id(Some("  valid-session_01  ".to_owned())),
        Some("valid-session_01".to_owned())
    );

    let dir = TempDir::new().expect("create temp dir");
    let bad_codex = dir.path().join("bad_id.jsonl");
    fs::write(
        &bad_codex,
        concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"--dangerously-skip-permissions\",\"cwd\":\"repo\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
        ),
    )
    .expect("write bad codex jsonl");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse(ImportSourceKind::Codex, &bad_codex)
        .expect("bad upstream id should fall back to sha256");
    assert_eq!(conv.upstream_session_id, None);
    assert_eq!(
        conv.source_session_key,
        format!("codex:{}", conv.source_file_sha256)
    );
    assert!(!conv.native_resume_supported);
    assert_eq!(conv.native_resume_driver_id, None);
    assert!(
        !conv
            .normalized_events
            .iter()
            .any(|ev| matches!(ev, NormalizedAgentEvent::ExternalSessionBound { .. }))
    );

    for file in ["t3_export.json", "t3_export.jsonl"] {
        let t3 = registry
            .parse(ImportSourceKind::T3Code, &fixture_path(file))
            .expect("t3 fixture should parse");
        assert!(
            !t3.normalized_events
                .iter()
                .any(|ev| matches!(ev, NormalizedAgentEvent::ExternalSessionBound { .. }))
        );
    }
}

#[test]
fn assistantターン末尾にturn_finishedが発行されfts構造化変換がツール専用ターンを含む() {
    let turns = vec![ImportedTurn {
        turn_id: "t-1".to_owned(),
        role: ImportedRole::Assistant,
        text: String::new(),
        reasoning: None,
        tool_name: Some("read_file".to_owned()),
        tool_input_preview: Some("{\"path\":\"README.md\"}".to_owned()),
        tool_output_preview: Some("ok".to_owned()),
        timestamp_ms: Some(1_700_000_000_000),
    }];
    let events = turns_to_normalized_events(&turns, Some("sess-ok"));
    assert!(matches!(
        events.last(),
        Some(NormalizedAgentEvent::TurnFinished {
            turn_id,
            stop_reason: TurnStopReason::Completed,
        }) if turn_id == "t-1"
    ));

    let conv = ImportedConversation {
        source_kind: ImportSourceKind::Codex,
        source_session_key: "codex:sess-ok".to_owned(),
        source_file_sha256: "0".repeat(64),
        source_display_hint: "sample.jsonl".to_owned(),
        title: "t".to_owned(),
        cwd_hint: None,
        upstream_session_id: Some("sess-ok".to_owned()),
        native_resume_supported: true,
        native_resume_driver_id: Some(CODEX_NATIVE_DRIVER_ID.to_owned()),
        turns,
        normalized_events: events,
        skipped_lines: 0,
    };
    let entries = conversation_to_fts_entries(&conv);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].turn_id, "t-1");
    assert_eq!(entries[0].role, "assistant");
    assert_eq!(entries[0].timestamp_ms, Some(1_700_000_000_000));
    assert!(entries[0].content.contains("tool: read_file"));
    assert!(entries[0].content.contains("ok"));
}

#[test]
fn claude_codeのtool_result行と複数ツールおよび切り詰めが正しく処理される() {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join("claude_multi.jsonl");
    let long_output = "x".repeat(MAX_TOOL_PREVIEW_CHARS + 50);
    let content = format!(
        concat!(
            "{{\"type\":\"user\",\"sessionId\":\"c-1\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"content\":\"{long}\"}}]}}}}",
            "\n",
            "{{\"type\":\"assistant\",\"sessionId\":\"c-1\",\"message\":{{\"role\":\"assistant\",\"content\":[",
            "{{\"type\":\"tool_use\",\"name\":\"tool_a\",\"input\":{{\"k\":1}}}},",
            "{{\"type\":\"tool_use\",\"name\":\"tool_b\",\"input\":{{\"k\":2}}}}",
            "]}}}}\n"
        ),
        long = long_output
    );
    fs::write(&path, content).expect("write claude multi jsonl");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let conv = registry
        .parse(ImportSourceKind::ClaudeCode, &path)
        .expect("claude multi should parse");
    assert_eq!(conv.turns.len(), 3);
    assert_eq!(conv.turns[0].role, ImportedRole::Tool);
    let out = conv.turns[0]
        .tool_output_preview
        .as_deref()
        .expect("output preview present");
    assert!(out.chars().count() <= MAX_TOOL_PREVIEW_CHARS + 3);
    assert!(out.ends_with("..."));
    assert_eq!(conv.turns[1].tool_name.as_deref(), Some("tool_a"));
    assert_eq!(conv.turns[2].role, ImportedRole::Tool);
    assert_eq!(conv.turns[2].tool_name.as_deref(), Some("tool_b"));
}

#[test]
fn 全7フィクスチャが横断discoverでクロス誤認ゼロになる() {
    let fixtures_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures");
    let registry = ImporterRegistry::with_builtin_and_extensions();
    let discovered = registry.discover_with_limit(None, Some(&fixtures_dir), Some(50));

    let mut mapping: Vec<(String, ImportSourceKind)> = discovered
        .into_iter()
        .map(|d| {
            let name = d
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            (name, d.source_kind)
        })
        .collect();
    mapping.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));

    let expected = vec![
        (
            "claude_session.jsonl".to_owned(),
            ImportSourceKind::ClaudeCode,
        ),
        ("codex_rollout.jsonl".to_owned(), ImportSourceKind::Codex),
        ("gemini_legacy.json".to_owned(), ImportSourceKind::GeminiCli),
        (
            "gemini_session.jsonl".to_owned(),
            ImportSourceKind::GeminiCli,
        ),
        (
            "opencode_export.json".to_owned(),
            ImportSourceKind::Opencode,
        ),
        ("t3_export.json".to_owned(), ImportSourceKind::T3Code),
        ("t3_export.jsonl".to_owned(), ImportSourceKind::T3Code),
    ];
    assert_eq!(mapping, expected);
}

#[test]
fn walk_regular_filesは上限サイズ超ファイルを除外する() {
    let dir = TempDir::new().expect("create temp dir");
    let ok_path = dir.path().join("ok.jsonl");
    fs::write(&ok_path, "{\"role\":\"user\",\"content\":\"ok\"}\n").expect("write ok");
    let huge_path = dir.path().join("huge.jsonl");
    let f = File::create(&huge_path).expect("create huge");
    f.set_len(MAX_IMPORT_FILE_BYTES + 1).expect("set len");
    drop(f);

    let files = walk_regular_files(dir.path(), DEFAULT_MAX_DISCOVER_DEPTH);
    assert_eq!(files, vec![ok_path]);
}

#[test]
fn windowsパス正規化とmap_security_errorが個人パスを露出しない() {
    let h1 = normalize_display_hint(Path::new(r"\\?\C:\Users\alice\projects\demo.jsonl"));
    assert_eq!(h1, "~/projects/demo.jsonl");
    assert!(!h1.contains("alice"));

    let h2 = normalize_display_hint(Path::new("/Users/bob"));
    assert_eq!(h2, "~");
    assert!(!h2.contains("bob"));

    // 非 ASCII ドライブ配下パスでも UTF-8 境界スライスパニックしない
    let h_ja = normalize_display_hint(Path::new(r"C:\a日本語\repo"));
    assert_eq!(h_ja, "repo");

    let err = map_security_error(SecurityError::PathNotFound(
        r"\\?\C:\Users\alice\secret\session.jsonl".to_owned(),
    ));
    let msg = err.to_string();
    assert!(!msg.contains("alice"));
    assert!(msg.contains("~/secret/session.jsonl"));

    let too_large = map_security_error(SecurityError::ImportFileTooLarge {
        path: r"C:\Users\alice\big.jsonl".to_owned(),
        size_bytes: 100,
        limit_bytes: 50,
    });
    assert!(matches!(
        too_large,
        ImportError::FileTooLarge { path, .. } if path == "~/big.jsonl"
    ));
}

#[test]
fn rfc3339コンパクトオフセットと不正末尾を正しく判定する() {
    let plus = parse_timestamp_ms(&json!("2026-04-10T09:00:00+0900"))
        .expect("compact +0900 offset should parse");
    let utc = parse_timestamp_ms(&json!("2026-04-10T00:00:00Z")).expect("utc should parse");
    assert_eq!(plus, utc);

    let minus = parse_timestamp_ms(&json!("2026-04-09T19:00:00-0500"))
        .expect("compact -0500 offset should parse");
    assert_eq!(minus, utc);

    assert_eq!(
        parse_timestamp_ms(&json!("2026-04-10T00:00:00garbage")),
        None
    );
    assert_eq!(
        parse_timestamp_ms(&json!("2026-04-10T00:00:00+24:00")),
        None
    );
    assert_eq!(
        parse_timestamp_ms(&json!("2026-04-10T00:00:00+09:60")),
        None
    );
    // 非 ASCII タイムゾーンでも UTF-8 境界スライスパニックしない
    assert_eq!(parse_timestamp_ms(&json!("2026-04-10T00:00:00+あa")), None);
    assert_eq!(parse_timestamp_ms(&json!("2026-04-10T00:00:00+あ:a")), None);
}

#[test]
fn 各アダプター細部改善とbom除去が動作する() {
    let dir = TempDir::new().expect("create temp dir");
    let registry = ImporterRegistry::with_builtin_and_extensions();

    // Codex summary_text reasoning
    let codex_path = dir.path().join("codex_summary.jsonl");
    fs::write(
        &codex_path,
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"要点整理\"}]}}\n",
    )
    .expect("write codex summary");
    let codex = registry
        .parse(ImportSourceKind::Codex, &codex_path)
        .expect("codex summary should parse");
    assert_eq!(codex.turns[0].reasoning.as_deref(), Some("要点整理"));

    // Gemini BOM + type:"message"/role:"user" + multiple toolCalls + 64-hex projectHash
    let hex_hash = "a".repeat(64);
    let gemini_path = dir.path().join("gemini_bom.json");
    fs::write(
        &gemini_path,
        format!(
            "\u{feff}{{\"sessionId\":\"g-1\",\"projectHash\":\"{hex_hash}\",\"messages\":[{{\"type\":\"message\",\"role\":\"user\",\"content\":\"hi\"}},{{\"type\":\"gemini\",\"content\":\"ok\",\"toolCalls\":[{{\"name\":\"t1\",\"result\":\"r1\"}},{{\"name\":\"t2\",\"result\":\"r2\"}}]}}]}}"
        ),
    )
    .expect("write gemini bom");
    let gemini = registry
        .parse(ImportSourceKind::GeminiCli, &gemini_path)
        .expect("gemini bom should parse");
    assert_eq!(gemini.cwd_hint, None);
    assert_eq!(gemini.turns.len(), 3);
    assert_eq!(gemini.turns[0].role, ImportedRole::User);
    assert_eq!(gemini.turns[1].tool_name.as_deref(), Some("t1"));
    assert_eq!(gemini.turns[2].role, ImportedRole::Tool);
    assert_eq!(gemini.turns[2].tool_name.as_deref(), Some("t2"));

    // OpenCode BOM + multiple tool parts + content array
    let opencode_path = dir.path().join("opencode_bom.json");
    fs::write(
        &opencode_path,
        "\u{feff}{\"info\":{\"id\":\"oc-1\"},\"messages\":[{\"info\":{\"role\":\"user\"},\"content\":[{\"type\":\"text\",\"text\":\"from array\"}]},{\"info\":{\"role\":\"assistant\"},\"parts\":[{\"type\":\"tool\",\"tool\":\"first\",\"state\":{\"input\":{\"a\":1},\"output\":\"out1\"}},{\"type\":\"tool\",\"tool\":\"second\",\"state\":{\"input\":{\"b\":2},\"output\":\"out2\"}}]}]}",
    )
    .expect("write opencode bom");
    let oc = registry
        .parse(ImportSourceKind::Opencode, &opencode_path)
        .expect("opencode bom should parse");
    assert_eq!(oc.turns.len(), 3);
    assert_eq!(oc.turns[0].text, "from array");
    assert_eq!(oc.turns[1].tool_name.as_deref(), Some("first"));
    assert_eq!(oc.turns[1].tool_output_preview.as_deref(), Some("out1"));
    assert_eq!(oc.turns[2].role, ImportedRole::Tool);
    assert_eq!(oc.turns[2].tool_name.as_deref(), Some("second"));
    assert_eq!(oc.turns[2].tool_output_preview.as_deref(), Some("out2"));

    // T3 BOM
    let t3_path = dir.path().join("t3_bom.json");
    fs::write(
        &t3_path,
        "\u{feff}{\"thread\":{\"id\":\"t3-bom\"},\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}",
    )
    .expect("write t3 bom");
    let t3 = registry
        .parse(ImportSourceKind::T3Code, &t3_path)
        .expect("t3 bom should parse");
    assert_eq!(t3.turns.len(), 1);
}
