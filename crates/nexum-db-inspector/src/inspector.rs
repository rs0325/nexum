//! 対象 DB 接続・スキーマインスペクタ・TOCTOU 防止付き承認ゲートクエリ実行器。
//!
//! - SQLite / PostgreSQL / MySQL に対応（`sqlx` + `tls-native-tls`）。
//! - `DbTunnelConfig::ViaSshLease` 指定時は `FencedTunnelProvider` 経由で一時 Loopback フォワードを開き、
//!   操作終了またはエラー時に必ずクローズする。
//! - `WriteGated` SQL は `profile.read_only_mode` で即拒否し、許可プロファイルでも
//!   `SqlApprovalRequester` + ワンタイム `sql_sha256` 承認台帳を経由しない限り実行しない。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use nexum_contracts::{
    DbColumnInfo, DbEngineKind, DbForeignKeyInfo, DbIndexInfo, DbProfileRecord, DbQueryOutcome,
    DbQueryParams, DbSchemaSnapshot, DbTableSchema, DbTunnelConfig, ErrorCode, LeaseToken,
    SqlClassification,
};
use nexum_core::driver::DriverError;
use nexum_core::lease::{
    FencedTunnelProvider, LoopbackForwardHandle, SqlApprovalDecision, SqlApprovalRequest,
    SqlApprovalRequester,
};
use nexum_core::secrets::{SecretStore, SecretString};
use serde_json::Value;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteRow};
use sqlx::{AssertSqlSafe, Column, Connection, Row, TypeInfo, ValueRef};

use crate::classifier::{classify_sql, sql_returns_rows, sql_sha256};

/// `max_rows` 未指定時の既定行数上限。
pub const DEFAULT_MAX_ROWS: u32 = 200;

/// `max_rows` の最大許容行数上限。
pub const MAX_ROWS_LIMIT: u32 = 1000;

/// クエリ結果 JSON ペイロードの合計バイト上限（2 MiB）。
pub const MAX_RESULT_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

/// 承認台帳のインメモリ保持ハード上限。
pub const MAX_PENDING_APPROVALS: usize = 4096;

/// 未消費承認エントリの TTL（30 分）。
const APPROVAL_TTL_MS: u64 = 30 * 60 * 1000;

/// BLOB カラムの 16 進プレビュー最大バイト長。
const MAX_BLOB_PREVIEW_BYTES: usize = 128;

/// 単一テキストセルの最大バイト長（256 KiB、UTF-8 文字境界で安全に切り詰め）。
const MAX_TEXT_CELL_BYTES: usize = 256 * 1024;

/// 承認拒否エラー識別プレフィックス（DB 側の `"permission denied"` 等と厳密分離する）。
pub(crate) const APPROVAL_DENIED_PREFIX: &str = "SQL_APPROVAL_DENIED:";

/// ワンタイム SQL 承認台帳エントリ（TOCTOU 改ざん・再利用防止）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSqlApproval {
    pub attention_id: String,
    pub profile_id: String,
    pub sql_sha256: String,
    pub approved: bool,
    pub consumed: bool,
    pub denied: bool,
    pub created_at_ms: u64,
}

struct QueryExecContext<'a> {
    sql: &'a str,
    limit: usize,
    read_only_hint: bool,
    started: Instant,
}

/// 対象 DB インスペクタおよび承認ゲート付きクエリ実行サービス。
pub struct DbInspectorService {
    secret_store: Arc<dyn SecretStore>,
    tunnel_provider: Option<Arc<dyn FencedTunnelProvider>>,
    approval_requester: Option<Arc<dyn SqlApprovalRequester>>,
    pending_approvals: Mutex<HashMap<String, PendingSqlApproval>>,
}

impl fmt::Debug for DbInspectorService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pending_count = self.pending_approvals.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("DbInspectorService")
            .field("has_tunnel_provider", &self.tunnel_provider.is_some())
            .field("has_approval_requester", &self.approval_requester.is_some())
            .field("pending_approval_count", &pending_count)
            .finish()
    }
}

impl DbInspectorService {
    /// すべての依存を受け取って `DbInspectorService` を生成する。
    pub fn new(
        secret_store: Arc<dyn SecretStore>,
        tunnel_provider: Option<Arc<dyn FencedTunnelProvider>>,
        approval_requester: Option<Arc<dyn SqlApprovalRequester>>,
    ) -> Self {
        Self {
            secret_store,
            tunnel_provider,
            approval_requester,
            pending_approvals: Mutex::new(HashMap::new()),
        }
    }

    /// `SecretStore` のみで最小構成の `DbInspectorService` を生成する。
    pub fn with_secret_store(secret_store: Arc<dyn SecretStore>) -> Self {
        Self::new(secret_store, None, None)
    }

    /// トンネルプロバイダを設定するビルダーメソッド。
    pub fn with_tunnel_provider(mut self, provider: Arc<dyn FencedTunnelProvider>) -> Self {
        self.tunnel_provider = Some(provider);
        self
    }

    /// SQL 承認リクエスタを設定するビルダーメソッド。
    pub fn with_approval_requester(mut self, requester: Arc<dyn SqlApprovalRequester>) -> Self {
        self.approval_requester = Some(requester);
        self
    }

    /// 指定 `attention_id` の承認エントリを「承認済み（1 回限り実行可能）」へ遷移させる。
    pub fn mark_approval_granted(&self, attention_id: &str) -> Result<(), DriverError> {
        let mut guard = self
            .pending_approvals
            .lock()
            .map_err(|_| DriverError::Internal("approval ledger lock poisoned".to_owned()))?;
        let entry = guard
            .get_mut(attention_id)
            .ok_or_else(|| DriverError::Coded {
                code: ErrorCode::NotFound,
                message: format!("SQL approval entry not found: {attention_id}"),
            })?;
        if entry.consumed {
            return Err(DriverError::Coded {
                code: ErrorCode::Conflict,
                message: format!("SQL approval entry already consumed: {attention_id}"),
            });
        }
        if entry.denied {
            return Err(DriverError::Coded {
                code: ErrorCode::Conflict,
                message: format!("SQL approval entry already denied: {attention_id}"),
            });
        }
        entry.approved = true;
        Ok(())
    }

