//! Attention Inbox・Workflow Edges・Canvas Layouts 永続化層の統合テスト。

use std::collections::BTreeMap;

use nexum_contracts::{
    AttentionItem, AttentionKind, AttentionOption, AttentionOptionTone, AttentionStatus,
    CanvasLayout, CanvasPosition, CanvasViewport, ExecutionTarget, SessionStatus, SessionSummary,
    WorkflowEdge, WorkflowEdgeKind, WorkspaceRecord,
};
use nexum_storage::{MAX_CANVAS_LAYOUT_ENTRIES, SqliteStorage, StorageError};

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
        created_at_ms: 1000,
        updated_at_ms: 1000,
    }
}

fn make_session(
    workspace_id: &str,
    session_id: &str,
    parent_session_id: Option<&str>,
) -> SessionSummary {
    let target = ExecutionTarget::Local {
        working_dir: format!("/repos/{workspace_id}"),
    };
    SessionSummary {
        session_id: session_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        driver_id: "mock".to_owned(),
        external_session_id: None,
        parent_session_id: parent_session_id.map(str::to_owned),
        title: format!("Session {session_id}"),
        status: SessionStatus::Running,
        target,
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
        created_at_ms: 1000,
        updated_at_ms: 1000,
    }
}

fn make_attention(
    attention_id: &str,
    workspace_id: &str,
    session_id: &str,
    kind: AttentionKind,
    status: AttentionStatus,
    blocked_downstream_count: u32,
    created_at_ms: u64,
) -> AttentionItem {
    AttentionItem {
        attention_id: attention_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        session_id: session_id.to_owned(),
        turn_id: Some("turn-1".to_owned()),
        kind,
        status,
        title: format!("Attention {attention_id}"),
        description: Some("確認が必要です".to_owned()),
        payload_json: Some("{\"tool\":\"shell\"}".to_owned()),
        options: vec![
            AttentionOption {
                option_id: "approve".to_owned(),
                label: "Approve".to_owned(),
                description: None,
                tone: AttentionOptionTone::ApproveOnce,
            },
            AttentionOption {
                option_id: "deny".to_owned(),
                label: "Deny".to_owned(),
                description: None,
                tone: AttentionOptionTone::Deny,
            },
        ],
        blocked_downstream_count,
        resolution_summary: None,
        created_at_ms,
        resolved_at_ms: if status == AttentionStatus::Pending {
            None
        } else {
            Some(created_at_ms + 50)
        },
    }
}

async fn setup_ws_and_session(storage: &SqliteStorage, workspace_id: &str, session_id: &str) {
    let ws = make_workspace(workspace_id, &format!("/repos/{workspace_id}"));
    storage.create_workspace(&ws).await.expect("create ws");
    let ses = make_session(workspace_id, session_id, None);
    let target = ses.target.clone();
    storage
        .create_session(&ses, &target, None, None)
        .await
        .expect("create session");
}

