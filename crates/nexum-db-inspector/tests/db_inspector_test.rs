//! `nexum-db-inspector` 決定論的単体・統合テスト一式。
//!
//! 1. `sqlparser 0.64.0` 厳密 SQL 分類器網羅テスト（SQLite / PostgreSQL / MySQL 全 3 方言）
//! 2. 実一時 SQLite DB に対するスキーマ検査・クエリ実行・`max_rows` 切り詰め・型変換
//! 3. `WriteGated` 承認ゲート・ワンタイム消費・再利用拒否・TOCTOU 改ざん拒否・拒否時未実行
//! 4. `read_only_mode = true` 即時拒否
//! 5. モック `FencedTunnelProvider` による `ViaSshLease` 検証（`lease_token` 欠落・接続・クローズ）
//! 6. 内蔵 MCP ツールハンドラ（`nexum_db_schema`, `nexum_db_query`）統合検証

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nexum_contracts::{
    DbEngineKind, DbProfileRecord, DbQueryOutcome, DbQueryParams, DbSchemaSnapshot, DbTunnelConfig,
    ErrorCode, LeaseToken, SqlClassification, WriteGateReason,
};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::lease::{
    FencedTunnelProvider, LoopbackForwardHandle, SqlApprovalDecision, SqlApprovalRequest,
    SqlApprovalRequester,
};
use nexum_core::secrets::InMemorySecretStore;
use nexum_db_inspector::{
    DbInspectorService, DbMcpToolHandler, InMemoryDbProfileResolver, MAX_PENDING_APPROVALS,
    NEXUM_DB_QUERY_TOOL, NEXUM_DB_SCHEMA_TOOL, clamp_max_rows, classify_sql, quote_sqlite_ident,
    sql_returns_rows, sql_sha256,
};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{Connection, Row};
use tempfile::NamedTempFile;

// ---------------------------------------------------------------------------
// テスト用フィクスチャ & モック
// ---------------------------------------------------------------------------

async fn create_sample_sqlite_db() -> (NamedTempFile, DbProfileRecord) {
    let file = NamedTempFile::new().expect("create temp sqlite file");
    let path_str = file.path().to_string_lossy().to_string();

    let opts = SqliteConnectOptions::new()
        .filename(&path_str)
        .create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .expect("connect temp sqlite");

    sqlx::query("PRAGMA foreign_keys = ON;")
        .execute(&mut conn)
        .await
        .expect("enable fk");

    sqlx::query(
        "CREATE TABLE users (
            id INTEGER PRIMARY KEY NOT NULL,
            name TEXT NOT NULL,
            score REAL,
            active INTEGER NOT NULL DEFAULT 1,
            raw_blob BLOB
        );",
    )
    .execute(&mut conn)
    .await
    .expect("create users");

    sqlx::query("CREATE UNIQUE INDEX idx_users_name ON users (name);")
        .execute(&mut conn)
        .await
        .expect("create index");

    sqlx::query(
        "CREATE TABLE orders (
            order_id INTEGER PRIMARY KEY NOT NULL,
            user_id INTEGER NOT NULL REFERENCES users(id),
            amount INTEGER NOT NULL
        );",
    )
    .execute(&mut conn)
    .await
    .expect("create orders");

    sqlx::query("CREATE INDEX idx_orders_user_id ON orders (user_id);")
        .execute(&mut conn)
        .await
        .expect("create orders index");

    sqlx::query(
        "INSERT INTO users (id, name, score, active, raw_blob) VALUES
            (1, 'alice', 98.5, 1, X'DEADBEEF'),
            (2, 'bob', NULL, 0, X'010203'),
            (3, 'carol', 75.25, 1, NULL);",
    )
    .execute(&mut conn)
    .await
    .expect("seed users");

    sqlx::query(
        "INSERT INTO orders (order_id, user_id, amount) VALUES (10, 1, 500), (11, 2, 1200);",
    )
    .execute(&mut conn)
    .await
    .expect("seed orders");

    conn.close().await.expect("close seed conn");

    let profile = DbProfileRecord {
        profile_id: "prof-sqlite-1".to_owned(),
        workspace_id: "ws-test-1".to_owned(),
        name: "local-sqlite".to_owned(),
        engine: DbEngineKind::Sqlite,
        host: None,
        port: None,
        database_name: "main".to_owned(),
        username: None,
        sqlite_path: Some(path_str),
        password_keyring_ref: None,
        tunnel: DbTunnelConfig::Direct,
        read_only_mode: false,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
    };

    (file, profile)
}

#[derive(Clone, Copy)]
enum MockApprovalBehavior {
    Pending,
    ApproveOnce,
    Deny,
}

struct MockApprovalRequester {
    behavior: MockApprovalBehavior,
    call_count: AtomicUsize,
    last_request: Mutex<Option<SqlApprovalRequest>>,
}

impl MockApprovalRequester {
    fn new(behavior: MockApprovalBehavior) -> Self {
        Self {
            behavior,
            call_count: AtomicUsize::new(0),
            last_request: Mutex::new(None),
        }
    }

    fn calls(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    fn last_request(&self) -> Option<SqlApprovalRequest> {
        self.last_request.lock().unwrap().clone()
    }
}

impl SqlApprovalRequester for MockApprovalRequester {
    fn request_sql_approval<'a>(
        &'a self,
        request: SqlApprovalRequest,
    ) -> BoxFuture<'a, Result<SqlApprovalDecision, DriverError>> {
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
        *self.last_request.lock().unwrap() = Some(request);
        let behavior = self.behavior;
        Box::pin(async move {
            match behavior {
                MockApprovalBehavior::Pending => Ok(SqlApprovalDecision::Pending {
                    attention_id: format!("att-sql-{idx}"),
                }),
                MockApprovalBehavior::ApproveOnce => Ok(SqlApprovalDecision::ApprovedOnce {
                    attention_id: format!("att-once-{idx}"),
                }),
                MockApprovalBehavior::Deny => Ok(SqlApprovalDecision::Denied {
                    reason: Some("rejected by test operator".to_owned()),
                }),
            }
        })
    }
}

