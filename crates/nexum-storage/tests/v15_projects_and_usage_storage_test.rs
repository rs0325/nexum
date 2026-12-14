//! `v1.5` (M11-2) ストレージ層統合テスト:
//! 論理プロジェクト CRUD・WS/セッション拡張・稼働時刻・使用量集計。

use nexum_contracts::{
    CompactionStrategy, CompactionTriggerKind, ExecutionTarget, NormalizedAgentEvent,
    PersistedSessionEvent, ProjectRecord, ProjectUpdateParams, ProviderAdapterKind,
    ProviderAuthScheme, ProviderModelPreset, ProviderPresetDescriptor, SessionCompactionRecord,
    SessionReorderParams, SessionReorderScope, SessionStatus, SessionSummary, SessionUpdateParams,
    WorkspaceRecord, WsServerEnvelope,
};
use nexum_storage::{SqliteStorage, StorageError};

fn make_workspace(id: &str, name: &str, root_path: &str, ts: u64) -> WorkspaceRecord {
    WorkspaceRecord {
        workspace_id: id.to_owned(),
        name: name.to_owned(),
        root_path: root_path.to_owned(),
        is_git_repo: true,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        created_at_ms: ts,
        updated_at_ms: ts,
    }
}

fn make_session(
    id: &str,
    ws_id: &str,
    title: &str,
    project_id: Option<&str>,
    ts: u64,
) -> SessionSummary {
    SessionSummary {
        session_id: id.to_owned(),
        workspace_id: ws_id.to_owned(),
        driver_id: "mock".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: title.to_owned(),
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: "/repos/demo".to_owned(),
        },
        worktree_path: None,
        model_override: None,
        reasoning_effort: None,
        project_id: project_id.map(str::to_owned),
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
        created_at_ms: ts,
        updated_at_ms: ts,
    }
}

#[tokio::test]
async fn project_crud_reorder_and_safe_delete_preserves_sessions() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");

    let ws = make_workspace("ws_1", "Repo A", "/repos/a", 100);
    storage.create_workspace(&ws).await.expect("create ws");

    let p1 = storage
        .create_project(&ProjectRecord {
            project_id: "prj_1".to_owned(),
            name: "Alpha".to_owned(),
            color: Some("#3b82f6".to_owned()),
            description: Some("First project".to_owned()),
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        })
        .await
        .expect("create p1");
    assert_eq!(p1.name, "Alpha");
    assert_eq!(p1.color.as_deref(), Some("#3b82f6"));

    // 大文字小文字無視の重複名は Conflict
    let dup_err = storage
        .create_project(&ProjectRecord {
            project_id: "prj_dup".to_owned(),
            name: "alpha".to_owned(),
            color: None,
            description: None,
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 101,
            updated_at_ms: 101,
        })
        .await
        .expect_err("duplicate project name must fail");
    assert!(matches!(dup_err, StorageError::Conflict(_)));

    // 不正カラーは InvalidData
    let color_err = storage
        .create_project(&ProjectRecord {
            project_id: "prj_bad_color".to_owned(),
            name: "BadColor".to_owned(),
            color: Some("red".to_owned()),
            description: None,
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 102,
            updated_at_ms: 102,
        })
        .await
        .expect_err("invalid color must fail");
    assert!(matches!(color_err, StorageError::InvalidData(_)));

    let _p2 = storage
        .create_project(&ProjectRecord {
            project_id: "prj_2".to_owned(),
            name: "Beta".to_owned(),
            color: None,
            description: None,
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 103,
            updated_at_ms: 103,
        })
        .await
        .expect("create p2");

    // 更新（名称・色クリア・折り畳み）
    let updated = storage
        .update_project(
            &ProjectUpdateParams {
                project_id: "prj_1".to_owned(),
                name: Some("Alpha Renamed".to_owned()),
                update_color: true,
                color: None,
                update_description: true,
                description: Some("Updated desc".to_owned()),
                is_collapsed: Some(true),
            },
            200,
        )
        .await
        .expect("update project")
        .expect("project exists");
    assert_eq!(updated.name, "Alpha Renamed");
    assert_eq!(updated.color, None);
    assert_eq!(updated.description.as_deref(), Some("Updated desc"));
    assert!(updated.is_collapsed);

    // 並べ替え
    let reordered = storage
        .reorder_projects(&["prj_2".to_owned(), "prj_1".to_owned()], 210)
        .await
        .expect("reorder projects");
    assert_eq!(reordered.len(), 2);
    assert_eq!(reordered[0].project_id, "prj_2");
    assert_eq!(reordered[0].sort_order, 1000);
    assert_eq!(reordered[1].project_id, "prj_1");
    assert_eq!(reordered[1].sort_order, 2000);

    // セッションを prj_1 に紐づけてから prj_1 を削除 -> セッションは削除されず project_id = None に退避
    let s1 = make_session("ses_1", "ws_1", "S1", Some("prj_1"), 150);
    storage
        .create_session(&s1, &s1.target, None, None)
        .await
        .expect("create s1");

    let unassigned = storage
        .delete_project("prj_1", 300)
        .await
        .expect("delete project")
        .expect("project existed");
    assert_eq!(unassigned, vec!["ses_1".to_owned()]);

    let loaded_s1 = storage
        .get_session("ses_1")
        .await
        .expect("get s1")
        .expect("s1 must still exist");
    assert_eq!(loaded_s1.project_id, None);
    assert_eq!(loaded_s1.project_sort_order, 0);

    assert!(storage.get_project("prj_1").await.expect("get").is_none());
    storage.close().await;
}