#[tokio::test]
async fn attention_priority_sort_and_filters() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    setup_ws_and_session(&storage, "ws_1", "s_1").await;
    let s_2 = make_session("ws_1", "s_2", None);
    storage
        .create_session(&s_2, &s_2.target.clone(), None, None)
        .await
        .expect("create s_2");
    setup_ws_and_session(&storage, "ws_2", "s_3").await;

    let items = vec![
        make_attention(
            "a_done_hi",
            "ws_1",
            "s_1",
            AttentionKind::ToolApproval,
            AttentionStatus::Resolved,
            99,
            10,
        ),
        make_attention(
            "a_dismissed",
            "ws_1",
            "s_1",
            AttentionKind::ClarificationQuestion,
            AttentionStatus::Dismissed,
            5,
            20,
        ),
        make_attention(
            "a_expired",
            "ws_1",
            "s_1",
            AttentionKind::LeaseConflict,
            AttentionStatus::Expired,
            5,
            25,
        ),
        make_attention(
            "a_p_low_old",
            "ws_1",
            "s_1",
            AttentionKind::ToolApproval,
            AttentionStatus::Pending,
            1,
            100,
        ),
        make_attention(
            "a_p_hi_new",
            "ws_1",
            "s_1",
            AttentionKind::ToolApproval,
            AttentionStatus::Pending,
            5,
            200,
        ),
        make_attention(
            "a_p_hi_old_b",
            "ws_1",
            "s_2",
            AttentionKind::StageOrBudgetGate,
            AttentionStatus::Pending,
            5,
            100,
        ),
        make_attention(
            "a_p_hi_old_a",
            "ws_1",
            "s_2",
            AttentionKind::ToolApproval,
            AttentionStatus::Pending,
            5,
            100,
        ),
        make_attention(
            "a_ws2_p",
            "ws_2",
            "s_3",
            AttentionKind::ToolApproval,
            AttentionStatus::Pending,
            10,
            50,
        ),
    ];
    for item in &items {
        storage
            .create_attention_item(item)
            .await
            .expect("create item");
    }

    let all = storage
        .list_attention_items(None, None, None, 0)
        .await
        .expect("list all");
    let all_ids: Vec<&str> = all.iter().map(|i| i.attention_id.as_str()).collect();
    assert_eq!(
        all_ids,
        vec![
            "a_ws2_p",
            "a_p_hi_old_a",
            "a_p_hi_old_b",
            "a_p_hi_new",
            "a_p_low_old",
            "a_done_hi",
            "a_dismissed",
            "a_expired",
        ]
    );

    let ws1_pending = storage
        .list_attention_items(Some("ws_1"), None, Some(AttentionStatus::Pending), 10)
        .await
        .expect("list ws1 pending");
    let ws1_pending_ids: Vec<&str> = ws1_pending
        .iter()
        .map(|i| i.attention_id.as_str())
        .collect();
    assert_eq!(
        ws1_pending_ids,
        vec!["a_p_hi_old_a", "a_p_hi_old_b", "a_p_hi_new", "a_p_low_old"]
    );

    let s2_only = storage
        .list_attention_items(Some("ws_1"), Some("s_2"), None, 10)
        .await
        .expect("list s2");
    assert_eq!(s2_only.len(), 2);

    let limited = storage
        .list_attention_items(Some("ws_1"), None, Some(AttentionStatus::Pending), 2)
        .await
        .expect("list limited");
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].attention_id, "a_p_hi_old_a");
    assert_eq!(limited[1].attention_id, "a_p_hi_old_b");

    storage.close().await;
}

#[tokio::test]
async fn resolve_attention_item_enforces_atomic_transition_and_errors() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    setup_ws_and_session(&storage, "ws_res", "s_res").await;

    let item = make_attention(
        "att_1",
        "ws_res",
        "s_res",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        2,
        1000,
    );
    storage.create_attention_item(&item).await.expect("create");

    // 存在しない ID
    let err = storage
        .resolve_attention_item("missing", AttentionStatus::Resolved, Some("ok"), 2000)
        .await
        .expect_err("missing must fail");
    assert!(matches!(err, StorageError::NotFound(_)));

    // Pending への解決は拒否
    let err = storage
        .resolve_attention_item("att_1", AttentionStatus::Pending, None, 2000)
        .await
        .expect_err("pending target must fail");
    assert!(matches!(err, StorageError::InvalidData(_)));

    // 正常解決
    let resolved = storage
        .resolve_attention_item("att_1", AttentionStatus::Resolved, Some("approved"), 2000)
        .await
        .expect("resolve");
    assert_eq!(resolved.status, AttentionStatus::Resolved);
    assert_eq!(resolved.resolution_summary.as_deref(), Some("approved"));
    assert_eq!(resolved.resolved_at_ms, Some(2000));

    // 二重解決は Conflict
    let err = storage
        .resolve_attention_item("att_1", AttentionStatus::Dismissed, Some("late"), 2100)
        .await
        .expect_err("double resolve must conflict");
    assert!(matches!(err, StorageError::Conflict(_)));

    // u64::MAX タイムスタンプは InvalidData
    let err = storage
        .resolve_attention_item(
            "att_1",
            AttentionStatus::Resolved,
            Some("overflow"),
            u64::MAX,
        )
        .await
        .expect_err("u64::MAX timestamp must fail");
    assert!(matches!(err, StorageError::InvalidData(_)));

    // 並行二重解決（片方成功・片方 Conflict）
    let att_race = make_attention(
        "att_race",
        "ws_res",
        "s_res",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        0,
        1100,
    );
    storage
        .create_attention_item(&att_race)
        .await
        .expect("create att_race");
    let (r1, r2) = tokio::join!(
        storage.resolve_attention_item("att_race", AttentionStatus::Resolved, Some("first"), 2200),
        storage.resolve_attention_item(
            "att_race",
            AttentionStatus::Dismissed,
            Some("second"),
            2201
        ),
    );
    let results = [r1, r2];
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let conflict_count = results
        .iter()
        .filter(|r| matches!(r, Err(StorageError::Conflict(_))))
        .count();
    assert_eq!(ok_count, 1, "exactly one concurrent resolve must succeed");
    assert_eq!(
        conflict_count, 1,
        "exactly one concurrent resolve must return Conflict"
    );

    storage.close().await;
}

