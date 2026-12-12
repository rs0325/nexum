//! PostgreSQL 共有台帳モード永続化実装（`remote_targets` / `leases` / `lease_fencing_counters` / `remote_audit_logs`）。
//!
//! - `BEGIN` → `INSERT INTO lease_fencing_counters ... ON CONFLICT DO NOTHING` →
//!   `SELECT last_epoch FROM lease_fencing_counters WHERE target_id = $1 AND os_user = $2 FOR UPDATE`
//!   による分散排他ロックと単調増加フェンシングエポック保証を提供する。
//! - コミット直前に `SELECT pg_notify('nexum_lease_events', $1)` を発行し、
//!   他ノードの `PgListener` (`LISTEN nexum_lease_events`) へ即時伝播する。

use std::time::Duration;

use nexum_contracts::{
    LeaseConflictPolicy, LeaseKey, LeaseQueueSnapshot, LeaseRecord, LeaseState, LeaseToken,
    RemoteAuditListParams, RemoteAuditLog, RemoteTargetRecord, RemoteTargetUpdateParams,
};
use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder};

use crate::lease_scope::{scopes_conflict, select_promotable_indices, validate_scope};
use crate::lease_types::{
    LeaseAcquireOutcome, LeaseAcquireRequest, LeaseEventNotification, LeaseGraceOutcome,
    LeaseInvalidation, LeaseListFilter, LeaseRecoveryOutcome, LeaseReleaseOutcome,
    LeaseRevokeOutcome, LeaseTickOutcome,
};
use crate::remote::{
    DEFAULT_AUDIT_LIST_LIMIT, LeaseListRow, LeaseRow, MAX_AUDIT_LIST_LIMIT, RemoteAuditRow,
    RemoteTargetRow, apply_remote_target_update, audit_action_to_str, audit_outcome_to_str,
    conflict_policy_to_str, lease_key_matches, lease_state_to_str, transport_kind_to_str,
    validate_acquire_request, validate_remote_target_record,
};
use crate::{StorageError, i64_to_u64, u64_to_i64};

/// PostgreSQL `LISTEN` / `NOTIFY` チャネル名。
pub const LEASE_EVENTS_CHANNEL: &str = "nexum_lease_events";

/// PostgreSQL 共有台帳マイグレーション DDL（コンパイル時埋込正本）。
pub const SHARED_MIGRATION_SQL: &str =
    include_str!("../migrations_pg/0001_shared_leases_and_remotes.sql");

const DEFAULT_PG_MAX_CONNECTIONS: u32 = 16;
const DEFAULT_PG_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// PostgreSQL 共有台帳モードのリース・リモートターゲット永続化ストア。
#[derive(Clone, Debug)]
pub struct PostgresSharedStorage {
    pool: PgPool,
}

/// `LISTEN nexum_lease_events` の非同期受信ハンドル。
pub struct PgLeaseEventListener {
    listener: PgListener,
}

impl std::fmt::Debug for PgLeaseEventListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgLeaseEventListener")
            .field("channel", &LEASE_EVENTS_CHANNEL)
            .finish()
    }
}

impl PgLeaseEventListener {
    /// 次のリース変更通知を受信してデシリアライズする。
    pub async fn recv(&mut self) -> Result<LeaseEventNotification, StorageError> {
        let notification = self.listener.recv().await?;
        let payload: LeaseEventNotification = serde_json::from_str(notification.payload())?;
        Ok(payload)
    }

    /// 受信バッファにある通知があれば即座に返し、なければ `Ok(None)` を返す。
    pub async fn try_recv(&mut self) -> Result<Option<LeaseEventNotification>, StorageError> {
        let Some(notification) = self.listener.try_recv().await? else {
            return Ok(None);
        };
        let payload: LeaseEventNotification = serde_json::from_str(notification.payload())?;
        Ok(Some(payload))
    }
}