    /// 指定 `attention_id` の承認エントリを「拒否済み」へ遷移させる。
    pub fn mark_approval_denied(&self, attention_id: &str) -> Result<(), DriverError> {
        let mut guard = self
            .pending_approvals
            .lock()
            .map_err(|_| DriverError::Internal("approval ledger lock poisoned".to_owned()))?;
        let entry = guard
            .get_mut(attention_id)
            .ok_or_else(|| DriverError::Coded {
                code: ErrorCode::NotFound,
                message: format!("SQL approval entry not found: {attention_id}"),
            })?;
        if entry.consumed {
            return Err(DriverError::Coded {
                code: ErrorCode::Conflict,
                message: format!("SQL approval entry already consumed: {attention_id}"),
            });
        }
        entry.approved = false;
        entry.denied = true;
        Ok(())
    }

    /// 承認台帳の現在状態を参照する（テスト・監査用）。
    pub fn get_approval_entry(&self, attention_id: &str) -> Option<PendingSqlApproval> {
        self.pending_approvals
            .lock()
            .ok()
            .and_then(|guard| guard.get(attention_id).cloned())
    }

    /// 承認台帳の現在エントリ数を返す（テスト・監査用）。
    pub fn pending_approval_count(&self) -> usize {
        self.pending_approvals
            .lock()
            .map(|guard| guard.len())
            .unwrap_or(0)
    }

    /// `db.query` RPC 向けの統合ディスパッチ。
    ///
    /// `params.approval_attention_id` が指定されている場合は承認消費ルート、
    /// 未指定の場合は通常ルート（`wait_for_resolution = false`）を実行する。
    pub async fn handle_db_query(
        &self,
        profile: &DbProfileRecord,
        params: &DbQueryParams,
        session_id: Option<&str>,
    ) -> Result<DbQueryOutcome, DriverError> {
        if let Some(attention_id) = params.approval_attention_id.as_deref() {
            self.execute_with_approval(
                profile,
                &params.sql,
                params.max_rows,
                params.lease_token.as_ref(),
                attention_id,
            )
            .await
        } else {
            self.execute_query(
                profile,
                &params.sql,
                params.max_rows,
                params.lease_token.as_ref(),
                session_id,
                false,
            )
            .await
        }
    }

    /// 対象 DB のスキーマ情報（テーブル・カラム・PK・FK・インデックス）を取得する。
    pub async fn inspect_schema(
        &self,
        profile: &DbProfileRecord,
        table_filter: Option<&str>,
        lease_token: Option<&LeaseToken>,
    ) -> Result<DbSchemaSnapshot, DriverError> {
        let password = self.resolve_password(profile)?;
        let tunnel_handle = self.open_tunnel_if_needed(profile, lease_token).await?;

        let result = match profile.engine {
            DbEngineKind::Sqlite => self.inspect_sqlite_schema(profile, table_filter).await,
            DbEngineKind::Postgres => {
                self.inspect_postgres_schema(
                    profile,
                    table_filter,
                    tunnel_handle.as_ref(),
                    password.as_ref(),
                )
                .await
            }
            DbEngineKind::Mysql => {
                self.inspect_mysql_schema(
                    profile,
                    table_filter,
                    tunnel_handle.as_ref(),
                    password.as_ref(),
                )
                .await
            }
        };

        if let Some(handle) = tunnel_handle {
            handle.close();
        }

        result
    }

    /// SQL を厳密分類した上で実行する（`WriteGated` の場合は承認ゲートを通過させる）。
    pub async fn execute_query(
        &self,
        profile: &DbProfileRecord,
        sql: &str,
        max_rows: Option<u32>,
        lease_token: Option<&LeaseToken>,
        session_id: Option<&str>,
        wait_for_resolution: bool,
    ) -> Result<DbQueryOutcome, DriverError> {
        let classification = classify_sql(profile.engine, sql);
        match classification {
            SqlClassification::ReadOnly { .. } => {
                self.run_raw_query(profile, sql, max_rows, lease_token, true)
                    .await
            }
            SqlClassification::WriteGated { .. } => {
                if profile.read_only_mode {
                    return Err(DriverError::Coded {
                        code: ErrorCode::DbOperationFailed,
                        message: format!(
                            "profile '{}' is configured in read-only mode; write-gated SQL is rejected",
                            profile.name
                        ),
                    });
                }

                let requester = self.approval_requester.as_ref().ok_or_else(|| {
                    DriverError::Coded {
                        code: ErrorCode::DbOperationFailed,
                        message: "SQL approval requester is not configured; write-gated SQL cannot be executed".to_owned(),
                    }
                })?;

                let digest = sql_sha256(sql);
                let request = SqlApprovalRequest {
                    workspace_id: profile.workspace_id.clone(),
                    session_id: session_id.map(str::to_owned),
                    profile_id: profile.profile_id.clone(),
                    profile_name: profile.name.clone(),
                    sql: sql.to_owned(),
                    sql_sha256: digest.clone(),
                    classification: classification.clone(),
                    wait_for_resolution,
                };

                let decision = requester.request_sql_approval(request).await?;
                match decision {
                    SqlApprovalDecision::Pending { attention_id } => {
                        self.register_approval_entry(PendingSqlApproval {
                            attention_id: attention_id.clone(),
                            profile_id: profile.profile_id.clone(),
                            sql_sha256: digest.clone(),
                            approved: false,
                            consumed: false,
                            denied: false,
                            created_at_ms: now_epoch_ms(),
                        })?;
                        Ok(DbQueryOutcome::ApprovalPending {
                            attention_id,
                            classification,
                            sql_sha256: digest,
                        })
                    }
                    SqlApprovalDecision::ApprovedOnce { attention_id } => {
                        self.register_approval_entry(PendingSqlApproval {
                            attention_id,
                            profile_id: profile.profile_id.clone(),
                            sql_sha256: digest,
                            approved: true,
                            consumed: true,
                            denied: false,
                            created_at_ms: now_epoch_ms(),
                        })?;
                        self.run_raw_query(profile, sql, max_rows, lease_token, false)
                            .await
                    }
                    SqlApprovalDecision::Denied { reason } => Err(DriverError::Coded {
                        code: ErrorCode::DbOperationFailed,
                        message: format!(
                            "{APPROVAL_DENIED_PREFIX} write-gated SQL execution was denied: {}",
                            reason.unwrap_or_else(|| "operator denied".to_owned())
                        ),
                    }),
                }
            }
        }
    }

    /// 承認済みワンタイムトークン（`approval_attention_id`）を原子消費して SQL を 1 回限り実行する。
    ///
    /// `(attention_id, profile_id, sql_sha256)` の完全一致および `approved == true && !consumed && !denied`
    /// を検証し、再利用や承認後 SQL 改ざん（TOCTOU）を確実に拒否する。
    pub async fn execute_with_approval(
        &self,
        profile: &DbProfileRecord,
        sql: &str,
        max_rows: Option<u32>,
        lease_token: Option<&LeaseToken>,
        approval_attention_id: &str,
    ) -> Result<DbQueryOutcome, DriverError> {
        if profile.read_only_mode {
            return Err(DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!(
                    "profile '{}' is configured in read-only mode; write-gated SQL is rejected",
                    profile.name
                ),
            });
        }

