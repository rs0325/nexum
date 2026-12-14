//! `0007_glossary_assistant.sql` と `glossary` 永続化 API の統合テスト。

use nexum_contracts::{
    GlossaryCategoryKind, GlossaryEntrySource, GlossaryExtraSense, GlossaryScope,
    GlossarySettingsUpdateParams, GlossaryUpsertParams, WorkspaceRecord,
};
use nexum_storage::{SqliteStorage, StorageError, normalize_term_key};

fn make_workspace(workspace_id: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        workspace_id: workspace_id.to_owned(),
        name: format!("Workspace {workspace_id}"),
        root_path: format!("/repos/{workspace_id}"),
        is_git_repo: true,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

#[test]
fn normalize_term_keyが前後空白除去と連続空白圧縮とascii大文字化を行う() {
    assert_eq!(normalize_term_key("  c1  "), "C1");
    assert_eq!(normalize_term_key("IPv6"), "IPV6");
    assert_eq!(normalize_term_key("mc/dc"), "MC/DC");
    assert_eq!(normalize_term_key("ci  /  cd"), "CI / CD");
}

#[tokio::test]
async fn globalとworkspaceの独立キー保持と原子upsertおよびworkspace削除カスケードが機能する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");

    // 1. Global に "C1" を登録
    let global_entry = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Global,
                project_id: None,
                workspace_id: None,
                session_id: None,
                term: "C1".to_owned(),
                aliases: vec!["Branch Coverage".to_owned()],
                expansion: Some("Branch Coverage".to_owned()),
                summary: "分岐網羅基準（グローバル定義）".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::Testing,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            1_100,
        )
        .await
        .expect("upsert global C1");
    assert_eq!(global_entry.scope, GlossaryScope::Global);
    assert_eq!(global_entry.workspace_id, None);
    assert_eq!(global_entry.term_key, "C1");

    // 2. Workspace に同一キー "c1" を独立登録（Global と衝突しない）
    let ws_entry = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Workspace,
                project_id: None,
                workspace_id: Some("ws_1".to_owned()),
                session_id: None,
                term: "c1".to_owned(),
                aliases: vec![],
                expansion: Some("Cluster-1".to_owned()),
                summary: "第1クラスタ".to_owned(),
                context_note: Some("本番環境向け".to_owned()),
                category: GlossaryCategoryKind::Architecture,
                extra_senses: vec![GlossaryExtraSense {
                    expansion: Some("Branch Coverage".to_owned()),
                    summary: "分岐網羅".to_owned(),
                    category: GlossaryCategoryKind::Testing,
                }],
                source: Some(GlossaryEntrySource::AgentCache),
            },
            Some("nexum-harness"),
            Some("openai::gpt-4.1-mini"),
            1_200,
        )
        .await
        .expect("upsert workspace C1");
    assert_eq!(ws_entry.scope, GlossaryScope::Workspace);
    assert_eq!(ws_entry.workspace_id.as_deref(), Some("ws_1"));
    assert_eq!(ws_entry.term_key, "C1");
    assert_ne!(ws_entry.entry_id, global_entry.entry_id);

    // 3. 同一スコープ内の再 Upsert は重複行を作らず原子的更新される
    let ws_updated = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Workspace,
                project_id: None,
                workspace_id: Some("ws_1".to_owned()),
                session_id: None,
                term: "C1".to_owned(),
                aliases: vec!["Primary Cluster".to_owned()],
                expansion: Some("Cluster-1 Primary".to_owned()),
                summary: "第1クラスタ（更新済み）".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::Architecture,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            1_300,
        )
        .await
        .expect("re-upsert workspace C1");
    assert_eq!(ws_updated.entry_id, ws_entry.entry_id);
    assert_eq!(ws_updated.created_at_ms, 1_200);
    assert_eq!(ws_updated.updated_at_ms, 1_300);
    assert_eq!(ws_updated.summary, "第1クラスタ（更新済み）");

    let both = storage
        .list_glossary_entries(Some("ws_1"), true)
        .await
        .expect("list both");
    assert_eq!(both.len(), 2);

    let ws_only = storage
        .list_glossary_entries(Some("ws_1"), false)
        .await
        .expect("list ws only");
    assert_eq!(ws_only.len(), 1);
    assert_eq!(ws_only[0].entry_id, ws_entry.entry_id);

    let fetched = storage
        .get_glossary_entry_by_key(Some("ws_1"), "c1")
        .await
        .expect("get by key")
        .expect("exists");
    assert_eq!(fetched.entry_id, ws_entry.entry_id);

    // 4. ワークスペース削除で ON DELETE CASCADE が発火し、Global 辞書は無傷のまま残る
    assert!(
        storage
            .delete_workspace("ws_1")
            .await
            .expect("delete workspace")
    );
    assert!(
        storage
            .get_glossary_entry_by_key(Some("ws_1"), "C1")
            .await
            .expect("get deleted ws key")
            .is_none()
    );
    let remaining_global = storage
        .get_glossary_entry_by_key(None, "C1")
        .await
        .expect("get global key")
        .expect("global entry must survive workspace delete");
    assert_eq!(remaining_global.entry_id, global_entry.entry_id);

    // 5. delete_glossary_entry で個別削除できる
    assert!(
        storage
            .delete_glossary_entry(&global_entry.entry_id)
            .await
            .expect("delete global entry")
    );
    assert!(
        !storage
            .delete_glossary_entry(&global_entry.entry_id)
            .await
            .expect("delete already removed")
    );
}

