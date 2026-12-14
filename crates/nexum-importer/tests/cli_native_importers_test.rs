//! Antigravity (AGY) 3 系統パスおよび Claude Code / Codex / Gemini CLI 高速探索の統合テスト。

use std::collections::HashMap;
use std::fs;
use std::io::Write;

use nexum_contracts::ImportSourceKind;
use nexum_core::importer::{DiscoverContext, ImportedRole};
use nexum_importer::antigravity::{
    clean_user_request_text, resolve_default_roots_with_env as agy_resolve_roots,
};
use nexum_importer::claude_code::resolve_default_roots_with_env as claude_resolve_roots;
use nexum_importer::codex::resolve_default_roots_with_env as codex_resolve_roots;
use nexum_importer::common::{FAST_SCAN_BYTES, read_file_head_and_tail};
use nexum_importer::continue_dev::resolve_default_roots_with_env as continue_resolve_roots;
use nexum_importer::gemini_cli::resolve_default_roots_with_env as gemini_resolve_roots;
use nexum_importer::t3_code::resolve_default_db_paths_with_env as t3_resolve_db_paths;
use nexum_importer::{
    ANTIGRAVITY_NATIVE_DRIVER_ID, CLAUDE_CODE_NATIVE_DRIVER_ID, CODEX_NATIVE_DRIVER_ID,
    GEMINI_CLI_NATIVE_DRIVER_ID, ImporterRegistry,
};
use tempfile::TempDir;

#[test]
fn antigravityのtranscript重複除外とタグ除去とacp_agy紐付けが動作する() {
    let dir = TempDir::new().expect("tempdir");
    let logs_dir = dir
        .path()
        .join("brain")
        .join("conv-agy-001")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_dir).expect("mkdir logs");

    let compact = logs_dir.join("transcript.jsonl");
    let full = logs_dir.join("transcript_full.jsonl");
    let sample = concat!(
        "{\"step_index\":0,\"author\":\"user\",\"text\":\"<USER_REQUEST>テストを書いて</USER_REQUEST><ADDITIONAL_METADATA>Active Workspaces:\\n- /workspace/agy-demo\\n</ADDITIONAL_METADATA><USER_SETTINGS_CHANGE>changed</USER_SETTINGS_CHANGE>\"}\n",
        "{\"step_index\":1,\"author\":\"model\",\"thought\":\"構成を確認する\",\"text\":\"了解しました\",\"tool_call\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"lib.rs\"}}}\n",
    );
    fs::write(&compact, sample).expect("write compact");
    fs::write(&full, sample).expect("write full");

    // 2 つ目の会話は transcript_full.jsonl のみ存在
    let logs_dir_2 = dir
        .path()
        .join("brain")
        .join("conv-agy-002")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_dir_2).expect("mkdir logs 2");
    fs::write(
        logs_dir_2.join("transcript_full.jsonl"),
        "{\"step_index\":0,\"author\":\"user\",\"text\":\"フルログのみの会話\"}\n",
    )
    .expect("write full only");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::Antigravity]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2, "compact と full が重複せず 2 会話のみ検出");
    let c1 = cands
        .iter()
        .find(|c| c.file.source_session_key == "antigravity:conv-agy-001")
        .expect("conv-agy-001");
    assert!(c1.native_resume_available);
    assert_eq!(
        c1.native_resume_driver_id.as_deref(),
        Some(ANTIGRAVITY_NATIVE_DRIVER_ID)
    );
    assert_eq!(c1.file.cwd_hint.as_deref(), Some("/workspace/agy-demo"));

    let parsed = registry
        .parse_file(ImportSourceKind::Antigravity, &compact)
        .expect("parse antigravity transcript");
    assert_eq!(parsed.upstream_session_id.as_deref(), Some("conv-agy-001"));
    assert_eq!(parsed.turns.len(), 2);
    assert_eq!(parsed.turns[0].role, ImportedRole::User);
    assert_eq!(parsed.turns[0].text, "テストを書いて");
    assert_eq!(parsed.turns[1].reasoning.as_deref(), Some("構成を確認する"));
    assert_eq!(parsed.turns[1].tool_name.as_deref(), Some("read_file"));

    assert_eq!(
        clean_user_request_text(
            "<USER_REQUEST>こんにちは</USER_REQUEST><ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"
        ),
        "こんにちは"
    );
}

