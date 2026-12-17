//! `0006_worker_detach_recovery.sql` とワーカー再送カーソル・選択的リカバリの統合テスト。

use std::collections::HashSet;

use nexum_contracts::{
    AttentionItem, AttentionKind, AttentionStatus, DaemonEvent, ExecutionTarget,
    NormalizedAgentEvent, PersistedSessionEvent, SessionStatus, SessionSummary, WorkspaceRecord,
    WsServerEnvelope,
};
use nexum_storage::{SqliteStorage, StorageError};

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

fn make_session(workspace_id: &str, session_id: &str) -> SessionSummary {
    SessionSummary {
        session_id: session_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        driver_id: "mock".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: format!("Session {session_id}"),
        status: SessionStatus::Running,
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

fn make_attention(
    attention_id: &str,
    workspace_id: &str,
    session_id: &str,
    kind: AttentionKind,
) -> AttentionItem {
    AttentionItem {
        attention_id: attention_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        session_id: session_id.to_owned(),
        turn_id: Some("turn_1".to_owned()),
        kind,
        status: AttentionStatus::Pending,
        title: format!("Attention {attention_id}"),
        description: Some("承認待ち".to_owned()),
        payload_json: Some("{}".to_owned()),
        options: vec![],
        blocked_downstream_count: 0,
        resolution_summary: None,
        created_at_ms: 1_000,
        resolved_at_ms: None,
    }
}

fn make_text_delta_event(
    seq_id: u64,
    session_id: &str,
    turn_id: &str,
    text: &str,
    created_at_ms: u64,
) -> (PersistedSessionEvent, WsServerEnvelope) {
    let event = NormalizedAgentEvent::TextDelta {
        turn_id: turn_id.to_owned(),
        delta: text.to_owned(),
    };
    let persisted = PersistedSessionEvent {
        seq_id,
        session_id: session_id.to_owned(),
        turn_id: Some(turn_id.to_owned()),
        event: event.clone(),
        created_at_ms,
    };
    let envelope = WsServerEnvelope {
        seq_id,
        timestamp_ms: created_at_ms,
        event: DaemonEvent::AgentEvent {
            session_id: session_id.to_owned(),
            event,
        },
    };
    (persisted, envelope)
}

#[tokio::test]
async fn ワーカーカーソル更新とイベント原子永続化および重複リプレイ冪等スキップが成立する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    let session = make_session("ws_1", "ses_1");
    storage
        .create_session(&session, &session.target, None, None)
        .await
        .expect("create session");

    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("initial cursor"),
        Some((None, 0, None))
    );

    assert!(
        storage
            .bind_session_worker("ses_1", Some("wrk_1"), 1_100)
            .await
            .expect("bind worker")
    );
    assert!(
        storage
            .set_session_active_turn("ses_1", Some("turn_1"), 1_150)
            .await
            .expect("set active turn")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("bound cursor"),
        Some((Some("wrk_1".to_owned()), 0, Some("turn_1".to_owned())))
    );

    // worker_seq = 1, 2 を原子永続化
    let (ev1, env1) = make_text_delta_event(1, "ses_1", "turn_1", "Hello, ", 1_200);
    let inserted1 = storage
        .append_worker_session_event_with_replay("wrk_1", 1, &ev1, &env1)
        .await
        .expect("append seq 1");
    assert!(inserted1);

    let (ev2, env2) = make_text_delta_event(2, "ses_1", "turn_1", "world!", 1_300);
    let inserted2 = storage
        .append_worker_session_event_with_replay("wrk_1", 2, &ev2, &env2)
        .await
        .expect("append seq 2");
    assert!(inserted2);

    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor after seq 2"),
        Some((Some("wrk_1".to_owned()), 2, Some("turn_1".to_owned())))
    );

    // worker_seq <= last_acked_worker_seq の重複リプレイは冪等スキップ (Ok(false))
    let (dup_ev, dup_env) = make_text_delta_event(3, "ses_1", "turn_1", "dup", 1_350);
    let inserted_dup = storage
        .append_worker_session_event_with_replay("wrk_1", 2, &dup_ev, &dup_env)
        .await
        .expect("duplicate replay should be idempotent");
    assert!(!inserted_dup);

    // 別ワーカー ID からの書き込みは Conflict
    let err = storage
        .append_worker_session_event_with_replay("wrk_other", 3, &dup_ev, &dup_env)
        .await
        .expect_err("stale worker must be rejected");
    assert!(matches!(err, StorageError::Conflict(_)));

    // list_session_text_deltas_for_turn は重複なしの昇順チャンクのみ返す
    let deltas = storage
        .list_session_text_deltas_for_turn("ses_1", "turn_1")
        .await
        .expect("list text deltas");
    assert_eq!(deltas, vec!["Hello, ".to_owned(), "world!".to_owned()]);

    // 新ワーカーをバインドすると last_acked_worker_seq は 0 へリセットされる
    assert!(
        storage
            .bind_session_worker("ses_1", Some("wrk_2"), 1_500)
            .await
            .expect("rebind worker")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor after rebind"),
        Some((Some("wrk_2".to_owned()), 0, Some("turn_1".to_owned())))
    );

    // バインド解除
    assert!(
        storage
            .bind_session_worker("ses_1", None, 1_600)
            .await
            .expect("unbind worker")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor after unbind"),
        Some((None, 0, Some("turn_1".to_owned())))
    );
}