#[tokio::test]
async fn glossary_settingsの既定値取得と更新および境界値検証が機能する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    let defaults = storage
        .get_glossary_settings()
        .await
        .expect("default settings");
    assert!(defaults.annotations_enabled);
    assert!(defaults.highlight_unknown_acronyms);
    assert!(defaults.auto_extract_conversation);
    assert!(!defaults.agent_enabled);
    assert_eq!(defaults.driver_id, None);
    assert_eq!(defaults.model_override, None);
    assert_eq!(defaults.harness_name, None);
    assert!(defaults.auto_cache);
    assert_eq!(defaults.max_context_chars, 300);
    assert_eq!(defaults.timeout_secs, 25);
    assert_eq!(defaults.updated_at_ms, 0);

    let updated = storage
        .update_glossary_settings(
            &GlossarySettingsUpdateParams {
                annotations_enabled: true,
                highlight_unknown_acronyms: false,
                auto_extract_conversation: true,
                agent_enabled: true,
                driver_id: Some("nexum-harness".to_owned()),
                model_override: Some("openai::gpt-4.1-mini".to_owned()),
                harness_name: Some("default".to_owned()),
                auto_cache: true,
                max_context_chars: 400,
                timeout_secs: 45,
            },
            2_500,
        )
        .await
        .expect("update settings");
    assert!(updated.agent_enabled);
    assert!(!updated.highlight_unknown_acronyms);
    assert_eq!(updated.driver_id.as_deref(), Some("nexum-harness"));
    assert_eq!(updated.max_context_chars, 400);
    assert_eq!(updated.timeout_secs, 45);
    assert_eq!(updated.updated_at_ms, 2_500);

    let reloaded = storage
        .get_glossary_settings()
        .await
        .expect("reload settings");
    assert_eq!(reloaded, updated);

    // 範囲外の max_context_chars / timeout_secs は拒否される
    let err_chars = storage
        .update_glossary_settings(
            &GlossarySettingsUpdateParams {
                annotations_enabled: true,
                highlight_unknown_acronyms: true,
                auto_extract_conversation: true,
                agent_enabled: false,
                driver_id: None,
                model_override: None,
                harness_name: None,
                auto_cache: true,
                max_context_chars: 401,
                timeout_secs: 25,
            },
            2_600,
        )
        .await
        .expect_err("max_context_chars > 400 must fail");
    assert!(matches!(err_chars, StorageError::InvalidData(_)));

    let err_timeout = storage
        .update_glossary_settings(
            &GlossarySettingsUpdateParams {
                annotations_enabled: true,
                highlight_unknown_acronyms: true,
                auto_extract_conversation: true,
                agent_enabled: false,
                driver_id: None,
                model_override: None,
                harness_name: None,
                auto_cache: true,
                max_context_chars: 300,
                timeout_secs: 4,
            },
            2_600,
        )
        .await
        .expect_err("timeout_secs < 5 must fail");
    assert!(matches!(err_timeout, StorageError::InvalidData(_)));
}

