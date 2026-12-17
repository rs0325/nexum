//! `nexum-storage` M4 SQLite 統合テスト（`remote_targets` / `leases` / `remote_audit_logs` / `db_profiles`）。

use std::collections::BTreeMap;

use nexum_contracts::{
    DbEngineKind, DbProfileRecord, DbTunnelConfig, ErrorCode, HostKeyPolicy, LeaseConflictPolicy,
    LeaseKey, LeaseState, RemoteAuditAction, RemoteAuditListParams, RemoteAuditLog,
    RemoteAuditOutcome, RemoteAuthConfig, RemoteTargetRecord, RemoteTargetUpdateParams,
    RemoteTransportKind, WorkspaceRecord,
};
use nexum_storage::{LeaseAcquireRequest, SqliteStorage, StorageError};

fn sample_workspace(id: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        workspace_id: id.to_owned(),
        name: format!("Workspace {id}"),
        root_path: format!("/repos/{id}"),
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

fn sample_target(
    target_id: &str,
    workspace_id: Option<&str>,
    allow_subscopes: bool,
) -> RemoteTargetRecord {
    RemoteTargetRecord {
        target_id: target_id.to_owned(),
        workspace_id: workspace_id.map(str::to_owned),
        name: format!("Node {target_id}"),
        transport: RemoteTransportKind::DirectSsh,
        host: "203.0.113.10".to_owned(),
        port: 22,
        default_os_user: "deploy".to_owned(),
        allow_subscopes,
        default_conflict_policy: LeaseConflictPolicy::AutoQueue,
        default_ttl_ms: 60_000,
        default_grace_period_ms: 10_000,
        auth: RemoteAuthConfig::SshAgent,
        host_key_policy: HostKeyPolicy::StrictKnownHosts,
        jump_target_id: None,
        proxy_command_argv: Vec::new(),
        cloud_preset_id: None,
        cloud_params: BTreeMap::new(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

fn sample_acquire(
    lease_id: &str,
    target_id: &str,
    os_user: &str,
    scope: &str,
    policy: LeaseConflictPolicy,
) -> LeaseAcquireRequest {
    LeaseAcquireRequest {
        lease_id: lease_id.to_owned(),
        target_id: target_id.to_owned(),
        os_user: os_user.to_owned(),
        scope: scope.to_owned(),
        owner_daemon_id: "daemon-local".to_owned(),
        workspace_id: None,
        session_id: None,
        holder_label: format!("session-{lease_id}"),
        conflict_policy: policy,
        conflict_attention_id: None,
        ttl_ms: 60_000,
        grace_period_ms: 10_000,
        allow_subscopes: None,
    }
}

#[tokio::test]
async fn remote_targets_crud_delete_guard_and_audit_log_preservation() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_workspace(&sample_workspace("ws-1"))
        .await
        .expect("ws-1");
    storage
        .create_workspace(&sample_workspace("ws-2"))
        .await
        .expect("ws-2");

    // グローバル + ws-1 + ws-2 ターゲット作成
    storage
        .create_remote_target(&sample_target("tgt-global", None, false))
        .await
        .expect("global");
    storage
        .create_remote_target(&sample_target("tgt-ws1", Some("ws-1"), true))
        .await
        .expect("ws1");
    storage
        .create_remote_target(&sample_target("tgt-ws2", Some("ws-2"), false))
        .await
        .expect("ws2");

    let list_ws1 = storage
        .list_remote_targets(Some("ws-1"))
        .await
        .expect("list ws1");
    let ids: Vec<&str> = list_ws1.iter().map(|t| t.target_id.as_str()).collect();
    assert!(ids.contains(&"tgt-global"));
    assert!(ids.contains(&"tgt-ws1"));
    assert!(!ids.contains(&"tgt-ws2"));

    // 部分更新
    let updated = storage
        .update_remote_target(
            &RemoteTargetUpdateParams {
                target_id: "tgt-ws1".to_owned(),
                name: Some("Updated Node".to_owned()),
                transport: None,
                host: None,
                port: Some(2222),
                default_os_user: None,
                allow_subscopes: Some(true),
                default_conflict_policy: None,
                default_ttl_ms: None,
                default_grace_period_ms: None,
                auth: None,
                host_key_policy: None,
                jump_target_id: None,
                proxy_command_argv: None,
                cloud_preset_id: None,
                cloud_params: None,
                passphrase: None,
                private_key_pem: None,
            },
            2_000,
        )
        .await
        .expect("update");
    assert_eq!(updated.name, "Updated Node");
    assert_eq!(updated.port, 2222);

    // 監査ログ追記
    for i in 1..=3u64 {
        storage
            .insert_remote_audit_log(&RemoteAuditLog {
                audit_id: format!("aud-{i}"),
                target_id: "tgt-ws1".to_owned(),
                os_user: "deploy".to_owned(),
                scope: "*".to_owned(),
                lease_id: Some("lse-1".to_owned()),
                lease_epoch: Some(1),
                workspace_id: Some("ws-1".to_owned()),
                session_id: None,
                action: RemoteAuditAction::RemoteExec,
                command_or_path_masked: format!("cmd-{i} --token [REDACTED]"),
                outcome: RemoteAuditOutcome::Ok,
                duration_ms: Some(42),
                created_at_ms: 1_000 + i * 10,
            })
            .await
            .expect("insert audit");
    }

    // Active リースが存在する間はターゲット削除を Conflict で拒否
    let acq = storage
        .acquire_lease(
            &sample_acquire(
                "lse-1",
                "tgt-ws1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
            ),
            3_000,
        )
        .await
        .expect("acquire");
    assert_eq!(acq.lease.state, LeaseState::Active);

    let del_err = storage
        .delete_remote_target("tgt-ws1")
        .await
        .expect_err("delete blocked by active lease");
    assert!(matches!(del_err, StorageError::Conflict(_)));
    assert_eq!(del_err.error_code(), ErrorCode::Conflict);

    // リース解放後はターゲット削除に成功し、監査ログは保持されること
    storage
        .release_lease("lse-1", Some(1), Some("done"), 3_500)
        .await
        .expect("release");
    assert!(
        storage
            .delete_remote_target("tgt-ws1")
            .await
            .expect("delete allowed")
    );
    assert!(
        storage
            .get_remote_target("tgt-ws1")
            .await
            .expect("get deleted")
            .is_none()
    );

    // ターゲット削除後も監査ログが降順ページング取得できること
    let (page1, has_more) = storage
        .list_remote_audit_logs(&RemoteAuditListParams {
            target_id: Some("tgt-ws1".to_owned()),
            lease_id: Some("lse-1".to_owned()),
            workspace_id: None,
            limit: Some(2),
            before_created_at_ms: None,
        })
        .await
        .expect("audit page 1");
    assert!(has_more);
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0].audit_id, "aud-3");
    assert_eq!(page1[1].audit_id, "aud-2");

    let (page2, has_more2) = storage
        .list_remote_audit_logs(&RemoteAuditListParams {
            target_id: Some("tgt-ws1".to_owned()),
            lease_id: Some("lse-1".to_owned()),
            workspace_id: None,
            limit: Some(2),
            before_created_at_ms: Some(page1[1].created_at_ms),
        })
        .await
        .expect("audit page 2");
    assert!(!has_more2);
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].audit_id, "aud-1");
}