struct MockTunnelProvider {
    opened_count: AtomicUsize,
    closed_flag: Arc<AtomicBool>,
    last_token: Mutex<Option<LeaseToken>>,
}

impl MockTunnelProvider {
    fn new() -> Self {
        Self {
            opened_count: AtomicUsize::new(0),
            closed_flag: Arc::new(AtomicBool::new(false)),
            last_token: Mutex::new(None),
        }
    }

    fn opened(&self) -> usize {
        self.opened_count.load(Ordering::SeqCst)
    }

    fn was_closed(&self) -> bool {
        self.closed_flag.load(Ordering::SeqCst)
    }
}

impl FencedTunnelProvider for MockTunnelProvider {
    fn open_loopback_forward<'a>(
        &'a self,
        _target_id: &'a str,
        _os_user: &'a str,
        _scope: &'a str,
        token: &'a LeaseToken,
        _remote_host: &'a str,
        _remote_port: u16,
    ) -> BoxFuture<'a, Result<LoopbackForwardHandle, DriverError>> {
        self.opened_count.fetch_add(1, Ordering::SeqCst);
        *self.last_token.lock().unwrap() = Some(token.clone());
        let closed_flag = Arc::clone(&self.closed_flag);
        Box::pin(async move {
            let addr: SocketAddr = "127.0.0.1:45999".parse().expect("valid addr");
            Ok(LoopbackForwardHandle::new(
                addr,
                Some(Box::new(move || {
                    closed_flag.store(true, Ordering::SeqCst);
                })),
            ))
        })
    }
}

fn assert_read_only(engine: DbEngineKind, sql: &str) {
    let result = classify_sql(engine, sql);
    assert!(
        matches!(result, SqlClassification::ReadOnly { .. }),
        "expected ReadOnly for ({engine:?}) `{sql}`, got {result:?}"
    );
}

fn assert_write_gated(engine: DbEngineKind, sql: &str, expected_reason: WriteGateReason) {
    let result = classify_sql(engine, sql);
    match result {
        SqlClassification::WriteGated { reason, .. } => {
            assert_eq!(
                reason, expected_reason,
                "unexpected WriteGateReason for ({engine:?}) `{sql}`"
            );
        }
        other => panic!(
            "expected WriteGated({expected_reason:?}) for ({engine:?}) `{sql}`, got {other:?}"
        ),
    }
}

// ---------------------------------------------------------------------------
// 1. SQL 分類器網羅テスト（SQLite / PostgreSQL / MySQL 全 3 方言）
// ---------------------------------------------------------------------------

#[test]
fn 純読取select_join_サブクエリ_読取cte_集計_ウィンドウ関数は全3方言でreadonlyになる() {
    let read_queries = [
        "SELECT 1",
        "SELECT u.id, u.name, COUNT(o.order_id) AS cnt \
         FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         GROUP BY u.id, u.name HAVING COUNT(o.order_id) >= 0 ORDER BY cnt DESC LIMIT 10",
        "WITH active_users AS (SELECT id, name FROM users WHERE active = 1) \
         SELECT id, name, ROW_NUMBER() OVER (ORDER BY id) AS rn FROM active_users",
        "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders WHERE amount > 100)",
        "SELECT id FROM users UNION ALL SELECT user_id FROM orders",
        "VALUES (1, 'a'), (2, 'b')",
        "EXPLAIN SELECT * FROM users WHERE id = 1",
    ];

    for engine in [
        DbEngineKind::Sqlite,
        DbEngineKind::Postgres,
        DbEngineKind::Mysql,
    ] {
        for sql in read_queries {
            assert_read_only(engine, sql);
        }
    }
}

#[test]
fn show_describe_安全pragmaはreadonlyになり代入pragmaや危険pragmaはwrite_gatedになる() {
    // MySQL / PostgreSQL の SHOW / DESCRIBE
    assert_read_only(DbEngineKind::Mysql, "SHOW TABLES");
    assert_read_only(DbEngineKind::Mysql, "SHOW COLUMNS FROM users");
    assert_read_only(DbEngineKind::Mysql, "SHOW CREATE TABLE users");
    assert_read_only(DbEngineKind::Mysql, "SHOW VARIABLES");
    assert_read_only(DbEngineKind::Mysql, "SHOW DATABASES");
    assert_read_only(DbEngineKind::Mysql, "DESCRIBE users");
    assert_read_only(DbEngineKind::Mysql, "DESC users");
    assert_read_only(DbEngineKind::Postgres, "SHOW server_version");

    // SQLite の安全な読取専用 PRAGMA
    assert_read_only(DbEngineKind::Sqlite, "PRAGMA table_info(users)");
    assert_read_only(DbEngineKind::Sqlite, "PRAGMA table_info('users')");
    assert_read_only(DbEngineKind::Sqlite, "PRAGMA index_list('users')");
    assert_read_only(DbEngineKind::Sqlite, "PRAGMA foreign_key_list('orders')");
    assert_read_only(DbEngineKind::Sqlite, "PRAGMA database_list");
    assert_read_only(DbEngineKind::Sqlite, "PRAGMA foreign_keys");

    // 代入あり・非ホワイトリストの PRAGMA は必ず WriteGated
    assert_write_gated(
        DbEngineKind::Sqlite,
        "PRAGMA writable_schema = ON",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Sqlite,
        "PRAGMA foreign_keys = OFF",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Sqlite,
        "PRAGMA wal_checkpoint(FULL)",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Sqlite,
        "PRAGMA optimize",
        WriteGateReason::AdministrativeOrSideEffect,
    );
}