        let digest = sql_sha256(sql);
        self.consume_approval(approval_attention_id, &profile.profile_id, &digest)?;
        self.run_raw_query(profile, sql, max_rows, lease_token, false)
            .await
    }

    fn register_approval_entry(&self, entry: PendingSqlApproval) -> Result<(), DriverError> {
        let mut guard = self
            .pending_approvals
            .lock()
            .map_err(|_| DriverError::Internal("approval ledger lock poisoned".to_owned()))?;
        let now = now_epoch_ms();
        if guard.len() >= MAX_PENDING_APPROVALS {
            guard.retain(|_, v| {
                !v.consumed && !v.denied && now.saturating_sub(v.created_at_ms) <= APPROVAL_TTL_MS
            });
            while guard.len() >= MAX_PENDING_APPROVALS {
                let oldest_key = guard
                    .iter()
                    .min_by_key(|(_, v)| v.created_at_ms)
                    .map(|(k, _)| k.clone());
                let Some(key) = oldest_key else {
                    break;
                };
                guard.remove(&key);
            }
        }
        guard.insert(entry.attention_id.clone(), entry);
        Ok(())
    }

    fn consume_approval(
        &self,
        attention_id: &str,
        profile_id: &str,
        digest: &str,
    ) -> Result<(), DriverError> {
        let mut guard = self
            .pending_approvals
            .lock()
            .map_err(|_| DriverError::Internal("approval ledger lock poisoned".to_owned()))?;
        let entry = guard
            .get_mut(attention_id)
            .ok_or_else(|| DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!("SQL approval token not found: {attention_id}"),
            })?;

        if entry.consumed {
            return Err(DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!(
                    "SQL approval token has already been consumed (one-time use only): {attention_id}"
                ),
            });
        }
        if entry.denied {
            return Err(DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!(
                    "{APPROVAL_DENIED_PREFIX} SQL approval token was denied: {attention_id}"
                ),
            });
        }
        if !entry.approved {
            return Err(DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!("SQL approval token is still pending approval: {attention_id}"),
            });
        }
        if entry.profile_id != profile_id {
            return Err(DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: "SQL approval token does not match the requested profile_id".to_owned(),
            });
        }
        if entry.sql_sha256 != digest {
            return Err(DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: "SQL digest mismatch (TOCTOU protection: SQL was modified after approval)"
                    .to_owned(),
            });
        }

        entry.consumed = true;
        Ok(())
    }

    async fn open_tunnel_if_needed(
        &self,
        profile: &DbProfileRecord,
        lease_token: Option<&LeaseToken>,
    ) -> Result<Option<LoopbackForwardHandle>, DriverError> {
        match &profile.tunnel {
            DbTunnelConfig::Direct => Ok(None),
            DbTunnelConfig::ViaSshLease {
                target_id,
                os_user,
                scope,
                remote_host,
                remote_port,
            } => {
                let token = lease_token.ok_or_else(|| DriverError::Coded {
                    code: ErrorCode::LeaseFencingRejected,
                    message: "lease_token is required for ViaSshLease DB profile".to_owned(),
                })?;
                let provider = self
                    .tunnel_provider
                    .as_ref()
                    .ok_or_else(|| DriverError::Coded {
                        code: ErrorCode::RemoteConnectionFailed,
                        message: "SSH tunnel provider is not configured".to_owned(),
                    })?;
                let handle = provider
                    .open_loopback_forward(
                        target_id,
                        os_user,
                        scope,
                        token,
                        remote_host,
                        *remote_port,
                    )
                    .await?;
                if !handle.local_addr.ip().is_loopback() {
                    handle.close();
                    return Err(DriverError::Coded {
                        code: ErrorCode::RemoteConnectionFailed,
                        message: "SSH tunnel returned non-loopback local address".to_owned(),
                    });
                }
                Ok(Some(handle))
            }
        }
    }

    fn resolve_password(
        &self,
        profile: &DbProfileRecord,
    ) -> Result<Option<SecretString>, DriverError> {
        let Some(keyring_ref) = profile.password_keyring_ref.as_deref() else {
            return Ok(None);
        };
        if keyring_ref.trim().is_empty() {
            return Ok(None);
        }
        self.secret_store
            .get_provider_key(keyring_ref)
            .map_err(|err| DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!("failed to resolve DB password from secret store: {err}"),
            })
    }

    async fn run_raw_query(
        &self,
        profile: &DbProfileRecord,
        sql: &str,
        max_rows: Option<u32>,
        lease_token: Option<&LeaseToken>,
        read_only_hint: bool,
    ) -> Result<DbQueryOutcome, DriverError> {
        let limit = clamp_max_rows(max_rows);
        let password = self.resolve_password(profile)?;
        let tunnel_handle = self.open_tunnel_if_needed(profile, lease_token).await?;

        let ctx = QueryExecContext {
            sql,
            limit,
            read_only_hint,
            started: Instant::now(),
        };
        let result = match profile.engine {
            DbEngineKind::Sqlite => self.execute_sqlite_query(profile, &ctx).await,
            DbEngineKind::Postgres => {
                self.execute_postgres_query(
                    profile,
                    &ctx,
                    tunnel_handle.as_ref(),
                    password.as_ref(),
                )
                .await
            }
            DbEngineKind::Mysql => {
                self.execute_mysql_query(profile, &ctx, tunnel_handle.as_ref(), password.as_ref())
                    .await
            }
        };

        if let Some(handle) = tunnel_handle {
            handle.close();
        }

        result
    }

    // -----------------------------------------------------------------------
    // SQLite 実装
    // -----------------------------------------------------------------------

    async fn connect_sqlite(
        &self,
        profile: &DbProfileRecord,
        read_only: bool,
    ) -> Result<SqliteConnection, DriverError> {
        let path = profile
            .sqlite_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| DriverError::Coded {
                code: ErrorCode::InvalidParams,
                message: "sqlite_path is required for SQLite DB profile".to_owned(),
            })?;

        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .read_only(read_only);

        SqliteConnection::connect_with(&opts)
            .await
            .map_err(|err| DriverError::Coded {
                code: ErrorCode::DbOperationFailed,
                message: format!("failed to connect SQLite database: {err}"),
            })
    }

    async fn inspect_sqlite_schema(
        &self,
        profile: &DbProfileRecord,
        table_filter: Option<&str>,
    ) -> Result<DbSchemaSnapshot, DriverError> {
        let mut conn = self.connect_sqlite(profile, true).await?;

        let table_rows = sqlx::query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name ASC",
        )
        .fetch_all(&mut conn)
        .await
        .map_err(|err| map_sqlx_error("failed to list SQLite tables", &err, None))?;

        let mut tables = Vec::new();
        for row in table_rows {
            let table_name: String = row.try_get(0).unwrap_or_default();
            if !matches_table_filter(&table_name, table_filter) {
                continue;
            }
            let quoted = quote_sqlite_ident(&table_name)?;

            // カラム一覧（PK 含む）
            let pragma_cols = format!("PRAGMA table_info({quoted})");
            let col_rows = sqlx::query(AssertSqlSafe(pragma_cols))
                .fetch_all(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("failed to inspect SQLite columns", &err, None))?;

            let mut columns = Vec::with_capacity(col_rows.len());
            for cr in col_rows {
                let name: String = cr.try_get("name").unwrap_or_default();
                let data_type: String = cr.try_get("type").unwrap_or_default();
                let notnull: i64 = cr.try_get("notnull").unwrap_or(0);
                let default_expr: Option<String> = cr.try_get("dflt_value").ok().flatten();
                let pk: i64 = cr.try_get("pk").unwrap_or(0);
                columns.push(DbColumnInfo {
                    name,
                    data_type,
                    nullable: notnull == 0,
                    is_primary_key: pk > 0,
                    default_expr,
                });
            }

            // 外部キー一覧
            let pragma_fks = format!("PRAGMA foreign_key_list({quoted})");
            let fk_rows = sqlx::query(AssertSqlSafe(pragma_fks))
                .fetch_all(&mut conn)
                .await
                .map_err(|err| {
                    map_sqlx_error("failed to inspect SQLite foreign keys", &err, None)
                })?;

            type SqliteFkEntry = (String, Vec<(i64, String, String)>);
            let mut fk_map: HashMap<i64, SqliteFkEntry> = HashMap::new();
            for fr in fk_rows {
                let id: i64 = fr.try_get("id").unwrap_or(0);
                let seq: i64 = fr.try_get("seq").unwrap_or(0);
                let ref_table: String = fr.try_get("table").unwrap_or_default();
                let from_col: String = fr.try_get("from").unwrap_or_default();
                let to_col: String = fr
                    .try_get::<Option<String>, _>("to")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                fk_map
                    .entry(id)
                    .or_insert_with(|| (ref_table, Vec::new()))
                    .1
                    .push((seq, from_col, to_col));
            }
            let mut fk_ids: Vec<i64> = fk_map.keys().copied().collect();
            fk_ids.sort_unstable();
            let mut foreign_keys = Vec::with_capacity(fk_ids.len());
            for id in fk_ids {
                if let Some((ref_table, mut pairs)) = fk_map.remove(&id) {
                    pairs.sort_by_key(|(seq, _, _)| *seq);
                    let cols = pairs.iter().map(|(_, f, _)| f.clone()).collect();
                    let ref_cols = pairs.iter().map(|(_, _, t)| t.clone()).collect();
                    foreign_keys.push(DbForeignKeyInfo {
                        name: None,
                        columns: cols,
                        referenced_table: ref_table,
                        referenced_columns: ref_cols,
                    });
                }
            }

            // インデックス一覧
            let pragma_idxs = format!("PRAGMA index_list({quoted})");
            let idx_rows = sqlx::query(AssertSqlSafe(pragma_idxs))
                .fetch_all(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("failed to inspect SQLite indexes", &err, None))?;

            let mut indexes = Vec::with_capacity(idx_rows.len());
            for ir in idx_rows {
                let idx_name: String = ir.try_get("name").unwrap_or_default();
                let unique: i64 = ir.try_get("unique").unwrap_or(0);
                let quoted_idx = quote_sqlite_ident(&idx_name)?;
                let pragma_idx_info = format!("PRAGMA index_info({quoted_idx})");
                let info_rows = sqlx::query(AssertSqlSafe(pragma_idx_info))
                    .fetch_all(&mut conn)
                    .await
                    .map_err(|err| {
                        map_sqlx_error("failed to inspect SQLite index columns", &err, None)
                    })?;
                let mut idx_cols = Vec::with_capacity(info_rows.len());
                for iir in info_rows {
                    if let Ok(Some(col_name)) = iir.try_get::<Option<String>, _>("name") {
                        idx_cols.push(col_name);
                    }
                }
                indexes.push(DbIndexInfo {
                    name: idx_name,
                    columns: idx_cols,
                    unique: unique != 0,
                });
            }

            tables.push(DbTableSchema {
                schema: Some("main".to_owned()),
                name: table_name,
                columns,
                foreign_keys,
                indexes,
            });
        }

        let _ = conn.close().await;

        Ok(DbSchemaSnapshot {
            profile_id: profile.profile_id.clone(),
            engine: DbEngineKind::Sqlite,
            tables,
            inspected_at_ms: now_epoch_ms(),
        })
    }

    async fn execute_sqlite_query(
        &self,
        profile: &DbProfileRecord,
        ctx: &QueryExecContext<'_>,
    ) -> Result<DbQueryOutcome, DriverError> {
        let mut conn = self
            .connect_sqlite(profile, ctx.read_only_hint || profile.read_only_mode)
            .await?;

        let outcome = if ctx.read_only_hint || sql_returns_rows(profile.engine, ctx.sql) {
            let fetched = sqlx::query(AssertSqlSafe(ctx.sql.to_owned()))
                .fetch_all(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("SQLite query failed", &err, None))?;
            collect_rows_with_limits(
                &fetched,
                ctx.limit,
                sqlite_row_columns,
                sqlite_row_to_values,
                ctx.started,
            )
        } else {
            let done = sqlx::query(AssertSqlSafe(ctx.sql.to_owned()))
                .execute(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("SQLite statement failed", &err, None))?;
            DbQueryOutcome::Executed {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: Some(done.rows_affected()),
                truncated: false,
                elapsed_ms: ctx.started.elapsed().as_millis() as u64,
            }
        };

        let _ = conn.close().await;
        Ok(outcome)
    }

    // -----------------------------------------------------------------------
    // PostgreSQL 実装
    // -----------------------------------------------------------------------

    async fn connect_postgres(
        &self,
        profile: &DbProfileRecord,
        tunnel_handle: Option<&LoopbackForwardHandle>,
        password: Option<&SecretString>,
    ) -> Result<PgConnection, DriverError> {
        let (host, port) = resolve_host_port(profile, tunnel_handle, 5432);
        let mut opts = PgConnectOptions::new()
            .host(&host)
            .port(port)
            .database(&profile.database_name);
        if let Some(user) = profile.username.as_deref().filter(|s| !s.is_empty()) {
            opts = opts.username(user);
        }
        if let Some(pw) = password {
            opts = opts.password(pw.expose_secret());
        }

        PgConnection::connect_with(&opts)
            .await
            .map_err(|err| map_sqlx_error("failed to connect PostgreSQL database", &err, password))
    }

    async fn inspect_postgres_schema(
        &self,
        profile: &DbProfileRecord,
        table_filter: Option<&str>,
        tunnel_handle: Option<&LoopbackForwardHandle>,
        password: Option<&SecretString>,
    ) -> Result<DbSchemaSnapshot, DriverError> {
        let mut conn = self
            .connect_postgres(profile, tunnel_handle, password)
            .await?;

        let table_rows = sqlx::query(
            "SELECT table_schema, table_name \
             FROM information_schema.tables \
             WHERE table_type = 'BASE TABLE' \
               AND table_schema NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY table_schema ASC, table_name ASC",
        )
        .fetch_all(&mut conn)
        .await
        .map_err(|err| map_sqlx_error("failed to list PostgreSQL tables", &err, password))?;

        let mut tables = Vec::new();
        for tr in table_rows {
            let schema_name: String = tr.try_get(0).unwrap_or_default();
            let table_name: String = tr.try_get(1).unwrap_or_default();
            if !matches_table_filter(&table_name, table_filter) {
                continue;
            }

            // PK カラムセット
            let pk_rows = sqlx::query(
                "SELECT kcu.column_name \
                 FROM information_schema.table_constraints tc \
                 JOIN information_schema.key_column_usage kcu \
                   ON tc.constraint_name = kcu.constraint_name \
                  AND tc.table_schema = kcu.table_schema \
                 WHERE tc.constraint_type = 'PRIMARY KEY' \
                   AND tc.table_schema = $1 AND tc.table_name = $2",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| map_sqlx_error("failed to inspect PostgreSQL PKs", &err, password))?;

            let pk_cols: Vec<String> = pk_rows
                .into_iter()
                .filter_map(|r| r.try_get::<String, _>(0).ok())
                .collect();

            // カラム一覧
            let col_rows = sqlx::query(
                "SELECT column_name, data_type, is_nullable, column_default \
                 FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = $2 \
                 ORDER BY ordinal_position ASC",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| {
                map_sqlx_error("failed to inspect PostgreSQL columns", &err, password)
            })?;

            let columns = col_rows
                .into_iter()
                .map(|r| {
                    let name: String = r.try_get(0).unwrap_or_default();
                    let data_type: String = r.try_get(1).unwrap_or_default();
                    let is_nullable: String = r.try_get(2).unwrap_or_else(|_| "YES".to_owned());
                    let default_expr: Option<String> = r.try_get(3).ok().flatten();
                    let is_primary_key = pk_cols.iter().any(|c| c == &name);
                    DbColumnInfo {
                        name,
                        data_type,
                        nullable: is_nullable.eq_ignore_ascii_case("YES"),
                        is_primary_key,
                        default_expr,
                    }
                })
                .collect();

            // 外部キー一覧（referential_constraints + position_in_unique_constraint で複合 FK の直積を防止）
            let fk_rows = sqlx::query(
                "SELECT tc.constraint_name, kcu.column_name, rcu.table_name, rcu.column_name \
                 FROM information_schema.table_constraints tc \
                 JOIN information_schema.key_column_usage kcu \
                   ON tc.constraint_name = kcu.constraint_name \
                  AND tc.table_schema = kcu.table_schema \
                  AND tc.table_name = kcu.table_name \
                 JOIN information_schema.referential_constraints rc \
                   ON rc.constraint_name = tc.constraint_name \
                  AND rc.constraint_schema = tc.table_schema \
                 JOIN information_schema.key_column_usage rcu \
                   ON rcu.constraint_name = rc.unique_constraint_name \
                  AND rcu.constraint_schema = rc.unique_constraint_schema \
                  AND rcu.ordinal_position = kcu.position_in_unique_constraint \
                 WHERE tc.constraint_type = 'FOREIGN KEY' \
                   AND tc.table_schema = $1 AND tc.table_name = $2 \
                 ORDER BY tc.constraint_name ASC, kcu.ordinal_position ASC",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| map_sqlx_error("failed to inspect PostgreSQL FKs", &err, password))?;

            let mut fk_grouped: Vec<DbForeignKeyInfo> = Vec::new();
            for fr in fk_rows {
                let cname: String = fr.try_get(0).unwrap_or_default();
                let col: String = fr.try_get(1).unwrap_or_default();
                let ref_table: String = fr.try_get(2).unwrap_or_default();
                let ref_col: String = fr.try_get(3).unwrap_or_default();
                if let Some(last) = fk_grouped
                    .last_mut()
                    .filter(|fk| fk.name.as_deref() == Some(cname.as_str()))
                {
                    last.columns.push(col);
                    last.referenced_columns.push(ref_col);
                } else {
                    fk_grouped.push(DbForeignKeyInfo {
                        name: Some(cname),
                        columns: vec![col],
                        referenced_table: ref_table,
                        referenced_columns: vec![ref_col],
                    });
                }
            }

            // インデックス一覧（unnest(ix.indkey) WITH ORDINALITY で複合インデックスの定義列順を厳密保持）
            let idx_rows = sqlx::query(
                "SELECT i.relname AS index_name, ix.indisunique, a.attname AS column_name \
                 FROM pg_class t \
                 JOIN pg_namespace ns ON ns.oid = t.relnamespace \
                 JOIN pg_index ix ON t.oid = ix.indrelid \
                 JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS k(attnum, ord) ON true \
                 JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum \
                 WHERE ns.nspname = $1 AND t.relname = $2 \
                 ORDER BY i.relname ASC, k.ord ASC",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| {
                map_sqlx_error("failed to inspect PostgreSQL indexes", &err, password)
            })?;

            let mut indexes: Vec<DbIndexInfo> = Vec::new();
            for ir in idx_rows {
                let idx_name: String = ir.try_get(0).unwrap_or_default();
                let unique: bool = ir.try_get(1).unwrap_or(false);
                let col_name: String = ir.try_get(2).unwrap_or_default();
                if let Some(last) = indexes.last_mut().filter(|idx| idx.name == idx_name) {
                    last.columns.push(col_name);
                } else {
                    indexes.push(DbIndexInfo {
                        name: idx_name,
                        columns: vec![col_name],
                        unique,
                    });
                }
            }

            tables.push(DbTableSchema {
                schema: Some(schema_name),
                name: table_name,
                columns,
                foreign_keys: fk_grouped,
                indexes,
            });
        }

        let _ = conn.close().await;

        Ok(DbSchemaSnapshot {
            profile_id: profile.profile_id.clone(),
            engine: DbEngineKind::Postgres,
            tables,
            inspected_at_ms: now_epoch_ms(),
        })
    }

    async fn execute_postgres_query(
        &self,
        profile: &DbProfileRecord,
        ctx: &QueryExecContext<'_>,
        tunnel_handle: Option<&LoopbackForwardHandle>,
        password: Option<&SecretString>,
    ) -> Result<DbQueryOutcome, DriverError> {
        let mut conn = self
            .connect_postgres(profile, tunnel_handle, password)
            .await?;

        if ctx.read_only_hint || profile.read_only_mode {
            sqlx::query("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
                .execute(&mut conn)
                .await
                .map_err(|err| {
                    map_sqlx_error(
                        "failed to enforce PostgreSQL read-only session",
                        &err,
                        password,
                    )
                })?;
        }

        let outcome = if ctx.read_only_hint || sql_returns_rows(profile.engine, ctx.sql) {
            let fetched = sqlx::query(AssertSqlSafe(ctx.sql.to_owned()))
                .fetch_all(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("PostgreSQL query failed", &err, password))?;
            collect_rows_with_limits(
                &fetched,
                ctx.limit,
                pg_row_columns,
                pg_row_to_values,
                ctx.started,
            )
        } else {
            let done = sqlx::query(AssertSqlSafe(ctx.sql.to_owned()))
                .execute(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("PostgreSQL statement failed", &err, password))?;
            DbQueryOutcome::Executed {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: Some(done.rows_affected()),
                truncated: false,
                elapsed_ms: ctx.started.elapsed().as_millis() as u64,
            }
        };

        let _ = conn.close().await;
        Ok(outcome)
    }

    // -----------------------------------------------------------------------
    // MySQL 実装
    // -----------------------------------------------------------------------

    async fn connect_mysql(
        &self,
        profile: &DbProfileRecord,
        tunnel_handle: Option<&LoopbackForwardHandle>,
        password: Option<&SecretString>,
    ) -> Result<MySqlConnection, DriverError> {
        let (host, port) = resolve_host_port(profile, tunnel_handle, 3306);
        let mut opts = MySqlConnectOptions::new()
            .host(&host)
            .port(port)
            .database(&profile.database_name);
        if let Some(user) = profile.username.as_deref().filter(|s| !s.is_empty()) {
            opts = opts.username(user);
        }
        if let Some(pw) = password {
            opts = opts.password(pw.expose_secret());
        }

        MySqlConnection::connect_with(&opts)
            .await
            .map_err(|err| map_sqlx_error("failed to connect MySQL database", &err, password))
    }

    async fn inspect_mysql_schema(
        &self,
        profile: &DbProfileRecord,
        table_filter: Option<&str>,
        tunnel_handle: Option<&LoopbackForwardHandle>,
        password: Option<&SecretString>,
    ) -> Result<DbSchemaSnapshot, DriverError> {
        let mut conn = self.connect_mysql(profile, tunnel_handle, password).await?;

        let table_rows = sqlx::query(
            "SELECT TABLE_SCHEMA, TABLE_NAME \
             FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE' \
             ORDER BY TABLE_NAME ASC",
        )
        .bind(&profile.database_name)
        .fetch_all(&mut conn)
        .await
        .map_err(|err| map_sqlx_error("failed to list MySQL tables", &err, password))?;

        let mut tables = Vec::new();
        for tr in table_rows {
            let schema_name: String = tr.try_get(0).unwrap_or_default();
            let table_name: String = tr.try_get(1).unwrap_or_default();
            if !matches_table_filter(&table_name, table_filter) {
                continue;
            }

            let col_rows = sqlx::query(
                "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY ORDINAL_POSITION ASC",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| map_sqlx_error("failed to inspect MySQL columns", &err, password))?;

            let columns = col_rows
                .into_iter()
                .map(|r| {
                    let name: String = r.try_get(0).unwrap_or_default();
                    let data_type: String = r.try_get(1).unwrap_or_default();
                    let is_nullable: String = r.try_get(2).unwrap_or_else(|_| "YES".to_owned());
                    let col_key: String = r.try_get(3).unwrap_or_default();
                    let default_expr: Option<String> = r.try_get(4).ok().flatten();
                    DbColumnInfo {
                        name,
                        data_type,
                        nullable: is_nullable.eq_ignore_ascii_case("YES"),
                        is_primary_key: col_key.eq_ignore_ascii_case("PRI"),
                        default_expr,
                    }
                })
                .collect();

            let fk_rows = sqlx::query(
                "SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
                 FROM information_schema.KEY_COLUMN_USAGE \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL \
                 ORDER BY CONSTRAINT_NAME ASC, ORDINAL_POSITION ASC",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| map_sqlx_error("failed to inspect MySQL FKs", &err, password))?;

            let mut foreign_keys: Vec<DbForeignKeyInfo> = Vec::new();
            for fr in fk_rows {
                let cname: String = fr.try_get(0).unwrap_or_default();
                let col: String = fr.try_get(1).unwrap_or_default();
                let ref_table: String = fr.try_get(2).unwrap_or_default();
                let ref_col: String = fr.try_get(3).unwrap_or_default();
                if let Some(last) = foreign_keys
                    .last_mut()
                    .filter(|fk| fk.name.as_deref() == Some(cname.as_str()))
                {
                    last.columns.push(col);
                    last.referenced_columns.push(ref_col);
                } else {
                    foreign_keys.push(DbForeignKeyInfo {
                        name: Some(cname),
                        columns: vec![col],
                        referenced_table: ref_table,
                        referenced_columns: vec![ref_col],
                    });
                }
            }

            let idx_rows = sqlx::query(
                "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME \
                 FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY INDEX_NAME ASC, SEQ_IN_INDEX ASC",
            )
            .bind(&schema_name)
            .bind(&table_name)
            .fetch_all(&mut conn)
            .await
            .map_err(|err| map_sqlx_error("failed to inspect MySQL indexes", &err, password))?;

            let mut indexes: Vec<DbIndexInfo> = Vec::new();
            for ir in idx_rows {
                let idx_name: String = ir.try_get(0).unwrap_or_default();
                let non_unique: i64 = ir.try_get(1).unwrap_or(1);
                let col_name: String = ir.try_get(2).unwrap_or_default();
                if let Some(last) = indexes.last_mut().filter(|idx| idx.name == idx_name) {
                    last.columns.push(col_name);
                } else {
                    indexes.push(DbIndexInfo {
                        name: idx_name,
                        columns: vec![col_name],
                        unique: non_unique == 0,
                    });
                }
            }

            tables.push(DbTableSchema {
                schema: Some(schema_name),
                name: table_name,
                columns,
                foreign_keys,
                indexes,
            });
        }

        let _ = conn.close().await;

        Ok(DbSchemaSnapshot {
            profile_id: profile.profile_id.clone(),
            engine: DbEngineKind::Mysql,
            tables,
            inspected_at_ms: now_epoch_ms(),
        })
    }

    async fn execute_mysql_query(
        &self,
        profile: &DbProfileRecord,
        ctx: &QueryExecContext<'_>,
        tunnel_handle: Option<&LoopbackForwardHandle>,
        password: Option<&SecretString>,
    ) -> Result<DbQueryOutcome, DriverError> {
        let mut conn = self.connect_mysql(profile, tunnel_handle, password).await?;

        if ctx.read_only_hint || profile.read_only_mode {
            sqlx::query("SET SESSION TRANSACTION READ ONLY")
                .execute(&mut conn)
                .await
                .map_err(|err| {
                    map_sqlx_error("failed to enforce MySQL read-only session", &err, password)
                })?;
        }

        let outcome = if ctx.read_only_hint || sql_returns_rows(profile.engine, ctx.sql) {
            let fetched = sqlx::query(AssertSqlSafe(ctx.sql.to_owned()))
                .fetch_all(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("MySQL query failed", &err, password))?;
            collect_rows_with_limits(
                &fetched,
                ctx.limit,
                mysql_row_columns,
                mysql_row_to_values,
                ctx.started,
            )
        } else {
            let done = sqlx::query(AssertSqlSafe(ctx.sql.to_owned()))
                .execute(&mut conn)
                .await
                .map_err(|err| map_sqlx_error("MySQL statement failed", &err, password))?;
            DbQueryOutcome::Executed {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: Some(done.rows_affected()),
                truncated: false,
                elapsed_ms: ctx.started.elapsed().as_millis() as u64,
            }
        };

        let _ = conn.close().await;
        Ok(outcome)
    }
}

// ---------------------------------------------------------------------------
// ヘルパー関数
// ---------------------------------------------------------------------------

/// `max_rows` を `[1, MAX_ROWS_LIMIT]`（既定 `DEFAULT_MAX_ROWS`）へクランプする。
pub fn clamp_max_rows(max_rows: Option<u32>) -> usize {
    max_rows
        .unwrap_or(DEFAULT_MAX_ROWS)
        .clamp(1, MAX_ROWS_LIMIT) as usize
}

/// SQLite 識別子を安全にダブルクォートでエスケープする（NUL バイト拒否）。
pub fn quote_sqlite_ident(ident: &str) -> Result<String, DriverError> {
    if ident.is_empty() || ident.contains('\0') {
        return Err(DriverError::Coded {
            code: ErrorCode::InvalidParams,
            message: "invalid SQLite identifier".to_owned(),
        });
    }
    let escaped = ident.replace('"', "\"\"");
    Ok(format!("\"{escaped}\""))
}

fn matches_table_filter(table_name: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    table_name
        .to_ascii_lowercase()
        .contains(&f.to_ascii_lowercase())
}

fn resolve_host_port(
    profile: &DbProfileRecord,
    tunnel_handle: Option<&LoopbackForwardHandle>,
    default_port: u16,
) -> (String, u16) {
    if let Some(handle) = tunnel_handle {
        return (handle.local_addr.ip().to_string(), handle.local_addr.port());
    }
    let host = profile
        .host
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let port = profile.port.unwrap_or(default_port);
    (host, port)
}

fn redact_secret(text: &str, secret: Option<&SecretString>) -> String {
    let Some(secret) = secret else {
        return text.to_owned();
    };
    let raw = secret.expose_secret();
    if raw.is_empty() {
        return text.to_owned();
    }
    text.replace(raw, "[REDACTED]")
}

fn map_sqlx_error(context: &str, err: &sqlx::Error, secret: Option<&SecretString>) -> DriverError {
    let redacted = redact_secret(&err.to_string(), secret);
    DriverError::Coded {
        code: ErrorCode::DbOperationFailed,
        message: format!("{context}: {redacted}"),
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn estimate_row_json_bytes(row: &[Value]) -> usize {
    serde_json::to_string(row)
        .map(|s| s.len() + 2)
        .unwrap_or(64)
}

fn collect_rows_with_limits<R>(
    fetched: &[R],
    limit: usize,
    extract_columns: fn(&R) -> Vec<DbColumnInfo>,
    extract_values: fn(&R) -> (Vec<Value>, bool),
    started: Instant,
) -> DbQueryOutcome {
    let columns = fetched.first().map(extract_columns).unwrap_or_default();
    let mut rows = Vec::with_capacity(fetched.len().min(limit));
    let mut truncated = false;
    let mut payload_bytes: usize = 0;

    for row in fetched {
        if rows.len() >= limit {
            truncated = true;
            break;
        }
        let (converted, cell_truncated) = extract_values(row);
        if cell_truncated {
            truncated = true;
        }
        let row_bytes = estimate_row_json_bytes(&converted);
        if payload_bytes.saturating_add(row_bytes) > MAX_RESULT_PAYLOAD_BYTES {
            truncated = true;
            break;
        }
        payload_bytes = payload_bytes.saturating_add(row_bytes);
        rows.push(converted);
    }

    DbQueryOutcome::Executed {
        columns,
        rows,
        rows_affected: None,
        truncated,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

fn truncate_text_cell(text: String) -> (Value, bool) {
    if text.len() <= MAX_TEXT_CELL_BYTES {
        return (Value::String(text), false);
    }
    let mut end = MAX_TEXT_CELL_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (
        Value::String(format!("{}... ({} bytes)", &text[..end], text.len())),
        true,
    )
}

fn format_blob_preview(bytes: &[u8]) -> Value {
    if bytes.len() <= MAX_BLOB_PREVIEW_BYTES {
        Value::String(format!("0x{}", hex::encode(bytes)))
    } else {
        Value::String(format!(
            "0x{}... ({} bytes)",
            hex::encode(&bytes[..MAX_BLOB_PREVIEW_BYTES]),
            bytes.len()
        ))
    }
}

fn sqlite_row_columns(row: &SqliteRow) -> Vec<DbColumnInfo> {
    row.columns()
        .iter()
        .map(|col| DbColumnInfo {
            name: col.name().to_owned(),
            data_type: col.type_info().name().to_owned(),
            nullable: true,
            is_primary_key: false,
            default_expr: None,
        })
        .collect()
}

fn sqlite_row_to_values(row: &SqliteRow) -> (Vec<Value>, bool) {
    let count = row.columns().len();
    let mut out = Vec::with_capacity(count);
    let mut any_truncated = false;
    for idx in 0..count {
        let val = match row.try_get_raw(idx) {
            Ok(raw) if raw.is_null() => Value::Null,
            Ok(raw) => match raw.type_info().name() {
                "BOOLEAN" | "BOOL" => row
                    .try_get::<bool, _>(idx)
                    .map(Value::Bool)
                    .unwrap_or(Value::Null),
                "INTEGER" | "INT" | "INT4" | "INT8" | "BIGINT" => row
                    .try_get::<i64, _>(idx)
                    .map(|v| Value::Number(v.into()))
                    .unwrap_or(Value::Null),
                "REAL" | "FLOAT" | "DOUBLE" | "NUMERIC" => row
                    .try_get::<f64, _>(idx)
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                "BLOB" => row
                    .try_get::<Vec<u8>, _>(idx)
                    .map(|b| format_blob_preview(&b))
                    .unwrap_or(Value::Null),
                _ => {
                    if let Ok(s) = row.try_get::<String, _>(idx) {
                        let (v, trunc) = truncate_text_cell(s);
                        if trunc {
                            any_truncated = true;
                        }
                        v
                    } else if let Ok(i) = row.try_get::<i64, _>(idx) {
                        Value::Number(i.into())
                    } else if let Ok(f) = row.try_get::<f64, _>(idx) {
                        serde_json::Number::from_f64(f)
                            .map(Value::Number)
                            .unwrap_or(Value::Null)
                    } else if let Ok(b) = row.try_get::<Vec<u8>, _>(idx) {
                        format_blob_preview(&b)
                    } else {
                        Value::Null
                    }
                }
            },
            Err(_) => Value::Null,
        };
        out.push(val);
    }
    (out, any_truncated)
}

fn pg_row_columns(row: &PgRow) -> Vec<DbColumnInfo> {
    row.columns()
        .iter()
        .map(|col| DbColumnInfo {
            name: col.name().to_owned(),
            data_type: col.type_info().name().to_owned(),
            nullable: true,
            is_primary_key: false,
            default_expr: None,
        })
        .collect()
}

fn pg_row_to_values(row: &PgRow) -> (Vec<Value>, bool) {
    let count = row.columns().len();
    let mut out = Vec::with_capacity(count);
    let mut any_truncated = false;
    for idx in 0..count {
        let val = match row.try_get_raw(idx) {
            Ok(raw) if raw.is_null() => Value::Null,
            Ok(raw) => match raw.type_info().name() {
                "BOOL" => row
                    .try_get::<bool, _>(idx)
                    .map(Value::Bool)
                    .unwrap_or(Value::Null),
                "INT2" => row
                    .try_get::<i16, _>(idx)
                    .map(|v| Value::Number(v.into()))
                    .unwrap_or(Value::Null),
                "INT4" => row
                    .try_get::<i32, _>(idx)
                    .map(|v| Value::Number(v.into()))
                    .unwrap_or(Value::Null),
                "INT8" => row
                    .try_get::<i64, _>(idx)
                    .map(|v| Value::Number(v.into()))
                    .unwrap_or(Value::Null),
                "FLOAT4" => row
                    .try_get::<f32, _>(idx)
                    .ok()
                    .and_then(|v| serde_json::Number::from_f64(f64::from(v)))
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                "FLOAT8" => row
                    .try_get::<f64, _>(idx)
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                "JSON" | "JSONB" => row.try_get::<Value, _>(idx).unwrap_or(Value::Null),
                "BYTEA" => row
                    .try_get::<Vec<u8>, _>(idx)
                    .map(|b| format_blob_preview(&b))
                    .unwrap_or(Value::Null),
                _ => match row.try_get::<String, _>(idx) {
                    Ok(s) => {
                        let (v, trunc) = truncate_text_cell(s);
                        if trunc {
                            any_truncated = true;
                        }
                        v
                    }
                    Err(_) => Value::Null,
                },
            },
            Err(_) => Value::Null,
        };
        out.push(val);
    }
    (out, any_truncated)
}

fn mysql_row_columns(row: &MySqlRow) -> Vec<DbColumnInfo> {
    row.columns()
        .iter()
        .map(|col| DbColumnInfo {
            name: col.name().to_owned(),
            data_type: col.type_info().name().to_owned(),
            nullable: true,
            is_primary_key: false,
            default_expr: None,
        })
        .collect()
}

fn mysql_row_to_values(row: &MySqlRow) -> (Vec<Value>, bool) {
    let count = row.columns().len();
    let mut out = Vec::with_capacity(count);
    let mut any_truncated = false;
    for idx in 0..count {
        let val = match row.try_get_raw(idx) {
            Ok(raw) if raw.is_null() => Value::Null,
            Ok(raw) => match raw.type_info().name() {
                "BOOLEAN" | "BOOL" => row
                    .try_get::<bool, _>(idx)
                    .map(Value::Bool)
                    .unwrap_or(Value::Null),
                "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => row
                    .try_get::<i64, _>(idx)
                    .map(|v| Value::Number(v.into()))
                    .unwrap_or(Value::Null),
                "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED"
                | "INT UNSIGNED" | "BIGINT UNSIGNED" => row
                    .try_get::<u64, _>(idx)
                    .map(|v| Value::Number(v.into()))
                    .unwrap_or(Value::Null),
                "FLOAT" | "DOUBLE" => row
                    .try_get::<f64, _>(idx)
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                "JSON" => row.try_get::<Value, _>(idx).unwrap_or(Value::Null),
                "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY" | "VARBINARY" => row
                    .try_get::<Vec<u8>, _>(idx)
                    .map(|b| format_blob_preview(&b))
                    .unwrap_or(Value::Null),
                _ => match row.try_get::<String, _>(idx) {
                    Ok(s) => {
                        let (v, trunc) = truncate_text_cell(s);
                        if trunc {
                            any_truncated = true;
                        }
                        v
                    }
                    Err(_) => Value::Null,
                },
            },
            Err(_) => Value::Null,
        };
        out.push(val);
    }
    (out, any_truncated)
}