#[tokio::test]
async fn db_profiles_crud_and_unique_name_constraint() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_workspace(&sample_workspace("ws-db"))
        .await
        .expect("ws-db");

    let profile = DbProfileRecord {
        profile_id: "dbp-1".to_owned(),
        workspace_id: "ws-db".to_owned(),
        name: "staging-pg".to_owned(),
        engine: DbEngineKind::Postgres,
        host: Some("127.0.0.1".to_owned()),
        port: Some(5432),
        database_name: "app_staging".to_owned(),
        username: Some("readonly_user".to_owned()),
        sqlite_path: None,
        password_keyring_ref: Some("nexum/db/dbp-1".to_owned()),
        tunnel: DbTunnelConfig::ViaSshLease {
            target_id: "tgt-1".to_owned(),
            os_user: "deploy".to_owned(),
            scope: "*".to_owned(),
            remote_host: "127.0.0.1".to_owned(),
            remote_port: 5432,
        },
        read_only_mode: true,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };

    storage
        .create_db_profile(&profile)
        .await
        .expect("create profile");

    let fetched = storage
        .get_db_profile("dbp-1")
        .await
        .expect("get profile")
        .expect("profile exists");
    assert_eq!(fetched, profile);

    // 同一ワークスペース内の重複名は Conflict
    let mut dup = profile.clone();
    dup.profile_id = "dbp-2".to_owned();
    let dup_err = storage
        .create_db_profile(&dup)
        .await
        .expect_err("duplicate name");
    assert!(matches!(dup_err, StorageError::Conflict(_)));

    let listed = storage
        .list_db_profiles("ws-db")
        .await
        .expect("list profiles");
    assert_eq!(listed.len(), 1);

    assert!(
        storage
            .delete_db_profile("ws-db", "dbp-1")
            .await
            .expect("delete profile")
    );
    assert!(
        storage
            .list_db_profiles("ws-db")
            .await
            .expect("list after delete")
            .is_empty()
    );
}

