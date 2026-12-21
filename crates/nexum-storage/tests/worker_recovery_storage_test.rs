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

#[tokio::test]
async fn finalize_turn_atomicとfinalize_worker_turn_atomicが原子永続化と条件付きクリアを保証する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    let session = make_session("ws_1", "ses_atomic");
    storage
        .create_session(&session, &session.target, None, None)
        .await
        .expect("create session");
    storage
        .update_session_status("ses_atomic", SessionStatus::Running, None, 1_100)
        .await
        .expect("set running");
    storage
        .set_session_active_turn("ses_atomic", Some("turn_2"), 1_100)
        .await
        .expect("set active_turn_id = turn_2");
    storage
        .bind_session_worker("ses_atomic", Some("wrk_1"), 1_100)
        .await
        .expect("bind wrk_1");

    // 1. 旧ターン (turn_1) の遅延到着: clear_active_turn_if_matches = None, status_update = None
    //    -> TurnFinished と last_acked_worker_seq のみ更新され、active_turn_id=turn_2 と Running は保持される。
    let stale_ev = PersistedSessionEvent {
        seq_id: 1,
        session_id: "ses_atomic".to_owned(),
        turn_id: Some("turn_1".to_owned()),
        event: NormalizedAgentEvent::TurnFinished {
            turn_id: "turn_1".to_owned(),
            stop_reason: nexum_contracts::TurnStopReason::Completed,
        },
        created_at_ms: 1_200,
    };
    let stale_env = WsServerEnvelope {
        seq_id: 1,
        timestamp_ms: 1_200,
        event: DaemonEvent::AgentEvent {
            session_id: "ses_atomic".to_owned(),
            event: stale_ev.event.clone(),
        },
    };
    let stale_out = storage
        .finalize_worker_turn_atomic(
            "wrk_1",
            1,
            &stale_ev,
            &stale_env,
            None,
            None,
            Some("stale assistant content"),
            false,
            1_200,
        )
        .await
        .expect("stale worker finalize");
    assert!(stale_out.inserted);
    assert!(stale_out.updated_summary.is_none());
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_atomic")
            .await
            .expect("cursor after stale"),
        Some((Some("wrk_1".to_owned()), 1, Some("turn_2".to_owned())))
    );
    assert_eq!(
        storage
            .get_session("ses_atomic")
            .await
            .expect("get session")
            .expect("exists")
            .status,
        SessionStatus::Running
    );

    // 2. 重複 worker_seq (1 <= 1) は inserted=false でスキップされ assistant メッセージも重複しない
    let dup_out = storage
        .finalize_worker_turn_atomic(
            "wrk_1",
            1,
            &stale_ev,
            &stale_env,
            None,
            None,
            Some("stale assistant content"),
            false,
            1_250,
        )
        .await
        .expect("duplicate worker finalize");
    assert!(!dup_out.inserted);

    // 3. ワーカー不一致時は Conflict で完全ロールバックされ、イベントも状態も assistant メッセージも残らない
    let wrong_ev = PersistedSessionEvent {
        seq_id: 2,
        session_id: "ses_atomic".to_owned(),
        turn_id: Some("turn_2".to_owned()),
        event: NormalizedAgentEvent::TurnFinished {
            turn_id: "turn_2".to_owned(),
            stop_reason: nexum_contracts::TurnStopReason::Completed,
        },
        created_at_ms: 1_300,
    };
    let wrong_env = WsServerEnvelope {
        seq_id: 2,
        timestamp_ms: 1_300,
        event: DaemonEvent::AgentEvent {
            session_id: "ses_atomic".to_owned(),
            event: wrong_ev.event.clone(),
        },
    };
    let wrong_err = storage
        .finalize_worker_turn_atomic(
            "wrk_other",
            2,
            &wrong_ev,
            &wrong_env,
            Some("turn_2"),
            Some((SessionStatus::Idle, None)),
            Some("ATOMIC_TURN2_ASSISTANT_TOKEN"),
            true,
            1_300,
        )
        .await
        .expect_err("wrong worker must conflict");
    assert!(matches!(wrong_err, StorageError::Conflict(_)));
    assert!(
        !storage
            .has_assistant_message_for_turn("ses_atomic", "turn_2")
            .await
            .expect("rollback must not leave assistant message")
    );
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_atomic")
            .await
            .expect("cursor unchanged after conflict"),
        Some((Some("wrk_1".to_owned()), 1, Some("turn_2".to_owned())))
    );

    // 4. 正規ワーカーで現在ターン (turn_2) を原子完了 -> active_turn_id=NULL, status=Idle, last_acked=2, FTS 保存
    let ok_out = storage
        .finalize_worker_turn_atomic(
            "wrk_1",
            2,
            &wrong_ev,
            &wrong_env,
            Some("turn_2"),
            Some((SessionStatus::Idle, None)),
            Some("ATOMIC_TURN2_ASSISTANT_TOKEN"),
            true,
            1_400,
        )
        .await
        .expect("normal worker finalize");
    assert!(ok_out.inserted);
    let summary = ok_out.updated_summary.expect("summary returned");
    assert_eq!(summary.status, SessionStatus::Idle);
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_atomic")
            .await
            .expect("cursor cleared"),
        Some((Some("wrk_1".to_owned()), 2, None))
    );
    let hits = storage
        .search_messages(Some("ws_1"), "ATOMIC_TURN2_ASSISTANT_TOKEN", 10)
        .await
        .expect("fts search turn_2");
    assert_eq!(
        hits.len(),
        1,
        "assistant message must be persisted once without duplicates"
    );

    // 5. インプロセス finalize_turn_atomic: active_turn_id 不一致ならクリアしない & 同一 turn_id の冪等性
    storage
        .set_session_active_turn("ses_atomic", Some("turn_4"), 1_500)
        .await
        .expect("set active_turn_id = turn_4");
    let inproc_ev = PersistedSessionEvent {
        seq_id: 3,
        session_id: "ses_atomic".to_owned(),
        turn_id: Some("turn_3".to_owned()),
        event: NormalizedAgentEvent::TurnFinished {
            turn_id: "turn_3".to_owned(),
            stop_reason: nexum_contracts::TurnStopReason::Completed,
        },
        created_at_ms: 1_550,
    };
    let inproc_env = WsServerEnvelope {
        seq_id: 3,
        timestamp_ms: 1_550,
        event: DaemonEvent::AgentEvent {
            session_id: "ses_atomic".to_owned(),
            event: inproc_ev.event.clone(),
        },
    };
    let _ = storage
        .finalize_turn_atomic(
            &inproc_ev,
            &inproc_env,
            Some("turn_3"),
            None,
            Some("INPROC_TURN3_UNIQUE"),
            false,
            1_550,
        )
        .await
        .expect("inproc finalize with mismatched clear target");
    // 同じ turn_id (turn_3) で再挿入を試みても assistant メッセージが重複しない
    let inproc_ev2 = PersistedSessionEvent {
        seq_id: 4,
        ..inproc_ev.clone()
    };
    let inproc_env2 = WsServerEnvelope {
        seq_id: 4,
        ..inproc_env.clone()
    };
    let _ = storage
        .finalize_turn_atomic(
            &inproc_ev2,
            &inproc_env2,
            None,
            None,
            Some("INPROC_TURN3_UNIQUE"),
            false,
            1_560,
        )
        .await
        .expect("idempotent assistant message insert");
    let hits3 = storage
        .search_messages(Some("ws_1"), "INPROC_TURN3_UNIQUE", 10)
        .await
        .expect("fts search turn_3");
    assert_eq!(hits3.len(), 1);
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_atomic")
            .await
            .expect("turn_4 must remain active")
            .and_then(|(_, _, tid)| tid),
        Some("turn_4".to_owned())
    );
}