#[test]
fn 複数mbのjsonlでも先頭64kib高速スキャンでclaude_codex_geminiが候補抽出できる() {
    let dir = TempDir::new().expect("tempdir");

    // 1.5 MiB 超の巨大 JSONL を生成（先頭にメタデータ＋初回メッセージ、後ろに大量パディング）
    let big_claude = dir.path().join("big_claude.jsonl");
    {
        let mut f = fs::File::create(&big_claude).expect("create big claude");
        writeln!(
            f,
            "{{\"type\":\"user\",\"sessionId\":\"claude-big-01\",\"cwd\":\"/workspace/big-repo\",\"message\":{{\"role\":\"user\",\"content\":\"大容量ログのタイトル\"}}}}"
        )
        .expect("write head");
        let filler = "x".repeat(4000);
        for _ in 0..400 {
            writeln!(
                f,
                "{{\"type\":\"assistant\",\"sessionId\":\"claude-big-01\",\"message\":{{\"role\":\"assistant\",\"content\":\"{filler}\"}}}}"
            )
            .expect("write filler");
        }
    }

    let big_codex = dir.path().join("big_codex.jsonl");
    {
        let mut f = fs::File::create(&big_codex).expect("create big codex");
        writeln!(
            f,
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-big-01\",\"cwd\":\"/workspace/codex-big\"}}}}"
        )
        .expect("write head");
        writeln!(
            f,
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Codex 大容量テスト\"}}}}"
        )
        .expect("write user");
        let filler = "y".repeat(4000);
        for _ in 0..400 {
            writeln!(
                f,
                "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"{filler}\"}}}}"
            )
            .expect("write filler");
        }
    }

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::ClaudeCode, ImportSourceKind::Codex]),
        &ctx,
        Some(50),
    );
    assert_eq!(cands.len(), 2);

    let claude = cands
        .iter()
        .find(|c| c.file.source_kind == ImportSourceKind::ClaudeCode)
        .expect("claude found");
    assert_eq!(claude.file.source_session_key, "claude_code:claude-big-01");
    assert_eq!(claude.file.cwd_hint.as_deref(), Some("/workspace/big-repo"));
    assert_eq!(claude.file.title.as_deref(), Some("大容量ログのタイトル"));
    assert!(claude.file.file_size_bytes > 1_000_000);

    let codex = cands
        .iter()
        .find(|c| c.file.source_kind == ImportSourceKind::Codex)
        .expect("codex found");
    assert_eq!(codex.file.source_session_key, "codex:codex-big-01");
    assert_eq!(codex.file.cwd_hint.as_deref(), Some("/workspace/codex-big"));
}

#[test]
fn cliネイティブ4ツールの環境変数ルート解決とgeminiのantigravity除外が正しい() {
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("HOME", "/Users/dev-fixture"),
        ("T3CODE_HOME", "/custom/t3"),
        ("CLAUDE_CONFIG_DIR", "/custom/claude"),
        ("CODEX_HOME", "/custom/codex"),
        ("GEMINI_CLI_HOME", "/custom/gemini"),
    ]);
    let get = |k: &str| env_map.get(k).map(|v| (*v).to_owned());

    let agy_roots = agy_resolve_roots(get);
    assert!(agy_roots.len() >= 4);
    assert!(
        claude_resolve_roots(get)
            .iter()
            .any(|p| p.to_string_lossy().contains("custom"))
    );
    assert!(
        codex_resolve_roots(get)
            .iter()
            .any(|p| p.to_string_lossy().contains("archived_sessions"))
    );
    assert!(
        gemini_resolve_roots(get)
            .iter()
            .any(|p| p.to_string_lossy().contains("custom"))
    );

    // Gemini CLI は antigravity サブツリー配下のファイルを一切拾わない
    let dir = TempDir::new().expect("tempdir");
    let agy_dir = dir
        .path()
        .join("antigravity")
        .join("brain")
        .join("c1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_dir).expect("mkdir");
    fs::write(
        agy_dir.join("transcript.jsonl"),
        "{\"type\":\"user\",\"sessionId\":\"g-fake\",\"content\":\"hi\"}\n",
    )
    .expect("write");

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let gem = registry.discover_candidates_with_context(
        Some(&[ImportSourceKind::GeminiCli]),
        &ctx,
        Some(50),
    );
    assert!(gem.is_empty(), "GeminiCli must ignore antigravity subtree");
}

