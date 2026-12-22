//! `nexum-storage` 統合テスト。

use std::fs;
use std::path::PathBuf;

use nexum_contracts::{
    DaemonEvent, ExecutionTarget, LeaseToken, NormalizedAgentEvent, PersistedSessionEvent,
    SessionStatus, SessionSummary, TurnStopReason, WorkspaceRecord, WsServerEnvelope,
};
use nexum_core::id::new_id;
use nexum_storage::{SqliteStorage, StorageError};

struct TempDbDir {
    path: PathBuf,
}

impl TempDbDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nexum-storage-test-{label}-{}", new_id("d")));
        Self { path }
    }

    fn db_path(&self) -> PathBuf {
        self.path.join("nested").join("nexum.db")
    }
}

impl Drop for TempDbDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sample_workspace(id: &str, root_path: &str, ts: u64) -> WorkspaceRecord {
    WorkspaceRecord {
        workspace_id: id.to_owned(),
        name: format!("WS-{id}"),
        root_path: root_path.to_owned(),
        is_git_repo: true,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        is_scratch: Some(false),
        root_missing: None,
        created_at_ms: ts,
        updated_at_ms: ts,
    }
}

fn sample_session(
    id: &str,
    workspace_id: &str,
    status: SessionStatus,
    target: ExecutionTarget,
    ts: u64,
) -> SessionSummary {
    SessionSummary {
        session_id: id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        driver_id: "mock".to_owned(),
        external_session_id: None,
        parent_session_id: None,
        title: format!("Session-{id}"),
        status,
        target,
        worktree_path: None,
        model_override: None,
        reasoning_effort: None,
        permission_mode: Some(nexum_contracts::PermissionMode::ApprovalRequired),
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
        created_at_ms: ts,
        updated_at_ms: ts,
    }
}

fn sample_envelope(
    seq_id: u64,
    ts: u64,
    session_id: &str,
    event: NormalizedAgentEvent,
) -> WsServerEnvelope {
    WsServerEnvelope {
        seq_id,
        timestamp_ms: ts,
        event: DaemonEvent::AgentEvent {
            session_id: session_id.to_owned(),
            event,
        },
    }
}

#[tokio::test]
async fn 実ファイルdbでwalと外部キー制約が有効化され親ディレクトリが自動作成される() {
    let temp = TempDbDir::new("wal");
    let db_path = temp.db_path();
    assert!(!db_path.parent().expect("parent").exists());

    let storage = SqliteStorage::open(&db_path).await.expect("open file db");
    assert!(db_path.exists());

    let mode = storage.journal_mode().await.expect("query journal_mode");
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    assert!(
        storage
            .foreign_keys_enabled()
            .await
            .expect("query foreign_keys")
    );

    storage.close().await;
}

#[tokio::test]
async fn workspaceとsessionのcrudおよび重複conflictと起動時リカバリが正しく動作する() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");

    // Workspace CRUD
    let ws1 = sample_workspace("ws_1", "/repos/alpha", 1000);
    storage.create_workspace(&ws1).await.expect("create ws_1");

    let fetched = storage
        .get_workspace("ws_1")
        .await
        .expect("get ws_1")
        .expect("ws_1 should exist");
    assert_eq!(fetched, ws1);

    let by_root = storage
        .get_workspace_by_root_path("/repos/alpha")
        .await
        .expect("get by root")
        .expect("should find ws_1");
    assert_eq!(by_root.workspace_id, "ws_1");

    // root_path 重複は Conflict
    let dup = sample_workspace("ws_dup", "/repos/alpha", 1001);
    let err = storage
        .create_workspace(&dup)
        .await
        .expect_err("duplicate root_path must conflict");
    assert!(matches!(err, StorageError::Conflict(_)));

    // レイアウト更新
    let updated = storage
        .update_workspace_layout("ws_1", r#"{"panels":["chat"]}"#, 1200)
        .await
        .expect("update layout");
    assert!(updated);
    let reloaded = storage
        .get_workspace("ws_1")
        .await
        .expect("reload ws_1")
        .expect("exists");
    assert_eq!(
        reloaded.dock_layout_json.as_deref(),
        Some(r#"{"panels":["chat"]}"#)
    );
    assert_eq!(reloaded.updated_at_ms, 1200);

    // 存在しないワークスペースの更新・削除は false
    assert!(
        !storage
            .update_workspace_layout("ws_missing", "{}", 1201)
            .await
            .expect("update missing")
    );
    assert!(
        !storage
            .delete_workspace("ws_missing")
            .await
            .expect("delete missing")
    );

    // list_workspaces
    let ws2 = sample_workspace("ws_2", "/repos/beta", 1500);
    storage.create_workspace(&ws2).await.expect("create ws_2");
    let listed = storage.list_workspaces().await.expect("list workspaces");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].workspace_id, "ws_2");

    // Session CRUD
    let target_local = ExecutionTarget::Local {
        working_dir: "/repos/alpha".to_owned(),
    };
    let target_ssh = ExecutionTarget::SshLease {
        target_id: "host-a".to_owned(),
        os_user: "dev".to_owned(),
        working_dir: "/srv/alpha".to_owned(),
        lease: LeaseToken {
            lease_id: "lease_1".to_owned(),
            lease_epoch: 3,
        },
    };

    let s1 = sample_session(
        "ses_1",
        "ws_1",
        SessionStatus::Running,
        target_local.clone(),
        2000,
    );
    let s2 = sample_session(
        "ses_2",
        "ws_1",
        SessionStatus::Idle,
        target_ssh.clone(),
        2100,
    );
    storage
        .create_session(&s1, &target_local, None, Some("model-alpha"))
        .await
        .expect("create s1");
    storage
        .create_session(&s2, &target_ssh, Some("ses_1"), None)
        .await
        .expect("create s2");

    // get_session_target で target と model_override を復元できること
    let (sum, tgt, model_override) = storage
        .get_session_target("ses_1")
        .await
        .expect("get_session_target")
        .expect("s1 should exist");
    assert_eq!(sum.session_id, "ses_1");
    assert_eq!(tgt, target_local);
    assert_eq!(model_override.as_deref(), Some("model-alpha"));

    // bind_external_session_id
    assert!(
        storage
            .bind_external_session_id("ses_2", "ext-999", 2200)
            .await
            .expect("bind external")
    );
    let s2_reloaded = storage
        .get_session("ses_2")
        .await
        .expect("get s2")
        .expect("exists");
    assert_eq!(s2_reloaded.external_session_id.as_deref(), Some("ext-999"));
    assert_eq!(s2_reloaded.parent_session_id.as_deref(), Some("ses_1"));
    assert_eq!(s2_reloaded.target, target_ssh);

    // 起動時リカバリ: running の ses_1 のみ idle へ戻される
    let recovered = storage
        .recover_running_sessions_on_startup(3000)
        .await
        .expect("recover running sessions");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].session_id, "ses_1");
    assert_eq!(recovered[0].status, SessionStatus::Idle);
    assert!(recovered[0].last_error.is_some());
    assert_eq!(recovered[0].updated_at_ms, 3000);

    // update_session_status
    assert!(
        storage
            .update_session_status("ses_2", SessionStatus::Stopped, None, 3100)
            .await
            .expect("update status")
    );
    let s2_stopped = storage
        .get_session("ses_2")
        .await
        .expect("get s2")
        .expect("exists");
    assert_eq!(s2_stopped.status, SessionStatus::Stopped);

    // list_sessions フィルタ
    let all_sessions = storage.list_sessions(None).await.expect("list all");
    assert_eq!(all_sessions.len(), 2);
    let ws2_sessions = storage
        .list_sessions(Some("ws_2"))
        .await
        .expect("list ws_2");
    assert!(ws2_sessions.is_empty());

    storage.close().await;
}