#[tokio::test]
async fn secret_input_rejects_plaintext_summary_and_recovers_safely() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    setup_ws_and_session(&storage, "ws_sec", "s_sec").await;
    let s_other = make_session("ws_sec", "s_other", None);
    storage
        .create_session(&s_other, &s_other.target.clone(), None, None)
        .await
        .expect("create s_other");

    // create 時の平文拒否
    let mut bad = make_attention(
        "sec_bad",
        "ws_sec",
        "s_sec",
        AttentionKind::SecretInput,
        AttentionStatus::Resolved,
        0,
        1000,
    );
    bad.resolution_summary = Some("plaintext-secret-value".to_owned());
    let err = storage
        .create_attention_item(&bad)
        .await
        .expect_err("plaintext secret summary must fail on create");
    assert!(matches!(err, StorageError::InvalidData(_)));

    // create 時の [redacted] / denied 受理
    let mut sec_ok_redacted = make_attention(
        "sec_ok_redacted",
        "ws_sec",
        "s_sec",
        AttentionKind::SecretInput,
        AttentionStatus::Pending,
        0,
        1001,
    );
    sec_ok_redacted.resolution_summary = None;
    storage
        .create_attention_item(&sec_ok_redacted)
        .await
        .expect("create secret pending");

    // resolve 時の平文拒否
    let err = storage
        .resolve_attention_item(
            "sec_ok_redacted",
            AttentionStatus::Resolved,
            Some("plaintext-secret-value"),
            2000,
        )
        .await
        .expect_err("plaintext secret summary must fail on resolve");
    assert!(matches!(err, StorageError::InvalidData(_)));

    // [redacted] で解決
    let resolved = storage
        .resolve_attention_item(
            "sec_ok_redacted",
            AttentionStatus::Resolved,
            Some("[redacted]"),
            2001,
        )
        .await
        .expect("resolve redacted");
    assert_eq!(resolved.resolution_summary.as_deref(), Some("[redacted]"));

    // denied で解決
    let sec_denied = make_attention(
        "sec_denied",
        "ws_sec",
        "s_sec",
        AttentionKind::SecretInput,
        AttentionStatus::Pending,
        0,
        1002,
    );
    storage
        .create_attention_item(&sec_denied)
        .await
        .expect("create sec_denied");
    let resolved_denied = storage
        .resolve_attention_item(
            "sec_denied",
            AttentionStatus::Dismissed,
            Some("denied"),
            2002,
        )
        .await
        .expect("resolve denied");
    assert_eq!(
        resolved_denied.resolution_summary.as_deref(),
        Some("denied")
    );

    // expire_pending_attentions_for_session で SecretInput が [redacted] になること
    let sec_expire = make_attention(
        "sec_expire",
        "ws_sec",
        "s_sec",
        AttentionKind::SecretInput,
        AttentionStatus::Pending,
        1,
        1003,
    );
    let normal_expire = make_attention(
        "normal_expire",
        "ws_sec",
        "s_sec",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        0,
        1004,
    );
    storage
        .create_attention_item(&sec_expire)
        .await
        .expect("create sec_expire");
    storage
        .create_attention_item(&normal_expire)
        .await
        .expect("create normal_expire");

    let expired = storage
        .expire_pending_attentions_for_session("s_sec", 3000, "session stopped", false)
        .await
        .expect("expire session");
    assert_eq!(expired.len(), 2);
    let sec_item = expired
        .iter()
        .find(|i| i.attention_id == "sec_expire")
        .expect("sec_expire returned");
    assert_eq!(sec_item.status, AttentionStatus::Expired);
    assert_eq!(sec_item.resolution_summary.as_deref(), Some("[redacted]"));
    let normal_item = expired
        .iter()
        .find(|i| i.attention_id == "normal_expire")
        .expect("normal_expire returned");
    assert_eq!(normal_item.status, AttentionStatus::Expired);
    assert_eq!(
        normal_item.resolution_summary.as_deref(),
        Some("session stopped")
    );

    // recover_pending_attentions_on_startup で SecretInput が [redacted] になること
    let sec_recover = make_attention(
        "sec_recover",
        "ws_sec",
        "s_other",
        AttentionKind::SecretInput,
        AttentionStatus::Pending,
        0,
        1005,
    );
    let normal_recover = make_attention(
        "normal_recover",
        "ws_sec",
        "s_other",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        0,
        1006,
    );
    storage
        .create_attention_item(&sec_recover)
        .await
        .expect("create sec_recover");
    storage
        .create_attention_item(&normal_recover)
        .await
        .expect("create normal_recover");

    let recovered = storage
        .recover_pending_attentions_on_startup(4000)
        .await
        .expect("recover startup");
    assert_eq!(recovered.len(), 2);
    let sec_rec = recovered
        .iter()
        .find(|i| i.attention_id == "sec_recover")
        .expect("sec_recover returned");
    assert_eq!(sec_rec.status, AttentionStatus::Expired);
    assert_eq!(sec_rec.resolution_summary.as_deref(), Some("[redacted]"));
    let norm_rec = recovered
        .iter()
        .find(|i| i.attention_id == "normal_recover")
        .expect("normal_recover returned");
    assert_eq!(norm_rec.status, AttentionStatus::Expired);
    assert!(norm_rec.resolution_summary.is_some());

    storage.close().await;
}