#[tokio::test]
async fn 選択的起動リカバリが再アタッチ済みセッションと保護ゲート注意項目を除外する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    for sid in ["ses_attached", "ses_orphan"] {
        let s = make_session("ws_1", sid);
        storage
            .create_session(&s, &s.target, None, None)
            .await
            .expect("create session");
    }

    storage
        .create_attention_item(&make_attention(
            "att_attached",
            "ws_1",
            "ses_attached",
            AttentionKind::ToolApproval,
        ))
        .await
        .expect("create att_attached");
    storage
        .create_attention_item(&make_attention(
            "att_gate_protected",
            "ws_1",
            "ses_orphan",
            AttentionKind::StageOrBudgetGate,
        ))
        .await
        .expect("create att_gate_protected");
    storage
        .create_attention_item(&make_attention(
            "att_orphan_secret",
            "ws_1",
            "ses_orphan",
            AttentionKind::SecretInput,
        ))
        .await
        .expect("create att_orphan_secret");

    let exclude_sessions: HashSet<String> = ["ses_attached".to_owned()].into_iter().collect();
    let exclude_attentions: HashSet<String> =
        ["att_gate_protected".to_owned()].into_iter().collect();

    let recovered_sessions = storage
        .recover_unattached_running_sessions_on_startup(2_000, &exclude_sessions)
        .await
        .expect("selective session recovery");
    assert_eq!(recovered_sessions.len(), 1);
    assert_eq!(recovered_sessions[0].session_id, "ses_orphan");
    assert_eq!(recovered_sessions[0].status, SessionStatus::Idle);

    // 再アタッチ済みセッションは Running のまま維持される
    let attached = storage
        .get_session("ses_attached")
        .await
        .expect("get attached")
        .expect("exists");
    assert_eq!(attached.status, SessionStatus::Running);

    let expired_attentions = storage
        .recover_unattached_pending_attentions_on_startup(
            2_000,
            &exclude_sessions,
            &exclude_attentions,
        )
        .await
        .expect("selective attention recovery");
    assert_eq!(expired_attentions.len(), 1);
    assert_eq!(expired_attentions[0].attention_id, "att_orphan_secret");
    assert_eq!(expired_attentions[0].status, AttentionStatus::Expired);
    assert_eq!(
        expired_attentions[0].resolution_summary.as_deref(),
        Some("[redacted]")
    );

    // 除外された 2 件は Pending のまま維持される
    for aid in ["att_attached", "att_gate_protected"] {
        let item = storage
            .get_attention_item(aid)
            .await
            .expect("get attention")
            .expect("exists");
        assert_eq!(item.status, AttentionStatus::Pending);
    }
}