impl PostgresSharedStorage {
    /// PostgreSQL URL へ接続し、共有台帳マイグレーション（`migrations_pg/0001_shared_leases_and_remotes.sql`）を適用する。
    pub async fn connect(database_url: &str) -> Result<Self, StorageError> {
        let options: PgConnectOptions = database_url
            .parse()
            .map_err(|err| StorageError::InvalidData(format!("invalid postgres url: {err}")))?;

        let pool = PgPoolOptions::new()
            .max_connections(DEFAULT_PG_MAX_CONNECTIONS)
            .acquire_timeout(DEFAULT_PG_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await?;

        let storage = Self { pool };
        storage.run_migrations().await?;
        Ok(storage)
    }

    /// 既存の `PgPool` からインスタンスを構築する。
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 内部 `PgPool` への参照を返す。
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 接続プールをグレースフルクローズする。
    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// `migrations_pg/0001_shared_leases_and_remotes.sql` を冪等に適用する。
    pub async fn run_migrations(&self) -> Result<(), StorageError> {
        sqlx::raw_sql(SHARED_MIGRATION_SQL)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// `LISTEN nexum_lease_events` を購読するリスナーを起動する。
    pub async fn listen_lease_events(&self) -> Result<PgLeaseEventListener, StorageError> {
        let mut listener = PgListener::connect_with(&self.pool).await?;
        listener.listen(LEASE_EVENTS_CHANNEL).await?;
        Ok(PgLeaseEventListener { listener })
    }

    // -------------------------------------------------------------------------
    // remote_targets CRUD
    // -------------------------------------------------------------------------

    /// リモートターゲット定義を新規登録する。
    pub async fn create_remote_target(
        &self,
        record: &RemoteTargetRecord,
    ) -> Result<RemoteTargetRecord, StorageError> {
        validate_remote_target_record(record)?;
        let port = i32::from(record.port);
        let allow_subscopes = i32::from(record.allow_subscopes);
        let default_ttl_ms = u64_to_i64(record.default_ttl_ms, "remote_target.default_ttl_ms")?;
        let default_grace_period_ms = u64_to_i64(
            record.default_grace_period_ms,
            "remote_target.default_grace_period_ms",
        )?;
        let auth_config_json = serde_json::to_string(&record.auth)?;
        let host_key_policy_json = serde_json::to_string(&record.host_key_policy)?;
        let proxy_command_json = serde_json::to_string(&record.proxy_command_argv)?;
        let cloud_params_json = serde_json::to_string(&record.cloud_params)?;
        let created_at_ms = u64_to_i64(record.created_at_ms, "remote_target.created_at_ms")?;
        let updated_at_ms = u64_to_i64(record.updated_at_ms, "remote_target.updated_at_ms")?;

        sqlx::query(
            "INSERT INTO remote_targets \
             (target_id, workspace_id, name, transport_kind, host, port, default_os_user, \
              allow_subscopes, default_conflict_policy, default_ttl_ms, default_grace_period_ms, \
              auth_config_json, host_key_policy_json, jump_target_id, proxy_command_json, \
              cloud_preset_id, cloud_params_json, created_at_ms, updated_at_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)",
        )
        .bind(&record.target_id)
        .bind(&record.workspace_id)
        .bind(&record.name)
        .bind(transport_kind_to_str(record.transport))
        .bind(&record.host)
        .bind(port)
        .bind(&record.default_os_user)
        .bind(allow_subscopes)
        .bind(conflict_policy_to_str(record.default_conflict_policy))
        .bind(default_ttl_ms)
        .bind(default_grace_period_ms)
        .bind(auth_config_json)
        .bind(host_key_policy_json)
        .bind(&record.jump_target_id)
        .bind(proxy_command_json)
        .bind(&record.cloud_preset_id)
        .bind(cloud_params_json)
        .bind(created_at_ms)
        .bind(updated_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(record.clone())
    }

    /// `target_id` でリモートターゲットを取得する。
    pub async fn get_remote_target(
        &self,
        target_id: &str,
    ) -> Result<Option<RemoteTargetRecord>, StorageError> {
        let row: Option<RemoteTargetRow> = sqlx::query_as(
            "SELECT target_id, workspace_id, name, transport_kind, host, port, default_os_user, \
                    allow_subscopes, default_conflict_policy, default_ttl_ms, default_grace_period_ms, \
                    auth_config_json, host_key_policy_json, jump_target_id, proxy_command_json, \
                    cloud_preset_id, cloud_params_json, created_at_ms, updated_at_ms \
             FROM remote_targets WHERE target_id = $1",
        )
        .bind(target_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// リモートターゲット一覧を取得する。
    pub async fn list_remote_targets(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<RemoteTargetRecord>, StorageError> {
        let rows: Vec<RemoteTargetRow> = match workspace_id {
            Some(ws_id) => {
                sqlx::query_as(
                    "SELECT target_id, workspace_id, name, transport_kind, host, port, default_os_user, \
                            allow_subscopes, default_conflict_policy, default_ttl_ms, default_grace_period_ms, \
                            auth_config_json, host_key_policy_json, jump_target_id, proxy_command_json, \
                            cloud_preset_id, cloud_params_json, created_at_ms, updated_at_ms \
                     FROM remote_targets \
                     WHERE workspace_id IS NULL OR workspace_id = $1 \
                     ORDER BY updated_at_ms DESC, target_id ASC",
                )
                .bind(ws_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT target_id, workspace_id, name, transport_kind, host, port, default_os_user, \
                            allow_subscopes, default_conflict_policy, default_ttl_ms, default_grace_period_ms, \
                            auth_config_json, host_key_policy_json, jump_target_id, proxy_command_json, \
                            cloud_preset_id, cloud_params_json, created_at_ms, updated_at_ms \
                     FROM remote_targets \
                     ORDER BY updated_at_ms DESC, target_id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// リモートターゲット定義を部分更新する。
    ///
    /// `remote_targets` を `FOR UPDATE` でロックし、`allow_subscopes` を `true -> false` へ変更する際、
    /// サブスコープ（`scope <> '*'`）の稼働・猶予・待機リースが残存している場合は `StorageError::Conflict` で拒否する。
    pub async fn update_remote_target(
        &self,
        params: &RemoteTargetUpdateParams,
        updated_at_ms: u64,
    ) -> Result<RemoteTargetRecord, StorageError> {
        let mut tx = self.pool.begin().await?;

        let row: Option<RemoteTargetRow> = sqlx::query_as(
            "SELECT target_id, workspace_id, name, transport_kind, host, port, default_os_user, \
                    allow_subscopes, default_conflict_policy, default_ttl_ms, default_grace_period_ms, \
                    auth_config_json, host_key_policy_json, jump_target_id, proxy_command_json, \
                    cloud_preset_id, cloud_params_json, created_at_ms, updated_at_ms \
             FROM remote_targets WHERE target_id = $1 FOR UPDATE",
        )
        .bind(&params.target_id)
        .fetch_optional(&mut *tx)
        .await?;

        let previous: RemoteTargetRecord = row
            .ok_or_else(|| {
                StorageError::NotFound(format!("remote target not found: {}", params.target_id))
            })?
            .try_into()?;

        let mut current = previous.clone();
        apply_remote_target_update(&mut current, params, updated_at_ms);
        validate_remote_target_record(&current)?;

        if previous.allow_subscopes && !current.allow_subscopes {
            let subscope_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM leases \
                 WHERE target_id = $1 AND state IN ('active', 'grace_period', 'queued') AND scope <> '*'",
            )
            .bind(&params.target_id)
            .fetch_one(&mut *tx)
            .await?;

            if subscope_count > 0 {
                return Err(StorageError::Conflict(format!(
                    "cannot disable allow_subscopes on remote target '{}': {subscope_count} active/grace/queued subscope lease(s) still exist",
                    params.target_id
                )));
            }
        }

        let port = i32::from(current.port);
        let allow_subscopes = i32::from(current.allow_subscopes);
        let default_ttl_ms = u64_to_i64(current.default_ttl_ms, "remote_target.default_ttl_ms")?;
        let default_grace_period_ms = u64_to_i64(
            current.default_grace_period_ms,
            "remote_target.default_grace_period_ms",
        )?;
        let auth_config_json = serde_json::to_string(&current.auth)?;
        let host_key_policy_json = serde_json::to_string(&current.host_key_policy)?;
        let proxy_command_json = serde_json::to_string(&current.proxy_command_argv)?;
        let cloud_params_json = serde_json::to_string(&current.cloud_params)?;
        let updated_at = u64_to_i64(current.updated_at_ms, "remote_target.updated_at_ms")?;

        sqlx::query(
            "UPDATE remote_targets \
             SET name = $1, transport_kind = $2, host = $3, port = $4, default_os_user = $5, \
                 allow_subscopes = $6, default_conflict_policy = $7, default_ttl_ms = $8, \
                 default_grace_period_ms = $9, auth_config_json = $10, host_key_policy_json = $11, \
                 jump_target_id = $12, proxy_command_json = $13, cloud_preset_id = $14, \
                 cloud_params_json = $15, updated_at_ms = $16 \
             WHERE target_id = $17",
        )
        .bind(&current.name)
        .bind(transport_kind_to_str(current.transport))
        .bind(&current.host)
        .bind(port)
        .bind(&current.default_os_user)
        .bind(allow_subscopes)
        .bind(conflict_policy_to_str(current.default_conflict_policy))
        .bind(default_ttl_ms)
        .bind(default_grace_period_ms)
        .bind(auth_config_json)
        .bind(host_key_policy_json)
        .bind(&current.jump_target_id)
        .bind(proxy_command_json)
        .bind(&current.cloud_preset_id)
        .bind(cloud_params_json)
        .bind(updated_at)
        .bind(&current.target_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(current)
    }

    /// リモートターゲットを削除する（稼働／猶予／待機リースが残存する場合は `StorageError::Conflict` で拒否）。
    pub async fn delete_remote_target(&self, target_id: &str) -> Result<bool, StorageError> {
        let mut tx = self.pool.begin().await?;

        let exists: Option<String> = sqlx::query_scalar(
            "SELECT target_id FROM remote_targets WHERE target_id = $1 FOR UPDATE",
        )
        .bind(target_id)
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_none() {
            tx.commit().await?;
            return Ok(false);
        }

        let live_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM leases \
             WHERE target_id = $1 AND state IN ('active', 'grace_period', 'queued')",
        )
        .bind(target_id)
        .fetch_one(&mut *tx)
        .await?;

        if live_count > 0 {
            return Err(StorageError::Conflict(format!(
                "cannot delete remote target '{target_id}': {live_count} active/grace/queued lease(s) still exist"
            )));
        }

        let result = sqlx::query("DELETE FROM remote_targets WHERE target_id = $1")
            .bind(target_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    // -------------------------------------------------------------------------
    // 分散排他 Lease 操作（SELECT ... FOR UPDATE + pg_notify）
    // -------------------------------------------------------------------------

    /// 排他リースを取得（または FIFO 待機キュー登録）する。
    pub async fn acquire_lease(
        &self,
        req: &LeaseAcquireRequest,
        now_ms: u64,
    ) -> Result<LeaseAcquireOutcome, StorageError> {
        validate_acquire_request(req)?;
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let ttl_i64 = u64_to_i64(req.ttl_ms, "ttl_ms")?;
        let grace_i64 = u64_to_i64(req.grace_period_ms, "grace_period_ms")?;

        let mut tx = self.pool.begin().await?;

        let allow_subscopes_flag: Option<i32> = sqlx::query_scalar(
            "SELECT allow_subscopes FROM remote_targets WHERE target_id = $1 FOR SHARE",
        )
        .bind(&req.target_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(target_allow_subscopes) = allow_subscopes_flag else {
            return Err(StorageError::NotFound(format!(
                "remote target not found: {}",
                req.target_id
            )));
        };

        let effective_allow_subscopes = req.allow_subscopes.unwrap_or(target_allow_subscopes != 0);
        let normalized_scope = validate_scope(&req.scope, effective_allow_subscopes)?;

        let current_epoch =
            lock_and_read_counter_pg(&mut tx, &req.target_id, &req.os_user, now_i64).await?;

        let live_rows = fetch_live_leases_pg(&mut tx, &req.target_id, &req.os_user).await?;
        let has_conflict = live_rows
            .iter()
            .any(|row| scopes_conflict(&row.scope, &normalized_scope));

        let next_queue_order: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(queue_order), 0) + 1 FROM leases \
             WHERE target_id = $1 AND os_user = $2",
        )
        .bind(&req.target_id)
        .bind(&req.os_user)
        .fetch_one(&mut *tx)
        .await?;

        if !has_conflict {
            let new_epoch = current_epoch.saturating_add(1);
            update_counter_pg(&mut tx, &req.target_id, &req.os_user, new_epoch, now_i64).await?;

            let expires_at_ms = now_ms.saturating_add(req.ttl_ms);
            let expires_at_i64 = u64_to_i64(expires_at_ms, "expires_at_ms")?;
            let new_epoch_i64 = u64_to_i64(new_epoch, "lease_epoch")?;

            sqlx::query(
                "INSERT INTO leases \
                 (lease_id, target_id, os_user, scope, state, lease_epoch, queue_order, \
                  owner_daemon_id, workspace_id, session_id, holder_label, conflict_policy, \
                  conflict_attention_id, ttl_ms, grace_period_ms, acquired_at_ms, heartbeat_at_ms, \
                  expires_at_ms, grace_until_ms, ended_at_ms, end_reason, created_at_ms, updated_at_ms) \
                 VALUES ($1, $2, $3, $4, 'active', $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, NULL, NULL, NULL, $18, $19)",
            )
            .bind(&req.lease_id)
            .bind(&req.target_id)
            .bind(&req.os_user)
            .bind(&normalized_scope)
            .bind(new_epoch_i64)
            .bind(next_queue_order)
            .bind(&req.owner_daemon_id)
            .bind(&req.workspace_id)
            .bind(&req.session_id)
            .bind(&req.holder_label)
            .bind(conflict_policy_to_str(req.conflict_policy))
            .bind(&req.conflict_attention_id)
            .bind(ttl_i64)
            .bind(grace_i64)
            .bind(now_i64)
            .bind(now_i64)
            .bind(expires_at_i64)
            .bind(now_i64)
            .bind(now_i64)
            .execute(&mut *tx)
            .await?;

            emit_pg_notify(
                &mut tx,
                &LeaseEventNotification {
                    event_kind: "lease_acquired".to_owned(),
                    target_id: req.target_id.clone(),
                    os_user: req.os_user.clone(),
                    lease_id: req.lease_id.clone(),
                    fencing_epoch: new_epoch,
                    invalidated_epoch: None,
                    promoted_lease_ids: Vec::new(),
                    timestamp_ms: now_ms,
                },
            )
            .await?;

            tx.commit().await?;

            let record = LeaseRecord {
                lease_id: req.lease_id.clone(),
                key: LeaseKey {
                    target_id: req.target_id.clone(),
                    os_user: req.os_user.clone(),
                    scope: normalized_scope,
                },
                state: LeaseState::Active,
                lease_epoch: new_epoch,
                owner_daemon_id: req.owner_daemon_id.clone(),
                workspace_id: req.workspace_id.clone(),
                session_id: req.session_id.clone(),
                holder_label: req.holder_label.clone(),
                conflict_policy: req.conflict_policy,
                queue_position: None,
                conflict_attention_id: req.conflict_attention_id.clone(),
                ttl_ms: req.ttl_ms,
                grace_period_ms: req.grace_period_ms,
                acquired_at_ms: Some(now_ms),
                expires_at_ms: Some(expires_at_ms),
                grace_until_ms: None,
                ended_at_ms: None,
                end_reason: None,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };

            return Ok(LeaseAcquireOutcome {
                token: Some(LeaseToken {
                    lease_id: record.lease_id.clone(),
                    lease_epoch: new_epoch,
                }),
                lease: record,
                conflict_attention_needed: false,
                current_fencing_epoch: new_epoch,
            });
        }

        if req.conflict_policy == LeaseConflictPolicy::FailFast {
            return Err(StorageError::LeaseConflictBlocked(format!(
                "lease conflict on ({}, {}, {}) with fail_fast policy",
                req.target_id, req.os_user, normalized_scope
            )));
        }

        let existing_queued = live_rows.iter().filter(|r| r.state == "queued").count();
        let queue_position = u32::try_from(existing_queued + 1).unwrap_or(u32::MAX);

        sqlx::query(
            "INSERT INTO leases \
             (lease_id, target_id, os_user, scope, state, lease_epoch, queue_order, \
              owner_daemon_id, workspace_id, session_id, holder_label, conflict_policy, \
              conflict_attention_id, ttl_ms, grace_period_ms, acquired_at_ms, heartbeat_at_ms, \
              expires_at_ms, grace_until_ms, ended_at_ms, end_reason, created_at_ms, updated_at_ms) \
             VALUES ($1, $2, $3, $4, 'queued', 0, $5, $6, $7, $8, $9, $10, $11, $12, $13, NULL, NULL, NULL, NULL, NULL, NULL, $14, $15)",
        )
        .bind(&req.lease_id)
        .bind(&req.target_id)
        .bind(&req.os_user)
        .bind(&normalized_scope)
        .bind(next_queue_order)
        .bind(&req.owner_daemon_id)
        .bind(&req.workspace_id)
        .bind(&req.session_id)
        .bind(&req.holder_label)
        .bind(conflict_policy_to_str(req.conflict_policy))
        .bind(&req.conflict_attention_id)
        .bind(ttl_i64)
        .bind(grace_i64)
        .bind(now_i64)
        .bind(now_i64)
        .execute(&mut *tx)
        .await?;

        emit_pg_notify(
            &mut tx,
            &LeaseEventNotification {
                event_kind: "lease_queued".to_owned(),
                target_id: req.target_id.clone(),
                os_user: req.os_user.clone(),
                lease_id: req.lease_id.clone(),
                fencing_epoch: current_epoch,
                invalidated_epoch: None,
                promoted_lease_ids: Vec::new(),
                timestamp_ms: now_ms,
            },
        )
        .await?;

        tx.commit().await?;

        let record = LeaseRecord {
            lease_id: req.lease_id.clone(),
            key: LeaseKey {
                target_id: req.target_id.clone(),
                os_user: req.os_user.clone(),
                scope: normalized_scope,
            },
            state: LeaseState::Queued,
            lease_epoch: 0,
            owner_daemon_id: req.owner_daemon_id.clone(),
            workspace_id: req.workspace_id.clone(),
            session_id: req.session_id.clone(),
            holder_label: req.holder_label.clone(),
            conflict_policy: req.conflict_policy,
            queue_position: Some(queue_position),
            conflict_attention_id: req.conflict_attention_id.clone(),
            ttl_ms: req.ttl_ms,
            grace_period_ms: req.grace_period_ms,
            acquired_at_ms: None,
            expires_at_ms: None,
            grace_until_ms: None,
            ended_at_ms: None,
            end_reason: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };

        Ok(LeaseAcquireOutcome {
            lease: record,
            token: None,
            conflict_attention_needed: req.conflict_policy == LeaseConflictPolicy::AskAttention,
            current_fencing_epoch: current_epoch,
        })
    }

    /// ハートビート更新・`GracePeriod` からの復帰を行う。
    pub async fn heartbeat_lease(
        &self,
        token: &LeaseToken,
        key: Option<&LeaseKey>,
        extend_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<LeaseRecord, StorageError> {
        if token.lease_epoch == 0 {
            return Err(StorageError::LeaseFencingRejected(
                "heartbeat token epoch must be greater than 0".to_owned(),
            ));
        }
        if let Some(ttl) = extend_ttl_ms
            && ttl == 0
        {
            return Err(StorageError::InvalidData(
                "extend_ttl_ms must be greater than 0".to_owned(),
            ));
        }

        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let mut tx = self.pool.begin().await?;

        let Some((target_id, os_user)) =
            lookup_lease_principal_pg(&mut tx, &token.lease_id).await?
        else {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease not found for heartbeat: {}",
                token.lease_id
            )));
        };

        let epoch = lock_and_read_counter_pg(&mut tx, &target_id, &os_user, now_i64).await?;

        let Some(row) = fetch_lease_by_id_pg(&mut tx, &token.lease_id).await? else {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease not found: {}",
                token.lease_id
            )));
        };
        let record = row.into_record(None)?;

        if record.lease_epoch != token.lease_epoch {
            return Err(StorageError::LeaseFencingRejected(format!(
                "stale lease epoch for '{}': expected {}, got {}",
                token.lease_id, record.lease_epoch, token.lease_epoch
            )));
        }
        if let Some(expected_key) = key
            && !lease_key_matches(&record.key, expected_key)
        {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease key mismatch for '{}'",
                token.lease_id
            )));
        }
        if !matches!(record.state, LeaseState::Active | LeaseState::GracePeriod) {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease '{}' is not active or in grace_period (state={:?})",
                token.lease_id, record.state
            )));
        }
        if record.state == LeaseState::Active
            && record.expires_at_ms.is_some_and(|exp| now_ms >= exp)
        {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease '{}' has already expired (expires_at_ms={}, now_ms={now_ms})",
                token.lease_id,
                record.expires_at_ms.unwrap_or_default()
            )));
        }
        if record.state == LeaseState::GracePeriod
            && record.grace_until_ms.is_some_and(|g| now_ms >= g)
        {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease '{}' grace period has already expired (grace_until_ms={}, now_ms={now_ms})",
                token.lease_id,
                record.grace_until_ms.unwrap_or_default()
            )));
        }

        let recovered_from_grace = record.state == LeaseState::GracePeriod;
        let effective_ttl_ms = extend_ttl_ms.unwrap_or(record.ttl_ms);
        let expires_at_ms = now_ms.saturating_add(effective_ttl_ms);
        let ttl_i64 = u64_to_i64(effective_ttl_ms, "ttl_ms")?;
        let expires_i64 = u64_to_i64(expires_at_ms, "expires_at_ms")?;

        sqlx::query(
            "UPDATE leases \
             SET state = 'active', ttl_ms = $1, heartbeat_at_ms = $2, \
                 expires_at_ms = $3, grace_until_ms = NULL, updated_at_ms = $4 \
             WHERE lease_id = $5",
        )
        .bind(ttl_i64)
        .bind(now_i64)
        .bind(expires_i64)
        .bind(now_i64)
        .bind(&token.lease_id)
        .execute(&mut *tx)
        .await?;

        if recovered_from_grace {
            emit_pg_notify(
                &mut tx,
                &LeaseEventNotification {
                    event_kind: "lease_recovered_from_grace".to_owned(),
                    target_id,
                    os_user,
                    lease_id: token.lease_id.clone(),
                    fencing_epoch: epoch,
                    invalidated_epoch: None,
                    promoted_lease_ids: Vec::new(),
                    timestamp_ms: now_ms,
                },
            )
            .await?;
        }

        tx.commit().await?;

        let mut updated = record;
        updated.state = LeaseState::Active;
        updated.ttl_ms = effective_ttl_ms;
        updated.expires_at_ms = Some(expires_at_ms);
        updated.grace_until_ms = None;
        updated.updated_at_ms = now_ms;
        Ok(updated)
    }

    /// リースを正常解放し、飢餓防止 FIFO 昇格および `pg_notify` を発行する。
    pub async fn release_lease(
        &self,
        lease_id: &str,
        expected_epoch: Option<u64>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseReleaseOutcome, StorageError> {
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let mut tx = self.pool.begin().await?;

        let Some((target_id, os_user)) = lookup_lease_principal_pg(&mut tx, lease_id).await? else {
            return Err(StorageError::NotFound(format!(
                "lease not found: {lease_id}"
            )));
        };

        let _epoch = lock_and_read_counter_pg(&mut tx, &target_id, &os_user, now_i64).await?;

        let Some(row) = fetch_lease_by_id_pg(&mut tx, lease_id).await? else {
            return Err(StorageError::NotFound(format!(
                "lease not found: {lease_id}"
            )));
        };
        let mut record = row.into_record(None)?;

        if let Some(ep) = expected_epoch
            && record.lease_epoch != ep
        {
            return Err(StorageError::LeaseFencingRejected(format!(
                "stale lease epoch on release for '{lease_id}': expected {}, got {ep}",
                record.lease_epoch
            )));
        }
        if !matches!(
            record.state,
            LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
        ) {
            return Err(StorageError::Conflict(format!(
                "lease '{lease_id}' is already ended (state={:?})",
                record.state
            )));
        }

        let end_reason = reason
            .map(str::to_owned)
            .or_else(|| Some("released".to_owned()));
        sqlx::query(
            "UPDATE leases \
             SET state = 'released', grace_until_ms = NULL, ended_at_ms = $1, \
                 end_reason = $2, updated_at_ms = $3 \
             WHERE lease_id = $4",
        )
        .bind(now_i64)
        .bind(&end_reason)
        .bind(now_i64)
        .bind(lease_id)
        .execute(&mut *tx)
        .await?;

        record.state = LeaseState::Released;
        record.queue_position = None;
        record.grace_until_ms = None;
        record.ended_at_ms = Some(now_ms);
        record.end_reason = end_reason;
        record.updated_at_ms = now_ms;

        let (promoted, current_fencing_epoch) =
            promote_queued_leases_pg(&mut tx, &target_id, &os_user, now_ms).await?;

        emit_pg_notify(
            &mut tx,
            &LeaseEventNotification {
                event_kind: "lease_released".to_owned(),
                target_id,
                os_user,
                lease_id: lease_id.to_owned(),
                fencing_epoch: current_fencing_epoch,
                invalidated_epoch: None,
                promoted_lease_ids: promoted.iter().map(|l| l.lease_id.clone()).collect(),
                timestamp_ms: now_ms,
            },
        )
        .await?;

        tx.commit().await?;

        Ok(LeaseReleaseOutcome {
            released: record,
            promoted,
            current_fencing_epoch,
        })
    }

    /// リースを強制回収し、待機者 0 件でも `last_epoch += 1` + `pg_notify` を発行する。
    pub async fn revoke_lease(
        &self,
        lease_id: &str,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseRevokeOutcome, StorageError> {
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let mut tx = self.pool.begin().await?;

        let Some((target_id, os_user)) = lookup_lease_principal_pg(&mut tx, lease_id).await? else {
            return Err(StorageError::NotFound(format!(
                "lease not found: {lease_id}"
            )));
        };

        let current_epoch =
            lock_and_read_counter_pg(&mut tx, &target_id, &os_user, now_i64).await?;

        let Some(row) = fetch_lease_by_id_pg(&mut tx, lease_id).await? else {
            return Err(StorageError::NotFound(format!(
                "lease not found: {lease_id}"
            )));
        };
        let mut record = row.into_record(None)?;

        if !matches!(
            record.state,
            LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
        ) {
            return Err(StorageError::Conflict(format!(
                "lease '{lease_id}' is already ended (state={:?})",
                record.state
            )));
        }

        let invalidated_epoch = record.lease_epoch;
        let new_floor_epoch = current_epoch.saturating_add(1);
        update_counter_pg(&mut tx, &target_id, &os_user, new_floor_epoch, now_i64).await?;

        let end_reason = reason
            .map(str::to_owned)
            .or_else(|| Some("revoked".to_owned()));
        sqlx::query(
            "UPDATE leases \
             SET state = 'revoked', grace_until_ms = NULL, ended_at_ms = $1, \
                 end_reason = $2, updated_at_ms = $3 \
             WHERE lease_id = $4",
        )
        .bind(now_i64)
        .bind(&end_reason)
        .bind(now_i64)
        .bind(lease_id)
        .execute(&mut *tx)
        .await?;

        record.state = LeaseState::Revoked;
        record.queue_position = None;
        record.grace_until_ms = None;
        record.ended_at_ms = Some(now_ms);
        record.end_reason = end_reason;
        record.updated_at_ms = now_ms;

        let (promoted, new_fencing_epoch) =
            promote_queued_leases_pg(&mut tx, &target_id, &os_user, now_ms).await?;

        emit_pg_notify(
            &mut tx,
            &LeaseEventNotification {
                event_kind: "lease_revoked".to_owned(),
                target_id,
                os_user,
                lease_id: lease_id.to_owned(),
                fencing_epoch: new_fencing_epoch,
                invalidated_epoch: Some(invalidated_epoch),
                promoted_lease_ids: promoted.iter().map(|l| l.lease_id.clone()).collect(),
                timestamp_ms: now_ms,
            },
        )
        .await?;

        tx.commit().await?;

        Ok(LeaseRevokeOutcome {
            revoked: record,
            invalidated_epoch,
            new_floor_epoch,
            new_fencing_epoch,
            promoted,
        })
    }

    /// 切断猶予 (`GracePeriod`) へ遷移させる（`grace_period_ms == 0` なら即時 `Expired`）。
    pub async fn mark_lease_grace_period(
        &self,
        lease_id: &str,
        now_ms: u64,
    ) -> Result<LeaseGraceOutcome, StorageError> {
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let mut tx = self.pool.begin().await?;

        let Some((target_id, os_user)) = lookup_lease_principal_pg(&mut tx, lease_id).await? else {
            return Err(StorageError::NotFound(format!(
                "lease not found: {lease_id}"
            )));
        };

        let current_epoch =
            lock_and_read_counter_pg(&mut tx, &target_id, &os_user, now_i64).await?;

        let Some(row) = fetch_lease_by_id_pg(&mut tx, lease_id).await? else {
            return Err(StorageError::NotFound(format!(
                "lease not found: {lease_id}"
            )));
        };
        let mut record = row.into_record(None)?;

        if record.state == LeaseState::GracePeriod {
            tx.commit().await?;
            return Ok(LeaseGraceOutcome {
                lease: record,
                invalidated: None,
                promoted: Vec::new(),
                current_fencing_epoch: current_epoch,
            });
        }
        if record.state != LeaseState::Active {
            return Err(StorageError::Conflict(format!(
                "lease '{lease_id}' is not active (state={:?})",
                record.state
            )));
        }

        if record.grace_period_ms > 0 {
            let grace_until_ms = now_ms.saturating_add(record.grace_period_ms);
            let grace_until_i64 = u64_to_i64(grace_until_ms, "grace_until_ms")?;

            sqlx::query(
                "UPDATE leases SET state = 'grace_period', grace_until_ms = $1, updated_at_ms = $2 \
                 WHERE lease_id = $3",
            )
            .bind(grace_until_i64)
            .bind(now_i64)
            .bind(lease_id)
            .execute(&mut *tx)
            .await?;

            emit_pg_notify(
                &mut tx,
                &LeaseEventNotification {
                    event_kind: "lease_grace_period".to_owned(),
                    target_id,
                    os_user,
                    lease_id: lease_id.to_owned(),
                    fencing_epoch: current_epoch,
                    invalidated_epoch: None,
                    promoted_lease_ids: Vec::new(),
                    timestamp_ms: now_ms,
                },
            )
            .await?;

            tx.commit().await?;

            record.state = LeaseState::GracePeriod;
            record.grace_until_ms = Some(grace_until_ms);
            record.updated_at_ms = now_ms;
            return Ok(LeaseGraceOutcome {
                lease: record,
                invalidated: None,
                promoted: Vec::new(),
                current_fencing_epoch: current_epoch,
            });
        }

        let invalidated_epoch = record.lease_epoch;
        let new_floor_epoch = current_epoch.saturating_add(1);
        update_counter_pg(&mut tx, &target_id, &os_user, new_floor_epoch, now_i64).await?;

        let end_reason = Some("disconnected_without_grace".to_owned());
        sqlx::query(
            "UPDATE leases \
             SET state = 'expired', grace_until_ms = NULL, ended_at_ms = $1, \
                 end_reason = $2, updated_at_ms = $3 \
             WHERE lease_id = $4",
        )
        .bind(now_i64)
        .bind(&end_reason)
        .bind(now_i64)
        .bind(lease_id)
        .execute(&mut *tx)
        .await?;

        record.state = LeaseState::Expired;
        record.grace_until_ms = None;
        record.ended_at_ms = Some(now_ms);
        record.end_reason = end_reason;
        record.updated_at_ms = now_ms;

        let (promoted, final_epoch) =
            promote_queued_leases_pg(&mut tx, &target_id, &os_user, now_ms).await?;

        emit_pg_notify(
            &mut tx,
            &LeaseEventNotification {
                event_kind: "lease_expired".to_owned(),
                target_id: target_id.clone(),
                os_user: os_user.clone(),
                lease_id: lease_id.to_owned(),
                fencing_epoch: final_epoch,
                invalidated_epoch: Some(invalidated_epoch),
                promoted_lease_ids: promoted.iter().map(|l| l.lease_id.clone()).collect(),
                timestamp_ms: now_ms,
            },
        )
        .await?;

        tx.commit().await?;

        let invalidation = LeaseInvalidation {
            target_id,
            os_user,
            lease_id: record.lease_id.clone(),
            invalidated_epoch,
            new_floor_epoch,
            record: record.clone(),
        };

        Ok(LeaseGraceOutcome {
            lease: record,
            invalidated: Some(invalidation),
            promoted,
            current_fencing_epoch: final_epoch,
        })
    }

    /// 決定論的 Reaper（`FOR UPDATE` ロック下で安全に期限切れ回収・昇格・通知を行う）。
    pub async fn tick_leases(&self, now_ms: u64) -> Result<LeaseTickOutcome, StorageError> {
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let principals: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT target_id, os_user FROM leases \
             WHERE (state = 'active' AND expires_at_ms IS NOT NULL AND expires_at_ms <= $1) \
                OR (state = 'grace_period' AND grace_until_ms IS NOT NULL AND grace_until_ms <= $1) \
             ORDER BY target_id ASC, os_user ASC",
        )
        .bind(now_i64)
        .fetch_all(&self.pool)
        .await?;

        let mut outcome = LeaseTickOutcome::default();

        for (target_id, os_user) in principals {
            let mut tx = self.pool.begin().await?;
            let mut current_epoch =
                lock_and_read_counter_pg(&mut tx, &target_id, &os_user, now_i64).await?;

            let rows: Vec<LeaseRow> = sqlx::query_as(
                "SELECT lease_id, target_id, os_user, scope, state, lease_epoch, queue_order, \
                        owner_daemon_id, workspace_id, session_id, holder_label, conflict_policy, \
                        conflict_attention_id, ttl_ms, grace_period_ms, acquired_at_ms, \
                        expires_at_ms, grace_until_ms, ended_at_ms, end_reason, created_at_ms, updated_at_ms \
                 FROM leases \
                 WHERE target_id = $1 AND os_user = $2 \
                   AND ((state = 'active' AND expires_at_ms IS NOT NULL AND expires_at_ms <= $3) \
                     OR (state = 'grace_period' AND grace_until_ms IS NOT NULL AND grace_until_ms <= $3)) \
                 ORDER BY queue_order ASC, lease_id ASC",
            )
            .bind(&target_id)
            .bind(&os_user)
            .bind(now_i64)
            .fetch_all(&mut *tx)
            .await?;

            let mut expired_in_tx: Vec<LeaseInvalidation> = Vec::new();
            let mut grace_in_tx: Vec<LeaseRecord> = Vec::new();

            for row in rows {
                let mut record = row.into_record(None)?;
                match record.state {
                    LeaseState::Active => {
                        let expires_at = record.expires_at_ms.unwrap_or(now_ms);
                        if record.grace_period_ms > 0 {
                            let grace_until = expires_at.saturating_add(record.grace_period_ms);
                            if grace_until > now_ms {
                                let grace_until_i64 = u64_to_i64(grace_until, "grace_until_ms")?;
                                sqlx::query(
                                    "UPDATE leases \
                                     SET state = 'grace_period', grace_until_ms = $1, updated_at_ms = $2 \
                                     WHERE lease_id = $3",
                                )
                                .bind(grace_until_i64)
                                .bind(now_i64)
                                .bind(&record.lease_id)
                                .execute(&mut *tx)
                                .await?;

                                record.state = LeaseState::GracePeriod;
                                record.grace_until_ms = Some(grace_until);
                                record.updated_at_ms = now_ms;
                                grace_in_tx.push(record);
                                continue;
                            }
                        }

                        let invalidated_epoch = record.lease_epoch;
                        current_epoch = current_epoch.saturating_add(1);
                        update_counter_pg(&mut tx, &target_id, &os_user, current_epoch, now_i64)
                            .await?;

                        let end_reason = if record.grace_period_ms > 0 {
                            Some("grace_period_expired".to_owned())
                        } else {
                            Some("ttl_expired".to_owned())
                        };
                        sqlx::query(
                            "UPDATE leases \
                             SET state = 'expired', grace_until_ms = NULL, ended_at_ms = $1, \
                                 end_reason = $2, updated_at_ms = $3 \
                             WHERE lease_id = $4",
                        )
                        .bind(now_i64)
                        .bind(&end_reason)
                        .bind(now_i64)
                        .bind(&record.lease_id)
                        .execute(&mut *tx)
                        .await?;

                        record.state = LeaseState::Expired;
                        record.grace_until_ms = None;
                        record.ended_at_ms = Some(now_ms);
                        record.end_reason = end_reason;
                        record.updated_at_ms = now_ms;
                        expired_in_tx.push(LeaseInvalidation {
                            target_id: target_id.clone(),
                            os_user: os_user.clone(),
                            lease_id: record.lease_id.clone(),
                            invalidated_epoch,
                            new_floor_epoch: current_epoch,
                            record,
                        });
                    }
                    LeaseState::GracePeriod => {
                        let invalidated_epoch = record.lease_epoch;
                        current_epoch = current_epoch.saturating_add(1);
                        update_counter_pg(&mut tx, &target_id, &os_user, current_epoch, now_i64)
                            .await?;

                        let end_reason = Some("grace_period_expired".to_owned());
                        sqlx::query(
                            "UPDATE leases \
                             SET state = 'expired', grace_until_ms = NULL, ended_at_ms = $1, \
                                 end_reason = $2, updated_at_ms = $3 \
                             WHERE lease_id = $4",
                        )
                        .bind(now_i64)
                        .bind(&end_reason)
                        .bind(now_i64)
                        .bind(&record.lease_id)
                        .execute(&mut *tx)
                        .await?;

                        record.state = LeaseState::Expired;
                        record.grace_until_ms = None;
                        record.ended_at_ms = Some(now_ms);
                        record.end_reason = end_reason;
                        record.updated_at_ms = now_ms;
                        expired_in_tx.push(LeaseInvalidation {
                            target_id: target_id.clone(),
                            os_user: os_user.clone(),
                            lease_id: record.lease_id.clone(),
                            invalidated_epoch,
                            new_floor_epoch: current_epoch,
                            record,
                        });
                    }
                    _ => {}
                }
            }

            let mut final_epoch = current_epoch;
            if !expired_in_tx.is_empty() {
                let (promoted, promoted_epoch) =
                    promote_queued_leases_pg(&mut tx, &target_id, &os_user, now_ms).await?;
                final_epoch = promoted_epoch;

                for inv in &expired_in_tx {
                    emit_pg_notify(
                        &mut tx,
                        &LeaseEventNotification {
                            event_kind: "lease_expired".to_owned(),
                            target_id: target_id.clone(),
                            os_user: os_user.clone(),
                            lease_id: inv.lease_id.clone(),
                            fencing_epoch: final_epoch,
                            invalidated_epoch: Some(inv.invalidated_epoch),
                            promoted_lease_ids: promoted
                                .iter()
                                .map(|l| l.lease_id.clone())
                                .collect(),
                            timestamp_ms: now_ms,
                        },
                    )
                    .await?;
                }
                outcome.promoted.extend(promoted);
            }

            for graced in &grace_in_tx {
                emit_pg_notify(
                    &mut tx,
                    &LeaseEventNotification {
                        event_kind: "lease_grace_period".to_owned(),
                        target_id: target_id.clone(),
                        os_user: os_user.clone(),
                        lease_id: graced.lease_id.clone(),
                        fencing_epoch: final_epoch,
                        invalidated_epoch: None,
                        promoted_lease_ids: Vec::new(),
                        timestamp_ms: now_ms,
                    },
                )
                .await?;
            }

            outcome.transitioned_to_grace.extend(grace_in_tx);
            outcome.expired.extend(expired_in_tx);

            tx.commit().await?;
        }

        Ok(outcome)
    }

    /// 起動時に自 `owner_daemon_id` の残存 `active` / `grace_period` を回収・昇格する。
    pub async fn recover_owner_leases_on_startup(
        &self,
        owner_daemon_id: &str,
        now_ms: u64,
    ) -> Result<LeaseRecoveryOutcome, StorageError> {
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let principals: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT target_id, os_user FROM leases \
             WHERE owner_daemon_id = $1 AND state IN ('active', 'grace_period') \
             ORDER BY target_id ASC, os_user ASC",
        )
        .bind(owner_daemon_id)
        .fetch_all(&self.pool)
        .await?;

        let mut outcome = LeaseRecoveryOutcome::default();

        for (target_id, os_user) in principals {
            let mut tx = self.pool.begin().await?;
            let mut current_epoch =
                lock_and_read_counter_pg(&mut tx, &target_id, &os_user, now_i64).await?;

            let rows: Vec<LeaseRow> = sqlx::query_as(
                "SELECT lease_id, target_id, os_user, scope, state, lease_epoch, queue_order, \
                        owner_daemon_id, workspace_id, session_id, holder_label, conflict_policy, \
                        conflict_attention_id, ttl_ms, grace_period_ms, acquired_at_ms, \
                        expires_at_ms, grace_until_ms, ended_at_ms, end_reason, created_at_ms, updated_at_ms \
                 FROM leases \
                 WHERE target_id = $1 AND os_user = $2 \
                   AND owner_daemon_id = $3 AND state IN ('active', 'grace_period') \
                 ORDER BY queue_order ASC, lease_id ASC",
            )
            .bind(&target_id)
            .bind(&os_user)
            .bind(owner_daemon_id)
            .fetch_all(&mut *tx)
            .await?;

            if rows.is_empty() {
                tx.commit().await?;
                continue;
            }

            let mut expired_in_tx = Vec::new();
            for row in rows {
                let mut record = row.into_record(None)?;
                let invalidated_epoch = record.lease_epoch;
                current_epoch = current_epoch.saturating_add(1);
                update_counter_pg(&mut tx, &target_id, &os_user, current_epoch, now_i64).await?;

                let end_reason = Some("daemon_startup_recovery".to_owned());
                sqlx::query(
                    "UPDATE leases \
                     SET state = 'expired', grace_until_ms = NULL, ended_at_ms = $1, \
                         end_reason = $2, updated_at_ms = $3 \
                     WHERE lease_id = $4",
                )
                .bind(now_i64)
                .bind(&end_reason)
                .bind(now_i64)
                .bind(&record.lease_id)
                .execute(&mut *tx)
                .await?;

                record.state = LeaseState::Expired;
                record.grace_until_ms = None;
                record.ended_at_ms = Some(now_ms);
                record.end_reason = end_reason;
                record.updated_at_ms = now_ms;
                expired_in_tx.push(LeaseInvalidation {
                    target_id: target_id.clone(),
                    os_user: os_user.clone(),
                    lease_id: record.lease_id.clone(),
                    invalidated_epoch,
                    new_floor_epoch: current_epoch,
                    record,
                });
            }

            let (promoted, final_epoch) =
                promote_queued_leases_pg(&mut tx, &target_id, &os_user, now_ms).await?;

            for inv in &expired_in_tx {
                emit_pg_notify(
                    &mut tx,
                    &LeaseEventNotification {
                        event_kind: "lease_recovered".to_owned(),
                        target_id: target_id.clone(),
                        os_user: os_user.clone(),
                        lease_id: inv.lease_id.clone(),
                        fencing_epoch: final_epoch,
                        invalidated_epoch: Some(inv.invalidated_epoch),
                        promoted_lease_ids: promoted.iter().map(|l| l.lease_id.clone()).collect(),
                        timestamp_ms: now_ms,
                    },
                )
                .await?;
            }

            tx.commit().await?;
            outcome.expired.extend(expired_in_tx);
            outcome.promoted.extend(promoted);
        }

        Ok(outcome)
    }

    /// `conflict_attention_id` をリースへ紐づける。
    pub async fn set_lease_conflict_attention_id(
        &self,
        lease_id: &str,
        attention_id: &str,
        now_ms: u64,
    ) -> Result<bool, StorageError> {
        let now_i64 = u64_to_i64(now_ms, "now_ms")?;
        let result = sqlx::query(
            "UPDATE leases SET conflict_attention_id = $1, updated_at_ms = $2 WHERE lease_id = $3",
        )
        .bind(attention_id)
        .bind(now_i64)
        .bind(lease_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// `lease_id` でリースを取得する。
    pub async fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, StorageError> {
        let mut conn = self.pool.acquire().await?;
        let Some(row) = fetch_lease_by_id_pg(&mut conn, lease_id).await? else {
            return Ok(None);
        };
        let queue_position = if row.state == "queued" {
            let rank: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM leases \
                 WHERE target_id = $1 AND os_user = $2 AND state = 'queued' \
                   AND (queue_order < $3 OR (queue_order = $3 AND lease_id <= $4))",
            )
            .bind(&row.target_id)
            .bind(&row.os_user)
            .bind(row.queue_order)
            .bind(&row.lease_id)
            .fetch_one(&mut *conn)
            .await?;
            Some(u32::try_from(rank.max(1)).unwrap_or(u32::MAX))
        } else {
            None
        };
        Ok(Some(row.into_record(queue_position)?))
    }

    /// 条件付きでリース一覧を取得する。
    pub async fn list_leases(
        &self,
        filter: &LeaseListFilter,
    ) -> Result<Vec<LeaseRecord>, StorageError> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "WITH queued_ranks AS ( \
                 SELECT lease_id, \
                        ROW_NUMBER() OVER ( \
                            PARTITION BY target_id, os_user \
                            ORDER BY queue_order ASC, lease_id ASC \
                        ) AS queue_pos \
                 FROM leases \
                 WHERE state = 'queued' \
             ) \
             SELECT l.lease_id, l.target_id, l.os_user, l.scope, l.state, l.lease_epoch, l.queue_order, \
                    l.owner_daemon_id, l.workspace_id, l.session_id, l.holder_label, l.conflict_policy, \
                    l.conflict_attention_id, l.ttl_ms, l.grace_period_ms, l.acquired_at_ms, \
                    l.expires_at_ms, l.grace_until_ms, l.ended_at_ms, l.end_reason, l.created_at_ms, l.updated_at_ms, \
                    q.queue_pos \
             FROM leases l \
             LEFT JOIN queued_ranks q ON l.lease_id = q.lease_id \
             WHERE 1=1",
        );

        if let Some(target_id) = &filter.target_id {
            qb.push(" AND l.target_id = ").push_bind(target_id);
        }
        if let Some(os_user) = &filter.os_user {
            qb.push(" AND l.os_user = ").push_bind(os_user);
        }
        if let Some(workspace_id) = &filter.workspace_id {
            qb.push(" AND l.workspace_id = ").push_bind(workspace_id);
        }
        if let Some(session_id) = &filter.session_id {
            qb.push(" AND l.session_id = ").push_bind(session_id);
        }
        if let Some(state) = filter.state {
            qb.push(" AND l.state = ")
                .push_bind(lease_state_to_str(state));
        } else if !filter.include_ended {
            qb.push(" AND l.state IN ('queued', 'active', 'grace_period')");
        }

        qb.push(" ORDER BY l.target_id ASC, l.os_user ASC, l.queue_order ASC, l.lease_id ASC");

        let rows: Vec<LeaseListRow> = qb.build_query_as().fetch_all(&self.pool).await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let queue_pos = row
                .queue_pos
                .map(|p| u32::try_from(p.max(1)).unwrap_or(u32::MAX));
            out.push(row.lease.into_record(queue_pos)?);
        }
        Ok(out)
    }

    /// `(target_id, os_user)` の稼働リース・FIFO 待機列スナップショットを取得する。
    pub async fn get_lease_queue_snapshot(
        &self,
        target_id: &str,
        os_user: &str,
    ) -> Result<LeaseQueueSnapshot, StorageError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;

        let current_fencing_epoch: i64 = sqlx::query_scalar(
            "SELECT last_epoch FROM lease_fencing_counters WHERE target_id = $1 AND os_user = $2",
        )
        .bind(target_id)
        .bind(os_user)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(0);

        let live_rows = fetch_live_leases_pg(&mut tx, target_id, os_user).await?;
        tx.commit().await?;

        let mut active_leases = Vec::new();
        let mut queued_leases = Vec::new();
        let mut q_pos = 0u32;

        for row in live_rows {
            if row.state == "queued" {
                q_pos = q_pos.saturating_add(1);
                queued_leases.push(row.into_record(Some(q_pos))?);
            } else {
                active_leases.push(row.into_record(None)?);
            }
        }

        Ok(LeaseQueueSnapshot {
            target_id: target_id.to_owned(),
            os_user: os_user.to_owned(),
            current_fencing_epoch: i64_to_u64(current_fencing_epoch, "last_epoch")?,
            active_leases,
            queued_leases,
        })
    }

    /// `(key, token)` が現在 `Active` かつ `lease_epoch` 一致かつ `key` 一致かを厳密検証する。
    pub async fn verify_lease_fence(
        &self,
        key: &LeaseKey,
        token: &LeaseToken,
    ) -> Result<(), StorageError> {
        if token.lease_epoch == 0 {
            return Err(StorageError::LeaseFencingRejected(
                "lease_epoch must be greater than 0".to_owned(),
            ));
        }

        let mut conn = self.pool.acquire().await?;
        let Some(row) = fetch_lease_by_id_pg(&mut conn, &token.lease_id).await? else {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease not found: {}",
                token.lease_id
            )));
        };
        let record = row.into_record(None)?;

        if record.state != LeaseState::Active {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease '{}' is not active (state={:?})",
                token.lease_id, record.state
            )));
        }
        if record.lease_epoch != token.lease_epoch {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease '{}' epoch mismatch: expected {}, got {}",
                token.lease_id, record.lease_epoch, token.lease_epoch
            )));
        }
        if !lease_key_matches(&record.key, key) {
            return Err(StorageError::LeaseFencingRejected(format!(
                "lease '{}' key mismatch",
                token.lease_id
            )));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // remote_audit_logs
    // -------------------------------------------------------------------------

    /// 秘密情報マスク済みリモート監査ログを 1 件追記する。
    pub async fn insert_remote_audit_log(
        &self,
        entry: &RemoteAuditLog,
    ) -> Result<RemoteAuditLog, StorageError> {
        let lease_epoch = entry
            .lease_epoch
            .map(|v| u64_to_i64(v, "audit.lease_epoch"))
            .transpose()?;
        let duration_ms = entry
            .duration_ms
            .map(|v| u64_to_i64(v, "audit.duration_ms"))
            .transpose()?;
        let created_at_ms = u64_to_i64(entry.created_at_ms, "audit.created_at_ms")?;

        sqlx::query(
            "INSERT INTO remote_audit_logs \
             (audit_id, target_id, os_user, scope, lease_id, lease_epoch, workspace_id, \
              session_id, action, summary_masked, outcome, duration_ms, created_at_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(&entry.audit_id)
        .bind(&entry.target_id)
        .bind(&entry.os_user)
        .bind(&entry.scope)
        .bind(&entry.lease_id)
        .bind(lease_epoch)
        .bind(&entry.workspace_id)
        .bind(&entry.session_id)
        .bind(audit_action_to_str(entry.action))
        .bind(&entry.command_or_path_masked)
        .bind(audit_outcome_to_str(entry.outcome))
        .bind(duration_ms)
        .bind(created_at_ms)
        .execute(&self.pool)
        .await?;

        Ok(entry.clone())
    }

    /// リモート監査ログを `created_at_ms DESC, audit_id ASC` でページング取得する。
    pub async fn list_remote_audit_logs(
        &self,
        params: &RemoteAuditListParams,
    ) -> Result<(Vec<RemoteAuditLog>, bool), StorageError> {
        let clamped_limit = params
            .limit
            .unwrap_or(DEFAULT_AUDIT_LIST_LIMIT)
            .clamp(1, MAX_AUDIT_LIST_LIMIT);
        let fetch_limit = i64::from(clamped_limit) + 1;

        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT audit_id, target_id, os_user, scope, lease_id, lease_epoch, workspace_id, \
                    session_id, action, summary_masked, outcome, duration_ms, created_at_ms \
             FROM remote_audit_logs WHERE 1=1",
        );

        if let Some(target_id) = &params.target_id {
            qb.push(" AND target_id = ").push_bind(target_id);
        }
        if let Some(lease_id) = &params.lease_id {
            qb.push(" AND lease_id = ").push_bind(lease_id);
        }
        if let Some(workspace_id) = &params.workspace_id {
            qb.push(" AND workspace_id = ").push_bind(workspace_id);
        }
        if let Some(before) = params.before_created_at_ms {
            let before_i64 = u64_to_i64(before, "before_created_at_ms")?;
            qb.push(" AND created_at_ms < ").push_bind(before_i64);
        }

        qb.push(" ORDER BY created_at_ms DESC, audit_id ASC LIMIT ")
            .push_bind(fetch_limit);

        let rows: Vec<RemoteAuditRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        let has_more = rows.len() > clamped_limit as usize;
        let entries = rows
            .into_iter()
            .take(clamped_limit as usize)
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        Ok((entries, has_more))
    }
}