#[tokio::test]
async fn session_eventsとws_replay_logの原子的書き込みとレンジ取得およびページングが動作する() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");
    assert_eq!(storage.current_max_seq_id().await.expect("initial seq"), 0);

    let ws = sample_workspace("ws_1", "/repos/ev", 100);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: "/repos/ev".to_owned(),
    };
    let ses = sample_session("ses_1", "ws_1", SessionStatus::Idle, target.clone(), 100);
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    for seq in 1..=5u64 {
        let agent_event = if seq == 5 {
            NormalizedAgentEvent::TurnFinished {
                turn_id: "turn_1".to_owned(),
                stop_reason: TurnStopReason::Completed,
            }
        } else {
            NormalizedAgentEvent::TextDelta {
                turn_id: "turn_1".to_owned(),
                delta: format!("chunk-{seq}"),
            }
        };
        let persisted = PersistedSessionEvent {
            seq_id: seq,
            session_id: "ses_1".to_owned(),
            turn_id: Some("turn_1".to_owned()),
            event: agent_event.clone(),
            created_at_ms: 100 + seq,
        };
        let envelope = sample_envelope(seq, 100 + seq, "ses_1", agent_event);
        storage
            .append_session_event_with_replay(&persisted, &envelope)
            .await
            .expect("append event with replay");
    }

    // 独立した replay envelope も追加
    let hb = WsServerEnvelope {
        seq_id: 6,
        timestamp_ms: 106,
        event: DaemonEvent::Heartbeat { uptime_ms: 60 },
    };
    storage
        .append_ws_replay_envelope(None, &hb)
        .await
        .expect("append standalone replay");

    assert_eq!(storage.current_max_seq_id().await.expect("max seq"), 6);

    // レンジ取得 (1, 4] -> seq 2, 3, 4
    let range = storage
        .list_ws_replay_envelopes_range(1, 4)
        .await
        .expect("list range");
    let seqs: Vec<u64> = range.iter().map(|e| e.seq_id).collect();
    assert_eq!(seqs, vec![2, 3, 4]);

    // 逆レンジは空
    assert!(
        storage
            .list_ws_replay_envelopes_range(4, 2)
            .await
            .expect("empty range")
            .is_empty()
    );

    // after + limit
    let after = storage
        .list_ws_replay_envelopes_after(3, 2)
        .await
        .expect("list after");
    assert_eq!(
        after.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![4, 5]
    );

    // session_events のページングと has_more
    let (page1, has_more1) = storage
        .list_session_events("ses_1", None, 2)
        .await
        .expect("page 1");
    assert_eq!(
        page1.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(has_more1);

    let (page2, has_more2) = storage
        .list_session_events("ses_1", Some(2), 2)
        .await
        .expect("page 2");
    assert_eq!(
        page2.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert!(has_more2);

    let (page3, has_more3) = storage
        .list_session_events("ses_1", Some(4), 2)
        .await
        .expect("page 3");
    assert_eq!(page3.iter().map(|e| e.seq_id).collect::<Vec<_>>(), vec![5]);
    assert!(!has_more3);

    // 主キー重複時はトランザクションがロールバックされ欠損・不整合が起きないこと
    // seq_id = 6 は session_events には未登録だが ws_replay_log に存在するため、
    // session_events INSERT 成功後の ws_replay_log PK 衝突によるロールバックを検証する。
    let bad_event = PersistedSessionEvent {
        seq_id: 6,
        session_id: "ses_1".to_owned(),
        turn_id: Some("turn_1".to_owned()),
        event: NormalizedAgentEvent::TextDelta {
            turn_id: "turn_1".to_owned(),
            delta: "should rollback".to_owned(),
        },
        created_at_ms: 999,
    };
    let dup_envelope = WsServerEnvelope {
        seq_id: 6, // ws_replay_log に既に存在
        timestamp_ms: 999,
        event: DaemonEvent::Heartbeat { uptime_ms: 99 },
    };
    assert!(
        storage
            .append_session_event_with_replay(&bad_event, &dup_envelope)
            .await
            .is_err()
    );
    let (all_events, _) = storage
        .list_session_events("ses_1", None, 100)
        .await
        .expect("list all events");
    assert_eq!(all_events.len(), 5);

    // seq_id == 0 および不一致は InvalidData で拒否されること
    let zero_ev = PersistedSessionEvent {
        seq_id: 0,
        session_id: "ses_1".to_owned(),
        turn_id: None,
        event: NormalizedAgentEvent::TextDelta {
            turn_id: "t_zero".to_owned(),
            delta: "x".to_owned(),
        },
        created_at_ms: 1000,
    };
    let zero_env = WsServerEnvelope {
        seq_id: 0,
        timestamp_ms: 1000,
        event: DaemonEvent::Heartbeat { uptime_ms: 1 },
    };
    assert!(matches!(
        storage
            .append_session_event_with_replay(&zero_ev, &zero_env)
            .await,
        Err(StorageError::InvalidData(_))
    ));
    let mismatch_ev = PersistedSessionEvent {
        seq_id: 7,
        ..zero_ev
    };
    let mismatch_env = WsServerEnvelope {
        seq_id: 8,
        ..zero_env
    };
    assert!(matches!(
        storage
            .append_session_event_with_replay(&mismatch_ev, &mismatch_env)
            .await,
        Err(StorageError::InvalidData(_))
    ));

    // event.turn_id が None の場合、event.event.turn_id() で補完されること
    let auto_turn_event = NormalizedAgentEvent::TextDelta {
        turn_id: "turn_auto".to_owned(),
        delta: "auto".to_owned(),
    };
    storage
        .append_session_event_with_replay(
            &PersistedSessionEvent {
                seq_id: 7,
                session_id: "ses_1".to_owned(),
                turn_id: None,
                event: auto_turn_event.clone(),
                created_at_ms: 1007,
            },
            &sample_envelope(7, 1007, "ses_1", auto_turn_event),
        )
        .await
        .expect("append auto turn event");
    let (after_auto, _) = storage
        .list_session_events("ses_1", Some(6), 10)
        .await
        .expect("list auto turn event");
    assert_eq!(after_auto.len(), 1);
    assert_eq!(after_auto[0].turn_id.as_deref(), Some("turn_auto"));

    storage.close().await;
}

#[tokio::test]
async fn fts5全文検索が日本語長語と短語と英語と特殊記号クエリおよびワークスペース絞込に対応する() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");

    let ws1 = sample_workspace("ws_1", "/repos/one", 100);
    let ws2 = sample_workspace("ws_2", "/repos/two", 100);
    storage.create_workspace(&ws1).await.expect("ws1");
    storage.create_workspace(&ws2).await.expect("ws2");

    let t1 = ExecutionTarget::Local {
        working_dir: "/repos/one".to_owned(),
    };
    let t2 = ExecutionTarget::Local {
        working_dir: "/repos/two".to_owned(),
    };
    let s1 = sample_session("ses_1", "ws_1", SessionStatus::Idle, t1.clone(), 100);
    let s2 = sample_session("ses_2", "ws_2", SessionStatus::Idle, t2.clone(), 100);
    storage
        .create_session(&s1, &t1, None, None)
        .await
        .expect("s1");
    storage
        .create_session(&s2, &t2, None, None)
        .await
        .expect("s2");

    storage
        .insert_session_message(
            "ses_1",
            "t1",
            "assistant",
            "SQLite の永続化レイヤーと認証フローを実装しました。",
            1,
            1000,
        )
        .await
        .expect("m1");
    storage
        .insert_session_message(
            "ses_1",
            "t2",
            "user",
            "WebSocket ws reconnect check: 100%_done with \"quotes\" AND (a OR b) -c NEAR'test'*",
            2,
            1001,
        )
        .await
        .expect("m2");
    storage
        .insert_session_message(
            "ses_2",
            "t3",
            "assistant",
            "別ワークスペースの永続化レイヤーと認証メモ。",
            3,
            1002,
        )
        .await
        .expect("m3");

    // 空白のみは空結果
    assert!(
        storage
            .search_messages(None, "   ", 10)
            .await
            .expect("empty query")
            .is_empty()
    );

    // 日本語 3 文字以上（FTS5 trigram）
    let hits_ja_long = storage
        .search_messages(None, "永続化レイヤー", 10)
        .await
        .expect("ja long search");
    assert_eq!(hits_ja_long.len(), 2);
    assert_eq!(hits_ja_long[0].seq_id, 3);
    assert_eq!(hits_ja_long[1].seq_id, 1);

    // workspace_id 絞り込み
    let hits_ws1 = storage
        .search_messages(Some("ws_1"), "永続化レイヤー", 10)
        .await
        .expect("ws1 filter");
    assert_eq!(hits_ws1.len(), 1);
    assert_eq!(hits_ws1[0].session_id, "ses_1");
    assert_eq!(hits_ws1[0].workspace_id, "ws_1");

    // 日本語 2 文字（LIKE フォールバック）
    let hits_ja_short = storage
        .search_messages(Some("ws_1"), "認証", 10)
        .await
        .expect("ja short search");
    assert_eq!(hits_ja_short.len(), 1);
    assert_eq!(hits_ja_short[0].seq_id, 1);

    // 英語 2 文字（LIKE フォールバック）
    let hits_en_short = storage
        .search_messages(None, "ws", 10)
        .await
        .expect("en short search");
    assert_eq!(hits_en_short.len(), 1);
    assert_eq!(hits_en_short[0].seq_id, 2);

    // 英語部分一致（FTS5 trigram）
    let hits_en_part = storage
        .search_messages(None, "reconnect", 10)
        .await
        .expect("en partial search");
    assert_eq!(hits_en_part.len(), 1);
    assert_eq!(hits_en_part[0].seq_id, 2);

    // FTS5 特殊記号・LIKE ワイルドカード混じりクエリでもエラーにならないこと
    for tricky in [
        "\"quotes\"",
        "AND",
        "OR",
        "NOT",
        "(a OR b)",
        "-c",
        "NEAR",
        "'test'",
        "*",
        "%",
        "_",
        "100%_done",
        "\"unterminated",
    ] {
        let _ = storage
            .search_messages(None, tricky, 10)
            .await
            .unwrap_or_else(|e| panic!("query {tricky:?} failed: {e}"));
    }

    let pct_hits = storage
        .search_messages(None, "%_", 10)
        .await
        .expect("escaped wildcard search");
    assert_eq!(pct_hits.len(), 1);
    assert_eq!(pct_hits[0].seq_id, 2);

    storage.close().await;
}

