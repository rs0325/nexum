//! PostgreSQL 共有台帳モードのマイグレーション構文検証（常時実行）および
//! オプショナル実 PostgreSQL 統合テスト（`TEST_POSTGRES_URL` 設定時のみ実行）。

use std::collections::{BTreeMap, HashSet};

use nexum_contracts::{
    HostKeyPolicy, LeaseConflictPolicy, LeaseState, RemoteAuthConfig, RemoteTargetRecord,
    RemoteTransportKind,
};
use nexum_storage::{LeaseAcquireRequest, PostgresSharedStorage, SHARED_MIGRATION_SQL};
use sqlparser::ast::Statement;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

#[test]
fn postgres_shared_migration_ddl_parses_cleanly_and_defines_required_tables() {
    let dialect = PostgreSqlDialect {};
    let statements = Parser::parse_sql(&dialect, SHARED_MIGRATION_SQL)
        .expect("migrations_pg/0001_shared_leases_and_remotes.sql must parse cleanly under PostgreSqlDialect");

    assert!(
        !statements.is_empty(),
        "migration SQL must contain DDL statements"
    );

    let mut created_tables = HashSet::new();
    for stmt in &statements {
        if let Statement::CreateTable(create_table) = stmt {
            let table_name = create_table
                .name
                .0
                .last()
                .map(ToString::to_string)
                .unwrap_or_default()
                .trim_matches('"')
                .to_owned();
            created_tables.insert(table_name);
        }
    }

    for required in [
        "remote_targets",
        "lease_fencing_counters",
        "leases",
        "remote_audit_logs",
    ] {
        assert!(
            created_tables.contains(required),
            "required table '{required}' not found in migrations_pg DDL (found: {created_tables:?})"
        );
    }
}

#[tokio::test]
async fn optional_real_postgres_shared_ledger_concurrency_and_notify() {
    let Ok(pg_url) = std::env::var("TEST_POSTGRES_URL") else {
        return;
    };
    if pg_url.trim().is_empty() {
        return;
    }

    let storage = PostgresSharedStorage::connect(&pg_url)
        .await
        .expect("connect TEST_POSTGRES_URL");

    let target_id = format!("pg-test-target-{}", std::process::id());
    let target = RemoteTargetRecord {
        target_id: target_id.clone(),
        workspace_id: None,
        name: "PG Shared Test Target".to_owned(),
        transport: RemoteTransportKind::DirectSsh,
        host: "198.51.100.20".to_owned(),
        port: 22,
        default_os_user: "deploy".to_owned(),
        allow_subscopes: false,
        default_conflict_policy: LeaseConflictPolicy::AutoQueue,
        default_ttl_ms: 30_000,
        default_grace_period_ms: 5_000,
        auth: RemoteAuthConfig::SshAgent,
        host_key_policy: HostKeyPolicy::StrictKnownHosts,
        jump_target_id: None,
        proxy_command_argv: Vec::new(),
        cloud_preset_id: None,
        cloud_params: BTreeMap::new(),
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };

    // 前回残存があればクリーンアップしてから作成
    let _ = sqlx::query("DELETE FROM remote_targets WHERE target_id = $1")
        .bind(&target_id)
        .execute(storage.pool())
        .await;
    storage
        .create_remote_target(&target)
        .await
        .expect("create pg target");

    let mut listener = storage
        .listen_lease_events()
        .await
        .expect("listen nexum_lease_events");

    let mk_req = |id: &str| LeaseAcquireRequest {
        lease_id: format!("{id}-{}", std::process::id()),
        target_id: target_id.clone(),
        os_user: "deploy".to_owned(),
        scope: "*".to_owned(),
        owner_daemon_id: "pg-test-daemon".to_owned(),
        workspace_id: None,
        session_id: None,
        holder_label: id.to_owned(),
        conflict_policy: LeaseConflictPolicy::AutoQueue,
        conflict_attention_id: None,
        ttl_ms: 30_000,
        grace_period_ms: 5_000,
        allow_subscopes: None,
    };

    let req1 = mk_req("pg-l1");
    let req2 = mk_req("pg-l2");
    let (r1, r2) = tokio::join!(
        storage.acquire_lease(&req1, 2_000),
        storage.acquire_lease(&req2, 2_001),
    );
    let r1 = r1.expect("pg r1");
    let r2 = r2.expect("pg r2");

    let states = [r1.lease.state, r2.lease.state];
    assert_eq!(
        states.iter().filter(|s| **s == LeaseState::Active).count(),
        1
    );
    assert_eq!(
        states.iter().filter(|s| **s == LeaseState::Queued).count(),
        1
    );

    // pg_notify が受信できること
    let notif = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
        .await
        .expect("notify timeout")
        .expect("notify recv");
    assert_eq!(notif.target_id, target_id);

    // クリーンアップ
    let _ = sqlx::query("DELETE FROM remote_targets WHERE target_id = $1")
        .bind(&target_id)
        .execute(storage.pool())
        .await;
    storage.close().await;
}