#[test]
fn dml_ddl_複文_更新cte_select_into_ロック読取_explain_analyze_副作用関数_管理文_構文エラーを全検出する()
 {
    for engine in [
        DbEngineKind::Sqlite,
        DbEngineKind::Postgres,
        DbEngineKind::Mysql,
    ] {
        // DML
        assert_write_gated(
            engine,
            "INSERT INTO users (id, name) VALUES (10, 'dave')",
            WriteGateReason::MutatingDml,
        );
        assert_write_gated(
            engine,
            "UPDATE users SET name = 'eve' WHERE id = 1",
            WriteGateReason::MutatingDml,
        );
        assert_write_gated(
            engine,
            "DELETE FROM users WHERE id = 1",
            WriteGateReason::MutatingDml,
        );

        // DDL
        assert_write_gated(
            engine,
            "CREATE TABLE tmp (id INT)",
            WriteGateReason::DdlStatement,
        );
        assert_write_gated(
            engine,
            "ALTER TABLE users ADD COLUMN bio TEXT",
            WriteGateReason::DdlStatement,
        );
        assert_write_gated(engine, "DROP TABLE users", WriteGateReason::DdlStatement);
        assert_write_gated(
            engine,
            "TRUNCATE TABLE users",
            WriteGateReason::DdlStatement,
        );
        assert_write_gated(
            engine,
            "GRANT SELECT ON users TO analyst",
            WriteGateReason::DdlStatement,
        );

        // 複文インジェクション
        assert_write_gated(
            engine,
            "SELECT 1; DROP TABLE users",
            WriteGateReason::MultiStatement,
        );

        // SELECT ... INTO
        assert_write_gated(
            engine,
            "SELECT * INTO backup FROM users",
            WriteGateReason::SelectInto,
        );

        // ロック読取
        assert_write_gated(
            engine,
            "SELECT * FROM users FOR UPDATE",
            WriteGateReason::LockingRead,
        );

        // トランザクション・管理文
        assert_write_gated(engine, "BEGIN", WriteGateReason::AdministrativeOrSideEffect);
        assert_write_gated(
            engine,
            "COMMIT",
            WriteGateReason::AdministrativeOrSideEffect,
        );

        // 構文エラー・空文字（Fail-Closed）
        assert_write_gated(engine, "SELEC * FORM users", WriteGateReason::ParseFailed);
        assert_write_gated(engine, "   ", WriteGateReason::ParseFailed);
        assert_write_gated(engine, "-- comment only", WriteGateReason::ParseFailed);
    }

    // MERGE (PostgreSQL)
    assert_write_gated(
        DbEngineKind::Postgres,
        "MERGE INTO users u USING src s ON u.id = s.id WHEN MATCHED THEN DELETE",
        WriteGateReason::MutatingDml,
    );

    // 更新 CTE (PostgreSQL)
    assert_write_gated(
        DbEngineKind::Postgres,
        "WITH d AS (DELETE FROM users RETURNING *) SELECT * FROM d",
        WriteGateReason::CteWithMutation,
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT * FROM (WITH u AS (UPDATE users SET name = 'x' RETURNING *) SELECT * FROM u) sub",
        WriteGateReason::CteWithMutation,
    );

    // SELECT INTO OUTFILE (MySQL)
    assert_write_gated(
        DbEngineKind::Mysql,
        "SELECT * INTO OUTFILE '/tmp/x' FROM users",
        WriteGateReason::SelectInto,
    );

    // EXPLAIN ANALYZE <更新文> および EXPLAIN ANALYZE SELECT
    assert_write_gated(
        DbEngineKind::Postgres,
        "EXPLAIN ANALYZE DELETE FROM users",
        WriteGateReason::MutatingDml,
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "EXPLAIN ANALYZE SELECT * FROM users",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 副作用関数（スキーマ修飾あり/なし・大文字小文字混在）
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT pg_terminate_backend(123)",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT pg_catalog.PG_TERMINATE_BACKEND(123)",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT setval('users_id_seq', 100)",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Sqlite,
        "SELECT load_extension('evil')",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Mysql,
        "SELECT load_file('/etc/passwd')",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 管理文（SET / ATTACH / VACUUM）
    assert_write_gated(
        DbEngineKind::Postgres,
        "SET statement_timeout = '1s'",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Sqlite,
        "ATTACH DATABASE 'other.db' AS other",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Sqlite,
        "VACUUM",
        WriteGateReason::AdministrativeOrSideEffect,
    );
}

#[test]
fn sql_sha256とヘルパー関数が決定論的に動作する() {
    let h1 = sql_sha256("UPDATE users SET name = 'x' WHERE id = 1");
    let h2 = sql_sha256("UPDATE users SET name = 'x' WHERE id = 1");
    let h3 = sql_sha256("UPDATE users SET name = 'y' WHERE id = 1");
    assert_eq!(h1.len(), 64);
    assert!(
        h1.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(h1, h2);
    assert_ne!(h1, h3);

    assert_eq!(clamp_max_rows(None), 200);
    assert_eq!(clamp_max_rows(Some(0)), 1);
    assert_eq!(clamp_max_rows(Some(50)), 50);
    assert_eq!(clamp_max_rows(Some(5000)), 1000);

    assert_eq!(quote_sqlite_ident("users").unwrap(), "\"users\"");
    assert_eq!(quote_sqlite_ident("my\"table").unwrap(), "\"my\"\"table\"");
    assert!(quote_sqlite_ident("bad\0name").is_err());
}

// ---------------------------------------------------------------------------
// 2. 実 SQLite 対象 DB 統合テスト（スキーマ・読取・切り詰め・型変換）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sqliteスキーマ検査でテーブル_pk_fk_インデックスとフィルタが正確に取得できる() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let service = DbInspectorService::with_secret_store(Arc::new(InMemorySecretStore::new()));

    let full = service
        .inspect_schema(&profile, None, None)
        .await
        .expect("inspect full schema");
    assert_eq!(full.profile_id, profile.profile_id);
    assert_eq!(full.engine, DbEngineKind::Sqlite);
    assert_eq!(full.tables.len(), 2);

    let users = full
        .tables
        .iter()
        .find(|t| t.name == "users")
        .expect("users table");
    let id_col = users.columns.iter().find(|c| c.name == "id").unwrap();
    assert!(id_col.is_primary_key);
    assert!(!id_col.nullable);
    assert!(
        users
            .indexes
            .iter()
            .any(|idx| idx.name == "idx_users_name" && idx.unique && idx.columns == vec!["name"])
    );

    let orders = full
        .tables
        .iter()
        .find(|t| t.name == "orders")
        .expect("orders table");
    assert_eq!(orders.foreign_keys.len(), 1);
    assert_eq!(orders.foreign_keys[0].referenced_table, "users");
    assert_eq!(orders.foreign_keys[0].columns, vec!["user_id"]);
    assert_eq!(orders.foreign_keys[0].referenced_columns, vec!["id"]);

    // table_filter で絞り込み
    let filtered = service
        .inspect_schema(&profile, Some("ord"), None)
        .await
        .expect("inspect filtered schema");
    assert_eq!(filtered.tables.len(), 1);
    assert_eq!(filtered.tables[0].name, "orders");
}

#[tokio::test]
async fn sqlite読取クエリの即時実行_max_rows切り詰め_型変換を検証する() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let service = DbInspectorService::with_secret_store(Arc::new(InMemorySecretStore::new()));

    // max_rows = 2 で 3 件のテーブルを読むと truncated = true になる
    let outcome = service
        .execute_query(
            &profile,
            "SELECT id, name, score, active, raw_blob FROM users ORDER BY id ASC",
            Some(2),
            None,
            None,
            false,
        )
        .await
        .expect("read query succeeds");

    match outcome {
        DbQueryOutcome::Executed {
            columns,
            rows,
            truncated,
            ..
        } => {
            assert!(truncated, "expected truncated=true when rows > max_rows");
            assert_eq!(columns.len(), 5);
            assert_eq!(rows.len(), 2);
            // Row 1: (1, "alice", 98.5, 1, "0xdeadbeef")
            assert_eq!(rows[0][0], json!(1));
            assert_eq!(rows[0][1], json!("alice"));
            assert_eq!(rows[0][2], json!(98.5));
            assert_eq!(rows[0][3], json!(1));
            assert_eq!(rows[0][4], json!("0xdeadbeef"));
            // Row 2: score は NULL
            assert_eq!(rows[1][2], Value::Null);
        }
        other => panic!("expected Executed, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 3. 承認ゲート・ワンタイム消費・再利用拒否・TOCTOU 改ざん拒否・拒否時未実行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn write_gated承認フロー_ワンタイム実行_再利用拒否_toctou改ざん拒否_拒否時未実行を実証する() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let requester = Arc::new(MockApprovalRequester::new(MockApprovalBehavior::Pending));
    let service = DbInspectorService::new(
        Arc::new(InMemorySecretStore::new()),
        None,
        Some(requester.clone()),
    );

    let update_sql = "UPDATE users SET name = 'alice_updated' WHERE id = 1";
    let expected_digest = sql_sha256(update_sql);

    // 1. WriteGated 送信 → ApprovalPending が返り、まだ DB は更新されない
    let pending = service
        .execute_query(&profile, update_sql, None, None, Some("sess-1"), false)
        .await
        .expect("approval pending");

    let attention_id = match pending {
        DbQueryOutcome::ApprovalPending {
            attention_id,
            classification,
            sql_sha256: digest,
        } => {
            assert_eq!(digest, expected_digest);
            assert!(matches!(
                classification,
                SqlClassification::WriteGated {
                    reason: WriteGateReason::MutatingDml,
                    ..
                }
            ));
            attention_id
        }
        other => panic!("expected ApprovalPending, got {other:?}"),
    };

    // 2. 未承認状態での実行は拒否される
    let err_pending = service
        .execute_with_approval(&profile, update_sql, None, None, &attention_id)
        .await
        .expect_err("unapproved execution must fail");
    assert_eq!(err_pending.error_code(), ErrorCode::DbOperationFailed);

    // 3. 承認後に別 SQL へ差し替える TOCTOU 改ざん攻撃は拒否される
    service
        .mark_approval_granted(&attention_id)
        .expect("grant approval");

    let tampered_sql = "DELETE FROM users";
    let err_tampered = service
        .execute_with_approval(&profile, tampered_sql, None, None, &attention_id)
        .await
        .expect_err("tampered SQL must be rejected");
    assert!(err_tampered.to_string().contains("TOCTOU"));

    // 4. 正しい SQL で 1 回だけ実行成功し、行更新が反映される
    let executed = service
        .handle_db_query(
            &profile,
            &DbQueryParams {
                profile_id: profile.profile_id.clone(),
                sql: update_sql.to_owned(),
                max_rows: None,
                lease_token: None,
                approval_attention_id: Some(attention_id.clone()),
            },
            Some("sess-1"),
        )
        .await
        .expect("approved execution succeeds");

    match executed {
        DbQueryOutcome::Executed { rows_affected, .. } => {
            assert_eq!(rows_affected, Some(1));
        }
        other => panic!("expected Executed, got {other:?}"),
    }

    // 5. 同一 attention_id の再利用は拒否される（1 回限り！）
    let err_replay = service
        .execute_with_approval(&profile, update_sql, None, None, &attention_id)
        .await
        .expect_err("replay must be rejected");
    assert!(err_replay.to_string().contains("already been consumed"));

    // 6. Deny 時は未実行のまま行変化ゼロであることを確認
    let delete_sql = "DELETE FROM users WHERE id = 2";
    let pending_deny = service
        .execute_query(&profile, delete_sql, None, None, None, false)
        .await
        .expect("pending for deny");
    let deny_id = match pending_deny {
        DbQueryOutcome::ApprovalPending { attention_id, .. } => attention_id,
        other => panic!("expected ApprovalPending, got {other:?}"),
    };
    service.mark_approval_denied(&deny_id).expect("mark denied");

    let err_denied = service
        .execute_with_approval(&profile, delete_sql, None, None, &deny_id)
        .await
        .expect_err("denied approval must fail");
    assert!(err_denied.to_string().contains("denied"));

    // 実 DB 状態検証: id=1 は 'alice_updated'、id=2 は削除されず残存
    let mut verify_conn = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(profile.sqlite_path.as_deref().unwrap()),
    )
    .await
    .unwrap();
    let name1: String = sqlx::query("SELECT name FROM users WHERE id = 1")
        .fetch_one(&mut verify_conn)
        .await
        .unwrap()
        .get(0);
    assert_eq!(name1, "alice_updated");
    let count: i64 = sqlx::query("SELECT COUNT(*) FROM users")
        .fetch_one(&mut verify_conn)
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 3);
    verify_conn.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// 4. read_only_mode = true プロファイルでの WriteGated 即時拒否
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_only_modeプロファイルでは承認起票せずwrite_gatedを即拒否する() {
    let (_tmp, mut profile) = create_sample_sqlite_db().await;
    profile.read_only_mode = true;

    let requester = Arc::new(MockApprovalRequester::new(
        MockApprovalBehavior::ApproveOnce,
    ));
    let service = DbInspectorService::new(
        Arc::new(InMemorySecretStore::new()),
        None,
        Some(requester.clone()),
    );

    let err = service
        .execute_query(
            &profile,
            "DELETE FROM users WHERE id = 1",
            None,
            None,
            None,
            false,
        )
        .await
        .expect_err("read_only_mode must reject write-gated SQL");
    assert_eq!(err.error_code(), ErrorCode::DbOperationFailed);
    assert_eq!(
        requester.calls(),
        0,
        "approval_requester must not be called when read_only_mode is true"
    );
}

// ---------------------------------------------------------------------------
// 5. ViaSshLease モックトンネル検証
// ---------------------------------------------------------------------------

#[tokio::test]
async fn via_ssh_lease時はlease_token必須で接続後に確実にクローズされる() {
    let (_tmp, mut profile) = create_sample_sqlite_db().await;
    profile.tunnel = DbTunnelConfig::ViaSshLease {
        target_id: "tgt-1".to_owned(),
        os_user: "deploy".to_owned(),
        scope: "*".to_owned(),
        remote_host: "127.0.0.1".to_owned(),
        remote_port: 5432,
    };

    let tunnel = Arc::new(MockTunnelProvider::new());
    let service = DbInspectorService::new(
        Arc::new(InMemorySecretStore::new()),
        Some(tunnel.clone()),
        None,
    );

    // lease_token 欠落時は LeaseFencingRejected で拒否
    let err_missing = service
        .inspect_schema(&profile, None, None)
        .await
        .expect_err("missing lease_token must be rejected");
    assert_eq!(err_missing.error_code(), ErrorCode::LeaseFencingRejected);
    assert_eq!(tunnel.opened(), 0);

    // lease_token 付きならトンネルを開き、操作完了後に確実にクローズする
    let token = LeaseToken {
        lease_id: "lse-42".to_owned(),
        lease_epoch: 7,
    };
    let snap = service
        .inspect_schema(&profile, None, Some(&token))
        .await
        .expect("schema inspect with tunnel succeeds");
    assert_eq!(snap.tables.len(), 2);
    assert_eq!(tunnel.opened(), 1);
    assert!(tunnel.was_closed(), "tunnel handle must be closed after op");
}

// ---------------------------------------------------------------------------
// 6. 内蔵 MCP ツールハンドラ（nexum_db_schema / nexum_db_query）統合テスト
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcpツールハンドラでスキーマ取得_読取即時実行_write承認通過と拒否が動作する() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let resolver = Arc::new(InMemoryDbProfileResolver::new());
    resolver.insert(profile.clone());

    // 定義メタデータ検証
    let defs = DbMcpToolHandler::tool_definitions();
    assert_eq!(defs.len(), 2);
    assert!(DbMcpToolHandler::handles_tool(NEXUM_DB_SCHEMA_TOOL));
    assert!(DbMcpToolHandler::handles_tool(NEXUM_DB_QUERY_TOOL));
    assert!(!DbMcpToolHandler::handles_tool("other_tool"));

    // 承認通過ルート
    let approve_req = Arc::new(MockApprovalRequester::new(
        MockApprovalBehavior::ApproveOnce,
    ));
    let inspector_approve = Arc::new(DbInspectorService::new(
        Arc::new(InMemorySecretStore::new()),
        None,
        Some(approve_req.clone()),
    ));
    let handler_approve = DbMcpToolHandler::new(inspector_approve, resolver.clone());

    // nexum_db_schema
    let schema_resp = handler_approve
        .call_tool(
            NEXUM_DB_SCHEMA_TOOL,
            json!({ "profile_id": profile.profile_id, "table_filter": "users" }),
            Some("sess-mcp-1"),
        )
        .await;
    assert!(!schema_resp.is_error);
    let snap: DbSchemaSnapshot =
        serde_json::from_value(schema_resp.content).expect("deserialize snapshot");
    assert_eq!(snap.tables.len(), 1);
    assert_eq!(snap.tables[0].name, "users");

    // nexum_db_query (ReadOnly → 承認不要で即時実行)
    let read_resp = handler_approve
        .call_tool(
            NEXUM_DB_QUERY_TOOL,
            json!({ "profile_id": profile.profile_id, "sql": "SELECT COUNT(*) AS c FROM users" }),
            Some("sess-mcp-1"),
        )
        .await;
    assert!(!read_resp.is_error);
    assert_eq!(approve_req.calls(), 0);
    let read_outcome: DbQueryOutcome =
        serde_json::from_value(read_resp.content).expect("deserialize outcome");
    match read_outcome {
        DbQueryOutcome::Executed { rows, .. } => assert_eq!(rows[0][0], json!(3)),
        other => panic!("expected Executed, got {other:?}"),
    }

    // nexum_db_query (WriteGated → wait_for_resolution = true で承認通過して実行)
    let write_resp = handler_approve
        .call_tool(
            NEXUM_DB_QUERY_TOOL,
            json!({
                "profile_id": profile.profile_id,
                "sql": "UPDATE users SET score = 100.0 WHERE id = 3"
            }),
            Some("sess-mcp-1"),
        )
        .await;
    assert!(!write_resp.is_error);
    assert_eq!(approve_req.calls(), 1);
    assert!(
        approve_req
            .last_request()
            .expect("recorded request")
            .wait_for_resolution
    );

    // 承認拒否ルート
    let deny_req = Arc::new(MockApprovalRequester::new(MockApprovalBehavior::Deny));
    let inspector_deny = Arc::new(DbInspectorService::new(
        Arc::new(InMemorySecretStore::new()),
        None,
        Some(deny_req),
    ));
    let handler_deny = DbMcpToolHandler::new(inspector_deny, resolver);

    let denied_resp = handler_deny
        .call_tool(
            NEXUM_DB_QUERY_TOOL,
            json!({
                "profile_id": profile.profile_id,
                "sql": "DELETE FROM users WHERE id = 3"
            }),
            Some("sess-mcp-2"),
        )
        .await;
    assert!(denied_resp.is_error);
    assert_eq!(denied_resp.content["denied"], json!(true));
}