#[tokio::test]
async fn workspace削除でカスケード削除されftsが孤児ゼロになりreplay水位は逆行しない() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");

    let ws = sample_workspace("ws_del", "/repos/del", 100);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: "/repos/del".to_owned(),
    };
    let ses = sample_session(
        "ses_del",
        "ws_del",
        SessionStatus::Idle,
        target.clone(),
        100,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    let ev = NormalizedAgentEvent::TextDelta {
        turn_id: "t1".to_owned(),
        delta: "hello".to_owned(),
    };
    storage
        .append_session_event_with_replay(
            &PersistedSessionEvent {
                seq_id: 42,
                session_id: "ses_del".to_owned(),
                turn_id: Some("t1".to_owned()),
                event: ev.clone(),
                created_at_ms: 200,
            },
            &sample_envelope(42, 200, "ses_del", ev),
        )
        .await
        .expect("append event");

    storage
        .insert_session_message(
            "ses_del",
            "t1",
            "assistant",
            "カスケード削除検証ユニーク文字列",
            42,
            200,
        )
        .await
        .expect("insert msg");

    // 削除前は検索ヒットあり・最高水位 42
    assert_eq!(
        storage
            .search_messages(None, "カスケード削除検証", 10)
            .await
            .expect("search before delete")
            .len(),
        1
    );
    assert_eq!(storage.current_max_seq_id().await.expect("seq before"), 42);

    // ワークスペース削除
    assert!(storage.delete_workspace("ws_del").await.expect("delete ws"));
    assert!(
        storage
            .get_session("ses_del")
            .await
            .expect("get session after delete")
            .is_none()
    );
    let (events, _) = storage
        .list_session_events("ses_del", None, 10)
        .await
        .expect("events after delete");
    assert!(events.is_empty());

    // FTS からも孤児ゼロで消えていること
    assert!(
        storage
            .search_messages(None, "カスケード削除検証", 10)
            .await
            .expect("search after delete")
            .is_empty()
    );

    // ws_replay_log の水位は逆行しないこと
    assert_eq!(storage.current_max_seq_id().await.expect("seq after"), 42);

    storage.close().await;
}