#[tokio::test]
async fn upsert_glossary_entryの不正スコープとfk違反と空入力が拒否される() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");

    let base_params = |scope: GlossaryScope,
                       workspace_id: Option<&str>,
                       term: &str,
                       summary: &str| GlossaryUpsertParams {
        scope,
        project_id: None,
        workspace_id: workspace_id.map(str::to_owned),
        session_id: None,
        term: term.to_owned(),
        aliases: vec![],
        expansion: None,
        summary: summary.to_owned(),
        context_note: None,
        category: GlossaryCategoryKind::Custom,
        extra_senses: vec![],
        source: Some(GlossaryEntrySource::Manual),
    };

    // 1. Global + Some("ws_1") は InvalidData で拒否
    let err_global_with_ws = storage
        .upsert_glossary_entry(
            &base_params(GlossaryScope::Global, Some("ws_1"), "C1", "説明"),
            None,
            None,
            1_100,
        )
        .await
        .expect_err("Global with workspace_id must fail");
    assert!(matches!(err_global_with_ws, StorageError::InvalidData(_)));

    // 2. Workspace + None は InvalidData で拒否
    let err_ws_none = storage
        .upsert_glossary_entry(
            &base_params(GlossaryScope::Workspace, None, "C1", "説明"),
            None,
            None,
            1_100,
        )
        .await
        .expect_err("Workspace without workspace_id must fail");
    assert!(matches!(err_ws_none, StorageError::InvalidData(_)));

    // 3. Workspace + 空白 workspace_id は InvalidData で拒否
    let err_ws_blank = storage
        .upsert_glossary_entry(
            &base_params(GlossaryScope::Workspace, Some("   "), "C1", "説明"),
            None,
            None,
            1_100,
        )
        .await
        .expect_err("Workspace with blank workspace_id must fail");
    assert!(matches!(err_ws_blank, StorageError::InvalidData(_)));

    // 4. 存在しない workspace_id は FK 制約違反で拒否
    let err_fk = storage
        .upsert_glossary_entry(
            &base_params(
                GlossaryScope::Workspace,
                Some("ws_nonexistent"),
                "C1",
                "説明",
            ),
            None,
            None,
            1_100,
        )
        .await
        .expect_err("nonexistent workspace_id must violate FK constraint");
    assert!(matches!(
        &err_fk,
        StorageError::InvalidData(msg) if msg.contains("foreign key violation")
    ));

    // 5. 空 term / 空白のみ term は InvalidData で拒否
    for bad_term in ["", "   \t  "] {
        let err_term = storage
            .upsert_glossary_entry(
                &base_params(GlossaryScope::Global, None, bad_term, "説明"),
                None,
                None,
                1_100,
            )
            .await
            .expect_err("empty term must fail");
        assert!(matches!(err_term, StorageError::InvalidData(_)));
    }

    // 6. 空 summary / 空白のみ summary は InvalidData で拒否
    for bad_summary in ["", "   \n  "] {
        let err_summary = storage
            .upsert_glossary_entry(
                &base_params(GlossaryScope::Workspace, Some("ws_1"), "C1", bad_summary),
                None,
                None,
                1_100,
            )
            .await
            .expect_err("empty summary must fail");
        assert!(matches!(err_summary, StorageError::InvalidData(_)));
    }
}