#[tokio::test]
async fn downstream_bfs_handles_parent_child_edges_and_cycles() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = make_workspace("ws_dag", "/repos/dag");
    storage.create_workspace(&ws).await.expect("create ws");

    // 親子関係: a -> b
    // workflow_edges: b -> c, c -> a (循環), c -> d (分岐)
    for (id, parent) in [("a", None), ("b", Some("a")), ("c", None), ("d", None)] {
        let ses = make_session("ws_dag", id, parent);
        storage
            .create_session(&ses, &ses.target.clone(), None, None)
            .await
            .expect("create session");
    }

    let edges = vec![
        ("e_bc", "b", "c", WorkflowEdgeKind::StageDependency),
        ("e_ca", "c", "a", WorkflowEdgeKind::StageDependency),
        ("e_cd", "c", "d", WorkflowEdgeKind::StageDependency),
    ];
    for (eid, src, dst, kind) in edges {
        let edge = WorkflowEdge {
            edge_id: eid.to_owned(),
            workspace_id: "ws_dag".to_owned(),
            source_node_id: src.to_owned(),
            target_node_id: dst.to_owned(),
            kind,
            label: None,
            created_at_ms: 1000,
        };
        storage
            .upsert_workflow_edge(&edge, Some(src), Some(dst))
            .await
            .expect("upsert edge");
    }

    assert_eq!(
        storage
            .count_downstream_dependents("ws_dag", "a")
            .await
            .expect("count a"),
        3 // b, c, d (自身 a は除外)
    );
    assert_eq!(
        storage
            .count_downstream_dependents("ws_dag", "b")
            .await
            .expect("count b"),
        3 // c, a, d (循環耐性)
    );
    assert_eq!(
        storage
            .count_downstream_dependents("ws_dag", "c")
            .await
            .expect("count c"),
        3 // a, b, d
    );
    assert_eq!(
        storage
            .count_downstream_dependents("ws_dag", "d")
            .await
            .expect("count d"),
        0
    );

    // recompute_pending_blocked_counts は変化があった項目のみ返す
    let att_a = make_attention(
        "att_a",
        "ws_dag",
        "a",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        0,
        1000,
    );
    let att_d = make_attention(
        "att_d",
        "ws_dag",
        "d",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        0,
        1001,
    );
    storage.create_attention_item(&att_a).await.expect("att_a");
    storage.create_attention_item(&att_d).await.expect("att_d");

    let changed = storage
        .recompute_pending_blocked_counts("ws_dag")
        .await
        .expect("recompute");
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].attention_id, "att_a");
    assert_eq!(changed[0].blocked_downstream_count, 3);

    // 再実行時は変化なし
    let changed_again = storage
        .recompute_pending_blocked_counts("ws_dag")
        .await
        .expect("recompute again");
    assert!(changed_again.is_empty());

    storage.close().await;
}