#[tokio::test]
async fn replayログのpruneでmax_rowsが0でも最新1件が残り水位が逆行しない() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");

    for seq in 1..=10u64 {
        let env = WsServerEnvelope {
            seq_id: seq,
            timestamp_ms: 1000 + seq,
            event: DaemonEvent::Heartbeat { uptime_ms: seq },
        };
        storage
            .append_ws_replay_envelope(None, &env)
            .await
            .expect("append replay");
    }

    assert_eq!(storage.current_max_seq_id().await.expect("seq before"), 10);

    // 最新 3 件だけ残す
    let deleted = storage
        .prune_ws_replay_log_keep_latest(3)
        .await
        .expect("prune keep 3");
    assert_eq!(deleted, 7);
    assert_eq!(storage.current_max_seq_id().await.expect("seq keep 3"), 10);
    let rem = storage
        .list_ws_replay_envelopes_after(0, 100)
        .await
        .expect("list remaining");
    assert_eq!(
        rem.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![8, 9, 10]
    );

    // max_rows = 0 でも必ず最新の 1 件（seq_id = 10）が残る
    let deleted_zero = storage
        .prune_ws_replay_log_keep_latest(0)
        .await
        .expect("prune keep 0");
    assert_eq!(deleted_zero, 2);
    assert_eq!(storage.current_max_seq_id().await.expect("seq keep 0"), 10);
    let last = storage
        .list_ws_replay_envelopes_after(0, 100)
        .await
        .expect("list last");
    assert_eq!(last.iter().map(|e| e.seq_id).collect::<Vec<_>>(), vec![10]);

    storage.close().await;
}

#[tokio::test]
async fn search_messagesはnulバイトや極長クエリやunicode小文字展開でパニックもエラーも起こさない() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");

    let ws = sample_workspace("ws_edge", "/repos/edge", 100);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: "/repos/edge".to_owned(),
    };
    let ses = sample_session(
        "ses_edge",
        "ws_edge",
        SessionStatus::Idle,
        target.clone(),
        100,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    let unicode_content = format!("{}{}needle", "İ".repeat(60), "a".repeat(40));
    storage
        .insert_session_message("ses_edge", "t1", "assistant", &unicode_content, 1, 100)
        .await
        .expect("insert unicode msg");

    // NUL バイトを含むクエリは安全に空配列を返す
    for nul_query in ["abc\0def", "\0\0\0"] {
        let hits = storage
            .search_messages(None, nul_query, 10)
            .await
            .unwrap_or_else(|e| panic!("nul query {nul_query:?} failed: {e}"));
        assert!(hits.is_empty());
    }

    // 1024 文字超の極長クエリは安全に空配列を返す
    let long_query = "x".repeat(1025);
    assert!(
        storage
            .search_messages(None, &long_query, 10)
            .await
            .expect("long query")
            .is_empty()
    );

    // Unicode 小文字化で文字数が増える文字を含む長文検索でもパニックしない
    let hits = storage
        .search_messages(None, "NEEDLE", 10)
        .await
        .expect("unicode case-expanded search");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("needle"));

    storage.close().await;
}

#[tokio::test]
async fn create_session引数整合とlast_errorクリアとu64境界および親子カスケード削除を検証する() {
    let storage = SqliteStorage::open_in_memory()
        .await
        .expect("open memory db");

    let ws = sample_workspace("ws_rel", "/repos/rel", 100);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: "/repos/rel".to_owned(),
    };

    // parent_session_id / model_override が None なら summary の値を保持する
    let mut parent = sample_session("ses_p", "ws_rel", SessionStatus::Error, target.clone(), 100);
    parent.model_override = Some("model-from-summary".to_owned());
    parent.last_error = Some("previous error".to_owned());
    let created_parent = storage
        .create_session(&parent, &target, None, None)
        .await
        .expect("create parent");
    assert_eq!(
        created_parent.model_override.as_deref(),
        Some("model-from-summary")
    );

    let mut child = sample_session(
        "ses_c",
        "ws_rel",
        SessionStatus::Running,
        target.clone(),
        101,
    );
    child.parent_session_id = Some("ses_p".to_owned());
    let created_child = storage
        .create_session(&child, &target, None, None)
        .await
        .expect("create child");
    assert_eq!(created_child.parent_session_id.as_deref(), Some("ses_p"));

    // update_session_status で last_error が Some -> None にクリアされること
    assert!(
        storage
            .update_session_status("ses_p", SessionStatus::Idle, None, 200)
            .await
            .expect("clear last_error")
    );
    let reloaded_parent = storage
        .get_session("ses_p")
        .await
        .expect("get parent")
        .expect("parent exists");
    assert_eq!(reloaded_parent.status, SessionStatus::Idle);
    assert!(reloaded_parent.last_error.is_none());

    // u64 > i64::MAX は InvalidData になること
    let overflow = (i64::MAX as u64) + 1;
    assert!(matches!(
        storage
            .update_workspace_layout("ws_rel", "{}", overflow)
            .await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(matches!(
        storage.list_ws_replay_envelopes_after(overflow, 10).await,
        Err(StorageError::InvalidData(_))
    ));
    let overflow_env = WsServerEnvelope {
        seq_id: overflow,
        timestamp_ms: 100,
        event: DaemonEvent::Heartbeat { uptime_ms: 1 },
    };
    assert!(matches!(
        storage.append_ws_replay_envelope(None, &overflow_env).await,
        Err(StorageError::InvalidData(_))
    ));

    // parent_session_id を持つ親子セッションの workspace カスケード削除
    assert!(storage.delete_workspace("ws_rel").await.expect("delete ws"));
    assert!(storage.get_session("ses_p").await.expect("get p").is_none());
    assert!(storage.get_session("ses_c").await.expect("get c").is_none());

    storage.close().await;
}

#[tokio::test]
async fn migration_0009はv1_4既存データを無損失移行しfk整合性とintegrity_checkを通過する() {
    let temp = TempDbDir::new("mig-0009");
    let db_path = temp.db_path();
    fs::create_dir_all(db_path.parent().expect("parent")).expect("create parent dir");

    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .expect("connect raw sqlite");

    // 0001〜0008 を順に適用して v1.4 状態のスキーマを構築
    let pre_migrations = [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_attention_and_canvas.sql"),
        include_str!("../migrations/0003_harness_and_workflows.sql"),
        include_str!("../migrations/0004_leases_and_remotes.sql"),
        include_str!("../migrations/0005_remote_pwa_and_imports.sql"),
        include_str!("../migrations/0006_worker_detach_recovery.sql"),
        include_str!("../migrations/0007_glossary_assistant.sql"),
        include_str!("../migrations/0008_direct_session_handover.sql"),
    ];
    for sql in pre_migrations {
        sqlx::raw_sql(sql)
            .execute(&pool)
            .await
            .expect("apply pre-0009 migration");
    }

    // 実データ投入: workspace / session / global & ws glossary_entries / usage_reported event
    sqlx::query(
        "INSERT INTO workspaces (workspace_id, name, root_path, is_git_repo, created_at_ms, updated_at_ms) \
         VALUES ('ws_v14', 'Legacy WS', '/repos/legacy', 1, 1000, 1500)",
    )
    .execute(&pool)
    .await
    .expect("insert legacy workspace");

    sqlx::query(
        "INSERT INTO sessions (session_id, workspace_id, driver_id, title, status, target_json, created_at_ms, updated_at_ms) \
         VALUES ('ses_v14', 'ws_v14', 'mock', 'Legacy Session', 'idle', '{\"kind\":\"local\",\"working_dir\":\"/repos/legacy\"}', 2000, 2500)",
    )
    .execute(&pool)
    .await
    .expect("insert legacy session");

    sqlx::query(
        "INSERT INTO glossary_entries \
         (entry_id, workspace_id, scope_key, term, term_key, summary, source, created_at_ms, updated_at_ms) \
         VALUES \
         ('gls_g1', NULL, 'global', 'API', 'API', 'Application Programming Interface', 'manual', 3000, 3000), \
         ('gls_w1', 'ws_v14', 'ws:ws_v14', 'C1', 'C1', '分岐網羅基準', 'agent_cache', 3100, 3100)",
    )
    .execute(&pool)
    .await
    .expect("insert legacy glossary entries");

    sqlx::query(
        "INSERT INTO session_events (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
         VALUES (10, 'ses_v14', 'turn_1', 'usage_reported', '{\"kind\":\"usage_reported\",\"input_tokens\":120,\"output_tokens\":45}', 4000)",
    )
    .execute(&pool)
    .await
    .expect("insert legacy usage_reported event");

    // PRAGMA foreign_keys = ON 下で 0009 を適用
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .expect("enable foreign_keys");
    sqlx::raw_sql(include_str!(
        "../migrations/0009_v1_5_projects_sidebar_glossary_and_usage.sql"
    ))
    .execute(&pool)
    .await
    .expect("apply 0009 migration");

    // PRAGMA foreign_key_check == 0 件 & PRAGMA integrity_check == "ok"
    let fk_violations: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("foreign_key_check");
    assert!(
        fk_violations.is_empty(),
        "unexpected FK violations after 0009: {fk_violations:?}"
    );

    let integrity: (String,) = sqlx::query_as("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .expect("integrity_check");
    assert_eq!(integrity.0, "ok");

    // 無損失移行検証: workspace
    let ws_row: (String, i64, i64) = sqlx::query_as(
        "SELECT name, sort_order, is_collapsed FROM workspaces WHERE workspace_id = 'ws_v14'",
    )
    .fetch_one(&pool)
    .await
    .expect("select migrated workspace");
    assert_eq!(ws_row, ("Legacy WS".to_owned(), 0, 0));

    // 無損失移行検証: session
    let ses_row: (String, Option<String>, i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT title, project_id, sort_order, project_sort_order, completed_at_ms \
         FROM sessions WHERE session_id = 'ses_v14'",
    )
    .fetch_one(&pool)
    .await
    .expect("select migrated session");
    assert_eq!(ses_row, ("Legacy Session".to_owned(), None, 0, 0, None));

    // 無損失移行検証: glossary_entries（global + ws:ws_v14 の 2 件すべて保持）
    type MigratedGlossaryRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
    );
    let glossary_rows: Vec<MigratedGlossaryRow> = sqlx::query_as(
        "SELECT entry_id, project_id, workspace_id, session_id, scope_key, term \
         FROM glossary_entries ORDER BY entry_id ASC",
    )
    .fetch_all(&pool)
    .await
    .expect("select migrated glossary_entries");
    assert_eq!(
        glossary_rows,
        vec![
            (
                "gls_g1".to_owned(),
                None,
                None,
                None,
                "global".to_owned(),
                "API".to_owned(),
            ),
            (
                "gls_w1".to_owned(),
                None,
                Some("ws_v14".to_owned()),
                None,
                "ws:ws_v14".to_owned(),
                "C1".to_owned(),
            ),
        ]
    );

    // 無損失移行検証: session_events (usage_reported)
    let event_count: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM session_events WHERE session_id = 'ses_v14' AND event_kind = 'usage_reported'",
    )
    .fetch_one(&pool)
    .await
    .expect("count usage_reported events");
    assert_eq!(event_count.0, 1);

    pool.close().await;
}

