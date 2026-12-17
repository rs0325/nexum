//! `0007_glossary_assistant.sql` と `glossary` 永続化 API の統合テスト。

use nexum_contracts::{
    ExecutionTarget, GlossaryCategoryKind, GlossaryConflictPolicy, GlossaryEntrySource,
    GlossaryExtraSense, GlossaryImportScopeParams, GlossaryListParams, GlossaryScope,
    GlossaryScopeTarget, GlossarySettingsUpdateParams, GlossaryUpsertParams, SessionStatus,
    SessionSummary, WorkspaceRecord,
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
        is_scratch: None,
        root_missing: None,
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

async fn insert_test_project(db_path: &std::path::Path, project_id: &str, name: &str) {
    let url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
    let pool = sqlx::SqlitePool::connect(&url)
        .await
        .expect("connect sqlite");
    sqlx::query(
        "INSERT INTO projects (project_id, name, sort_order, is_collapsed, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, 0, 0, 1000, 1000)",
    )
    .bind(project_id)
    .bind(name)
    .execute(&pool)
    .await
    .expect("insert test project");
    pool.close().await;
}

async fn delete_test_project(db_path: &std::path::Path, project_id: &str) {
    let url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
    let pool = sqlx::SqlitePool::connect(&url)
        .await
        .expect("connect sqlite");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .expect("enable fk");
    sqlx::query("DELETE FROM projects WHERE project_id = ?1")
        .bind(project_id)
        .execute(&pool)
        .await
        .expect("delete test project");
    pool.close().await;
}

async fn delete_test_session(db_path: &std::path::Path, session_id: &str) {
    let url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
    let pool = sqlx::SqlitePool::connect(&url)
        .await
        .expect("connect sqlite");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .expect("enable fk");
    sqlx::query("DELETE FROM sessions WHERE session_id = ?1")
        .bind(session_id)
        .execute(&pool)
        .await
        .expect("delete test session");
    pool.close().await;
}

fn make_session(session_id: &str, workspace_id: &str) -> SessionSummary {
    SessionSummary {
        session_id: session_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        driver_id: "test-driver".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: format!("Session {session_id}"),
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: format!("/repos/{workspace_id}"),
        },
        worktree_path: None,
        model_override: None,
        reasoning_effort: None,
        permission_mode: None,
        project_id: None,
        sort_order: 0,
        project_sort_order: 0,
        completed_at_ms: None,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
        last_error: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

#[tokio::test]
async fn 四スコープcrud_cloud_infra往復_優先順位解決_カスケード削除が機能する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    let storage = SqliteStorage::open(&db_path).await.expect("open storage");

    insert_test_project(&db_path, "proj_1", "Cloud Platform").await;
    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    storage
        .create_session(
            &make_session("sess_1", "ws_1"),
            &ExecutionTarget::Local {
                working_dir: "/repos/ws_1".to_owned(),
            },
            None,
            None,
        )
        .await
        .expect("create session");

    let mk_upsert = |scope: GlossaryScope,
                     project_id: Option<&str>,
                     workspace_id: Option<&str>,
                     session_id: Option<&str>,
                     summary: &str,
                     source: GlossaryEntrySource| GlossaryUpsertParams {
        scope,
        project_id: project_id.map(str::to_owned),
        workspace_id: workspace_id.map(str::to_owned),
        session_id: session_id.map(str::to_owned),
        term: "K8S".to_owned(),
        aliases: vec!["Kubernetes".to_owned()],
        expansion: Some("Kubernetes".to_owned()),
        summary: summary.to_owned(),
        context_note: None,
        category: GlossaryCategoryKind::CloudInfra,
        extra_senses: vec![],
        source: Some(source),
    };

    let e_global = storage
        .upsert_glossary_entry(
            &mk_upsert(
                GlossaryScope::Global,
                None,
                None,
                None,
                "Global K8S",
                GlossaryEntrySource::Manual,
            ),
            None,
            None,
            1_100,
        )
        .await
        .expect("upsert global");
    let e_proj = storage
        .upsert_glossary_entry(
            &mk_upsert(
                GlossaryScope::Project,
                Some("proj_1"),
                None,
                None,
                "Project K8S",
                GlossaryEntrySource::Imported,
            ),
            None,
            None,
            1_200,
        )
        .await
        .expect("upsert project");
    let e_ws = storage
        .upsert_glossary_entry(
            &mk_upsert(
                GlossaryScope::Workspace,
                None,
                Some("ws_1"),
                None,
                "Workspace K8S",
                GlossaryEntrySource::Manual,
            ),
            None,
            None,
            1_300,
        )
        .await
        .expect("upsert workspace");
    let e_sess = storage
        .upsert_glossary_entry(
            &mk_upsert(
                GlossaryScope::Session,
                None,
                None,
                Some("sess_1"),
                "Session K8S",
                GlossaryEntrySource::AgentCache,
            ),
            Some("spy"),
            None,
            1_400,
        )
        .await
        .expect("upsert session");

    assert_eq!(e_global.category, GlossaryCategoryKind::CloudInfra);
    assert_eq!(e_proj.scope, GlossaryScope::Project);
    assert_eq!(e_proj.project_id.as_deref(), Some("proj_1"));
    assert_eq!(e_proj.source, GlossaryEntrySource::Imported);
    assert_eq!(e_sess.scope, GlossaryScope::Session);
    assert_eq!(e_sess.session_id.as_deref(), Some("sess_1"));

    // 4 スコープ統合一覧
    let combined = storage
        .list_glossary_entries_for_params(&GlossaryListParams {
            scope: None,
            project_id: Some("proj_1".to_owned()),
            workspace_id: Some("ws_1".to_owned()),
            session_id: Some("sess_1".to_owned()),
            include_global: Some(true),
        })
        .await
        .expect("list combined");
    assert_eq!(combined.len(), 4);

    // 単一スコープ絞り込み
    let proj_only = storage
        .list_glossary_entries_for_params(&GlossaryListParams {
            scope: Some(GlossaryScope::Project),
            project_id: Some("proj_1".to_owned()),
            workspace_id: None,
            session_id: None,
            include_global: None,
        })
        .await
        .expect("list project only");
    assert_eq!(proj_only.len(), 1);
    assert_eq!(proj_only[0].entry_id, e_proj.entry_id);

    // 優先順位解決: session > workspace > project > global
    let r1 = storage
        .resolve_glossary_entry_by_priority(Some("sess_1"), Some("ws_1"), Some("proj_1"), "k8s")
        .await
        .expect("resolve 1")
        .expect("hit 1");
    assert_eq!(r1.scope, GlossaryScope::Session);
    assert_eq!(r1.summary, "Session K8S");

    storage
        .delete_glossary_entry(&e_sess.entry_id)
        .await
        .expect("delete session entry");
    let r2 = storage
        .resolve_glossary_entry_by_priority(Some("sess_1"), Some("ws_1"), Some("proj_1"), "k8s")
        .await
        .expect("resolve 2")
        .expect("hit 2");
    assert_eq!(r2.scope, GlossaryScope::Workspace);
    assert_eq!(r2.summary, "Workspace K8S");

    storage
        .delete_glossary_entry(&e_ws.entry_id)
        .await
        .expect("delete ws entry");
    let r3 = storage
        .resolve_glossary_entry_by_priority(Some("sess_1"), Some("ws_1"), Some("proj_1"), "k8s")
        .await
        .expect("resolve 3")
        .expect("hit 3");
    assert_eq!(r3.scope, GlossaryScope::Project);
    assert_eq!(r3.summary, "Project K8S");

    storage
        .delete_glossary_entry(&e_proj.entry_id)
        .await
        .expect("delete proj entry");
    let r4 = storage
        .resolve_glossary_entry_by_priority(Some("sess_1"), Some("ws_1"), Some("proj_1"), "k8s")
        .await
        .expect("resolve 4")
        .expect("hit 4");
    assert_eq!(r4.scope, GlossaryScope::Global);
    assert_eq!(r4.summary, "Global K8S");

    // Project / Session 削除による ON DELETE CASCADE 確認
    let proj_e2 = storage
        .upsert_glossary_entry(
            &mk_upsert(
                GlossaryScope::Project,
                Some("proj_1"),
                None,
                None,
                "Project cascade",
                GlossaryEntrySource::Manual,
            ),
            None,
            None,
            1_500,
        )
        .await
        .expect("upsert proj cascade");
    let sess_e2 = storage
        .upsert_glossary_entry(
            &mk_upsert(
                GlossaryScope::Session,
                None,
                None,
                Some("sess_1"),
                "Session cascade",
                GlossaryEntrySource::Manual,
            ),
            None,
            None,
            1_600,
        )
        .await
        .expect("upsert sess cascade");

    delete_test_project(&db_path, "proj_1").await;
    delete_test_session(&db_path, "sess_1").await;

    assert!(
        storage
            .get_glossary_entry_by_id(&proj_e2.entry_id)
            .await
            .expect("get proj after cascade")
            .is_none()
    );
    assert!(
        storage
            .get_glossary_entry_by_id(&sess_e2.entry_id)
            .await
            .expect("get sess after cascade")
            .is_none()
    );
    assert!(
        storage
            .get_glossary_entry_by_id(&e_global.entry_id)
            .await
            .expect("global survives")
            .is_some()
    );
}

#[tokio::test]
async fn import_glossary_scopeがskip_overwrite_選択id_同一スコープ拒否_不在ターゲット拒否を検証する()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    let storage = SqliteStorage::open(&db_path).await.expect("open storage");

    insert_test_project(&db_path, "proj_dst", "Dest Project").await;

    let g_k8s = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Global,
                project_id: None,
                workspace_id: None,
                session_id: None,
                term: "K8S".to_owned(),
                aliases: vec![],
                expansion: Some("Kubernetes".to_owned()),
                summary: "Global K8S definition".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::CloudInfra,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            2_000,
        )
        .await
        .expect("global K8S");
    let _g_vpc = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Global,
                project_id: None,
                workspace_id: None,
                session_id: None,
                term: "VPC".to_owned(),
                aliases: vec![],
                expansion: Some("Virtual Private Cloud".to_owned()),
                summary: "仮想プライベートクラウド".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::CloudInfra,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            2_100,
        )
        .await
        .expect("global VPC");
    let _g_eks = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Global,
                project_id: None,
                workspace_id: None,
                session_id: None,
                term: "EKS".to_owned(),
                aliases: vec![],
                expansion: None,
                summary: "Elastic Kubernetes Service".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::CloudInfra,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            2_200,
        )
        .await
        .expect("global EKS");

    // 宛先に重複 K8S を先行登録
    let dst_k8s_before = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Project,
                project_id: Some("proj_dst".to_owned()),
                workspace_id: None,
                session_id: None,
                term: "k8s".to_owned(),
                aliases: vec![],
                expansion: None,
                summary: "Project local K8S".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::Custom,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            2_300,
        )
        .await
        .expect("project K8S");

    let src_global = GlossaryScopeTarget {
        scope: GlossaryScope::Global,
        project_id: None,
        workspace_id: None,
        session_id: None,
    };
    let dst_proj = GlossaryScopeTarget {
        scope: GlossaryScope::Project,
        project_id: Some("proj_dst".to_owned()),
        workspace_id: None,
        session_id: None,
    };

    // 1. Skip ポリシーで全件インポート
    let skip_res = storage
        .import_glossary_scope(
            &GlossaryImportScopeParams {
                source: src_global.clone(),
                target: dst_proj.clone(),
                entry_ids: None,
                conflict_policy: GlossaryConflictPolicy::Skip,
            },
            2_400,
        )
        .await
        .expect("import skip");
    assert_eq!(skip_res.imported_count, 2);
    assert_eq!(skip_res.overwritten_count, 0);
    assert_eq!(skip_res.skipped_count, 1);

    let k8s_after_skip = storage
        .get_glossary_entry_in_scope(&dst_proj, "K8S")
        .await
        .expect("get K8S")
        .expect("K8S exists");
    assert_eq!(k8s_after_skip.summary, "Project local K8S");
    assert_eq!(k8s_after_skip.source, GlossaryEntrySource::Manual);

    let vpc_after_skip = storage
        .get_glossary_entry_in_scope(&dst_proj, "VPC")
        .await
        .expect("get VPC")
        .expect("VPC exists");
    assert_eq!(vpc_after_skip.source, GlossaryEntrySource::Imported);
    assert_eq!(vpc_after_skip.category, GlossaryCategoryKind::CloudInfra);

    // 2. Overwrite + entry_ids 指定で K8S のみ上書き
    let overwrite_res = storage
        .import_glossary_scope(
            &GlossaryImportScopeParams {
                source: src_global.clone(),
                target: dst_proj.clone(),
                entry_ids: Some(vec![g_k8s.entry_id.clone()]),
                conflict_policy: GlossaryConflictPolicy::Overwrite,
            },
            2_500,
        )
        .await
        .expect("import overwrite");
    assert_eq!(overwrite_res.imported_count, 0);
    assert_eq!(overwrite_res.overwritten_count, 1);
    assert_eq!(overwrite_res.skipped_count, 0);

    let k8s_after_ow = storage
        .get_glossary_entry_in_scope(&dst_proj, "K8S")
        .await
        .expect("get K8S after overwrite")
        .expect("K8S exists");
    assert_eq!(k8s_after_ow.entry_id, dst_k8s_before.entry_id);
    assert_eq!(k8s_after_ow.created_at_ms, 2_300);
    assert_eq!(k8s_after_ow.updated_at_ms, 2_500);
    assert_eq!(k8s_after_ow.summary, "Global K8S definition");
    assert_eq!(k8s_after_ow.source, GlossaryEntrySource::Imported);
    assert_eq!(k8s_after_ow.category, GlossaryCategoryKind::CloudInfra);

    // 2.5 他スコープ所属 entry_id が entry_ids に混入しても取り込まれないことを検証
    storage
        .create_workspace(&make_workspace("ws_foreign"))
        .await
        .expect("create foreign workspace");
    let foreign_entry = storage
        .upsert_glossary_entry(
            &GlossaryUpsertParams {
                scope: GlossaryScope::Workspace,
                project_id: None,
                workspace_id: Some("ws_foreign".to_owned()),
                session_id: None,
                term: "FOREIGN_TERM".to_owned(),
                aliases: vec![],
                expansion: None,
                summary: "別スコープ専用用語".to_owned(),
                context_note: None,
                category: GlossaryCategoryKind::Custom,
                extra_senses: vec![],
                source: Some(GlossaryEntrySource::Manual),
            },
            None,
            None,
            2_550,
        )
        .await
        .expect("upsert foreign entry");
    let foreign_res = storage
        .import_glossary_scope(
            &GlossaryImportScopeParams {
                source: src_global.clone(),
                target: dst_proj.clone(),
                entry_ids: Some(vec![foreign_entry.entry_id.clone()]),
                conflict_policy: GlossaryConflictPolicy::Overwrite,
            },
            2_560,
        )
        .await
        .expect("import with foreign entry_id must not fail and must import 0");
    assert_eq!(foreign_res.imported_count, 0);
    assert_eq!(foreign_res.overwritten_count, 0);
    assert_eq!(foreign_res.skipped_count, 0);
    assert!(
        storage
            .get_glossary_entry_in_scope(&dst_proj, "FOREIGN_TERM")
            .await
            .expect("get foreign term in dst")
            .is_none()
    );

    // 3. 同一スコープ同士は InvalidData で拒否
    let same_err = storage
        .import_glossary_scope(
            &GlossaryImportScopeParams {
                source: src_global.clone(),
                target: src_global.clone(),
                entry_ids: None,
                conflict_policy: GlossaryConflictPolicy::Skip,
            },
            2_600,
        )
        .await
        .expect_err("same scope must fail");
    assert!(matches!(same_err, StorageError::InvalidData(_)));

    // 4. 不在宛先プロジェクトは NotFound で拒否
    let missing_err = storage
        .import_glossary_scope(
            &GlossaryImportScopeParams {
                source: src_global,
                target: GlossaryScopeTarget {
                    scope: GlossaryScope::Project,
                    project_id: Some("proj_missing".to_owned()),
                    workspace_id: None,
                    session_id: None,
                },
                entry_ids: None,
                conflict_policy: GlossaryConflictPolicy::Skip,
            },
            2_700,
        )
        .await
        .expect_err("missing target project must fail");
    assert!(matches!(missing_err, StorageError::NotFound(_)));
}