// -----------------------------------------------------------------------------
// PostgreSQL 内部ヘルパ（FOR UPDATE ロック・pg_notify）
// -----------------------------------------------------------------------------

async fn lock_and_read_counter_pg(
    conn: &mut PgConnection,
    target_id: &str,
    os_user: &str,
    now_i64: i64,
) -> Result<u64, StorageError> {
    sqlx::query(
        "INSERT INTO lease_fencing_counters (target_id, os_user, last_epoch, updated_at_ms) \
         VALUES ($1, $2, 0, $3) \
         ON CONFLICT (target_id, os_user) DO NOTHING",
    )
    .bind(target_id)
    .bind(os_user)
    .bind(now_i64)
    .execute(&mut *conn)
    .await?;

    let epoch: i64 = sqlx::query_scalar(
        "SELECT last_epoch FROM lease_fencing_counters \
         WHERE target_id = $1 AND os_user = $2 FOR UPDATE",
    )
    .bind(target_id)
    .bind(os_user)
    .fetch_one(&mut *conn)
    .await?;

    i64_to_u64(epoch, "lease_fencing_counters.last_epoch")
}

async fn update_counter_pg(
    conn: &mut PgConnection,
    target_id: &str,
    os_user: &str,
    new_epoch: u64,
    now_i64: i64,
) -> Result<(), StorageError> {
    let epoch_i64 = u64_to_i64(new_epoch, "lease_fencing_counters.last_epoch")?;
    sqlx::query(
        "UPDATE lease_fencing_counters SET last_epoch = $1, updated_at_ms = $2 \
         WHERE target_id = $3 AND os_user = $4",
    )
    .bind(epoch_i64)
    .bind(now_i64)
    .bind(target_id)
    .bind(os_user)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn emit_pg_notify(
    conn: &mut PgConnection,
    payload: &LeaseEventNotification,
) -> Result<(), StorageError> {
    let json = serde_json::to_string(payload)?;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(LEASE_EVENTS_CHANNEL)
        .bind(json)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn lookup_lease_principal_pg(
    conn: &mut PgConnection,
    lease_id: &str,
) -> Result<Option<(String, String)>, StorageError> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT target_id, os_user FROM leases WHERE lease_id = $1")
            .bind(lease_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row)
}

async fn fetch_lease_by_id_pg(
    conn: &mut PgConnection,
    lease_id: &str,
) -> Result<Option<LeaseRow>, StorageError> {
    let row: Option<LeaseRow> = sqlx::query_as(
        "SELECT lease_id, target_id, os_user, scope, state, lease_epoch, queue_order, \
                owner_daemon_id, workspace_id, session_id, holder_label, conflict_policy, \
                conflict_attention_id, ttl_ms, grace_period_ms, acquired_at_ms, \
                expires_at_ms, grace_until_ms, ended_at_ms, end_reason, created_at_ms, updated_at_ms \
         FROM leases WHERE lease_id = $1",
    )
    .bind(lease_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row)
}

async fn fetch_live_leases_pg(
    conn: &mut PgConnection,
    target_id: &str,
    os_user: &str,
) -> Result<Vec<LeaseRow>, StorageError> {
    let rows: Vec<LeaseRow> = sqlx::query_as(
        "SELECT lease_id, target_id, os_user, scope, state, lease_epoch, queue_order, \
                owner_daemon_id, workspace_id, session_id, holder_label, conflict_policy, \
                conflict_attention_id, ttl_ms, grace_period_ms, acquired_at_ms, \
                expires_at_ms, grace_until_ms, ended_at_ms, end_reason, created_at_ms, updated_at_ms \
         FROM leases \
         WHERE target_id = $1 AND os_user = $2 AND state IN ('active', 'grace_period', 'queued') \
         ORDER BY queue_order ASC, lease_id ASC",
    )
    .bind(target_id)
    .bind(os_user)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows)
}

