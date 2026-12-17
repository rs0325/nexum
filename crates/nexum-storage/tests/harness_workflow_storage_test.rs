//! M3-2 DB マイグレーション 0003（ハーネス属性・ワークフロー・コンパクション・プロバイダキー台帳）統合テスト。

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use nexum_contracts::{
    CompactionStrategy, CompactionTriggerKind, ExecutionTarget, ScratchFileRef,
    SessionCompactionRecord, SessionStatus, SessionSummary, WorkflowRunDetail, WorkflowRunStatus,
    WorkflowStageKind, WorkflowStageRunStatus, WorkflowStageRunSummary, WorkspaceRecord,
};
use nexum_storage::{SqliteStorage, StorageError, WorkflowStageStatusUpdate};

fn make_workspace(workspace_id: &str, root_path: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        workspace_id: workspace_id.to_owned(),
        name: format!("Workspace {workspace_id}"),
        root_path: root_path.to_owned(),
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

fn make_session(workspace_id: &str, session_id: &str, status: SessionStatus) -> SessionSummary {
    SessionSummary {
        session_id: session_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        driver_id: "nexum-harness".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: format!("Session {session_id}"),
        status,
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

fn make_stage(
    stage_id: &str,
    stage_kind: WorkflowStageKind,
    driver_id: &str,
    depends_on: Vec<&str>,
    status: WorkflowStageRunStatus,
    session_id: Option<&str>,
    updated_at_ms: u64,
) -> WorkflowStageRunSummary {
    WorkflowStageRunSummary {
        stage_id: stage_id.to_owned(),
        display_name: format!("Stage {stage_id}"),
        stage_kind,
        driver_id: driver_id.to_owned(),
        harness_name: if driver_id == "nexum-harness" {
            Some("default".to_owned())
        } else {
            None
        },
        role: if driver_id == "nexum-harness" {
            Some("implementer".to_owned())
        } else {
            None
        },
        status,
        depends_on: depends_on.into_iter().map(str::to_owned).collect(),
        session_id: session_id.map(str::to_owned),
        worktree_path: None,
        active_attention_id: None,
        output_summary: None,
        last_error: None,
        started_at_ms: None,
        finished_at_ms: None,
        updated_at_ms,
    }
}

fn make_workflow_run(
    workflow_run_id: &str,
    workspace_id: &str,
    status: WorkflowRunStatus,
    stages: Vec<WorkflowStageRunSummary>,
    created_at_ms: u64,
    updated_at_ms: u64,
) -> WorkflowRunDetail {
    WorkflowRunDetail {
        workflow_run_id: workflow_run_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        harness_name: "default".to_owned(),
        workflow_id: "standard_pipeline".to_owned(),
        display_name: "Standard Pipeline".to_owned(),
        goal_prompt: "Implement feature".to_owned(),
        status,
        last_error: None,
        stages,
        created_at_ms,
        updated_at_ms,
        finished_at_ms: None,
    }
}

#[tokio::test]
async fn migrations_0001_to_0003_apply_on_in_memory_and_file_sqlite() {
    let mem = SqliteStorage::open_in_memory()
        .await
        .expect("open in-memory db");
    assert!(mem.foreign_keys_enabled().await.expect("fk check"));
    mem.close().await;

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("nexum-m3-storage-test-{unique}"));
    let db_path = dir.join("state.db");

    let file_storage = SqliteStorage::open(&db_path).await.expect("open file db");
    assert!(file_storage.foreign_keys_enabled().await.expect("fk check"));
    assert_eq!(
        file_storage
            .journal_mode()
            .await
            .expect("journal mode")
            .to_lowercase(),
        "wal"
    );

    let ws = make_workspace("ws_file", "/repos/file");
    file_storage.create_workspace(&ws).await.expect("create ws");
    file_storage
        .upsert_provider_key_registry("openai", 2_000)
        .await
        .expect("upsert registry");
    file_storage.close().await;

    // Reopen existing file DB (idempotent migration check).
    let reopened = SqliteStorage::open(&db_path).await.expect("reopen file db");
    let entries = reopened
        .list_provider_key_registry()
        .await
        .expect("list registry");
    assert_eq!(entries, vec![("openai".to_owned(), 2_000)]);
    reopened.close().await;

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_harness_metadata_roundtrips_across_read_and_recovery_paths() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_workspace(&make_workspace("ws_1", "/repos/ws_1"))
        .await
        .expect("create ws");

    let mut ses = make_session("ws_1", "ses_1", SessionStatus::Running);
    ses.harness_name = Some("custom-harness".to_owned());
    ses.harness_role = Some("architect".to_owned());
    ses.workflow_run_id = Some("run_1".to_owned());
    ses.workflow_stage_id = Some("design".to_owned());
    let target = ses.target.clone();

    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    let loaded = storage
        .get_session("ses_1")
        .await
        .expect("get session")
        .expect("session exists");
    assert_eq!(loaded.harness_name.as_deref(), Some("custom-harness"));
    assert_eq!(loaded.harness_role.as_deref(), Some("architect"));
    assert_eq!(loaded.workflow_run_id.as_deref(), Some("run_1"));
    assert_eq!(loaded.workflow_stage_id.as_deref(), Some("design"));

    let listed = storage
        .list_sessions(Some("ws_1"))
        .await
        .expect("list sessions");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].harness_name.as_deref(), Some("custom-harness"));
    assert_eq!(listed[0].workflow_stage_id.as_deref(), Some("design"));

    let recovered = storage
        .recover_running_sessions_on_startup(5_000)
        .await
        .expect("recover running");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].status, SessionStatus::Idle);
    assert_eq!(recovered[0].harness_name.as_deref(), Some("custom-harness"));
    assert_eq!(recovered[0].harness_role.as_deref(), Some("architect"));
    assert_eq!(recovered[0].workflow_run_id.as_deref(), Some("run_1"));
    assert_eq!(recovered[0].workflow_stage_id.as_deref(), Some("design"));

    let updated = storage
        .update_session_harness_metadata(
            "ses_1",
            Some("other-harness"),
            Some("reviewer"),
            Some("run_2"),
            Some("review"),
            6_000,
        )
        .await
        .expect("update harness metadata");
    assert!(updated);

    let after_update = storage
        .get_session("ses_1")
        .await
        .expect("get updated session")
        .expect("session exists");
    assert_eq!(after_update.harness_name.as_deref(), Some("other-harness"));
    assert_eq!(after_update.harness_role.as_deref(), Some("reviewer"));
    assert_eq!(after_update.workflow_run_id.as_deref(), Some("run_2"));
    assert_eq!(after_update.workflow_stage_id.as_deref(), Some("review"));
    assert_eq!(after_update.updated_at_ms, 6_000);

    let missing = storage
        .update_session_harness_metadata("ses_missing", None, None, None, None, 7_000)
        .await
        .expect("update missing session");
    assert!(!missing);

    storage.close().await;
}