#[tokio::test]
async fn workflow_edge_upsert_and_canvas_layout_validation() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    setup_ws_and_session(&storage, "ws_cv", "s_a").await;
    let s_b = make_session("ws_cv", "s_b", None);
    storage
        .create_session(&s_b, &s_b.target.clone(), None, None)
        .await
        .expect("create s_b");

    // 自己ループ拒否
    let self_loop = WorkflowEdge {
        edge_id: "e_self".to_owned(),
        workspace_id: "ws_cv".to_owned(),
        source_node_id: "s_a".to_owned(),
        target_node_id: "s_a".to_owned(),
        kind: WorkflowEdgeKind::StageDependency,
        label: None,
        created_at_ms: 1000,
    };
    let err = storage
        .upsert_workflow_edge(&self_loop, Some("s_a"), Some("s_a"))
        .await
        .expect_err("self loop must fail");
    assert!(matches!(err, StorageError::InvalidData(_)));

    // 冪等 upsert
    let edge1 = WorkflowEdge {
        edge_id: "e_1".to_owned(),
        workspace_id: "ws_cv".to_owned(),
        source_node_id: "s_a".to_owned(),
        target_node_id: "s_b".to_owned(),
        kind: WorkflowEdgeKind::StageDependency,
        label: Some("initial".to_owned()),
        created_at_ms: 1000,
    };
    storage
        .upsert_workflow_edge(&edge1, Some("s_a"), Some("s_b"))
        .await
        .expect("insert edge1");

    let edge2 = WorkflowEdge {
        edge_id: "e_2_ignored".to_owned(),
        label: Some("updated".to_owned()),
        created_at_ms: 2000,
        ..edge1.clone()
    };
    let upserted = storage
        .upsert_workflow_edge(&edge2, Some("s_a"), Some("s_b"))
        .await
        .expect("upsert edge2");
    assert_eq!(upserted.label.as_deref(), Some("updated"));
    assert_eq!(upserted.edge_id, "e_1");
    assert_eq!(upserted.created_at_ms, 1000);

    let edges = storage
        .list_workflow_edges("ws_cv")
        .await
        .expect("list edges");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].label.as_deref(), Some("updated"));
    assert_eq!(edges[0].edge_id, "e_1");
    assert_eq!(edges[0].created_at_ms, 1000);

    // 空/空白 ID 拒否
    for bad_edge in [
        WorkflowEdge {
            edge_id: "   ".to_owned(),
            ..edge1.clone()
        },
        WorkflowEdge {
            edge_id: "e_empty_src".to_owned(),
            source_node_id: "".to_owned(),
            ..edge1.clone()
        },
        WorkflowEdge {
            edge_id: "e_empty_dst".to_owned(),
            target_node_id: " \t ".to_owned(),
            ..edge1.clone()
        },
    ] {
        assert!(matches!(
            storage.upsert_workflow_edge(&bad_edge, None, None).await,
            Err(StorageError::InvalidData(_))
        ));
    }

    // 同一 edge_id 別ノード組は Conflict
    let s_c = make_session("ws_cv", "s_c", None);
    storage
        .create_session(&s_c, &s_c.target.clone(), None, None)
        .await
        .expect("create s_c");
    let conflict_edge = WorkflowEdge {
        edge_id: "e_1".to_owned(),
        workspace_id: "ws_cv".to_owned(),
        source_node_id: "s_b".to_owned(),
        target_node_id: "s_c".to_owned(),
        kind: WorkflowEdgeKind::StageDependency,
        label: Some("conflict".to_owned()),
        created_at_ms: 3000,
    };
    assert!(matches!(
        storage
            .upsert_workflow_edge(&conflict_edge, Some("s_b"), Some("s_c"))
            .await,
        Err(StorageError::Conflict(_))
    ));

    // Canvas Layout 正常往復
    let mut positions = BTreeMap::new();
    positions.insert("s_a".to_owned(), CanvasPosition { x: 10.5, y: 20.25 });
    positions.insert("s_b".to_owned(), CanvasPosition { x: -30.0, y: 40.0 });
    let layout = CanvasLayout {
        workspace_id: "ws_cv".to_owned(),
        positions,
        viewport: Some(CanvasViewport {
            x: 100.0,
            y: -50.0,
            zoom: 1.25,
        }),
        updated_at_ms: 5000,
    };
    storage
        .upsert_canvas_layout(&layout)
        .await
        .expect("upsert layout");
    let loaded = storage
        .get_canvas_layout("ws_cv")
        .await
        .expect("get layout")
        .expect("layout exists");
    assert_eq!(loaded, layout);

    // NaN / Infinity / zoom <= 0 の拒否
    let mut bad_nan = layout.clone();
    bad_nan.positions.insert(
        "s_a".to_owned(),
        CanvasPosition {
            x: f64::NAN,
            y: 0.0,
        },
    );
    assert!(matches!(
        storage.upsert_canvas_layout(&bad_nan).await,
        Err(StorageError::InvalidData(_))
    ));

    let mut bad_inf = layout.clone();
    bad_inf.positions.insert(
        "s_a".to_owned(),
        CanvasPosition {
            x: 0.0,
            y: f64::INFINITY,
        },
    );
    assert!(matches!(
        storage.upsert_canvas_layout(&bad_inf).await,
        Err(StorageError::InvalidData(_))
    ));

    let mut bad_zoom = layout.clone();
    bad_zoom.viewport = Some(CanvasViewport {
        x: 0.0,
        y: 0.0,
        zoom: 0.0,
    });
    assert!(matches!(
        storage.upsert_canvas_layout(&bad_zoom).await,
        Err(StorageError::InvalidData(_))
    ));

    let mut bad_zoom_neg = layout.clone();
    bad_zoom_neg.viewport = Some(CanvasViewport {
        x: 0.0,
        y: 0.0,
        zoom: -1.0,
    });
    assert!(matches!(
        storage.upsert_canvas_layout(&bad_zoom_neg).await,
        Err(StorageError::InvalidData(_))
    ));

    // viewport NaN / Infinity 拒否
    for bad_vp in [
        CanvasViewport {
            x: f64::NAN,
            y: 0.0,
            zoom: 1.0,
        },
        CanvasViewport {
            x: 0.0,
            y: f64::INFINITY,
            zoom: 1.0,
        },
        CanvasViewport {
            x: 0.0,
            y: 0.0,
            zoom: f64::INFINITY,
        },
        CanvasViewport {
            x: 0.0,
            y: 0.0,
            zoom: f64::NAN,
        },
    ] {
        let mut bad_layout = layout.clone();
        bad_layout.viewport = Some(bad_vp);
        assert!(matches!(
            storage.upsert_canvas_layout(&bad_layout).await,
            Err(StorageError::InvalidData(_))
        ));
    }

    // 空/空白キー拒否
    for empty_key in ["", "   "] {
        let mut bad_key_layout = layout.clone();
        bad_key_layout
            .positions
            .insert(empty_key.to_owned(), CanvasPosition { x: 0.0, y: 0.0 });
        assert!(matches!(
            storage.upsert_canvas_layout(&bad_key_layout).await,
            Err(StorageError::InvalidData(_))
        ));
    }

    // エントリ上限超過拒否 (MAX_CANVAS_LAYOUT_ENTRIES + 1)
    let mut too_many_positions = BTreeMap::new();
    for i in 0..=MAX_CANVAS_LAYOUT_ENTRIES {
        too_many_positions.insert(
            format!("node_{i:06}"),
            CanvasPosition {
                x: i as f64,
                y: i as f64,
            },
        );
    }
    let too_many_layout = CanvasLayout {
        workspace_id: "ws_cv".to_owned(),
        positions: too_many_positions,
        viewport: None,
        updated_at_ms: 6000,
    };
    assert!(matches!(
        storage.upsert_canvas_layout(&too_many_layout).await,
        Err(StorageError::InvalidData(_))
    ));

    // エントリ上限以内での 1 MiB 超過拒否
    let mut wide_positions = BTreeMap::new();
    let long_prefix = "k".repeat(12_000);
    for i in 0..100 {
        wide_positions.insert(
            format!("{long_prefix}_{i:03}"),
            CanvasPosition { x: 1.0, y: 2.0 },
        );
    }
    let wide_layout = CanvasLayout {
        workspace_id: "ws_cv".to_owned(),
        positions: wide_positions,
        viewport: None,
        updated_at_ms: 6001,
    };
    assert!(matches!(
        storage.upsert_canvas_layout(&wide_layout).await,
        Err(StorageError::InvalidData(_))
    ));

    storage.close().await;
}