// ---------------------------------------------------------------------------
// 7. レビュー指摘回帰テスト（すり抜け 7 経路・AST 判定・並行消費・上限・切り詰め・MCP 厳密化）
// ---------------------------------------------------------------------------

#[test]
fn explain括弧オプションとastすり抜け7経路をすべてwrite_gatedとして検出する() {
    // 1. EXPLAIN (ANALYZE ...) 括弧オプション構文
    for sql in [
        "EXPLAIN (ANALYZE) SELECT * FROM users",
        "EXPLAIN (ANALYZE TRUE) SELECT * FROM users",
        "EXPLAIN (ANALYSE ON) SELECT * FROM users",
        "EXPLAIN (ANALYZE 1) SELECT * FROM users",
        "EXPLAIN (FORMAT JSON, ANALYZE) SELECT * FROM users",
    ] {
        assert_write_gated(
            DbEngineKind::Postgres,
            sql,
            WriteGateReason::AdministrativeOrSideEffect,
        );
    }

    // 明示的な偽値オプションは ReadOnly を維持
    for sql in [
        "EXPLAIN (ANALYZE FALSE) SELECT * FROM users",
        "EXPLAIN (ANALYZE OFF) SELECT * FROM users",
        "EXPLAIN (ANALYZE 0) SELECT * FROM users",
        "EXPLAIN (FORMAT JSON) SELECT * FROM users",
    ] {
        assert_read_only(DbEngineKind::Postgres, sql);
    }

    // 2. IS JSON 内の副作用関数
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT pg_read_file('/etc/passwd') IS JSON",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 3. CompoundFieldAccess (配列添字・スライス) 内の副作用関数
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT (ARRAY[1, 2])[pg_terminate_backend(123)]",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT (ARRAY[1, 2])[1:pg_terminate_backend(123)]",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 4. LIKE ... ESCAPE 内の副作用関数
    assert_write_gated(
        DbEngineKind::Sqlite,
        "SELECT 'a' LIKE 'b' ESCAPE load_extension('evil')",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 5. QualifiedWildcard 式 `(fn(...)).*`（Fail-Closed）および複合フィールドアクセス `(fn(...)).size`
    let qw_cls = classify_sql(
        DbEngineKind::Postgres,
        "SELECT (pg_stat_file('pg_hba.conf')).*",
    );
    assert!(
        matches!(
            qw_cls,
            SqlClassification::WriteGated {
                reason: WriteGateReason::AdministrativeOrSideEffect | WriteGateReason::ParseFailed,
                ..
            }
        ),
        "expected WriteGated for `(pg_stat_file(...)).*`, got {qw_cls:?}"
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT (pg_stat_file('pg_hba.conf')).size",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 6. WindowFrameBound (`ROWS BETWEEN ... PRECEDING`) 内の副作用関数（OVER & NAMED WINDOW）
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT SUM(id) OVER (ORDER BY id ROWS BETWEEN setval('users_id_seq', 1) PRECEDING AND CURRENT ROW) FROM users",
        WriteGateReason::AdministrativeOrSideEffect,
    );
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT SUM(id) OVER w FROM users WINDOW w AS (ORDER BY id ROWS BETWEEN setval('users_id_seq', 1) PRECEDING AND CURRENT ROW)",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 7. XMLTABLE 内の副作用関数
    assert_write_gated(
        DbEngineKind::Postgres,
        "SELECT * FROM XMLTABLE('//row' PASSING query_to_xml('SELECT 1', true, true, '') COLUMNS a text PATH '@a')",
        WriteGateReason::AdministrativeOrSideEffect,
    );

    // 8. SHOW TABLES WHERE 内の副作用関数
    assert_write_gated(
        DbEngineKind::Mysql,
        "SHOW TABLES WHERE load_file('/etc/passwd') IS NOT NULL",
        WriteGateReason::AdministrativeOrSideEffect,
    );
}

#[test]
fn astベースsql_returns_rowsがコメント付きselectと文字列リテラル内returningを正確に判定する() {
    // 先頭ブロックコメント・行コメント付き SELECT は行を返す
    assert!(sql_returns_rows(
        DbEngineKind::Sqlite,
        "/* leading comment */ SELECT id FROM users"
    ));
    assert!(sql_returns_rows(
        DbEngineKind::Postgres,
        "-- line comment\nSELECT 1"
    ));

    // 文字列リテラルに 'not returning yet' を含む UPDATE は行を返さない
    assert!(!sql_returns_rows(
        DbEngineKind::Sqlite,
        "UPDATE users SET name = 'not returning yet' WHERE id = 1"
    ));
    assert!(!sql_returns_rows(
        DbEngineKind::Postgres,
        "UPDATE users SET name = 'not returning yet' WHERE id = 1"
    ));

    // RETURNING 句を持つ DML は行を返す
    assert!(sql_returns_rows(
        DbEngineKind::Postgres,
        "UPDATE users SET name = 'x' WHERE id = 1 RETURNING id"
    ));
    assert!(sql_returns_rows(
        DbEngineKind::Sqlite,
        "INSERT INTO users (id, name) VALUES (10, 'x') RETURNING id"
    ));
    assert!(!sql_returns_rows(
        DbEngineKind::Sqlite,
        "INSERT INTO users (id, name) VALUES (10, 'returning literal')"
    ));
}

#[tokio::test]
async fn 同一attention_idの並行二重消費は1回のみ成功し他方は拒否される() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let requester = Arc::new(MockApprovalRequester::new(MockApprovalBehavior::Pending));
    let service = Arc::new(DbInspectorService::new(
        Arc::new(InMemorySecretStore::new()),
        None,
        Some(requester),
    ));

    let sql = "UPDATE users SET score = score + 1.0 WHERE id = 1";
    let pending = service
        .execute_query(&profile, sql, None, None, None, false)
        .await
        .expect("pending approval");
    let attention_id = match pending {
        DbQueryOutcome::ApprovalPending { attention_id, .. } => attention_id,
        other => panic!("expected ApprovalPending, got {other:?}"),
    };
    service
        .mark_approval_granted(&attention_id)
        .expect("grant approval");

    let (r1, r2) = tokio::join!(
        service.execute_with_approval(&profile, sql, None, None, &attention_id),
        service.execute_with_approval(&profile, sql, None, None, &attention_id),
    );

    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    let err_count = usize::from(r1.is_err()) + usize::from(r2.is_err());
    assert_eq!(ok_count, 1, "exactly one concurrent execution must succeed");
    assert_eq!(err_count, 1, "the second concurrent execution must fail");

    let err = r1.err().or_else(|| r2.err()).unwrap();
    assert!(err.to_string().contains("already been consumed"));
}