#[tokio::test]
async fn file_backed_sqlite_concurrent_lease_contention_and_fence_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    let storage = SqliteStorage::open(&db_path).await.expect("open file db");

    storage
        .create_remote_target(&sample_target("srv-wal", None, true))
        .await
        .expect("create target");

    // 同一ファイル DB に対し 4 タスク並行取得（非衝突サブスコープ + 衝突サブスコープ混在）
    let req_a = sample_acquire(
        "l-a",
        "srv-wal",
        "deploy",
        "workdir:/srv/app",
        LeaseConflictPolicy::AutoQueue,
    );
    let req_b = sample_acquire(
        "l-b",
        "srv-wal",
        "deploy",
        "workdir:/srv/app/sub",
        LeaseConflictPolicy::AutoQueue,
    );
    let req_c = sample_acquire(
        "l-c",
        "srv-wal",
        "deploy",
        "workdir:/srv/app2",
        LeaseConflictPolicy::AutoQueue,
    );
    let req_d = sample_acquire(
        "l-d",
        "srv-wal",
        "deploy",
        "resource:gpu:0",
        LeaseConflictPolicy::AutoQueue,
    );
    let (a, b, c, d) = tokio::join!(
        storage.acquire_lease(&req_a, 10_000),
        storage.acquire_lease(&req_b, 10_001),
        storage.acquire_lease(&req_c, 10_002),
        storage.acquire_lease(&req_d, 10_003),
    );

    let ra = a.expect("a");
    let rb = b.expect("b");
    let rc = c.expect("c");
    let rd = d.expect("d");

    // l-a と l-b は親子衝突するため片方のみ Active・もう片方は Queued
    assert_ne!(ra.lease.state, rb.lease.state);
    // l-c (/srv/app2) と l-d (resource:gpu:0) は非衝突なので即 Active
    assert_eq!(rc.lease.state, LeaseState::Active);
    assert_eq!(rd.lease.state, LeaseState::Active);

    // 正規化前パスを含む LeaseKey でも verify_lease_fence が通ること
    let tok_c = rc.token.expect("token c");
    storage
        .verify_lease_fence(
            &LeaseKey {
                target_id: "srv-wal".to_owned(),
                os_user: "deploy".to_owned(),
                scope: "workdir:/srv//app2/".to_owned(),
            },
            &tok_c,
        )
        .await
        .expect("fence valid with normalized key");

    storage.close().await;
}

fn disable_subscopes_params(target_id: &str) -> RemoteTargetUpdateParams {
    RemoteTargetUpdateParams {
        target_id: target_id.to_owned(),
        name: None,
        transport: None,
        host: None,
        port: None,
        default_os_user: None,
        allow_subscopes: Some(false),
        default_conflict_policy: None,
        default_ttl_ms: None,
        default_grace_period_ms: None,
        auth: None,
        host_key_policy: None,
        jump_target_id: None,
        proxy_command_argv: None,
        cloud_preset_id: None,
        cloud_params: None,
        passphrase: None,
        private_key_pem: None,
    }
}