#[tokio::test]
async fn delete_workspace_cascades_attention_edges_and_canvas_layouts() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    setup_ws_and_session(&storage, "ws_del", "s_1").await;
    let s_2 = make_session("ws_del", "s_2", None);
    storage
        .create_session(&s_2, &s_2.target.clone(), None, None)
        .await
        .expect("create s_2");

    let att = make_attention(
        "att_del",
        "ws_del",
        "s_1",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        1,
        1000,
    );
    storage.create_attention_item(&att).await.expect("att");

    let edge = WorkflowEdge {
        edge_id: "edge_del".to_owned(),
        workspace_id: "ws_del".to_owned(),
        source_node_id: "s_1".to_owned(),
        target_node_id: "s_2".to_owned(),
        kind: WorkflowEdgeKind::StageDependency,
        label: Some("next".to_owned()),
        created_at_ms: 1000,
    };
    storage
        .upsert_workflow_edge(&edge, Some("s_1"), Some("s_2"))
        .await
        .expect("edge");

    let layout = CanvasLayout {
        workspace_id: "ws_del".to_owned(),
        positions: BTreeMap::new(),
        viewport: None,
        updated_at_ms: 1000,
    };
    storage.upsert_canvas_layout(&layout).await.expect("layout");

    assert!(storage.delete_workspace("ws_del").await.expect("delete ws"));

    assert!(
        storage
            .get_attention_item("att_del")
            .await
            .expect("get att")
            .is_none()
    );
    assert!(
        storage
            .list_workflow_edges("ws_del")
            .await
            .expect("list edges")
            .is_empty()
    );
    assert!(
        storage
            .get_canvas_layout("ws_del")
            .await
            .expect("get layout")
            .is_none()
    );

    storage.close().await;
}