#[tokio::test]
async fn list_session_events_raw_tail_items_snaps_to_turn_boundary_and_counts_older_items() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = sample_workspace("ws_raw_tail", "/tmp/ws-raw-tail", 1_000);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: ws.root_path.clone(),
    };
    let ses = sample_session(
        "ses_raw_tail",
        &ws.workspace_id,
        SessionStatus::Idle,
        target.clone(),
        1_000,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    let events_to_insert: Vec<(u64, Option<&str>, NormalizedAgentEvent)> = vec![
        (
            1,
            None,
            NormalizedAgentEvent::ExternalSessionBound {
                external_session_id: "ext-1".to_owned(),
            },
        ),
        (
            2,
            Some("t1"),
            NormalizedAgentEvent::UserMessage {
                turn_id: "t1".to_owned(),
                content: "hello 1".to_owned(),
                attachments: None,
            },
        ),
        (
            3,
            Some("t1"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t1".to_owned(),
                delta: "reply 1".to_owned(),
            },
        ),
        (
            4,
            Some("t1"),
            NormalizedAgentEvent::TurnFinished {
                turn_id: "t1".to_owned(),
                stop_reason: TurnStopReason::Completed,
            },
        ),
        (
            5,
            None,
            NormalizedAgentEvent::ContextCompacted {
                summary: "compacted".to_owned(),
            },
        ),
        (
            6,
            Some("t2"),
            NormalizedAgentEvent::UserMessage {
                turn_id: "t2".to_owned(),
                content: "hello 2".to_owned(),
                attachments: None,
            },
        ),
        (
            7,
            Some("t2"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t2".to_owned(),
                delta: "reply 2".to_owned(),
            },
        ),
        (
            8,
            Some("t3"),
            NormalizedAgentEvent::UserMessage {
                turn_id: "t3".to_owned(),
                content: "hello 3".to_owned(),
                attachments: None,
            },
        ),
        (
            9,
            Some("t3"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t3".to_owned(),
                delta: "reply 3".to_owned(),
            },
        ),
        // t2 が t3 の後に再出現するインターリーブケース
        (
            10,
            Some("t2"),
            NormalizedAgentEvent::TurnFinished {
                turn_id: "t2".to_owned(),
                stop_reason: TurnStopReason::Completed,
            },
        ),
        (
            11,
            Some("t3"),
            NormalizedAgentEvent::TurnFinished {
                turn_id: "t3".to_owned(),
                stop_reason: TurnStopReason::Completed,
            },
        ),
    ];

    for (seq_id, turn_id, event) in events_to_insert {
        let ts = 1_000 + seq_id;
        let persisted = PersistedSessionEvent {
            seq_id,
            session_id: ses.session_id.clone(),
            turn_id: turn_id.map(str::to_owned),
            event: event.clone(),
            created_at_ms: ts,
        };
        let env = sample_envelope(seq_id, ts, &ses.session_id, event);
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append event");
    }

    // 末尾 2 アイテム（t3 + t2）を取得。インターリーブされた t2 の先頭 seq 6 までスナップされること。
    let tail_page = storage
        .list_session_events_raw(
            &ses.session_id,
            None,
            None,
            Some(2),
            100,
            nexum_storage::DEFAULT_SESSION_EVENTS_MAX_BYTES,
        )
        .await
        .expect("tail page");
    let tail_seqs: Vec<u64> = tail_page.events.iter().map(|e| e.seq_id).collect();
    assert_eq!(tail_seqs, vec![6, 7, 8, 9, 10, 11]);
    assert!(!tail_page.has_more);
    assert_eq!(tail_page.older_item_count, Some(2));
    assert_eq!(tail_page.oldest_seq_id, Some(6));

    // JSON スキーマが SessionEventsResult へ無損失でデシリアライズできること
    let raw_json = serde_json::to_string(&tail_page).expect("serialize raw page");
    let decoded: nexum_contracts::SessionEventsResult =
        serde_json::from_str(&raw_json).expect("decode SessionEventsResult");
    assert_eq!(decoded.events.len(), 6);
    assert_eq!(decoded.older_item_count, Some(2));
    assert_eq!(decoded.oldest_seq_id, Some(6));

    // 次チャンク: before_seq_id = 6, tail_items = 2 -> older_item_count == 0 なので先頭メタ seq 1 も含める
    let older_page = storage
        .list_session_events_raw(
            &ses.session_id,
            None,
            tail_page.oldest_seq_id,
            Some(2),
            100,
            nexum_storage::DEFAULT_SESSION_EVENTS_MAX_BYTES,
        )
        .await
        .expect("older page");
    let older_seqs: Vec<u64> = older_page.events.iter().map(|e| e.seq_id).collect();
    assert_eq!(older_seqs, vec![1, 2, 3, 4, 5]);
    assert!(!older_page.has_more);
    assert_eq!(older_page.older_item_count, Some(0));
    assert_eq!(older_page.oldest_seq_id, Some(1));

    // さらに過去（before_seq_id = 1）は空
    let empty_page = storage
        .list_session_events_raw(
            &ses.session_id,
            None,
            older_page.oldest_seq_id,
            Some(2),
            100,
            nexum_storage::DEFAULT_SESSION_EVENTS_MAX_BYTES,
        )
        .await
        .expect("empty page");
    assert!(empty_page.events.is_empty());
    assert!(!empty_page.has_more);
    assert_eq!(empty_page.older_item_count, Some(0));
    assert_eq!(empty_page.oldest_seq_id, None);
}