#[tokio::test]
async fn 別profile_id流用とread_only_mode切替後のexecute_with_approvalを拒否する() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let requester = Arc::new(MockApprovalRequester::new(MockApprovalBehavior::Pending));
    let service =
        DbInspectorService::new(Arc::new(InMemorySecretStore::new()), None, Some(requester));

    let sql = "UPDATE users SET name = 'not returning yet' WHERE id = 1";
    let pending = service
        .execute_query(&profile, sql, None, None, None, false)
        .await
        .expect("pending approval");
    let attention_id = match pending {
        DbQueryOutcome::ApprovalPending { attention_id, .. } => attention_id,
        other => panic!("expected ApprovalPending, got {other:?}"),
    };
    service
        .mark_approval_granted(&attention_id)
        .expect("grant approval");

    // 別 profile_id への流用は拒否され、トークンは未消費のまま残る
    let mut other_profile = profile.clone();
    other_profile.profile_id = "prof-other-999".to_owned();
    let err_wrong_profile = service
        .execute_with_approval(&other_profile, sql, None, None, &attention_id)
        .await
        .expect_err("wrong profile_id must be rejected");
    assert!(
        err_wrong_profile
            .to_string()
            .contains("does not match the requested profile_id")
    );

    // read_only_mode = true のプロファイルでは execute_with_approval も即拒否
    let mut ro_profile = profile.clone();
    ro_profile.read_only_mode = true;
    let err_ro = service
        .execute_with_approval(&ro_profile, sql, None, None, &attention_id)
        .await
        .expect_err("read_only_mode must reject execute_with_approval");
    assert!(err_ro.to_string().contains("read-only mode"));

    // 正規プロファイルで実行すると 'not returning yet' UPDATE でも rows_affected = Some(1) が返る
    let outcome = service
        .execute_with_approval(&profile, sql, None, None, &attention_id)
        .await
        .expect("legitimate approved update succeeds");
    match outcome {
        DbQueryOutcome::Executed { rows_affected, .. } => assert_eq!(rows_affected, Some(1)),
        other => panic!("expected Executed, got {other:?}"),
    }
}