#[tokio::test]
async fn downstream_isolates_workspaces_dedups_edges_and_uses_session_ids() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    setup_ws_and_session(&storage, "ws_iso_1", "a").await;
    for (id, parent) in [("b", Some("a")), ("c", None)] {
        let ses = make_session("ws_iso_1", id, parent);
        storage
            .create_session(&ses, &ses.target.clone(), None, None)
            .await
            .expect("create ws_iso_1 session");
    }
    setup_ws_and_session(&storage, "ws_iso_2", "other_a").await;
    let other_b = make_session("ws_iso_2", "other_b", Some("other_a"));
    storage
        .create_session(&other_b, &other_b.target.clone(), None, None)
        .await
        .expect("create ws_iso_2 session");

    // クロスワークスペース参照は InvalidData で拒否される
    let cross_att = make_attention(
        "att_cross",
        "ws_iso_1",
        "other_a",
        AttentionKind::ToolApproval,
        AttentionStatus::Pending,
        0,
        1000,
    );
    assert!(matches!(
        storage.create_attention_item(&cross_att).await,
        Err(StorageError::InvalidData(_))
    ));

    let cross_edge = WorkflowEdge {
        edge_id: "e_cross".to_owned(),
        workspace_id: "ws_iso_1".to_owned(),
        source_node_id: "node:a".to_owned(),
        target_node_id: "node:other".to_owned(),
        kind: WorkflowEdgeKind::StageDependency,
        label: None,
        created_at_ms: 1000,
    };
    assert!(matches!(
        storage
            .upsert_workflow_edge(&cross_edge, Some("a"), Some("other_a"))
            .await,
        Err(StorageError::InvalidData(_))
    ));

    // parent_session_id (a -> b) と重複する workflow_edges (node:a -> node:b, session_id: a -> b)
    let dup_edge = WorkflowEdge {
        edge_id: "e_dup_ab".to_owned(),
        workspace_id: "ws_iso_1".to_owned(),
        source_node_id: "node:a".to_owned(),
        target_node_id: "node:b".to_owned(),
        kind: WorkflowEdgeKind::ParentChild,
        label: None,
        created_at_ms: 1000,
    };
    storage
        .upsert_workflow_edge(&dup_edge, Some("a"), Some("b"))
        .await
        .expect("upsert dup edge");

    // node:* 形式でも source_session_id / target_session_id で下流計算されること
    let prefixed_edge = WorkflowEdge {
        edge_id: "e_prefixed_bc".to_owned(),
        workspace_id: "ws_iso_1".to_owned(),
        source_node_id: "node:b".to_owned(),
        target_node_id: "node:c".to_owned(),
        kind: WorkflowEdgeKind::StageDependency,
        label: None,
        created_at_ms: 1001,
    };
    storage
        .upsert_workflow_edge(&prefixed_edge, Some("b"), Some("c"))
        .await
        .expect("upsert prefixed edge");

    // a -> b -> c の 2 ノードのみ（重複辺は二重カウントされない、ws_iso_2 は混入しない）
    assert_eq!(
        storage
            .count_downstream_dependents("ws_iso_1", "a")
            .await
            .expect("count ws_iso_1 a"),
        2
    );
    assert_eq!(
        storage
            .count_downstream_dependents("ws_iso_2", "other_a")
            .await
            .expect("count ws_iso_2 other_a"),
        1
    );

    storage.close().await;
}