#[tokio::test]
async fn list_session_events_raw_enforces_max_bytes_and_single_oversized_event() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = sample_workspace("ws_raw_bytes", "/tmp/ws-raw-bytes", 2_000);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: ws.root_path.clone(),
    };
    let ses = sample_session(
        "ses_raw_bytes",
        &ws.workspace_id,
        SessionStatus::Idle,
        target.clone(),
        2_000,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    let payloads = [
        (1u64, "a".repeat(600)),
        (2u64, "b".repeat(600)),
        (3u64, "c".repeat(2000)),
        (4u64, "d".repeat(100)),
    ];
    for (seq_id, delta) in payloads {
        let ev = NormalizedAgentEvent::TextDelta {
            turn_id: "t1".to_owned(),
            delta,
        };
        let persisted = PersistedSessionEvent {
            seq_id,
            session_id: ses.session_id.clone(),
            turn_id: Some("t1".to_owned()),
            event: ev.clone(),
            created_at_ms: 2_000 + seq_id,
        };
        let env = sample_envelope(seq_id, 2_000 + seq_id, &ses.session_id, ev);
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append");
    }

    let p1 = storage
        .list_session_events_raw(&ses.session_id, None, None, None, 100, 1024)
        .await
        .expect("p1");
    assert_eq!(
        p1.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![1]
    );
    assert!(p1.has_more);
    assert_eq!(p1.older_item_count, None);
    assert_eq!(p1.oldest_seq_id, None);

    let p2 = storage
        .list_session_events_raw(&ses.session_id, Some(1), None, None, 100, 1024)
        .await
        .expect("p2");
    assert_eq!(
        p2.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![2]
    );
    assert!(p2.has_more);

    // 単一イベントが max_bytes を超える場合でも最低 1 件返却し、後続は has_more = true
    let p3 = storage
        .list_session_events_raw(&ses.session_id, Some(2), None, None, 100, 1024)
        .await
        .expect("p3");
    assert_eq!(
        p3.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![3]
    );
    assert!(p3.has_more);

    let p4 = storage
        .list_session_events_raw(&ses.session_id, Some(3), None, None, 100, 1024)
        .await
        .expect("p4");
    assert_eq!(
        p4.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![4]
    );
    assert!(!p4.has_more);
}