#[tokio::test]
async fn workflow_run_crud_atomicity_ordering_and_cascade_rules() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_workspace(&make_workspace("ws_a", "/repos/ws_a"))
        .await
        .expect("create ws_a");
    storage
        .create_workspace(&make_workspace("ws_b", "/repos/ws_b"))
        .await
        .expect("create ws_b");

    let ses_a = make_session("ws_a", "ses_a", SessionStatus::Idle);
    storage
        .create_session(&ses_a, &ses_a.target.clone(), None, None)
        .await
        .expect("create ses_a");
    let ses_b = make_session("ws_b", "ses_b", SessionStatus::Idle);
    storage
        .create_session(&ses_b, &ses_b.target.clone(), None, None)
        .await
        .expect("create ses_b");

    // 原子性: 重複 stage_id で失敗したとき、親 workflow_runs もロールバックされる
    let bad_dup_run = make_workflow_run(
        "run_dup",
        "ws_a",
        WorkflowRunStatus::Running,
        vec![
            make_stage(
                "design",
                WorkflowStageKind::Agent,
                "nexum-harness",
                vec![],
                WorkflowStageRunStatus::Running,
                Some("ses_a"),
                1_000,
            ),
            make_stage(
                "design",
                WorkflowStageKind::Agent,
                "nexum-harness",
                vec![],
                WorkflowStageRunStatus::Pending,
                None,
                1_000,
            ),
        ],
        1_000,
        1_000,
    );
    let err = storage
        .create_workflow_run_with_stages(&bad_dup_run, "{}")
        .await
        .expect_err("duplicate stage must fail");
    assert!(matches!(err, StorageError::Conflict(_)), "got {err:?}");
    assert!(
        storage
            .get_workflow_run_detail("run_dup")
            .await
            .expect("get dup")
            .is_none()
    );

    // 原子性: 別ワークスペースの session_id を参照した場合もロールバックされる
    let bad_cross_ws = make_workflow_run(
        "run_cross",
        "ws_a",
        WorkflowRunStatus::Running,
        vec![make_stage(
            "design",
            WorkflowStageKind::Agent,
            "nexum-harness",
            vec![],
            WorkflowStageRunStatus::Pending,
            Some("ses_b"),
            1_000,
        )],
        1_000,
        1_000,
    );
    let cross_err = storage
        .create_workflow_run_with_stages(&bad_cross_ws, "{}")
        .await
        .expect_err("cross-workspace session must fail");
    assert!(
        matches!(cross_err, StorageError::InvalidData(_)),
        "got {cross_err:?}"
    );
    assert!(
        storage
            .get_workflow_run_detail("run_cross")
            .await
            .expect("get cross")
            .is_none()
    );

    // 正常作成（2 件）
    let run_1 = make_workflow_run(
        "run_1",
        "ws_a",
        WorkflowRunStatus::Running,
        vec![
            make_stage(
                "design",
                WorkflowStageKind::Agent,
                "nexum-harness",
                vec![],
                WorkflowStageRunStatus::Running,
                Some("ses_a"),
                1_100,
            ),
            make_stage(
                "gate",
                WorkflowStageKind::HumanGate,
                "human_gate",
                vec!["design"],
                WorkflowStageRunStatus::Pending,
                None,
                1_100,
            ),
        ],
        1_000,
        1_100,
    );
    let run_2 = make_workflow_run(
        "run_2",
        "ws_a",
        WorkflowRunStatus::Running,
        vec![make_stage(
            "only",
            WorkflowStageKind::Agent,
            "nexum-harness",
            vec![],
            WorkflowStageRunStatus::Pending,
            None,
            1_500,
        )],
        1_400,
        1_500,
    );
    storage
        .create_workflow_run_with_stages(&run_1, "{\"stages\":2}")
        .await
        .expect("create run_1");
    storage
        .create_workflow_run_with_stages(&run_2, "{\"stages\":1}")
        .await
        .expect("create run_2");

    // updated_at_ms DESC ソート順確認
    let listed = storage
        .list_workflow_runs("ws_a", 0)
        .await
        .expect("list runs");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].workflow_run_id, "run_2");
    assert_eq!(listed[1].workflow_run_id, "run_1");
    assert_eq!(listed[1].stages.len(), 2);
    assert_eq!(listed[1].stages[0].stage_id, "design");
    assert_eq!(listed[1].stages[1].stage_id, "gate");
    assert_eq!(listed[1].stages[1].depends_on, vec!["design".to_owned()]);

    // ステージ更新が親 workflow_runs.updated_at_ms も更新すること（ビルダーによる部分更新）
    let updated_stage = storage
        .update_workflow_stage_status(
            "run_1",
            "design",
            WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Completed, 2_000)
                .with_session_id(Some("ses_a"))
                .with_worktree_path(Some("/repos/ws_a-wt"))
                .with_active_attention_id(Some("att_stage_1"))
                .with_output_summary(Some("設計完了"))
                .with_last_error(Some("transient"))
                .with_started_at_ms(Some(1_100))
                .with_finished_at_ms(Some(2_000)),
        )
        .await
        .expect("update stage");
    assert!(updated_stage);

    // 未指定フィールド（None）は保持され、Some(None) は NULL クリアされること。
    // また古い updated_at_ms を渡しても親 workflow_runs.updated_at_ms は逆行しないこと。
    let partial_updated = storage
        .update_workflow_stage_status(
            "run_1",
            "design",
            WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Completed, 1_500)
                .with_active_attention_id(None)
                .with_last_error(None),
        )
        .await
        .expect("partial update stage");
    assert!(partial_updated);

    // 存在しない workflow_run_id / stage_id は Ok(false) を返す
    assert!(
        !storage
            .update_workflow_stage_status(
                "run_missing",
                "design",
                WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Failed, 3_000),
            )
            .await
            .expect("update missing run stage")
    );
    assert!(
        !storage
            .update_workflow_stage_status(
                "run_1",
                "stage_missing",
                WorkflowStageStatusUpdate::new(WorkflowStageRunStatus::Failed, 3_000),
            )
            .await
            .expect("update missing stage")
    );

    let after_stage_update = storage
        .list_workflow_runs("ws_a", 10)
        .await
        .expect("list after stage update");
    assert_eq!(after_stage_update[0].workflow_run_id, "run_1");
    assert_eq!(after_stage_update[0].updated_at_ms, 2_000);
    assert_eq!(
        after_stage_update[0].stages[0].status,
        WorkflowStageRunStatus::Completed
    );
    assert_eq!(
        after_stage_update[0].stages[0].session_id.as_deref(),
        Some("ses_a")
    );
    assert_eq!(
        after_stage_update[0].stages[0].output_summary.as_deref(),
        Some("設計完了")
    );
    assert_eq!(
        after_stage_update[0].stages[0].worktree_path.as_deref(),
        Some("/repos/ws_a-wt")
    );
    assert_eq!(after_stage_update[0].stages[0].started_at_ms, Some(1_100));
    assert_eq!(after_stage_update[0].stages[0].finished_at_ms, Some(2_000));
    assert_eq!(after_stage_update[0].stages[0].active_attention_id, None);
    assert_eq!(after_stage_update[0].stages[0].last_error, None);

    // workflow_runs 本体更新
    let updated_run = storage
        .update_workflow_run_status(
            "run_1",
            WorkflowRunStatus::Completed,
            None,
            2_500,
            Some(2_500),
        )
        .await
        .expect("update run status");
    assert!(updated_run);
    assert!(
        !storage
            .update_workflow_run_status(
                "run_missing",
                WorkflowRunStatus::Cancelled,
                Some("missing"),
                2_600,
                Some(2_600),
            )
            .await
            .expect("update missing run")
    );
    let detail = storage
        .get_workflow_run_detail("run_1")
        .await
        .expect("get run_1")
        .expect("run_1 exists");
    assert_eq!(detail.status, WorkflowRunStatus::Completed);
    assert_eq!(detail.finished_at_ms, Some(2_500));

    // limit = 1 / u32::MAX / 0 件ワークスペース確認
    let limited = storage
        .list_workflow_runs("ws_a", 1)
        .await
        .expect("list limited");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].workflow_run_id, "run_1");

    let max_limited = storage
        .list_workflow_runs("ws_a", u32::MAX)
        .await
        .expect("list max limited");
    assert_eq!(max_limited.len(), 2);

    let empty_runs = storage
        .list_workflow_runs("ws_b", 0)
        .await
        .expect("list empty workspace");
    assert!(empty_runs.is_empty());

    // 非辞書順 stage_id の宣言順保持テスト
    let unordered_ids = ["z_design", "a_gate", "m_impl", "b_review"];
    let ordered_run = make_workflow_run(
        "run_order",
        "ws_b",
        WorkflowRunStatus::Running,
        unordered_ids
            .iter()
            .map(|id| {
                make_stage(
                    id,
                    WorkflowStageKind::Agent,
                    "nexum-harness",
                    vec![],
                    WorkflowStageRunStatus::Pending,
                    None,
                    3_000,
                )
            })
            .collect(),
        3_000,
        3_000,
    );
    storage
        .create_workflow_run_with_stages(&ordered_run, "{}")
        .await
        .expect("create run_order");
    let ordered_detail = storage
        .get_workflow_run_detail("run_order")
        .await
        .expect("get run_order")
        .expect("run_order exists");
    let actual_detail_ids: Vec<&str> = ordered_detail
        .stages
        .iter()
        .map(|s| s.stage_id.as_str())
        .collect();
    assert_eq!(actual_detail_ids, unordered_ids);
    let ordered_listed = storage
        .list_workflow_runs("ws_b", 10)
        .await
        .expect("list run_order");
    let actual_list_ids: Vec<&str> = ordered_listed[0]
        .stages
        .iter()
        .map(|s| s.stage_id.as_str())
        .collect();
    assert_eq!(actual_list_ids, unordered_ids);

    // ワークスペース削除カスケード確認
    assert!(storage.delete_workspace("ws_a").await.expect("delete ws_a"));
    assert!(
        storage
            .get_workflow_run_detail("run_1")
            .await
            .expect("get deleted run_1")
            .is_none()
    );
    assert!(
        storage
            .list_workflow_runs("ws_a", 10)
            .await
            .expect("list deleted ws_a")
            .is_empty()
    );

    storage.close().await;
}