async fn promote_queued_leases_pg(
    conn: &mut PgConnection,
    target_id: &str,
    os_user: &str,
    now_ms: u64,
) -> Result<(Vec<LeaseRecord>, u64), StorageError> {
    let now_i64 = u64_to_i64(now_ms, "now_ms")?;
    let mut current_epoch = lock_and_read_counter_pg(conn, target_id, os_user, now_i64).await?;
    let live_rows = fetch_live_leases_pg(conn, target_id, os_user).await?;

    let active_scopes: Vec<&str> = live_rows
        .iter()
        .filter(|r| r.state == "active" || r.state == "grace_period")
        .map(|r| r.scope.as_str())
        .collect();
    let queued_rows: Vec<&LeaseRow> = live_rows.iter().filter(|r| r.state == "queued").collect();
    let queued_scopes: Vec<&str> = queued_rows.iter().map(|r| r.scope.as_str()).collect();

    let indices = select_promotable_indices(&active_scopes, &queued_scopes);
    let mut promoted = Vec::with_capacity(indices.len());

    for idx in indices {
        let row = queued_rows[idx];
        let ttl_ms = i64_to_u64(row.ttl_ms, "leases.ttl_ms")?;
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        let expires_at_i64 = u64_to_i64(expires_at_ms, "expires_at_ms")?;

        current_epoch = current_epoch.saturating_add(1);
        let epoch_i64 = u64_to_i64(current_epoch, "lease_epoch")?;
        update_counter_pg(conn, target_id, os_user, current_epoch, now_i64).await?;

        sqlx::query(
            "UPDATE leases \
             SET state = 'active', lease_epoch = $1, acquired_at_ms = $2, \
                 heartbeat_at_ms = $3, expires_at_ms = $4, grace_until_ms = NULL, updated_at_ms = $5 \
             WHERE lease_id = $6",
        )
        .bind(epoch_i64)
        .bind(now_i64)
        .bind(now_i64)
        .bind(expires_at_i64)
        .bind(now_i64)
        .bind(&row.lease_id)
        .execute(&mut *conn)
        .await?;

        let mut rec = row.clone().into_record(None)?;
        rec.state = LeaseState::Active;
        rec.lease_epoch = current_epoch;
        rec.queue_position = None;
        rec.acquired_at_ms = Some(now_ms);
        rec.expires_at_ms = Some(expires_at_ms);
        rec.grace_until_ms = None;
        rec.updated_at_ms = now_ms;
        promoted.push(rec);
    }

    Ok((promoted, current_epoch))
}