#[tokio::test]
async fn update_remote_target_disabling_subscopes_blocks_live_subscope_leases() {
    let storage = SqliteStorage::open_in_memory().await.expect("open db");
    storage
        .create_remote_target(&sample_target("tgt-sub", None, true))
        .await
        .expect("create target");

    // 1. Active サブスコープが存在する間は allow_subscopes: true -> false を Conflict で拒否
    let active_sub = storage
        .acquire_lease(
            &sample_acquire(
                "l-sub-active",
                "tgt-sub",
                "deploy",
                "workdir:/srv/app",
                LeaseConflictPolicy::AutoQueue,
            ),
            1_000,
        )
        .await
        .expect("acquire sub active");
    assert_eq!(active_sub.lease.state, LeaseState::Active);

    let err = storage
        .update_remote_target(&disable_subscopes_params("tgt-sub"), 1_500)
        .await
        .expect_err("must reject disabling subscopes while active subscope exists");
    assert!(matches!(err, StorageError::Conflict(_)));

    // 2. GracePeriod サブスコープでも拒否
    storage
        .mark_lease_grace_period("l-sub-active", 2_000)
        .await
        .expect("mark grace");
    let err = storage
        .update_remote_target(&disable_subscopes_params("tgt-sub"), 2_500)
        .await
        .expect_err("must reject disabling subscopes while grace subscope exists");
    assert!(matches!(err, StorageError::Conflict(_)));

    // 3. '*' が Active でサブスコープが Queued のみ残存する状態でも拒否
    storage
        .release_lease("l-sub-active", Some(1), Some("done"), 3_000)
        .await
        .expect("release active");

    let star = storage
        .acquire_lease(
            &sample_acquire(
                "l-star",
                "tgt-sub",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
            ),
            3_100,
        )
        .await
        .expect("acquire star");
    assert_eq!(star.lease.state, LeaseState::Active);

    let queued_sub = storage
        .acquire_lease(
            &sample_acquire(
                "l-sub-queued",
                "tgt-sub",
                "deploy",
                "workdir:/srv/app/child",
                LeaseConflictPolicy::AutoQueue,
            ),
            3_200,
        )
        .await
        .expect("acquire sub queued");
    assert_eq!(queued_sub.lease.state, LeaseState::Queued);

    let err = storage
        .update_remote_target(&disable_subscopes_params("tgt-sub"), 3_300)
        .await
        .expect_err("must reject disabling subscopes while queued subscope exists");
    assert!(matches!(err, StorageError::Conflict(_)));

    // Queued サブスコープを解放し、'*' リースと終了済みサブスコープのみなら成功
    storage
        .release_lease("l-sub-queued", None, Some("cancelled"), 3_400)
        .await
        .expect("release queued");

    let updated = storage
        .update_remote_target(&disable_subscopes_params("tgt-sub"), 3_500)
        .await
        .expect("disable subscopes succeeds with only star and ended subscope leases");
    assert!(!updated.allow_subscopes);
}

#[tokio::test]
async fn file_backed_sqlite_multi_principal_concurrent_operations_no_busy_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("concurrent_wal.db");
    let storage = SqliteStorage::open(&db_path).await.expect("open file db");

    storage
        .create_remote_target(&sample_target("srv-multi", None, true))
        .await
        .expect("create target");

    let mut handles = Vec::new();
    for (user, use_tick) in [("alice", false), ("bob", false), ("charlie", true)] {
        let st = storage.clone();
        let user_owned = user.to_owned();
        handles.push(tokio::spawn(async move {
            for round in 0..5u64 {
                let lease_id = format!("lse-{user_owned}-{round}");
                let base_ts = 10_000 + round * 1_000;
                let mut req = sample_acquire(
                    &lease_id,
                    "srv-multi",
                    &user_owned,
                    "*",
                    LeaseConflictPolicy::AutoQueue,
                );
                req.ttl_ms = if use_tick { 500 } else { 1_000_000 };
                req.grace_period_ms = 0;

                let acq = st
                    .acquire_lease(&req, base_ts)
                    .await
                    .expect("acquire without SQLITE_BUSY");
                let token = acq.token.expect("active token");

                let hb = st
                    .heartbeat_lease(&token, None, Some(req.ttl_ms), base_ts + 100)
                    .await
                    .expect("heartbeat without SQLITE_BUSY");
                assert_eq!(hb.state, LeaseState::Active);

                let snap = st
                    .get_lease_queue_snapshot("srv-multi", &user_owned)
                    .await
                    .expect("snapshot without SQLITE_BUSY");
                for active in &snap.active_leases {
                    assert!(active.lease_epoch <= snap.current_fencing_epoch);
                }

                // 削除試行（稼働リースがあるため Conflict になるだけで BUSY エラーにはならない）
                match st.delete_remote_target("srv-multi").await {
                    Err(StorageError::Conflict(_)) => {}
                    other => {
                        panic!("expected Conflict on delete while leases live, got: {other:?}")
                    }
                }

                if use_tick {
                    let tick = st
                        .tick_leases(base_ts + 700)
                        .await
                        .expect("tick without SQLITE_BUSY");
                    assert!(tick.expired.iter().any(|inv| inv.lease_id == lease_id));
                } else {
                    st.revoke_lease(&lease_id, Some("concurrent revoke"), base_ts + 200)
                        .await
                        .expect("revoke without SQLITE_BUSY");
                }
            }
        }));
    }

    for handle in handles {
        handle.await.expect("worker task panicked");
    }

    // 全タスク完了後、残存リースがなければターゲット削除に成功
    let deleted = storage
        .delete_remote_target("srv-multi")
        .await
        .expect("delete target after all leases ended");
    assert!(deleted);

    storage.close().await;
}