#[tokio::test]
async fn 非ブロッキングagent_taskは通常expireと起動時リカバリで残存し削除時のみexpired化する() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    let ws = make_workspace("ws_nb", "/tmp/ws_nb");
    storage.create_workspace(&ws).await.expect("create ws");
    let ses = make_session("ws_nb", "s_nb", None);
    storage
        .create_session(&ses, &ses.target, None, None)
        .await
        .expect("create session");

    let mut non_blocking = make_attention(
        "att_nb",
        "ws_nb",
        "s_nb",
        AttentionKind::AgentTask,
        AttentionStatus::Pending,
        0,
        1000,
    );
    non_blocking.payload_json = Some(r#"{"non_blocking":true}"#.to_owned());

    let blocking = make_attention(
        "att_blk",
        "ws_nb",
        "s_nb",
        AttentionKind::AgentTask,
        AttentionStatus::Pending,
        0,
        1001,
    );

    storage
        .create_attention_item(&non_blocking)
        .await
        .expect("create non_blocking");
    storage
        .create_attention_item(&blocking)
        .await
        .expect("create blocking");

    // 1. 通常 expire (include_persistent_tasks = false) ではブロッキングのみ期限切れになる
    let expired = storage
        .expire_pending_attentions_for_session("s_nb", 2000, "turn finished", false)
        .await
        .expect("expire non-persistent");
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].attention_id, "att_blk");
    assert_eq!(expired[0].status, AttentionStatus::Expired);
    let nb_after_turn = storage
        .get_attention_item("att_nb")
        .await
        .expect("get nb")
        .expect("nb exists");
    assert_eq!(nb_after_turn.status, AttentionStatus::Pending);

    // 2. 起動時リカバリでも非ブロッキング AgentTask は残存し、新規ブロッキング AgentTask は期限切れになる
    let blocking2 = make_attention(
        "att_blk_2",
        "ws_nb",
        "s_nb",
        AttentionKind::AgentTask,
        AttentionStatus::Pending,
        0,
        2001,
    );
    storage
        .create_attention_item(&blocking2)
        .await
        .expect("create blocking2");
    let recovered = storage
        .recover_pending_attentions_on_startup(3000)
        .await
        .expect("recover startup");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].attention_id, "att_blk_2");
    let nb_after_startup = storage
        .get_attention_item("att_nb")
        .await
        .expect("get nb")
        .expect("nb exists");
    assert_eq!(nb_after_startup.status, AttentionStatus::Pending);

    // 3. セッション削除時 (include_persistent_tasks = true) は非ブロッキングも含めて期限切れになる
    let deleted_expired = storage
        .expire_pending_attentions_for_session("s_nb", 4000, "session deleted", true)
        .await
        .expect("expire all on delete");
    assert_eq!(deleted_expired.len(), 1);
    assert_eq!(deleted_expired[0].attention_id, "att_nb");
    assert_eq!(deleted_expired[0].status, AttentionStatus::Expired);

    storage.close().await;
}