#[tokio::test]
async fn import_glossary_scopeが500件超の大量entry_idsでもチャンク分割で安全に動作する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    let storage = SqliteStorage::open(&db_path).await.expect("open storage");

    insert_test_project(&db_path, "proj_bulk", "Bulk Project").await;

    let mut ids = Vec::with_capacity(1_050);
    for idx in 0..3u32 {
        let entry = storage
            .upsert_glossary_entry(
                &GlossaryUpsertParams {
                    scope: GlossaryScope::Global,
                    project_id: None,
                    workspace_id: None,
                    session_id: None,
                    term: format!("BULK_{idx}"),
                    aliases: vec![],
                    expansion: None,
                    summary: format!("Bulk entry {idx}"),
                    context_note: None,
                    category: GlossaryCategoryKind::CloudInfra,
                    extra_senses: vec![],
                    source: Some(GlossaryEntrySource::Manual),
                },
                None,
                None,
                3_000 + u64::from(idx),
            )
            .await
            .expect("upsert bulk entry");
        ids.push(entry.entry_id);
    }
    // 500 件チャンク境界を複数回跨ぐ 1,050 件の entry_ids を生成
    for idx in 0..1_047u32 {
        ids.push(format!("gls_nonexistent_{idx:04}"));
    }

    let res = storage
        .import_glossary_scope(
            &GlossaryImportScopeParams {
                source: GlossaryScopeTarget {
                    scope: GlossaryScope::Global,
                    project_id: None,
                    workspace_id: None,
                    session_id: None,
                },
                target: GlossaryScopeTarget {
                    scope: GlossaryScope::Project,
                    project_id: Some("proj_bulk".to_owned()),
                    workspace_id: None,
                    session_id: None,
                },
                entry_ids: Some(ids),
                conflict_policy: GlossaryConflictPolicy::Skip,
            },
            4_000,
        )
        .await
        .expect("bulk chunked import must succeed");
    assert_eq!(res.imported_count, 3);
    assert_eq!(res.overwritten_count, 0);
    assert_eq!(res.skipped_count, 0);
}