#[tokio::test]
async fn pending_approvalsは未解決エントリ蓄積時もハード上限を厳守する() {
    let (_tmp, profile) = create_sample_sqlite_db().await;
    let requester = Arc::new(MockApprovalRequester::new(MockApprovalBehavior::Pending));
    let service =
        DbInspectorService::new(Arc::new(InMemorySecretStore::new()), None, Some(requester));

    let total = MAX_PENDING_APPROVALS + 25;
    let mut last_id = String::new();
    for i in 0..total {
        let sql = format!("UPDATE users SET score = {i} WHERE id = 1");
        let outcome = service
            .execute_query(&profile, &sql, None, None, None, false)
            .await
            .expect("register pending approval");
        if let DbQueryOutcome::ApprovalPending { attention_id, .. } = outcome {
            last_id = attention_id;
        }
        assert!(
            service.pending_approval_count() <= MAX_PENDING_APPROVALS,
            "pending_approvals exceeded hard cap at iteration {i}"
        );
    }

    assert_eq!(service.pending_approval_count(), MAX_PENDING_APPROVALS);
    assert!(
        service.get_approval_entry(&last_id).is_some(),
        "newest approval entry must be retained"
    );
}

#[tokio::test]
async fn 単一巨大テキストセルと2mibペイロード上限の切り詰めが安全に発火する() {
    let (file, profile) = create_sample_sqlite_db().await;
    let path_str = file.path().to_string_lossy().to_string();

    let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path_str))
        .await
        .expect("connect temp sqlite");
    sqlx::query("CREATE TABLE big_texts (id INTEGER PRIMARY KEY, body TEXT NOT NULL);")
        .execute(&mut conn)
        .await
        .expect("create big_texts");

    // 1. 単一セル > 256 KiB（マルチバイト UTF-8 文字を含む）
    let huge_multibyte = "あ".repeat(100_000); // 300,000 bytes
    sqlx::query("INSERT INTO big_texts (id, body) VALUES (1, ?1)")
        .bind(&huge_multibyte)
        .execute(&mut conn)
        .await
        .expect("insert huge cell");

    // 2. 複数行合計 > 2 MiB（各行 200 KiB × 14 行 = 2.8 MiB）
    let chunk_200k = "x".repeat(200 * 1024);
    for id in 2..=15 {
        sqlx::query("INSERT INTO big_texts (id, body) VALUES (?1, ?2)")
            .bind(id)
            .bind(&chunk_200k)
            .execute(&mut conn)
            .await
            .expect("insert 200k row");
    }
    conn.close().await.expect("close conn");

    let service = DbInspectorService::with_secret_store(Arc::new(InMemorySecretStore::new()));

    // 単一巨大セルの UTF-8 境界切り詰め + truncated: true
    let single_outcome = service
        .execute_query(
            &profile,
            "/* comment */ SELECT body FROM big_texts WHERE id = 1",
            Some(10),
            None,
            None,
            false,
        )
        .await
        .expect("query huge cell");
    match single_outcome {
        DbQueryOutcome::Executed {
            rows, truncated, ..
        } => {
            assert!(
                truncated,
                "single >256 KiB TEXT cell must set truncated=true"
            );
            assert_eq!(rows.len(), 1);
            let preview = rows[0][0].as_str().expect("string cell");
            assert!(preview.ends_with("300000 bytes)"));
            assert!(preview.len() < 300_000);
        }
        other => panic!("expected Executed, got {other:?}"),
    }

    // 2 MiB ペイロード上限での行切り詰め
    let multi_outcome = service
        .execute_query(
            &profile,
            "SELECT id, body FROM big_texts WHERE id >= 2 ORDER BY id ASC",
            Some(100),
            None,
            None,
            false,
        )
        .await
        .expect("query multi 200k rows");
    match multi_outcome {
        DbQueryOutcome::Executed {
            rows, truncated, ..
        } => {
            assert!(truncated, "payload > 2 MiB must trigger truncation");
            assert!(
                rows.len() < 14 && !rows.is_empty(),
                "expected partial rows due to 2 MiB cap, got {}",
                rows.len()
            );
        }
        other => panic!("expected Executed, got {other:?}"),
    }
}