#[tokio::test]
async fn workspace_and_session_extensions_persist_all_v15_fields() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");

    let ws1 = make_workspace("ws_1", "First", "/repos/1", 100);
    let ws2 = make_workspace("ws_2", "Second", "/repos/2", 200);
    storage.create_workspace(&ws1).await.expect("ws1");
    storage.create_workspace(&ws2).await.expect("ws2");

    let updated_ws1 = storage
        .update_workspace("ws_1", Some("First Renamed"), Some(true), 250)
        .await
        .expect("update ws1")
        .expect("ws1 exists");
    assert_eq!(updated_ws1.name, "First Renamed");
    assert!(updated_ws1.is_collapsed);

    let reordered_ws = storage
        .reorder_workspaces(&["ws_2".to_owned(), "ws_1".to_owned()], 260)
        .await
        .expect("reorder ws");
    assert_eq!(reordered_ws[0].workspace_id, "ws_2");
    assert_eq!(reordered_ws[1].workspace_id, "ws_1");

    storage
        .create_project(&ProjectRecord {
            project_id: "prj_a".to_owned(),
            name: "Proj A".to_owned(),
            color: None,
            description: None,
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        })
        .await
        .expect("prj_a");

    let s1 = make_session("ses_1", "ws_1", "One", Some("prj_a"), 100);
    let s2 = make_session("ses_2", "ws_1", "Two", Some("prj_a"), 110);
    storage
        .create_session(&s1, &s1.target, None, None)
        .await
        .expect("s1");
    storage
        .create_session(&s2, &s2.target, None, None)
        .await
        .expect("s2");

    // セッション更新（title, project_id, model_override, reasoning_effort）
    let upd_s1 = storage
        .update_session(
            &SessionUpdateParams {
                session_id: "ses_1".to_owned(),
                title: Some("One Updated".to_owned()),
                update_project: false,
                project_id: None,
                update_model: true,
                model_override: Some("openai::gpt-5".to_owned()),
                update_reasoning_effort: true,
                reasoning_effort: Some("high".to_owned()),
            },
            300,
        )
        .await
        .expect("update s1")
        .expect("s1 exists");
    assert_eq!(upd_s1.title, "One Updated");
    assert_eq!(upd_s1.model_override.as_deref(), Some("openai::gpt-5"));
    assert_eq!(upd_s1.reasoning_effort.as_deref(), Some("high"));

    // 稼働時刻の永続化
    assert!(
        storage
            .touch_session_turn_started("ses_1", 400)
            .await
            .expect("touch start")
    );
    assert!(
        storage
            .touch_session_output("ses_1", 450)
            .await
            .expect("touch output")
    );
    let refreshed = storage
        .get_session("ses_1")
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(refreshed.last_turn_started_at_ms, Some(400));
    assert_eq!(refreshed.last_output_at_ms, Some(450));

    // スコープ別並べ替え（Workspace と Project は独立）
    let ws_order = storage
        .reorder_sessions(
            &SessionReorderParams {
                scope: SessionReorderScope::Workspace,
                workspace_id: Some("ws_1".to_owned()),
                project_id: None,
                session_ids: vec!["ses_2".to_owned(), "ses_1".to_owned()],
            },
            500,
        )
        .await
        .expect("reorder ws sessions");
    assert_eq!(ws_order[0].session_id, "ses_2");
    assert_eq!(ws_order[0].sort_order, 1000);

    let proj_order = storage
        .reorder_sessions(
            &SessionReorderParams {
                scope: SessionReorderScope::Project,
                workspace_id: None,
                project_id: Some("prj_a".to_owned()),
                session_ids: vec!["ses_1".to_owned(), "ses_2".to_owned()],
            },
            510,
        )
        .await
        .expect("reorder project sessions");
    assert_eq!(proj_order[0].session_id, "ses_1");
    assert_eq!(proj_order[0].project_sort_order, 1000);
    assert_eq!(proj_order[0].sort_order, 2000);

    // 完了切替 & フィルタ
    let completed = storage
        .set_session_completed("ses_2", true, 600)
        .await
        .expect("complete s2")
        .expect("s2 exists");
    assert_eq!(completed.completed_at_ms, Some(600));

    let active_only = storage
        .list_sessions_filtered(Some("ws_1"), None, false)
        .await
        .expect("list active");
    assert_eq!(active_only.len(), 1);
    assert_eq!(active_only[0].session_id, "ses_1");

    // セッション削除のカスケード
    storage
        .insert_session_message("ses_2", "t1", "assistant", "hello cascade", 1, 601)
        .await
        .expect("insert msg");
    assert!(storage.delete_session("ses_2").await.expect("delete s2"));
    assert!(
        storage
            .get_session("ses_2")
            .await
            .expect("get s2")
            .is_none()
    );

    storage.close().await;
}