#[tokio::test]
async fn expire_pending_attentions_with_policy_and_turnは旧ターン分のみ失効し進行中ターン分を保持する()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    let session = make_session("ws_1", "ses_att");
    storage
        .create_session(&session, &session.target, None, None)
        .await
        .expect("create session");

    let mut att_old = make_attention("att_old", "ws_1", "ses_att", AttentionKind::ToolApproval);
    att_old.turn_id = Some("turn_old".to_owned());
    let mut att_cur = make_attention("att_cur", "ws_1", "ses_att", AttentionKind::ToolApproval);
    att_cur.turn_id = Some("turn_cur".to_owned());
    let mut att_unscoped = make_attention(
        "att_unscoped",
        "ws_1",
        "ses_att",
        AttentionKind::ToolApproval,
    );
    att_unscoped.turn_id = None;

    for item in [&att_old, &att_cur, &att_unscoped] {
        storage
            .create_attention_item(item)
            .await
            .expect("create attention");
    }

    // 旧ターン遅延終了（include_unscoped_turn = false）: turn_old のみ失効し、turn_cur と NULL は保持
    let expired = storage
        .expire_pending_attentions_with_policy_and_turn(
            "ses_att",
            2_000,
            "stale turn finished",
            false,
            false,
            Some("turn_old"),
            false,
        )
        .await
        .expect("expire stale turn attentions");
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].attention_id, "att_old");

    assert_eq!(
        storage
            .get_attention_item("att_cur")
            .await
            .expect("get att_cur")
            .expect("exists")
            .status,
        AttentionStatus::Pending
    );
    assert_eq!(
        storage
            .get_attention_item("att_unscoped")
            .await
            .expect("get att_unscoped")
            .expect("exists")
            .status,
        AttentionStatus::Pending
    );
}