#[tokio::test]
async fn workflow_stage_session_delete_sets_null_on_file_sqlite() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("nexum-m3-fk-test-{unique}"));
    let db_path = dir.join("state.db");

    let storage = SqliteStorage::open(&db_path).await.expect("open file db");
    storage
        .create_workspace(&make_workspace("ws_1", "/repos/ws_1"))
        .await
        .expect("create ws");
    let ses = make_session("ws_1", "ses_temp", SessionStatus::Idle);
    storage
        .create_session(&ses, &ses.target.clone(), None, None)
        .await
        .expect("create ses");

    let run = make_workflow_run(
        "run_1",
        "ws_1",
        WorkflowRunStatus::Running,
        vec![make_stage(
            "design",
            WorkflowStageKind::Agent,
            "nexum-harness",
            vec![],
            WorkflowStageRunStatus::Running,
            Some("ses_temp"),
            1_000,
        )],
        1_000,
        1_000,
    );
    storage
        .create_workflow_run_with_stages(&run, "{}")
        .await
        .expect("create run");

    let raw_opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .foreign_keys(true);
    let raw_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(raw_opts)
        .await
        .expect("open raw pool");
    sqlx::query("DELETE FROM sessions WHERE session_id = 'ses_temp'")
        .execute(&raw_pool)
        .await
        .expect("delete session");
    raw_pool.close().await;

    let after = storage
        .get_workflow_run_detail("run_1")
        .await
        .expect("get run after session delete")
        .expect("run must still exist");
    assert_eq!(after.stages.len(), 1);
    assert_eq!(after.stages[0].session_id, None);

    storage.close().await;
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn recover_running_workflows_updates_only_active_runs() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_workspace(&make_workspace("ws_1", "/repos/ws_1"))
        .await
        .expect("create ws");

    let running_run = make_workflow_run(
        "run_active",
        "ws_1",
        WorkflowRunStatus::Running,
        vec![
            make_stage(
                "s1",
                WorkflowStageKind::Agent,
                "nexum-harness",
                vec![],
                WorkflowStageRunStatus::Completed,
                None,
                1_000,
            ),
            make_stage(
                "s2",
                WorkflowStageKind::Agent,
                "nexum-harness",
                vec!["s1"],
                WorkflowStageRunStatus::Running,
                None,
                1_100,
            ),
            {
                let mut s3 = make_stage(
                    "s3",
                    WorkflowStageKind::HumanGate,
                    "human_gate",
                    vec!["s2"],
                    WorkflowStageRunStatus::Pending,
                    None,
                    1_100,
                );
                s3.active_attention_id = Some("att_stale_pending".to_owned());
                s3
            },
        ],
        1_000,
        1_100,
    );
    let mut gate_stage = make_stage(
        "g1",
        WorkflowStageKind::HumanGate,
        "human_gate",
        vec![],
        WorkflowStageRunStatus::WaitingGate,
        None,
        1_200,
    );
    gate_stage.active_attention_id = Some("att_1".to_owned());
    let waiting_run = make_workflow_run(
        "run_gate",
        "ws_1",
        WorkflowRunStatus::WaitingGate,
        vec![gate_stage],
        1_200,
        1_200,
    );
    let completed_run = make_workflow_run(
        "run_done",
        "ws_1",
        WorkflowRunStatus::Completed,
        vec![make_stage(
            "d1",
            WorkflowStageKind::Agent,
            "nexum-harness",
            vec![],
            WorkflowStageRunStatus::Completed,
            None,
            1_300,
        )],
        1_300,
        1_300,
    );
    let cancelled_run = make_workflow_run(
        "run_cancelled",
        "ws_1",
        WorkflowRunStatus::Cancelled,
        vec![make_stage(
            "c1",
            WorkflowStageKind::Agent,
            "nexum-harness",
            vec![],
            WorkflowStageRunStatus::Cancelled,
            None,
            1_400,
        )],
        1_400,
        1_400,
    );

    let mut failed_run = make_workflow_run(
        "run_failed",
        "ws_1",
        WorkflowRunStatus::Failed,
        vec![make_stage(
            "f1",
            WorkflowStageKind::Agent,
            "nexum-harness",
            vec![],
            WorkflowStageRunStatus::Failed,
            None,
            1_500,
        )],
        1_500,
        1_500,
    );
    failed_run.last_error = Some("original error".to_owned());
    failed_run.finished_at_ms = Some(1_500);

    for run in [
        &running_run,
        &waiting_run,
        &completed_run,
        &cancelled_run,
        &failed_run,
    ] {
        storage
            .create_workflow_run_with_stages(run, "{}")
            .await
            .expect("create run");
    }

    let recovered = storage
        .recover_running_workflows_on_startup(9_999, "daemon restarted")
        .await
        .expect("recover workflows");
    assert_eq!(recovered, 2);

    let active = storage
        .get_workflow_run_detail("run_active")
        .await
        .expect("get active")
        .expect("exists");
    assert_eq!(active.status, WorkflowRunStatus::Failed);
    assert_eq!(active.last_error.as_deref(), Some("daemon restarted"));
    assert_eq!(active.finished_at_ms, Some(9_999));
    assert_eq!(active.stages[0].status, WorkflowStageRunStatus::Completed);
    assert_eq!(active.stages[1].status, WorkflowStageRunStatus::Failed);
    assert_eq!(
        active.stages[1].last_error.as_deref(),
        Some("daemon restarted")
    );
    assert_eq!(active.stages[2].status, WorkflowStageRunStatus::Cancelled);
    assert_eq!(active.stages[2].active_attention_id, None);

    let gate = storage
        .get_workflow_run_detail("run_gate")
        .await
        .expect("get gate")
        .expect("exists");
    assert_eq!(gate.status, WorkflowRunStatus::Failed);
    assert_eq!(gate.stages[0].status, WorkflowStageRunStatus::Failed);
    assert_eq!(gate.stages[0].active_attention_id, None);

    let done = storage
        .get_workflow_run_detail("run_done")
        .await
        .expect("get done")
        .expect("exists");
    assert_eq!(done.status, WorkflowRunStatus::Completed);
    assert_eq!(done.updated_at_ms, 1_300);

    let cancelled = storage
        .get_workflow_run_detail("run_cancelled")
        .await
        .expect("get cancelled")
        .expect("exists");
    assert_eq!(cancelled.status, WorkflowRunStatus::Cancelled);
    assert_eq!(cancelled.updated_at_ms, 1_400);

    let failed = storage
        .get_workflow_run_detail("run_failed")
        .await
        .expect("get failed")
        .expect("exists");
    assert_eq!(failed.status, WorkflowRunStatus::Failed);
    assert_eq!(failed.last_error.as_deref(), Some("original error"));
    assert_eq!(failed.updated_at_ms, 1_500);
    assert_eq!(failed.finished_at_ms, Some(1_500));

    // 2 回目は復旧件数 0
    let second = storage
        .recover_running_workflows_on_startup(10_000, "daemon restarted")
        .await
        .expect("second recover");
    assert_eq!(second, 0);

    storage.close().await;
}