#[test]
fn 各アダプターのresolve_default_with_envは実ホームへ漏洩せず空userprofileからhomeへフォールバックする()
 {
    // すべて未設定なら空（実マシンのホームディレクトリへフォールバックしない）
    let empty = |_k: &str| -> Option<String> { None };
    assert!(t3_resolve_db_paths(empty).is_empty());
    assert!(agy_resolve_roots(empty).is_empty());
    assert!(claude_resolve_roots(empty).is_empty());
    assert!(codex_resolve_roots(empty).is_empty());
    assert!(gemini_resolve_roots(empty).is_empty());
    assert!(continue_resolve_roots(empty).is_empty());

    // USERPROFILE="" + HOME="/home/dev" なら HOME へフォールバック
    let env_map: HashMap<&str, &str> = HashMap::from([("USERPROFILE", ""), ("HOME", "/home/dev")]);
    let get = |k: &str| env_map.get(k).map(|v| (*v).to_owned());
    for paths in [
        t3_resolve_db_paths(get),
        agy_resolve_roots(get),
        claude_resolve_roots(get),
        codex_resolve_roots(get),
        gemini_resolve_roots(get),
        continue_resolve_roots(get),
    ] {
        assert!(!paths.is_empty());
        assert!(
            paths.iter().all(|p| p
                .to_string_lossy()
                .replace('\\', "/")
                .starts_with("/home/dev/")),
            "expected all paths under /home/dev, got {paths:?}"
        );
    }
}