#[tokio::test]
async fn list_session_events_raw_aggregates_consecutive_deltas_with_timing_and_passthrough() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = sample_workspace("ws_delta_agg", "/tmp/ws-delta-agg", 1_000);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: ws.root_path.clone(),
    };
    let ses = sample_session(
        "ses_delta_agg",
        &ws.workspace_id,
        SessionStatus::Idle,
        target.clone(),
        1_000,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    // 各種デルタ連続・非デルタ混在・同一時刻/異時刻・異なる turn_id / call_id を混在投入
    let raw_events: Vec<(u64, u64, Option<&str>, NormalizedAgentEvent)> = vec![
        // 1: 非デルタ
        (
            1,
            1_000,
            Some("t1"),
            NormalizedAgentEvent::UserMessage {
                turn_id: "t1".to_owned(),
                content: "question".to_owned(),
                attachments: None,
            },
        ),
        // 2..=4: thought_delta 同一時刻 -> 1 件 (seq 4, ts 1_010)
        (
            2,
            1_010,
            Some("t1"),
            NormalizedAgentEvent::ThoughtDelta {
                turn_id: "t1".to_owned(),
                delta: "th1-".to_owned(),
            },
        ),
        (
            3,
            1_010,
            Some("t1"),
            NormalizedAgentEvent::ThoughtDelta {
                turn_id: "t1".to_owned(),
                delta: "th2-".to_owned(),
            },
        ),
        (
            4,
            1_010,
            Some("t1"),
            NormalizedAgentEvent::ThoughtDelta {
                turn_id: "t1".to_owned(),
                delta: "th3".to_owned(),
            },
        ),
        // 5..=8: text_delta 異時刻 -> 先頭 1 件 (seq 5, ts 1_020) + 残り結合 1 件 (seq 8, ts 1_050)
        (
            5,
            1_020,
            Some("t1"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t1".to_owned(),
                delta: "A".to_owned(),
            },
        ),
        (
            6,
            1_020,
            Some("t1"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t1".to_owned(),
                delta: "B".to_owned(),
            },
        ),
        (
            7,
            1_035,
            Some("t1"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t1".to_owned(),
                delta: "C".to_owned(),
            },
        ),
        (
            8,
            1_050,
            Some("t1"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t1".to_owned(),
                delta: "D".to_owned(),
            },
        ),
        // 9: 非デルタ ToolCallRequested
        (
            9,
            1_060,
            Some("t1"),
            NormalizedAgentEvent::ToolCallRequested {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                tool_name: "bash".to_owned(),
                arguments_json: "{\"cmd\":\"ls\"}".to_owned(),
            },
        ),
        // 10..=12: tool_call_output_delta (t1, c1) 異時刻 -> 末尾 1 件 (seq 12, ts 1_090)
        (
            10,
            1_070,
            Some("t1"),
            NormalizedAgentEvent::ToolCallOutputDelta {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                delta: "out1\n".to_owned(),
            },
        ),
        (
            11,
            1_080,
            Some("t1"),
            NormalizedAgentEvent::ToolCallOutputDelta {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                delta: "out2\n".to_owned(),
            },
        ),
        (
            12,
            1_090,
            Some("t1"),
            NormalizedAgentEvent::ToolCallOutputDelta {
                turn_id: "t1".to_owned(),
                call_id: "c1".to_owned(),
                delta: "out3".to_owned(),
            },
        ),
        // 13..=14: 別 call_id (t1, c2) は c1 と結合されない
        (
            13,
            1_100,
            Some("t1"),
            NormalizedAgentEvent::ToolCallOutputDelta {
                turn_id: "t1".to_owned(),
                call_id: "c2".to_owned(),
                delta: "x".to_owned(),
            },
        ),
        (
            14,
            1_110,
            Some("t1"),
            NormalizedAgentEvent::ToolCallOutputDelta {
                turn_id: "t1".to_owned(),
                call_id: "c2".to_owned(),
                delta: "y".to_owned(),
            },
        ),
        // 15..=16: 別 turn_id (t2) の text_delta は t1 と結合されず、異時刻なら 2 件
        (
            15,
            1_200,
            Some("t2"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t2".to_owned(),
                delta: "T2-1".to_owned(),
            },
        ),
        (
            16,
            1_210,
            Some("t2"),
            NormalizedAgentEvent::TextDelta {
                turn_id: "t2".to_owned(),
                delta: "T2-2".to_owned(),
            },
        ),
    ];

    for (seq_id, ts, turn_id, ev) in raw_events {
        let persisted = PersistedSessionEvent {
            seq_id,
            session_id: ses.session_id.clone(),
            turn_id: turn_id.map(str::to_owned),
            event: ev.clone(),
            created_at_ms: ts,
        };
        let env = sample_envelope(seq_id, ts, &ses.session_id, ev);
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append");
    }

    let page = storage
        .list_session_events_raw(
            &ses.session_id,
            None,
            None,
            None,
            100,
            nexum_storage::DEFAULT_SESSION_EVENTS_MAX_BYTES,
        )
        .await
        .expect("list aggregated");
    assert!(!page.has_more);

    let decoded: nexum_contracts::SessionEventsResult =
        serde_json::from_str(&serde_json::to_string(&page).expect("serialize")).expect("decode");
    assert_eq!(decoded.events.len(), 9);

    // 0: UserMessage (seq 1)
    assert_eq!(decoded.events[0].seq_id, 1);
    assert!(matches!(
        decoded.events[0].event,
        NormalizedAgentEvent::UserMessage { .. }
    ));

    // 1: ThoughtDelta 同一時刻結合 (seq 4, ts 1_010)
    assert_eq!(decoded.events[1].seq_id, 4);
    assert_eq!(decoded.events[1].created_at_ms, 1_010);
    assert_eq!(
        decoded.events[1].event,
        NormalizedAgentEvent::ThoughtDelta {
            turn_id: "t1".to_owned(),
            delta: "th1-th2-th3".to_owned(),
        }
    );

    // 2 & 3: TextDelta 異時刻 -> 先頭 1 件 (seq 5, ts 1_020) + 残り結合 1 件 (seq 8, ts 1_050)
    assert_eq!(decoded.events[2].seq_id, 5);
    assert_eq!(decoded.events[2].created_at_ms, 1_020);
    assert_eq!(
        decoded.events[2].event,
        NormalizedAgentEvent::TextDelta {
            turn_id: "t1".to_owned(),
            delta: "A".to_owned(),
        }
    );
    assert_eq!(decoded.events[3].seq_id, 8);
    assert_eq!(decoded.events[3].created_at_ms, 1_050);
    assert_eq!(
        decoded.events[3].event,
        NormalizedAgentEvent::TextDelta {
            turn_id: "t1".to_owned(),
            delta: "BCD".to_owned(),
        }
    );

    // 4: ToolCallRequested (seq 9)
    assert_eq!(decoded.events[4].seq_id, 9);
    assert!(matches!(
        decoded.events[4].event,
        NormalizedAgentEvent::ToolCallRequested { .. }
    ));

    // 5: ToolCallOutputDelta (t1, c1) -> 末尾 1 件 (seq 12, ts 1_090)
    assert_eq!(decoded.events[5].seq_id, 12);
    assert_eq!(decoded.events[5].created_at_ms, 1_090);
    assert_eq!(
        decoded.events[5].event,
        NormalizedAgentEvent::ToolCallOutputDelta {
            turn_id: "t1".to_owned(),
            call_id: "c1".to_owned(),
            delta: "out1\nout2\nout3".to_owned(),
        }
    );

    // 6: ToolCallOutputDelta (t1, c2) -> 末尾 1 件 (seq 14, ts 1_110)
    assert_eq!(decoded.events[6].seq_id, 14);
    assert_eq!(decoded.events[6].created_at_ms, 1_110);
    assert_eq!(
        decoded.events[6].event,
        NormalizedAgentEvent::ToolCallOutputDelta {
            turn_id: "t1".to_owned(),
            call_id: "c2".to_owned(),
            delta: "xy".to_owned(),
        }
    );

    // 7 & 8: t2 の TextDelta (seq 15, 16)
    assert_eq!(decoded.events[7].seq_id, 15);
    assert_eq!(decoded.events[8].seq_id, 16);
}