struct NonLoopbackTunnelProvider {
    closed_flag: Arc<AtomicBool>,
}

impl FencedTunnelProvider for NonLoopbackTunnelProvider {
    fn open_loopback_forward<'a>(
        &'a self,
        _target_id: &'a str,
        _os_user: &'a str,
        _scope: &'a str,
        _token: &'a LeaseToken,
        _remote_host: &'a str,
        _remote_port: u16,
    ) -> BoxFuture<'a, Result<LoopbackForwardHandle, DriverError>> {
        let closed_flag = Arc::clone(&self.closed_flag);
        Box::pin(async move {
            let addr: SocketAddr = "192.0.2.10:5432".parse().expect("valid non-loopback addr");
            Ok(LoopbackForwardHandle::new(
                addr,
                Some(Box::new(move || {
                    closed_flag.store(true, Ordering::SeqCst);
                })),
            ))
        })
    }
}

#[tokio::test]
async fn 非loopbackトンネルアドレスを即クローズ拒否しmcp未知フィールドを拒否する() {
    let (_tmp, mut profile) = create_sample_sqlite_db().await;
    profile.tunnel = DbTunnelConfig::ViaSshLease {
        target_id: "tgt-bad".to_owned(),
        os_user: "deploy".to_owned(),
        scope: "*".to_owned(),
        remote_host: "127.0.0.1".to_owned(),
        remote_port: 5432,
    };

    let closed_flag = Arc::new(AtomicBool::new(false));
    let bad_tunnel = Arc::new(NonLoopbackTunnelProvider {
        closed_flag: Arc::clone(&closed_flag),
    });
    let service =
        DbInspectorService::new(Arc::new(InMemorySecretStore::new()), Some(bad_tunnel), None);
    let token = LeaseToken {
        lease_id: "lse-bad".to_owned(),
        lease_epoch: 1,
    };

    let err = service
        .inspect_schema(&profile, None, Some(&token))
        .await
        .expect_err("non-loopback tunnel must be rejected");
    assert_eq!(err.error_code(), ErrorCode::RemoteConnectionFailed);
    assert!(
        closed_flag.load(Ordering::SeqCst),
        "non-loopback tunnel handle must be closed immediately"
    );

    // MCP ツールの未知フィールド拒否（#[serde(deny_unknown_fields)]）
    let resolver = Arc::new(InMemoryDbProfileResolver::new());
    let handler = DbMcpToolHandler::new(Arc::new(service), resolver);
    let unknown_schema = handler
        .call_tool(
            NEXUM_DB_SCHEMA_TOOL,
            json!({ "profile_id": "p1", "unexpected": 123 }),
            None,
        )
        .await;
    assert!(unknown_schema.is_error);
    assert_eq!(
        unknown_schema.content["code"],
        json!(ErrorCode::InvalidParams)
    );

    let unknown_query = handler
        .call_tool(
            NEXUM_DB_QUERY_TOOL,
            json!({ "profile_id": "p1", "sql": "SELECT 1", "extra_field": true }),
            None,
        )
        .await;
    assert!(unknown_query.is_error);
    assert_eq!(
        unknown_query.content["code"],
        json!(ErrorCode::InvalidParams)
    );
    assert_eq!(unknown_query.content["denied"], json!(false));
}