#[test]
fn wave3a契約4アダプターのparse_sessionがsource_provider_hintを設定しantigravity思考重複を除外する()
{
    let dir = TempDir::new().expect("tempdir");

    let agy_path = dir.path().join("transcript.jsonl");
    fs::write(
        &agy_path,
        concat!(
            "{\"step_index\":0,\"conversation_id\":\"agy-hint-1\",\"author\":\"user\",\"text\":\"質問\"}\n",
            "{\"step_index\":1,\"conversation_id\":\"agy-hint-1\",\"author\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"内部思考のみ\"},{\"text\":\"最終回答\"}]}\n",
        ),
    )
    .expect("write agy");

    let claude_path = dir.path().join("claude_hint.jsonl");
    fs::write(
        &claude_path,
        "{\"type\":\"user\",\"sessionId\":\"cl-hint-1\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    )
    .expect("write claude");

    let codex_path = dir.path().join("codex_hint.jsonl");
    fs::write(
        &codex_path,
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-hint-1\"}}\n{\"type\":\"response_item\",\"payload\":{\"type\":\"user_message\",\"message\":\"hi\"}}\n",
    )
    .expect("write codex");

    let gemini_path = dir.path().join("gemini_hint.jsonl");
    fs::write(
        &gemini_path,
        "{\"type\":\"session_meta\",\"id\":\"gm-hint-1\"}\n{\"type\":\"user\",\"content\":\"hi\"}\n",
    )
    .expect("write gemini");

    let registry = ImporterRegistry::with_builtin_and_extensions();

    let agy_bundle = registry
        .parse_session(ImportSourceKind::Antigravity, &agy_path, None)
        .expect("parse agy");
    assert_eq!(
        agy_bundle.source_provider_hint.as_deref(),
        Some(ANTIGRAVITY_NATIVE_DRIVER_ID)
    );
    assert_eq!(agy_bundle.conversation.turns[1].text, "最終回答");
    assert_eq!(
        agy_bundle.conversation.turns[1].reasoning.as_deref(),
        Some("内部思考のみ")
    );

    let claude_bundle = registry
        .parse_session(ImportSourceKind::ClaudeCode, &claude_path, None)
        .expect("parse claude");
    assert_eq!(
        claude_bundle.source_provider_hint.as_deref(),
        Some(CLAUDE_CODE_NATIVE_DRIVER_ID)
    );

    let codex_bundle = registry
        .parse_session(ImportSourceKind::Codex, &codex_path, None)
        .expect("parse codex");
    assert_eq!(
        codex_bundle.source_provider_hint.as_deref(),
        Some(CODEX_NATIVE_DRIVER_ID)
    );

    let gemini_bundle = registry
        .parse_session(ImportSourceKind::GeminiCli, &gemini_path, None)
        .expect("parse gemini");
    assert_eq!(
        gemini_bundle.source_provider_hint.as_deref(),
        Some(GEMINI_CLI_NATIVE_DRIVER_ID)
    );
}

#[test]
fn 巨大2行目ターンと64kib日本語境界を跨ぐjsonlでも高速探索から脱落しない() {
    let dir = TempDir::new().expect("tempdir");
    // 64 KiB 超の日本語文字列（UTF-8 で 3 バイト文字が 65536 バイト境界を確実に跨ぐ）
    let huge_ja = "あ".repeat(25_000); // 75,000 bytes > 64 KiB

    let claude_huge = dir.path().join("claude_huge_2nd.jsonl");
    fs::write(
        &claude_huge,
        format!(
            "{{\"type\":\"summary\",\"sessionId\":\"cl-huge-2nd\",\"summary\":\"巨大2行目Claude\"}}\n\
             {{\"type\":\"user\",\"sessionId\":\"cl-huge-2nd\",\"message\":{{\"role\":\"user\",\"content\":\"{huge_ja}\"}}}}\n"
        ),
    )
    .expect("write claude huge");

    let codex_huge = dir.path().join("codex_huge_2nd.jsonl");
    fs::write(
        &codex_huge,
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"cx-huge-2nd\",\"cwd\":\"/ws/codex\"}}}}\n\
             {{\"type\":\"response_item\",\"payload\":{{\"type\":\"user_message\",\"message\":\"{huge_ja}\"}}}}\n"
        ),
    )
    .expect("write codex huge");

    let gemini_huge = dir.path().join("gemini_huge_2nd.jsonl");
    fs::write(
        &gemini_huge,
        format!(
            "{{\"type\":\"session_meta\",\"id\":\"gm-huge-2nd\"}}\n\
             {{\"type\":\"user\",\"content\":\"{huge_ja}\"}}\n"
        ),
    )
    .expect("write gemini huge");

    // 64 KiB 境界でマルチバイト文字が分断されても read_file_head_and_tail が安全に処理する
    let (_, head, _tail, size, _) =
        read_file_head_and_tail(&codex_huge, FAST_SCAN_BYTES, 0).expect("head scan ok");
    assert!(size > FAST_SCAN_BYTES as u64);
    assert!(head.contains("cx-huge-2nd"));

    let registry = ImporterRegistry::with_builtin_and_extensions();
    let ctx = DiscoverContext {
        explicit_roots: vec![dir.path().to_path_buf()],
        registered_workspace_roots: Vec::new(),
        per_source_limit: 50,
    };
    let cands = registry.discover_candidates_with_context(
        Some(&[
            ImportSourceKind::ClaudeCode,
            ImportSourceKind::Codex,
            ImportSourceKind::GeminiCli,
        ]),
        &ctx,
        Some(50),
    );
    let keys: Vec<&str> = cands
        .iter()
        .map(|c| c.file.source_session_key.as_str())
        .collect();
    assert!(keys.contains(&"claude_code:cl-huge-2nd"), "got {keys:?}");
    assert!(keys.contains(&"codex:cx-huge-2nd"), "got {keys:?}");
    assert!(keys.contains(&"gemini_cli:gm-huge-2nd"), "got {keys:?}");
}