#[tokio::test]
async fn list_session_events_raw_pagination_with_before_seq_id_has_no_duplicates_or_gaps() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = sample_workspace("ws_page_nodup", "/tmp/ws-page-nodup", 1_000);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: ws.root_path.clone(),
    };
    let ses = sample_session(
        "ses_page_nodup",
        &ws.workspace_id,
        SessionStatus::Idle,
        target.clone(),
        1_000,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    // 4 ターンを作成。t2・t4 は先頭が同一時刻 text_delta で始まるため、
    // 集約後の events[0].seq_id は先頭元イベントの seq_id より大きくなる。
    // oldest_seq_id が元イベント最小 seq_id を保持することで before_seq_id に重複/欠落が起きないことを検証する。
    let mut seq = 1_u64;
    let mut expected_by_turn: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();

    for turn_idx in 1..=4_u64 {
        let turn_id = format!("t{turn_idx}");
        let mut turn_text = String::new();
        for piece in 0..10_u64 {
            let delta = format!("{turn_id}:{piece};");
            turn_text.push_str(&delta);
            // 同一時刻で先頭デルタが結合され events[0].seq_id が後ろにずれる状況を作る
            let ts = 2_000 + turn_idx * 100;
            let ev = NormalizedAgentEvent::TextDelta {
                turn_id: turn_id.clone(),
                delta,
            };
            let persisted = PersistedSessionEvent {
                seq_id: seq,
                session_id: ses.session_id.clone(),
                turn_id: Some(turn_id.clone()),
                event: ev.clone(),
                created_at_ms: ts,
            };
            let env = sample_envelope(seq, ts, &ses.session_id, ev);
            storage
                .append_session_event_with_replay(&persisted, &env)
                .await
                .expect("append delta");
            seq += 1;
        }
        expected_by_turn.insert(turn_id.clone(), turn_text);

        let fin = NormalizedAgentEvent::TurnFinished {
            turn_id: turn_id.clone(),
            stop_reason: TurnStopReason::Completed,
        };
        let ts = 2_000 + turn_idx * 100 + 50;
        let persisted = PersistedSessionEvent {
            seq_id: seq,
            session_id: ses.session_id.clone(),
            turn_id: Some(turn_id),
            event: fin.clone(),
            created_at_ms: ts,
        };
        let env = sample_envelope(seq, ts, &ses.session_id, fin);
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append finished");
        seq += 1;
    }

    // tail_items = 2 で最新チャンク (t3, t4) を取得 -> older_item_count = 2, oldest_seq_id = 23 (t3 の先頭元 seq)
    // t3 の先頭 10 デルタ (seq 23..=32) が 1 件 (seq 32) に集約されても oldest_seq_id は 23 のまま！
    let mut chunks: Vec<Vec<PersistedSessionEvent>> = Vec::new();
    let mut before_seq_id: Option<u64> = None;
    let mut observed_older_counts = Vec::new();
    let mut observed_oldest_seqs = Vec::new();

    loop {
        let mut chunk_events = Vec::new();
        let mut after_seq_id: Option<u64> = None;
        let mut first_in_chunk = true;
        let mut chunk_oldest: Option<u64> = None;

        loop {
            let page = storage
                .list_session_events_raw(
                    &ses.session_id,
                    after_seq_id,
                    before_seq_id,
                    if first_in_chunk { Some(2) } else { None },
                    2, // 小さい limit でチャンク内順方向ページングも強制発動
                    nexum_storage::DEFAULT_SESSION_EVENTS_MAX_BYTES,
                )
                .await
                .expect("fetch page");
            if first_in_chunk {
                first_in_chunk = false;
                observed_older_counts.push(page.older_item_count);
                observed_oldest_seqs.push(page.oldest_seq_id);
                chunk_oldest = page.oldest_seq_id;
            }
            let decoded: nexum_contracts::SessionEventsResult =
                serde_json::from_str(&serde_json::to_string(&page).expect("serialize"))
                    .expect("decode");
            if let Some(last) = decoded.events.last() {
                after_seq_id = Some(last.seq_id);
            }
            chunk_events.extend(decoded.events);
            if !page.has_more {
                break;
            }
        }

        if chunk_events.is_empty() {
            break;
        }
        chunks.push(chunk_events);
        match chunk_oldest {
            Some(oldest) if oldest > 1 => before_seq_id = Some(oldest),
            _ => break,
        }
    }

    assert_eq!(observed_older_counts, vec![Some(2), Some(0)]);
    // t3 の先頭元 seq_id は 23 (t1: 1..=11, t2: 12..=22, t3: 23..=33, t4: 34..=44)
    assert_eq!(observed_oldest_seqs, vec![Some(23), Some(1)]);
    // 最新チャンクの先頭返却イベントは結合後の seq 32 だが、oldest_seq_id は元イベント最小の 23 を保持していること
    assert_eq!(chunks[0][0].seq_id, 32);

    // 過去チャンク -> 最新チャンクの順に連結し、全ターンのテキストが重複・欠落ゼロで一致すること
    let mut reconstructed: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut prev_seq = 0_u64;
    for chunk in chunks.into_iter().rev() {
        for ev in chunk {
            assert!(
                ev.seq_id > prev_seq,
                "seq_id must strictly increase without duplicates: {} <= {}",
                ev.seq_id,
                prev_seq
            );
            prev_seq = ev.seq_id;
            if let NormalizedAgentEvent::TextDelta { turn_id, delta } = ev.event {
                reconstructed.entry(turn_id).or_default().push_str(&delta);
            }
        }
    }
    assert_eq!(reconstructed, expected_by_turn);
}

#[tokio::test]
async fn list_session_events_raw_respects_limit_and_max_bytes_during_delta_aggregation() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = sample_workspace("ws_limit_bytes", "/tmp/ws-limit-bytes", 3_000);
    storage.create_workspace(&ws).await.expect("create ws");
    let target = ExecutionTarget::Local {
        working_dir: ws.root_path.clone(),
    };
    let ses = sample_session(
        "ses_limit_bytes",
        &ws.workspace_id,
        SessionStatus::Idle,
        target.clone(),
        3_000,
    );
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");

    // 1..=2: 同一時刻だが合計すると max_bytes=512 を超える 300B + 300B
    // 3..=4: 異時刻で limit=1 のとき 2 件化せずに 1 件ずつ進むこと
    let rows = [
        (1_u64, 3_000_u64, "t1", "a".repeat(300)),
        (2_u64, 3_000_u64, "t1", "b".repeat(300)),
        (3_u64, 3_100_u64, "t2", "hello".to_owned()),
        (4_u64, 3_200_u64, "t2", "world".to_owned()),
    ];
    for (seq_id, ts, turn_id, delta) in rows {
        let ev = NormalizedAgentEvent::TextDelta {
            turn_id: turn_id.to_owned(),
            delta,
        };
        let persisted = PersistedSessionEvent {
            seq_id,
            session_id: ses.session_id.clone(),
            turn_id: Some(turn_id.to_owned()),
            event: ev.clone(),
            created_at_ms: ts,
        };
        let env = sample_envelope(seq_id, ts, &ses.session_id, ev);
        storage
            .append_session_event_with_replay(&persisted, &env)
            .await
            .expect("append");
    }

    // max_bytes=512 では seq 1 (約350B) と seq 2 (約350B) は結合できず 1 件ずつ返る
    let p1 = storage
        .list_session_events_raw(&ses.session_id, None, None, None, 100, 512)
        .await
        .expect("p1");
    assert_eq!(p1.events.len(), 1);
    assert_eq!(p1.events[0].seq_id, 1);
    assert!(p1.has_more);

    let p2 = storage
        .list_session_events_raw(&ses.session_id, Some(1), None, None, 100, 512)
        .await
        .expect("p2");
    // seq 2 (~350B) + seq 3 (~60B) + seq 4 (~60B) <= 512B なので全部収まる
    assert_eq!(
        p2.events.iter().map(|e| e.seq_id).collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    assert!(!p2.has_more);

    // limit=1 で seq 3, 4（異時刻 -> 2 件になる）を取得すると 1 件ずつ進行すること
    let l1 = storage
        .list_session_events_raw(&ses.session_id, Some(2), None, None, 1, 4096)
        .await
        .expect("l1");
    assert_eq!(l1.events.len(), 1);
    assert_eq!(l1.events[0].seq_id, 3);
    assert!(l1.has_more);

    let l2 = storage
        .list_session_events_raw(&ses.session_id, Some(3), None, None, 1, 4096)
        .await
        .expect("l2");
    assert_eq!(l2.events.len(), 1);
    assert_eq!(l2.events[0].seq_id, 4);
    assert!(!l2.has_more);
}
