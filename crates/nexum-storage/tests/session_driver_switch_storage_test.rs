//! `session.update` のドライバー切替に伴う永続化（外部セッション破棄・ハーネス情報解除・
//! Direct Self-Handover 境界設定・不正な `driver_id` や `system` / 取込アーカイブからの切替拒否・
//! 検証失敗時の非変更）を検証する。

use nexum_contracts::{
    DaemonEvent, ExecutionTarget, NormalizedAgentEvent, PersistedSessionEvent, SessionStatus,
    SessionSummary, SessionUpdateParams, WorkspaceRecord, WsServerEnvelope,
};
use nexum_storage::{SqliteStorage, StorageError};

async fn setup(driver_id: &str) -> SqliteStorage {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_workspace(&WorkspaceRecord {
            workspace_id: "ws_1".to_owned(),
            name: "Repo".to_owned(),
            root_path: "/repos/demo".to_owned(),
            is_git_repo: true,
            dock_layout_json: None,
            sort_order: 0,
            is_collapsed: false,
            is_scratch: None,
            root_missing: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        })
        .await
        .expect("create ws");
    let session = SessionSummary {
        session_id: "ses_1".to_owned(),
        workspace_id: "ws_1".to_owned(),
        driver_id: driver_id.to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: "Session".to_owned(),
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: "/repos/demo".to_owned(),
        },
        worktree_path: None,
        model_override: Some("old-model".to_owned()),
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
        created_at_ms: 100,
        updated_at_ms: 100,
    };
    storage
        .create_session(&session, &session.target, None, None)
        .await
        .expect("create session");
    storage
        .bind_external_session_id("ses_1", "native-123", 110)
        .await
        .expect("bind external");
    storage
        .update_session_harness_metadata("ses_1", Some("coder"), Some("lead"), None, None, 120)
        .await
        .expect("bind harness");
    storage
}

async fn append_turn_started(storage: &SqliteStorage, seq: u64) {
    let event = NormalizedAgentEvent::TurnStarted {
        turn_id: format!("t{seq}"),
    };
    let persisted = PersistedSessionEvent {
        seq_id: seq,
        session_id: "ses_1".to_owned(),
        turn_id: event.turn_id().map(str::to_owned),
        event: event.clone(),
        created_at_ms: 200 + seq,
    };
    let env = WsServerEnvelope {
        seq_id: seq,
        timestamp_ms: 200 + seq,
        event: DaemonEvent::AgentEvent {
            session_id: "ses_1".to_owned(),
            event,
        },
    };
    storage
        .append_session_event_with_replay(&persisted, &env)
        .await
        .expect("append event");
}

fn params(driver_id: Option<&str>) -> SessionUpdateParams {
    SessionUpdateParams {
        session_id: "ses_1".to_owned(),
        title: None,
        update_project: false,
        project_id: None,
        update_model: false,
        model_override: None,
        update_reasoning_effort: false,
        reasoning_effort: None,
        update_permission_mode: None,
        permission_mode: None,
        clear_worktree_path: None,
        driver_id: driver_id.map(str::to_owned),
    }
}

#[tokio::test]
async fn switching_driver_clears_native_state_and_sets_handover_boundary() {
    let storage = setup("nexum-harness").await;
    append_turn_started(&storage, 3).await;
    append_turn_started(&storage, 7).await;

    let mut update = params(Some("  acp:agy  "));
    update.update_model = true;
    update.model_override = Some("new-model".to_owned());
    let updated = storage
        .update_session(&update, 500)
        .await
        .expect("update")
        .expect("exists");

    assert_eq!(updated.driver_id, "acp:agy");
    assert_eq!(updated.model_override.as_deref(), Some("new-model"));
    assert_eq!(updated.external_session_id, None);
    assert_eq!(updated.harness_name, None);
    assert_eq!(updated.harness_role, None);
    assert_eq!(
        storage
            .get_session_self_handover_upto_seq("ses_1")
            .await
            .expect("handover seq"),
        Some(7)
    );
}

#[tokio::test]
async fn switching_driver_without_events_leaves_handover_unset() {
    let storage = setup("claude-cli").await;

    let updated = storage
        .update_session(&params(Some("nexum-harness")), 500)
        .await
        .expect("update")
        .expect("exists");

    assert_eq!(updated.driver_id, "nexum-harness");
    assert_eq!(updated.external_session_id, None);
    // 内蔵ハーネスへの切替ではハーネス情報を保持する。
    assert_eq!(updated.harness_name.as_deref(), Some("coder"));
    assert_eq!(updated.harness_role.as_deref(), Some("lead"));
    assert_eq!(
        storage
            .get_session_self_handover_upto_seq("ses_1")
            .await
            .expect("handover seq"),
        None
    );
}

#[tokio::test]
async fn same_or_omitted_driver_preserves_native_state() {
    let storage = setup("claude-cli").await;
    append_turn_started(&storage, 4).await;

    for driver in [Some(" claude-cli "), None] {
        let updated = storage
            .update_session(&params(driver), 500)
            .await
            .expect("update")
            .expect("exists");
        assert_eq!(updated.driver_id, "claude-cli");
        assert_eq!(updated.external_session_id.as_deref(), Some("native-123"));
        assert_eq!(updated.harness_name.as_deref(), Some("coder"));
        assert_eq!(
            storage
                .get_session_self_handover_upto_seq("ses_1")
                .await
                .expect("handover seq"),
            None
        );
    }
}

#[tokio::test]
async fn switching_driver_rolls_back_on_invalid_fields() {
    let storage = setup("claude-cli").await;
    append_turn_started(&storage, 2).await;

    let mut bad_title = params(Some("acp:agy"));
    bad_title.title = Some("   ".to_owned());
    assert!(matches!(
        storage.update_session(&bad_title, 500).await,
        Err(StorageError::InvalidData(_))
    ));

    let mut bad_project = params(Some("acp:agy"));
    bad_project.update_project = true;
    bad_project.project_id = Some("prj_missing".to_owned());
    assert!(matches!(
        storage.update_session(&bad_project, 500).await,
        Err(StorageError::NotFound(_))
    ));

    let too_long = "x".repeat(129);
    for driver in [
        "system",
        "import:codex",
        "",
        "   ",
        "acp:\u{7}",
        too_long.as_str(),
    ] {
        assert!(
            matches!(
                storage.update_session(&params(Some(driver)), 500).await,
                Err(StorageError::InvalidData(_))
            ),
            "driver_id {driver:?} must be rejected"
        );
    }

    let unchanged = storage
        .get_session("ses_1")
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.driver_id, "claude-cli");
    assert_eq!(unchanged.external_session_id.as_deref(), Some("native-123"));
    assert_eq!(unchanged.harness_name.as_deref(), Some("coder"));
    assert_eq!(unchanged.updated_at_ms, 120);
    assert_eq!(
        storage
            .get_session_self_handover_upto_seq("ses_1")
            .await
            .expect("handover seq"),
        None
    );
}

#[tokio::test]
async fn system_session_cannot_switch_driver() {
    let storage = setup("system").await;
    assert!(matches!(
        storage
            .update_session(&params(Some("claude-cli")), 500)
            .await,
        Err(StorageError::InvalidData(_))
    ));
}

#[tokio::test]
async fn imported_archive_session_cannot_switch_driver() {
    let storage = setup("import:codex").await;
    assert!(matches!(
        storage
            .update_session(&params(Some("claude-cli")), 500)
            .await,
        Err(StorageError::InvalidData(_))
    ));
    let unchanged = storage
        .get_session("ses_1")
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.driver_id, "import:codex");
}