#[tokio::test]
async fn session_compactions_insert_list_ascending_and_cascade_on_session_delete() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("nexum-m3-compaction-test-{unique}"));
    let db_path = dir.join("state.db");

    let storage = SqliteStorage::open(&db_path).await.expect("open file db");
    storage
        .create_workspace(&make_workspace("ws_1", "/repos/ws_1"))
        .await
        .expect("create ws");
    let ses = make_session("ws_1", "ses_c", SessionStatus::Idle);
    storage
        .create_session(&ses, &ses.target.clone(), None, None)
        .await
        .expect("create ses");

    let r2 = SessionCompactionRecord {
        compaction_id: "cmp_2".to_owned(),
        session_id: "ses_c".to_owned(),
        turn_id: Some("t2".to_owned()),
        trigger_kind: CompactionTriggerKind::Manual,
        strategy: CompactionStrategy::SlidingWindow,
        compactor_model: None,
        tokens_before: 100_000,
        tokens_after: 18_000,
        evicted_messages_count: 14,
        pinned_files: vec!["AGENTS.md".to_owned()],
        scratch_files: vec![],
        summary_text: "Second summary".to_owned(),
        seq_id: 20,
        created_at_ms: 2_000,
    };
    let r1 = SessionCompactionRecord {
        compaction_id: "cmp_1".to_owned(),
        session_id: "ses_c".to_owned(),
        turn_id: Some("t1".to_owned()),
        trigger_kind: CompactionTriggerKind::AutoThreshold,
        strategy: CompactionStrategy::StructuredSummary,
        compactor_model: Some("openai/gpt-4.1-mini".to_owned()),
        tokens_before: 85_000,
        tokens_after: 12_000,
        evicted_messages_count: 9,
        pinned_files: vec!["AGENTS.md".to_owned(), "docs/arch.md".to_owned()],
        scratch_files: vec![ScratchFileRef {
            call_id: "call_1".to_owned(),
            tool_name: "shell_exec".to_owned(),
            relative_path: "scratch/ses_c/call_1.txt".to_owned(),
            byte_len: 40_000,
            line_count: 900,
        }],
        summary_text: "First summary".to_owned(),
        seq_id: 10,
        created_at_ms: 1_000,
    };

    // 逆順で挿入しても created_at_ms ASC で返る
    storage
        .insert_session_compaction(&r2)
        .await
        .expect("insert r2");
    storage
        .insert_session_compaction(&r1)
        .await
        .expect("insert r1");

    let list = storage
        .list_session_compactions("ses_c")
        .await
        .expect("list compactions");
    assert_eq!(list, vec![r1.clone(), r2.clone()]);

    // 同一 created_at_ms では seq_id ASC で安定ソートされること
    let r_tie_high = SessionCompactionRecord {
        compaction_id: "cmp_tie_a".to_owned(),
        seq_id: 30,
        created_at_ms: 2_000,
        ..r2.clone()
    };
    let r_tie_low = SessionCompactionRecord {
        compaction_id: "cmp_tie_z".to_owned(),
        seq_id: 25,
        created_at_ms: 2_000,
        ..r2.clone()
    };
    storage
        .insert_session_compaction(&r_tie_high)
        .await
        .expect("insert tie high");
    storage
        .insert_session_compaction(&r_tie_low)
        .await
        .expect("insert tie low");
    let tie_ids: Vec<String> = storage
        .list_session_compactions("ses_c")
        .await
        .expect("list tie compactions")
        .into_iter()
        .map(|r| r.compaction_id)
        .collect();
    assert_eq!(tie_ids, vec!["cmp_1", "cmp_2", "cmp_tie_z", "cmp_tie_a"]);

    // u64 > i64::MAX の拒否
    let overflow_record = SessionCompactionRecord {
        compaction_id: "cmp_overflow".to_owned(),
        tokens_before: (i64::MAX as u64) + 1,
        ..r2.clone()
    };
    let overflow_err = storage
        .insert_session_compaction(&overflow_record)
        .await
        .expect_err("overflow tokens_before must fail");
    assert!(
        matches!(overflow_err, StorageError::InvalidData(_)),
        "got {overflow_err:?}"
    );

    // 破損した pinned_files_json / scratch_files_json で StorageError::InvalidData が返ること
    let raw_opts_corrupt = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .foreign_keys(true);
    let raw_pool_corrupt = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(raw_opts_corrupt)
        .await
        .expect("open raw pool corrupt");
    sqlx::query(
        "UPDATE session_compactions SET pinned_files_json = '{bad' WHERE compaction_id = 'cmp_1'",
    )
    .execute(&raw_pool_corrupt)
    .await
    .expect("corrupt pinned_files_json");
    let corrupt_pinned = storage
        .list_session_compactions("ses_c")
        .await
        .expect_err("corrupt pinned_files_json must fail");
    assert!(
        matches!(corrupt_pinned, StorageError::InvalidData(_)),
        "got {corrupt_pinned:?}"
    );
    sqlx::query("UPDATE session_compactions SET pinned_files_json = '[]', scratch_files_json = 'not-json' WHERE compaction_id = 'cmp_1'")
        .execute(&raw_pool_corrupt)
        .await
        .expect("corrupt scratch_files_json");
    let corrupt_scratch = storage
        .list_session_compactions("ses_c")
        .await
        .expect_err("corrupt scratch_files_json must fail");
    assert!(
        matches!(corrupt_scratch, StorageError::InvalidData(_)),
        "got {corrupt_scratch:?}"
    );
    raw_pool_corrupt.close().await;

    // セッション削除でカスケード削除される
    let raw_opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .foreign_keys(true);
    let raw_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(raw_opts)
        .await
        .expect("open raw pool");
    sqlx::query("DELETE FROM sessions WHERE session_id = 'ses_c'")
        .execute(&raw_pool)
        .await
        .expect("delete session");
    raw_pool.close().await;

    let after = storage
        .list_session_compactions("ses_c")
        .await
        .expect("list after delete");
    assert!(after.is_empty());

    storage.close().await;
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn provider_key_registry_crud_and_validation() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");

    storage
        .upsert_provider_key_registry("openai", 1_000)
        .await
        .expect("upsert openai");
    storage
        .upsert_provider_key_registry("anthropic", 1_500)
        .await
        .expect("upsert anthropic");
    storage
        .upsert_provider_key_registry("openai", 2_000)
        .await
        .expect("update openai timestamp");

    let list = storage
        .list_provider_key_registry()
        .await
        .expect("list registry");
    assert_eq!(
        list,
        vec![
            ("anthropic".to_owned(), 1_500),
            ("openai".to_owned(), 2_000)
        ]
    );

    assert!(
        storage
            .delete_provider_key_registry("openai")
            .await
            .expect("delete openai")
    );
    assert!(
        !storage
            .delete_provider_key_registry("openai")
            .await
            .expect("delete openai again")
    );

    let after_delete = storage
        .list_provider_key_registry()
        .await
        .expect("list after delete");
    assert_eq!(after_delete, vec![("anthropic".to_owned(), 1_500)]);

    // 制約違反（空文字 / 65文字 / 制御文字 / 前後空白 / 大文字・記号・非ASCII）の拒否
    for bad in [
        "".to_owned(),
        "a".repeat(65),
        "openai\n".to_owned(),
        " openai".to_owned(),
        "OpenAI".to_owned(),
        "../etc".to_owned(),
        "foo/bar".to_owned(),
        "-leading".to_owned(),
        "_bad".to_owned(),
        "my provider".to_owned(),
        "プロバイダ".to_owned(),
    ] {
        let err = storage
            .upsert_provider_key_registry(&bad, 3_000)
            .await
            .expect_err("invalid provider_id must fail");
        assert!(matches!(err, StorageError::InvalidData(_)), "got {err:?}");
    }

    // ちょうど 64 文字は許可
    let max_id = "x".repeat(64);
    storage
        .upsert_provider_key_registry(&max_id, 3_500)
        .await
        .expect("64-char provider_id must succeed");

    storage.close().await;
}