#[tokio::test]
async fn 未バインドや解除後のワーカー追記とworker_seq0は拒否されdb無変化を維持する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    let session = make_session("ws_1", "ses_1");
    storage
        .create_session(&session, &session.target, None, None)
        .await
        .expect("create session");

    // 1. 未バインド（active_worker_id = None）のセッションへの追記は Conflict で拒否され DB 無変化
    let (ev_unbound, env_unbound) = make_text_delta_event(1, "ses_1", "turn_1", "unbound", 1_100);
    let err_unbound = storage
        .append_worker_session_event_with_replay("wrk_1", 1, &ev_unbound, &env_unbound)
        .await
        .expect_err("unbound session must reject worker event");
    assert!(matches!(err_unbound, StorageError::Conflict(_)));
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor unchanged after unbound reject"),
        Some((None, 0, None))
    );
    assert!(
        storage
            .list_session_text_deltas_for_turn("ses_1", "turn_1")
            .await
            .expect("no deltas after unbound reject")
            .is_empty()
    );
    assert!(
        storage
            .list_ws_replay_envelopes_range(0, 100)
            .await
            .expect("no replay log after unbound reject")
            .is_empty()
    );

    // 2. バインド後でも worker_seq == 0 は InvalidData で拒否される
    assert!(
        storage
            .bind_session_worker("ses_1", Some("wrk_1"), 1_200)
            .await
            .expect("bind wrk_1")
    );
    let (ev_zero, env_zero) = make_text_delta_event(1, "ses_1", "turn_1", "zero", 1_250);
    let err_zero = storage
        .append_worker_session_event_with_replay("wrk_1", 0, &ev_zero, &env_zero)
        .await
        .expect_err("worker_seq == 0 must be rejected");
    assert!(matches!(err_zero, StorageError::InvalidData(_)));

    // 正常に 1 件追記して last_acked_worker_seq = 1 に進める
    let (ev_ok, env_ok) = make_text_delta_event(1, "ses_1", "turn_1", "ok", 1_300);
    assert!(
        storage
            .append_worker_session_event_with_replay("wrk_1", 1, &ev_ok, &env_ok)
            .await
            .expect("append seq 1")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor at seq 1"),
        Some((Some("wrk_1".to_owned()), 1, None))
    );

    // 3. bind_session_worker(..., None, ...) で解除すると active_worker_id = None かつ last_acked_worker_seq = 0 にリセットされる
    assert!(
        storage
            .bind_session_worker("ses_1", None, 1_400)
            .await
            .expect("unbind worker")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor reset after unbind"),
        Some((None, 0, None))
    );

    // 4. 解除後の追記は Conflict で拒否され、イベント・再送ログ・カーソルが無変化であること
    let (ev_after_unbind, env_after_unbind) =
        make_text_delta_event(2, "ses_1", "turn_1", "after-unbind", 1_500);
    let err_after_unbind = storage
        .append_worker_session_event_with_replay("wrk_1", 2, &ev_after_unbind, &env_after_unbind)
        .await
        .expect_err("unbound session after release must reject worker event");
    assert!(matches!(err_after_unbind, StorageError::Conflict(_)));
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_1")
            .await
            .expect("cursor unchanged after unbind reject"),
        Some((None, 0, None))
    );
    assert_eq!(
        storage
            .list_session_text_deltas_for_turn("ses_1", "turn_1")
            .await
            .expect("only initial delta exists"),
        vec!["ok".to_owned()]
    );
    assert_eq!(
        storage
            .list_ws_replay_envelopes_range(0, 100)
            .await
            .expect("only initial replay envelope exists")
            .len(),
        1
    );
}

#[tokio::test]
async fn 選択的起動リカバリの空集合除外で全孤児が回復しlast_acked_worker_seqが0へリセットされる() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    let session = make_session("ws_1", "ses_orphan");
    storage
        .create_session(&session, &session.target, None, None)
        .await
        .expect("create session");
    storage
        .bind_session_worker("ses_orphan", Some("wrk_1"), 1_100)
        .await
        .expect("bind worker");
    storage
        .set_session_active_turn("ses_orphan", Some("turn_1"), 1_150)
        .await
        .expect("set active turn");
    let (ev1, env1) = make_text_delta_event(1, "ses_orphan", "turn_1", "chunk", 1_200);
    assert!(
        storage
            .append_worker_session_event_with_replay("wrk_1", 1, &ev1, &env1)
            .await
            .expect("append seq 1")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_orphan")
            .await
            .expect("cursor before recovery"),
        Some((Some("wrk_1".to_owned()), 1, Some("turn_1".to_owned())))
    );

    storage
        .create_attention_item(&make_attention(
            "att_orphan",
            "ws_1",
            "ses_orphan",
            AttentionKind::ToolApproval,
        ))
        .await
        .expect("create pending attention");

    let empty = HashSet::new();
    let recovered_sessions = storage
        .recover_unattached_running_sessions_on_startup(2_000, &empty)
        .await
        .expect("recover with empty exclusion");
    assert_eq!(recovered_sessions.len(), 1);
    assert_eq!(recovered_sessions[0].session_id, "ses_orphan");
    assert_eq!(recovered_sessions[0].status, SessionStatus::Idle);

    // active_worker_id / last_acked_worker_seq / active_turn_id がすべてリセットされる
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_orphan")
            .await
            .expect("cursor after recovery"),
        Some((None, 0, None))
    );

    // 孤児リカバリ後の旧ワーカーからの遅延イベントは Conflict で拒否される
    let (ev_late, env_late) = make_text_delta_event(2, "ses_orphan", "turn_1", "late", 2_100);
    let err_late = storage
        .append_worker_session_event_with_replay("wrk_1", 2, &ev_late, &env_late)
        .await
        .expect_err("stale worker after recovery must be rejected");
    assert!(matches!(err_late, StorageError::Conflict(_)));

    let expired_attentions = storage
        .recover_unattached_pending_attentions_on_startup(2_000, &empty, &empty)
        .await
        .expect("recover attentions with empty exclusions");
    assert_eq!(expired_attentions.len(), 1);
    assert_eq!(expired_attentions[0].attention_id, "att_orphan");
    assert_eq!(expired_attentions[0].status, AttentionStatus::Expired);
}