#[tokio::test]
async fn 起動フェーズ2の未終了ターン検出とturn_finished_error原子補完が連続seq_idで動作する() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = SqliteStorage::open(&dir.path().join("state.db"))
        .await
        .expect("open storage");

    storage
        .create_workspace(&make_workspace("ws_1"))
        .await
        .expect("create workspace");
    for sid in ["ses_unfinished", "ses_plain_running"] {
        let mut s = make_session("ws_1", sid);
        s.status = SessionStatus::Running;
        storage
            .create_session(&s, &s.target, None, None)
            .await
            .expect("create session");
    }
    storage
        .set_session_active_turn("ses_unfinished", Some("turn_open"), 1_100)
        .await
        .expect("set active_turn_id");

    let candidates = storage
        .list_unattached_sessions_for_startup_recovery(&HashSet::new())
        .await
        .expect("list recovery candidates");
    assert_eq!(candidates.len(), 2);
    let unfinished = candidates
        .iter()
        .find(|c| c.session_id == "ses_unfinished")
        .expect("ses_unfinished present");
    assert_eq!(unfinished.unfinished_turn_id.as_deref(), Some("turn_open"));
    let plain = candidates
        .iter()
        .find(|c| c.session_id == "ses_plain_running")
        .expect("ses_plain_running present");
    assert!(plain.unfinished_turn_id.is_none());

    let (turn_env, updated_env) = storage
        .recover_unfinished_turn_on_startup_atomic("ses_unfinished", "turn_open", 10, 11, 2_000)
        .await
        .expect("recover unfinished turn atomic");
    assert_eq!(turn_env.seq_id, 10);
    assert_eq!(updated_env.seq_id, 11);
    assert!(matches!(
        turn_env.event,
        DaemonEvent::AgentEvent {
            event: NormalizedAgentEvent::TurnFinished {
                ref turn_id,
                stop_reason: nexum_contracts::TurnStopReason::Error,
            },
            ..
        } if turn_id == "turn_open"
    ));
    assert!(matches!(
        updated_env.event,
        DaemonEvent::SessionUpdated { ref session } if session.status == SessionStatus::Error
    ));

    let ses_after = storage
        .get_session("ses_unfinished")
        .await
        .expect("get ses_unfinished")
        .expect("exists");
    assert_eq!(ses_after.status, SessionStatus::Error);
    assert_eq!(
        storage
            .get_session_worker_cursor("ses_unfinished")
            .await
            .expect("cursor cleared"),
        Some((None, 0, None))
    );
}