#[tokio::test]
async fn usage_summary_aggregates_periods_costs_unpriced_and_compactions() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");

    storage
        .create_workspace(&make_workspace("ws_1", "WS1", "/repos/1", 100))
        .await
        .expect("ws1");
    storage
        .create_workspace(&make_workspace("ws_2", "WS2", "/repos/2", 100))
        .await
        .expect("ws2");

    let mut s1 = make_session("ses_priced", "ws_1", "Priced", None, 100);
    s1.model_override = Some("openai::gpt-5".to_owned());
    let s2 = make_session("ses_unpriced", "ws_2", "Unpriced", None, 100);
    storage
        .create_session(&s1, &s1.target, None, s1.model_override.as_deref())
        .await
        .expect("s1");
    storage
        .create_session(&s2, &s2.target, None, None)
        .await
        .expect("s2");

    let month_start = 1_000_000u64;
    let today_start = 2_000_000u64;

    let append_ev = |storage: SqliteStorage,
                     seq: u64,
                     session_id: &'static str,
                     ts: u64,
                     event: NormalizedAgentEvent| async move {
        let persisted = PersistedSessionEvent {
            seq_id: seq,
            session_id: session_id.to_owned(),
            turn_id: event.turn_id().map(str::to_owned),
            event: event.clone(),
            created_at_ms: ts,
        };
        let env = WsServerEnvelope {
            seq_id: seq,
            timestamp_ms: ts,
            event: nexum_contracts::DaemonEvent::AgentEvent {
                session_id: session_id.to_owned(),
                event,
            },
        };
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append event");
    };

    // 先月（all_time のみ）: 実報告 cost_microdollars あり
    append_ev(
        storage.clone(),
        1,
        "ses_priced",
        500_000,
        NormalizedAgentEvent::TurnStarted {
            turn_id: "t1".to_owned(),
        },
    )
    .await;
    append_ev(
        storage.clone(),
        2,
        "ses_priced",
        500_100,
        NormalizedAgentEvent::UsageReported {
            turn_id: Some("t1".to_owned()),
            input_tokens: 1_000,
            output_tokens: 500,
            cached_input_tokens: Some(200),
            cache_creation_input_tokens: Some(50),
            cost_microdollars: Some(25_000), // $0.025
        },
    )
    .await;

    // 今月かつ今日より前: 単価表から計算（input 10$/M, output 30$/M -> 100k in = $1.0, 50k out = $1.5 => $2.5）
    append_ev(
        storage.clone(),
        3,
        "ses_priced",
        1_500_000,
        NormalizedAgentEvent::TurnStarted {
            turn_id: "t2".to_owned(),
        },
    )
    .await;
    append_ev(
        storage.clone(),
        4,
        "ses_priced",
        1_500_100,
        NormalizedAgentEvent::UsageReported {
            turn_id: Some("t2".to_owned()),
            input_tokens: 100_000,
            output_tokens: 50_000,
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            cost_microdollars: None,
        },
    )
    .await;

    // 今日: 単価不明セッション -> unpriced_tokens に計上
    append_ev(
        storage.clone(),
        5,
        "ses_unpriced",
        2_500_000,
        NormalizedAgentEvent::TurnStarted {
            turn_id: "t3".to_owned(),
        },
    )
    .await;
    append_ev(
        storage.clone(),
        6,
        "ses_unpriced",
        2_500_100,
        NormalizedAgentEvent::UsageReported {
            turn_id: Some("t3".to_owned()),
            input_tokens: 400,
            output_tokens: 100,
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            cost_microdollars: None,
        },
    )
    .await;

    // コンパクション履歴を 1 件追加
    storage
        .insert_session_compaction(&SessionCompactionRecord {
            compaction_id: "cmp_1".to_owned(),
            session_id: "ses_priced".to_owned(),
            turn_id: Some("t2".to_owned()),
            trigger_kind: CompactionTriggerKind::Manual,
            strategy: CompactionStrategy::SlidingWindow,
            compactor_model: None,
            tokens_before: 10_000,
            tokens_after: 3_000,
            evicted_messages_count: 5,
            pinned_files: Vec::new(),
            scratch_files: Vec::new(),
            summary_text: "summary".to_owned(),
            seq_id: 4,
            created_at_ms: 1_500_200,
        })
        .await
        .expect("insert compaction");

    let providers = vec![ProviderPresetDescriptor {
        provider_id: "openai".to_owned(),
        display_name: "OpenAI".to_owned(),
        adapter_kind: ProviderAdapterKind::OpenAi,
        auth_scheme: ProviderAuthScheme::KeyringApiKey,
        default_endpoint: None,
        models: vec![ProviderModelPreset {
            model_id: "gpt-5".to_owned(),
            display_name: "GPT-5".to_owned(),
            context_window_tokens: 128_000,
            supports_reasoning: true,
            input_cost_per_million_usd: Some(10.0),
            output_cost_per_million_usd: Some(30.0),
        }],
    }];

    let summary = storage
        .summarize_usage(today_start, month_start, Some("ws_1"), &providers)
        .await
        .expect("summarize usage");

    assert_eq!(summary.global.all_time.turn_count, 3);
    assert_eq!(summary.global.all_time.input_tokens, 101_400);
    assert_eq!(summary.global.all_time.output_tokens, 50_600);
    assert_eq!(summary.global.all_time.cached_input_tokens, 200);
    assert_eq!(summary.global.all_time.cache_creation_input_tokens, 50);
    assert!((summary.global.all_time.estimated_cost_usd - 2.525).abs() < 1e-6);
    assert_eq!(summary.global.all_time.unpriced_tokens, 500);

    assert_eq!(summary.global.this_month.turn_count, 2);
    assert_eq!(summary.global.today.turn_count, 1);
    assert_eq!(summary.global.today.unpriced_tokens, 500);

    let ws1 = summary.workspace.expect("ws_1 summary");
    assert_eq!(ws1.all_time.turn_count, 2);
    assert_eq!(ws1.all_time.unpriced_tokens, 0);
    assert!((ws1.all_time.estimated_cost_usd - 2.525).abs() < 1e-6);

    let priced_sess = summary
        .sessions
        .iter()
        .find(|s| s.session_id == "ses_priced")
        .expect("ses_priced");
    assert_eq!(priced_sess.compaction_count, 1);

    storage.close().await;
}
